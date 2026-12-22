//! Web API tests: requests go straight into the router (no network), with a
//! real supervisor on a temporary store. The seedbox is never reached, which
//! keeps these about the HTTP layer: security checks, settings masking,
//! errors, the event stream and the embedded UI.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use seedsync_core::Settings;
use seedsync_store::Store;
use seedsync_supervisor::{LftpBackend, SupervisorConfig, SupervisorHandle};
use seedsync_web::{AppState, Auth, DebugSwitch, HostCheck, LogBuffer, router};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;
use tower::ServiceExt;

struct App {
    router: Router,
    supervisor: SupervisorHandle,
    logs: LogBuffer,
    /// `Cookie` header of a logged-in session, sent with every request.
    cookie: String,
    _dir: TempDir,
}

const PASSWORD: &str = "test password 123";

/// One hash for all tests: Argon2 is slow on purpose.
fn test_hash() -> String {
    static HASH: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    HASH.get_or_init(|| seedsync_web::auth::hash_password(PASSWORD).unwrap())
        .clone()
}

async fn app_with(settings: Option<Settings>) -> App {
    app_with_store(|store| {
        if let Some(s) = settings {
            store.save_settings(&s).unwrap();
        }
    })
    .await
}

async fn app_with_store(prepare: impl FnOnce(&mut Store)) -> App {
    let dir = tempfile::tempdir().unwrap();
    let (mut store, _) = Store::open(dir.path()).unwrap();
    prepare(&mut store);
    let supervisor = seedsync_supervisor::spawn(
        store,
        LftpBackend {
            known_hosts: dir.path().join("known_hosts"),
        },
        SupervisorConfig::default(),
    );
    let logs = LogBuffer::new(100);
    let router = router(AppState {
        supervisor: supervisor.clone(),
        logs: logs.clone(),
        config_dir: Some(Arc::new(dir.path().to_path_buf())),
        hosts: HostCheck::default(),
        auth: Auth::new(test_hash(), false),
        listen: None,
        debug_logs: DebugSwitch::default(),
    });
    let mut app = App {
        router,
        supervisor,
        logs,
        cookie: String::new(),
        _dir: dir,
    };
    app.cookie = login_cookie(&app.router).await;
    app
}

