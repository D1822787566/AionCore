use aionui_api_types::prompt_templates::*;
use aionui_db::{
    IClientPreferenceRepository, SqliteClientPreferenceRepository, SqlitePromptTemplateRepository, init_database_memory,
};
use aionui_extension::prompt_templates::PromptTemplateService;
use aionui_realtime::BroadcastEventBus;
use axum::{
    Json, Router,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
};
use serde_json::json;
use std::sync::{
    Arc,
    atomic::{AtomicU8, Ordering},
};

const USER: &str = "system_default_user";
const ID: &str = "9eb6278e-62fb-44f4-981c-4c6bbb701151";
fn write(name: &str, body: &str, revision: Option<i64>) -> PromptPersonalWrite {
    PromptPersonalWrite {
        name: name.into(),
        tags: vec!["办公".into()],
        body: body.into(),
        origin: None,
        expected_revision: revision,
    }
}
async fn fixture() -> (
    aionui_db::Database,
    Arc<SqliteClientPreferenceRepository>,
    Arc<PromptTemplateService>,
    Arc<BroadcastEventBus>,
) {
    let db = init_database_memory().await.unwrap();
    let preferences = Arc::new(SqliteClientPreferenceRepository::new(db.pool().clone()));
    let events = Arc::new(BroadcastEventBus::new(64));
    let service = Arc::new(
        PromptTemplateService::new(
            Arc::new(SqlitePromptTemplateRepository::new(db.pool().clone())),
            preferences.clone(),
            events.clone(),
        )
        .unwrap(),
    );
    (db, preferences, service, events)
}
#[tokio::test]
async fn personal_cas_and_delete_preserve_other_users_and_emit_only_metadata() {
    let (_db, _prefs, service, events) = fixture().await;
    let mut receiver = events.subscribe();
    let item = service
        .write_personal(USER, None, write("模板", "private body", None))
        .await
        .unwrap();
    let event = receiver.recv().await.unwrap();
    assert_eq!(event.name, "promptTemplates.changed");
    assert_eq!(event.data["user_id"], USER);
    assert!(!event.data.to_string().contains("private body"));
    assert_eq!(
        service.get_personal("other", &item.id).await.unwrap_err().code,
        "PROMPT_TEMPLATE_NOT_FOUND"
    );
    assert_eq!(
        service.delete_personal("other", &item.id, 1).await.unwrap_err().code,
        "PROMPT_TEMPLATE_NOT_FOUND"
    );
    let (a, b) = tokio::join!(
        service.write_personal(USER, Some(&item.id), write("A", "first", Some(1))),
        service.write_personal(USER, Some(&item.id), write("B", "second", Some(1)))
    );
    assert_eq!(usize::from(a.is_ok()) + usize::from(b.is_ok()), 1);
    let error = a.err().or(b.err()).unwrap();
    assert_eq!(error.code, "PROMPT_REVISION_CONFLICT");
    assert_eq!(error.details.unwrap()["currentRevision"], 2);
    assert_eq!(
        service.delete_personal(USER, &item.id, 1).await.unwrap_err().code,
        "PROMPT_REVISION_CONFLICT"
    );
    service.delete_personal(USER, &item.id, 2).await.unwrap();
    assert!(service.list_personal(USER).await.unwrap().is_empty());
}

#[tokio::test]
async fn invalid_fields_and_missing_sources_leave_personal_templates_available() {
    let (_db, preferences, service, _events) = fixture().await;
    assert_eq!(
        service
            .write_personal(USER, None, write("", "body", None))
            .await
            .unwrap_err()
            .code,
        "INVALID_PROMPT_TEMPLATE"
    );
    assert_eq!(
        service
            .write_personal(USER, None, write("name", &"中".repeat(22000), None))
            .await
            .unwrap_err()
            .code,
        "PROMPT_LIMIT_EXCEEDED"
    );
    assert_eq!(
        service.sync(USER, false).await.unwrap_err().code,
        "INVALID_PROMPT_SOURCE"
    );
    preferences
        .upsert_batch(USER, &[("capabilityFactory.url", "\"\"")])
        .await
        .unwrap();
    let item = service
        .write_personal(USER, None, write("personal", "{{cursor}}", None))
        .await
        .unwrap();
    assert_eq!(item.content.body, "{{cursor}}");
    let public = service.public(USER).await.unwrap();
    assert!(!public.cache_available);
    assert!(!public.refresh_recommended);
}

