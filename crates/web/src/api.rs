//! The REST API and the live event stream.
//!
//! All changes are `POST`/`PUT`/`DELETE` with a JSON body, never a `GET`
//! with values in the URL (SeedSync v0.8.6 sent settings, including the
//! password, that way). Requests that change something must be JSON and,
//! when the browser sends an `Origin`, come from this same host: a web page
//! on another site can't make the browser change SeedSync's settings.

use crate::AppState;
use crate::input::{self, Input};
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use futures_util::stream::{self, Stream, StreamExt};
use seedsync_core::{AutoQueuePattern, Command, Settings};
use seedsync_supervisor::FixAction;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::time::Duration;
use tokio_stream::wrappers::{BroadcastStream, WatchStream};

/// An error answer: `{"error": "..."}` with a status code.
#[derive(Debug)]
pub struct ApiError(StatusCode, String);

impl ApiError {
    fn bad(msg: impl Into<String>) -> Self {
        Self(StatusCode::BAD_REQUEST, msg.into())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

type ApiResult<T = Json<Value>> = Result<T, ApiError>;

fn ok() -> ApiResult {
    Ok(Json(json!({ "ok": true })))
}

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/status", get(status))
        .route("/api/stream", get(stream))
        .route("/api/logs", get(logs))
        .route("/api/about", get(about))
        .route("/api/settings", get(get_settings).put(put_settings))
        .route("/api/settings/test", post(test_connection))
        .route("/api/files/{name}/{command}", post(file_command))
        .route("/api/files/{name}/protection", put(set_protection))
        .route("/api/fix", post(fix))
        .route(
            "/api/autoqueue/patterns",
            post(add_pattern).delete(remove_pattern_by_body),
        )
        .route("/api/autoqueue/patterns/{pattern}", delete(remove_pattern))
        .route("/api/login", post(login))
        .route("/api/logout", post(logout))
        .route("/api/session", get(session))
        .route("/api/password", post(change_password))
        .route("/healthz", get(health))
}

#[derive(Deserialize)]
struct LoginBody {
    password: String,
}

/// True when a reverse proxy says the page was opened over HTTPS, so the
/// cookie gets `Secure`.
fn over_https(headers: &HeaderMap) -> bool {
    headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("https"))
}

type Peer = axum::Extension<axum::extract::ConnectInfo<std::net::SocketAddr>>;

/// The caller's address (unknown in tests that skip the TCP layer).
fn client_ip(peer: Option<&Peer>) -> std::net::IpAddr {
    peer.map_or(std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED), |p| {
        p.0.0.ip()
    })
}

async fn login(
    State(s): State<AppState>,
    peer: Option<Peer>,
    headers: HeaderMap,
    Json(body): Json<LoginBody>,
) -> Response {
    let ip = client_ip(peer.as_ref());
    match s.auth.login(ip, body.password).await {
        Ok(token) => (
            [(
                header::SET_COOKIE,
                crate::auth::session_cookie(&token, over_https(&headers)),
            )],
            Json(json!({
                "ok": true,
                "temporary": s.auth.is_temporary(),
                "password_from_env": s.auth.is_from_env(),
            })),
        )
            .into_response(),
        Err(crate::auth::LoginError::Wrong) => {
            tracing::warn!(%ip, "wrong web UI password");
            ApiError(StatusCode::UNAUTHORIZED, "wrong password".into()).into_response()
        }
        Err(crate::auth::LoginError::LockedOut(wait)) => {
            let minutes = wait.as_secs().div_ceil(60).max(1);
            (
                StatusCode::TOO_MANY_REQUESTS,
                [(header::RETRY_AFTER, wait.as_secs().max(1).to_string())],
                Json(json!({ "error": format!(
                    "too many wrong passwords; try again in {minutes} minute{}",
                    if minutes == 1 { "" } else { "s" }
                ) })),
            )
                .into_response()
        }
    }
}

