//! Authentication routes: guest access links, invite codes, admin login, and logout.

use axum::{
    extract::{ConnectInfo, Form, Query, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
    Json, Router,
};
use minijinja::context;
use rand::RngCore;
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::FromRow;
use std::net::SocketAddr;
use std::sync::Arc;

use crate::database::models::add_audit_log;
use crate::security::auth::{
    get_ban_status, register_failed_access, validate_and_consume_link, validate_invite_code,
};
use crate::security::client_ip::get_client_ip;
use crate::security::passwords::verify_password_constant_time;
use crate::security::rbac::extract_session_cookie;
use crate::security::tokens::{generate_session_token, invalidate_token};
use crate::security::totp::verify_totp_code;
use crate::web::app::{peer_ip_from_opt, ApiError, AppState};

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/", get(root_redirect))
        .route("/login", get(login_page).post(legacy_login))
        .route("/admin/login", get(admin_login_page).post(admin_login))
        .route("/logout", post(logout))
        .route("/api/auth/me", get(auth_me))
}

async fn auth_me(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let user = state
        .require_auth(&headers, peer_ip_from_opt(connect_info))
        .await?;
    Ok(Json(json!({
        "id": user.id,
        "username": user.username,
        "role": user.role,
    })))
}

#[derive(Deserialize)]
struct LoginQuery {
    token: Option<String>,
    code: Option<String>,
}

#[derive(Deserialize)]
struct GuestLoginForm {
    token: Option<String>,
    code: Option<String>,
}

#[derive(Deserialize)]
struct AdminLoginForm {
    username: String,
    password: String,
    #[serde(default)]
    totp_code: String,
}

#[derive(FromRow)]
struct AdminUserRow {
    id: i64,
    password_hash: String,
    is_active: i64,
    totp_secret: Option<String>,
    totp_enabled: i64,
    totp_last_step: Option<i64>,
}

fn user_agent(headers: &HeaderMap) -> &str {
    headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
}

fn random_guest_username() -> String {
    let mut bytes = [0u8; 4];
    rand::thread_rng().fill_bytes(&mut bytes);
    format!("guest_{}", hex::encode(bytes))
}

fn is_https_request(headers: &HeaderMap) -> bool {
    headers
        .get("X-Forwarded-Proto")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|p| p.eq_ignore_ascii_case("https"))
}

fn build_session_cookie(headers: &HeaderMap, token: &str) -> String {
    if is_https_request(headers) {
        format!("session_token={token}; HttpOnly; Secure; SameSite=Lax; Path=/")
    } else {
        format!("session_token={token}; HttpOnly; SameSite=Lax; Path=/")
    }
}

fn build_clear_session_cookie(headers: &HeaderMap) -> &'static str {
    if is_https_request(headers) {
        "session_token=; Max-Age=0; HttpOnly; Secure; SameSite=Lax; Path=/"
    } else {
        "session_token=; Max-Age=0; HttpOnly; SameSite=Lax; Path=/"
    }
}

fn redirect_with_cookie(url: &str, headers: &HeaderMap, token: &str) -> Response {
    let mut resp = Redirect::to(url).into_response();
    if let Ok(val) = HeaderValue::from_str(&build_session_cookie(headers, token)) {
        resp.headers_mut().insert(header::SET_COOKIE, val);
    }
    resp
}

async fn root_redirect() -> Redirect {
    Redirect::to("/request")
}

async fn login_page(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Query(query): Query<LoginQuery>,
) -> Result<Response, ApiError> {
    let ip = get_client_ip(peer_ip_from_opt(connect_info), &headers);
    if get_ban_status(&state.db, None, Some(&ip))
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
        .is_some()
    {
        return Ok(state
            .render_template(
                "login.html",
                context!(error => "Your access is temporarily blocked."),
            )?
            .into_response());
    }

    let access_value = query
        .token
        .filter(|s| !s.is_empty())
        .or_else(|| query.code.filter(|s| !s.is_empty()));

    if let Some(val) = access_value {
        let ua = user_agent(&headers);
        if let Some(resp) = try_guest_login(&state, &headers, &ip, ua, &val, false).await? {
            return Ok(resp);
        }
        let _ = register_failed_access(
            &state.db,
            None,
            Some(&ip),
            "invalid_login_code",
            Some("GET"),
            Some("/login"),
            Some(ua),
            None,
        )
        .await;
    }

    Ok(state.render_template("login.html", context!())?.into_response())
}

