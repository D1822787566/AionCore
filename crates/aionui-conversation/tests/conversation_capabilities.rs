//! CCS uses real in-memory transactions; all files belong to the fixture.
use aionui_ai_agent::manager::aionrs::AionrsAgentManager;
use aionui_ai_agent::types::AionrsResolvedConfig;
use aionui_ai_agent::{AgentError, IWorkerTaskManager};
use aionui_api_types::{SendMessageRequest, UpdateConversationCapabilitiesRequest, WebSocketMessage};
use aionui_common::{AgentKillReason, TimestampMs};
use aionui_conversation::skill_resolver::{ResolvedAgentSkill, SkillResolver};
use aionui_conversation::{ConversationError, ConversationService};
use aionui_db::{IConversationRepository, SqliteConversationRepository, init_database_memory};
use aionui_realtime::EventBroadcaster;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
const USER: &str = "system_default_user";
struct TestBroadcaster {
    events: Mutex<Vec<WebSocketMessage<serde_json::Value>>>,
}

impl TestBroadcaster {
    fn new() -> Self {
        Self {
            events: Mutex::new(vec![]),
        }
    }

    fn take_events(&self) -> Vec<WebSocketMessage<serde_json::Value>> {
        std::mem::take(&mut self.events.lock().unwrap())
    }
}

impl EventBroadcaster for TestBroadcaster {
    fn broadcast(&self, event: WebSocketMessage<serde_json::Value>) {
        self.events.lock().unwrap().push(event);
    }
}

struct NoopTaskManager(Option<Arc<AionrsAgentManager>>);

#[async_trait::async_trait]
impl IWorkerTaskManager for NoopTaskManager {
    fn get_task(&self, _: &str) -> Option<aionui_ai_agent::AgentInstance> {
        self.0.clone().map(aionui_ai_agent::AgentInstance::Aionrs)
    }
    async fn get_or_build_task(
        &self,
        _: &str,
        _: aionui_ai_agent::types::BuildTaskOptions,
    ) -> Result<aionui_ai_agent::AgentInstance, AgentError> {
        self.get_task("").ok_or_else(|| AgentError::internal("noop"))
    }
    fn kill(&self, _: &str, _: Option<AgentKillReason>) -> Result<(), AgentError> {
        Ok(())
    }
    fn kill_and_wait(
        &self,
        _: &str,
        _: Option<AgentKillReason>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        Box::pin(std::future::ready(()))
    }
    async fn clear(&self) {}
    fn active_count(&self) -> usize {
        0
    }
    fn collect_idle(&self, _: TimestampMs) -> Vec<String> {
        vec![]
    }
}

