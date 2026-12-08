//! Access link generation, listing, revocation, QR SVG encoding, and printable event posters.

use axum::{
    extract::{ConnectInfo, Path, Query, State},
    http::{header, HeaderMap},
    response::{Html, IntoResponse, Response},
    routing::{delete, get, post},
    Json, Router,
};
use minijinja::context;
use serde::Deserialize;
use serde_json::{json, Value};
use std::net::SocketAddr;
use std::sync::Arc;

use crate::database::guest::load_display_config;
use crate::database::models::add_audit_log;
use crate::security::auth::{
    generate_access_link, get_all_links, revoke_link, AccessLinkOptions, AccessLinkView,
};
use crate::security::client_ip::get_client_ip;
use crate::web::app::{peer_ip_from_opt, ApiError, AppState};
use crate::web::qr::encode_qr_svg;

const MAX_LINKS_PER_REQUEST: i64 = 100;
const MAX_EXPIRY_MINUTES: i64 = 5_256_000; // 10 years ("Never" option)
const ALLOWED_LINK_ROLES: &[&str] = &["guest", "user"];
const ALLOWED_LINK_PURPOSES: &[&str] = &["all", "request", "upload", "upload_only", "login"];

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/admin/api/links/generate", post(generate_links))
        .route("/admin/api/links", get(list_links))
        .route("/admin/api/links/:link_id", delete(delete_link))
        .route("/admin/api/links/:link_id/qr.svg", get(link_qr_svg))
        .route("/admin/poster", get(qr_poster_page))
}

#[derive(Deserialize)]
struct PosterQuery {
    link_id: Option<i64>,
    title: Option<String>,
    subtitle: Option<String>,
}

#[derive(Deserialize)]
struct GenerateLinksPayload {
    count: Option<i64>,
    expiry_minutes: Option<i64>,
    purpose: Option<String>,
    allowed_role: Option<String>,
    can_request: Option<bool>,
    can_upload: Option<bool>,
    max_uses: Option<i64>,
    per_ip_limit: Option<i64>,
    per_user_agent_limit: Option<i64>,
    per_user_limit: Option<i64>,
    quota_window_minutes: Option<i64>,
    cooldown_minutes: Option<i64>,
    max_uploads_per_window: Option<i64>,
    upload_window_minutes: Option<i64>,
    is_public: Option<bool>,
}