async fn legacy_login(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Form(form): Form<GuestLoginForm>,
) -> Result<Response, ApiError> {
    let ip = get_client_ip(peer_ip_from_opt(connect_info), &headers);
    if get_ban_status(&state.db, None, Some(&ip))
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
        .is_some()
    {
        return Ok(state
            .render_template(
                "login.html",
                context!(error => "Your access is temporarily blocked."),
            )?
            .into_response());
    }

    let access_value = form
        .token
        .filter(|s| !s.is_empty())
        .or_else(|| form.code.filter(|s| !s.is_empty()));

    let Some(val) = access_value else {
        return Ok(state
            .render_template(
                "login.html",
                context!(error => "Enter a valid access token or code"),
            )?
            .into_response());
    };

    let ua = user_agent(&headers);
    if let Some(resp) = try_guest_login(&state, &headers, &ip, ua, &val, true).await? {
        return Ok(resp);
    }

    let _ = register_failed_access(
        &state.db,
        None,
        Some(&ip),
        "invalid_login_code",
        Some("POST"),
        Some("/login"),
        Some(ua),
        None,
    )
    .await;

    Ok(state
        .render_template(
            "login.html",
            context!(error => "Invalid or expired token or code"),
        )?
        .into_response())
}

async fn try_guest_login(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    ip: &str,
    ua: &str,
    access_value: &str,
    from_form: bool,
) -> Result<Option<Response>, ApiError> {
    if let Some(consumed) = validate_and_consume_link(
        &state.db,
        access_value,
        None,
        None,
        Some(ip),
        Some(ua),
    )
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?
    {
        let guest_username = random_guest_username();
        let assigned_role = match consumed.allowed_role.as_str() {
            "user" => "user",
            _ => "guest",
        };
        let res = sqlx::query(
            "INSERT INTO users (username, password_hash, role, source_link_id) VALUES (?, ?, ?, ?)",
        )
        .bind(&guest_username)
        .bind("")
        .bind(assigned_role)
        .bind(consumed.id)
        .execute(&state.db)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;

        let user_id = res.last_insert_rowid();
        let session_timeout = state.runtime_settings_snapshot().session_timeout_minutes;
        let session_token = generate_session_token(
            &state.db,
            user_id,
            ip,
            session_timeout,
        )
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;

        let detail = if from_form {
            "Logged in via OTP form"
        } else {
            "Logged in via access link"
        };
        let _ = add_audit_log(
            &state.db,
            Some(user_id),
            "guest_login",
            Some(detail),
            Some(ip),
            None,
            None,
            None,
            None,
        )
        .await;

        return Ok(Some(redirect_with_cookie("/request", headers, &session_token)));
    }

    if let Some(invite) = validate_invite_code(&state.db, access_value, None)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
    {
        let guest_username = random_guest_username();
        let role = match invite.role.as_str() {
            "guest" | "user" | "moderator" => invite.role.as_str(),
            _ => "guest",
        };
        let res = sqlx::query("INSERT INTO users (username, password_hash, role) VALUES (?, ?, ?)")
            .bind(&guest_username)
            .bind("")
            .bind(role)
            .execute(&state.db)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?;

        let user_id = res.last_insert_rowid();
        let session_timeout = state.runtime_settings_snapshot().session_timeout_minutes;
        let session_token = generate_session_token(
            &state.db,
            user_id,
            ip,
            session_timeout,
        )
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;

        let detail = if from_form {
            "Logged in via invite code form"
        } else {
            "Logged in via invite code"
        };
        let _ = add_audit_log(
            &state.db,
            Some(user_id),
            "guest_login",
            Some(detail),
            Some(ip),
            None,
            None,
            None,
            None,
        )
        .await;

        return Ok(Some(redirect_with_cookie("/request", headers, &session_token)));
    }

    Ok(None)
}

async fn admin_login_page(State(state): State<Arc<AppState>>) -> Result<Response, ApiError> {
    Ok(state
        .render_template("admin_login.html", context!())?
        .into_response())
}