fn session_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::COOKIE)
        .and_then(|v| v.to_str().ok())
        .and_then(crate::auth::token_from_cookies)
}

async fn logout(State(s): State<AppState>, headers: HeaderMap) -> Response {
    if let Some(t) = session_token(&headers) {
        s.auth.logout(t);
    }
    (
        [(header::SET_COOKIE, crate::auth::clear_cookie())],
        Json(json!({ "ok": true })),
    )
        .into_response()
}

async fn session(State(s): State<AppState>, headers: HeaderMap) -> Response {
    let logged_in = session_token(&headers).is_some_and(|t| s.auth.check(t));
    Json(json!({
        "logged_in": logged_in,
        "temporary": logged_in && s.auth.is_temporary(),
        "password_from_env": logged_in && s.auth.is_from_env(),
    }))
    .into_response()
}

#[derive(Deserialize)]
struct PasswordBody {
    current: String,
    new: String,
}

async fn change_password(
    State(s): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<PasswordBody>,
) -> ApiResult {
    let hash = s
        .auth
        .new_hash(body.current, body.new)
        .await
        .map_err(ApiError::bad)?;
    s.supervisor
        .save_web_password(hash.clone())
        .await
        .map_err(ApiError::bad)?;
    s.auth.set_hash(hash, session_token(&headers));
    tracing::info!("web UI password changed; other sessions logged out");
    ok()
}

/// Refuses cross-site requests that change things. Browsers always send
/// `Origin` on cross-site POST/PUT/DELETE; a different host means another
/// site is trying. JSON is also required, which a plain HTML form can't send.
pub(crate) fn check_write(method: &Method, headers: &HeaderMap) -> Result<(), ApiError> {
    if matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS) {
        return Ok(());
    }
    if let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
        let host = headers
            .get(header::HOST)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        let origin_host = origin.split_once("://").map_or(origin, |(_, rest)| rest);
        if origin_host != host {
            return Err(ApiError(
                StatusCode::FORBIDDEN,
                "request from another site refused".into(),
            ));
        }
    }
    let is_json = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("application/json"));
    if !is_json {
        return Err(ApiError(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "send JSON (Content-Type: application/json)".into(),
        ));
    }
    Ok(())
}

async fn status(State(s): State<AppState>) -> Response {
    Json(&*s.supervisor.snapshot()).into_response()
}

/// Server-Sent Events: a `snapshot` event on every change (at most every
/// 250 ms) and a `log` event per log line. Browsers reconnect on their own.
async fn stream(State(s): State<AppState>) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let snapshots = WatchStream::new(s.supervisor.subscribe())
        .throttle_last(Duration::from_millis(250))
        .map(|snap| {
            Ok(Event::default()
                .event("snapshot")
                .json_data(&*snap)
                .unwrap_or_default())
        });
    let logs = BroadcastStream::new(s.logs.subscribe()).filter_map(|line| async move {
        // A slow client that missed lines just carries on; it can reload them.
        line.ok().map(|l| {
            Ok(Event::default()
                .event("log")
                .json_data(&l)
                .unwrap_or_default())
        })
    });
    Sse::new(stream::select(snapshots, logs))
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
}

trait ThrottleLast: Stream + Sized {
    /// Passes the newest item at most once per `every`.
    fn throttle_last(self, every: Duration) -> impl Stream<Item = Self::Item>;
}

impl<S: Stream + Unpin + Send + 'static> ThrottleLast for S
where
    S::Item: Send,
{
    fn throttle_last(self, every: Duration) -> impl Stream<Item = S::Item> {
        stream::unfold(
            (self, None::<tokio::time::Instant>),
            move |(mut inner, last)| async move {
                let item = inner.next().await?;
                if let Some(last) = last {
                    tokio::time::sleep_until(last + every).await;
                }
                // Skip anything that arrived while waiting; keep the newest.
                let mut item = item;
                while let Some(Some(newer)) = futures_util::FutureExt::now_or_never(inner.next()) {
                    item = newer;
                }
                Some((item, (inner, Some(tokio::time::Instant::now()))))
            },
        )
    }
}