struct FixtureSkills(PathBuf);
#[async_trait::async_trait]
impl SkillResolver for FixtureSkills {
    async fn auto_inject_names(&self) -> Vec<String> {
        vec![]
    }
    async fn resolve_skills(&self, names: &[String]) -> Vec<ResolvedAgentSkill> {
        names
            .iter()
            .filter(|s| s.as_str() == "report")
            .map(|name| ResolvedAgentSkill {
                name: name.clone(),
                source_path: self.0.clone(),
            })
            .collect()
    }
}
struct Fixture {
    service: ConversationService,
    repo: Arc<SqliteConversationRepository>,
    task: Arc<dyn IWorkerTaskManager>,
    db: aionui_db::Database,
    dir: tempfile::TempDir,
    broadcaster: Arc<TestBroadcaster>,
}
async fn fixture() -> Fixture {
    fixture_with_agent(None).await
}
async fn fixture_with_agent(agent: Option<Arc<AionrsAgentManager>>) -> Fixture {
    let db = init_database_memory().await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("SKILL.md"), "---\nname: report\n---\nREAL_REPORT_BODY").unwrap();
    let repo = Arc::new(SqliteConversationRepository::new(db.pool().clone()));
    let broadcaster = Arc::new(TestBroadcaster::new());
    let task: Arc<dyn IWorkerTaskManager> = Arc::new(NoopTaskManager(agent));
    let service = ConversationService::new(
        dir.path().join("workspace"),
        broadcaster.clone(),
        Arc::new(FixtureSkills(dir.path().to_owned())),
        task.clone(),
        repo.clone(),
        Arc::new(aionui_db::SqliteAgentMetadataRepository::new(db.pool().clone())),
        Arc::new(aionui_db::SqliteAcpSessionRepository::new(db.pool().clone())),
    );
    service.with_mcp_server_repo(Arc::new(aionui_db::SqliteMcpServerRepository::new(db.pool().clone())));
    let row = serde_json::from_value(json!({
        "id":"ccs-fixture", "user_id":USER, "name":"CCS", "type":"aionrs", "extra":json!({"skills":[],"mcp_server_ids":[],"session_mcp_servers":[],"mcp_servers":[],"workspace":dir.path().to_string_lossy()}).to_string(),
        "model":json!({"provider_id":"fixture","model":"fixture"}).to_string(), "status":"finished","source":"aionui","channel_chat_id":null,
        "pinned":false,"pinned_at":null,"created_at":1,"updated_at":1,"project_id":null,"folder_id":null,"name_source":null
    })).unwrap();
    repo.create(&row).await.unwrap();
    Fixture {
        service,
        repo,
        task,
        db,
        dir,
        broadcaster,
    }
}
fn update(revision: u64, skills: &[&str]) -> UpdateConversationCapabilitiesRequest {
    serde_json::from_value(json!({"expected_revision":revision,"skill_ids":skills,"mcp_ids":[]})).unwrap()
}
fn send(text: &str, mentions: Value) -> SendMessageRequest {
    serde_json::from_value(json!({"content":text,"capability_mentions":mentions})).unwrap()
}
#[tokio::test]
async fn ccs_save_and_clear_do_not_readd_auto_inject_or_change_other_fields() {
    let f = fixture().await;
    let saved = f
        .service
        .update_capabilities(USER, "ccs-fixture", update(0, &["report"]))
        .await
        .unwrap();
    assert_eq!(saved.skill_ids, vec!["report"]);
    assert_eq!(saved.revision, 1);
    let cleared = f
        .service
        .update_capabilities(USER, "ccs-fixture", update(1, &[]))
        .await
        .unwrap();
    assert!(cleared.skill_ids.is_empty());
    let row = f.repo.get(USER, "ccs-fixture").await.unwrap().unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&row.extra).unwrap()["workspace"],
        f.dir.path().to_string_lossy().as_ref()
    );
    assert_eq!(
        f.broadcaster
            .take_events()
            .iter()
            .filter(|e| e.name == "conversation.listChanged")
            .count(),
        2
    );
}
#[tokio::test]
async fn ccs_busy_conflict_and_stale_revision_keep_old_selection() {
    let f = fixture().await;
    let claim = f
        .service
        .runtime_state()
        .try_claim_turn("ccs-fixture", "running-turn")
        .unwrap();
    let error = f
        .service
        .update_capabilities(USER, "ccs-fixture", update(0, &["report"]))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("CAPABILITY_BUSY"));
    drop(claim);
    f.service
        .update_capabilities(USER, "ccs-fixture", update(0, &["report"]))
        .await
        .unwrap();
    assert!(
        f.service
            .update_capabilities(USER, "ccs-fixture", update(0, &[]))
            .await
            .unwrap_err()
            .to_string()
            .contains("CAPABILITY_REVISION_CONFLICT")
    );
    assert_eq!(
        f.service.get_capabilities(USER, "ccs-fixture").await.unwrap().skill_ids,
        vec!["report"]
    );
}
#[tokio::test]
async fn ccs_missing_resource_and_database_failure_preserve_old_snapshot() {
    let f = fixture().await;
    assert!(
        f.service
            .update_capabilities(USER, "ccs-fixture", update(0, &["missing"]))
            .await
            .unwrap_err()
            .to_string()
            .contains("CAPABILITY_UNAVAILABLE")
    );
    sqlx::query("CREATE TRIGGER ccs_fail BEFORE UPDATE OF extra ON conversations BEGIN SELECT RAISE(ABORT, 'ccs injected database failure'); END").execute(f.db.pool()).await.unwrap();
    assert!(
        f.service
            .update_capabilities(USER, "ccs-fixture", update(0, &["report"]))
            .await
            .unwrap_err()
            .to_string()
            .contains("ccs injected database failure")
    );
    let state = f.service.get_capabilities(USER, "ccs-fixture").await.unwrap();
    assert_eq!(state.revision, 0);
    assert!(state.skill_ids.is_empty());
    assert!(f.broadcaster.take_events().is_empty());
}
#[tokio::test]
async fn ccs_invalid_utf16_forged_label_and_cross_user_send_fail_without_persistence() {
    let f = fixture().await;
    let text = "🙂 [Skill · report ×]";
    for mentions in [
        json!([{"kind":"skill","key":"report","start":1,"end":21}]),
        json!([{"kind":"skill","key":"wrong","start":3,"end":21}]),
    ] {
        let err = f
            .service
            .send_message(USER, "ccs-fixture", send(text, mentions), &f.task)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("CAPABILITY_INVALID"), "{err}");
    }
    let err = f
        .service
        .send_message("other-user", "ccs-fixture", send(text, json!([])), &f.task)
        .await
        .unwrap_err();
    assert!(matches!(err, ConversationError::NotFound { .. }));
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM messages")
        .fetch_one(f.db.pool())
        .await
        .unwrap();
    assert_eq!(count, 0);
    assert!(f.broadcaster.take_events().is_empty());
}
#[tokio::test]
async fn ccs_selected_message_persists_receipt_without_changing_session_selection() {
    let f = fixture().await;
    let text = "[Skill · report ×] use it";
    let response = f
        .service
        .send_message(
            USER,
            "ccs-fixture",
            send(text, json!([{"kind":"skill","key":"report","start":0,"end":18}])),
            &f.task,
        )
        .await
        .unwrap();
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        f.service.runtime_state().wait_until_unclaimed("ccs-fixture"),
    )
    .await
    .unwrap();
    let row = f
        .repo
        .get_message(USER, "ccs-fixture", &response.msg_id)
        .await
        .unwrap()
        .unwrap();
    let content: Value = serde_json::from_str(&row.content).unwrap();
    assert_eq!(content["capability_mentions"][0]["name"], "report");
    assert_eq!(content["capability_mentions"][0]["temporary"], true);
    assert_eq!(content["turn_id"], response.turn_id);
    assert_eq!(content["capability_mentions"][0]["status"], "failed");
    assert!(
        content["capability_mentions"][0]["reason"]
            .as_str()
            .unwrap()
            .contains("CAPABILITY_TURN_FAILED")
    );
    assert!(
        f.service
            .get_capabilities(USER, "ccs-fixture")
            .await
            .unwrap()
            .skill_ids
            .is_empty()
    );
    let events = f.broadcaster.take_events();
    assert_eq!(
        events.iter().find(|e| e.name == "message.userCreated").unwrap().data["capability_mentions"][0]["key"],
        "report"
    );
}