async fn admin_login(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Form(form): Form<AdminLoginForm>,
) -> Result<Response, ApiError> {
    let ip = get_client_ip(peer_ip_from_opt(connect_info), &headers);
    if get_ban_status(&state.db, None, Some(&ip))
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
        .is_some()
    {
        let html = state.render_template(
            "admin_login.html",
            context!(error => "Your access is temporarily blocked."),
        )?;
        return Ok((StatusCode::FORBIDDEN, html).into_response());
    }

    let clean_username = form.username.trim();
    let user: Option<AdminUserRow> = sqlx::query_as(
        "SELECT id, password_hash, is_active, totp_secret, totp_enabled, totp_last_step \
         FROM users WHERE LOWER(username) = LOWER(?)",
    )
    .bind(clean_username)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;

    let password_hash = user
        .as_ref()
        .filter(|u| u.is_active != 0 && !u.password_hash.is_empty())
        .map(|u| u.password_hash.clone());
    let is_valid = verify_password_constant_time(form.password, password_hash).await;

    if is_valid {
        let matched_user = user.expect("checked is_some");
        let user_id = matched_user.id;
        if get_ban_status(&state.db, Some(user_id), None)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?
            .is_some()
        {
            let html = state.render_template(
                "admin_login.html",
                context!(error => "Your account is temporarily blocked."),
            )?;
            return Ok((StatusCode::FORBIDDEN, html).into_response());
        }
        let used_2fa = matched_user.totp_enabled != 0;

        if used_2fa {
            let Some(ref secret) = matched_user.totp_secret.filter(|s| !s.is_empty()) else {
                return Err(ApiError::internal("TOTP enabled without secret"));
            };
            let trimmed_code = form.totp_code.trim();
            if trimmed_code.is_empty() {
                let html = state.render_template(
                    "admin_login.html",
                    context!(
                        error => "Enter your 6-digit authenticator (2FA) code to continue.",
                        prefill_username => clean_username,
                        needs_totp => true,
                    ),
                )?;
                return Ok((StatusCode::UNAUTHORIZED, html).into_response());
            }

            let Some(matched_step) =
                verify_totp_code(secret, trimmed_code, matched_user.totp_last_step)
            else {
                let _ = register_failed_access(
                    &state.db,
                    None,
                    Some(&ip),
                    "admin_totp_failed",
                    Some("POST"),
                    Some("/admin/login"),
                    Some(user_agent(&headers)),
                    Some("Invalid or replayed TOTP 2FA code"),
                )
                .await;
                let html = state.render_template(
                    "admin_login.html",
                    context!(
                        error => "Invalid or expired 2FA code.",
                        prefill_username => clean_username,
                        needs_totp => true,
                    ),
                )?;
                return Ok((StatusCode::UNAUTHORIZED, html).into_response());
            };

            let step_res = sqlx::query(
                "UPDATE users SET totp_last_step = ? \
                 WHERE id = ? AND (totp_last_step IS NULL OR totp_last_step < ?)",
            )
            .bind(matched_step)
            .bind(user_id)
            .bind(matched_step)
            .execute(&state.db)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?;
            if step_res.rows_affected() == 0 {
                let html = state.render_template(
                    "admin_login.html",
                    context!(
                        error => "This 2FA code was already used. Wait for the next code.",
                        prefill_username => clean_username,
                        needs_totp => true,
                    ),
                )?;
                return Ok((StatusCode::UNAUTHORIZED, html).into_response());
            }
        }

        let session_timeout = state.runtime_settings_snapshot().session_timeout_minutes;
        let session_token = generate_session_token(
            &state.db,
            user_id,
            &ip,
            session_timeout,
        )
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;

        let _ = add_audit_log(
            &state.db,
            Some(user_id),
            if used_2fa {
                "admin_login_2fa"
            } else {
                "admin_login"
            },
            Some(if used_2fa {
                "Admin login successful (TOTP 2FA verified)"
            } else {
                "Admin login successful"
            }),
            Some(&ip),
            None,
            None,
            None,
            None,
        )
        .await;

        return Ok(redirect_with_cookie("/admin/dashboard", &headers, &session_token));
    }

    let safe_username: String = clean_username
        .chars()
        .filter(|c| !c.is_control())
        .take(120)
        .collect();
    let detail = format!("Failed administrator login for username: {safe_username}");
    let _ = register_failed_access(
        &state.db,
        None,
        Some(&ip),
        "admin_login_failed",
        Some("POST"),
        Some("/admin/login"),
        Some(user_agent(&headers)),
        Some(&detail),
    )
    .await;

    Ok(state
        .render_template(
            "admin_login.html",
            context!(error => "Invalid username or password"),
        )?
        .into_response())
}