async fn generate_links(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Json(data): Json<GenerateLinksPayload>,
) -> Result<Json<Value>, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let user = state
        .require_permission(&headers, peer, "generate_links")
        .await?;

    let count = data.count.unwrap_or(1).clamp(1, MAX_LINKS_PER_REQUEST);

    let (can_request, can_upload, purpose) =
        if data.can_request.is_some() || data.can_upload.is_some() {
            let req_flag = data.can_request.unwrap_or(true);
            let up_flag = data.can_upload.unwrap_or(true);
            if !req_flag && !up_flag {
                return Err(ApiError::bad_request(
                    "Access link must allow at least one capability (requests or uploads)",
                ));
            }
            let canonical_purpose = match (req_flag, up_flag) {
                (true, true) => "all".to_string(),
                (true, false) => "request".to_string(),
                (false, true) => "upload_only".to_string(),
                (false, false) => unreachable!(),
            };
            (req_flag, up_flag, canonical_purpose)
        } else {
            let raw_purpose = data
                .purpose
                .unwrap_or_else(|| "all".to_string())
                .trim()
                .to_lowercase();
            if !ALLOWED_LINK_PURPOSES.contains(&raw_purpose.as_str()) {
                return Err(ApiError::bad_request(
                    "Invalid purpose: must be 'all', 'request', 'upload', 'upload_only', or 'login'",
                ));
            }
            match raw_purpose.as_str() {
                "all" | "upload" => (true, true, "all".to_string()),
                "request" | "login" => (true, false, "request".to_string()),
                "upload_only" => (false, true, "upload_only".to_string()),
                _ => unreachable!(),
            }
        };

    let allowed_role = data
        .allowed_role
        .unwrap_or_else(|| "guest".to_string())
        .trim()
        .to_lowercase();
    if !ALLOWED_LINK_ROLES.contains(&allowed_role.as_str()) {
        return Err(ApiError::bad_request(
            "Invalid allowed_role: must be 'guest' or 'user'",
        ));
    }

    // Treat explicit 0 ("Never") as a 10-year expiry instead of collapsing to 1 minute.
    let expiry_minutes = match data.expiry_minutes {
        Some(0) => Some(MAX_EXPIRY_MINUTES),
        Some(m) if m < 0 => {
            return Err(ApiError::bad_request("expiry_minutes must be non-negative"));
        }
        Some(m) => Some(m.min(MAX_EXPIRY_MINUTES)),
        None => None,
    };
    let max_uses = data.max_uses.unwrap_or(1).max(1);
    let per_ip_limit = data.per_ip_limit.unwrap_or(1).max(1);
    let per_user_agent_limit = data.per_user_agent_limit.unwrap_or(1).max(1);
    let per_user_limit = data.per_user_limit.unwrap_or(1).max(1);
    let quota_window_minutes = data.quota_window_minutes.unwrap_or(60).max(1);
    let cooldown_minutes = data.cooldown_minutes.unwrap_or(0).max(0);
    let max_uploads_per_window = data.max_uploads_per_window.unwrap_or(1).max(1);
    let upload_window_minutes = data.upload_window_minutes.unwrap_or(60).max(1);
    let is_public = data.is_public.unwrap_or(true);

    let default_expiry = state.runtime_settings_snapshot().link_expiry_minutes;
    let mut urls = Vec::with_capacity(count as usize);
    for _ in 0..count {
        let token = generate_access_link(
            &state.db,
            user.id,
            default_expiry,
            AccessLinkOptions {
                expiry_minutes,
                purpose: purpose.clone(),
                allowed_role: allowed_role.clone(),
                can_request,
                can_upload,
                max_uses,
                per_ip_limit,
                per_user_agent_limit,
                per_user_limit,
                quota_window_minutes,
                cooldown_minutes,
                max_uploads_per_window,
                upload_window_minutes,
                is_public,
            },
        )
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;

        urls.push(build_join_url(&state, &headers, &token));
    }

    let ip = get_client_ip(peer, &headers);
    let detail = format!("Generated {count} {purpose} access link(s)");
    let _ = add_audit_log(
        &state.db,
        Some(user.id),
        "generate_links",
        Some(&detail),
        Some(&ip),
        None,
        None,
        None,
        None,
    )
    .await;

    Ok(Json(json!({
        "urls": urls,
        "purpose": purpose,
        "allowed_role": allowed_role,
        "can_request": can_request,
        "can_upload": can_upload,
        "max_uses": max_uses,
        "per_ip_limit": per_ip_limit,
        "per_user_agent_limit": per_user_agent_limit,
        "per_user_limit": per_user_limit,
        "quota_window_minutes": quota_window_minutes,
        "cooldown_minutes": cooldown_minutes,
        "max_uploads_per_window": max_uploads_per_window,
        "upload_window_minutes": upload_window_minutes,
        "is_public": is_public,
    })))
}

async fn list_links(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
) -> Result<Json<Vec<AccessLinkView>>, ApiError> {
    state
        .require_permission(&headers, peer_ip_from_opt(connect_info), "generate_links")
        .await?;

    let links = get_all_links(&state.db)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(Json(links))
}

async fn delete_link(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Path(link_id): Path<i64>,
) -> Result<Json<Value>, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let user = state
        .require_permission(&headers, peer, "generate_links")
        .await?;

    let revoked = revoke_link(&state.db, link_id)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    if !revoked {
        return Err(ApiError::not_found("Link not found or already revoked"));
    }

    let ip = get_client_ip(peer, &headers);
    let detail = format!("Revoked link {link_id}");
    let _ = add_audit_log(
        &state.db,
        Some(user.id),
        "revoke_link",
        Some(&detail),
        Some(&ip),
        None,
        None,
        None,
        None,
    )
    .await;

    Ok(Json(json!({"status": "success"})))
}

pub(crate) fn build_join_url(state: &AppState, headers: &HeaderMap, token: &str) -> String {
    if state.config.domain != "localhost" && !state.config.domain.trim().is_empty() {
        format!("https://{}/login?token={token}", state.config.domain.trim())
    } else if let Some(host) = headers.get(header::HOST).and_then(|v| v.to_str().ok()) {
        let trimmed = host.trim();
        if !trimmed.is_empty() {
            format!("http://{trimmed}/login?token={token}")
        } else {
            format!("http://localhost:{}/login?token={token}", state.config.web_port)
        }
    } else {
        format!("http://localhost:{}/login?token={token}", state.config.web_port)
    }
}