async fn platform() -> (String, Arc<AtomicU8>, tokio::task::JoinHandle<()>) {
    let mode = Arc::new(AtomicU8::new(0));
    let reader = mode.clone();
    let health_mode = mode.clone();
    let app = Router::new()
        .route(
            "/prefix/health",
            get(move || {
                let health_mode = health_mode.clone();
                async move {
                    Json(if health_mode.load(Ordering::SeqCst) == 4 {
                        json!({"storage":"ok"})
                    } else {
                        json!({"promptTemplateSchemaVersion":1})
                    })
                }
            }),
        )
        .route(
            "/prefix/api/prompt-templates/catalog",
            get(move |headers: HeaderMap| {
                let reader = reader.clone();
                async move {
                    let mode = reader.load(Ordering::SeqCst);
                    if mode == 1 {
                        return StatusCode::SERVICE_UNAVAILABLE.into_response();
                    }
                    if mode == 2 {
                        return (
                            StatusCode::OK,
                            Json(json!({"schemaVersion":1,"catalogRevision":2,"items":[]})),
                        )
                            .into_response();
                    }
                    if mode == 3 {
                        return (
                            StatusCode::OK,
                            Json(json!({"schemaVersion":1,"catalogRevision":2,"items":[{}]})),
                        )
                            .into_response();
                    }
                    if mode == 5 {
                        return Json(json!({"schemaVersion":1,"catalogRevision":0,"items":[]})).into_response();
                    }
                    if mode == 6 {
                        return (StatusCode::NOT_MODIFIED, [("etag", "\"wrong\"")]).into_response();
                    }
                    if mode == 7 {
                        return (StatusCode::OK, Json(json!({
                    "schemaVersion":1,"catalogRevision":2,"items":[{"id":ID,"name":"改名后的模板",
                    "tags":["办公"],"body":"new body","publishedRevision":2,"publishedAt":"2026-11-19T00:00:00Z"}]
                }))).into_response();
                    }
                    if headers.get("if-none-match").is_some() {
                        return (StatusCode::NOT_MODIFIED, [("etag", "\"fixture-v1\"")]).into_response();
                    }
                    let response: Response = (StatusCode::OK, [("etag", "\"fixture-v1\"")], Json(json!({
                    "schemaVersion":1,"catalogRevision":1,"items":[{"id":ID,"name":"公共",
                    "tags":["办公"],"body":"public body","publishedRevision":1,"publishedAt":"2026-11-19T00:00:00Z"}]
                }))).into_response();
                    response
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/prefix", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (url, mode, task)
}
#[tokio::test]
async fn sync_304_offline_unpublish_and_source_changes_keep_personal_copies_independent() {
    let (_db, preferences, service, _events) = fixture().await;
    let (url, mode, task) = platform().await;
    let serialized = serde_json::to_string(&url).unwrap();
    preferences
        .upsert_batch(USER, &[("capabilityFactory.url", &serialized)])
        .await
        .unwrap();
    let public = service.sync(USER, false).await.unwrap();
    assert!(public.cache_available && !public.stale);
    assert_eq!(public.items[0].id, ID);
    let favorite = service.add_favorite(USER, ID).await.unwrap();
    assert_eq!(
        favorite.favorite_id,
        service.add_favorite(USER, ID).await.unwrap().favorite_id
    );
    let personal = service
        .write_personal(USER, None, write("copy", &public.items[0].content.body, None))
        .await
        .unwrap();
    assert_eq!(service.sync(USER, false).await.unwrap().catalog_revision, 1);
    mode.store(1, Ordering::SeqCst);
    assert_eq!(
        service.sync(USER, false).await.unwrap_err().code,
        "PLATFORM_UNAVAILABLE"
    );
    let cached = service.public(USER).await.unwrap();
    assert!(cached.cache_available && cached.stale);
    assert_eq!(cached.items.len(), 1);
    mode.store(3, Ordering::SeqCst);
    assert_eq!(
        service.sync(USER, false).await.unwrap_err().code,
        "INVALID_PROMPT_CATALOG"
    );
    assert_eq!(service.public(USER).await.unwrap().items.len(), 1);
    mode.store(7, Ordering::SeqCst);
    service.sync(USER, false).await.unwrap();
    mode.store(2, Ordering::SeqCst);
    service.sync(USER, false).await.unwrap();
    assert_eq!(service.favorites(USER).await.unwrap()[0].availability, "unpublished");
    assert_eq!(
        service.favorites(USER).await.unwrap()[0].last_known_name,
        "改名后的模板"
    );
    assert_eq!(
        service.get_personal(USER, &personal.id).await.unwrap().content.body,
        "public body"
    );
    preferences
        .upsert_batch(USER, &[("capabilityFactory.url", "\"http://other.local\"")])
        .await
        .unwrap();
    assert!(!service.public(USER).await.unwrap().cache_available);
    assert_eq!(
        service.favorites(USER).await.unwrap()[0].availability,
        "source_unavailable"
    );
    task.abort();
}

#[tokio::test]
async fn corrupt_cache_old_platform_wrong_304_and_revision_reset_never_destroy_personal_data() {
    let (db, preferences, service, _events) = fixture().await;
    let (url, mode, task) = platform().await;
    preferences
        .upsert_batch(
            USER,
            &[("capabilityFactory.url", &serde_json::to_string(&url).unwrap())],
        )
        .await
        .unwrap();
    service
        .write_personal(USER, None, write("personal", "keep me", None))
        .await
        .unwrap();
    service.sync(USER, false).await.unwrap();
    mode.store(6, Ordering::SeqCst);
    assert_eq!(
        service.sync(USER, false).await.unwrap_err().code,
        "INVALID_PROMPT_CATALOG"
    );
    mode.store(4, Ordering::SeqCst);
    assert_eq!(
        service.sync(USER, false).await.unwrap_err().code,
        "PROMPT_PLATFORM_UNSUPPORTED"
    );
    assert_eq!(service.public(USER).await.unwrap().items.len(), 1);
    sqlx::query("UPDATE prompt_template_cache SET snapshot_json='broken' WHERE user_id=?")
        .bind(USER)
        .execute(db.pool())
        .await
        .unwrap();
    let broken = service.public(USER).await.unwrap();
    assert!(!broken.cache_available);
    assert_eq!(broken.last_error_code.as_deref(), Some("INVALID_PROMPT_CATALOG"));
    mode.store(0, Ordering::SeqCst);
    assert_eq!(service.sync(USER, false).await.unwrap().items.len(), 1);
    mode.store(5, Ordering::SeqCst);
    assert_eq!(service.sync(USER, false).await.unwrap().catalog_revision, 0);
    assert_eq!(service.list_personal(USER).await.unwrap()[0].content.body, "keep me");
    task.abort();
}

#[tokio::test]
async fn a_source_change_during_http_discards_the_old_response_and_keeps_other_sources_out() {
    let (_db, preferences, service, _events) = fixture().await;
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let (handler_entered, handler_release) = (entered.clone(), release.clone());
    let app = Router::new()
        .route(
            "/health",
            get(|| async { Json(json!({"promptTemplateSchemaVersion":1})) }),
        )
        .route(
            "/api/prompt-templates/catalog",
            get(move || {
                let entered = handler_entered.clone();
                let release = handler_release.clone();
                async move {
                    entered.notify_one();
                    release.notified().await;
                    Json(json!({"schemaVersion":1,"catalogRevision":1,"items":[]}))
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let platform = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    preferences
        .upsert_batch(
            USER,
            &[("capabilityFactory.url", &serde_json::to_string(&url).unwrap())],
        )
        .await
        .unwrap();
    let instance = service.clone();
    let sync = tokio::spawn(async move { instance.sync(USER, false).await });
    entered.notified().await;
    preferences
        .upsert_batch(USER, &[("capabilityFactory.url", "\"http://new-source.local\"")])
        .await
        .unwrap();
    release.notify_one();
    assert_eq!(sync.await.unwrap().unwrap_err().code, "INVALID_PROMPT_SOURCE");
    let state = service.public(USER).await.unwrap();
    assert_eq!(state.source_url.as_deref(), Some("http://new-source.local"));
    assert!(!state.cache_available);
    platform.abort();
}

#[tokio::test]
async fn personal_quotas_are_transactional_and_user_deletion_cascades() {
    use aionui_db::{IUserRepository, SqliteUserRepository};
    let (db, _preferences, service, _events) = fixture().await;
    let users = SqliteUserRepository::new(db.pool().clone());
    let user = users.create_user("prompt-owner", "fixture-hash").await.unwrap();
    let insert = "INSERT INTO prompt_template_personal VALUES (?,?,?,'[]',?,1,NULL,'2026-11-19','2026-11-19')";
    let mut tx = db.pool().begin().await.unwrap();
    for _ in 0..1000 {
        sqlx::query(insert)
            .bind(&user.id)
            .bind(uuid::Uuid::new_v4().to_string())
            .bind("fixture")
            .bind("small")
            .execute(&mut *tx)
            .await
            .unwrap();
    }
    tx.commit().await.unwrap();
    assert_eq!(
        service
            .write_personal(&user.id, None, write("overflow", "x", None))
            .await
            .unwrap_err()
            .code,
        "PROMPT_LIMIT_EXCEEDED"
    );
    assert_eq!(service.list_personal(&user.id).await.unwrap().len(), 1000);
    sqlx::query("DELETE FROM prompt_template_personal WHERE user_id=?")
        .bind(&user.id)
        .execute(db.pool())
        .await
        .unwrap();
    let mut tx = db.pool().begin().await.unwrap();
    for _ in 0..255 {
        sqlx::query(insert)
            .bind(&user.id)
            .bind(uuid::Uuid::new_v4().to_string())
            .bind("fixture")
            .bind("x".repeat(65_536))
            .execute(&mut *tx)
            .await
            .unwrap();
    }
    tx.commit().await.unwrap();
    assert_eq!(
        service
            .write_personal(&user.id, None, write("overflow", &"x".repeat(65_536), None))
            .await
            .unwrap_err()
            .code,
        "PROMPT_LIMIT_EXCEEDED"
    );
    assert_eq!(service.list_personal(&user.id).await.unwrap().len(), 255);
    sqlx::query("DELETE FROM users WHERE id=?")
        .bind(&user.id)
        .execute(db.pool())
        .await
        .unwrap();
    assert!(service.list_personal(&user.id).await.unwrap().is_empty());
    assert!(service.list_personal(USER).await.unwrap().is_empty());
}

#[tokio::test]
async fn real_auth_csrf_and_strict_dtos_protect_prompt_routes() {
    use aionui_auth::{AuthIdentityMode, AuthState, CookieConfig, JwtService, auth_middleware, csrf_middleware};
    use aionui_db::SqliteUserRepository;
    use aionui_extension::prompt_templates::{PromptTemplateRouterState, prompt_template_routes};
    use axum::{body::Body, http::Request, middleware};
    use tower::ServiceExt;
    let (db, _preferences, service, _events) = fixture().await;
    let jwt = Arc::new(JwtService::new("prompt-test-secret".into()));
    let token = jwt.sign(USER, USER).unwrap();
    let auth = AuthState {
        jwt_service: jwt,
        user_repo: Arc::new(SqliteUserRepository::new(db.pool().clone())),
        identity_mode: AuthIdentityMode::UserSession,
        runtime_token_verifier: None,
    };
    let app = prompt_template_routes(PromptTemplateRouterState { service })
        .route_layer(middleware::from_fn_with_state(auth, auth_middleware))
        .layer(middleware::from_fn_with_state(
            Arc::new(CookieConfig {
                secure: false,
                same_site: "Lax",
            }),
            csrf_middleware,
        ));
    let get = Request::get("/api/prompt-templates/personal")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        app.clone().oneshot(get).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    let request = |body: serde_json::Value, csrf: bool| {
        let mut request = Request::post("/api/prompt-templates/personal")
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {token}"));
        if csrf {
            request = request
                .header("cookie", "aionui-csrf-token=fixture")
                .header("x-csrf-token", "fixture");
        }
        request.body(Body::from(body.to_string())).unwrap()
    };
    let content = json!({"name":"name","tags":[],"body":"plain text"});
    assert_eq!(
        app.clone()
            .oneshot(request(content.clone(), false))
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        app.clone()
            .oneshot(request(json!({"name":"name","body":"text","owner":USER}), true))
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        app.clone()
            .oneshot(request(
                json!({"name":"name","body":"text","expectedRevision":null}),
                true
            ))
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        app.clone()
            .oneshot(request(json!({"name":"name","body":"x".repeat(524_288)}), true))
            .await
            .unwrap()
            .status(),
        StatusCode::PAYLOAD_TOO_LARGE
    );
    let response = app.clone().oneshot(request(content.clone(), true)).await.unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let created: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let update = Request::put(format!(
        "/api/prompt-templates/personal/{}",
        created["data"]["template"]["id"].as_str().unwrap()
    ))
    .header("content-type", "application/json")
    .header("authorization", format!("Bearer {token}"))
    .header("cookie", "aionui-csrf-token=fixture")
    .header("x-csrf-token", "fixture")
    .body(Body::from(
        json!({"name":"name","body":"new","expectedRevision":1,"origin":null}).to_string(),
    ))
    .unwrap();
    assert_eq!(app.oneshot(update).await.unwrap().status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn scheduler_checks_at_startup_and_1800_seconds_without_a_renderer() {
    use aionui_db::SqliteUserRepository;
    use aionui_extension::prompt_templates::spawn_prompt_template_sync;
    let (db, preferences, service, events) = fixture().await;
    let (url, _mode, platform_task) = platform().await;
    let mut notifications = events.subscribe();
    preferences
        .upsert_batch(
            USER,
            &[("capabilityFactory.url", &serde_json::to_string(&url).unwrap())],
        )
        .await
        .unwrap();
    let keep_clock_explicit = tokio::spawn(async {
        loop {
            tokio::task::yield_now().await;
        }
    });
    tokio::time::pause();
    let job = spawn_prompt_template_sync(service.clone(), Arc::new(SqliteUserRepository::new(db.pool().clone())));
    tokio::task::yield_now().await;
    tokio::time::advance(std::time::Duration::from_secs(9)).await;
    assert!(service.public(USER).await.unwrap().last_attempt_at.is_none());
    // Tokio's timer wheel rounds deadlines to milliseconds.
    tokio::time::advance(std::time::Duration::from_millis(1001)).await;
    loop {
        if notifications.recv().await.unwrap().data["scope"] == "public" {
            break;
        }
    }
    let first = service.public(USER).await.unwrap();
    assert!(first.last_attempt_at.is_some());
    assert!(!first.syncing);
    sqlx::query("UPDATE prompt_template_cache SET last_attempt_at='fixture-marker' WHERE user_id=?")
        .bind(USER)
        .execute(db.pool())
        .await
        .unwrap();
    tokio::time::advance(std::time::Duration::from_secs(1799)).await;
    assert_eq!(
        service.public(USER).await.unwrap().last_attempt_at.as_deref(),
        Some("fixture-marker")
    );
    tokio::time::advance(std::time::Duration::from_secs(1)).await;
    loop {
        if notifications.recv().await.unwrap().data["scope"] == "public" {
            break;
        }
    }
    assert_ne!(
        service.public(USER).await.unwrap().last_attempt_at.as_deref(),
        Some("fixture-marker")
    );
    job.abort();
    keep_clock_explicit.abort();
    platform_task.abort();
}

#[tokio::test]
async fn simultaneous_sync_triggers_share_the_same_in_flight_fetch() {
    use std::sync::atomic::AtomicUsize;
    let (_db, preferences, service, _events) = fixture().await;
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let requests = Arc::new(AtomicUsize::new(0));
    let (handler_entered, handler_release, handler_requests) = (entered.clone(), release.clone(), requests.clone());
    let app = Router::new()
        .route(
            "/health",
            get(|| async { Json(json!({"promptTemplateSchemaVersion":1})) }),
        )
        .route(
            "/api/prompt-templates/catalog",
            get(move || {
                let (entered, release, requests) = (
                    handler_entered.clone(),
                    handler_release.clone(),
                    handler_requests.clone(),
                );
                async move {
                    requests.fetch_add(1, Ordering::SeqCst);
                    entered.notify_one();
                    release.notified().await;
                    Json(json!({"schemaVersion":1,"catalogRevision":1,"items":[]}))
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let platform_task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    preferences
        .upsert_batch(
            USER,
            &[("capabilityFactory.url", &serde_json::to_string(&url).unwrap())],
        )
        .await
        .unwrap();
    let first_service = service.clone();
    let first = tokio::spawn(async move { first_service.sync(USER, false).await });
    tokio::time::timeout(std::time::Duration::from_secs(5), entered.notified())
        .await
        .unwrap();
    let mut waiting = tokio::task::JoinSet::new();
    for _ in 0..3 {
        let service = service.clone();
        waiting.spawn(async move { service.sync(USER, false).await });
    }
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    release.notify_one();
    assert_eq!(
        tokio::time::timeout(std::time::Duration::from_secs(5), first)
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .catalog_revision,
        1
    );
    while let Some(result) = tokio::time::timeout(std::time::Duration::from_secs(5), waiting.join_next())
        .await
        .unwrap()
    {
        assert_eq!(result.unwrap().unwrap().catalog_revision, 1);
    }
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    platform_task.abort();
}

#[tokio::test]
async fn favorites_enforce_the_user_quota_but_allow_idempotent_add_at_the_limit() {
    let (db, preferences, service, _events) = fixture().await;
    let (url, _mode, platform_task) = platform().await;
    preferences
        .upsert_batch(
            USER,
            &[("capabilityFactory.url", &serde_json::to_string(&url).unwrap())],
        )
        .await
        .unwrap();
    service.sync(USER, false).await.unwrap();
    let mut tx = db.pool().begin().await.unwrap();
    for _ in 0..1000 {
        sqlx::query("INSERT INTO prompt_template_favorites VALUES (?,?,?,?,?,?)")
            .bind(USER)
            .bind(uuid::Uuid::new_v4().to_string())
            .bind(&url)
            .bind(uuid::Uuid::new_v4().to_string())
            .bind("fixture")
            .bind("2026-11-19")
            .execute(&mut *tx)
            .await
            .unwrap();
    }
    tx.commit().await.unwrap();
    assert_eq!(
        service.add_favorite(USER, ID).await.unwrap_err().code,
        "PROMPT_LIMIT_EXCEEDED"
    );
    assert_eq!(service.favorites(USER).await.unwrap().len(), 1000);
    sqlx::query("DELETE FROM prompt_template_favorites WHERE favorite_id=(SELECT favorite_id FROM prompt_template_favorites WHERE user_id=? LIMIT 1)")
        .bind(USER).execute(db.pool()).await.unwrap();
    let favorite = service.add_favorite(USER, ID).await.unwrap();
    assert_eq!(
        service.add_favorite(USER, ID).await.unwrap().favorite_id,
        favorite.favorite_id
    );
    assert_eq!(service.favorites(USER).await.unwrap().len(), 1000);
    platform_task.abort();
}

#[tokio::test]
async fn scheduler_limits_concurrent_users_to_four_and_drains_the_queue() {
    use aionui_db::{IUserRepository, SqliteUserRepository};
    use aionui_extension::prompt_templates::spawn_prompt_template_sync;
    use std::sync::atomic::AtomicUsize;
    let (db, preferences, service, events) = fixture().await;
    let users = Arc::new(SqliteUserRepository::new(db.pool().clone()));
    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let entered = Arc::new(AtomicUsize::new(0));
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let (handler_active, handler_peak, handler_entered, handler_gate) =
        (active.clone(), peak.clone(), entered.clone(), gate.clone());
    let app = Router::new()
        .route(
            "/health",
            get(move || {
                let (active, peak, entered, gate) = (
                    handler_active.clone(),
                    handler_peak.clone(),
                    handler_entered.clone(),
                    handler_gate.clone(),
                );
                async move {
                    let count = active.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(count, Ordering::SeqCst);
                    entered.fetch_add(1, Ordering::SeqCst);
                    gate.acquire().await.unwrap().forget();
                    active.fetch_sub(1, Ordering::SeqCst);
                    Json(json!({"promptTemplateSchemaVersion":1}))
                }
            }),
        )
        .route(
            "/api/prompt-templates/catalog",
            get(|| async { Json(json!({"schemaVersion":1,"catalogRevision":1,"items":[]})) }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = serde_json::to_string(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
    let platform_task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    preferences
        .upsert_batch(USER, &[("capabilityFactory.url", &url)])
        .await
        .unwrap();
    for number in 0..6 {
        let user = users
            .create_user(&format!("prompt-scheduler-{number}"), "fixture-hash")
            .await
            .unwrap();
        preferences
            .upsert_batch(&user.id, &[("capabilityFactory.url", &url)])
            .await
            .unwrap();
    }
    let mut notifications = events.subscribe();
    let keep_clock_explicit = tokio::spawn(async {
        loop {
            tokio::task::yield_now().await;
        }
    });
    tokio::time::pause();
    let job = spawn_prompt_template_sync(service, users);
    tokio::time::advance(std::time::Duration::from_millis(10_001)).await;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while entered.load(Ordering::SeqCst) < 4 {
        assert!(
            std::time::Instant::now() < deadline,
            "four scheduled users must reach health"
        );
        tokio::task::yield_now().await;
    }
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert_eq!(entered.load(Ordering::SeqCst), 4);
    assert_eq!(active.load(Ordering::SeqCst), 4);
    gate.add_permits(7);
    let mut completed = 0;
    while completed < 7 {
        assert!(std::time::Instant::now() < deadline, "all seven users must finish");
        while let Ok(event) = notifications.try_recv() {
            completed += usize::from(event.data["scope"] == "public");
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(entered.load(Ordering::SeqCst), 7);
    assert_eq!(peak.load(Ordering::SeqCst), 4);
    assert_eq!(active.load(Ordering::SeqCst), 0);
    job.abort();
    keep_clock_explicit.abort();
    platform_task.abort();
}
