//! Axum application factory, shared state, security middlewares, and auth helpers.

use axum::{
    body::Body,
    extract::{ConnectInfo, DefaultBodyLimit, Request, State},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::get,
    Json, Router,
};
use minijinja::Environment;
use serde::Serialize;
use sqlx::SqlitePool;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::{broadcast, Mutex as AsyncMutex, Semaphore};
use tower_http::services::{ServeDir, ServeFile};
use tracing::{error, warn};

use crate::audio::icecast::IcecastRelay;
use crate::audio::live_stream::LiveStreamHub;
use crate::audio::player::AudioPlayer;
use crate::config::AppConfig;
use crate::database::guest::ReactionHub;
use crate::database::models::{add_audit_log, RuntimeSettings};
use crate::security::api_keys::{authenticate_api_key, extract_api_key};
use crate::security::auth::safe_log_field;
use crate::security::client_ip::get_client_ip;
use crate::security::rate_limiter::RateLimiter;
use crate::security::rbac::{
    extract_session_cookie, has_permission, is_role_allowed, AuthenticatedUser,
};
use crate::security::tokens::get_session_user;
use crate::vban_engine::VbanEngine;
use crate::web::{
    openapi, routes_admin, routes_auth, routes_automation, routes_dj, routes_guest, routes_links,
    routes_requests, routes_soundboard, routes_vban,
};
use crate::web::routes_dj::DjCoordinator;

/// Real-time notification signals fanned out to connected SSE clients.
///
/// Payloads intentionally carry only event types (no titles or sensitive data);
/// clients re-fetch their own role-filtered API endpoints on notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[allow(clippy::enum_variant_names)]
pub enum AppEvent {
    QueueUpdated,
    PlayerUpdated,
    RoutesUpdated,
    ReactionPosted,
    DisplayUpdated,
}

impl AppEvent {
    pub fn event_name(self) -> &'static str {
        match self {
            Self::QueueUpdated => "queue_updated",
            Self::PlayerUpdated => "player_updated",
            Self::RoutesUpdated => "routes_updated",
            Self::ReactionPosted => "reaction_posted",
            Self::DisplayUpdated => "display_updated",
        }
    }
}

/// RAII guard tracking an active or queued background download task.
pub struct DownloadQueueGuard {
    counter: Arc<AtomicUsize>,
}

impl Drop for DownloadQueueGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

#[derive(Clone)]
pub struct AppState {
    pub config: AppConfig,
    pub runtime_settings: Arc<std::sync::RwLock<RuntimeSettings>>,
    pub db: SqlitePool,
    pub vban: Arc<VbanEngine>,
    pub player: AudioPlayer,
    pub live_stream: Arc<LiveStreamHub>,
    pub icecast: Arc<IcecastRelay>,
    pub rate_limiter: Arc<RateLimiter>,
    pub templates: Arc<Environment<'static>>,
    pub active_dj: Arc<Mutex<Option<AuthenticatedUser>>>,
    pub dj_coordinator: Arc<DjCoordinator>,
    pub download_semaphore: Arc<Semaphore>,
    pub queued_downloads: Arc<AtomicUsize>,
    pub advance_lock: Arc<AsyncMutex<()>>,
    pub events: broadcast::Sender<AppEvent>,
    pub reactions: Arc<ReactionHub>,
    pub public_sse_clients: Arc<AtomicUsize>,
}

