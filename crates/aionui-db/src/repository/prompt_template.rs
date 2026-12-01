use crate::models::{PromptCacheRow, PromptFavoriteRow, PromptPersonalRow};

#[derive(Debug, thiserror::Error)]
pub enum PromptStoreError {
    #[error("prompt storage unavailable")]
    Storage(#[from] sqlx::Error),
    #[error("prompt data is invalid")]
    Corrupt,
    #[error("prompt template not found")]
    NotFound,
    #[error("prompt revision conflict")]
    Conflict(i64),
    #[error("prompt quota exceeded")]
    Limit,
    #[error("prompt source changed")]
    SourceChanged,
}

#[async_trait::async_trait]
pub trait IPromptTemplateRepository: Send + Sync {
    async fn list_personal(&self, user: &str) -> Result<Vec<PromptPersonalRow>, PromptStoreError>;
    async fn get_personal(&self, user: &str, id: &str) -> Result<PromptPersonalRow, PromptStoreError>;
    async fn put_personal(
        &self,
        row: PromptPersonalRow,
        expected: Option<i64>,
    ) -> Result<PromptPersonalRow, PromptStoreError>;
    async fn delete_personal(&self, user: &str, id: &str, expected: i64) -> Result<(), PromptStoreError>;
    async fn list_favorites(&self, user: &str) -> Result<Vec<PromptFavoriteRow>, PromptStoreError>;
    async fn add_favorite(
        &self,
        row: PromptFavoriteRow,
        source_fingerprint: &str,
    ) -> Result<PromptFavoriteRow, PromptStoreError>;
    async fn delete_favorite(&self, user: &str, id: &str) -> Result<(), PromptStoreError>;
    async fn cache(&self, user: &str) -> Result<PromptCacheRow, PromptStoreError>;
    async fn save_cache(&self, row: PromptCacheRow, source_fingerprint: &str) -> Result<(), PromptStoreError>;
}
