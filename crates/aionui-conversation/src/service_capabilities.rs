//! Conversation selection and send-boundary capability validation.
use super::*;
use aionui_ai_agent::capability::session_selection::{PreparedCapabilityScope, SelectedSkillContent};
use aionui_api_types::{
    CapabilityKind, CapabilityMention, CapabilityReceipt, ConversationCapabilitiesResponse,
    UpdateConversationCapabilitiesRequest,
};

fn list(extra: &serde_json::Value, field: &str) -> Vec<String> {
    extra
        .get(field)
        .cloned()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default()
}

fn revision(extra: &serde_json::Value) -> u64 {
    extra
        .get("capability_revision")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0)
}

fn capability_error(reason: impl Into<String>) -> ConversationError {
    ConversationError::BadRequest { reason: reason.into() }
}

/// JS offsets count UTF-16 code units, never UTF-8 bytes.
fn utf16_slice(text: &str, start: usize, end: usize) -> Option<String> {
    let units: Vec<u16> = text.encode_utf16().collect();
    if start >= end {
        return None;
    }
    String::from_utf16(units.get(start..end)?).ok()
}

pub(super) fn validate_mentions(text: &str, mentions: &[CapabilityMention]) -> Result<(), ConversationError> {
    if mentions.len() > 64 {
        return Err(capability_error(
            "CAPABILITY_INVALID: at most 64 references are allowed",
        ));
    }
    let mut sorted = mentions.iter().collect::<Vec<_>>();
    sorted.sort_by_key(|m| m.start);
    let mut previous_end = 0;
    for mention in sorted {
        if mention.key.trim().is_empty()
            || mention.start < previous_end
            || utf16_slice(text, mention.start, mention.end).is_none()
        {
            return Err(capability_error(
                "CAPABILITY_INVALID: invalid or overlapping UTF-16 range",
            ));
        }
        previous_end = mention.end;
    }
    Ok(())
}

impl ConversationService {
    pub(crate) async fn persist_capability_receipts(
        &self,
        user_id: &str,
        id: &str,
        message_id: &str,
        mut receipts: Vec<CapabilityReceipt>,
        failed: bool,
    ) {
        for receipt in &mut receipts {
            if receipt.status == "prepared" {
                receipt.status = if failed { "failed" } else { "not_used" }.into();
                if failed {
                    receipt.reason = Some(
                        "CAPABILITY_TURN_FAILED: preparation or execution did not complete; see the turn error".into(),
                    );
                }
            }
        }
        let result = async {
            let Some(row) = self.conversation_repo.get_message(user_id, id, message_id).await? else { return Ok::<_, aionui_db::DbError>(()); };
            let mut content: serde_json::Value = serde_json::from_str(&row.content).map_err(|e| aionui_db::DbError::Init(e.to_string()))?;
            content["capability_mentions"] = serde_json::json!(receipts);
            self.conversation_repo.update_message(user_id, id, message_id, &aionui_db::MessageRowUpdate { content: Some(content.to_string()), status: None, hidden: None }).await?;
            self.broadcaster.broadcast(WebSocketMessage::new("message.capabilitiesChanged", serde_json::json!({"user_id":user_id,"conversation_id":id,"msg_id":message_id,"capability_mentions":receipts})));
            Ok(())
        }.await;
        if let Err(error) = result {
            error!(conversation_id = id, msg_id = message_id, error = %error, "Capability receipt persistence failed");
        }
    }