impl AppState {
    pub fn new(
        config: AppConfig,
        db: SqlitePool,
        vban: Arc<VbanEngine>,
        player: AudioPlayer,
    ) -> Self {
        let mut env = Environment::new();
        env.set_loader(minijinja::path_loader(&config.templates_dir));

        let rate_limiter = Arc::new(RateLimiter::new(
            config.max_requests_per_minute,
            60,
            10_000,
        ));
        let download_semaphore = Arc::new(Semaphore::new(config.max_concurrent_downloads.max(1)));
        let (events, _) = broadcast::channel(64);
        let live_stream = Arc::new(LiveStreamHub::new(
            config.ffmpeg_path.clone(),
            player.clone(),
        ));
        let icecast = Arc::new(IcecastRelay::new(
            config.ffmpeg_path.clone(),
            player.clone(),
        ));
        let runtime_settings = Arc::new(std::sync::RwLock::new(
            RuntimeSettings::from_app_config(&config),
        ));

        Self {
            config,
            runtime_settings,
            db,
            vban,
            player,
            live_stream,
            icecast,
            rate_limiter,
            templates: Arc::new(env),
            active_dj: Arc::new(Mutex::new(None)),
            dj_coordinator: Arc::new(DjCoordinator::new()),
            download_semaphore,
            queued_downloads: Arc::new(AtomicUsize::new(0)),
            advance_lock: Arc::new(AsyncMutex::new(())),
            events,
            reactions: Arc::new(ReactionHub::default()),
            public_sse_clients: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// Read a snapshot of the live runtime settings (updated immediately by `/admin/api/settings`).
    pub fn runtime_settings_snapshot(&self) -> RuntimeSettings {
        self.runtime_settings
            .read()
            .expect("runtime_settings lock poisoned")
            .clone()
    }

    /// Update the live in-memory runtime settings snapshot.
    pub fn set_runtime_settings(&self, settings: RuntimeSettings) {
        *self
            .runtime_settings
            .write()
            .expect("runtime_settings lock poisoned") = settings.normalized();
    }

    /// Broadcast a live notification to all connected SSE clients (non-blocking).
    pub fn emit_event(&self, event: AppEvent) {
        let _ = self.events.send(event);
    }

    /// Reserve a slot in the bounded background download queue (capacity = `4 * max_concurrent_downloads`).
    pub fn try_reserve_download_slot(&self) -> Option<DownloadQueueGuard> {
        let max_queued = self.config.max_concurrent_downloads.max(1) * 4;
        loop {
            let current = self.queued_downloads.load(Ordering::Acquire);
            if current >= max_queued {
                return None;
            }
            if self
                .queued_downloads
                .compare_exchange(
                    current,
                    current + 1,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
            {
                return Some(DownloadQueueGuard {
                    counter: Arc::clone(&self.queued_downloads),
                });
            }
        }
    }

    pub fn render_template(
        &self,
        name: &str,
        ctx: minijinja::Value,
    ) -> Result<Html<String>, ApiError> {
        let tmpl = self.templates.get_template(name).map_err(|e| {
            ApiError::internal(format!("Template '{name}' could not be loaded: {e}"))
        })?;
        let rendered = tmpl
            .render(ctx)
            .map_err(|e| ApiError::internal(format!("Template '{name}' render error: {e}")))?;
        Ok(Html(rendered))
    }

    pub async fn current_user(
        &self,
        headers: &HeaderMap,
        peer_ip: Option<IpAddr>,
    ) -> Result<Option<AuthenticatedUser>, ApiError> {
        let has_bearer_or_api_key = headers.contains_key("x-api-key")
            || headers
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| {
                    let t = v.trim();
                    t.len() >= 7 && t[..7].eq_ignore_ascii_case("bearer ")
                });

        if has_bearer_or_api_key {
            let Some(raw_key) = extract_api_key(headers) else {
                return Ok(None);
            };
            return authenticate_api_key(&self.db, &raw_key)
                .await
                .map_err(|e| ApiError::internal(format!("API key lookup error: {e}")));
        }

        let Some(token) =
            extract_session_cookie(headers.get(header::COOKIE).and_then(|v| v.to_str().ok()))
        else {
            return Ok(None);
        };
        let ip = get_client_ip(peer_ip, headers);
        let session_timeout = self.runtime_settings_snapshot().session_timeout_minutes;
        get_session_user(
            &self.db,
            &token,
            Some(&ip),
            session_timeout,
            self.config.session_ip_binding,
        )
        .await
        .map_err(|e| ApiError::internal(format!("Session lookup error: {e}")))
    }

    pub async fn require_auth(
        &self,
        headers: &HeaderMap,
        peer_ip: Option<IpAddr>,
    ) -> Result<AuthenticatedUser, ApiError> {
        self.current_user(headers, peer_ip)
            .await?
            .ok_or_else(|| ApiError::unauthorized("Authentication required"))
    }

    pub async fn require_role(
        &self,
        headers: &HeaderMap,
        peer_ip: Option<IpAddr>,
        roles: &[&str],
    ) -> Result<AuthenticatedUser, ApiError> {
        let user = self.require_auth(headers, peer_ip).await?;
        if !is_role_allowed(&user.role, roles) {
            return Err(ApiError::forbidden("Insufficient permissions"));
        }
        Ok(user)
    }

    pub async fn require_permission(
        &self,
        headers: &HeaderMap,
        peer_ip: Option<IpAddr>,
        permission: &str,
    ) -> Result<AuthenticatedUser, ApiError> {
        let user = self.require_auth(headers, peer_ip).await?;
        if !has_permission(&user.role, permission) {
            return Err(ApiError::forbidden(format!(
                "Permission '{permission}' required"
            )));
        }
        Ok(user)
    }
}

#[derive(Debug)]
pub struct ApiError {
    pub status: StatusCode,
    pub detail: String,
}

impl ApiError {
    pub fn bad_request(detail: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            detail: detail.into(),
        }
    }

    pub fn unauthorized(detail: impl Into<String>) -> Self {
        Self {
            status: StatusCode::UNAUTHORIZED,
            detail: detail.into(),
        }
    }

    pub fn forbidden(detail: impl Into<String>) -> Self {
        Self {
            status: StatusCode::FORBIDDEN,
            detail: detail.into(),
        }
    }

    pub fn not_found(detail: impl Into<String>) -> Self {
        Self {
            status: StatusCode::NOT_FOUND,
            detail: detail.into(),
        }
    }

    pub fn conflict(detail: impl Into<String>) -> Self {
        Self {
            status: StatusCode::CONFLICT,
            detail: detail.into(),
        }
    }

    pub fn payload_too_large(detail: impl Into<String>) -> Self {
        Self {
            status: StatusCode::PAYLOAD_TOO_LARGE,
            detail: detail.into(),
        }
    }

    pub fn too_many_requests(detail: impl Into<String>) -> Self {
        Self {
            status: StatusCode::TOO_MANY_REQUESTS,
            detail: detail.into(),
        }
    }

    pub fn bad_gateway(internal_detail: impl Into<String>) -> Self {
        let detail = internal_detail.into();
        error!("Bad gateway error: {detail}");
        Self {
            status: StatusCode::BAD_GATEWAY,
            detail: "Upstream media service failed.".to_string(),
        }
    }

    pub fn internal(internal_detail: impl Into<String>) -> Self {
        let detail = internal_detail.into();
        error!("Internal server error: {detail}");
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            detail: "Internal server error".to_string(),
        }
    }

