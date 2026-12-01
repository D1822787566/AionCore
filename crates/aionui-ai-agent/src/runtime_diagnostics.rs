//! Bounded local diagnostics, independent of model/credential payload logs.
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use aion_types::diagnostics::{DiagnosticContext, DiagnosticIdentity, DiagnosticSink, project_fields};
use aionui_api_types::ConversationRuntimeDiagnosticsResponse;
use chrono::{Local, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

const FILE_LIMIT: u64 = 4 * 1024 * 1024;
const TOTAL_LIMIT: u64 = 32 * 1024 * 1024;
const RETENTION: Duration = Duration::from_secs(7 * 24 * 3600);
const LINE_LIMIT: usize = 4096;
const EVENT_LIMIT: usize = 5000;
const EXPORT_LIMIT: usize = 8 * 1024 * 1024;
static STORE: OnceLock<Arc<DiagnosticStore>> = OnceLock::new();

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RuntimeEvent {
    schema_version: u32,
    source: String,
    source_run_id: String,
    source_seq: u64,
    timestamp: String,
    utc_offset_minutes: i32,
    event: String,
    identity: DiagnosticIdentity,
    fields: Value,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredEvent {
    owner_id: Option<String>,
    conversation_id: Option<String>,
    event: RuntimeEvent,
}

enum WriteMessage {
    Event(Box<StoredEvent>),
    Flush(SyncSender<()>),
    Shutdown(SyncSender<()>),
}

pub struct DiagnosticStore {
    root: PathBuf,
    run_id: String,
    sequence: AtomicU64,
    dropped: Arc<AtomicU64>,
    failed: Arc<AtomicU64>,
    sender: SyncSender<WriteMessage>,
}

/// Flushes this process's diagnostic writer during normal shutdown.
pub struct DiagnosticLogGuard(Arc<DiagnosticStore>);

impl Drop for DiagnosticLogGuard {
    fn drop(&mut self) {
        let (tx, rx) = mpsc::sync_channel(1);
        if self.0.sender.try_send(WriteMessage::Shutdown(tx)).is_ok() {
            let _ = rx.recv_timeout(Duration::from_secs(2));
        }
    }
}

pub fn init(log_root: &Path, app_version: Option<&str>) -> DiagnosticLogGuard {
    let store = STORE.get_or_init(|| DiagnosticStore::open_for_app(log_root.join("runtime-diagnostics"), app_version));
    DiagnosticLogGuard(store.clone())
}

struct BoundSink {
    store: Arc<DiagnosticStore>,
    owner_id: String,
    conversation_id: String,
}

impl DiagnosticSink for BoundSink {
    fn record(&self, identity: &DiagnosticIdentity, event: &str, fields: Value) {
        self.store.record(
            Some(&self.owner_id),
            Some(&self.conversation_id),
            identity,
            event,
            fields,
        );
    }
}

/// The factory supplies ownership; it is never accepted from diagnostic HTTP headers.
pub(crate) fn context(
    owner: &str,
    conversation: &str,
    turn: &str,
    endpoint: Option<String>,
) -> Option<DiagnosticContext> {
    STORE.get().map(|store| store.bind(owner, conversation, turn, endpoint))
}

impl DiagnosticStore {
    #[cfg(test)]
    fn open(root: PathBuf) -> Arc<Self> {
        Self::open_for_app(root, None)
    }

    fn open_for_app(root: PathBuf, app_version: Option<&str>) -> Arc<Self> {
        let (sender, receiver) = mpsc::sync_channel(1024);
        let store = Arc::new(Self {
            root: root.clone(),
            run_id: Uuid::new_v4().to_string(),
            sequence: AtomicU64::new(0),
            dropped: Arc::new(AtomicU64::new(0)),
            failed: Arc::new(AtomicU64::new(0)),
            sender,
        });
        let header = store.event(
            None,
            None,
            &DiagnosticIdentity::default(),
            "source_start",
            json!({
                "component": "aioncore", "version": env!("CARGO_PKG_VERSION"),
                "build_id": option_env!("GIT_COMMIT").unwrap_or("unknown"),
            }),
        );
        let aionrs_header = store.event(
            None,
            None,
            &DiagnosticIdentity::default(),
            "component",
            json!({
                "component": "aionrs", "version": aion_types::diagnostics::VERSION,
            }),
        );
        let app_header = store.event(
            None,
            None,
            &DiagnosticIdentity::default(),
            "component",
            json!({"component": "aionui", "version": app_version.unwrap_or("unknown")}),
        );
        let failed = store.failed.clone();
        let dropped = store.dropped.clone();
        let run_id = store.run_id.clone();
        let spawn = std::thread::Builder::new()
            .name("runtime-diagnostics".into())
            .spawn(move || {
                let mut writer = SegmentWriter {
                    root,
                    run_id,
                    part: 0,
                    file: None,
                    bytes: 0,
                    opened: Instant::now(),
                    headers: vec![header, aionrs_header, app_header],
                };
                if writer.ensure_file().is_err() {
                    failed.fetch_add(1, Ordering::Relaxed);
                }
                loop {
                    let message = match receiver.recv_timeout(Duration::from_secs(3600)) {
                        Ok(message) => message,
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            if writer.opened.elapsed() >= Duration::from_secs(86400) {
                                writer.file = None;
                            }
                            if writer.prune(0).is_err() {
                                failed.fetch_add(1, Ordering::Relaxed);
                            }
                            continue;
                        }
                    };
                    match message {
                        WriteMessage::Event(mut event) => {
                            annotate_writer_health(&mut event, &dropped, &failed);
                            if writer.append(&event).is_err() {
                                failed.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                        WriteMessage::Flush(done) => {
                            if let Some(file) = &mut writer.file
                                && file.flush().is_err()
                            {
                                failed.fetch_add(1, Ordering::Relaxed);
                            }
                            let _ = done.try_send(());
                        }
                        WriteMessage::Shutdown(done) => {
                            let mut end = writer.headers[0].clone();
                            end.event.event = "source_end".into();
                            end.event.timestamp = Utc::now().to_rfc3339();
                            // A terminal source event is metadata, outside the per-request sequence.
                            end.event.source_seq = u64::MAX;
                            annotate_writer_health(&mut end, &dropped, &failed);
                            if writer.append(&end).is_err() {
                                failed.fetch_add(1, Ordering::Relaxed);
                            }
                            let _ = done.try_send(());
                            break;
                        }
                    }
                }
            });
        if spawn.is_err() {
            store.failed.fetch_add(1, Ordering::Relaxed);
        }
        store
    }

    fn event(
        &self,
        owner: Option<&str>,
        conversation: Option<&str>,
        identity: &DiagnosticIdentity,
        event: &str,
        fields: Value,
    ) -> StoredEvent {
        StoredEvent {
            owner_id: owner.map(str::to_owned),
            conversation_id: conversation.map(str::to_owned),
            event: RuntimeEvent {
                schema_version: 1,
                source: "core".into(),
                source_run_id: self.run_id.clone(),
                source_seq: self.sequence.fetch_add(1, Ordering::Relaxed),
                timestamp: Utc::now().to_rfc3339(),
                utc_offset_minutes: Local::now().offset().local_minus_utc() / 60,
                event: event.into(),
                identity: identity.clone(),
                fields: project_fields(&fields),
            },
        }
    }

    fn record(
        &self,
        owner: Option<&str>,
        conversation: Option<&str>,
        identity: &DiagnosticIdentity,
        event: &str,
        fields: Value,
    ) {
        let record = self.event(owner, conversation, identity, event, fields);
        if self.sender.try_send(WriteMessage::Event(Box::new(record))).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn bind(
        self: &Arc<Self>,
        owner: &str,
        conversation: &str,
        turn: &str,
        endpoint: Option<String>,
    ) -> DiagnosticContext {
        DiagnosticContext::new(
            DiagnosticIdentity {
                backend_turn_id: turn.into(),
                ..Default::default()
            },
            endpoint,
            Arc::new(BoundSink {
                store: self.clone(),
                owner_id: owner.into(),
                conversation_id: conversation.into(),
            }),
        )
    }
}

fn annotate_writer_health(record: &mut StoredEvent, dropped: &AtomicU64, failed: &AtomicU64) {
    let dropped = dropped.load(Ordering::Relaxed);
    let failed = failed.load(Ordering::Relaxed);
    if dropped > 0 {
        record.event.fields["dropped_events"] = json!(dropped);
    }
    if failed > 0 {
        record.event.fields["write_failures"] = json!(failed);
    }
}

struct SegmentWriter {
    root: PathBuf,
    run_id: String,
    part: u64,
    file: Option<File>,
    bytes: u64,
    opened: Instant,
    headers: Vec<StoredEvent>,
}

impl SegmentWriter {
    fn ensure_file(&mut self) -> std::io::Result<()> {
        if self.file.is_some() {
            return Ok(());
        }
        fs::create_dir_all(&self.root)?;
        self.part += 1;
        let path = self
            .root
            .join(format!("diagnostic-{}-{:06}.jsonl", self.run_id, self.part));
        self.file = Some(OpenOptions::new().create_new(true).write(true).open(path)?);
        self.bytes = 0;
        self.opened = Instant::now();
        for header in self.headers.clone() {
            self.write_line(&header)?;
        }
        self.prune(0)
    }

    fn write_line(&mut self, event: &StoredEvent) -> std::io::Result<()> {
        let mut record = event.clone();
        let mut bytes = serde_json::to_vec(&record)?;
        if bytes.len() + 1 > LINE_LIMIT {
            record.event.fields = json!({"fields_truncated": true});
            bytes = serde_json::to_vec(&record)?;
        }
        if bytes.len() + 1 > LINE_LIMIT {
            return Err(std::io::Error::other("diagnostic identity too large"));
        }
        bytes.push(b'\n');
        if let Some(file) = &mut self.file {
            file.write_all(&bytes)?;
            file.flush()?;
            self.bytes += bytes.len() as u64;
        }
        Ok(())
    }

    fn append(&mut self, event: &StoredEvent) -> std::io::Result<()> {
        if self.bytes + LINE_LIMIT as u64 > FILE_LIMIT || self.opened.elapsed() >= Duration::from_secs(86400) {
            self.file = None;
        }
        self.ensure_file()?;
        self.prune(LINE_LIMIT as u64)?;
        self.write_line(event)
    }

    fn prune(&self, reserve: u64) -> std::io::Result<()> {
        let mut files = snapshot(&self.root, None)?;
        files.sort_by_key(|file| file.modified);
        let mut total: u64 = files.iter().map(|file| file.length).sum();
        for file in files {
            let expired = SystemTime::now().duration_since(file.created).unwrap_or_default() > RETENTION;
            if !expired && total + reserve <= TOTAL_LIMIT {
                continue;
            }
            // Only matching regular files in this dedicated directory are ever pruned.
            if self.file.is_some()
                && file
                    .path
                    .file_name()
                    .is_some_and(|name| name == format!("diagnostic-{}-{:06}.jsonl", self.run_id, self.part).as_str())
            {
                continue;
            }
            fs::remove_file(file.path)?;
            total = total.saturating_sub(file.length);
        }
        Ok(())
    }
}

struct SnapshotFile {
    path: PathBuf,
    length: u64,
    modified: SystemTime,
    created: SystemTime,
}

fn snapshot(root: &Path, deadline: Option<Instant>) -> std::io::Result<Vec<SnapshotFile>> {
    let mut files = Vec::new();
    for entry in fs::read_dir(root)? {
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "diagnostic snapshot timeout",
            ));
        }
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with("diagnostic-") || !name.ends_with(".jsonl") || !entry.file_type()?.is_file() {
            continue;
        }
        // Windows directory entries may cache an active writer's old length.
        let meta = File::open(entry.path())?.metadata()?;
        files.push(SnapshotFile {
            path: entry.path(),
            length: meta.len(),
            modified: meta.modified()?,
            created: meta.created().unwrap_or(meta.modified()?),
        });
    }
    files.sort_by_key(|file| file.modified);
    Ok(files)
}

fn valid_event(event: &RuntimeEvent) -> bool {
    fn identifier(text: &str) -> bool {
        text.len() <= 128
            && text
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    }
    matches!(event.source.as_str(), "core" | "adapter")
        && identifier(&event.source_run_id)
        && identifier(&event.identity.backend_turn_id)
        && [
            &event.identity.generation_id,
            &event.identity.generation_phase,
            &event.identity.transport_attempt_id,
        ]
        .iter()
        .all(|value| value.as_deref().is_none_or(identifier))
        && matches!(
            event.event.as_str(),
            "source_start"
                | "source_end"
                | "component"
                | "coverage_gap"
                | "agent_loaded"
                | "agent_snapshot"
                | "auth_snapshot"
                | "turn_start"
                | "turn_end"
                | "generation_start"
                | "generation_end"
                | "attempt_start"
                | "attempt_response"
                | "attempt_end"
                | "stream_summary"
                | "engine_fallback"
                | "adapter_start"
                | "adapter_end"
                | "upstream_attempt_start"
                | "upstream_attempt_end"
                | "upstream_stream_summary"
                | "adapter_stream_summary"
                | "refresh_start"
                | "refresh_end"
        )
        && chrono::DateTime::parse_from_rfc3339(&event.timestamp).is_ok()
}

fn scan(
    root: &Path,
    deadline: Instant,
    reasons: &mut HashSet<String>,
    boundaries: &mut Vec<u64>,
    include: impl Fn(&StoredEvent) -> bool,
) -> Vec<StoredEvent> {
    let files = match snapshot(root, Some(deadline)) {
        Ok(files) => files,
        Err(error) => {
            reasons.insert(
                if error.kind() == std::io::ErrorKind::NotFound {
                    "files_missing"
                } else if error.kind() == std::io::ErrorKind::TimedOut {
                    "collection_timeout"
                } else {
                    "read_failed"
                }
                .into(),
            );
            return Vec::new();
        }
    };
    boundaries.extend(files.iter().map(|file| file.length));
    let mut records = Vec::new();
    let mut scanned_bytes = 0u64;
    for file in files.into_iter().rev() {
        if Instant::now() >= deadline {
            reasons.insert("collection_timeout".into());
            break;
        }
        if SystemTime::now().duration_since(file.modified).unwrap_or_default() > RETENTION {
            reasons.insert("retention_expired".into());
            continue;
        }
        scanned_bytes += file.length;
        if scanned_bytes > TOTAL_LIMIT {
            reasons.insert("scan_capacity".into());
            break;
        }
        let opened = match File::open(&file.path) {
            Ok(file) => file,
            Err(_) => {
                reasons.insert("snapshot_changed".into());
                continue;
            }
        };
        let mut reader = BufReader::new(std::io::Read::take(opened, file.length));
        loop {
            if Instant::now() >= deadline {
                reasons.insert("collection_timeout".into());
                break;
            }
            let mut line = Vec::with_capacity(LINE_LIMIT);
            match reader.by_ref().take(LINE_LIMIT as u64 + 1).read_until(b'\n', &mut line) {
                Ok(0) => break,
                Ok(_) => {}
                Err(_) => {
                    reasons.insert("read_failed".into());
                    break;
                }
            }
            if line.len() > LINE_LIMIT {
                reasons.insert("oversized_event".into());
                break;
            }
            if !line.ends_with(b"\n") {
                reasons.insert("truncated_tail".into());
                break;
            }
            match serde_json::from_slice::<StoredEvent>(&line) {
                Ok(mut record) if record.event.schema_version == 1 => {
                    if !matches!(record.event.event.as_str(), "source_start" | "source_end" | "component")
                        && chrono::DateTime::parse_from_rfc3339(&record.event.timestamp).is_ok_and(|timestamp| {
                            Utc::now()
                                .signed_duration_since(timestamp)
                                .to_std()
                                .is_ok_and(|age| age > RETENTION)
                        })
                    {
                        continue;
                    }
                    if !valid_event(&record.event) {
                        reasons.insert("invalid_event".into());
                        continue;
                    }
                    if include(&record) {
                        record.event.fields = project_fields(&record.event.fields);
                        records.push(record);
                    }
                }
                Ok(_) => {
                    reasons.insert("unknown_schema".into());
                }
                Err(_) => {
                    reasons.insert("invalid_event".into());
                }
            }
        }
    }
    records
}

/// Called only after the conversation service verifies account ownership.
pub fn collect(owner: &str, conversation: &str, adapter_root: Option<&Path>) -> ConversationRuntimeDiagnosticsResponse {
    collect_from(STORE.get().cloned(), owner, conversation, adapter_root)
}

fn collect_from(
    store: Option<Arc<DiagnosticStore>>,
    owner: &str,
    conversation: &str,
    adapter_root: Option<&Path>,
) -> ConversationRuntimeDiagnosticsResponse {
    let deadline = Instant::now() + Duration::from_secs(3);
    let cutoff = Utc::now().to_rfc3339();
    let mut reasons = HashSet::new();
    let Some(store) = store else {
        return ConversationRuntimeDiagnosticsResponse {
            schema_version: 1,
            status: "unavailable".into(),
            collected_at: Utc::now().to_rfc3339(),
            snapshot_cutoff: cutoff,
            coverage: json!({"reasons": ["not_enabled"], "sources": []}),
            components: vec![],
            events: vec![],
        };
    };
    let (tx, rx) = mpsc::sync_channel(1);
    if store.sender.try_send(WriteMessage::Flush(tx)).is_err() || rx.recv_timeout(Duration::from_millis(300)).is_err() {
        reasons.insert("flush_incomplete".into());
    }
    if store.dropped.load(Ordering::Relaxed) > 0 {
        reasons.insert("queue_dropped".into());
    }
    if store.failed.load(Ordering::Relaxed) > 0 {
        reasons.insert("write_failed".into());
    }
    let mut core_boundaries = Vec::new();
    let mut adapter_boundaries = Vec::new();
    let all_core = scan(&store.root, deadline, &mut reasons, &mut core_boundaries, |record| {
        (record.owner_id.as_deref() == Some(owner) && record.conversation_id.as_deref() == Some(conversation))
            || matches!(record.event.event.as_str(), "source_start" | "source_end" | "component")
    });
    let mut events: Vec<RuntimeEvent> = all_core
        .iter()
        .filter(|record| {
            record.owner_id.as_deref() == Some(owner) && record.conversation_id.as_deref() == Some(conversation)
        })
        .map(|record| record.event.clone())
        .collect();
    // Adapter correlation is accepted only for actual sends bound by this Core.
    let attempts: BTreeMap<_, _> = events
        .iter()
        .filter(|event| event.event == "attempt_start")
        .filter_map(|event| {
            event
                .identity
                .transport_attempt_id
                .clone()
                .map(|id| (id, event.identity.clone()))
        })
        .collect();
    let managed = events
        .iter()
        .any(|event| event.fields.get("provider").and_then(Value::as_str) == Some("baitong"));
    let mut source_coverage =
        vec![json!({"source": "core", "scannedEvents": all_core.len(), "snapshotByteEnds": core_boundaries})];
    let mut all_adapter = Vec::new();
    if managed {
        if let Some(root) = adapter_root {
            all_adapter = scan(root, deadline, &mut reasons, &mut adapter_boundaries, |record| {
                record
                    .event
                    .identity
                    .transport_attempt_id
                    .as_ref()
                    .is_some_and(|id| attempts.contains_key(id))
                    || matches!(record.event.event.as_str(), "source_start" | "source_end" | "component")
            });
        } else {
            reasons.insert("adapter_path_unavailable".into());
        }
        events.extend(all_adapter.iter().filter_map(|record| {
            let parent = attempts.get(record.event.identity.transport_attempt_id.as_ref()?)?;
            let mut event = record.event.clone();
            event.identity = parent.clone();
            Some(event)
        }));
        source_coverage.push(
            json!({"source": "adapter", "scannedEvents": all_adapter.len(), "snapshotByteEnds": adapter_boundaries}),
        );
        let completed: HashSet<_> = events
            .iter()
            .filter(|event| event.source == "adapter" && event.event == "adapter_end")
            .filter_map(|event| event.identity.transport_attempt_id.as_ref())
            .collect();
        if attempts.keys().any(|attempt| !completed.contains(attempt)) {
            reasons.insert("adapter_records_missing".into());
        }
    } else {
        source_coverage.push(json!({"source": "adapter", "status": "unsupported", "reasons": ["not_managed_baitong"]}));
    }
    let summaries: HashSet<_> = events
        .iter()
        .filter(|event| event.event == "stream_summary")
        .filter_map(|event| event.identity.generation_id.as_ref())
        .collect();
    if events.iter().any(|event| {
        event.event == "attempt_response"
            && event.fields.get("http_status").and_then(Value::as_u64) == Some(200)
            && event
                .identity
                .generation_id
                .as_ref()
                .is_some_and(|id| !summaries.contains(id))
    }) {
        reasons.insert("stream_summary_missing".into());
    }
    if events
        .iter()
        .any(|event| event.fields.get("redirect_count").and_then(Value::as_u64).unwrap_or(0) > 0)
    {
        reasons.insert("redirect_chain_within_transport_attempt".into());
    }
    let mut seen = HashSet::new();
    events.retain(|event| seen.insert((event.source.clone(), event.source_run_id.clone(), event.source_seq)));
    let terminals: HashSet<_> = events
        .iter()
        .filter(|event| event.event.ends_with("_end"))
        .map(|event| {
            (
                event.event.clone(),
                event.identity.backend_turn_id.clone(),
                event.identity.generation_id.clone(),
                event.identity.transport_attempt_id.clone(),
                event.fields.get("upstream_attempt_index").and_then(Value::as_u64),
            )
        })
        .collect();
    if events
        .iter()
        .filter(|event| event.event.ends_with("_start"))
        .any(|start| {
            !terminals.contains(&(
                start.event.replace("_start", "_end"),
                start.identity.backend_turn_id.clone(),
                start.identity.generation_id.clone(),
                start.identity.transport_attempt_id.clone(),
                start.fields.get("upstream_attempt_index").and_then(Value::as_u64),
            ))
        })
    {
        reasons.insert("incomplete_requests".into());
    }
    if events
        .iter()
        .any(|event| event.fields.get("subagent_correlation_unavailable") == Some(&Value::Bool(true)))
    {
        reasons.insert("subagent_correlation_unavailable".into());
    }
    if events
        .iter()
        .any(|event| event.fields.get("fields_truncated") == Some(&Value::Bool(true)))
    {
        reasons.insert("fields_truncated".into());
    }
    let runs: HashSet<_> = events
        .iter()
        .map(|event| (event.source.clone(), event.source_run_id.clone()))
        .collect();
    let mut components = BTreeMap::new();
    let mut manifests = HashSet::new();
    let mut shutdowns = HashSet::new();
    let mut windows = BTreeMap::new();
    for record in all_core.iter().chain(all_adapter.iter()) {
        let event = &record.event;
        let key = (event.source.clone(), event.source_run_id.clone());
        if !runs.contains(&key) {
            continue;
        }
        if event.fields.get("dropped_events").and_then(Value::as_u64).unwrap_or(0) > 0 {
            reasons.insert("queue_dropped".into());
        }
        if event.fields.get("write_failures").and_then(Value::as_u64).unwrap_or(0) > 0 {
            reasons.insert("write_failed".into());
        }
        let range = windows.entry(key.clone()).or_insert((event.source_seq, 0));
        range.0 = range.0.min(event.source_seq);
        if event.source_seq != u64::MAX {
            range.1 = range.1.max(event.source_seq);
        }
        if event.event == "source_start" {
            manifests.insert(key.clone());
        }
        if event.event == "source_end" {
            shutdowns.insert(key);
        }
        if matches!(event.event.as_str(), "source_start" | "component") {
            components.insert(
                (event.source_run_id.clone(), event.fields["component"].to_string()),
                json!({"source": event.source, "sourceRunId": event.source_run_id, "fields": event.fields}),
            );
        }
    }
    for (source, run) in &runs {
        let key = (source.clone(), run.clone());
        if !manifests.contains(&key) {
            reasons.insert("source_manifest_missing".into());
        }
        if !(shutdowns.contains(&key) || source == "core" && run == &store.run_id) {
            // A live adapter may still be running; absence never proves a crash.
            reasons.insert("source_shutdown_unknown".into());
        }
    }
    // Wall time selects a bounded recent window; it does not establish causality.
    events.sort_by_cached_key(|event| {
        (
            chrono::DateTime::parse_from_rfc3339(&event.timestamp).ok(),
            event.source_seq,
        )
    });
    let mut selected = Vec::new();
    let mut bytes = 0usize;
    for event in events.into_iter().rev() {
        let size = serde_json::to_vec(&event).map_or(0, |bytes| bytes.len());
        if selected.len() >= EVENT_LIMIT || bytes + size > EXPORT_LIMIT {
            reasons.insert("export_truncated".into());
            break;
        }
        bytes += size;
        selected.push(event);
    }
    let first_timestamp = selected
        .iter()
        .filter_map(|event| chrono::DateTime::parse_from_rfc3339(&event.timestamp).ok())
        .min()
        .map(|time| time.to_rfc3339());
    let last_timestamp = selected
        .iter()
        .filter_map(|event| chrono::DateTime::parse_from_rfc3339(&event.timestamp).ok())
        .max()
        .map(|time| time.to_rfc3339());
    // Within each process use its monotonic source sequence, independent of clock changes.
    selected.sort_by(|a, b| {
        a.source
            .cmp(&b.source)
            .then(a.source_run_id.cmp(&b.source_run_id))
            .then(a.source_seq.cmp(&b.source_seq))
    });
    let output: Vec<_> = selected
        .into_iter()
        .filter_map(|event| serde_json::to_value(event).ok())
        .collect();
    if output.is_empty() {
        reasons.insert("no_correlated_records".into());
    }
    // Coverage is explicitly a retained request window, never the whole historical conversation.
    let status = if output.is_empty() {
        "unavailable"
    } else if reasons.is_empty() {
        "complete"
    } else {
        "partial"
    };
    let mut reasons: Vec<_> = reasons.into_iter().collect();
    reasons.sort();
    bound_response(ConversationRuntimeDiagnosticsResponse {
        schema_version: 1,
        status: status.into(),
        collected_at: Utc::now().to_rfc3339(),
        snapshot_cutoff: cutoff,
        coverage: json!({"scope": "retained_request_window", "historicalCoverage": "unknown", "ordering": "source_run_then_sequence", "reasons": reasons,
            "sources": source_coverage, "sourceWindows": windows.iter().map(|((source, run), (first, last))|
                json!({"source": source, "sourceRunId": run, "firstSequence": first, "lastSequence": last})).collect::<Vec<_>>(), "returnedEvents": output.len(), "returnedBytes": bytes,
            "firstTimestamp": first_timestamp, "lastTimestamp": last_timestamp,
            "truncated": reasons.iter().any(|reason| reason == "export_truncated"), "missingStages": reasons,
            "droppedEvents": store.dropped.load(Ordering::Relaxed), "writeFailures": store.failed.load(Ordering::Relaxed)}),
        components: components.into_values().collect(),
        events: output.into_iter().collect(),
    })
}

/// The envelope and component manifests count toward the same wire-size ceiling.
fn bound_response(mut report: ConversationRuntimeDiagnosticsResponse) -> ConversationRuntimeDiagnosticsResponse {
    if serde_json::to_vec(&report).is_ok_and(|bytes| bytes.len() <= EXPORT_LIMIT) {
        return report;
    }
    fn retain_metadata(items: &mut Vec<Value>) -> bool {
        let original = items.len();
        let mut used = 0;
        items.retain(|item| {
            used += serde_json::to_vec(item).map_or(EXPORT_LIMIT, |bytes| bytes.len()) + 1;
            used <= 64 * 1024
        });
        original != items.len()
    }
    let mut metadata_truncated = retain_metadata(&mut report.components);
    if let Some(windows) = report.coverage.get_mut("sourceWindows").and_then(Value::as_array_mut) {
        metadata_truncated |= retain_metadata(windows);
    }
    if let Some(sources) = report.coverage.get_mut("sources").and_then(Value::as_array_mut) {
        for source in sources {
            if let Some(boundaries) = source.get_mut("snapshotByteEnds").and_then(Value::as_array_mut)
                && boundaries.len() > 128
            {
                boundaries.truncate(128);
                metadata_truncated = true;
            }
        }
    }
    report.status = "partial".into();
    report.coverage["truncated"] = json!(true);
    if let Some(reasons) = report.coverage.get_mut("reasons").and_then(Value::as_array_mut) {
        reasons.push(json!("response_size_limit"));
        if metadata_truncated {
            reasons.push(json!("metadata_truncated"));
        }
    }
    report.coverage["missingStages"] = report.coverage["reasons"].clone();
    report.coverage["truncationReasons"] = if metadata_truncated {
        json!(["response_size_limit", "metadata_truncated"])
    } else {
        json!(["response_size_limit"])
    };
    let mut events = std::mem::take(&mut report.events);
    let envelope = serde_json::to_vec(&report).map_or(EXPORT_LIMIT, |bytes| bytes.len());
    // Reserve space for updated coverage counts and timestamp strings.
    let available = EXPORT_LIMIT.saturating_sub(envelope + 512);
    events.sort_by_cached_key(|event| {
        event["timestamp"]
            .as_str()
            .and_then(|time| chrono::DateTime::parse_from_rfc3339(time).ok())
    });
    let mut bytes = 0usize;
    for event in events.into_iter().rev() {
        let size = serde_json::to_vec(&event).map_or(EXPORT_LIMIT, |bytes| bytes.len());
        if bytes + size + 1 > available {
            break;
        }
        bytes += size + 1;
        report.events.push(event);
    }
    let times: Vec<_> = report
        .events
        .iter()
        .filter_map(|event| {
            event["timestamp"]
                .as_str()
                .and_then(|time| chrono::DateTime::parse_from_rfc3339(time).ok())
        })
        .collect();
    report.coverage["firstTimestamp"] = json!(times.iter().min().map(|time| time.to_rfc3339()));
    report.coverage["lastTimestamp"] = json!(times.iter().max().map(|time| time.to_rfc3339()));
    report.coverage["returnedEvents"] = json!(report.events.len());
    report.coverage["returnedBytes"] = json!(bytes);
    report.events.sort_by(|a, b| {
        a["source"]
            .as_str()
            .cmp(&b["source"].as_str())
            .then(a["source_run_id"].as_str().cmp(&b["source_run_id"].as_str()))
            .then(a["source_seq"].as_u64().cmp(&b["source_seq"].as_u64()))
    });
    report
}

#[cfg(test)]
#[path = "runtime_diagnostics_test.rs"]
mod runtime_diagnostics_test;
