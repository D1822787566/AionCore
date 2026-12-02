use serde::{Deserialize, Serialize};

use crate::ConversationMcpStatus;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityKind {
    Skill,
    Mcp,
}

/// A user-selected capability attached to a UTF-16 range of the message text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityMention {
    pub kind: CapabilityKind,
    pub key: String,
    pub start: usize,
    pub end: usize,
}

/// Persisted send-time identity and the observed execution result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityToolCall {
    pub tool: String,
    pub status: String,
}

/// A receipt describes preparation separately from observed MCP calls.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityReceipt {
    #[serde(flatten)]
    pub mention: CapabilityMention,
    pub name: String,
    pub temporary: bool,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub calls: Vec<CapabilityToolCall>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConversationCapabilitiesResponse {
    pub revision: u64,
    pub skill_ids: Vec<String>,
    pub mcp_ids: Vec<String>,
    pub mcp_statuses: Vec<ConversationMcpStatus>,
    pub supports_session_update: bool,
    pub supports_turn_selection: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unsupported_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct UpdateConversationCapabilitiesRequest {
    pub expected_revision: u64,
    #[serde(default)]
    pub skill_ids: Option<Vec<String>>,
    #[serde(default)]
    pub mcp_ids: Option<Vec<String>>,
}