#[derive(Deserialize)]
struct LogsQuery {
    #[serde(default)]
    after: u64,
}

async fn logs(State(s): State<AppState>, Query(q): Query<LogsQuery>) -> Response {
    Json(s.logs.since(q.after)).into_response()
}

async fn about(State(s): State<AppState>) -> Response {
    let lftp = seedsync_transfer::lftp_version(std::path::Path::new("lftp"))
        .await
        .ok();
    Json(json!({
        "app": seedsync_core::APP_NAME,
        "version": seedsync_core::VERSION,
        "lftp_version": lftp,
        "ui_built": env!("SEEDSYNC_UI_BUILT") == "1",
        "config_dir": s.config_dir.as_ref().map(|p| p.display().to_string()),
    }))
    .into_response()
}

async fn health(State(s): State<AppState>) -> Response {
    if s.supervisor.is_alive() {
        (StatusCode::OK, "ok").into_response()
    } else {
        (StatusCode::SERVICE_UNAVAILABLE, "supervisor stopped").into_response()
    }
}

/// One setting as the UI sees it.
#[derive(Serialize)]
struct SettingView {
    key: &'static str,
    /// Text value. Always empty for a secret.
    value: String,
    secret: bool,
    /// For a secret: whether one is saved.
    has_value: bool,
}

fn settings_view(settings: &Settings) -> BTreeMap<&'static str, Vec<SettingView>> {
    let mut out: BTreeMap<&'static str, Vec<SettingView>> = BTreeMap::new();
    for (section, key, value) in settings.entries() {
        let secret = Settings::is_secret(section, key);
        out.entry(section).or_default().push(SettingView {
            key,
            has_value: !value.is_empty(),
            value: if secret { String::new() } else { value },
            secret,
        });
    }
    out
}

async fn get_settings(State(s): State<AppState>) -> ApiResult<Response> {
    let settings = s.supervisor.settings().await.map_err(ApiError::bad)?;
    let missing: Vec<String> = settings
        .missing_required()
        .iter()
        .map(|(s, k)| format!("{s}.{k}"))
        .collect();
    Ok(Json(json!({ "sections": settings_view(&settings), "missing": missing })).into_response())
}

/// `{"Lftp": {"remote_address": "box.example", ...}, ...}`. Keys left out
/// keep their value; an empty secret keeps the saved one.
type SettingsPatch = BTreeMap<String, BTreeMap<String, Input>>;

/// The patch, or a readable error instead of axum's plain-text one.
fn read_patch(body: Result<Json<SettingsPatch>, JsonRejection>) -> Result<SettingsPatch, ApiError> {
    body.map(|Json(p)| p).map_err(|e| {
        ApiError::bad(format!(
            "could not read the settings sent: {}",
            e.body_text()
        ))
    })
}

fn field_error(section: &str, key: &str, error: &str) -> Value {
    json!({ "section": section, "key": key, "error": error })
}

fn invalid(errors: &[Value]) -> Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(json!({ "error": "some values are invalid", "fields": errors })),
    )
        .into_response()
}