async fn logout(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Some(token) =
        extract_session_cookie(headers.get(header::COOKIE).and_then(|v| v.to_str().ok()))
    {
        let _ = invalidate_token(&state.db, &token).await;
    }

    let mut resp = Redirect::to("/request").into_response();
    resp.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_static(build_clear_session_cookie(&headers)),
    );
    resp
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::player::AudioPlayer;
    use crate::config::AppConfig;
    use crate::database::db::connect_in_memory;
    use crate::database::models::{init_db, seed_super_admin};
    use crate::security::tokens::{get_session_user, SessionIpBinding};
    use crate::vban_engine::VbanEngine;
    use crate::web::app::create_application;
    use axum::{
        body::Body,
        http::{Method, Request},
    };
    use tower::ServiceExt;

    #[tokio::test]
    async fn logout_requires_same_origin_post_and_invalidates_session() {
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
        let token = generate_session_token(&pool, admin_id, "unknown", 30)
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
        let state = Arc::new(AppState::new(cfg, pool.clone(), vban, player));
        let app = create_application(state);

        // GET /logout is rejected (405) and preserves the session
        let get_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/logout")
                    .header(header::COOKIE, format!("session_token={token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(get_res.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert!(
            get_session_user(&pool, &token, Some("unknown"), 30, SessionIpBinding::None)
                .await
                .unwrap()
                .is_some()
        );

        // Cross-origin POST /logout is blocked by CSRF middleware (403) and preserves session
        let csrf_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/logout")
                    .header(header::HOST, "localhost:8000")
                    .header(header::ORIGIN, "https://evil.example")
                    .header(header::COOKIE, format!("session_token={token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(csrf_res.status(), StatusCode::FORBIDDEN);
        assert!(
            get_session_user(&pool, &token, Some("unknown"), 30, SessionIpBinding::None)
                .await
                .unwrap()
                .is_some()
        );

        // Same-origin POST /logout succeeds, clears cookie, and deletes session
        let post_res = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/logout")
                    .header(header::HOST, "localhost:8000")
                    .header(header::ORIGIN, "http://localhost:8000")
                    .header(header::COOKIE, format!("session_token={token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(post_res.status(), StatusCode::SEE_OTHER);
        let set_cookie = post_res
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap();
        assert!(set_cookie.contains("Max-Age=0"));
        assert!(
            get_session_user(&pool, &token, Some("unknown"), 30, SessionIpBinding::None)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn default_access_link_supports_guest_login_and_capability_quotas() {
        use crate::security::auth::{check_user_link_quota, LinkQuotaCheck};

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
        let state = Arc::new(AppState::new(cfg, pool.clone(), vban, player));
        let app = create_application(state);

        // 1. Admin generates a default single-use access link (no purpose specified)
        let gen_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/admin/api/links/generate")
                    .header(header::HOST, "localhost:8000")
                    .header(header::ORIGIN, "http://localhost:8000")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, format!("session_token={admin_token}"))
                    .body(Body::from(r#"{"count":1,"max_uses":1,"per_user_limit":2}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(gen_res.status(), StatusCode::OK);
        let body_bytes = axum::body::to_bytes(gen_res.into_body(), 1024 * 16)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body_bytes).unwrap();
        assert_eq!(body["can_request"], true);
        assert_eq!(body["can_upload"], true);
        let url = body["urls"][0].as_str().unwrap();
        let link_token = url.split("token=").nth(1).unwrap();

        // 2. Guest logs in with the default access link
        let login_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri(format!("/login?token={link_token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(login_res.status(), StatusCode::SEE_OTHER);
        let cookie_hdr = login_res
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap();
        let guest_session = cookie_hdr
            .strip_prefix("session_token=")
            .unwrap()
            .split(';')
            .next()
            .unwrap();

        let guest_user =
            get_session_user(&pool, guest_session, Some("unknown"), 30, SessionIpBinding::None)
                .await
                .unwrap()
                .expect("guest session should be active");
        let link_id = guest_user.source_link_id.expect("source_link_id set");

        // 3. Even though max_uses=1 was consumed at login, guest can both request and upload
        assert_eq!(
            check_user_link_quota(&pool, guest_user.id, link_id, false)
                .await
                .unwrap(),
            LinkQuotaCheck::Allowed
        );
        assert_eq!(
            check_user_link_quota(&pool, guest_user.id, link_id, true)
                .await
                .unwrap(),
            LinkQuotaCheck::Allowed
        );

        // 4. Request-only link allows login + text requests, but forbids MP3 uploads
        let req_only_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/admin/api/links/generate")
                    .header(header::HOST, "localhost:8000")
                    .header(header::ORIGIN, "http://localhost:8000")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, format!("session_token={admin_token}"))
                    .body(Body::from(r#"{"can_request":true,"can_upload":false}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(req_only_res.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(req_only_res.into_body(), 1024 * 16)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let req_only_token = body["urls"][0]
            .as_str()
            .unwrap()
            .split("token=")
            .nth(1)
            .unwrap();

        let login2 = app
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri(format!("/login?token={req_only_token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(login2.status(), StatusCode::SEE_OTHER);
        let guest2_session = login2
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .strip_prefix("session_token=")
            .unwrap()
            .split(';')
            .next()
            .unwrap();
        let guest2 =
            get_session_user(&pool, guest2_session, Some("unknown"), 30, SessionIpBinding::None)
                .await
                .unwrap()
                .unwrap();
        let link2_id = guest2.source_link_id.unwrap();

        assert_eq!(
            check_user_link_quota(&pool, guest2.id, link2_id, false)
                .await
                .unwrap(),
            LinkQuotaCheck::Allowed
        );
        assert!(matches!(
            check_user_link_quota(&pool, guest2.id, link2_id, true)
                .await
                .unwrap(),
            LinkQuotaCheck::Forbidden(_)
        ));
    }
}
