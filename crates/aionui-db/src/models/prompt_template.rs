#[derive(Debug, Clone, sqlx::FromRow)]
pub struct PromptPersonalRow {
    pub user_id: String,
    pub id: String,
    pub name: String,
    pub tags_json: String,
    pub body: String,
    pub revision: i64,
    pub origin_json: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct PromptFavoriteRow {
    pub user_id: String,
    pub favorite_id: String,
    pub source_url: String,
    pub template_id: String,
    pub last_known_name: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Default, sqlx::FromRow)]
pub struct PromptCacheRow {
    pub user_id: String,
    pub snapshot_source_url: Option<String>,
    pub catalog_revision: Option<i64>,
    pub etag: Option<String>,
    pub snapshot_json: Option<String>,
    pub snapshot_sha256: Option<String>,
    pub last_success_at: Option<String>,
    pub last_attempt_source_url: Option<String>,
    pub last_attempt_at: Option<String>,
    pub last_error_code: Option<String>,
}