/// Settings that are fine by themselves but would lock the user out of
/// SeedSync or stop it from working.
async fn check_consequences(
    s: &AppState,
    headers: &HeaderMap,
    old: &Settings,
    new: &Settings,
) -> Vec<Value> {
    let mut errors = Vec::new();
    // Without a folder to extract to, SeedSync would stop syncing entirely.
    let c = &new.controller;
    if !c.use_local_path_as_extract_path && c.extract_path.is_empty() && *c != old.controller {
        errors.push(field_error(
            "Controller",
            "extract_path",
            "Enter the folder to extract to.",
        ));
    }
    // A port that can't be opened would keep SeedSync from starting again.
    if new.web.port != old.web.port
        && let Some(listen) = s.listen
        && new.web.port.get() != listen.port()
    {
        let addr = std::net::SocketAddr::new(listen.ip(), new.web.port.get());
        if let Err(e) = tokio::net::TcpListener::bind(addr).await {
            let why = match e.kind() {
                std::io::ErrorKind::AddrInUse => "another program is using it".to_owned(),
                std::io::ErrorKind::PermissionDenied => {
                    "SeedSync isn't allowed to; pick one above 1023".to_owned()
                }
                _ => e.to_string(),
            };
            errors.push(field_error(
                "Web",
                "port",
                &format!("Can't open port {}: {why}.", new.web.port),
            ));
        }
    }
    // Removing the name this very page was opened by would lock it out.
    let host = headers.get(header::HOST).and_then(|v| v.to_str().ok());
    if new.web.allowed_hosts != old.web.allowed_hosts
        && s.hosts.allows(host)
        && !crate::HostCheck::new(&new.web.allowed_hosts).allows(host)
    {
        errors.push(field_error(
            "Web",
            "allowed_hosts",
            &format!(
                "You have this page open as {}. Keep that name in the list, or open SeedSync by its IP address first.",
                host.unwrap_or("")
            ),
        ));
    }
    errors
}

fn apply_patch(mut settings: Settings, patch: &SettingsPatch) -> Result<Settings, Vec<Value>> {
    let mut errors = Vec::new();
    for (section, values) in patch {
        for (key, value) in values {
            let value = value.text();
            if Settings::is_secret(section, key) && value.is_empty() {
                continue;
            }
            let result = input::clean(key, &value).and_then(|value| {
                settings
                    .set(section, key, &value)
                    .map_err(|e| e.to_string())
            });
            if let Err(e) = result {
                errors.push(field_error(section, key, &e));
            }
        }
    }
    if errors.is_empty() {
        Ok(settings)
    } else {
        Err(errors)
    }
}

async fn put_settings(
    State(s): State<AppState>,
    headers: HeaderMap,
    patch: Result<Json<SettingsPatch>, JsonRejection>,
) -> ApiResult<Response> {
    let patch = read_patch(patch)?;
    let current = s.supervisor.settings().await.map_err(ApiError::bad)?;
    match apply_patch(current.clone(), &patch) {
        Ok(new) => {
            let errors = check_consequences(&s, &headers, &current, &new).await;
            if !errors.is_empty() {
                return Ok(invalid(&errors));
            }
            let restart_needed = s.listen.is_some_and(|l| {
                new.web.port != current.web.port && new.web.port.get() != l.port()
            });
            let debug = new.general.debug;
            let hosts = new.web.allowed_hosts.clone();
            s.supervisor
                .update_settings(new)
                .await
                .map_err(ApiError::bad)?;
            s.hosts.set(&hosts);
            s.debug_logs.set(debug);
            Ok(Json(json!({ "ok": true, "restart_needed": restart_needed })).into_response())
        }
        Err(errors) => Ok(invalid(&errors)),
    }
}

/// Tries the connection with the given (unsaved) settings: login, then the
/// seedbox folder. Answers with a plain result for the Settings page.
async fn test_connection(
    State(s): State<AppState>,
    patch: Result<Json<SettingsPatch>, JsonRejection>,
) -> ApiResult<Response> {
    let patch = read_patch(patch)?;
    let current = s.supervisor.settings().await.map_err(ApiError::bad)?;
    let current_server = (
        current.lftp.remote_address.clone(),
        current.lftp.remote_port,
    );
    let settings = match apply_patch(current, &patch) {
        Ok(v) => v,
        Err(errors) => return Ok(invalid(&errors)),
    };
    let missing = input::missing_for_test(&settings);
    if !missing.is_empty() {
        let message = format!("Fill in first: {}.", missing.join(", "));
        return Ok(
            Json(json!({ "ok": false, "step": "settings", "message": message })).into_response(),
        );
    }
    let mut target = seedsync_remote::SshTarget::from_settings(&settings);
    // Same server as the saved settings: check it against the pinned key,
    // exactly like the scanner does. A new address has no pin yet.
    if same_server(&current_server, &settings) {
        target.pinned_host_key = s
            .supervisor
            .pinned_host_key()
            .await
            .map_err(ApiError::bad)?
            .fingerprint;
    }
    Ok(Json(try_seedbox(target, settings.lftp.remote_path, TEST_LIMIT).await).into_response())
}

