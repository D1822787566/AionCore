//! Service-level contract tests: what `BaitongService` reports when the adapter
//! cannot start, and the ordering guarantees of config version checks.

use std::path::PathBuf;
use std::sync::Arc;

use aionui_api_types::{BaitongAdapterState, BaitongConfigUpdate};
use aionui_baitong::{AdapterLaunch, AdapterSupervisor, BaitongRouterState, BaitongService, baitong_routes};
use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use tower::ServiceExt;

fn service_with_broken_launch() -> (Arc<BaitongService>, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("temp dir");
    let launch = AdapterLaunch {
        program: PathBuf::from("definitely-not-a-real-adapter-binary"),
        args: Vec::new(),
        cwd: None,
    };
    let supervisor = Arc::new(AdapterSupervisor::new(launch, dir.path().to_path_buf()));
    (Arc::new(BaitongService::new(supervisor, dir.path().to_path_buf())), dir)
}

#[tokio::test]
async fn status_reports_unavailable_instead_of_failing_when_spawn_fails() {
    let (service, _dir) = service_with_broken_launch();

    let status = service.status().await.expect("status must not be an error");

    assert_eq!(status.adapter.state, BaitongAdapterState::Unavailable);
    assert!(status.adapter.managed);
    assert!(
        status
            .adapter
            .last_error
            .as_deref()
            .unwrap_or_default()
            .contains("failed to spawn"),
        "unexpected last_error: {:?}",
        status.adapter.last_error
    );
}

#[tokio::test]
async fn status_restores_only_once_so_a_poll_does_not_respawn() {
    let (service, _dir) = service_with_broken_launch();

    let first = service.status().await.expect("first status");
    let second = service.status().await.expect("second status");

    assert_eq!(first.adapter.state, BaitongAdapterState::Unavailable);
    assert_eq!(second.adapter.state, BaitongAdapterState::Unavailable);
    assert_eq!(second.adapter.last_error, first.adapter.last_error);
    service
        .adapter_action(aionui_api_types::BaitongAdapterAction::Stop)
        .await
        .unwrap();
    let stopped = service.status().await.unwrap();
    assert_eq!(stopped.adapter.state, BaitongAdapterState::Stopped);
    assert!(stopped.adapter.last_error.is_none());
}

#[tokio::test]
async fn observed_status_does_not_consume_startup_restore() {
    let (service, _dir) = service_with_broken_launch();
    let router = baitong_routes(BaitongRouterState { service });
    for (path, expected) in [
        ("/api/baitong/status/observed", "stopped"),
        ("/api/baitong/status", "unavailable"),
        ("/api/baitong/status/observed", "unavailable"),
    ] {
        let request = Request::builder().uri(path).body(Body::empty()).unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["data"]["adapter"]["state"], expected);
        assert_eq!(
            body["data"]["adapter"]["last_error"].is_string(),
            expected == "unavailable"
        );
    }
}

#[tokio::test]
async fn config_version_conflict_is_rejected_before_touching_the_adapter() {
    let (service, _dir) = service_with_broken_launch();

    let error = service
        .update_config(BaitongConfigUpdate {
            port: Some(8200),
            expected_version: Some(7),
            ..BaitongConfigUpdate::default()
        })
        .await
        .expect_err("stale expected_version must be rejected");

    // The adapter binary does not exist; reaching it would have produced
    // BAITONG_ADAPTER_ERROR instead.
    assert_eq!(error.code(), "BAITONG_CONFIG_CONFLICT");
}

#[tokio::test]
async fn logout_propagates_cleanup_spawn_failure_without_claiming_signed_out() {
    let (service, _dir) = service_with_broken_launch();

    let error = service.logout().await.expect_err("cleanup must run even while stopped");
    assert_eq!(error.code(), "BAITONG_ADAPTER_ERROR");
}

#[tokio::test]
async fn login_rejects_empty_fields_without_starting_the_adapter() {
    let (service, _dir) = service_with_broken_launch();

    let error = service.login("   ", "secret").await.unwrap_err();
    assert_eq!(error.code(), "BAITONG_BAD_REQUEST");

    let error = service.login("someone", "").await.unwrap_err();
    assert_eq!(error.code(), "BAITONG_BAD_REQUEST");
}

#[tokio::test]
async fn stopped_logout_executes_the_one_shot_protocol_and_is_idempotent() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("cleanup.py");
    std::fs::write(
        &script,
        r#"
import configparser, os, pathlib, sys
assert sys.argv[1:] == ['--clear-credentials']
root = pathlib.Path(os.environ['BAITONG_CONFIG_DIR'])
path = root / 'config.ini'
config = configparser.ConfigParser()
config.read(path, encoding='utf-8')
for key in ['gree_num', 'gree_pass', 'gree_pass_protected']:
    config.remove_option('user', key)
with path.open('w', encoding='utf-8') as stream:
    config.write(stream)
with (root / 'once-count').open('a') as stream:
    stream.write('cleared\n')
"#,
    )
    .unwrap();
    let config = dir.path().join("config.ini");
    std::fs::write(
        &config,
        "[user]\ngree_num=fixture\ngree_pass=fixture\ngree_pass_protected=fixture\nport=19123\n",
    )
    .unwrap();
    let supervisor = Arc::new(AdapterSupervisor::new(
        AdapterLaunch {
            program: PathBuf::from(if cfg!(windows) { "python" } else { "python3" }),
            args: vec![script.to_string_lossy().into_owned()],
            cwd: None,
        },
        dir.path().to_path_buf(),
    ));
    let service = Arc::new(BaitongService::new(supervisor, dir.path().to_path_buf()));
    for _ in 0..2 {
        let result = service.logout().await.unwrap();
        assert_eq!(result.adapter.state, BaitongAdapterState::Stopped);
        assert!(result.session.account.is_none());
        assert_eq!(
            service.status().await.unwrap().adapter.state,
            BaitongAdapterState::Stopped
        );
    }
    let text = std::fs::read_to_string(config).unwrap();
    assert!(!text.contains("gree_num") && !text.contains("gree_pass"));
    assert!(text.contains("19123"));
    assert_eq!(
        std::fs::read_to_string(dir.path().join("once-count"))
            .unwrap()
            .lines()
            .count(),
        2
    );
}