    pub fn internal_with_client_message(
        internal_detail: impl Into<String>,
        client_message: impl Into<String>,
    ) -> Self {
        let detail = internal_detail.into();
        error!("Internal server error: {detail}");
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            detail: client_message.into(),
        }
    }
}

#[derive(Serialize)]
struct ErrorBody {
    detail: String,
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(ErrorBody {
                detail: self.detail,
            }),
        )
            .into_response()
    }
}

pub fn peer_ip_from_headers_or_ext(req: &Request) -> Option<IpAddr> {
    req.extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ci| ci.0.ip())
}

pub fn peer_ip_from_opt(connect_info: Option<ConnectInfo<SocketAddr>>) -> Option<IpAddr> {
    connect_info.map(|c| c.0.ip())
}

#[derive(Serialize)]
struct HealthResponse {
    status: &'static str,
    runtime: &'static str,
    udp_port: u16,
    vban_dest_port: u16,
    route_groups: usize,
    db_ok: bool,
}

pub fn create_application(state: Arc<AppState>) -> Router {
    let favicon_path = state.config.static_dir.join("favicon.ico");
    let static_dir = state.config.static_dir.clone();
    let max_body = (state.config.max_upload_size_bytes + 1024 * 1024).max(64 * 1024 * 1024);

    let mut router = Router::new()
        .route("/health", get(health_handler))
        .merge(routes_auth::router())
        .merge(routes_admin::router())
        .merge(routes_links::router())
        .merge(routes_vban::router())
        .merge(routes_requests::router())
        .merge(routes_guest::router())
        .merge(routes_automation::router())
        .merge(routes_soundboard::router())
        .merge(routes_dj::router())
        .merge(openapi::router());

    if favicon_path.is_file() {
        router = router.route_service("/favicon.ico", ServeFile::new(favicon_path));
    } else {
        router = router.route("/favicon.ico", get(|| async { StatusCode::NO_CONTENT }));
    }

    router = router.nest_service("/static", ServeDir::new(static_dir));

    router
        .layer(DefaultBodyLimit::max(max_body))
        .layer(middleware::from_fn(csrf_and_headers_middleware))
        .layer(middleware::from_fn_with_state(
            Arc::clone(&state),
            rate_limit_middleware,
        ))
        .with_state(state)
}

