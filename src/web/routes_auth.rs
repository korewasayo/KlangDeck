//! Authentication routes: guest access links, invite codes, admin login, and logout.
//!
//! Mirrors `web/routes_auth.py`.

use axum::{
    extract::{ConnectInfo, Form, Query, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Redirect, Response},
    routing::get,
    Router,
};
use minijinja::context;
use rand::RngCore;
use serde::Deserialize;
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
use crate::web::app::{peer_ip_from_opt, ApiError, AppState};

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/", get(root_redirect))
        .route("/login", get(login_page).post(legacy_login))
        .route("/admin/login", get(admin_login_page).post(admin_login))
        .route("/logout", get(logout))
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
}

#[derive(FromRow)]
struct AdminUserRow {
    id: i64,
    password_hash: String,
    is_active: i64,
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

fn build_session_cookie(headers: &HeaderMap, token: &str) -> String {
    let is_secure = headers
        .get("X-Forwarded-Proto")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|p| p.eq_ignore_ascii_case("https"));
    if is_secure {
        format!("session_token={token}; HttpOnly; Secure; SameSite=Lax; Path=/")
    } else {
        format!("session_token={token}; HttpOnly; SameSite=Lax; Path=/")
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
    if let Some(link_id) = validate_and_consume_link(
        &state.db,
        access_value,
        Some("login"),
        Some("guest"),
        Some(ip),
        Some(ua),
    )
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?
    {
        let guest_username = random_guest_username();
        let res = sqlx::query(
            "INSERT INTO users (username, password_hash, role, source_link_id) VALUES (?, ?, 'guest', ?)",
        )
        .bind(&guest_username)
        .bind("")
        .bind(link_id)
        .execute(&state.db)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;

        let user_id = res.last_insert_rowid();
        let session_token = generate_session_token(
            &state.db,
            user_id,
            ip,
            state.config.session_timeout_minutes,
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

    if let Some(invite) = validate_invite_code(&state.db, access_value, Some("guest"))
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
    {
        let guest_username = random_guest_username();
        let role = if invite.role.is_empty() {
            "guest"
        } else {
            &invite.role
        };
        let res = sqlx::query("INSERT INTO users (username, password_hash, role) VALUES (?, ?, ?)")
            .bind(&guest_username)
            .bind("")
            .bind(role)
            .execute(&state.db)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?;

        let user_id = res.last_insert_rowid();
        let session_token = generate_session_token(
            &state.db,
            user_id,
            ip,
            state.config.session_timeout_minutes,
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
        "SELECT id, password_hash, is_active FROM users WHERE LOWER(username) = LOWER(?)",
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
        let user_id = user.expect("checked is_some").id;
        let session_token = generate_session_token(
            &state.db,
            user_id,
            &ip,
            state.config.session_timeout_minutes,
        )
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;

        let _ = add_audit_log(
            &state.db,
            Some(user_id),
            "admin_login",
            Some("Admin login successful"),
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
        user.map(|u| u.id),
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
        HeaderValue::from_static("session_token=; Max-Age=0; HttpOnly; Secure; SameSite=Lax; Path=/"),
    );
    resp
}
