use super::agent_test::make_test_config;
use super::*;
use crate::capability::session_selection::{PreparedCapabilityScope, SelectedSkillContent};
use aionui_api_types::{CapabilityKind, CapabilityMention, CapabilityReceipt, SessionMcpServer, SessionMcpTransport};
use aionui_realtime::BroadcastEventBus;
use axum::{Json, Router, http::StatusCode, response::IntoResponse, routing::post};
use serde_json::json;
use std::sync::Mutex as StdMutex;
use tokio::sync::Notify;

const MCP_TOOL: &str = "mcp__ccs-service_echo";

fn receipt(kind: CapabilityKind, key: &str, name: &str) -> CapabilityReceipt {
    CapabilityReceipt {
        mention: CapabilityMention {
            kind,
            key: key.into(),
            start: 0,
            end: 1,
        },
        name: name.into(),
        temporary: true,
        status: "prepared".into(),
        tool: None,
        reason: None,
        calls: vec![],
    }
}

fn message(text: &str) -> SendMessageData {
    SendMessageData {
        content: text.into(),
        msg_id: text.into(),
        turn_id: Some(text.into()),
        files: vec![],
        inject_skills: vec![],
    }
}

fn stream(delta: Value, finish: &str) -> axum::response::Response {
    let delta = json!({"id":"fixture","choices":[{"index":0,"delta":delta,"finish_reason":null}]});
    let end = json!({"id":"fixture","choices":[{"index":0,"delta":{},"finish_reason":finish}]});
    (
        [("content-type", "text/event-stream")],
        format!("data: {delta}\n\ndata: {end}\n\ndata: [DONE]\n\n"),
    )
        .into_response()
}

