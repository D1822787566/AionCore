use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptContent {
    pub name: String,
    #[serde(default)]
    pub tags: Vec<String>,
    pub body: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PromptOrigin {
    pub source_url: String,
    pub template_id: String,
    pub published_revision: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PublicPromptTemplate {
    pub id: String,
    #[serde(flatten)]
    pub content: PromptContent,
    pub published_revision: u64,
    pub published_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptCatalog {
    pub schema_version: u64,
    pub catalog_revision: u64,
    pub items: Vec<PublicPromptTemplate>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersonalPromptTemplate {
    pub id: String,
    #[serde(flatten)]
    pub content: PromptContent,
    pub revision: i64,
    pub origin: Option<PromptOrigin>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PromptPersonalWrite {
    pub name: String,
    #[serde(default)]
    pub tags: Vec<String>,
    pub body: String,
    pub origin: Option<PromptOrigin>,
    pub expected_revision: Option<i64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PromptPersonalCreate {
    pub name: String,
    #[serde(default)]
    pub tags: Vec<String>,
    pub body: String,
    pub origin: Option<PromptOrigin>,
}
impl From<PromptPersonalCreate> for PromptPersonalWrite {
    fn from(value: PromptPersonalCreate) -> Self {
        Self {
            name: value.name,
            tags: value.tags,
            body: value.body,
            origin: value.origin,
            expected_revision: None,
        }
    }
}
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PromptPersonalUpdate {
    pub name: String,
    #[serde(default)]
    pub tags: Vec<String>,
    pub body: String,
    pub expected_revision: i64,
}
impl From<PromptPersonalUpdate> for PromptPersonalWrite {
    fn from(value: PromptPersonalUpdate) -> Self {
        Self {
            name: value.name,
            tags: value.tags,
            body: value.body,
            origin: None,
            expected_revision: Some(value.expected_revision),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PromptRevisionRequest {
    pub expected_revision: i64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PromptFavoriteRequest {
    pub template_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PromptSyncRequest {}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptPublicState {
    pub source_url: Option<String>,
    pub schema_version: u64,
    pub catalog_revision: u64,
    pub items: Vec<PublicPromptTemplate>,
    pub cache_available: bool,
    pub stale: bool,
    pub syncing: bool,
    pub refresh_recommended: bool,
    pub last_success_at: Option<String>,
    pub last_attempt_at: Option<String>,
    pub last_error_code: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptFavorite {
    pub favorite_id: String,
    pub source_url: String,
    pub template_id: String,
    pub last_known_name: String,
    pub availability: String,
    pub template: Option<PublicPromptTemplate>,
}

#[derive(Debug, Serialize)]
pub struct PromptPersonalResponse {
    pub template: PersonalPromptTemplate,
}
#[derive(Debug, Serialize)]
pub struct PromptPersonalList {
    pub templates: Vec<PersonalPromptTemplate>,
}
#[derive(Debug, Serialize)]
pub struct PromptFavoritesList {
    pub favorites: Vec<PromptFavorite>,
}
#[derive(Debug, Serialize)]
pub struct PromptFavoriteResponse {
    pub favorite: PromptFavorite,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptTemplatesChanged {
    #[serde(rename = "user_id")]
    pub user_id: String,
    pub scope: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub catalog_revision: Option<u64>,
}