#[tokio::test]
async fn ccs_snapshot_update_is_atomic_even_if_the_second_write_fails() {
    let f = fixture().await;
    sqlx::query("INSERT INTO assistant_definitions (id,assistant_id,source,owner_type,name,agent_id,rule_resource_type,default_model_mode,default_permission_mode,default_skills_mode,default_mcps_mode,created_at,updated_at) VALUES ('ccs-assistant','ccs-assistant','user','user','CCS assistant','aionrs','none','auto','auto','auto','auto',1,1)")
        .execute(f.db.pool()).await.unwrap();
    sqlx::query("INSERT INTO conversation_assistant_snapshots (conversation_id,assistant_definition_id,assistant_id,assistant_source,rules_content,agent_id,default_model_mode,default_permission_mode,default_skills_mode,default_mcps_mode,created_at,updated_at) VALUES ('ccs-fixture','ccs-assistant','ccs-assistant','user','baseline-rules','aionrs','auto','auto','auto','auto',1,1)")
        .execute(f.db.pool()).await.unwrap();
    let original = f.repo.get(USER, "ccs-fixture").await.unwrap().unwrap();
    sqlx::query("CREATE TRIGGER ccs_fail_snapshot BEFORE UPDATE ON conversation_assistant_snapshots BEGIN SELECT RAISE(ABORT, 'ccs second write failed'); END").execute(f.db.pool()).await.unwrap();
    assert!(
        f.service
            .update_capabilities(USER, "ccs-fixture", update(0, &["report"]))
            .await
            .unwrap_err()
            .to_string()
            .contains("ccs second write failed")
    );
    assert_eq!(
        f.repo.get(USER, "ccs-fixture").await.unwrap().unwrap().extra,
        original.extra
    );
    let snapshot: String = sqlx::query_scalar(
        "SELECT resolved_skill_ids FROM conversation_assistant_snapshots WHERE conversation_id='ccs-fixture'",
    )
    .fetch_one(f.db.pool())
    .await
    .unwrap();
    assert_eq!(snapshot, "[]");
    assert!(f.broadcaster.take_events().is_empty());
    sqlx::query("DROP TRIGGER ccs_fail_snapshot")
        .execute(f.db.pool())
        .await
        .unwrap();
    f.service
        .update_capabilities(USER, "ccs-fixture", update(0, &["report"]))
        .await
        .unwrap();
    let snapshot: (String,String,String) = sqlx::query_as("SELECT resolved_skill_ids,resolved_mcp_ids,rules_content FROM conversation_assistant_snapshots WHERE conversation_id='ccs-fixture'").fetch_one(f.db.pool()).await.unwrap();
    assert_eq!(snapshot, ("[\"report\"]".into(), "[]".into(), "baseline-rules".into()));
}

