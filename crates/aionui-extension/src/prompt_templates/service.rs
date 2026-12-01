use aionui_api_types::{WebSocketMessage, prompt_templates::*};
use aionui_db::models::{PromptCacheRow, PromptFavoriteRow, PromptPersonalRow};
use aionui_db::{IClientPreferenceRepository, IPromptTemplateRepository, IUserRepository, PromptStoreError};
use aionui_realtime::EventBroadcaster;
use chrono::Utc;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::sync::Mutex;
use tokio::time::Instant;

const MAX_REVISION: u64 = 9_007_199_254_740_991;
const CATALOG_LIMIT: usize = 8_388_608;
const PERIOD: Duration = Duration::from_secs(1800);
const SOURCE_KEYS: &[&str] = &["capabilityFactory.url", "capabilityFactory.state"];

#[derive(Debug, Clone, thiserror::Error)]
#[error("{code}")]
pub struct PromptError {
    pub status: u16,
    pub code: &'static str,
    pub details: Option<serde_json::Value>,
}
impl PromptError {
    pub fn new(status: u16, code: &'static str) -> Self {
        Self {
            status,
            code,
            details: None,
        }
    }
}
impl From<PromptStoreError> for PromptError {
    fn from(error: PromptStoreError) -> Self {
        match error {
            PromptStoreError::NotFound => Self::new(404, "PROMPT_TEMPLATE_NOT_FOUND"),
            PromptStoreError::Conflict(current) => Self {
                status: 409,
                code: "PROMPT_REVISION_CONFLICT",
                details: Some(json!({"currentRevision": current})),
            },
            PromptStoreError::Limit => Self::new(413, "PROMPT_LIMIT_EXCEEDED"),
            PromptStoreError::SourceChanged => Self::new(400, "INVALID_PROMPT_SOURCE"),
            _ => Self::new(503, "PROMPT_STORAGE_UNAVAILABLE"),
        }
    }
}
type Result<T> = std::result::Result<T, PromptError>;
fn invalid() -> PromptError {
    PromptError::new(400, "INVALID_PROMPT_TEMPLATE")
}
fn catalog_error() -> PromptError {
    PromptError::new(502, "INVALID_PROMPT_CATALOG")
}
fn now() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}
fn hash(value: &str) -> String {
    hex::encode(Sha256::digest(value.as_bytes()))
}
pub fn valid_id(id: &str) -> bool {
    uuid::Uuid::parse_str(id).is_ok_and(|parsed| parsed.get_version_num() == 4 && parsed.to_string() == id)
}
pub fn validate_content(mut content: PromptContent) -> Result<PromptContent> {
    content.name = content.name.trim().to_owned();
    if content.name.is_empty()
        || content.name.chars().count() > 120
        || content.body.trim().is_empty()
        || content.tags.len() > 8
    {
        return Err(invalid());
    }
    if content.body.len() > 65_536 {
        return Err(PromptError::new(413, "PROMPT_LIMIT_EXCEEDED"));
    }
    let mut seen = HashSet::new();
    for tag in &mut content.tags {
        *tag = tag.trim().to_owned();
        if tag.is_empty() || tag.chars().count() > 32 || !seen.insert(tag.clone()) {
            return Err(invalid());
        }
    }
    Ok(content)
}
pub fn normalize_source(raw: &str) -> Result<String> {
    let mut url = reqwest::Url::parse(raw.trim()).map_err(|_| PromptError::new(400, "INVALID_PROMPT_SOURCE"))?;
    if !["http", "https"].contains(&url.scheme())
        || !url.username().is_empty()
        || url.password().is_some()
        || url.host_str().is_none()
    {
        return Err(PromptError::new(400, "INVALID_PROMPT_SOURCE"));
    }
    url.set_query(None);
    url.set_fragment(None);
    Ok(url.as_str().trim_end_matches('/').to_owned())
}
fn personal(row: PromptPersonalRow) -> Result<PersonalPromptTemplate> {
    let content = validate_content(PromptContent {
        name: row.name,
        tags: serde_json::from_str(&row.tags_json).map_err(|_| PromptError::new(503, "PROMPT_STORAGE_UNAVAILABLE"))?,
        body: row.body,
    })
    .map_err(|_| PromptError::new(503, "PROMPT_STORAGE_UNAVAILABLE"))?;
    Ok(PersonalPromptTemplate {
        id: row.id,
        content,
        revision: row.revision,
        origin: row
            .origin_json
            .map(|value| serde_json::from_str(&value))
            .transpose()
            .map_err(|_| PromptError::new(503, "PROMPT_STORAGE_UNAVAILABLE"))?,
        created_at: row.created_at,
        updated_at: row.updated_at,
    })
}
pub fn parse_catalog(text: &str) -> Result<PromptCatalog> {
    if text.len() > CATALOG_LIMIT {
        return Err(catalog_error());
    }
    let raw: serde_json::Value = serde_json::from_str(text).map_err(|_| catalog_error())?;
    if !raw["items"]
        .as_array()
        .is_some_and(|items| items.iter().all(|item| item.get("tags").is_some()))
    {
        return Err(catalog_error());
    }
    let catalog: PromptCatalog = serde_json::from_value(raw).map_err(|_| catalog_error())?;
    if catalog.schema_version != 1 || catalog.catalog_revision > MAX_REVISION || catalog.items.len() > 1000 {
        return Err(catalog_error());
    }
    let mut ids = HashSet::new();
    for item in &catalog.items {
        if !valid_id(&item.id)
            || !ids.insert(&item.id)
            || item.published_revision == 0
            || item.published_revision > MAX_REVISION
            || chrono::DateTime::parse_from_rfc3339(&item.published_at).is_err()
            || validate_content(item.content.clone()).is_err()
        {
            return Err(catalog_error());
        }
    }
    Ok(catalog)
}
fn cached(row: &PromptCacheRow, source: &str) -> Option<PromptCatalog> {
    if row.snapshot_source_url.as_deref() != Some(source) {
        return None;
    }
    let text = row.snapshot_json.as_ref()?;
    if row.snapshot_sha256.as_deref() != Some(hash(text).as_str()) {
        return None;
    }
    parse_catalog(text).ok()
}

