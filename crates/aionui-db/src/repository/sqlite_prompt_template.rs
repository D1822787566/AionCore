use super::prompt_template::{IPromptTemplateRepository, PromptStoreError as Error};
use crate::models::{ClientPreference, PromptCacheRow, PromptFavoriteRow, PromptPersonalRow};
use sqlx::SqlitePool;

const MAX_REVISION: i64 = 9_007_199_254_740_991;
#[derive(Clone)]
pub struct SqlitePromptTemplateRepository {
    pool: SqlitePool,
}
impl SqlitePromptTemplateRepository {
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }
}
fn content_size(row: &PromptPersonalRow) -> Result<usize, Error> {
    let tags: Vec<String> = serde_json::from_str(&row.tags_json).map_err(|_| Error::Corrupt)?;
    Ok(
        serde_json::to_vec(&serde_json::json!({"name":row.name,"tags":tags,"body":row.body}))
            .map_err(|_| Error::Corrupt)?
            .len(),
    )
}
async fn check_source(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    user: &str,
    fingerprint: &str,
) -> Result<(), Error> {
    let preferences: Vec<ClientPreference> = sqlx::query_as(
        "SELECT * FROM client_preferences WHERE user_id=? AND key IN ('capabilityFactory.url','capabilityFactory.state') ORDER BY key")
        .bind(user).fetch_all(&mut **tx).await?;
    if serde_json::to_string(&preferences).map_err(|_| Error::Corrupt)? != fingerprint {
        return Err(Error::SourceChanged);
    }
    Ok(())
}
#[async_trait::async_trait]
impl IPromptTemplateRepository for SqlitePromptTemplateRepository {
    async fn list_personal(&self, user: &str) -> Result<Vec<PromptPersonalRow>, Error> {
        Ok(
            sqlx::query_as("SELECT * FROM prompt_template_personal WHERE user_id=? ORDER BY updated_at DESC,id ASC")
                .bind(user)
                .fetch_all(&self.pool)
                .await?,
        )
    }
    async fn get_personal(&self, user: &str, id: &str) -> Result<PromptPersonalRow, Error> {
        sqlx::query_as("SELECT * FROM prompt_template_personal WHERE user_id=? AND id=?")
            .bind(user)
            .bind(id)
            .fetch_optional(&self.pool)
            .await?
            .ok_or(Error::NotFound)
    }
    async fn put_personal(
        &self,
        mut row: PromptPersonalRow,
        expected: Option<i64>,
    ) -> Result<PromptPersonalRow, Error> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let existing: Option<PromptPersonalRow> =
            sqlx::query_as("SELECT * FROM prompt_template_personal WHERE user_id=? AND id=?")
                .bind(&row.user_id)
                .bind(&row.id)
                .fetch_optional(&mut *tx)
                .await?;
        match (expected, existing) {
            (Some(rev), Some(old)) => {
                if old.revision != rev {
                    return Err(Error::Conflict(old.revision));
                }
                if rev >= MAX_REVISION {
                    return Err(Error::Limit);
                }
                row.revision = rev + 1;
                row.created_at = old.created_at;
                row.origin_json = old.origin_json;
            }
            (Some(_), None) => return Err(Error::NotFound),
            (None, Some(old)) => return Err(Error::Conflict(old.revision)),
            (None, None) => row.revision = 1,
        }
        let rows: Vec<PromptPersonalRow> = sqlx::query_as("SELECT * FROM prompt_template_personal WHERE user_id=?")
            .bind(&row.user_id)
            .fetch_all(&mut *tx)
            .await?;
        if expected.is_none() && rows.len() >= 1000 {
            return Err(Error::Limit);
        }
        let mut size = content_size(&row)?;
        for old in rows.iter().filter(|old| old.id != row.id) {
            size += content_size(old)?;
        }
        if size > 16_777_216 {
            return Err(Error::Limit);
        }
        if let Some(rev) = expected {
            let changed = sqlx::query("UPDATE prompt_template_personal SET name=?,tags_json=?,body=?,revision=?,updated_at=? WHERE user_id=? AND id=? AND revision=?")
                .bind(&row.name).bind(&row.tags_json).bind(&row.body).bind(row.revision).bind(&row.updated_at)
                .bind(&row.user_id).bind(&row.id).bind(rev).execute(&mut *tx).await?;
            if changed.rows_affected() != 1 {
                return Err(Error::Conflict(rev));
            }
        } else {
            sqlx::query("INSERT INTO prompt_template_personal VALUES (?,?,?,?,?,?,?,?,?)")
                .bind(&row.user_id)
                .bind(&row.id)
                .bind(&row.name)
                .bind(&row.tags_json)
                .bind(&row.body)
                .bind(row.revision)
                .bind(&row.origin_json)
                .bind(&row.created_at)
                .bind(&row.updated_at)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(row)
    }
    async fn delete_personal(&self, user: &str, id: &str, expected: i64) -> Result<(), Error> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let revision: Option<i64> =
            sqlx::query_scalar("SELECT revision FROM prompt_template_personal WHERE user_id=? AND id=?")
                .bind(user)
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?;
        let revision = revision.ok_or(Error::NotFound)?;
        if expected != revision {
            return Err(Error::Conflict(revision));
        }
        sqlx::query("DELETE FROM prompt_template_personal WHERE user_id=? AND id=? AND revision=?")
            .bind(user)
            .bind(id)
            .bind(expected)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }
    async fn list_favorites(&self, user: &str) -> Result<Vec<PromptFavoriteRow>, Error> {
        Ok(sqlx::query_as(
            "SELECT * FROM prompt_template_favorites WHERE user_id=? ORDER BY created_at DESC,favorite_id ASC",
        )
        .bind(user)
        .fetch_all(&self.pool)
        .await?)
    }
    async fn add_favorite(&self, row: PromptFavoriteRow, source_fingerprint: &str) -> Result<PromptFavoriteRow, Error> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        check_source(&mut tx, &row.user_id, source_fingerprint).await?;
        let old: Option<PromptFavoriteRow> = sqlx::query_as(
            "SELECT * FROM prompt_template_favorites WHERE user_id=? AND source_url=? AND template_id=?",
        )
        .bind(&row.user_id)
        .bind(&row.source_url)
        .bind(&row.template_id)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(old) = old {
            return Ok(old);
        }
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM prompt_template_favorites WHERE user_id=?")
            .bind(&row.user_id)
            .fetch_one(&mut *tx)
            .await?;
        if count >= 1000 {
            return Err(Error::Limit);
        }
        sqlx::query("INSERT INTO prompt_template_favorites VALUES (?,?,?,?,?,?)")
            .bind(&row.user_id)
            .bind(&row.favorite_id)
            .bind(&row.source_url)
            .bind(&row.template_id)
            .bind(&row.last_known_name)
            .bind(&row.created_at)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(row)
    }
    async fn delete_favorite(&self, user: &str, id: &str) -> Result<(), Error> {
        let result = sqlx::query("DELETE FROM prompt_template_favorites WHERE user_id=? AND favorite_id=?")
            .bind(user)
            .bind(id)
            .execute(&self.pool)
            .await?;
        if result.rows_affected() == 0 {
            return Err(Error::NotFound);
        }
        Ok(())
    }
    async fn cache(&self, user: &str) -> Result<PromptCacheRow, Error> {
        Ok(sqlx::query_as("SELECT * FROM prompt_template_cache WHERE user_id=?")
            .bind(user)
            .fetch_optional(&self.pool)
            .await?
            .unwrap_or_else(|| PromptCacheRow {
                user_id: user.into(),
                ..Default::default()
            }))
    }
    async fn save_cache(&self, row: PromptCacheRow, source_fingerprint: &str) -> Result<(), Error> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        check_source(&mut tx, &row.user_id, source_fingerprint).await?;
        if let (Some(source), Some(snapshot)) = (&row.snapshot_source_url, &row.snapshot_json)
            && let Ok(snapshot) = serde_json::from_str::<serde_json::Value>(snapshot)
            && let Some(items) = snapshot["items"].as_array()
        {
            for item in items {
                if let (Some(id), Some(name)) = (item["id"].as_str(), item["name"].as_str()) {
                    sqlx::query("UPDATE prompt_template_favorites SET last_known_name=? WHERE user_id=? AND source_url=? AND template_id=?")
                        .bind(name).bind(&row.user_id).bind(source).bind(id).execute(&mut *tx).await?;
                }
            }
        }
        sqlx::query("INSERT INTO prompt_template_cache VALUES (?,?,?,?,?,?,?,?,?,?) ON CONFLICT(user_id) DO UPDATE SET snapshot_source_url=excluded.snapshot_source_url,catalog_revision=excluded.catalog_revision,etag=excluded.etag,snapshot_json=excluded.snapshot_json,snapshot_sha256=excluded.snapshot_sha256,last_success_at=excluded.last_success_at,last_attempt_source_url=excluded.last_attempt_source_url,last_attempt_at=excluded.last_attempt_at,last_error_code=excluded.last_error_code")
            .bind(&row.user_id).bind(&row.snapshot_source_url).bind(row.catalog_revision).bind(&row.etag)
            .bind(&row.snapshot_json).bind(&row.snapshot_sha256).bind(&row.last_success_at)
            .bind(&row.last_attempt_source_url).bind(&row.last_attempt_at).bind(&row.last_error_code)
            .execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }
}