#[tokio::test]
async fn ccs_external_backend_and_team_are_explicitly_unsupported() {
    let f = fixture().await;
    for (backend, team_id) in [("acp", Value::Null), ("aionrs", json!("ccs-team"))] {
        sqlx::query("UPDATE conversations SET type=?, extra=json_set(extra,'$.teamId',json(?)) WHERE id='ccs-fixture'")
            .bind(backend)
            .bind(team_id.to_string())
            .execute(f.db.pool())
            .await
            .unwrap();
        let state = f.service.get_capabilities(USER, "ccs-fixture").await.unwrap();
        assert!(!state.supports_session_update);
        assert!(!state.supports_turn_selection);
        assert!(state.unsupported_reason.unwrap().starts_with("CAPABILITY_UNSUPPORTED"));
        assert!(
            f.service
                .update_capabilities(USER, "ccs-fixture", update(0, &[]))
                .await
                .unwrap_err()
                .to_string()
                .contains("CAPABILITY_UNSUPPORTED")
        );
    }
}

#[tokio::test]
async fn ccs_concurrent_saves_accept_only_one_revision() {
    let f = fixture().await;
    let (first, second) = tokio::join!(
        f.service
            .update_capabilities(USER, "ccs-fixture", update(0, &["report"])),
        f.service.update_capabilities(USER, "ccs-fixture", update(0, &[]))
    );
    assert_ne!(first.is_ok(), second.is_ok());
    assert_eq!(
        f.service.get_capabilities(USER, "ccs-fixture").await.unwrap().revision,
        1
    );
}

