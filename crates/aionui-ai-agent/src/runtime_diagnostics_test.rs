use super::*;
use tempfile::tempdir;

fn flush(store: &DiagnosticStore) {
    let (tx, rx) = mpsc::sync_channel(1);
    store.sender.send(WriteMessage::Flush(tx)).unwrap();
    rx.recv_timeout(Duration::from_secs(3)).unwrap();
}

#[test]
fn retained_diagnostics_survive_restart_and_isolate_accounts() {
    let temp = tempdir().unwrap();
    let root = temp.path().join("diagnostics");
    let first = DiagnosticStore::open(root.clone());
    let scope = first.bind("owner", "conversation", "turn-1", None);
    scope.emit(
        "turn_start",
        json!({"provider": "external", "body": "secret-body", "cookie": "secret-cookie"}),
    );
    scope.emit("turn_end", json!({"termination": "completed"}));
    first
        .bind("other-owner", "conversation", "turn-other", None)
        .emit("turn_start", json!({}));
    first
        .bind("owner", "other-conversation", "turn-other", None)
        .emit("turn_start", json!({}));
    flush(&first);
    drop(DiagnosticLogGuard(first.clone()));
    let second = DiagnosticStore::open(root);
    flush(&second);
    let result = collect_from(Some(second), "owner", "conversation", None);
    assert_eq!(result.status, "complete", "{result:?}");
    assert_eq!(result.events.len(), 2);
    let serialized = serde_json::to_string(&result).unwrap();
    assert!(!serialized.contains("secret-"));
    assert!(!serialized.contains("owner_id"));
    assert!(result.events.iter().all(|event| event["source_run_id"] == first.run_id));
    assert_eq!(
        collect_from(Some(first), "intruder", "conversation", None).status,
        "unavailable"
    );
}

#[test]
fn bad_tail_unknown_version_and_unfinished_request_report_partial() {
    let temp = tempdir().unwrap();
    let store = DiagnosticStore::open(temp.path().into());
    let scope = store.bind("owner", "conversation", "turn-1", None);
    scope.emit("turn_start", json!({}));
    flush(&store);
    let mut unknown = store.event(None, None, &DiagnosticIdentity::default(), "source_start", json!({}));
    unknown.event.schema_version = 99;
    let mut bytes = serde_json::to_vec(&unknown).unwrap();
    bytes.extend_from_slice(b"\n{\"broken\":");
    fs::write(temp.path().join("diagnostic-corrupt.jsonl"), bytes).unwrap();
    let result = collect_from(Some(store), "owner", "conversation", None);
    assert_eq!(result.status, "partial", "{result:?}");
    let reasons = &result.coverage["reasons"];
    assert!(
        reasons
            .as_array()
            .unwrap()
            .iter()
            .any(|reason| reason == "unknown_schema")
    );
    assert!(
        reasons
            .as_array()
            .unwrap()
            .iter()
            .any(|reason| reason == "truncated_tail")
    );
    assert!(
        reasons
            .as_array()
            .unwrap()
            .iter()
            .any(|reason| reason == "incomplete_requests")
    );
}

#[test]
fn adapter_merge_uses_only_trusted_attempts_and_strips_payloads_again() {
    let temp = tempdir().unwrap();
    let store = DiagnosticStore::open(temp.path().join("core"));
    let adapter = temp.path().join("adapter");
    fs::create_dir_all(&adapter).unwrap();
    let scope = store.bind("owner", "conversation", "turn-1", None);
    scope.emit("turn_start", json!({"provider": "baitong"}));
    let attempt = scope.generation("generation-1".into(), 1, "normal").attempt(1);
    attempt.emit("attempt_start", json!({}));
    attempt.emit("attempt_end", json!({"termination": "completed"}));
    scope.emit("turn_end", json!({"termination": "completed"}));
    flush(&store);
    let mut own = store.event(None, None, &attempt.identity, "adapter_end", json!({}));
    own.event.source = "adapter".into();
    own.event.fields = json!({"cookie": "secret-cookie", "http_status": 200});
    let mut foreign = own.clone();
    foreign.event.source_seq += 1;
    foreign.event.identity.transport_attempt_id = Some("foreign-1".into());
    let bytes = format!(
        "{}\n{}\n",
        serde_json::to_string(&own).unwrap(),
        serde_json::to_string(&foreign).unwrap()
    );
    fs::write(adapter.join("diagnostic-adapter.jsonl"), bytes).unwrap();
    let result = collect_from(Some(store), "owner", "conversation", Some(&adapter));
    assert_eq!(result.status, "partial", "{result:?}");
    assert!(
        result.coverage["reasons"]
            .as_array()
            .unwrap()
            .iter()
            .any(|reason| reason == "source_manifest_missing")
    );
    assert_eq!(
        result
            .events
            .iter()
            .filter(|event| event["source"] == "adapter")
            .count(),
        1
    );
    assert!(!serde_json::to_string(&result).unwrap().contains("secret-cookie"));
}