#[derive(Default)]
struct UserSync {
    lock: Mutex<()>,
    epoch: AtomicU64,
    running: AtomicBool,
    last: Mutex<Option<(String, Option<PromptError>)>>,
}
pub struct PromptTemplateService {
    repo: Arc<dyn IPromptTemplateRepository>,
    preferences: Arc<dyn IClientPreferenceRepository>,
    events: Arc<dyn EventBroadcaster>,
    http: reqwest::Client,
    users: Mutex<HashMap<String, Arc<UserSync>>>,
}
impl PromptTemplateService {
    pub fn new(
        repo: Arc<dyn IPromptTemplateRepository>,
        preferences: Arc<dyn IClientPreferenceRepository>,
        events: Arc<dyn EventBroadcaster>,
    ) -> std::result::Result<Self, String> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(3))
            .timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| "prompt HTTP client initialization failed".to_string())?;
        Ok(Self {
            repo,
            preferences,
            events,
            http,
            users: Mutex::new(HashMap::new()),
        })
    }
    async fn user(&self, user: &str) -> Arc<UserSync> {
        self.users.lock().await.entry(user.to_owned()).or_default().clone()
    }
    async fn source(&self, user: &str) -> Result<(Option<String>, String)> {
        let preferences = self
            .preferences
            .get_by_keys(user, SOURCE_KEYS)
            .await
            .map_err(|_| PromptError::new(503, "PROMPT_STORAGE_UNAVAILABLE"))?;
        let fingerprint = serde_json::to_string(&preferences).map_err(|_| invalid())?;
        let current = preferences.iter().find(|row| row.key == SOURCE_KEYS[0]);
        let raw = if let Some(current) = current {
            serde_json::from_str::<String>(&current.value)
                .map_err(|_| PromptError::new(400, "INVALID_PROMPT_SOURCE"))?
        } else if let Some(legacy) = preferences.iter().find(|row| row.key == SOURCE_KEYS[1]) {
            serde_json::from_str::<serde_json::Value>(&legacy.value)
                .ok()
                .and_then(|state| state.get("url").and_then(|url| url.as_str()).map(str::to_owned))
                .unwrap_or_default()
        } else {
            String::new()
        };
        let source = if raw.trim().is_empty() {
            None
        } else {
            Some(normalize_source(&raw)?)
        };
        Ok((source, fingerprint))
    }
    fn changed(&self, user: &str, scope: &str, source_url: Option<String>, catalog_revision: Option<u64>) {
        let payload = PromptTemplatesChanged {
            user_id: user.to_owned(),
            scope: scope.to_owned(),
            source_url,
            catalog_revision,
        };
        self.events.broadcast(WebSocketMessage::new(
            "promptTemplates.changed",
            serde_json::to_value(payload).unwrap_or_default(),
        ));
    }
    pub async fn public(&self, user: &str) -> Result<PromptPublicState> {
        let (source, fingerprint) = self.source(user).await?;
        let row = self.repo.cache(user).await?;
        let slot = self.user(user).await;
        let checked = slot
            .last
            .lock()
            .await
            .as_ref()
            .is_some_and(|(value, _)| value == &fingerprint);
        let catalog = source.as_deref().and_then(|source| cached(&row, source));
        let same_attempt = source.is_some() && row.last_attempt_source_url == source;
        let error = if source.is_some()
            && row.snapshot_source_url == source
            && row.snapshot_json.is_some()
            && catalog.is_none()
        {
            Some("INVALID_PROMPT_CATALOG".to_owned())
        } else if same_attempt {
            row.last_error_code.clone()
        } else {
            None
        };
        let fresh = catalog.is_some()
            && checked
            && error.is_none()
            && row
                .last_success_at
                .as_ref()
                .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
                .is_some_and(|time| (0..1800).contains(&(Utc::now() - time.with_timezone(&Utc)).num_seconds()));
        Ok(PromptPublicState {
            refresh_recommended: source.is_some() && !fresh,
            cache_available: catalog.is_some(),
            catalog_revision: catalog.as_ref().map_or(0, |value| value.catalog_revision),
            items: catalog.map_or_else(Vec::new, |value| value.items),
            schema_version: 1,
            stale: !fresh,
            syncing: slot.running.load(Ordering::SeqCst),
            last_success_at: if row.snapshot_source_url == source && source.is_some() {
                row.last_success_at
            } else {
                None
            },
            last_attempt_at: if same_attempt { row.last_attempt_at } else { None },
            last_error_code: error,
            source_url: source,
        })
    }
    pub async fn sync(&self, user: &str, startup: bool) -> Result<PromptPublicState> {
        let slot = self.user(user).await;
        let epoch = slot.epoch.load(Ordering::SeqCst);
        let _guard = slot.lock.lock().await;
        let (source, fingerprint) = self.source(user).await?;
        let Some(source) = source else {
            return if startup {
                self.public(user).await
            } else {
                Err(PromptError::new(400, "INVALID_PROMPT_SOURCE"))
            };
        };
        let merged = {
            let last = slot.last.lock().await;
            last.as_ref()
                .filter(|(previous, _)| {
                    previous == &fingerprint && (startup || slot.epoch.load(Ordering::SeqCst) != epoch)
                })
                .map(|(_, error)| error.clone())
        };
        if let Some(error) = merged {
            if let Some(error) = error {
                return Err(error);
            }
            return self.public(user).await;
        }
        let previous = self.repo.cache(user).await?;
        if previous.last_attempt_source_url.as_deref() != Some(&source) {
            tracing::info!(stage = "prompt.source_changed", user_id = user, "prompt source changed");
        }
        slot.running.store(true, Ordering::SeqCst);
        self.changed(user, "sync", Some(source.clone()), None);
        let result = self.perform_sync(user, &source, &fingerprint).await;
        slot.running.store(false, Ordering::SeqCst);
        slot.epoch.fetch_add(1, Ordering::SeqCst);
        *slot.last.lock().await = Some((fingerprint, result.as_ref().err().cloned()));
        self.changed(
            user,
            if result.is_ok() { "public" } else { "sync" },
            Some(source),
            result.as_ref().ok().copied(),
        );
        if let Err(error) = result {
            tracing::warn!(
                stage = "prompt.sync",
                code = error.code,
                user_id = user,
                "prompt synchronization failed"
            );
            return Err(error);
        }
        if previous.last_error_code.is_some() {
            tracing::info!(
                stage = "prompt.sync_recovered",
                user_id = user,
                "prompt synchronization recovered"
            );
        }
        self.public(user).await
    }
    async fn perform_sync(&self, user: &str, source: &str, fingerprint: &str) -> Result<u64> {
        let mut row = self.repo.cache(user).await?;
        row.last_attempt_source_url = Some(source.to_owned());
        row.last_attempt_at = Some(now());
        self.repo.save_cache(row.clone(), fingerprint).await?;
        let result = tokio::time::timeout(Duration::from_secs(10), self.fetch(source, &row))
            .await
            .unwrap_or_else(|_| Err(PromptError::new(504, "PROMPT_SYNC_TIMEOUT")));
        match result {
            Ok((catalog, text, etag)) => {
                if row.snapshot_source_url.as_deref() == Some(source)
                    && row
                        .catalog_revision
                        .is_some_and(|old| old > catalog.catalog_revision as i64)
                {
                    tracing::info!(
                        stage = "prompt.source_reset",
                        user_id = user,
                        "prompt source revision reset"
                    );
                }
                row.snapshot_source_url = Some(source.to_owned());
                row.catalog_revision = Some(catalog.catalog_revision as i64);
                row.snapshot_sha256 = Some(hash(&text));
                row.snapshot_json = Some(text);
                row.etag = etag;
                row.last_success_at = Some(now());
                row.last_error_code = None;
                self.repo.save_cache(row, fingerprint).await?;
                Ok(catalog.catalog_revision)
            }
            Err(error) => {
                row.last_error_code = Some(error.code.to_owned());
                self.repo.save_cache(row, fingerprint).await?;
                Err(error)
            }
        }
    }
    async fn fetch(&self, source: &str, row: &PromptCacheRow) -> Result<(PromptCatalog, String, Option<String>)> {
        let health = self
            .http
            .get(format!("{source}/health"))
            .header("accept-encoding", "identity")
            .send()
            .await
            .map_err(network)?;
        check_status(health.status().as_u16())?;
        let health = read_limited(health, 65_536).await?;
        let health: serde_json::Value = serde_json::from_slice(&health).map_err(|_| catalog_error())?;
        if health["promptTemplateSchemaVersion"].as_u64() != Some(1) {
            return Err(PromptError::new(409, "PROMPT_PLATFORM_UNSUPPORTED"));
        }
        let previous = cached(row, source);
        let mut request = self
            .http
            .get(format!("{source}/api/prompt-templates/catalog"))
            .header("accept-encoding", "identity");
        if previous.is_some()
            && let Some(etag) = &row.etag
        {
            request = request.header("if-none-match", etag);
        }
        let response = request.send().await.map_err(network)?;
        if response.status().as_u16() == 304 {
            let catalog = previous.ok_or_else(catalog_error)?;
            let etag = row.etag.clone().ok_or_else(catalog_error)?;
            if response.headers().get("etag").and_then(|value| value.to_str().ok()) != Some(etag.as_str()) {
                return Err(catalog_error());
            }
            return Ok((
                catalog,
                row.snapshot_json.clone().ok_or_else(catalog_error)?,
                Some(etag),
            ));
        }
        check_status(response.status().as_u16())?;
        let etag = response
            .headers()
            .get("etag")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let bytes = read_limited(response, CATALOG_LIMIT).await?;
        let text = String::from_utf8(bytes).map_err(|_| catalog_error())?;
        let catalog = parse_catalog(&text)?;
        Ok((catalog, text, etag))
    }
    pub async fn list_personal(&self, user: &str) -> Result<Vec<PersonalPromptTemplate>> {
        self.repo.list_personal(user).await?.into_iter().map(personal).collect()
    }
    pub async fn get_personal(&self, user: &str, id: &str) -> Result<PersonalPromptTemplate> {
        if !valid_id(id) {
            return Err(invalid());
        }
        personal(self.repo.get_personal(user, id).await?)
    }
    pub async fn write_personal(
        &self,
        user: &str,
        id: Option<&str>,
        request: PromptPersonalWrite,
    ) -> Result<PersonalPromptTemplate> {
        let content = validate_content(PromptContent {
            name: request.name,
            tags: request.tags,
            body: request.body,
        })?;
        if (id.is_some()
            && !request
                .expected_revision
                .is_some_and(|rev| rev > 0 && rev <= MAX_REVISION as i64))
            || (id.is_none() && request.expected_revision.is_some())
            || id.is_some_and(|id| !valid_id(id))
            || (id.is_some() && request.origin.is_some())
        {
            return Err(invalid());
        }
        let origin = if let Some(mut origin) = request.origin {
            if !valid_id(&origin.template_id)
                || origin.published_revision == 0
                || origin.published_revision > MAX_REVISION
            {
                return Err(invalid());
            }
            origin.source_url = normalize_source(&origin.source_url)?;
            Some(serde_json::to_string(&origin).map_err(|_| invalid())?)
        } else {
            None
        };
        let at = now();
        let row = PromptPersonalRow {
            user_id: user.to_owned(),
            id: id
                .map(str::to_owned)
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
            name: content.name,
            tags_json: serde_json::to_string(&content.tags).map_err(|_| invalid())?,
            body: content.body,
            revision: 1,
            origin_json: origin,
            created_at: at.clone(),
            updated_at: at,
        };
        let result = personal(self.repo.put_personal(row, request.expected_revision).await?)?;
        self.changed(user, "personal", None, None);
        Ok(result)
    }
    pub async fn delete_personal(&self, user: &str, id: &str, expected: i64) -> Result<()> {
        if !valid_id(id) || expected < 1 || expected > MAX_REVISION as i64 {
            return Err(invalid());
        }
        self.repo.delete_personal(user, id, expected).await?;
        self.changed(user, "personal", None, None);
        Ok(())
    }
    pub async fn favorites(&self, user: &str) -> Result<Vec<PromptFavorite>> {
        let public = match self.public(user).await {
            Ok(public) => Some(public),
            Err(error) if error.code == "INVALID_PROMPT_SOURCE" => None,
            Err(error) => return Err(error),
        };
        Ok(self
            .repo
            .list_favorites(user)
            .await?
            .into_iter()
            .map(|row| {
                let same_source = public
                    .as_ref()
                    .is_some_and(|public| public.source_url.as_deref() == Some(&row.source_url));
                let item = public
                    .as_ref()
                    .filter(|_| same_source)
                    .and_then(|public| public.items.iter().find(|item| item.id == row.template_id))
                    .cloned();
                let availability = if !same_source {
                    "source_unavailable"
                } else if item.is_some() {
                    "available"
                } else if public.as_ref().is_some_and(|public| public.cache_available) {
                    "unpublished"
                } else {
                    "unknown"
                };
                PromptFavorite {
                    favorite_id: row.favorite_id,
                    source_url: row.source_url,
                    template_id: row.template_id,
                    last_known_name: item
                        .as_ref()
                        .map(|item| item.content.name.clone())
                        .unwrap_or(row.last_known_name),
                    availability: availability.to_owned(),
                    template: item,
                }
            })
            .collect())
    }
    pub async fn add_favorite(&self, user: &str, id: &str) -> Result<PromptFavorite> {
        if !valid_id(id) {
            return Err(invalid());
        }
        let (bound_source, fingerprint) = self.source(user).await?;
        let public = self.public(user).await?;
        let item = public
            .items
            .iter()
            .find(|item| item.id == id)
            .ok_or(PromptError::new(404, "PROMPT_TEMPLATE_NOT_FOUND"))?;
        let source = public
            .source_url
            .ok_or(PromptError::new(400, "INVALID_PROMPT_SOURCE"))?;
        if bound_source.as_deref() != Some(&source) {
            return Err(PromptError::new(400, "INVALID_PROMPT_SOURCE"));
        }
        let row = self
            .repo
            .add_favorite(
                PromptFavoriteRow {
                    user_id: user.to_owned(),
                    favorite_id: uuid::Uuid::new_v4().to_string(),
                    source_url: source.clone(),
                    template_id: id.to_owned(),
                    last_known_name: item.content.name.clone(),
                    created_at: now(),
                },
                &fingerprint,
            )
            .await?;
        self.changed(user, "favorites", Some(source), None);
        Ok(PromptFavorite {
            favorite_id: row.favorite_id,
            source_url: row.source_url,
            template_id: row.template_id,
            last_known_name: row.last_known_name,
            availability: "available".into(),
            template: Some(item.clone()),
        })
    }
    pub async fn delete_favorite(&self, user: &str, id: &str) -> Result<()> {
        if !valid_id(id) {
            return Err(invalid());
        }
        self.repo.delete_favorite(user, id).await?;
        self.changed(user, "favorites", None, None);
        Ok(())
    }
}
fn network(error: reqwest::Error) -> PromptError {
    if error.is_timeout() {
        PromptError::new(504, "PROMPT_SYNC_TIMEOUT")
    } else {
        PromptError::new(503, "PLATFORM_UNAVAILABLE")
    }
}
fn check_status(status: u16) -> Result<()> {
    match status {
        200 => Ok(()),
        401 | 403 => Err(PromptError::new(502, "PLATFORM_ACCESS_DENIED")),
        404 | 405 => Err(PromptError::new(409, "PROMPT_PLATFORM_UNSUPPORTED")),
        500..=599 => Err(PromptError::new(503, "PLATFORM_UNAVAILABLE")),
        _ => Err(catalog_error()),
    }
}
async fn read_limited(mut response: reqwest::Response, limit: usize) -> Result<Vec<u8>> {
    if response.content_length().is_some_and(|length| length > limit as u64)
        || response
            .headers()
            .get("content-encoding")
            .is_some_and(|value| value != "identity")
    {
        return Err(catalog_error());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(network)? {
        if bytes.len() + chunk.len() > limit {
            return Err(catalog_error());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}
pub fn spawn_prompt_template_sync(
    service: Arc<PromptTemplateService>,
    users: Arc<dyn IUserRepository>,
) -> tokio::task::JoinHandle<()> {
    tracing::info!(
        stage = "prompt.scheduler",
        interval_seconds = 1800,
        "prompt synchronization scheduler started"
    );
    let first_tick = Instant::now() + Duration::from_secs(10);
    tokio::spawn(async move {
        let mut interval = tokio::time::interval_at(first_tick, PERIOD);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut startup = true;
        loop {
            interval.tick().await;
            if let Ok(users) = users.list_users().await {
                let mut jobs = tokio::task::JoinSet::new();
                for user in users {
                    if jobs.len() >= 4 {
                        let _ = jobs.join_next().await;
                    }
                    let service = service.clone();
                    jobs.spawn(async move {
                        let _ = service.sync(&user.id, startup).await;
                    });
                }
                while jobs.join_next().await.is_some() {}
            } else {
                tracing::warn!(
                    stage = "prompt.scheduler.users",
                    "prompt scheduler could not list users"
                );
            }
            startup = false;
        }
    })
}
