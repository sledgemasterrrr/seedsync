//! The web server: REST API, live event stream and the embedded web UI.
//!
//! The UI is built from `ui/` and compiled into the binary (see `build.rs`),
//! so a release is one file. Every response carries security headers that
//! stop other sites from framing the UI or loading scripts into it.

mod api;
pub mod auth;
mod host;
mod input;
pub mod logs;

use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderValue, StatusCode, Uri, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use rust_embed::Embed;
use seedsync_supervisor::SupervisorHandle;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

pub use auth::Auth;
pub use host::HostCheck;
pub use logs::{DebugSwitch, LogBuffer, LogLayer, LogLine};

/// What every handler can reach.
#[derive(Debug, Clone)]
pub struct AppState {
    /// The supervisor.
    pub supervisor: SupervisorHandle,
    /// Recent log lines.
    pub logs: LogBuffer,
    /// The config folder, shown on the About page.
    pub config_dir: Option<Arc<PathBuf>>,
    /// Which `Host` names are answered (DNS rebinding guard).
    pub hosts: HostCheck,
    /// The login.
    pub auth: Auth,
    /// The address the web UI answers on.
    pub listen: Option<SocketAddr>,
    /// Turns debug log lines on and off.
    pub debug_logs: DebugSwitch,
}

/// The built UI. Missing when only the Rust side was built.
#[derive(Embed)]
#[folder = "../../ui/dist"]
#[allow_missing = true]
struct Assets;

const NOT_BUILT: &str = "<!doctype html><meta charset=utf-8><title>SeedSync</title>\
    <p>The web UI wasn't built into this binary. Run <code>npm ci &amp;&amp; npm run build</code> \
    in <code>ui/</code>, then rebuild SeedSync.</p>";

/// The full router: API plus UI.
pub fn router(state: AppState) -> Router {
    api::routes()
        .fallback(static_file)
        .layer(middleware::from_fn_with_state(state.clone(), login_guard))
        .layer(middleware::from_fn(guard))
        .layer(middleware::from_fn_with_state(state.clone(), host_guard))
        .with_state(state)
}

/// Refuses requests for host names SeedSync was not opened by.
async fn host_guard(State(s): State<AppState>, req: Request, next: Next) -> Response {
    let host = req
        .headers()
        .get(header::HOST)
        .map(|v| v.to_str().unwrap_or(""));
    if s.hosts.allows(host) {
        return next.run(req).await;
    }
    let shown: String = host.unwrap_or("").chars().take(100).collect();
    tracing::warn!(host = %shown, "refused a request for an unknown host name");
    add_headers(
        (
            StatusCode::MISDIRECTED_REQUEST,
            [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            format!(
                "SeedSync doesn't answer to the name '{shown}'.\n\n\
                 This protects it from other websites (DNS rebinding). If you opened \
                 SeedSync this way on purpose, for example through a reverse proxy:\n\
                 1. Open SeedSync by its IP address instead, for example http://192.168.1.10:8800\n\
                 2. Go to Settings, Web page and logs, Extra host names.\n\
                 3. Add {shown_name} and save.\n",
                shown_name = shown.rsplit_once(':').map_or(shown.as_str(), |(n, _)| n),
            ),
        )
            .into_response(),
    )
}

/// Paths anyone may reach: the UI's own files (it shows the login page),
/// logging in, the login state, and the health check.
fn is_open(path: &str) -> bool {
    !path.starts_with("/api/") || matches!(path, "/api/login" | "/api/session")
}

/// Lets only logged-in requests reach the API.
async fn login_guard(State(s): State<AppState>, req: Request, next: Next) -> Response {
    let path = req.uri().path();
    if path == "/healthz" || is_open(path) {
        return next.run(req).await;
    }
    let token = req
        .headers()
        .get(header::COOKIE)
        .and_then(|v| v.to_str().ok())
        .and_then(auth::token_from_cookies);
    if token.is_some_and(|t| s.auth.check(t)) {
        return next.run(req).await;
    }
    (
        StatusCode::UNAUTHORIZED,
        axum::Json(serde_json::json!({ "error": "log in first", "login": true })),
    )
        .into_response()
}

/// Serves the web UI until `shutdown` completes.
pub async fn serve(
    addr: SocketAddr,
    state: AppState,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!(%addr, "web UI listening");
    axum::serve(
        listener,
        router(state).into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown)
    .await
}

/// Refuses cross-site writes and adds security headers.
async fn guard(req: Request, next: Next) -> Response {
    if let Err(e) = api::check_write(req.method(), req.headers()) {
        return add_headers(e.into_response());
    }
    add_headers(next.run(req).await)
}

fn add_headers(mut res: Response) -> Response {
    let h = res.headers_mut();
    let set = |h: &mut axum::http::HeaderMap, name: header::HeaderName, value: &'static str| {
        h.entry(name).or_insert(HeaderValue::from_static(value));
    };
    set(
        h,
        header::CONTENT_SECURITY_POLICY,
        "default-src 'self'; img-src 'self' data:; style-src 'self' 'unsafe-inline'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'",
    );
    set(h, header::X_CONTENT_TYPE_OPTIONS, "nosniff");
    set(h, header::X_FRAME_OPTIONS, "DENY");
    set(h, header::REFERRER_POLICY, "no-referrer");
    res
}

/// Serves an embedded UI file; unknown paths without a file extension get
/// `index.html` so the UI's own routes work after a reload.
async fn static_file(State(_): State<AppState>, uri: Uri) -> Response {
    let path = uri.path().trim_start_matches('/');
    if path.starts_with("api/") {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    }
    let (file, path) = match Assets::get(path) {
        Some(f) if !path.is_empty() => (f, path),
        _ if path.is_empty() || !path.rsplit('/').next().unwrap_or("").contains('.') => {
            match Assets::get("index.html") {
                Some(f) => (f, "index.html"),
                None => {
                    return (
                        [
                            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
                            (header::CACHE_CONTROL, "no-cache"),
                        ],
                        NOT_BUILT,
                    )
                        .into_response();
                }
            }
        }
        _ => return (StatusCode::NOT_FOUND, "not found").into_response(),
    };
    let cache = if path.starts_with("assets/") {
        // Vite puts a content hash in these names.
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    };
    Response::builder()
        .header(header::CONTENT_TYPE, file.metadata.mimetype())
        .header(header::CACHE_CONTROL, cache)
        .body(Body::from(file.data.into_owned()))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}