#[test]
fn rotation_prunes_only_dedicated_regular_files_and_keeps_segment_manifest() {
    let temp = tempdir().unwrap();
    let store = DiagnosticStore::open(temp.path().join("core"));
    flush(&store);
    let header = store.event(
        None,
        None,
        &DiagnosticIdentity::default(),
        "source_start",
        json!({"version": "test"}),
    );
    let mut writer = SegmentWriter {
        root: temp.path().join("isolated"),
        run_id: "test-run".into(),
        part: 0,
        file: None,
        bytes: 0,
        opened: Instant::now(),
        headers: vec![header.clone()],
    };
    writer.ensure_file().unwrap();
    fs::write(writer.root.join("keep-user-data.jsonl"), b"user-data").unwrap();
    writer.bytes = FILE_LIMIT;
    writer.append(&header).unwrap();
    writer.opened = Instant::now() - Duration::from_secs(86401);
    writer.append(&header).unwrap();
    let files = snapshot(&writer.root, None).unwrap();
    assert_eq!(files.len(), 3);
    for file in files {
        assert!(fs::read_to_string(file.path).unwrap().contains("source_start"));
    }
    let oversized = writer.root.join("diagnostic-old.jsonl");
    let file = File::create(&oversized).unwrap();
    file.set_len(TOTAL_LIMIT).unwrap();
    drop(file);
    writer.prune(4096).unwrap();
    assert!(!oversized.exists());
    assert_eq!(
        fs::read(writer.root.join("keep-user-data.jsonl")).unwrap(),
        b"user-data"
    );
}

#[test]
fn write_failure_is_visible_and_does_not_fail_model_recording() {
    let temp = tempdir().unwrap();
    let occupied = temp.path().join("occupied");
    fs::write(&occupied, b"occupied").unwrap();
    let store = DiagnosticStore::open(occupied);
    store
        .bind("owner", "conversation", "turn-1", None)
        .emit("turn_start", json!({}));
    flush(&store);
    let result = collect_from(Some(store), "owner", "conversation", None);
    assert_eq!(result.status, "unavailable");
    assert!(result.coverage["writeFailures"].as_u64().unwrap() > 0);
    assert!(
        result.coverage["reasons"]
            .as_array()
            .unwrap()
            .iter()
            .any(|reason| reason == "write_failed")
    );
}

#[test]
fn export_limits_and_degraded_writer_state_are_explicit() {
    let temp = tempdir().unwrap();
    let store = DiagnosticStore::open(temp.path().join("core"));
    flush(&store);
    let path = store.root.join("diagnostic-export-fixture.jsonl");
    let mut file = File::create(&path).unwrap();
    for index in 0..5200 {
        let record = store.event(
            Some("owner"),
            Some("conversation"),
            &DiagnosticIdentity::default(),
            "auth_snapshot",
            json!({"cookie_state": "unknown", "network_bytes": index}),
        );
        serde_json::to_writer(&mut file, &record).unwrap();
        file.write_all(b"\n").unwrap();
    }
    drop(file);
    store.dropped.store(3, Ordering::Relaxed);
    let started = Instant::now();
    let result = collect_from(Some(store), "owner", "conversation", None);
    assert_eq!(result.status, "partial");
    assert_eq!(result.events.len(), EVENT_LIMIT);
    assert_eq!(result.events[0]["fields"]["network_bytes"], 200);
    assert_eq!(result.events.last().unwrap()["fields"]["network_bytes"], 5199);
    assert!(result.coverage["returnedBytes"].as_u64().unwrap() <= EXPORT_LIMIT as u64);
    let reasons = result.coverage["reasons"].as_array().unwrap();
    assert!(reasons.iter().any(|reason| reason == "export_truncated"));
    assert!(reasons.iter().any(|reason| reason == "queue_dropped"));
    assert!(started.elapsed() < Duration::from_secs(4));
}

#[test]
fn expired_events_are_filtered_even_in_recently_modified_file() {
    let temp = tempdir().unwrap();
    let store = DiagnosticStore::open(temp.path().into());
    flush(&store);
    let mut record = store.event(
        Some("owner"),
        Some("conversation"),
        &DiagnosticIdentity::default(),
        "auth_snapshot",
        json!({"cookie_state": "unknown"}),
    );
    record.event.timestamp = (Utc::now() - chrono::Duration::days(8)).to_rfc3339();
    fs::write(
        store.root.join("diagnostic-expired.jsonl"),
        format!("{}\n", serde_json::to_string(&record).unwrap()),
    )
    .unwrap();
    let result = collect_from(Some(store), "owner", "conversation", None);
    assert_eq!(result.status, "unavailable");
    assert!(result.events.is_empty());
}