#[tokio::test]
async fn ccs_service_to_embedded_engine_persists_real_receipts_and_restores_the_next_turn() {
    use aionui_db::{CreateMcpServerParams, IMcpServerRepository, SqliteMcpServerRepository};
    use axum::{Json, Router, routing::post};
    use std::collections::HashMap;
    use std::time::Duration;
    let requests = Arc::new(Mutex::new(Vec::<Value>::new()));
    let calls = Arc::new(Mutex::new(Vec::<Value>::new()));
    let model_requests = requests.clone();
    let mcp_calls = calls.clone();
    let app = Router::new()
        .route("/mcp", post(move |Json(body): Json<Value>| {
            let calls = mcp_calls.clone();
            async move {
                let result = match body["method"].as_str().unwrap_or("") {
                    "initialize" => json!({"protocolVersion":"2025-03-26","capabilities":{"tools":{}},"serverInfo":{"name":"ccs-service","version":"1"}}),
                    "tools/list" => json!({"tools":[{"name":"lookup","description":"Fixture lookup","inputSchema":{"type":"object","properties":{}}}]}),
                    "tools/call" => { calls.lock().unwrap().push(body["params"].clone()); json!({"content":[{"type":"text","text":"SERVICE_MCP_RESULT"}],"isError":false}) },
                    _ => json!({}),
                };
                Json(json!({"jsonrpc":"2.0","id":body["id"],"result":result}))
            }
        }))
        .route("/v1/chat/completions", post(move |Json(body): Json<Value>| {
            let requests = model_requests.clone();
            async move {
                let phase = {let mut requests=requests.lock().unwrap(); let phase=requests.len();requests.push(body.clone());phase};
                let (delta,finish) = if phase==0 {
                    assert!(body["messages"].to_string().contains("REAL_REPORT_BODY"));
                    assert!(body["tools"].as_array().unwrap().iter().any(|t|t["function"]["name"]=="mcp__ccs-service_lookup"));
                    (json!({"tool_calls":[{"index":0,"id":"real-call","type":"function","function":{"name":"mcp__ccs-service_lookup","arguments":"{}"}}]}),"tool_calls")
                } else {
                    if phase==1 {assert!(body["messages"].to_string().contains("SERVICE_MCP_RESULT"));}
                    else {
                        assert!(!body["tools"].as_array().unwrap().iter().any(|t|t["function"]["name"]=="mcp__ccs-service_lookup"));
                        assert!(!body["messages"].as_array().unwrap().iter().filter(|m|m["role"]=="system").any(|m|m["content"].to_string().contains("- report:")));
                    }
                    (json!({"content":"CCS_SERVICE_TURN_DONE"}),"stop")
                };
                let delta=json!({"id":"fixture","choices":[{"index":0,"delta":delta,"finish_reason":null}]});
                let end=json!({"id":"fixture","choices":[{"index":0,"delta":{},"finish_reason":finish}]});
                ([("content-type","text/event-stream")],format!("data: {delta}\n\ndata: {end}\n\ndata: [DONE]\n\n"))
            }
        }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let runtime_dir = tempfile::tempdir().unwrap();
    let config = AionrsResolvedConfig {
        provider: "openai".into(),
        api_key: "fixture".into(),
        model: "fixture".into(),
        base_url: Some(format!("{url}/v1")),
        system_prompt: None,
        max_tokens: None,
        max_turns: Some(4),
        max_tool_call_malformed_turns: None,
        max_tool_call_failure_turns: None,
        compat_overrides: Default::default(),
        session_directory: runtime_dir.path().join("sessions"),
        session_mode: Some("yolo".into()),
        skills: vec![],
        host_skills: None,
        vision: None,
        extra_mcp_servers: HashMap::new(),
        bedrock_config: None,
        runtime_env: vec![],
        prompt_dump_dir: None,
    };
    let agent = Arc::new(
        AionrsAgentManager::new(
            "ccs-fixture".into(),
            runtime_dir.path().to_string_lossy().into(),
            config,
            None,
        )
        .await
        .unwrap(),
    );
    let f = fixture_with_agent(Some(agent)).await;
    let repo = SqliteMcpServerRepository::new(f.db.pool().clone());
    let mcp = repo
        .create(CreateMcpServerParams {
            user_id: USER,
            name: "ccs-service",
            description: None,
            enabled: false,
            transport_type: "http",
            transport_config: &json!({"url":format!("{url}/mcp")}).to_string(),
            tools: None,
            original_json: None,
            builtin: false,
        })
        .await
        .unwrap();
    let text = "[Skill · report ×] [MCP · ccs-service ×] use both";
    let response=f.service.send_message(USER,"ccs-fixture",send(text,json!([{"kind":"skill","key":"report","start":0,"end":18},{"kind":"mcp","key":mcp.id,"start":19,"end":40}])),&f.task).await.unwrap();
    tokio::time::timeout(
        Duration::from_secs(10),
        f.service.runtime_state().wait_until_unclaimed("ccs-fixture"),
    )
    .await
    .unwrap();
    let row = f
        .repo
        .get_message(USER, "ccs-fixture", &response.msg_id)
        .await
        .unwrap()
        .unwrap();
    let content: Value = serde_json::from_str(&row.content).unwrap();
    assert_eq!(content["turn_id"], response.turn_id);
    assert_eq!(content["capability_mentions"][0]["status"], "loaded");
    assert_eq!(
        content["capability_mentions"][1]["calls"],
        json!([{"tool":"lookup","status":"used"}])
    );
    assert_eq!(calls.lock().unwrap().len(), 1);
    f.service
        .send_message(USER, "ccs-fixture", send("ordinary next turn", json!([])), &f.task)
        .await
        .unwrap();
    tokio::time::timeout(
        Duration::from_secs(10),
        f.service.runtime_state().wait_until_unclaimed("ccs-fixture"),
    )
    .await
    .unwrap();
    assert_eq!(requests.lock().unwrap().len(), 3);
    let state = f.service.get_capabilities(USER, "ccs-fixture").await.unwrap();
    assert!(state.skill_ids.is_empty() && state.mcp_ids.is_empty());
    server.abort();
}

#[tokio::test]
async fn ccs_receipt_events_use_the_message_identity_and_only_reach_its_user() {
    use aionui_realtime::{WebSocketManager, WsOutbound};
    let f = fixture().await;
    let manager = Arc::new(WebSocketManager::new());
    let (tx_a, mut rx_a) = tokio::sync::mpsc::channel(64);
    let (tx_b, mut rx_b) = tokio::sync::mpsc::channel(64);
    manager.add_client_for_user(USER.into(), "token-a".into(), tx_a);
    manager.add_client_for_user("other-user".into(), "token-b".into(), tx_b);
    let service = ConversationService::new(
        f.dir.path().join("workspace"),
        manager,
        Arc::new(FixtureSkills(f.dir.path().to_owned())),
        f.task.clone(),
        f.repo.clone(),
        Arc::new(aionui_db::SqliteAgentMetadataRepository::new(f.db.pool().clone())),
        Arc::new(aionui_db::SqliteAcpSessionRepository::new(f.db.pool().clone())),
    );
    let response = service
        .send_message(
            USER,
            "ccs-fixture",
            send(
                "[Skill · report ×] use it",
                json!([{"kind":"skill","key":"report","start":0,"end":18}]),
            ),
            &f.task,
        )
        .await
        .unwrap();
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        service.runtime_state().wait_until_unclaimed("ccs-fixture"),
    )
    .await
    .unwrap();
    let mut found = false;
    while let Ok(event) = rx_a.try_recv() {
        if let WsOutbound::Text(text) = event {
            let event: Value = serde_json::from_str(&text).unwrap();
            if event["name"] == "message.capabilitiesChanged" {
                assert_eq!(event["data"]["msg_id"], response.msg_id);
                assert_eq!(event["data"]["capability_mentions"][0]["status"], "failed");
                found = true;
            }
        }
    }
    assert!(found);
    assert!(rx_b.try_recv().is_err());
}