    pub async fn get_capabilities(
        &self,
        user_id: &str,
        id: &str,
    ) -> Result<ConversationCapabilitiesResponse, ConversationError> {
        let row = self
            .conversation_repo
            .get(user_id, id)
            .await?
            .ok_or_else(|| ConversationError::NotFound { id: id.into() })?;
        let extra: serde_json::Value =
            serde_json::from_str(&row.extra).map_err(|e| ConversationError::internal(e.to_string()))?;
        let supported = row.r#type == "aionrs" && team_id_from_extra(&row.extra).is_none();
        let mut mcp_ids = list(&extra, "mcp_server_ids");
        mcp_ids.extend(
            extra
                .get("session_mcp_servers")
                .and_then(serde_json::Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|s| s.get("id").and_then(serde_json::Value::as_str).map(str::to_owned)),
        );
        Ok(ConversationCapabilitiesResponse {
            revision: revision(&extra), skill_ids: list(&extra, "skills"), mcp_ids,
            mcp_statuses: extra.get("mcp_statuses").cloned().and_then(|v| serde_json::from_value(v).ok()).unwrap_or_default(),
            supports_session_update: supported, supports_turn_selection: supported,
            unsupported_reason: (!supported).then(|| "CAPABILITY_UNSUPPORTED: this backend has no verified in-conversation capability update; the existing conversation selection is preserved".into()),
        })
    }