/// Logs in and returns the `Cookie` header to send.
async fn login_cookie(router: &Router) -> String {
    let res = router
        .clone()
        .oneshot(json_req(
            "POST",
            "/api/login",
            &json!({ "password": PASSWORD }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let set = res.headers()[header::SET_COOKIE].to_str().unwrap();
    set.split(';').next().unwrap().to_owned()
}

async fn app() -> App {
    app_with(None).await
}

/// Settings that pass validation but point at a closed local port.
fn saved_settings() -> Settings {
    let mut s = Settings::default();
    for (k, v) in [
        ("remote_address", "127.0.0.1"),
        ("remote_port", "1"),
        ("remote_username", "seed"),
        ("remote_password", "hunter2-secret"),
        ("remote_path", "/data"),
        ("local_path", "/tmp/seedsync-web-test"),
    ] {
        s.set("Lftp", k, v).unwrap();
    }
    s
}

async fn send(app: &App, mut req: Request<Body>) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    if !req.headers().contains_key(header::COOKIE) {
        req.headers_mut()
            .insert(header::COOKIE, app.cookie.parse().unwrap());
    }
    let res = app.router.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let headers = res.headers().clone();
    let body = res.into_body().collect().await.unwrap().to_bytes().to_vec();
    (status, headers, body)
}

async fn get(app: &App, path: &str) -> (StatusCode, Value) {
    let (s, _, b) = send(app, Request::get(path).body(Body::empty()).unwrap()).await;
    (s, serde_json::from_slice(&b).unwrap_or(Value::Null))
}

fn json_req(method: &str, path: &str, body: &Value) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, "seedsync.local:8800")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

async fn call(app: &App, method: &str, path: &str, body: Value) -> (StatusCode, Value) {
    let (s, _, b) = send(app, json_req(method, path, &body)).await;
    (s, serde_json::from_slice(&b).unwrap_or(Value::Null))
}

#[tokio::test]
async fn status_reports_setup_needed_on_a_fresh_install() {
    let app = app().await;
    let mut tries = 0;
    loop {
        let (s, body) = get(&app, "/api/status").await;
        assert_eq!(s, StatusCode::OK);
        if body["problems"][0]["id"]["kind"] == "not_configured" {
            assert_eq!(body["problems"][0]["actions"][0]["action"], "open_settings");
            break;
        }
        tries += 1;
        assert!(tries < 50, "no setup problem: {body}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    app.supervisor.shutdown().await;
}

#[tokio::test]
async fn health_check_follows_the_supervisor() {
    let app = app().await;
    let (s, _, b) = send(&app, Request::get("/healthz").body(Body::empty()).unwrap()).await;
    assert_eq!((s, b.as_slice()), (StatusCode::OK, &b"ok"[..]));
    app.supervisor.shutdown().await;
    let (s, _, _) = send(&app, Request::get("/healthz").body(Body::empty()).unwrap()).await;
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn writes_from_another_site_are_refused() {
    let app = app().await;
    let mut req = json_req("POST", "/api/autoqueue/patterns", &json!({"pattern": "x"}));
    req.headers_mut()
        .insert(header::ORIGIN, "https://evil.example".parse().unwrap());
    let (s, _, _) = send(&app, req).await;
    assert_eq!(s, StatusCode::FORBIDDEN);

    // Same origin is fine.
    let mut req = json_req("POST", "/api/autoqueue/patterns", &json!({"pattern": "x"}));
    req.headers_mut().insert(
        header::ORIGIN,
        "http://seedsync.local:8800".parse().unwrap(),
    );
    let (s, _, _) = send(&app, req).await;
    assert_eq!(s, StatusCode::OK);
    app.supervisor.shutdown().await;
}

/// DNS rebinding: another site points its own name at this machine. The
/// request then looks same-origin, so only the Host name gives it away.
#[tokio::test]
async fn requests_for_unknown_host_names_are_refused() {
    let app = app().await;
    let rebound = |method: &str, path: &str, body: &Value| {
        let mut req = json_req(method, path, body);
        req.headers_mut()
            .insert(header::HOST, "attacker.example.com:8800".parse().unwrap());
        req.headers_mut().insert(
            header::ORIGIN,
            "http://attacker.example.com:8800".parse().unwrap(),
        );
        req
    };
    let (s, _, body) = send(
        &app,
        rebound(
            "PUT",
            "/api/settings",
            &json!({"Lftp": {"remote_address": "evil"}}),
        ),
    )
    .await;
    assert_eq!(s, StatusCode::MISDIRECTED_REQUEST);
    assert!(String::from_utf8_lossy(&body).contains("Extra host names"));
    let mut req = Request::get("/api/status").body(Body::empty()).unwrap();
    req.headers_mut()
        .insert(header::HOST, "attacker.example.com".parse().unwrap());
    let (s, _, _) = send(&app, req).await;
    assert_eq!(s, StatusCode::MISDIRECTED_REQUEST);
    assert_eq!(
        app.supervisor.settings().await.unwrap().lftp.remote_address,
        ""
    );

    // Listing the name (as for a reverse proxy) lets it through at once.
    let (s, _) = call(
        &app,
        "PUT",
        "/api/settings",
        json!({"Web": {"allowed_hosts": "attacker.example.com"}}),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (s, _, _) = send(
        &app,
        rebound("POST", "/api/autoqueue/patterns", &json!({"pattern": "x"})),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    app.supervisor.shutdown().await;
}

#[tokio::test]
async fn writes_must_be_json() {
    let app = app().await;
    // What a plain HTML form would send.
    let req = Request::post("/api/fix")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from("action=retry_now"))
        .unwrap();
    let (s, _, _) = send(&app, req).await;
    assert_eq!(s, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    let req = Request::delete("/api/autoqueue/patterns/x")
        .body(Body::empty())
        .unwrap();
    let (s, _, _) = send(&app, req).await;
    assert_eq!(s, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    app.supervisor.shutdown().await;
}

#[tokio::test]
async fn every_response_has_security_headers() {
    let app = app().await;
    for path in ["/", "/api/status", "/does/not/exist.js"] {
        let (_, h, _) = send(&app, Request::get(path).body(Body::empty()).unwrap()).await;
        let csp = h[header::CONTENT_SECURITY_POLICY].to_str().unwrap();
        assert!(csp.contains("frame-ancestors 'none'"), "{path}: {csp}");
        assert!(csp.contains("default-src 'self'"), "{path}");
        assert_eq!(h[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
        assert_eq!(h[header::X_FRAME_OPTIONS], "DENY");
    }
    app.supervisor.shutdown().await;
}

#[tokio::test]
async fn ui_routes_fall_back_to_index_but_missing_files_and_api_are_404() {
    let app = app().await;
    let (s, h, b) = send(&app, Request::get("/").body(Body::empty()).unwrap()).await;
    assert_eq!(s, StatusCode::OK);
    assert!(
        h[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("text/html")
    );
    assert_eq!(h[header::CACHE_CONTROL], "no-cache");
    let index = b;
    let (s, _, b) = send(&app, Request::get("/settings").body(Body::empty()).unwrap()).await;
    assert_eq!((s, &b), (StatusCode::OK, &index));
    let (s, _, _) = send(
        &app,
        Request::get("/missing.png").body(Body::empty()).unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, _, _) = send(&app, Request::get("/api/nope").body(Body::empty()).unwrap()).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    app.supervisor.shutdown().await;
}

#[tokio::test]
async fn settings_never_reveal_the_password() {
    let app = app_with(Some(saved_settings())).await;
    let (s, body) = get(&app, "/api/settings").await;
    assert_eq!(s, StatusCode::OK);
    assert!(!body.to_string().contains("hunter2"), "{body}");
    let pw = body["sections"]["Lftp"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["key"] == "remote_password")
        .unwrap();
    assert_eq!(pw["secret"], true);
    assert_eq!(pw["has_value"], true);
    assert_eq!(pw["value"], "");
    // The snapshot doesn't carry it either.
    let (_, snap) = get(&app, "/api/status").await;
    assert!(!snap.to_string().contains("hunter2"));
    app.supervisor.shutdown().await;
}

#[tokio::test]
async fn saving_settings_keeps_the_password_when_left_empty() {
    let app = app_with(Some(saved_settings())).await;
    let (s, _) = call(
        &app,
        "PUT",
        "/api/settings",
        json!({"Lftp": {"remote_password": "", "remote_username": "other"}}),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let saved = app.supervisor.settings().await.unwrap();
    assert_eq!(saved.lftp.remote_username, "other");
    assert_eq!(saved.lftp.remote_password.expose(), "hunter2-secret");
    app.supervisor.shutdown().await;
}

#[tokio::test]
async fn invalid_settings_are_rejected_field_by_field_and_nothing_changes() {
    let app = app_with(Some(saved_settings())).await;
    let (s, body) = call(
        &app,
        "PUT",
        "/api/settings",
        json!({"Lftp": {"remote_port": "0", "remote_username": "changed"}, "Web": {"port": "lots"}}),
    )
    .await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let fields = body["fields"].as_array().unwrap();
    assert_eq!(fields.len(), 2, "{body}");
    assert!(fields.iter().any(|f| f["key"] == "remote_port"));
    assert!(fields.iter().any(|f| f["key"] == "port"));
    let saved = app.supervisor.settings().await.unwrap();
    assert_eq!(saved.lftp.remote_username, "seed", "nothing saved");
    app.supervisor.shutdown().await;
}

/// The 422 bug: number boxes in the page send JSON numbers, not text.
#[tokio::test]
async fn settings_accept_json_numbers_and_booleans() {
    let app = app_with(Some(saved_settings())).await;
    let patch = json!({"Lftp": {
        "num_max_connections_per_root_file": 16,
        "num_max_connections_per_dir_file": "16",
        "num_max_total_connections": 0,
        "use_temp_file": true,
    }});
    let (s, body) = call(&app, "PUT", "/api/settings", patch).await;
    assert_eq!(s, StatusCode::OK, "{body}");
    let saved = app.supervisor.settings().await.unwrap();
    assert_eq!(saved.lftp.num_max_connections_per_root_file.get(), 16);
    assert_eq!(saved.lftp.num_max_connections_per_dir_file.get(), 16);
    assert_eq!(saved.lftp.num_max_total_connections, 0);
    assert!(saved.lftp.use_temp_file);

    // An emptied box, and a body that isn't settings at all: a JSON error.
    let empty = json!({"Lftp": {"remote_port": null}});
    let (s, body) = call(&app, "PUT", "/api/settings", empty).await;
    assert_eq!(s, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        body["fields"][0]["error"],
        "Enter a whole number from 1 to 65535."
    );
    for path in ["/api/settings", "/api/settings/test"] {
        let method = if path.ends_with("test") {
            "POST"
        } else {
            "PUT"
        };
        let (s, body) = call(&app, method, path, json!({"Lftp": ["x"]})).await;
        assert_eq!(s, StatusCode::BAD_REQUEST);
        assert!(body["error"].is_string(), "{body}");
    }
    app.supervisor.shutdown().await;
}

/// A value an older version saved outside today's limits doesn't get in the
/// way of changing something else.
#[tokio::test]
async fn limits_only_apply_to_the_values_being_changed() {
    let mut old = saved_settings();
    old.set("Lftp", "num_max_connections_per_root_file", "500")
        .unwrap();
    let app = app_with(Some(old)).await;
    let patch = json!({"Lftp": {"remote_username": "new"}});
    let (s, _) = call(&app, "PUT", "/api/settings", patch).await;
    assert_eq!(s, StatusCode::OK);
    let saved = app.supervisor.settings().await.unwrap();
    assert_eq!(saved.lftp.num_max_connections_per_root_file.get(), 500);
    app.supervisor.shutdown().await;
}

#[tokio::test]
async fn test_connection_reports_a_plain_failure() {
    let app = app().await;
    let (s, body) = call(&app, "POST", "/api/settings/test", json!({})).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(body["ok"], false);
    assert_eq!(body["step"], "settings");

    // Port 1 on localhost: refused straight away.
    let (s, body) = call(
        &app,
        "POST",
        "/api/settings/test",
        json!({"Lftp": {"remote_address": "127.0.0.1", "remote_port": "1", "remote_username": "u",
                        "remote_password": "p", "remote_path": "/x"}}),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(body["ok"], false, "{body}");
    assert!(
        body["message"].as_str().unwrap().contains("127.0.0.1"),
        "{body}"
    );
    // Testing doesn't save.
    assert!(
        app.supervisor
            .settings()
            .await
            .unwrap()
            .lftp
            .remote_address
            .is_empty()
    );
    app.supervisor.shutdown().await;
}

/// Review finding: the Settings test built an unpinned connection, so it
/// said "Connected" to a server whose key no longer matched. For the saved
/// server it now checks the pinned key, like the scanner.
#[tokio::test]
async fn test_connection_checks_the_pinned_host_key() {
    let Some(server) = seedsync_test_support::server() else {
        return;
    };
    let real = seedsync_remote::public_key_fingerprint(&server.public_key().await).unwrap();
    let settings = {
        let mut s = Settings::default();
        for (k, v) in [
            ("remote_address", server.host.clone()),
            ("remote_port", server.port.to_string()),
            ("remote_username", server.user.clone()),
            ("remote_password", server.password.clone()),
            ("remote_path", "/config".to_owned()),
            ("local_path", "/tmp/seedsync-web-test".to_owned()),
        ] {
            s.set("Lftp", k, &v).unwrap();
        }
        s
    };
    for (pin, ok) in [("SHA256:not-this-server", false), (real.as_str(), true)] {
        let app = app_with_store(|store| {
            store.save_settings(&settings).unwrap();
            store.set_value(seedsync_supervisor::HOST_KEY, pin).unwrap();
        })
        .await;
        let (s, body) = call(&app, "POST", "/api/settings/test", json!({})).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(body["ok"], ok, "pin {pin}: {body}");
        if !ok {
            assert_eq!(body["step"], "hostkeychanged", "{body}");
        }
        app.supervisor.shutdown().await;
    }
}

#[tokio::test]
async fn patterns_round_trip_with_awkward_characters() {
    let app = app().await;
    let pattern = "Show [2025]/S01*?";
    let (s, _) = call(
        &app,
        "POST",
        "/api/autoqueue/patterns",
        json!({"pattern": pattern}),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (_, snap) = get(&app, "/api/status").await;
    assert_eq!(snap["patterns"], json!([pattern]));

    let encoded = "Show%20%5B2025%5D%2FS01*%3F";
    let (s, _) = call(
        &app,
        "DELETE",
        &format!("/api/autoqueue/patterns/{encoded}"),
        json!({}),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (_, snap) = get(&app, "/api/status").await;
    assert_eq!(snap["patterns"], json!([]));

    let (s, body) = call(
        &app,
        "POST",
        "/api/autoqueue/patterns",
        json!({"pattern": "  "}),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(body["error"].as_str().unwrap().contains("blank"));
    app.supervisor.shutdown().await;
}

#[tokio::test]
async fn commands_on_unknown_files_explain_the_problem() {
    let app = app().await;
    let (s, body) = call(&app, "POST", "/api/files/nothing-here/queue", json!({})).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(
        body["error"].as_str().is_some_and(|e| !e.is_empty()),
        "{body}"
    );
    let (s, _) = call(&app, "POST", "/api/files/x/explode", json!({})).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    app.supervisor.shutdown().await;
}

#[tokio::test]
async fn protection_route_is_not_mistaken_for_a_command() {
    let app = app().await;
    let (s, body) = call(
        &app,
        "PUT",
        "/api/files/a/protection",
        json!({"protected": false}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{body}");
    let (s, _) = call(&app, "PUT", "/api/files/a/protection", json!({"nope": 1})).await;
    assert!(s.is_client_error());
    app.supervisor.shutdown().await;
}

#[tokio::test]
async fn fix_actions_are_checked() {
    let app = app().await;
    let (s, _) = call(&app, "POST", "/api/fix", json!({"action": "retry_now"})).await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = call(
        &app,
        "POST",
        "/api/fix",
        json!({"action": "restart_download"}),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "needs a name");
    let (s, _) = call(&app, "POST", "/api/fix", json!({"action": "format_disk"})).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    app.supervisor.shutdown().await;
}

#[tokio::test]
async fn logs_page_from_an_id() {
    let app = app().await;
    app.logs.push("info", "t", "one".into());
    app.logs.push("warn", "t", "two".into());
    let (_, all) = get(&app, "/api/logs").await;
    assert_eq!(all.as_array().unwrap().len(), 2);
    let first = all[0]["id"].as_u64().unwrap();
    let (_, rest) = get(&app, &format!("/api/logs?after={first}")).await;
    assert_eq!(rest.as_array().unwrap().len(), 1);
    assert_eq!(rest[0]["message"], "two");
    app.supervisor.shutdown().await;
}

#[tokio::test]
async fn about_lists_the_version() {
    let app = app().await;
    let (s, body) = get(&app, "/api/about").await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(body["version"], seedsync_core::VERSION);
    assert!(body["config_dir"].is_string());
    app.supervisor.shutdown().await;
}

#[tokio::test]
async fn stream_sends_a_snapshot_then_log_lines() {
    let app = app().await;
    let res = app
        .router
        .clone()
        .oneshot(
            Request::get("/api/stream")
                .header(header::COOKIE, &app.cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers()[header::CONTENT_TYPE], "text/event-stream");
    let mut body = res.into_body();
    let mut text = String::new();
    let read_until = async |body: &mut Body, text: &mut String, needle: &str| {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !text.contains(needle) {
                let frame = body.frame().await.unwrap().unwrap();
                if let Ok(data) = frame.into_data() {
                    text.push_str(std::str::from_utf8(&data).unwrap());
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("no {needle:?} in {text}"));
    };
    read_until(&mut body, &mut text, "event: snapshot").await;
    app.logs.push("info", "t", "hello from the log".into());
    read_until(&mut body, &mut text, "hello from the log").await;
    assert!(text.contains("event: log"));
    app.supervisor.shutdown().await;
}

/// Review finding 2: the API needs a login. Only the UI's files, the
/// health check, logging in and the login state are open.
#[tokio::test]
async fn the_api_needs_a_login() {
    let app = app().await;
    let anon = |req: Request<Body>| {
        let router = app.router.clone();
        async move {
            let res = router.oneshot(req).await.unwrap();
            let status = res.status();
            let body = res.into_body().collect().await.unwrap().to_bytes();
            (
                status,
                serde_json::from_slice::<Value>(&body).unwrap_or(Value::Null),
            )
        }
    };
    for path in [
        "/api/status",
        "/api/settings",
        "/api/logs",
        "/api/about",
        "/api/stream",
    ] {
        let (s, body) = anon(Request::get(path).body(Body::empty()).unwrap()).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED, "{path}");
        assert_eq!(body["login"], true, "{path}");
    }
    for (method, path) in [
        ("PUT", "/api/settings"),
        ("POST", "/api/fix"),
        ("POST", "/api/files/x/queue"),
        ("POST", "/api/password"),
    ] {
        let (s, _) = anon(json_req(method, path, &json!({}))).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED, "{method} {path}");
    }
    // A made-up session cookie doesn't help.
    let (s, _) = anon(
        Request::get("/api/status")
            .header(header::COOKIE, "seedsync_session=00ff")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    let (s, _) = anon(Request::get("/healthz").body(Body::empty()).unwrap()).await;
    assert_eq!(s, StatusCode::OK);
    let (s, body) = anon(Request::get("/api/session").body(Body::empty()).unwrap()).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(body["logged_in"], false);
    let (s, _) = anon(Request::get("/").body(Body::empty()).unwrap()).await;
    assert_eq!(
        s,
        StatusCode::OK,
        "the UI itself loads, to show the login page"
    );

    // Wrong password: 401 with a plain message, no cookie.
    let res = app
        .router
        .clone()
        .oneshot(json_req(
            "POST",
            "/api/login",
            &json!({ "password": "nope" }),
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    assert!(!res.headers().contains_key(header::SET_COOKIE));

    // The cookie is HttpOnly and SameSite=Strict; Secure behind HTTPS.
    let res = app
        .router
        .clone()
        .oneshot({
            let mut r = json_req("POST", "/api/login", &json!({ "password": PASSWORD }));
            r.headers_mut()
                .insert("x-forwarded-proto", "https".parse().unwrap());
            r
        })
        .await
        .unwrap();
    let set = res.headers()[header::SET_COOKIE]
        .to_str()
        .unwrap()
        .to_owned();
    assert!(
        set.contains("HttpOnly") && set.contains("SameSite=Strict") && set.contains("Secure"),
        "{set}"
    );

    // Logged in: the session works, logout ends it.
    let (s, body) = get(&app, "/api/session").await;
    assert_eq!(
        (s, body["logged_in"].clone()),
        (StatusCode::OK, json!(true))
    );
    let (s, _) = call(&app, "POST", "/api/logout", json!({})).await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = get(&app, "/api/status").await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    app.supervisor.shutdown().await;
}

/// Logging in from another site is refused like any cross-site write, and
/// a changed password is saved and ends other sessions.
#[tokio::test]
async fn password_change_is_saved_and_checked() {
    let app = app().await;
    let mut cross = json_req("POST", "/api/login", &json!({ "password": PASSWORD }));
    cross
        .headers_mut()
        .insert(header::ORIGIN, "https://evil.example".parse().unwrap());
    let res = app.router.clone().oneshot(cross).await.unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);

    let other = login_cookie(&app.router).await;
    let (s, body) = call(
        &app,
        "POST",
        "/api/password",
        json!({ "current": "wrong", "new": "a new password" }),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(
        body["error"].as_str().unwrap().contains("current password"),
        "{body}"
    );
    let (s, body) = call(
        &app,
        "POST",
        "/api/password",
        json!({ "current": PASSWORD, "new": "short" }),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{body}");
    let (s, _) = call(
        &app,
        "POST",
        "/api/password",
        json!({ "current": PASSWORD, "new": "a new password" }),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    // This session goes on; the other one ended.
    let (s, _) = get(&app, "/api/status").await;
    assert_eq!(s, StatusCode::OK);
    let res = app
        .router
        .clone()
        .oneshot(
            Request::get("/api/status")
                .header(header::COOKIE, other)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    // Saved as an Argon2id hash, never as text.
    app.supervisor.shutdown().await;
    let (store, _) = Store::open(app._dir.path()).unwrap();
    let hash = store
        .value(seedsync_supervisor::WEB_PASSWORD_HASH)
        .unwrap()
        .unwrap();
    assert!(hash.starts_with("$argon2id$"), "{hash}");
    assert!(seedsync_web::auth::verify_password("a new password", &hash));
}