async fn link_qr_svg(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Path(link_id): Path<i64>,
) -> Result<Response, ApiError> {
    state
        .require_permission(&headers, peer_ip_from_opt(connect_info), "generate_links")
        .await?;

    let token: Option<String> =
        sqlx::query_scalar("SELECT token FROM access_links WHERE id = ?")
            .bind(link_id)
            .fetch_optional(&state.db)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?;

    let Some(token) = token else {
        return Err(ApiError::not_found("Access link not found"));
    };

    let url = build_join_url(&state, &headers, &token);
    let svg = encode_qr_svg(&url).map_err(ApiError::bad_request)?;
    Ok(([(header::CONTENT_TYPE, "image/svg+xml; charset=utf-8")], svg).into_response())
}

async fn qr_poster_page(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Query(query): Query<PosterQuery>,
) -> Result<Html<String>, ApiError> {
    state
        .require_permission(&headers, peer_ip_from_opt(connect_info), "generate_links")
        .await?;

    let link: Option<(i64, String)> = if let Some(id) = query.link_id {
        sqlx::query_as("SELECT id, token FROM access_links WHERE id = ?")
            .bind(id)
            .fetch_optional(&state.db)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?
    } else {
        sqlx::query_as(
            "SELECT id, token FROM access_links \
             WHERE is_used = 0 AND datetime(expires_at) > datetime('now') \
             ORDER BY id DESC LIMIT 1",
        )
        .fetch_optional(&state.db)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
    };

    let poster_title: String = query
        .title
        .map(|s| s.trim().chars().take(80).collect::<String>())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Scan to Request Music".to_string());
    let poster_subtitle: String = query
        .subtitle
        .map(|s| s.trim().chars().take(160).collect::<String>())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            "Point your phone camera at the QR code to add tracks & vote for the next song!"
                .to_string()
        });

    let (link_id, join_url) = match link {
        Some((id, token)) => (Some(id), build_join_url(&state, &headers, &token)),
        None => (None, String::new()),
    };

    let display = load_display_config(&state.db).await;

    state.render_template(
        "qr_poster.html",
        context!(
            link_id => link_id,
            join_url => join_url,
            poster_title => poster_title,
            poster_subtitle => poster_subtitle,
            venue_name => display.venue_name,
            accent_color => display.accent_color,
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::player::AudioPlayer;
    use crate::config::AppConfig;
    use crate::database::db::connect_in_memory;
    use crate::database::models::{init_db, seed_super_admin};
    use crate::security::tokens::generate_session_token;
    use crate::vban_engine::VbanEngine;
    use crate::web::app::create_application;
    use axum::{
        body::Body,
        http::{header, Method, Request, StatusCode},
    };
    use tower::ServiceExt;

    async fn setup_app() -> (Router, Arc<AppState>, tempfile::TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = AppConfig::load();
        cfg.static_dir = dir.path().join("static");
        cfg.templates_dir = dir.path().join("templates");
        let pool = connect_in_memory().await.unwrap();
        init_db(&pool).await.unwrap();
        seed_super_admin(&pool, "admin", "hash").await.unwrap();

        let admin_id: i64 = sqlx::query_scalar("SELECT id FROM users WHERE username = 'admin'")
            .fetch_one(&pool)
            .await
            .unwrap();
        let admin_token = generate_session_token(&pool, admin_id, "unknown", 30)
            .await
            .unwrap();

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
        let app = create_application(Arc::clone(&state));
        (app, state, dir, admin_token)
    }

    #[tokio::test]
    async fn link_generation_clamps_count_and_validates_role_and_purpose() {
        let (app, state, _dir, admin_token) = setup_app().await;

        // Disallowed roles are rejected with 400
        for bad_role in ["super_admin", "admin", "moderator", "arbitrary"] {
            let res = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri("/admin/api/links/generate")
                        .header(header::HOST, "localhost:8000")
                        .header(header::ORIGIN, "http://localhost:8000")
                        .header(header::CONTENT_TYPE, "application/json")
                        .header(header::COOKIE, format!("session_token={admin_token}"))
                        .body(Body::from(
                            json!({ "count": 1, "allowed_role": bad_role, "purpose": "login" })
                                .to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                res.status(),
                StatusCode::BAD_REQUEST,
                "expected 400 for allowed_role={bad_role}"
            );
        }

        // Disallowed purpose is rejected with 400
        let bad_purpose = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/admin/api/links/generate")
                    .header(header::HOST, "localhost:8000")
                    .header(header::ORIGIN, "http://localhost:8000")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, format!("session_token={admin_token}"))
                    .body(Body::from(
                        json!({ "count": 1, "allowed_role": "guest", "purpose": "admin_backdoor" })
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_purpose.status(), StatusCode::BAD_REQUEST);

        // Excessively large count is clamped to 100
        let clamped_high = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/admin/api/links/generate")
                    .header(header::HOST, "localhost:8000")
                    .header(header::ORIGIN, "http://localhost:8000")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, format!("session_token={admin_token}"))
                    .body(Body::from(
                        json!({ "count": 999999, "allowed_role": "guest", "purpose": "login" })
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(clamped_high.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(clamped_high.into_body(), 1024 * 64)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["urls"].as_array().unwrap().len(), 100);

        // Non-positive count is clamped to 1 and valid "user" role succeeds
        let clamped_low = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/admin/api/links/generate")
                    .header(header::HOST, "localhost:8000")
                    .header(header::ORIGIN, "http://localhost:8000")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, format!("session_token={admin_token}"))
                    .body(Body::from(
                        json!({ "count": -5, "allowed_role": "user", "purpose": "upload" })
                            .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(clamped_low.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(clamped_low.into_body(), 1024 * 64)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["urls"].as_array().unwrap().len(), 1);

        let total_rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM access_links")
            .fetch_one(&state.db)
            .await
            .unwrap();
        assert_eq!(total_rows, 101);
    }

    #[tokio::test]
    async fn qr_svg_and_poster_endpoints_require_generate_links_and_render_valid_svg() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = AppConfig::load();
        let manifest_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        cfg.static_dir = manifest_dir.join("static");
        cfg.templates_dir = manifest_dir.join("templates");
        let pool = connect_in_memory().await.unwrap();
        init_db(&pool).await.unwrap();
        seed_super_admin(&pool, "admin", "hash").await.unwrap();

        let admin_id: i64 = sqlx::query_scalar("SELECT id FROM users WHERE username = 'admin'")
            .fetch_one(&pool)
            .await
            .unwrap();
        let guest_id: i64 = sqlx::query_scalar(
            "INSERT INTO users (username, password_hash, role, is_active) VALUES ('qr_guest', '', 'guest', 1) RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap();

        let admin_token = generate_session_token(&pool, admin_id, "unknown", 30)
            .await
            .unwrap();
        let guest_token = generate_session_token(&pool, guest_id, "unknown", 30)
            .await
            .unwrap();

        let link_token = generate_access_link(
            &pool,
            admin_id,
            60,
            AccessLinkOptions::default(),
        )
        .await
        .unwrap();
        let link_id: i64 = sqlx::query_scalar("SELECT id FROM access_links WHERE token = ?")
            .bind(&link_token)
            .fetch_one(&pool)
            .await
            .unwrap();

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

        // Guest gets 403 on QR SVG and Poster page
        let guest_qr = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/admin/api/links/{link_id}/qr.svg"))
                    .header(header::COOKIE, format!("session_token={guest_token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(guest_qr.status(), StatusCode::FORBIDDEN);

        // Admin receives crisp SVG
        let admin_qr = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/admin/api/links/{link_id}/qr.svg"))
                    .header(header::HOST, "party.local:8000")
                    .header(header::COOKIE, format!("session_token={admin_token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(admin_qr.status(), StatusCode::OK);
        assert!(admin_qr
            .headers()
            .get(header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap()
            .contains("image/svg+xml"));
        let svg_body = axum::body::to_bytes(admin_qr.into_body(), 128 * 1024)
            .await
            .unwrap();
        let svg_text = String::from_utf8(svg_body.to_vec()).unwrap();
        assert!(svg_text.starts_with("<svg"));
        assert!(svg_text.ends_with("</svg>"));

        // Poster HTML auto-escapes title and references the QR SVG endpoint
        let poster = app
            .oneshot(
                Request::builder()
                    .uri(format!(
                        "/admin/poster?link_id={link_id}&title=%3Cscript%3Ealert(1)%3C/script%3E"
                    ))
                    .header(header::COOKIE, format!("session_token={admin_token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(poster.status(), StatusCode::OK);
        let html = String::from_utf8(
            axum::body::to_bytes(poster.into_body(), 64 * 1024)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(html.contains(&format!("/admin/api/links/{link_id}/qr.svg")));
        assert!(!html.contains("<script>alert(1)</script>"));
    }
}