struct Fixture {
    agent: Arc<AionrsAgentManager>,
    url: String,
    requests: Arc<StdMutex<Vec<Value>>>,
    calls: Arc<StdMutex<Vec<Value>>>,
    model_entered: Arc<Notify>,
    task: tokio::task::JoinHandle<()>,
    dir: tempfile::TempDir,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn fixture() -> Fixture {
    let requests = Arc::new(StdMutex::new(Vec::new()));
    let calls = Arc::new(StdMutex::new(Vec::new()));
    let model_entered = Arc::new(Notify::new());
    let captured_requests = requests.clone();
    let captured_calls = calls.clone();
    let entered = model_entered.clone();
    let app = Router::new()
        .route("/mcp", post(move |Json(body): Json<Value>| {
            let calls = captured_calls.clone();
            async move {
                let result = match body["method"].as_str().unwrap_or("") {
                    "initialize" => json!({"protocolVersion":"2025-03-26","capabilities":{"tools":{}},"serverInfo":{"name":"ccs-service","version":"1"}}),
                    "tools/list" => json!({"tools":[{"name":"echo","description":"CCS fixture","inputSchema":{"type":"object","properties":{"fail":{"type":"boolean"}}}}]}),
                    "tools/call" => {
                        calls.lock().unwrap().push(body["params"].clone());
                        let failed = body["params"]["arguments"]["fail"] == true;
                        json!({"content":[{"type":"text","text":if failed {"CCS_REAL_MCP_FAILURE"} else {"CCS_REAL_MCP_SUCCESS"}}],"isError":failed})
                    },
                    _ => json!({}),
                };
                Json(json!({"jsonrpc":"2.0","id":body["id"],"result":result}))
            }
        }))
        .route("/v1/chat/completions", post(move |Json(body): Json<Value>| {
            let requests = captured_requests.clone();
            let entered = entered.clone();
            async move {
                requests.lock().unwrap().push(body.clone());
                let messages = body["messages"].as_array().unwrap();
                let last = messages.last().unwrap();
                if last["role"] == "tool" { return stream(json!({"content":"CCS_TOOL_RESULT_OBSERVED"}), "stop"); }
                let user = messages.iter().rev().find(|m| m["role"] == "user").unwrap()["content"].to_string();
                if user.contains("cancel-turn") {
                    entered.notify_one();
                    std::future::pending::<()>().await;
                }
                if user.contains("provider-error") {
                    return (StatusCode::BAD_REQUEST, Json(json!({"error":{"message":"CCS_PROVIDER_REJECTED","type":"invalid_request_error"}}))).into_response();
                }
                if user.contains("call-success") || user.contains("call-fail") || user.contains("attempt-stale") {
                    let fail = user.contains("call-fail");
                    return stream(json!({"tool_calls":[{"index":0,"id":"ccs-call","type":"function","function":{"name":MCP_TOOL,"arguments":json!({"fail":fail}).to_string()}}]}), "tool_calls");
                }
                stream(json!({"content":"CCS_ORDINARY_TURN"}), "stop")
            }
        }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let dir = tempfile::tempdir().unwrap();
    let mut config = make_test_config();
    config.provider = "openai".into();
    config.model = "ccs-fixture-model".into();
    config.base_url = Some(format!("{url}/v1"));
    config.session_directory = dir.path().join("sessions");
    config.session_mode = Some("yolo".into());
    let agent = Arc::new(
        AionrsAgentManager::new("ccs-runtime".into(), dir.path().to_string_lossy().into(), config, None)
            .await
            .unwrap(),
    );
    Fixture {
        agent,
        url,
        requests,
        calls,
        model_entered,
        task,
        dir,
    }
}

async fn scope(f: &Fixture) -> Arc<PreparedCapabilityScope> {
    let skills = vec![
        SelectedSkillContent {
            name: "base".into(),
            root: f.dir.path().into(),
            description: "persistent".into(),
            body: "BASE_INSTRUCTIONS".into(),
        },
        SelectedSkillContent {
            name: "temporary".into(),
            root: f.dir.path().into(),
            description: "temporary".into(),
            body: format!("{}CCS_REQUIRED_BODY_END", "完整正文🙂\n".repeat(3000)),
        },
    ];
    Arc::new(
        PreparedCapabilityScope::prepare(
            ("fixture-user", "ccs-runtime"),
            skills,
            &[SessionMcpServer {
                id: "ccs-mcp-id".into(),
                name: "ccs-service".into(),
                transport: SessionMcpTransport::StreamableHttp {
                    url: format!("{}/mcp", f.url),
                    headers: HashMap::new(),
                },
            }],
            vec!["ccs-service".into()],
            (&["base".into()], &[]),
            Arc::new(BroadcastEventBus::new(8)),
            vec![
                receipt(CapabilityKind::Skill, "temporary", "temporary"),
                receipt(CapabilityKind::Mcp, "ccs-mcp-id", "ccs-service"),
            ],
        )
        .await
        .unwrap(),
    )
}

async fn assert_baseline(f: &Fixture) {
    let engine = f.agent.engine.lock().await;
    assert_eq!(engine.skill_names(), &["base"]);
    assert!(!engine.tool_names().contains(&MCP_TOOL.to_owned()));
    assert!(
        engine
            .required_host_skill_blocks(&["temporary".into()], &[])
            .await
            .unwrap_err()
            .contains("skill_not_enabled")
    );
}

#[tokio::test]
async fn ccs_real_mcp_provider_body_receipts_and_next_turn_restoration() {
    let f = fixture().await;
    let selected = scope(&f).await;
    f.agent
        .send_with_capabilities(message("call-success"), Some(selected.clone()))
        .await
        .unwrap();
    let receipts = selected.receipts();
    assert_eq!(receipts[0].status, "loaded");
    assert_eq!(
        (receipts[1].status.as_str(), receipts[1].tool.as_deref()),
        ("used", Some("echo"))
    );
    assert_eq!(receipts[1].calls.len(), 1);
    let request = f.requests.lock().unwrap()[0].clone();
    assert!(
        request["messages"]
            .to_string()
            .contains(&format!("{}CCS_REQUIRED_BODY_END", "完整正文🙂\n".repeat(3000)).replace('\n', "\\n"))
    );
    assert_baseline(&f).await;
    f.agent.send_message(message("attempt-stale")).await.unwrap();
    assert_eq!(
        f.calls.lock().unwrap().len(),
        1,
        "a stale tool call must not reach the MCP server"
    );
    assert!(
        f.requests.lock().unwrap().last().unwrap()["messages"]
            .to_string()
            .contains("Unknown tool")
    );
}

#[tokio::test]
async fn ccs_mcp_error_and_unused_selection_are_not_reported_as_success() {
    let f = fixture().await;
    let selected = scope(&f).await;
    f.agent
        .send_with_capabilities(message("call-fail"), Some(selected.clone()))
        .await
        .unwrap();
    assert_eq!(selected.receipts()[1].status, "failed");
    assert_eq!(selected.receipts()[1].calls[0].status, "failed");
    assert_baseline(&f).await;
    let unused = scope(&f).await;
    f.agent
        .send_with_capabilities(message("no-mcp-request"), Some(unused.clone()))
        .await
        .unwrap();
    assert_eq!(
        unused.receipts()[1].status,
        "prepared",
        "the service finalizes unused receipts to not_used"
    );
    assert_eq!(f.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn ccs_cancel_and_provider_error_restore_scope_before_the_next_send() {
    let f = fixture().await;
    let selected = scope(&f).await;
    let sending = f.agent.clone();
    let send = tokio::spawn(async move {
        sending
            .send_with_capabilities(message("cancel-turn"), Some(selected))
            .await
    });
    timeout(Duration::from_secs(5), f.model_entered.notified())
        .await
        .unwrap();
    f.agent.cancel().await.unwrap();
    timeout(Duration::from_secs(5), send).await.unwrap().unwrap().unwrap();
    assert_baseline(&f).await;
    let failed = scope(&f).await;
    assert!(
        f.agent
            .send_with_capabilities(message("provider-error"), Some(failed))
            .await
            .is_err()
    );
    assert_baseline(&f).await;
    f.agent.send_message(message("ordinary-recovery")).await.unwrap();
    assert_eq!(f.agent.status(), Some(ConversationStatus::Finished));
}

#[tokio::test]
async fn ccs_failed_mcp_preparation_never_changes_live_engine() {
    let f = fixture().await;
    let before = f.agent.engine.lock().await.tool_names();
    let result = PreparedCapabilityScope::prepare(
        ("fixture-user", "ccs-runtime"),
        vec![],
        &[SessionMcpServer {
            id: "missing".into(),
            name: "missing".into(),
            transport: SessionMcpTransport::StreamableHttp {
                url: format!("{}/not-a-server", f.url),
                headers: HashMap::new(),
            },
        }],
        vec![],
        (&[], &[]),
        Arc::new(BroadcastEventBus::new(8)),
        vec![],
    )
    .await;
    assert!(result.unwrap_err().to_string().contains("CAPABILITY_PREPARE_FAILED"));
    assert_eq!(f.agent.engine.lock().await.tool_names(), before);
    assert!(f.requests.lock().unwrap().is_empty());
}