#[test]
fn complete_wire_response_including_manifests_stays_within_export_limit() {
    let names: Vec<_> = (0..24).map(|index| format!("{index:02}{}", "x".repeat(62))).collect();
    let fields = json!({"selected_skills": names, "resolvable_skills": names});
    let events: Vec<_> = (0..3000)
        .map(|index| {
            json!({
                "source": "core", "source_run_id": "run", "source_seq": index,
                "timestamp": (Utc::now() + chrono::Duration::microseconds(index)).to_rfc3339(),
                "event": "agent_snapshot", "identity": {"backend_turn_id": "turn"}, "fields": fields,
            })
        })
        .collect();
    let report = ConversationRuntimeDiagnosticsResponse {
        schema_version: 1,
        status: "complete".into(),
        collected_at: Utc::now().to_rfc3339(),
        snapshot_cutoff: Utc::now().to_rfc3339(),
        coverage: json!({"reasons": [], "sourceWindows": vec![json!({"sourceRunId": "x".repeat(128)}); 4000],
            "sources": [{"snapshotByteEnds": vec![4096; 10000]}]}),
        components: vec![json!({"component": "aioncore", "version": "v".repeat(128)}); 4000],
        events,
    };
    assert!(serde_json::to_vec(&report).unwrap().len() > EXPORT_LIMIT);
    let result = bound_response(report);
    assert_eq!(result.status, "partial");
    assert!(serde_json::to_vec(&result).unwrap().len() <= EXPORT_LIMIT);
    assert!(result.events.len() < 3000);
    assert_eq!(result.events.last().unwrap()["source_seq"], 2999);
    assert!(
        result.coverage["reasons"]
            .as_array()
            .unwrap()
            .iter()
            .any(|reason| reason == "metadata_truncated")
    );
}

#[test]
fn recovered_writer_health_survives_normal_restart() {
    let temp = tempdir().unwrap();
    let root = temp.path().join("diagnostics");
    fs::write(&root, b"occupied diagnostic directory").unwrap();
    let first = DiagnosticStore::open(root.clone());
    let scope = first.bind("owner", "conversation", "turn-recovered", None);
    scope.emit("turn_start", json!({}));
    flush(&first);
    assert!(first.failed.load(Ordering::Relaxed) > 0);
    fs::remove_file(&root).unwrap();
    fs::create_dir_all(&root).unwrap();
    scope.emit("turn_start", json!({}));
    scope.emit("turn_end", json!({"termination": "completed"}));
    flush(&first);
    drop(DiagnosticLogGuard(first));
    let second = DiagnosticStore::open(root);
    let result = collect_from(Some(second), "owner", "conversation", None);
    assert_eq!(
        result.status, "partial",
        "historical writer health must survive restart: {result:?}"
    );
    assert!(
        result.coverage["reasons"]
            .as_array()
            .unwrap()
            .contains(&json!("write_failed"))
    );
}

#[test]
fn source_end_preserves_loss_counters_after_the_last_request() {
    let temp = tempdir().unwrap();
    let root = temp.path().join("diagnostics");
    let first = DiagnosticStore::open(root.clone());
    let scope = first.bind("owner", "conversation", "turn-closed", None);
    scope.emit("turn_start", json!({}));
    scope.emit("turn_end", json!({"termination": "completed"}));
    flush(&first);
    // Model counters changing after the last request; only source_end can preserve them.
    first.failed.store(1, Ordering::Relaxed);
    first.dropped.store(2, Ordering::Relaxed);
    drop(DiagnosticLogGuard(first));
    let second = DiagnosticStore::open(root);
    let result = collect_from(Some(second), "owner", "conversation", None);
    let reasons = result.coverage["reasons"].as_array().unwrap();
    assert_eq!(result.status, "partial");
    assert!(reasons.contains(&json!("write_failed")));
    assert!(reasons.contains(&json!("queue_dropped")));
}

#[test]
fn client_version_is_a_historical_component_even_when_the_exporting_app_changes() {
    for expected in [Some("3.1.3"), None] {
        let temp = tempdir().unwrap();
        let root = temp.path().join("diagnostics");
        let first = DiagnosticStore::open_for_app(root.clone(), expected);
        let scope = first.bind("owner", "conversation", "turn-version", None);
        scope.emit("turn_start", json!({}));
        scope.emit("turn_end", json!({"termination": "completed"}));
        flush(&first);
        drop(DiagnosticLogGuard(first));
        let second = DiagnosticStore::open_for_app(root, Some("9.9.9"));
        let result = collect_from(Some(second), "owner", "conversation", None);
        let client = result
            .components
            .iter()
            .find(|component| component["fields"]["component"] == "aionui")
            .unwrap();
        assert_eq!(client["fields"]["version"], expected.unwrap_or("unknown"));
    }
}