async fn health_handler(State(state): State<Arc<AppState>>) -> Json<HealthResponse> {
    let db_ok = sqlx::query_scalar::<_, i64>("SELECT 1")
        .fetch_one(&state.db)
        .await
        .is_ok();
    Json(HealthResponse {
        status: if db_ok { "ok" } else { "degraded" },
        runtime: "rust-klangdeck",
        udp_port: state.config.udp_port,
        vban_dest_port: state.config.vban_dest_port,
        route_groups: state.vban.get_routes().len(),
        db_ok,
    })
}

async fn rate_limit_middleware(
    State(state): State<Arc<AppState>>,
    req: Request<Body>,
    next: Next,
) -> Response {
    let path = req.uri().path();
    let is_get_meter_telemetry = *req.method() == Method::GET
        && (path == "/admin/api/audio/meters" || path == "/api/public/meters");
    if path == "/static"
        || path.starts_with("/static/")
        || path == "/favicon.ico"
        || path == "/health"
        || is_get_meter_telemetry
    {
        return next.run(req).await;
    }

    let peer_ip = peer_ip_from_headers_or_ext(&req);
    let client_ip = get_client_ip(peer_ip, req.headers());

    if !state.rate_limiter.is_allowed(&client_ip) {
        if state.rate_limiter.should_log_rejection(&client_ip, 10) {
            let method = req.method().as_str().to_string();
            let path = req.uri().path().to_string();
            let ua = req
                .headers()
                .get(header::USER_AGENT)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .chars()
                .take(512)
                .collect::<String>();

            warn!(
                "SECURITY_EVENT category=rate_limit ip={} method={} path={} reason=request_limit",
                safe_log_field(&client_ip, 200),
                safe_log_field(&method, 200),
                safe_log_field(&path, 200)
            );

            let method_trunc: String = method.chars().take(16).collect();
            let path_trunc: String = path.chars().take(512).collect();
            if let Err(err) = add_audit_log(
                &state.db,
                None,
                "rate_limit",
                Some("Request rejected by the IP rate limiter"),
                Some(&client_ip),
                Some("security"),
                Some(&method_trunc),
                Some(&path_trunc),
                Some(&ua),
            )
            .await
            {
                error!("Could not persist rate-limit event: {err}");
            }
        }
        return (
            StatusCode::TOO_MANY_REQUESTS,
            Html("Rate limit exceeded. Please wait."),
        )
            .into_response();
    }

    next.run(req).await
}