    async fn capability_servers(
        &self,
        user_id: &str,
        ids: &[String],
    ) -> Result<Vec<SessionMcpServer>, ConversationError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let repo = self
            .mcp_server_repo
            .read()
            .ok()
            .and_then(|r| r.clone())
            .ok_or_else(|| capability_error("CAPABILITY_DIRECTORY_UNAVAILABLE: MCP directory unavailable"))?;
        let mut servers = Vec::new();
        for id in ids {
            let row = repo.find_by_id(user_id, id).await?.ok_or_else(|| {
                capability_error("CAPABILITY_UNAVAILABLE: a selected MCP server was removed or is not accessible")
            })?;
            if row.name == TEAM_MCP_SERVER_NAME {
                return Err(capability_error(
                    "CAPABILITY_INVALID: system MCP is not user-selectable",
                ));
            }
            servers.push(
                aionui_ai_agent::mcp_resolve::row_to_session_mcp_server(&row)
                    .await
                    .map_err(|_| capability_error("CAPABILITY_PREPARE_FAILED: MCP configuration is invalid"))?,
            );
        }
        Ok(servers)
    }

    async fn capability_scope(
        &self,
        user_id: &str,
        row: &ConversationRow,
        skills: Vec<String>,
        servers: Vec<SessionMcpServer>,
        receipts: Vec<CapabilityReceipt>,
    ) -> Result<Arc<PreparedCapabilityScope>, ConversationError> {
        let deleted = self.skill_resolver.deleted_names_for_user(user_id, &skills).await?;
        if !deleted.is_empty() {
            return Err(capability_error("CAPABILITY_UNAVAILABLE: a selected Skill was removed"));
        }
        let loaded = self.skill_resolver.load_skill_bodies_for_user(user_id, &skills).await;
        if skills.iter().any(|name| !loaded.iter().any(|s| &s.name == name)) {
            return Err(capability_error(
                "CAPABILITY_UNAVAILABLE: a selected Skill is not readable",
            ));
        }
        let extra: serde_json::Value =
            serde_json::from_str(&row.extra).map_err(|e| ConversationError::internal(e.to_string()))?;
        let mut managed = list(&extra, "mcp_servers");
        managed.extend(servers.iter().map(|s| s.name.clone()));
        managed.sort();
        managed.dedup();
        let persistent_skills = list(&extra, "skills");
        let persistent_servers = list(&extra, "mcp_servers");
        let skills = loaded
            .into_iter()
            .map(|s| SelectedSkillContent {
                name: s.name,
                root: s.source_path,
                body: s.body,
                description: String::new(),
            })
            .collect();
        let scope = PreparedCapabilityScope::prepare(
            (user_id, &row.id),
            skills,
            &servers,
            managed,
            (&persistent_skills, &persistent_servers),
            self.broadcaster.clone(),
            receipts,
        )
        .await?;
        if let Some(AgentInstance::Aionrs(agent)) = self.task_manager.get_task(&row.id) {
            agent.validate_capabilities(&scope)?;
        }
        Ok(Arc::new(scope))
    }

    pub async fn update_capabilities(
        &self,
        user_id: &str,
        id: &str,
        req: UpdateConversationCapabilitiesRequest,
    ) -> Result<ConversationCapabilitiesResponse, ConversationError> {
        let _guard = self.runtime_state.begin_directory_change(id)?;
        if self.runtime_state.is_claimed(id)
            || self
                .task_manager
                .get_task(id)
                .is_some_and(|a| a.live_background_tasks() > 0 || a.status() == Some(ConversationStatus::Running))
        {
            return Err(ConversationError::Busy {
                reason: "CAPABILITY_BUSY: finish the current task before saving capabilities".into(),
            });
        }
        let current = self.get_capabilities(user_id, id).await?;
        if !current.supports_session_update {
            return Err(capability_error(current.unsupported_reason.unwrap_or_default()));
        }
        if req.expected_revision != current.revision {
            return Err(ConversationError::Busy {
                reason: "CAPABILITY_REVISION_CONFLICT: reload the selection".into(),
            });
        }
        let row = self
            .conversation_repo
            .get(user_id, id)
            .await?
            .ok_or_else(|| ConversationError::NotFound { id: id.into() })?;
        let mut skills = req.skill_ids.unwrap_or(current.skill_ids);
        let mut mcp_ids = req.mcp_ids.unwrap_or(current.mcp_ids);
        skills.sort();
        skills.dedup();
        mcp_ids.sort();
        mcp_ids.dedup();
        if skills.len() + mcp_ids.len() > 128 {
            return Err(capability_error("CAPABILITY_INVALID: too many capabilities"));
        }
        let servers = self.capability_servers(user_id, &mcp_ids).await?;
        let scope = self
            .capability_scope(user_id, &row, skills.clone(), servers.clone(), vec![])
            .await?;
        let mut extra: serde_json::Value =
            serde_json::from_str(&row.extra).map_err(|e| ConversationError::internal(e.to_string()))?;
        extra["skills"] = serde_json::json!(skills);
        let repo = self.mcp_server_repo.read().ok().and_then(|r| r.clone());
        let builtin_ids = if let Some(repo) = repo {
            repo.list(user_id)
                .await?
                .into_iter()
                .filter(|r| r.builtin)
                .map(|r| r.id)
                .collect::<HashSet<_>>()
        } else {
            HashSet::new()
        };
        extra["mcp_server_ids"] = serde_json::json!(
            mcp_ids
                .iter()
                .filter(|id| !builtin_ids.contains(*id))
                .collect::<Vec<_>>()
        );
        extra["session_mcp_servers"] = serde_json::json!(
            servers
                .iter()
                .filter(|s| builtin_ids.contains(&s.id))
                .collect::<Vec<_>>()
        );
        extra["mcp_servers"] = serde_json::json!(servers.iter().map(|s| &s.name).collect::<Vec<_>>());
        extra["mcp_statuses"] = serde_json::json!(
            servers
                .iter()
                .map(|s| ConversationMcpStatus {
                    id: s.id.clone(),
                    name: s.name.clone(),
                    status: ConversationMcpStatusKind::Loaded,
                    reason: None
                })
                .collect::<Vec<_>>()
        );
        extra["capability_revision"] = serde_json::json!(current.revision + 1);
        self.conversation_repo
            .save_capability_selection(
                user_id,
                id,
                &row.extra,
                &extra.to_string(),
                &serde_json::to_string(&skills).map_err(|e| ConversationError::internal(e.to_string()))?,
                &serde_json::to_string(&mcp_ids).map_err(|e| ConversationError::internal(e.to_string()))?,
            )
            .await?;
        if let Some(AgentInstance::Aionrs(agent)) = self.task_manager.get_task(id) {
            agent.apply_capabilities(&scope).await;
        }
        info!(
            conversation_id = id,
            revision = current.revision + 1,
            skill_count = skills.len(),
            mcp_count = mcp_ids.len(),
            "Conversation capabilities saved"
        );
        self.broadcast_list_changed(user_id, id, "updated", None);
        self.get_capabilities(user_id, id).await
    }

    pub(super) async fn prepare_message_capabilities(
        &self,
        user_id: &str,
        row: &ConversationRow,
        content: &str,
        mentions: &[CapabilityMention],
        legacy_skills: &[String],
    ) -> Result<Option<Arc<PreparedCapabilityScope>>, ConversationError> {
        if mentions.is_empty() && legacy_skills.is_empty() && revision_for_message(&row.extra) == 0 {
            return Ok(None);
        }
        validate_mentions(content, mentions)?;
        if !mentions.is_empty() && !legacy_skills.is_empty() {
            return Err(capability_error(
                "CAPABILITY_CONFLICT: use capability_mentions or inject_skills, not both",
            ));
        }
        let current = self.get_capabilities(user_id, &row.id).await?;
        if !current.supports_turn_selection {
            return Err(capability_error(current.unsupported_reason.unwrap_or_default()));
        }
        let mut skills = current.skill_ids.clone();
        let mut ids = current.mcp_ids.clone();
        for mention in mentions {
            match mention.kind {
                CapabilityKind::Skill => skills.push(mention.key.clone()),
                CapabilityKind::Mcp => ids.push(mention.key.clone()),
            }
        }
        skills.extend_from_slice(legacy_skills);
        skills.sort();
        skills.dedup();
        ids.sort();
        ids.dedup();
        let servers = self.capability_servers(user_id, &ids).await?;
        let mut receipts = Vec::new();
        for mention in mentions {
            let name = match mention.kind {
                CapabilityKind::Skill => mention.key.clone(),
                CapabilityKind::Mcp => servers
                    .iter()
                    .find(|s| s.id == mention.key)
                    .map(|s| s.name.clone())
                    .ok_or_else(|| capability_error("CAPABILITY_UNAVAILABLE: MCP is unavailable"))?,
            };
            if utf16_slice(content, mention.start, mention.end).as_deref()
                != Some(
                    format!(
                        "[{} · {name} ×]",
                        if mention.kind == CapabilityKind::Skill {
                            "Skill"
                        } else {
                            "MCP"
                        }
                    )
                    .as_str(),
                )
            {
                return Err(capability_error(
                    "CAPABILITY_INVALID: the selected label changed; select the capability again",
                ));
            }
            let temporary = match mention.kind {
                CapabilityKind::Skill => !current.skill_ids.contains(&mention.key),
                CapabilityKind::Mcp => !current.mcp_ids.contains(&mention.key),
            };
            receipts.push(CapabilityReceipt {
                mention: mention.clone(),
                name,
                temporary,
                status: "prepared".into(),
                tool: None,
                reason: None,
                calls: vec![],
            });
        }
        for name in legacy_skills {
            receipts.push(CapabilityReceipt {
                mention: CapabilityMention {
                    kind: CapabilityKind::Skill,
                    key: name.clone(),
                    start: 0,
                    end: 0,
                },
                name: name.clone(),
                temporary: !current.skill_ids.contains(name),
                status: "prepared".into(),
                tool: None,
                reason: None,
                calls: vec![],
            });
        }
        self.capability_scope(user_id, row, skills, servers, receipts)
            .await
            .map(Some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn utf16_ranges_reject_split_surrogates_and_overlap() {
        assert_eq!(utf16_slice("🙂 /报告", 3, 6).as_deref(), Some("/报告"));
        assert_eq!(utf16_slice("🙂 /报告", 1, 6), None);
        let one = CapabilityMention {
            kind: CapabilityKind::Skill,
            key: "报告".into(),
            start: 3,
            end: 6,
        };
        assert!(validate_mentions("🙂 /报告", &[one.clone()]).is_ok());
        assert!(
            validate_mentions("🙂 /报告", &[one.clone(), one])
                .unwrap_err()
                .to_string()
                .contains("CAPABILITY_INVALID")
        );
    }
}
