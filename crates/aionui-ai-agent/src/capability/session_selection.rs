use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use aion_agent::host_skills::{HostSkill, HostSkillContent, HostSkillReadError, HostSkillSource};
use aion_mcp::manager::McpManager;
use aion_mcp::tool_proxy::register_mcp_tools;
use aion_protocol::events::ToolCategory;
use aion_tools::Tool;
use aion_tools::registry::ToolRegistry;
use aion_types::tool::ToolResult;
use aionui_api_types::{CapabilityKind, CapabilityReceipt, CapabilityToolCall, SessionMcpServer};
use aionui_realtime::EventBroadcaster;
use async_trait::async_trait;
use serde_json::Value;

use crate::error::AgentError;
use crate::factory::aionrs::session_server_to_mcp_server_config;

/// User-scoped, already-resolved instructions supplied by the conversation service.
#[derive(Debug, Clone)]
pub struct SelectedSkillContent {
    pub name: String,
    pub root: PathBuf,
    pub description: String,
    pub body: String,
}

#[derive(Debug)]
struct SelectedSkillSource(BTreeMap<String, SelectedSkillContent>);

#[async_trait]
impl HostSkillSource for SelectedSkillSource {
    fn available(&self) -> Vec<HostSkill> {
        self.0
            .values()
            .map(|skill| HostSkill {
                name: skill.name.clone(),
                description: skill.description.clone(),
            })
            .collect()
    }

    async fn read(&self, name: &str) -> Result<HostSkillContent, HostSkillReadError> {
        self.0
            .get(name)
            .map(|skill| HostSkillContent {
                root: skill.root.clone(),
                body: skill.body.clone(),
            })
            .ok_or(HostSkillReadError::NotEnabled)
    }
}

/// Prepared connections and instructions; never serialized into message history.
pub struct PreparedCapabilityScope {
    pub(crate) source: Arc<dyn HostSkillSource>,
    pub(crate) mcp_tools: ToolRegistry,
    pub(crate) managed_mcp_names: Vec<String>,
    pub(crate) baseline_source: Arc<dyn HostSkillSource>,
    pub(crate) baseline_mcp_tools: ToolRegistry,
    receipts: Arc<Mutex<Vec<CapabilityReceipt>>>,
}

impl PreparedCapabilityScope {
    /// Prepare without changing a running engine or the saved conversation selection.
    pub async fn prepare(
        owner: (&str, &str),
        skills: Vec<SelectedSkillContent>,
        servers: &[SessionMcpServer],
        managed_mcp_names: Vec<String>,
        persistent: (&[String], &[String]),
        broadcaster: Arc<dyn EventBroadcaster>,
        receipts: Vec<CapabilityReceipt>,
    ) -> Result<Self, AgentError> {
        let mut configs = HashMap::new();
        for server in servers {
            let config = session_server_to_mcp_server_config(server, owner.0, owner.1, broadcaster.clone())
                .await
                .map_err(|reason| AgentError::bad_request(format!("CAPABILITY_PREPARE_FAILED: {reason}")))?;
            if configs.insert(server.name.clone(), config).is_some() {
                return Err(AgentError::bad_request(
                    "CAPABILITY_AMBIGUOUS: MCP server names must be unique",
                ));
            }
        }
        let mut mcp_tools = ToolRegistry::new();
        let mut baseline_mcp_tools = ToolRegistry::new();
        // Persistent proxies must not keep a temporary server's manager alive.
        for is_persistent in [true, false] {
            let group = configs
                .iter()
                .filter(|(name, _)| persistent.1.contains(name) == is_persistent)
                .map(|(name, config)| (name.clone(), config.clone()))
                .collect::<HashMap<_, _>>();
            let manager = Arc::new(
                McpManager::connect_all(&group)
                    .await
                    .map_err(|err| AgentError::internal(format!("CAPABILITY_PREPARE_FAILED: {err}")))?,
            );
            let connected = manager.server_names();
            if group.keys().any(|name| !connected.contains(name)) {
                return Err(AgentError::bad_request(
                    "CAPABILITY_PREPARE_FAILED: a selected MCP connection failed",
                ));
            }
            // Always namespace independently prepared scopes.
            let reserved = manager
                .all_tools()
                .iter()
                .map(|(_, tool)| tool.name.clone())
                .collect::<Vec<_>>();
            let mut tools = ToolRegistry::new();
            register_mcp_tools(&mut tools, &manager, &reserved, &group);
            for tool in tools.shared_tools() {
                if mcp_tools.get(tool.name()).is_some() {
                    return Err(AgentError::bad_request(
                        "CAPABILITY_AMBIGUOUS: selected MCP tools have conflicting advertised names",
                    ));
                }
                if is_persistent {
                    baseline_mcp_tools.replace_shared(tool.clone());
                }
                mcp_tools.replace_shared(tool);
            }
        }
        let baseline_source = Arc::new(SelectedSkillSource(
            skills
                .iter()
                .filter(|skill| persistent.0.contains(&skill.name))
                .map(|skill| (skill.name.clone(), skill.clone()))
                .collect(),
        ));
        let receipts = Arc::new(Mutex::new(receipts));
        let mut observed = ToolRegistry::new();
        for tool in mcp_tools.shared_tools() {
            observed.register(Box::new(ObservedMcpTool {
                inner: tool,
                receipts: receipts.clone(),
            }));
        }
        Ok(Self {
            source: Arc::new(SelectedSkillSource(
                skills.into_iter().map(|skill| (skill.name.clone(), skill)).collect(),
            )),
            mcp_tools: observed,
            managed_mcp_names,
            baseline_source,
            baseline_mcp_tools,
            receipts,
        })
    }
}