async fn csrf_and_headers_middleware(req: Request<Body>, next: Next) -> Response {
    let method = req.method().clone();
    if !matches!(method, Method::GET | Method::HEAD | Method::OPTIONS) {
        let host = req
            .headers()
            .get(header::HOST)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        let origin = req.headers().get(header::ORIGIN).and_then(|v| v.to_str().ok());
        let referer = req
            .headers()
            .get(header::REFERER)
            .and_then(|v| v.to_str().ok());

        let mut allowed_origin = true;
        if let Some(orig) = origin {
            allowed_origin = origin_matches_host(orig, host);
        } else if let Some(ref_val) = referer {
            allowed_origin = !host.trim().is_empty()
                && extract_authority(ref_val)
                    .is_some_and(|ref_host| ref_host.eq_ignore_ascii_case(host.trim()));
        }

        if !allowed_origin {
            return (StatusCode::FORBIDDEN, Html("Forbidden: invalid origin.")).into_response();
        }
    }

    let mut response = next.run(req).await;
    let headers = response.headers_mut();
    headers.insert(
        header::HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::HeaderName::from_static("x-frame-options"),
        HeaderValue::from_static("DENY"),
    );
    headers.insert(
        header::HeaderName::from_static("x-xss-protection"),
        HeaderValue::from_static("1; mode=block"),
    );
    headers.insert(
        header::HeaderName::from_static("referrer-policy"),
        HeaderValue::from_static("strict-origin-when-cross-origin"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store, no-cache, must-revalidate, max-age=0"),
    );
    headers.insert(
        header::HeaderName::from_static("permissions-policy"),
        HeaderValue::from_static("camera=(), microphone=(self), geolocation=()"),
    );
    headers.insert(
        header::HeaderName::from_static("cross-origin-resource-policy"),
        HeaderValue::from_static("same-origin"),
    );
    headers.insert(
        header::HeaderName::from_static("cross-origin-opener-policy"),
        HeaderValue::from_static("same-origin"),
    );
    headers.insert(
        header::VARY,
        HeaderValue::from_static("Origin, Referer"),
    );
    headers.insert(
        header::HeaderName::from_static("content-security-policy"),
        HeaderValue::from_static(
            "default-src 'self'; \
             script-src 'self'; \
             style-src 'self' 'unsafe-inline'; \
             img-src 'self' data: blob: https:; \
             media-src 'self' blob:; \
             connect-src 'self' ws: wss:; \
             object-src 'none'; \
             base-uri 'self'; \
             frame-ancestors 'none';",
        ),
    );
    response
}

/// Verify that an HTTP `Origin` header matches the request `Host` header (http or https),
/// accounting for default ports (`:80` for http, `:443` for https).
pub fn origin_matches_host(origin: &str, host: &str) -> bool {
    let host = host.trim();
    if host.is_empty() {
        return false;
    }
    let trimmed = origin.trim().trim_end_matches('/');
    let Some((scheme, origin_host)) = trimmed.split_once("://") else {
        return false;
    };
    let (default_port, valid_scheme) = if scheme.eq_ignore_ascii_case("http") {
        (":80", true)
    } else if scheme.eq_ignore_ascii_case("https") {
        (":443", true)
    } else {
        ("", false)
    };
    if !valid_scheme || origin_host.is_empty() || origin_host.contains('/') {
        return false;
    }

    let norm_origin = origin_host.strip_suffix(default_port).unwrap_or(origin_host);
    let norm_host = host.strip_suffix(default_port).unwrap_or(host);
    norm_origin.eq_ignore_ascii_case(norm_host)
}

fn extract_authority(url_str: &str) -> Option<&str> {
    let after_scheme = url_str
        .strip_prefix("http://")
        .or_else(|| url_str.strip_prefix("https://"))?;
    Some(after_scheme.split('/').next().unwrap_or(after_scheme))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::db::connect_in_memory;
    use crate::database::models::init_db;
    use tower::ServiceExt;

    #[tokio::test]
    async fn health_security_headers_and_csrf_middleware_work() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = AppConfig::load();
        cfg.static_dir = dir.path().join("static");
        cfg.templates_dir = dir.path().join("templates");
        let pool = connect_in_memory().await.unwrap();
        init_db(&pool).await.unwrap();
        let vban = Arc::new(VbanEngine::new(dir.path().join("vban_config.json")));
        let player = AudioPlayer::new(
            Arc::clone(&vban),
            "ffmpeg".to_string(),
            "ffprobe".to_string(),
            "yt-dlp".to_string(),
            6980,
            vec![],
        );
        let state = Arc::new(AppState::new(cfg, pool, vban, player));
        let app = create_application(state);

        // GET /health includes CSP and hardening headers
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(res.headers().get("x-frame-options").unwrap(), "DENY");
        let csp = res
            .headers()
            .get("content-security-policy")
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        assert!(csp.contains("script-src 'self';"));
        assert!(!csp.contains("'unsafe-eval'"));
        assert!(csp.contains("object-src 'none'"));
        let health_body = axum::body::to_bytes(res.into_body(), 4096).await.unwrap();
        let health_json: serde_json::Value = serde_json::from_slice(&health_body).unwrap();
        assert_eq!(health_json["status"], "ok");
        assert_eq!(health_json["db_ok"], true);
        assert!(health_json["vban_dest_port"].as_u64().is_some());

        // Cross-origin POST is rejected by CSRF middleware
        let csrf_res = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/admin/login")
                    .header(header::HOST, "localhost:8000")
                    .header(header::ORIGIN, "https://evil.example")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(csrf_res.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn internal_and_bad_gateway_errors_never_leak_raw_details() {
        let internal_resp =
            ApiError::internal("sqlx::Error: no such table: internal_secrets").into_response();
        assert_eq!(internal_resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body = axum::body::to_bytes(internal_resp.into_body(), 1024)
            .await
            .unwrap();
        let text = String::from_utf8(body.to_vec()).unwrap();
        assert!(text.contains("Internal server error"));
        assert!(!text.contains("sqlx"));
        assert!(!text.contains("internal_secrets"));

        let gw_resp =
            ApiError::bad_gateway("yt-dlp failed: /secret/path/cookies.txt").into_response();
        assert_eq!(gw_resp.status(), StatusCode::BAD_GATEWAY);
        let body = axum::body::to_bytes(gw_resp.into_body(), 1024)
            .await
            .unwrap();
        let text = String::from_utf8(body.to_vec()).unwrap();
        assert!(text.contains("Upstream media service failed."));
        assert!(!text.contains("cookies.txt"));
        assert!(!text.contains("yt-dlp"));
    }

    #[tokio::test]
    async fn templates_auto_escape_xss_and_have_no_inline_scripts_and_serve_static_js() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = AppConfig::load();
        let manifest_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        cfg.static_dir = manifest_dir.join("static");
        cfg.templates_dir = manifest_dir.join("templates");

        let pool = connect_in_memory().await.unwrap();
        init_db(&pool).await.unwrap();
        let vban = Arc::new(VbanEngine::new(dir.path().join("vban_config.json")));
        let player = AudioPlayer::new(
            Arc::clone(&vban),
            "ffmpeg".to_string(),
            "ffprobe".to_string(),
            "yt-dlp".to_string(),
            6980,
            vec![],
        );
        let state = Arc::new(AppState::new(cfg, pool, vban, player));

        let xss_user = AuthenticatedUser {
            id: 1,
            username: "<script>alert(1)</script>".to_string(),
            role: "admin".to_string(),
            source_link_id: None,
            is_api_key: false,
        };

        for (tmpl, ctx, expected_escaped) in [
            (
                "admin_dashboard.html",
                minijinja::context!(user => xss_user.clone()),
                "&lt;script&gt;alert(1)&lt;",
            ),
            (
                "request_page.html",
                minijinja::context!(user => xss_user.clone()),
                "&lt;script&gt;alert(1)&lt;",
            ),
            (
                "dj_live.html",
                minijinja::context!(user => xss_user.clone(), stream_name => "<b>DJ</b>", sample_rate => 48000),
                "&lt;b&gt;DJ&lt;",
            ),
            (
                "login.html",
                minijinja::context!(error => "<img src=x onerror=alert(1)>"),
                "&lt;img src=x onerror=alert(1)&gt;",
            ),
            (
                "admin_login.html",
                minijinja::context!(error => "<script>evil()</script>"),
                "&lt;script&gt;evil()&lt;",
            ),
            (
                "qr_poster.html",
                minijinja::context!(
                    link_id => Some(1i64),
                    join_url => "http://localhost:8000/login?token=abc",
                    poster_title => "<script>alert(1)</script>",
                    poster_subtitle => "Join the party"
                ),
                "&lt;script&gt;alert(1)&lt;",
            ),
            (
                "now_playing.html",
                minijinja::context!(),
                "KLANGDECK",
            ),
            (
                "obs_overlay.html",
                minijinja::context!(),
                "data-mode=\"obs\"",
            ),
        ] {
            // Raw template source must contain no inline <script> blocks or inline event handlers
            let raw_source =
                std::fs::read_to_string(manifest_dir.join("templates").join(tmpl)).unwrap();
            assert!(
                !raw_source.contains("<script>"),
                "inline <script> found in {tmpl}"
            );
            assert!(!raw_source.contains("onclick="), "inline onclick in {tmpl}");
            assert!(!raw_source.contains("onsubmit="), "inline onsubmit in {tmpl}");
            assert!(!raw_source.contains("onchange="), "inline onchange in {tmpl}");
            assert!(!raw_source.contains("onerror="), "inline onerror in {tmpl}");

            let html = state.render_template(tmpl, ctx).unwrap().0;
            // Untrusted template variables must be HTML-escaped by MiniJinja
            assert!(
                html.contains(expected_escaped),
                "expected escaped payload {expected_escaped} in {tmpl}"
            );
            assert!(
                !html.contains("<script>alert(1)</script>"),
                "unescaped script payload in {tmpl}"
            );
            assert!(
                !html.contains("<img src=x onerror=alert(1)>"),
                "unescaped img payload in {tmpl}"
            );
            assert!(
                !html.contains("<script>evil()</script>"),
                "unescaped evil script payload in {tmpl}"
            );
        }

        // External JS modules are served by /static/js/*
        let app = create_application(state);
        for path in [
            "/static/js/admin_dashboard.js",
            "/static/js/request_page.js",
            "/static/js/dj_live.js",
            "/static/js/dj_pcm_processor.js",
            "/static/js/qr_poster.js",
            "/static/js/i18n_theme.js",
            "/static/js/now_playing.js",
            "/static/manifest.webmanifest",
            "/static/icon.svg",
        ] {
            let res = app
                .clone()
                .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::OK, "expected 200 for {path}");
        }
    }

    #[tokio::test]
    async fn rate_limit_exempts_static_assets_and_health_checks() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = AppConfig::load();
        let manifest_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        cfg.static_dir = manifest_dir.join("static");
        cfg.templates_dir = manifest_dir.join("templates");
        cfg.max_requests_per_minute = 2;

        let pool = connect_in_memory().await.unwrap();
        init_db(&pool).await.unwrap();
        let vban = Arc::new(VbanEngine::new(dir.path().join("vban_config.json")));
        let player = AudioPlayer::new(
            Arc::clone(&vban),
            "ffmpeg".to_string(),
            "ffprobe".to_string(),
            "yt-dlp".to_string(),
            6980,
            vec![],
        );
        let state = Arc::new(AppState::new(cfg, pool, vban, player));
        let app = create_application(state);

        // Repeated static asset, favicon, and health probes never consume rate-limit quota
        for _ in 0..5 {
            for exempt_uri in ["/static/js/admin_dashboard.js", "/health", "/favicon.ico"] {
                let res = app
                    .clone()
                    .oneshot(
                        Request::builder()
                            .uri(exempt_uri)
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert!(
                    res.status().is_success(),
                    "expected exempt URI {exempt_uri} to succeed, got {}",
                    res.status()
                );
            }
        }

        // Dynamic endpoints still enforce max_requests_per_minute = 2
        for attempt in 0..2 {
            let res = app
                .clone()
                .oneshot(Request::builder().uri("/login").body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(
                res.status(),
                StatusCode::OK,
                "request {} within quota should succeed",
                attempt + 1
            );
        }

        let throttled = app
            .clone()
            .oneshot(Request::builder().uri("/login").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(throttled.status(), StatusCode::TOO_MANY_REQUESTS);

        // Even while throttled on dynamic routes, static assets and /health remain accessible
        let static_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/static/js/admin_dashboard.js")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(static_res.status(), StatusCode::OK);
    }
}