/// How long Test connection may take in all: connecting (20 s at most, like
/// a real scan), finding out how to list, and listing. The page waits a
/// little longer (`TEST_TIMEOUT_MS` in `ui/src/lib/api.ts`), so it always
/// gets the answer.
const TEST_LIMIT: Duration = Duration::from_secs(60);

/// Logs in and lists `path`, within `limit` for everything together.
async fn try_seedbox(
    target: seedsync_remote::SshTarget,
    path: String,
    limit: Duration,
) -> serde_json::Value {
    let mut scanner =
        seedsync_remote::RemoteScanner::new(seedsync_remote::SshClient::new(target), path);
    let result = tokio::time::timeout(limit, scanner.scan()).await;
    let client = scanner.client();
    let logged_in = client.is_connected();
    let fingerprint = client.host_key_fingerprint();
    // Saying goodbye must not hold up the answer when the link hangs.
    let _ = tokio::time::timeout(Duration::from_secs(2), client.close()).await;
    match result {
        Ok(Ok(scan)) => json!({
            "ok": true,
            "message": format!("Connected. The seedbox folder has {} items.", scan.files.len()),
            "host_key": fingerprint,
        }),
        Ok(Err(e)) => json!({
            "ok": false,
            "step": format!("{:?}", e.class()).to_lowercase(),
            "message": e.to_string(),
        }),
        Err(_) => {
            let secs = limit.as_secs();
            let message = if logged_in {
                format!(
                    "The login works, but the seedbox didn't finish listing the folder within \
                     {secs} seconds. That can happen with a very big folder or a busy seedbox. \
                     A normal scan waits longer, so you can save and see if the files show up."
                )
            } else {
                format!("The seedbox didn't finish the login within {secs} seconds.")
            };
            json!({ "ok": false, "step": "temporary", "message": message })
        }
    }
}

/// True when `settings` point at the same seedbox (address and port) as
/// the saved ones, so the saved host key applies. Same rule the supervisor
/// uses to drop the pin when the server changes.
fn same_server(saved: &(String, std::num::NonZeroU16), settings: &Settings) -> bool {
    saved.0 == settings.lftp.remote_address && saved.1 == settings.lftp.remote_port
}

async fn file_command(
    State(s): State<AppState>,
    Path((name, command)): Path<(String, String)>,
) -> ApiResult {
    let sup = &s.supervisor;
    let result = match command.as_str() {
        "queue" => sup.command(&name, Command::Queue).await,
        "stop" => sup.command(&name, Command::Stop).await,
        "extract" => sup.command(&name, Command::Extract).await,
        "delete-local" => sup.command(&name, Command::DeleteLocal).await,
        "delete-remote" => sup.command(&name, Command::DeleteRemote).await,
        "delete-remote-anyway" => sup.command(&name, Command::DeleteRemoteAnyway).await,
        "check" => sup.command(&name, Command::Check).await,
        "download-again" => sup.download_again(&name).await,
        other => {
            return Err(ApiError(
                StatusCode::NOT_FOUND,
                format!("unknown command '{other}'"),
            ));
        }
    };
    result.map_err(ApiError::bad)?;
    ok()
}

#[derive(Deserialize)]
struct Protection {
    protected: bool,
}

async fn set_protection(
    State(s): State<AppState>,
    Path(name): Path<String>,
    Json(p): Json<Protection>,
) -> ApiResult {
    s.supervisor
        .set_redownload_allowed(&name, !p.protected)
        .await
        .map_err(ApiError::bad)?;
    ok()
}