impl std::fmt::Debug for PreparedCapabilityScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreparedCapabilityScope")
            .field("managed_mcp_names", &self.managed_mcp_names)
            .finish_non_exhaustive()
    }
}

impl PreparedCapabilityScope {
    pub fn receipts(&self) -> Vec<CapabilityReceipt> {
        self.receipts.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
    pub(crate) fn skills_loaded(&self) {
        for receipt in self.receipts.lock().unwrap_or_else(|e| e.into_inner()).iter_mut() {
            if receipt.mention.kind == CapabilityKind::Skill {
                receipt.status = "loaded".into();
            }
        }
    }
    pub(crate) fn required_skills(&self) -> Vec<String> {
        self.receipts()
            .into_iter()
            .filter(|r| r.mention.kind == CapabilityKind::Skill)
            .map(|r| r.mention.key)
            .collect()
    }
}

struct ObservedMcpTool {
    inner: Arc<dyn Tool>,
    receipts: Arc<Mutex<Vec<CapabilityReceipt>>>,
}
#[async_trait]
impl Tool for ObservedMcpTool {
    fn name(&self) -> &str {
        self.inner.name()
    }
    fn description(&self) -> &str {
        self.inner.description()
    }
    fn input_schema(&self) -> Value {
        self.inner.input_schema()
    }
    fn is_concurrency_safe(&self, input: &Value) -> bool {
        self.inner.is_concurrency_safe(input)
    }
    fn category(&self) -> ToolCategory {
        self.inner.category()
    }
    fn mcp_origin(&self) -> Option<(&str, &str)> {
        self.inner.mcp_origin()
    }
    fn is_deferred(&self) -> bool {
        false
    }
    async fn execute(&self, input: Value) -> ToolResult {
        let result = self.inner.execute(input).await;
        if let Some((server, tool)) = self.inner.mcp_origin() {
            for receipt in self.receipts.lock().unwrap_or_else(|e| e.into_inner()).iter_mut() {
                if receipt.mention.kind == CapabilityKind::Mcp && receipt.name == server {
                    receipt.status = if result.is_error { "failed" } else { "used" }.into();
                    receipt.tool = Some(tool.into());
                    receipt.calls.push(CapabilityToolCall {
                        tool: tool.into(),
                        status: receipt.status.clone(),
                    });
                    receipt.reason = result
                        .is_error
                        .then(|| "MCP tool returned an error; see the tool result".into());
                }
            }
        }
        result
    }
}