async fn fix(State(s): State<AppState>, Json(action): Json<FixActionBody>) -> ApiResult {
    s.supervisor
        .fix(action.into_action()?)
        .await
        .map_err(ApiError::bad)?;
    ok()
}

/// The fix buttons' JSON, the same shape the snapshot sends:
/// `{"action": "restart_download", "name": "a.mkv"}`.
#[derive(Deserialize)]
struct FixActionBody {
    action: String,
    #[serde(default)]
    name: Option<String>,
}

impl FixActionBody {
    fn into_action(self) -> Result<FixAction, ApiError> {
        let name = || {
            self.name
                .clone()
                .filter(|n| !n.is_empty())
                .ok_or_else(|| ApiError::bad("this action needs a file name"))
        };
        Ok(match self.action.as_str() {
            "retry_now" => FixAction::RetryNow,
            "reconnect" => FixAction::Reconnect,
            "restart_download" => FixAction::RestartDownload(name()?),
            "clear_job" => FixAction::ClearJob(name()?),
            "accept_new_host_key" => FixAction::AcceptNewHostKey,
            "recheck_disk_space" => FixAction::RecheckDiskSpace,
            "open_settings" => FixAction::OpenSettings,
            other => return Err(ApiError::bad(format!("unknown action '{other}'"))),
        })
    }
}

#[derive(Deserialize)]
struct PatternBody {
    pattern: String,
}

async fn add_pattern(State(s): State<AppState>, Json(body): Json<PatternBody>) -> ApiResult {
    let p = AutoQueuePattern::new(body.pattern).map_err(|e| ApiError::bad(e.to_string()))?;
    s.supervisor.add_pattern(p).await.map_err(ApiError::bad)?;
    ok()
}

/// Removes the pattern named in the body. The web page uses this one: in a
/// URL, the patterns `.` and `..` get resolved away by the browser.
async fn remove_pattern_by_body(
    state: State<AppState>,
    Json(body): Json<PatternBody>,
) -> ApiResult {
    remove_pattern(state, Path(body.pattern)).await
}

async fn remove_pattern(State(s): State<AppState>, Path(pattern): Path<String>) -> ApiResult {
    let p = AutoQueuePattern::new(pattern).map_err(|e| ApiError::bad(e.to_string()))?;
    s.supervisor
        .remove_pattern(p)
        .await
        .map_err(ApiError::bad)?;
    ok()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[tokio::test]
    async fn the_connection_test_keeps_to_its_limit() {
        // Accepts the connection and then says nothing.
        let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut settings = Settings::default();
        let port = silent.local_addr().unwrap().port().to_string();
        for (k, v) in [
            ("remote_address", "127.0.0.1"),
            ("remote_port", &port),
            ("remote_username", "u"),
            ("remote_password", "p"),
        ] {
            settings.set("Lftp", k, v).unwrap();
        }
        let started = std::time::Instant::now();
        let target = seedsync_remote::SshTarget::from_settings(&settings);
        let body = try_seedbox(target, "/x".into(), Duration::from_secs(1)).await;
        assert!(started.elapsed() < Duration::from_secs(5), "{body}");
        assert_eq!(body["ok"], false);
        assert_eq!(
            body["message"],
            "The seedbox didn't finish the login within 1 seconds."
        );
    }

    /// The page must not give up before the server answers.
    #[test]
    fn the_page_waits_longer_than_the_connection_test() {
        let source = include_str!("../../../ui/src/lib/api.ts");
        let (_, rest) = source.split_once("const TEST_TIMEOUT_MS = ").unwrap();
        let (value, _) = rest.split_once(';').unwrap();
        let page: u64 = value.replace('_', "").parse().unwrap();
        // Room for the goodbye (2 s) and a slow answer.
        assert!(Duration::from_millis(page) >= TEST_LIMIT + Duration::from_secs(10));
    }
}
