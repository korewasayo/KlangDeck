//! Admin dashboard, user/role management, audit log, invite codes, bans,
//! statistics, CSV history export, active session revocation, and Prometheus metrics.

use axum::{
    extract::{ConnectInfo, Path, Query, State},
    http::{header, HeaderMap, HeaderValue},
    response::{Html, IntoResponse, Response},
    routing::{delete, get, patch, post},
    Json, Router,
};
use chrono::Utc;
use minijinja::context;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::{FromRow, QueryBuilder, Sqlite};
use std::net::SocketAddr;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use crate::audio::icecast::{load_icecast_config, save_icecast_config};
use crate::audio::mixer::MixerConfig;
use crate::database::guest::{DisplayConfig, DISPLAY_SETTINGS_KEY};
use crate::database::library::enforce_library_disk_quota;
use crate::database::models::{
    add_audit_log, load_runtime_settings, load_station_rules, save_runtime_settings,
    RuntimeSettings,
};
use crate::security::api_keys::{
    create_api_key, list_api_keys, revoke_api_key, validate_api_key_role,
};
use crate::security::auth::{
    check_invite_code, create_manual_ban, generate_invite_code,
};
use crate::security::client_ip::get_client_ip;
use crate::security::passwords::hash_password_async;
use crate::security::rbac::{extract_session_cookie, role_level};
use crate::security::tokens::{
    hash_session_token, invalidate_all_user_sessions, parse_utc_timestamp,
};
use crate::security::totp::{build_otpauth_uri, generate_totp_secret, verify_totp_code};
use crate::vban_engine::RouteMap;
use crate::web::app::{peer_ip_from_opt, ApiError, AppEvent, AppState};
use crate::web::qr::encode_qr_svg;
use crate::webhooks::{
    deliver_webhook_notification, load_webhook_config, save_webhook_config,
    validate_discord_webhook_url, validate_telegram_bot_token, validate_telegram_chat_id,
    WebhookNotification,
};

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/admin/dashboard", get(admin_dashboard))
        .route("/admin/api/users", get(get_users).post(create_user))
        .route("/admin/api/users/:user_id", delete(deactivate_user))
        .route("/admin/api/users/:user_id/role", patch(change_user_role))
        .route(
            "/admin/api/users/:user_id/password",
            patch(change_user_password),
        )
        .route("/admin/api/audit-log", get(get_audit_log))
        .route("/admin/api/bans", get(get_bans))
        .route(
            "/admin/api/invite-codes/generate",
            post(generate_codes),
        )
        .route("/admin/api/invite-codes", get(get_invite_codes))
        .route(
            "/admin/api/invite-codes/:code/validate",
            post(validate_code_endpoint),
        )
        .route("/admin/api/users/:user_id/ban", post(ban_user))
        .route("/admin/api/ip/:ip_address/ban", post(ban_ip))
        .route("/admin/api/system/health", get(get_system_health))
        .route("/admin/api/stats", get(get_admin_stats))
        .route("/admin/api/history.csv", get(export_history_csv))
        .route("/admin/api/sessions", get(get_active_sessions))
        .route("/admin/api/sessions/:session_id", delete(revoke_session))
        .route(
            "/admin/api/sessions/revoke-others",
            post(revoke_other_sessions),
        )
        .route(
            "/admin/api/webhooks",
            get(get_webhooks_config).patch(update_webhooks_config),
        )
        .route("/admin/api/webhooks/test", post(test_webhooks))
        .route("/admin/api/auth/2fa/status", get(get_2fa_status))
        .route("/admin/api/auth/2fa/setup", post(setup_2fa))
        .route("/admin/api/auth/2fa/qr.svg", get(get_2fa_qr_svg))
        .route("/admin/api/auth/2fa/enable", post(enable_2fa))
        .route("/admin/api/auth/2fa/disable", post(disable_2fa))
        .route("/admin/api/users/:user_id/reset-2fa", post(reset_user_2fa))
        .route(
            "/admin/api/settings",
            get(get_runtime_settings).patch(update_runtime_settings),
        )
        .route("/admin/api/backup", get(export_backup_json))
        .route("/admin/api/backup/restore", post(restore_backup_json))
        .route(
            "/admin/api/icecast",
            get(get_icecast_settings).patch(update_icecast_settings),
        )
        .route("/admin/api/icecast/reconnect", post(reconnect_icecast_relay))
        .route("/admin/api/system/update-ytdlp", post(update_ytdlp_binary))
        .route(
            "/admin/api/api-keys",
            get(admin_list_api_keys).post(admin_create_api_key),
        )
        .route("/admin/api/api-keys/:key_id", delete(admin_revoke_api_key))
        .route("/metrics", get(get_prometheus_metrics))
}

#[derive(Serialize, FromRow)]
struct UserSummary {
    id: i64,
    username: String,
    role: String,
    is_active: i64,
    created_at: String,
}

#[derive(Serialize, FromRow)]
struct AuditLogJoinRow {
    id: i64,
    user_id: Option<i64>,
    username: Option<String>,
    category: String,
    action: String,
    details: Option<String>,
    ip_address: Option<String>,
    request_method: Option<String>,
    request_path: Option<String>,
    user_agent: Option<String>,
    timestamp: String,
}

#[derive(Serialize, FromRow)]
struct BanJoinRow {
    id: i64,
    user_id: Option<i64>,
    username: Option<String>,
    ip_address: Option<String>,
    reason: String,
    banned_until: Option<String>,
    is_active: i64,
    created_at: String,
}

#[derive(Serialize, FromRow)]
struct InviteCodeSummary {
    id: i64,
    code: String,
    role: String,
    expires_at: String,
    max_uses: i64,
    used_count: i64,
    allow_uploads: i64,
    allow_urls: i64,
    is_active: i64,
    created_at: String,
}

#[derive(Deserialize)]
struct CreateUserPayload {
    username: Option<String>,
    password: Option<String>,
    role: Option<String>,
}

#[derive(Deserialize)]
struct RolePayload {
    role: Option<String>,
}

#[derive(Deserialize)]
struct PasswordPayload {
    password: Option<String>,
}

#[derive(Deserialize)]
struct UsersQuery {
    limit: Option<i64>,
    offset: Option<i64>,
}

#[derive(Deserialize)]
struct AuditQuery {
    category: Option<String>,
    search: Option<String>,
    limit: Option<i64>,
    offset: Option<i64>,
}

#[derive(Deserialize)]
struct InviteGeneratePayload {
    code: Option<String>,
    role: Option<String>,
    expires_minutes: Option<i64>,
    max_uses: Option<i64>,
    allow_uploads: Option<bool>,
    allow_urls: Option<bool>,
}

#[derive(Deserialize)]
struct BanPayload {
    reason: Option<String>,
    minutes: Option<i64>,
}

#[derive(Serialize)]
struct BinaryHealth {
    available: bool,
    version: Option<String>,
    error: Option<String>,
}

#[derive(Serialize)]
struct SystemBinariesHealth {
    ffmpeg: BinaryHealth,
    ffprobe: BinaryHealth,
    yt_dlp: BinaryHealth,
    spotdl: BinaryHealth,
    cloudflared: BinaryHealth,
}

#[derive(Serialize)]
struct SystemHealthResponse {
    status: &'static str,
    runtime: &'static str,
    db_ok: bool,
    udp_port: u16,
    vban_dest_port: u16,
    route_groups: usize,
    binaries: SystemBinariesHealth,
}

async fn admin_dashboard(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
) -> Result<Html<String>, ApiError> {
    let user = state
        .require_permission(&headers, peer_ip_from_opt(connect_info), "view_dashboard")
        .await?;
    state.render_template("admin_dashboard.html", context!(user => user))
}

async fn get_users(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Query(query): Query<UsersQuery>,
) -> Result<Response, ApiError> {
    state
        .require_permission(&headers, peer_ip_from_opt(connect_info), "manage_users")
        .await?;

    let limit = query.limit.unwrap_or(200).clamp(1, 500);
    let offset = query.offset.unwrap_or(0).max(0);

    let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users")
        .fetch_one(&state.db)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;

    let rows: Vec<UserSummary> = sqlx::query_as(
        "SELECT id, username, role, is_active, created_at FROM users \
         ORDER BY created_at DESC, id DESC LIMIT ? OFFSET ?",
    )
    .bind(limit)
    .bind(offset)
    .fetch_all(&state.db)
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;

    let mut resp = Json(rows).into_response();
    if let Ok(val) = HeaderValue::from_str(&total.to_string()) {
        resp.headers_mut()
            .insert(header::HeaderName::from_static("x-total-count"), val);
    }
    Ok(resp)
}

async fn create_user(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Json(data): Json<CreateUserPayload>,
) -> Result<Json<Value>, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let user = state
        .require_permission(&headers, peer, "manage_users")
        .await?;

    let username = data
        .username
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ApiError::bad_request("Username and password required"))?;
    let password = data
        .password
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ApiError::bad_request("Username and password required"))?;
    let role = data
        .role
        .unwrap_or_else(|| "user".to_string())
        .trim()
        .to_ascii_lowercase();
    if !matches!(
        role.as_str(),
        "super_admin" | "admin" | "moderator" | "user" | "guest"
    ) {
        return Err(ApiError::bad_request("Invalid role"));
    }
    if role == "super_admin" && user.role != "super_admin" {
        return Err(ApiError::forbidden(
            "Only a super_admin can create another super_admin account",
        ));
    }
    if role_level(&role) > role_level(&user.role) {
        return Err(ApiError::forbidden(
            "Cannot create a user with higher privileges than your own role",
        ));
    }

    let hashed_pw = hash_password_async(password)
        .await
        .map_err(ApiError::internal)?;

    let res = sqlx::query("INSERT INTO users (username, password_hash, role) VALUES (?, ?, ?)")
        .bind(&username)
        .bind(&hashed_pw)
        .bind(&role)
        .execute(&state.db)
        .await
        .map_err(|_| ApiError::bad_request("Could not create user. Username might already exist."))?;

    let ip = get_client_ip(peer, &headers);
    let detail = format!("Created user {username} with role {role}");
    let _ = add_audit_log(
        &state.db,
        Some(user.id),
        "create_user",
        Some(&detail),
        Some(&ip),
        None,
        None,
        None,
        None,
    )
    .await;

    Ok(Json(json!({
        "id": res.last_insert_rowid(),
        "username": username,
        "role": role,
    })))
}

async fn deactivate_user(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Path(user_id): Path<i64>,
) -> Result<Json<Value>, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let user = state
        .require_permission(&headers, peer, "manage_users")
        .await?;

    if user_id == user.id {
        return Err(ApiError::bad_request("Cannot deactivate your own account"));
    }
    let target_role: Option<String> = sqlx::query_scalar("SELECT role FROM users WHERE id = ?")
        .bind(user_id)
        .fetch_optional(&state.db)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    let Some(target_role) = target_role else {
        return Err(ApiError::not_found("User not found"));
    };
    if role_level(&target_role) >= role_level(&user.role) {
        return Err(ApiError::forbidden(
            "Cannot deactivate a user with equal or higher role",
        ));
    }

    sqlx::query("UPDATE users SET is_active = 0 WHERE id = ?")
        .bind(user_id)
        .execute(&state.db)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;

    let ip = get_client_ip(peer, &headers);
    let detail = format!("Deactivated user {user_id}");
    let _ = add_audit_log(
        &state.db,
        Some(user.id),
        "deactivate_user",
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

async fn change_user_role(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Path(user_id): Path<i64>,
    Json(data): Json<RolePayload>,
) -> Result<Json<Value>, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let user = state
        .require_role(&headers, peer, &["super_admin"])
        .await?;

    let new_role = data
        .role
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ApiError::bad_request("Role required"))?;

    sqlx::query("UPDATE users SET role = ? WHERE id = ?")
        .bind(&new_role)
        .bind(user_id)
        .execute(&state.db)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;

    let ip = get_client_ip(peer, &headers);
    let detail = format!("Changed role of user {user_id} to {new_role}");
    let _ = add_audit_log(
        &state.db,
        Some(user.id),
        "change_role",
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

async fn change_user_password(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Path(user_id): Path<i64>,
    Json(data): Json<PasswordPayload>,
) -> Result<Json<Value>, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let user = state
        .require_role(&headers, peer, &["super_admin"])
        .await?;

    let new_password = data
        .password
        .filter(|p| p.len() >= 4)
        .ok_or_else(|| ApiError::bad_request("Password must be at least 4 characters"))?;

    let hashed_pw = hash_password_async(new_password)
        .await
        .map_err(ApiError::internal)?;
    sqlx::query("UPDATE users SET password_hash = ? WHERE id = ?")
        .bind(&hashed_pw)
        .bind(user_id)
        .execute(&state.db)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;

    let _ = invalidate_all_user_sessions(&state.db, user_id).await;

    let ip = get_client_ip(peer, &headers);
    let detail = format!("Changed password for user {user_id}");
    let _ = add_audit_log(
        &state.db,
        Some(user.id),
        "change_password",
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

async fn get_audit_log(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Query(query): Query<AuditQuery>,
) -> Result<Response, ApiError> {
    state
        .require_role(&headers, peer_ip_from_opt(connect_info), &["admin", "super_admin"])
        .await?;

    let category = query.category.unwrap_or_default();
    if !category.is_empty()
        && !matches!(
            category.as_str(),
            "authentication" | "security" | "access" | "media" | "administration" | "system"
        )
    {
        return Err(ApiError::bad_request("Unknown audit category"));
    }

    let search: String = query
        .search
        .unwrap_or_default()
        .trim()
        .chars()
        .take(128)
        .collect();
    let limit = query.limit.unwrap_or(100).clamp(1, 500);
    let offset = query.offset.unwrap_or(0).max(0);

    fn push_audit_filters(
        qb: &mut QueryBuilder<'_, Sqlite>,
        category: &str,
        search: &str,
    ) {
        let mut has_where = false;
        if !category.is_empty() {
            qb.push("WHERE a.category = ");
            qb.push_bind(category.to_string());
            has_where = true;
        }

        if !search.is_empty() {
            let pattern = format!("%{search}%");
            qb.push(if has_where { " AND (" } else { "WHERE (" });
            qb.push("u.username LIKE ");
            qb.push_bind(pattern.clone());
            qb.push(" OR a.action LIKE ");
            qb.push_bind(pattern.clone());
            qb.push(" OR a.details LIKE ");
            qb.push_bind(pattern.clone());
            qb.push(" OR a.ip_address LIKE ");
            qb.push_bind(pattern.clone());
            qb.push(" OR a.request_path LIKE ");
            qb.push_bind(pattern.clone());
            qb.push(" OR a.user_agent LIKE ");
            qb.push_bind(pattern);
            qb.push(")");
        }
    }

    let mut count_qb: QueryBuilder<Sqlite> =
        QueryBuilder::new("SELECT COUNT(*) FROM audit_log a LEFT JOIN users u ON a.user_id = u.id ");
    push_audit_filters(&mut count_qb, &category, &search);
    let total: i64 = count_qb
        .build_query_scalar()
        .fetch_one(&state.db)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;

    let mut qb: QueryBuilder<Sqlite> = QueryBuilder::new(
        "SELECT a.id, a.user_id, u.username, a.category, a.action, a.details, \
         a.ip_address, a.request_method, a.request_path, a.user_agent, a.timestamp \
         FROM audit_log a LEFT JOIN users u ON a.user_id = u.id ",
    );
    push_audit_filters(&mut qb, &category, &search);

    qb.push(" ORDER BY a.timestamp DESC, a.id DESC LIMIT ");
    qb.push_bind(limit);
    qb.push(" OFFSET ");
    qb.push_bind(offset);

    let rows: Vec<AuditLogJoinRow> = qb
        .build_query_as()
        .fetch_all(&state.db)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;

    let mut resp = Json(rows).into_response();
    if let Ok(val) = HeaderValue::from_str(&total.to_string()) {
        resp.headers_mut()
            .insert(header::HeaderName::from_static("x-total-count"), val);
    }
    Ok(resp)
}

async fn get_bans(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
) -> Result<Json<Vec<BanJoinRow>>, ApiError> {
    state
        .require_role(&headers, peer_ip_from_opt(connect_info), &["admin", "super_admin"])
        .await?;

    let rows: Vec<BanJoinRow> = sqlx::query_as(
        "SELECT b.id, b.user_id, u.username, b.ip_address, b.reason, b.banned_until, b.is_active, b.created_at \
         FROM user_bans b LEFT JOIN users u ON b.user_id = u.id \
         ORDER BY b.created_at DESC LIMIT 200",
    )
    .fetch_all(&state.db)
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;

    Ok(Json(rows))
}

async fn generate_codes(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Json(data): Json<InviteGeneratePayload>,
) -> Result<Json<Value>, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let user = state
        .require_role(&headers, peer, &["admin", "super_admin"])
        .await?;

    let role = data
        .role
        .unwrap_or_else(|| "guest".to_string())
        .trim()
        .to_ascii_lowercase();
    if !matches!(role.as_str(), "guest" | "user" | "moderator") {
        return Err(ApiError::bad_request(
            "Invite code role must be one of: guest, user, moderator",
        ));
    }
    let expires_minutes = data.expires_minutes.unwrap_or(60).max(1);
    let max_uses = data.max_uses.unwrap_or(1).max(1);
    let allow_uploads = data.allow_uploads.unwrap_or(true);
    let allow_urls = data.allow_urls.unwrap_or(true);

    let generated = generate_invite_code(
        &state.db,
        user.id,
        data.code.as_deref(),
        &role,
        expires_minutes,
        max_uses,
        allow_uploads,
        allow_urls,
    )
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;

    let ip = get_client_ip(peer, &headers);
    let detail = format!("Generated invite code {generated}");
    let _ = add_audit_log(
        &state.db,
        Some(user.id),
        "generate_invite_code",
        Some(&detail),
        Some(&ip),
        None,
        None,
        None,
        None,
    )
    .await;

    Ok(Json(json!({
        "status": "success",
        "code": generated,
        "role": role,
        "expires_minutes": expires_minutes,
        "max_uses": max_uses,
    })))
}

async fn get_invite_codes(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
) -> Result<Json<Vec<InviteCodeSummary>>, ApiError> {
    state
        .require_role(&headers, peer_ip_from_opt(connect_info), &["admin", "super_admin"])
        .await?;

    let rows: Vec<InviteCodeSummary> = sqlx::query_as(
        "SELECT id, code, role, expires_at, max_uses, used_count, allow_uploads, allow_urls, is_active, created_at \
         FROM invite_codes ORDER BY created_at DESC LIMIT 100",
    )
    .fetch_all(&state.db)
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;

    Ok(Json(rows))
}

async fn validate_code_endpoint(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Path(code): Path<String>,
) -> Result<Json<Value>, ApiError> {
    state
        .require_role(&headers, peer_ip_from_opt(connect_info), &["admin", "super_admin"])
        .await?;

    let result = check_invite_code(&state.db, &code, None)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;

    Ok(Json(json!({
        "valid": result.is_some(),
        "code": result.as_ref().map(|r| r.code.as_str()),
        "role": result.as_ref().map(|r| r.role.as_str()),
    })))
}

async fn ban_user(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Path(user_id): Path<i64>,
    Json(data): Json<BanPayload>,
) -> Result<Json<Value>, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let user = state
        .require_role(&headers, peer, &["admin", "super_admin"])
        .await?;

    if user_id == user.id {
        return Err(ApiError::bad_request("Cannot ban your own account"));
    }
    let target_role: Option<String> = sqlx::query_scalar("SELECT role FROM users WHERE id = ?")
        .bind(user_id)
        .fetch_optional(&state.db)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    let Some(target_role) = target_role else {
        return Err(ApiError::not_found("User not found"));
    };
    if role_level(&target_role) >= role_level(&user.role) {
        return Err(ApiError::forbidden(
            "Cannot ban a user with equal or higher role",
        ));
    }

    let reason = data.reason.unwrap_or_else(|| "manual_ban".to_string());
    let minutes = data.minutes.unwrap_or(60).max(1);
    let (ban_id, banned_until) =
        create_manual_ban(&state.db, Some(user_id), None, &reason, minutes)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?;

    let ip = get_client_ip(peer, &headers);
    let detail = format!("Banned user {user_id} for {minutes} minutes: {reason}");
    let _ = add_audit_log(
        &state.db,
        Some(user.id),
        "ban_user",
        Some(&detail),
        Some(&ip),
        None,
        None,
        None,
        None,
    )
    .await;

    Ok(Json(json!({
        "status": "success",
        "ban": {"id": ban_id, "reason": reason, "banned_until": banned_until},
    })))
}

async fn ban_ip(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Path(ip_address): Path<String>,
    Json(data): Json<BanPayload>,
) -> Result<Json<Value>, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let user = state
        .require_role(&headers, peer, &["admin", "super_admin"])
        .await?;

    let reason = data.reason.unwrap_or_else(|| "manual_ip_ban".to_string());
    let minutes = data.minutes.unwrap_or(60).max(1);
    let (ban_id, banned_until) =
        create_manual_ban(&state.db, None, Some(&ip_address), &reason, minutes)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?;

    let ip = get_client_ip(peer, &headers);
    let detail = format!("Banned IP {ip_address} for {minutes} minutes: {reason}");
    let _ = add_audit_log(
        &state.db,
        Some(user.id),
        "ban_ip",
        Some(&detail),
        Some(&ip),
        None,
        None,
        None,
        None,
    )
    .await;

    Ok(Json(json!({
        "status": "success",
        "ban": {"id": ban_id, "reason": reason, "banned_until": banned_until},
    })))
}

async fn probe_binary_version(program: &str, args: &[&str]) -> BinaryHealth {
    const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

    let mut cmd = tokio::process::Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) => {
            let reason = if err.kind() == std::io::ErrorKind::NotFound {
                "not found".to_string()
            } else {
                format!("spawn error: {}", err.kind())
            };
            return BinaryHealth {
                available: false,
                version: None,
                error: Some(reason),
            };
        }
    };

    match tokio::time::timeout(PROBE_TIMEOUT, child.wait_with_output()).await {
        Ok(Ok(output)) => {
            let first_line = |bytes: &[u8]| -> Option<String> {
                String::from_utf8_lossy(bytes)
                    .lines()
                    .map(str::trim)
                    .find(|l| !l.is_empty())
                    .map(|l| l.chars().take(160).collect())
            };
            let version = first_line(&output.stdout).or_else(|| first_line(&output.stderr));
            if output.status.success() {
                BinaryHealth {
                    available: true,
                    version,
                    error: None,
                }
            } else {
                BinaryHealth {
                    available: false,
                    version: None,
                    error: Some(format!("exited with {}", output.status)),
                }
            }
        }
        Ok(Err(err)) => BinaryHealth {
            available: false,
            version: None,
            error: Some(format!("io error: {}", err.kind())),
        },
        Err(_) => BinaryHealth {
            available: false,
            version: None,
            error: Some("timed out".to_string()),
        },
    }
}

async fn get_system_health(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
) -> Result<Json<SystemHealthResponse>, ApiError> {
    state
        .require_permission(&headers, peer_ip_from_opt(connect_info), "view_dashboard")
        .await?;

    let db_ok = sqlx::query_scalar::<_, i64>("SELECT 1")
        .fetch_one(&state.db)
        .await
        .is_ok();

    let cloudflared_fut = async {
        match crate::tunnel::find_cloudflared() {
            Some(path) => {
                let path_str = path.to_string_lossy().into_owned();
                probe_binary_version(&path_str, &["--version"]).await
            }
            None => BinaryHealth {
                available: false,
                version: None,
                error: Some("not found".to_string()),
            },
        }
    };

    let (ffmpeg, ffprobe, yt_dlp, spotdl, cloudflared) = tokio::join!(
        probe_binary_version(&state.config.ffmpeg_path, &["-version"]),
        probe_binary_version(&state.config.ffprobe_path, &["-version"]),
        probe_binary_version(&state.config.ytdlp_path, &["--version"]),
        probe_binary_version(&state.config.spotdl_path, &["--version"]),
        cloudflared_fut,
    );

    Ok(Json(SystemHealthResponse {
        status: if db_ok { "ok" } else { "degraded" },
        runtime: "rust-klangdeck",
        db_ok,
        udp_port: state.config.udp_port,
        vban_dest_port: state.config.vban_dest_port,
        route_groups: state.vban.get_routes().len(),
        binaries: SystemBinariesHealth {
            ffmpeg,
            ffprobe,
            yt_dlp,
            spotdl,
            cloudflared,
        },
    }))
}

#[derive(Serialize)]
struct RequestStatusCounts {
    total: i64,
    pending: i64,
    approved: i64,
    playing: i64,
    played: i64,
    rejected: i64,
}

#[derive(Serialize)]
struct UserCounts {
    total: i64,
    active: i64,
    guests: i64,
}

#[derive(Serialize, FromRow)]
struct TopSongRow {
    title: String,
    artist: String,
    count: i64,
}

#[derive(Serialize, FromRow)]
struct HourlyRequestRow {
    hour: String,
    count: i64,
}

#[derive(Serialize)]
struct AdminStatsResponse {
    requests: RequestStatusCounts,
    total_votes: i64,
    users: UserCounts,
    active_sessions: i64,
    top_songs: Vec<TopSongRow>,
    hourly_requests: Vec<HourlyRequestRow>,
}

#[derive(FromRow)]
struct HistoryCsvRow {
    id: i64,
    title: String,
    artist: String,
    source_type: String,
    status: String,
    duration_seconds: f64,
    votes: i64,
    dedication: String,
    created_at: String,
}

#[derive(FromRow)]
struct ActiveSessionQueryRow {
    id: i64,
    user_id: i64,
    username: String,
    role: String,
    ip_address: Option<String>,
    created_at: String,
    expires_at: String,
    token: String,
}

#[derive(Serialize)]
struct ActiveSessionSummary {
    id: i64,
    user_id: i64,
    username: String,
    role: String,
    ip_address: Option<String>,
    created_at: String,
    expires_at: String,
    is_current: bool,
}

#[derive(Deserialize, Default)]
struct RevokeOtherSessionsPayload {
    user_id: Option<i64>,
    scope: Option<String>,
}

/// Escape an RFC 4180 CSV cell and neutralize spreadsheet formula injection (`=`, `+`, `-`, `@`, `\t`, `\r`).
pub(crate) fn csv_escape_cell(raw: &str) -> String {
    let needs_formula_guard = raw
        .chars()
        .next()
        .is_some_and(|c| matches!(c, '=' | '+' | '-' | '@' | '\t' | '\r'))
        || raw
            .trim_start_matches(' ')
            .chars()
            .next()
            .is_some_and(|c| matches!(c, '=' | '+' | '-' | '@'));
    let safe = if needs_formula_guard {
        format!("'{raw}")
    } else {
        raw.to_string()
    };
    if safe.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", safe.replace('"', "\"\""))
    } else {
        safe
    }
}

async fn count_active_sessions(pool: &sqlx::SqlitePool) -> Result<i64, sqlx::Error> {
    let now = Utc::now().naive_utc();
    let rows: Vec<String> = sqlx::query_scalar("SELECT expires_at FROM sessions")
        .fetch_all(pool)
        .await?;
    Ok(rows
        .iter()
        .filter(|raw| parse_utc_timestamp(raw).is_some_and(|dt| dt > now))
        .count() as i64)
}

async fn get_admin_stats(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
) -> Result<Json<AdminStatsResponse>, ApiError> {
    state
        .require_permission(&headers, peer_ip_from_opt(connect_info), "view_dashboard")
        .await?;

    let status_rows: Vec<(String, i64)> =
        sqlx::query_as("SELECT status, COUNT(*) FROM music_requests GROUP BY status")
            .fetch_all(&state.db)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?;

    let mut pending = 0;
    let mut approved = 0;
    let mut playing = 0;
    let mut played = 0;
    let mut rejected = 0;
    for (status, count) in status_rows {
        match status.as_str() {
            "pending" => pending = count,
            "approved" => approved = count,
            "playing" => playing = count,
            "played" => played = count,
            "rejected" => rejected = count,
            _ => {}
        }
    }
    let total_requests = pending + approved + playing + played + rejected;

    let total_votes: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM request_votes")
        .fetch_one(&state.db)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;

    let (total_users, active_users, active_guests): (i64, i64, i64) = sqlx::query_as(
        "SELECT COUNT(*), \
                COALESCE(SUM(CASE WHEN is_active = 1 THEN 1 ELSE 0 END), 0), \
                COALESCE(SUM(CASE WHEN is_active = 1 AND role = 'guest' THEN 1 ELSE 0 END), 0) \
         FROM users",
    )
    .fetch_one(&state.db)
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;

    let active_sessions = count_active_sessions(&state.db)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;

    let top_songs: Vec<TopSongRow> = sqlx::query_as(
        "SELECT title, COALESCE(artist, '') AS artist, COUNT(*) AS count \
         FROM music_requests \
         GROUP BY LOWER(TRIM(title)), LOWER(TRIM(COALESCE(artist, ''))) \
         ORDER BY count DESC, MAX(id) DESC \
         LIMIT 10",
    )
    .fetch_all(&state.db)
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;

    let hourly_requests: Vec<HourlyRequestRow> = sqlx::query_as(
        "SELECT strftime('%Y-%m-%d %H:00', created_at) AS hour, COUNT(*) AS count \
         FROM music_requests \
         WHERE created_at >= datetime('now', '-24 hours') \
         GROUP BY hour \
         ORDER BY hour ASC",
    )
    .fetch_all(&state.db)
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;

    Ok(Json(AdminStatsResponse {
        requests: RequestStatusCounts {
            total: total_requests,
            pending,
            approved,
            playing,
            played,
            rejected,
        },
        total_votes,
        users: UserCounts {
            total: total_users,
            active: active_users,
            guests: active_guests,
        },
        active_sessions,
        top_songs,
        hourly_requests,
    }))
}

async fn export_history_csv(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    state
        .require_permission(&headers, peer_ip_from_opt(connect_info), "view_dashboard")
        .await?;

    let rows: Vec<HistoryCsvRow> = sqlx::query_as(
        "SELECT mr.id, mr.title, COALESCE(mr.artist, '') AS artist, mr.source_type, mr.status, \
                mr.duration_seconds, COALESCE(v.vote_count, 0) AS votes, \
                COALESCE(mr.dedication, '') AS dedication, mr.created_at \
         FROM music_requests mr \
         LEFT JOIN (SELECT request_id, COUNT(*) AS vote_count FROM request_votes GROUP BY request_id) v \
             ON v.request_id = mr.id \
         ORDER BY mr.id DESC \
         LIMIT 50000",
    )
    .fetch_all(&state.db)
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;

    let mut csv = String::from(
        "id,title,artist,source_type,status,duration_seconds,votes,dedication,created_at\r\n",
    );
    for row in rows {
        let dur = format!("{:.1}", row.duration_seconds.max(0.0));
        csv.push_str(&format!(
            "{},{},{},{},{},{},{},{},{}\r\n",
            row.id,
            csv_escape_cell(&row.title),
            csv_escape_cell(&row.artist),
            csv_escape_cell(&row.source_type),
            csv_escape_cell(&row.status),
            dur,
            row.votes,
            csv_escape_cell(&row.dedication),
            csv_escape_cell(&row.created_at),
        ));
    }

    let mut resp = csv.into_response();
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/csv; charset=utf-8"),
    );
    resp.headers_mut().insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_static("attachment; filename=\"klangdeck-history.csv\""),
    );
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    );
    Ok(resp)
}

async fn get_active_sessions(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
) -> Result<Json<Vec<ActiveSessionSummary>>, ApiError> {
    let caller = state
        .require_permission(&headers, peer_ip_from_opt(connect_info), "manage_users")
        .await?;

    let current_hash = if caller.is_api_key {
        None
    } else {
        extract_session_cookie(headers.get(header::COOKIE).and_then(|v| v.to_str().ok()))
            .map(|t| hash_session_token(&t))
    };

    let rows: Vec<ActiveSessionQueryRow> = sqlx::query_as(
        "SELECT s.id, s.user_id, u.username, u.role, s.ip_address, \
                s.created_at, s.expires_at, s.token \
         FROM sessions s \
         JOIN users u ON u.id = s.user_id \
         ORDER BY s.created_at DESC, s.id DESC",
    )
    .fetch_all(&state.db)
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;

    let now = Utc::now().naive_utc();
    let active: Vec<ActiveSessionSummary> = rows
        .into_iter()
        .filter(|row| parse_utc_timestamp(&row.expires_at).is_some_and(|dt| dt > now))
        .map(|row| ActiveSessionSummary {
            is_current: current_hash.as_deref() == Some(row.token.as_str()),
            id: row.id,
            user_id: row.user_id,
            username: row.username,
            role: row.role,
            ip_address: row.ip_address,
            created_at: row.created_at,
            expires_at: row.expires_at,
        })
        .collect();

    Ok(Json(active))
}

async fn revoke_session(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Path(session_id): Path<i64>,
) -> Result<Json<Value>, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let caller = state
        .require_permission(&headers, peer, "manage_users")
        .await?;

    let target: Option<(i64, String, String)> = sqlx::query_as(
        "SELECT s.user_id, u.username, u.role \
         FROM sessions s \
         JOIN users u ON u.id = s.user_id \
         WHERE s.id = ?",
    )
    .bind(session_id)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;

    let Some((target_user_id, target_username, target_role)) = target else {
        return Err(ApiError::not_found("Session not found"));
    };

    if role_level(&caller.role) < role_level(&target_role) {
        return Err(ApiError::forbidden(
            "Cannot revoke a session owned by a higher-privileged user",
        ));
    }

    sqlx::query("DELETE FROM sessions WHERE id = ?")
        .bind(session_id)
        .execute(&state.db)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;

    let ip = get_client_ip(peer, &headers);
    let _ = add_audit_log(
        &state.db,
        Some(caller.id),
        "revoke_session",
        Some(&format!(
            "Revoked session {session_id} for user '{target_username}' (id={target_user_id})"
        )),
        Some(&ip),
        Some("security"),
        Some("DELETE"),
        Some(&format!("/admin/api/sessions/{session_id}")),
        None,
    )
    .await;

    Ok(Json(json!({ "status": "ok", "revoked_id": session_id })))
}

async fn revoke_other_sessions(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    payload: Option<Json<RevokeOtherSessionsPayload>>,
) -> Result<Json<Value>, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let caller = state
        .require_permission(&headers, peer, "manage_users")
        .await?;

    let body = payload.map(|Json(p)| p).unwrap_or_default();
    let current_hash = if caller.is_api_key {
        String::new()
    } else {
        extract_session_cookie(headers.get(header::COOKIE).and_then(|v| v.to_str().ok()))
            .map(|t| hash_session_token(&t))
            .unwrap_or_default()
    };

    let (revoked, audit_detail) = if let Some(target_user_id) = body.user_id {
        let target: Option<(String, String)> =
            sqlx::query_as("SELECT username, role FROM users WHERE id = ?")
                .bind(target_user_id)
                .fetch_optional(&state.db)
                .await
                .map_err(|e| ApiError::internal(e.to_string()))?;
        let Some((target_username, target_role)) = target else {
            return Err(ApiError::not_found("User not found"));
        };
        if role_level(&caller.role) < role_level(&target_role) {
            return Err(ApiError::forbidden(
                "Cannot revoke sessions of a higher-privileged user",
            ));
        }
        let res = sqlx::query("DELETE FROM sessions WHERE user_id = ? AND token != ?")
            .bind(target_user_id)
            .bind(&current_hash)
            .execute(&state.db)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?;
        (
            res.rows_affected(),
            format!(
                "Revoked {} sessions for user '{target_username}' (id={target_user_id})",
                res.rows_affected()
            ),
        )
    } else if body.scope.as_deref() == Some("self") {
        if caller.is_api_key {
            return Err(ApiError::forbidden(
                "Self-session revocation requires an interactive browser session",
            ));
        }
        let res = sqlx::query("DELETE FROM sessions WHERE user_id = ? AND token != ?")
            .bind(caller.id)
            .bind(&current_hash)
            .execute(&state.db)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?;
        (
            res.rows_affected(),
            format!("Revoked {} other sessions for self", res.rows_affected()),
        )
    } else {
        let res = if role_level(&caller.role) >= role_level("super_admin") {
            sqlx::query("DELETE FROM sessions WHERE token != ?")
                .bind(&current_hash)
                .execute(&state.db)
                .await
                .map_err(|e| ApiError::internal(e.to_string()))?
        } else {
            sqlx::query(
                "DELETE FROM sessions WHERE token != ? \
                 AND user_id IN (SELECT id FROM users WHERE role != 'super_admin')",
            )
            .bind(&current_hash)
            .execute(&state.db)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?
        };
        (
            res.rows_affected(),
            format!("Revoked {} other active sessions", res.rows_affected()),
        )
    };

    let ip = get_client_ip(peer, &headers);
    let _ = add_audit_log(
        &state.db,
        Some(caller.id),
        "revoke_other_sessions",
        Some(&audit_detail),
        Some(&ip),
        Some("security"),
        Some("POST"),
        Some("/admin/api/sessions/revoke-others"),
        None,
    )
    .await;

    Ok(Json(json!({ "status": "ok", "revoked": revoked })))
}

async fn get_prometheus_metrics(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    state
        .require_permission(&headers, peer_ip_from_opt(connect_info), "view_dashboard")
        .await?;

    let db_ok: u8 = if sqlx::query_scalar::<_, i64>("SELECT 1")
        .fetch_one(&state.db)
        .await
        .is_ok()
    {
        1
    } else {
        0
    };

    let vban_routes_total: usize = state
        .vban
        .get_routes()
        .values()
        .map(Vec::len)
        .sum();
    let vban_packets_total: u64 = state
        .vban
        .get_route_stats()
        .values()
        .map(|s| s.packets_total)
        .sum();

    let player_status = state.player.get_status();
    let player_playing: u8 = if player_status.is_playing && !player_status.is_paused {
        1
    } else {
        0
    };
    let dj_live: u8 = if state.active_dj.lock().expect("dj lock poisoned").is_some() {
        1
    } else {
        0
    };

    let queue_approved: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM music_requests WHERE status = 'approved'")
            .fetch_one(&state.db)
            .await
            .unwrap_or(0);
    let queue_pending: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM music_requests WHERE status = 'pending'")
            .fetch_one(&state.db)
            .await
            .unwrap_or(0);
    let active_sessions: i64 = count_active_sessions(&state.db).await.unwrap_or(0);
    let listen_along_listeners = state.live_stream.listener_count();

    let body = format!(
        "# HELP klangdeck_db_ok Whether the SQLite database responded to a health probe (1=ok, 0=degraded).\n\
         # TYPE klangdeck_db_ok gauge\n\
         klangdeck_db_ok {db_ok}\n\
         # HELP klangdeck_vban_routes_total Total configured VBAN destination routes.\n\
         # TYPE klangdeck_vban_routes_total gauge\n\
         klangdeck_vban_routes_total {vban_routes_total}\n\
         # HELP klangdeck_vban_packets_total Total VBAN audio packets received by the routing engine.\n\
         # TYPE klangdeck_vban_packets_total counter\n\
         klangdeck_vban_packets_total {vban_packets_total}\n\
         # HELP klangdeck_player_playing Whether the music player is actively outputting audio (1=playing, 0=idle/paused).\n\
         # TYPE klangdeck_player_playing gauge\n\
         klangdeck_player_playing {player_playing}\n\
         # HELP klangdeck_dj_live Whether a live DJ microphone session is currently active (1=live, 0=idle).\n\
         # TYPE klangdeck_dj_live gauge\n\
         klangdeck_dj_live {dj_live}\n\
         # HELP klangdeck_queue_approved Number of approved music requests waiting in the queue.\n\
         # TYPE klangdeck_queue_approved gauge\n\
         klangdeck_queue_approved {queue_approved}\n\
         # HELP klangdeck_queue_pending Number of pending music requests awaiting moderation.\n\
         # TYPE klangdeck_queue_pending gauge\n\
         klangdeck_queue_pending {queue_pending}\n\
         # HELP klangdeck_active_sessions Number of non-expired user sessions.\n\
         # TYPE klangdeck_active_sessions gauge\n\
         klangdeck_active_sessions {active_sessions}\n\
         # HELP klangdeck_listen_along_listeners Number of active HTTP Listen-Along MP3 stream listeners.\n\
         # TYPE klangdeck_listen_along_listeners gauge\n\
         klangdeck_listen_along_listeners {listen_along_listeners}\n"
    );

    let mut resp = body.into_response();
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; version=0.0.4; charset=utf-8"),
    );
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    );
    Ok(resp)
}

#[derive(Deserialize)]
struct WebhookConfigPatch {
    discord_enabled: Option<bool>,
    discord_webhook_url: Option<String>,
    clear_discord_webhook: Option<bool>,
    telegram_enabled: Option<bool>,
    telegram_bot_token: Option<String>,
    clear_telegram_bot_token: Option<bool>,
    telegram_chat_id: Option<String>,
    notify_on_new_request: Option<bool>,
    notify_on_dj_live: Option<bool>,
    notify_on_skip: Option<bool>,
    notify_on_silence: Option<bool>,
}

async fn get_webhooks_config(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    state
        .require_permission(&headers, peer_ip_from_opt(connect_info), "view_dashboard")
        .await?;
    let cfg = load_webhook_config(&state.db).await;
    Ok(Json(json!(cfg.to_public())))
}

async fn update_webhooks_config(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Json(patch): Json<WebhookConfigPatch>,
) -> Result<Json<Value>, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let user = state
        .require_permission(&headers, peer, "manage_users")
        .await?;

    let mut cfg = load_webhook_config(&state.db).await;

    if let Some(enabled) = patch.discord_enabled {
        cfg.discord_enabled = enabled;
    }
    if patch.clear_discord_webhook.unwrap_or(false) {
        cfg.discord_webhook_url.clear();
    } else if let Some(ref raw_url) = patch.discord_webhook_url {
        let trimmed = raw_url.trim();
        if !trimmed.is_empty() {
            cfg.discord_webhook_url =
                validate_discord_webhook_url(trimmed).map_err(ApiError::bad_request)?;
        }
    }

    if let Some(enabled) = patch.telegram_enabled {
        cfg.telegram_enabled = enabled;
    }
    if patch.clear_telegram_bot_token.unwrap_or(false) {
        cfg.telegram_bot_token.clear();
    } else if let Some(ref raw_tok) = patch.telegram_bot_token {
        let trimmed = raw_tok.trim();
        if !trimmed.is_empty() {
            cfg.telegram_bot_token =
                validate_telegram_bot_token(trimmed).map_err(ApiError::bad_request)?;
        }
    }
    if let Some(ref raw_chat) = patch.telegram_chat_id {
        cfg.telegram_chat_id =
            validate_telegram_chat_id(raw_chat).map_err(ApiError::bad_request)?;
    }

    if let Some(v) = patch.notify_on_new_request {
        cfg.notify_on_new_request = v;
    }
    if let Some(v) = patch.notify_on_dj_live {
        cfg.notify_on_dj_live = v;
    }
    if let Some(v) = patch.notify_on_skip {
        cfg.notify_on_skip = v;
    }
    if let Some(v) = patch.notify_on_silence {
        cfg.notify_on_silence = v;
    }

    save_webhook_config(&state.db, &cfg)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;

    let ip = get_client_ip(peer, &headers);
    let detail = format!(
        "Updated webhook config (discord={}, telegram={})",
        cfg.discord_enabled, cfg.telegram_enabled
    );
    let _ = add_audit_log(
        &state.db,
        Some(user.id),
        "update_webhooks",
        Some(&detail),
        Some(&ip),
        Some("administration"),
        Some("PATCH"),
        Some("/admin/api/webhooks"),
        None,
    )
    .await;

    Ok(Json(json!(cfg.to_public())))
}

async fn test_webhooks(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let user = state
        .require_permission(&headers, peer, "manage_users")
        .await?;

    let cfg = load_webhook_config(&state.db).await;
    if !cfg.discord_enabled && !cfg.telegram_enabled {
        return Err(ApiError::bad_request(
            "Enable Discord or Telegram webhooks before sending a test.",
        ));
    }

    let report = deliver_webhook_notification(
        &cfg,
        &WebhookNotification::Test {
            triggered_by: user.username.clone(),
        },
    )
    .await;

    let ok_discord = report.discord.as_ref().map(|r| match r {
        Ok(status) => json!({"ok": true, "detail": status}),
        Err(err) => json!({"ok": false, "detail": err}),
    });
    let ok_telegram = report.telegram.as_ref().map(|r| match r {
        Ok(status) => json!({"ok": true, "detail": status}),
        Err(err) => json!({"ok": false, "detail": err}),
    });

    Ok(Json(json!({
        "status": "completed",
        "discord": ok_discord,
        "telegram": ok_telegram,
    })))
}

#[derive(Deserialize)]
struct TotpCodePayload {
    code: String,
}

async fn get_2fa_status(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let user = state
        .require_permission(&headers, peer_ip_from_opt(connect_info), "view_dashboard")
        .await?;
    if user.is_api_key {
        return Err(ApiError::forbidden(
            "TOTP 2FA must be managed from an interactive browser session",
        ));
    }

    let row: Option<(i64, Option<String>)> =
        sqlx::query_as("SELECT totp_enabled, totp_secret FROM users WHERE id = ?")
            .bind(user.id)
            .fetch_optional(&state.db)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?;

    let (enabled, has_pending) = match row {
        Some((en, sec)) => (en != 0, en == 0 && sec.as_deref().is_some_and(|s| !s.is_empty())),
        None => (false, false),
    };

    Ok(Json(json!({
        "enabled": enabled,
        "pending_setup": has_pending,
        "username": user.username,
    })))
}

async fn setup_2fa(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let user = state
        .require_permission(&headers, peer, "view_dashboard")
        .await?;
    if user.is_api_key {
        return Err(ApiError::forbidden(
            "TOTP 2FA must be managed from an interactive browser session",
        ));
    }

    let enabled: i64 = sqlx::query_scalar("SELECT totp_enabled FROM users WHERE id = ?")
        .bind(user.id)
        .fetch_one(&state.db)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    if enabled != 0 {
        return Err(ApiError::conflict(
            "2FA is already enabled on this account. Disable it first to rotate the secret.",
        ));
    }

    let secret = generate_totp_secret();
    let otpauth_uri = build_otpauth_uri("KlangDeck", &user.username, &secret);
    sqlx::query(
        "UPDATE users SET totp_secret = ?, totp_enabled = 0, totp_last_step = NULL WHERE id = ?",
    )
    .bind(&secret)
    .bind(user.id)
    .execute(&state.db)
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;

    Ok(Json(json!({
        "status": "pending_verification",
        "secret": secret,
        "otpauth_uri": otpauth_uri,
        "qr_url": "/admin/api/auth/2fa/qr.svg",
    })))
}

async fn get_2fa_qr_svg(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let user = state
        .require_permission(&headers, peer_ip_from_opt(connect_info), "view_dashboard")
        .await?;
    if user.is_api_key {
        return Err(ApiError::forbidden(
            "TOTP 2FA must be managed from an interactive browser session",
        ));
    }

    let row: Option<(i64, Option<String>)> =
        sqlx::query_as("SELECT totp_enabled, totp_secret FROM users WHERE id = ?")
            .bind(user.id)
            .fetch_optional(&state.db)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?;

    let Some((enabled, Some(secret))) = row.filter(|(_, s)| s.as_deref().is_some_and(|v| !v.is_empty())) else {
        return Err(ApiError::not_found("No pending 2FA setup found"));
    };
    if enabled != 0 {
        return Err(ApiError::conflict("2FA is already enabled"));
    }

    let uri = build_otpauth_uri("KlangDeck", &user.username, &secret);
    let svg = encode_qr_svg(&uri).map_err(ApiError::internal)?;
    let mut resp = svg.into_response();
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("image/svg+xml; charset=utf-8"),
    );
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    );
    Ok(resp)
}

async fn enable_2fa(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Json(payload): Json<TotpCodePayload>,
) -> Result<Json<Value>, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let user = state
        .require_permission(&headers, peer, "view_dashboard")
        .await?;
    if user.is_api_key {
        return Err(ApiError::forbidden(
            "TOTP 2FA must be managed from an interactive browser session",
        ));
    }

    let secret: Option<String> =
        sqlx::query_scalar("SELECT totp_secret FROM users WHERE id = ?")
            .bind(user.id)
            .fetch_optional(&state.db)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?
            .flatten();

    let Some(secret) = secret.filter(|s| !s.is_empty()) else {
        return Err(ApiError::bad_request(
            "Start 2FA setup before verifying a code",
        ));
    };

    let Some(step) = verify_totp_code(&secret, payload.code.trim(), None) else {
        return Err(ApiError::bad_request(
            "Invalid 6-digit authenticator code. Check your device clock and try again.",
        ));
    };

    sqlx::query("UPDATE users SET totp_enabled = 1, totp_last_step = ? WHERE id = ?")
        .bind(step)
        .bind(user.id)
        .execute(&state.db)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;

    let ip = get_client_ip(peer, &headers);
    let _ = add_audit_log(
        &state.db,
        Some(user.id),
        "enable_2fa",
        Some("Enabled TOTP 2FA on own account"),
        Some(&ip),
        Some("security"),
        Some("POST"),
        Some("/admin/api/auth/2fa/enable"),
        None,
    )
    .await;

    Ok(Json(json!({ "status": "enabled" })))
}

async fn disable_2fa(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Json(payload): Json<TotpCodePayload>,
) -> Result<Json<Value>, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let user = state
        .require_permission(&headers, peer, "view_dashboard")
        .await?;
    if user.is_api_key {
        return Err(ApiError::forbidden(
            "TOTP 2FA must be managed from an interactive browser session",
        ));
    }

    let row: Option<(i64, Option<String>, Option<i64>)> =
        sqlx::query_as("SELECT totp_enabled, totp_secret, totp_last_step FROM users WHERE id = ?")
            .bind(user.id)
            .fetch_optional(&state.db)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?;

    let Some((enabled, Some(secret), last_step)) = row else {
        return Err(ApiError::bad_request("2FA is not enabled on this account"));
    };
    if enabled == 0 {
        return Err(ApiError::bad_request("2FA is not enabled on this account"));
    }

    if verify_totp_code(&secret, payload.code.trim(), last_step).is_none() {
        return Err(ApiError::bad_request("Invalid 6-digit authenticator code"));
    }

    sqlx::query(
        "UPDATE users SET totp_enabled = 0, totp_secret = NULL, totp_last_step = NULL WHERE id = ?",
    )
    .bind(user.id)
    .execute(&state.db)
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;

    let ip = get_client_ip(peer, &headers);
    let _ = add_audit_log(
        &state.db,
        Some(user.id),
        "disable_2fa",
        Some("Disabled TOTP 2FA on own account"),
        Some(&ip),
        Some("security"),
        Some("POST"),
        Some("/admin/api/auth/2fa/disable"),
        None,
    )
    .await;

    Ok(Json(json!({ "status": "disabled" })))
}

async fn reset_user_2fa(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Path(target_user_id): Path<i64>,
) -> Result<Json<Value>, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let actor = state
        .require_permission(&headers, peer, "manage_users")
        .await?;

    let target: Option<(String, String)> =
        sqlx::query_as("SELECT username, role FROM users WHERE id = ?")
            .bind(target_user_id)
            .fetch_optional(&state.db)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?;

    let Some((target_username, target_role)) = target else {
        return Err(ApiError::not_found("User not found"));
    };
    if target_user_id == actor.id {
        return Err(ApiError::forbidden(
            "Use /admin/api/auth/2fa/disable with your authenticator code to disable your own 2FA",
        ));
    }
    if role_level(&target_role) >= role_level(&actor.role) {
        return Err(ApiError::forbidden(
            "Cannot reset 2FA for a user with equal or higher role",
        ));
    }

    sqlx::query(
        "UPDATE users SET totp_enabled = 0, totp_secret = NULL, totp_last_step = NULL WHERE id = ?",
    )
    .bind(target_user_id)
    .execute(&state.db)
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;

    let ip = get_client_ip(peer, &headers);
    let detail = format!("Reset TOTP 2FA for user '{target_username}' (id={target_user_id})");
    let _ = add_audit_log(
        &state.db,
        Some(actor.id),
        "reset_user_2fa",
        Some(&detail),
        Some(&ip),
        Some("security"),
        Some("POST"),
        Some("/admin/api/users/reset-2fa"),
        None,
    )
    .await;

    Ok(Json(json!({ "status": "reset", "user_id": target_user_id })))
}

#[derive(Deserialize)]
struct RuntimeSettingsPatch {
    session_timeout_minutes: Option<i64>,
    link_expiry_minutes: Option<i64>,
    max_requests_per_minute: Option<usize>,
    dj_stream_name: Option<String>,
    music_stream_name: Option<String>,
    loudness_normalize: Option<bool>,
    loudness_target_lufs: Option<f64>,
    crossfade_secs: Option<f32>,
    auto_duck_enabled: Option<bool>,
    auto_duck_db: Option<f32>,
    auto_duck_threshold_db: Option<f32>,
    dj_mix_into_music: Option<bool>,
}

#[derive(Deserialize)]
struct BackupRestorePayload {
    schema_version: u32,
    #[serde(default)]
    station_settings: std::collections::HashMap<String, String>,
    #[serde(default)]
    vban_routes: RouteMap,
}

fn apply_runtime_settings_live(state: &AppState, settings: &RuntimeSettings) {
    state.set_runtime_settings(settings.clone());
    state
        .rate_limiter
        .set_max_requests(settings.max_requests_per_minute);
    state
        .player
        .set_music_stream_name(&settings.music_stream_name);
    state.player.set_dj_stream_name(&settings.dj_stream_name);
    state
        .player
        .set_loudness_normalization(settings.loudness_normalize, settings.loudness_target_lufs);
    state.player.set_crossfade_secs(settings.crossfade_secs);
    state.player.mixer().set_config(MixerConfig {
        auto_duck_enabled: settings.auto_duck_enabled,
        auto_duck_db: settings.auto_duck_db,
        auto_duck_threshold_db: settings.auto_duck_threshold_db,
        dj_mix_into_music: settings.dj_mix_into_music,
        eq_enabled: settings.eq_enabled,
        eq_low_db: settings.eq_low_db,
        eq_mid_db: settings.eq_mid_db,
        eq_high_db: settings.eq_high_db,
        limiter_enabled: settings.limiter_enabled,
        limiter_ceiling_db: settings.limiter_ceiling_db,
    });
    state
        .player
        .set_silence_detection(crate::audio::player::SilenceDetectConfig {
            enabled: settings.silence_detect_enabled,
            threshold_db: settings.silence_threshold_db,
            timeout_secs: settings.silence_timeout_secs,
        });
}

async fn get_runtime_settings(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
) -> Result<Json<RuntimeSettings>, ApiError> {
    state
        .require_permission(&headers, peer_ip_from_opt(connect_info), "view_dashboard")
        .await?;
    let settings = load_runtime_settings(&state.db, &state.config).await;
    Ok(Json(settings))
}

async fn update_runtime_settings(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Json(patch): Json<RuntimeSettingsPatch>,
) -> Result<Json<RuntimeSettings>, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let user = state
        .require_permission(&headers, peer, "manage_users")
        .await?;

    let mut current = load_runtime_settings(&state.db, &state.config).await;
    if let Some(v) = patch.session_timeout_minutes {
        current.session_timeout_minutes = v;
    }
    if let Some(v) = patch.link_expiry_minutes {
        current.link_expiry_minutes = v;
    }
    if let Some(v) = patch.max_requests_per_minute {
        current.max_requests_per_minute = v;
    }
    if let Some(v) = patch.dj_stream_name {
        current.dj_stream_name = v;
    }
    if let Some(v) = patch.music_stream_name {
        current.music_stream_name = v;
    }
    if let Some(v) = patch.loudness_normalize {
        current.loudness_normalize = v;
    }
    if let Some(v) = patch.loudness_target_lufs {
        current.loudness_target_lufs = v;
    }
    if let Some(v) = patch.crossfade_secs {
        current.crossfade_secs = v;
    }
    if let Some(v) = patch.auto_duck_enabled {
        current.auto_duck_enabled = v;
    }
    if let Some(v) = patch.auto_duck_db {
        current.auto_duck_db = v;
    }
    if let Some(v) = patch.auto_duck_threshold_db {
        current.auto_duck_threshold_db = v;
    }
    if let Some(v) = patch.dj_mix_into_music {
        current.dj_mix_into_music = v;
    }

    let saved = save_runtime_settings(&state.db, &current)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    apply_runtime_settings_live(&state, &saved);

    let ip = get_client_ip(peer, &headers);
    let detail = format!(
        "Updated runtime settings (rate_limit={}/min, session={}m, link_expiry={}m)",
        saved.max_requests_per_minute, saved.session_timeout_minutes, saved.link_expiry_minutes
    );
    let _ = add_audit_log(
        &state.db,
        Some(user.id),
        "update_runtime_settings",
        Some(&detail),
        Some(&ip),
        Some("administration"),
        Some("PATCH"),
        Some("/admin/api/settings"),
        None,
    )
    .await;

    Ok(Json(saved))
}

fn validate_backup_ip(raw: &str) -> Result<String, String> {
    let parsed: std::net::IpAddr = raw
        .trim()
        .parse()
        .map_err(|_| format!("Invalid IP address in backup: '{raw}'"))?;
    if parsed.is_unspecified() || parsed.is_multicast() {
        return Err(format!("Disallowed IP address in backup: '{raw}'"));
    }
    if let std::net::IpAddr::V4(v4) = parsed {
        if v4.is_broadcast() {
            return Err(format!("Broadcast IP address disallowed in backup: '{raw}'"));
        }
    }
    Ok(parsed.to_string())
}

fn validate_backup_stream(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 16
        || trimmed.contains("::")
        || !trimmed.bytes().all(|b| b.is_ascii_graphic() || b == b' ')
    {
        return Err(format!("Invalid VBAN stream name in backup: '{raw}'"));
    }
    Ok(trimmed.to_string())
}

async fn export_backup_json(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let user = state
        .require_permission(&headers, peer, "manage_users")
        .await?;

    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT key, value FROM station_settings ORDER BY key ASC")
            .fetch_all(&state.db)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?;

    let mut settings_map = std::collections::HashMap::new();
    for (k, v) in rows {
        // Exclude secret webhook/Icecast credentials and internal one-time migration markers
        if k == "webhooks_config"
            || k == "icecast_config"
            || k == "vban_routes_migrated_from_json"
        {
            continue;
        }
        settings_map.insert(k, v);
    }

    let vban_routes = state.vban.get_routes();
    let library_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM media_library")
        .fetch_one(&state.db)
        .await
        .unwrap_or(0);
    let soundboard_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM soundboard_clips")
        .fetch_one(&state.db)
        .await
        .unwrap_or(0);

    let payload = json!({
        "schema_version": 1,
        "exported_at": Utc::now().to_rfc3339(),
        "station_settings": settings_map,
        "vban_routes": vban_routes,
        "inventory": {
            "media_library_tracks": library_count,
            "soundboard_clips": soundboard_count,
        }
    });

    let ip = get_client_ip(peer, &headers);
    let _ = add_audit_log(
        &state.db,
        Some(user.id),
        "export_backup",
        Some("Exported KlangDeck settings and VBAN routes backup JSON"),
        Some(&ip),
        Some("administration"),
        Some("GET"),
        Some("/admin/api/backup"),
        None,
    )
    .await;

    let pretty = serde_json::to_string_pretty(&payload)
        .map_err(|e| ApiError::internal(e.to_string()))?;
    let filename = format!(
        "attachment; filename=\"klangdeck-backup-{}.json\"",
        Utc::now().format("%Y%m%d-%H%M%S")
    );

    let mut resp = pretty.into_response();
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    if let Ok(cd) = HeaderValue::from_str(&filename) {
        resp.headers_mut().insert(header::CONTENT_DISPOSITION, cd);
    }
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    );
    Ok(resp)
}

async fn restore_backup_json(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Json(payload): Json<BackupRestorePayload>,
) -> Result<Json<Value>, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let user = state
        .require_permission(&headers, peer, "manage_users")
        .await?;

    if payload.schema_version != 1 {
        return Err(ApiError::bad_request(
            "Unsupported backup schema_version (expected 1)",
        ));
    }
    if payload.station_settings.len() > 200 || payload.vban_routes.len() > 200 {
        return Err(ApiError::bad_request("Backup payload exceeds size limits"));
    }

    // Validate all VBAN routes before mutating anything
    let mut validated_routes: RouteMap = std::collections::HashMap::new();
    let mut route_count = 0usize;
    for (route_key, dests) in payload.vban_routes {
        let Some((raw_src, raw_stream)) = route_key.rsplit_once("::") else {
            return Err(ApiError::bad_request(format!(
                "Invalid VBAN route key: '{route_key}'"
            )));
        };
        let src_ip = validate_backup_ip(raw_src).map_err(ApiError::bad_request)?;
        let stream_name = validate_backup_stream(raw_stream).map_err(ApiError::bad_request)?;
        let clean_key = format!("{src_ip}::{stream_name}");
        let mut clean_dests = Vec::with_capacity(dests.len());
        for mut d in dests {
            d.dest_ip = validate_backup_ip(&d.dest_ip).map_err(ApiError::bad_request)?;
            d.new_name = validate_backup_stream(&d.new_name).map_err(ApiError::bad_request)?;
            d.gain = if d.gain.is_finite() {
                d.gain.clamp(0.0, crate::vban_engine::MAX_ROUTE_GAIN)
            } else {
                1.0
            };
            clean_dests.push(d);
            route_count += 1;
        }
        if !clean_dests.is_empty() {
            validated_routes.insert(clean_key, clean_dests);
        }
    }

    // Validate & normalize allowed backup station_settings keys before mutating anything
    const ALLOWED_RESTORE_KEYS: &[&str] = &[
        "auto_approve",
        "auto_dj_enabled",
        "max_duration_secs",
        "duplicate_window_minutes",
        "artist_cooldown_minutes",
        "auto_dj_playlist_id",
        "blocked_keywords",
        "library_max_mb",
        "skip_vote_threshold",
        "rt_session_timeout_minutes",
        "rt_link_expiry_minutes",
        "rt_max_requests_per_minute",
        "rt_dj_stream_name",
        "rt_music_stream_name",
        "rt_loudness_normalize",
        "rt_loudness_target_lufs",
        "rt_crossfade_secs",
        "rt_auto_duck_enabled",
        "rt_auto_duck_db",
        "rt_auto_duck_threshold_db",
        "rt_dj_mix_into_music",
        "rt_eq_enabled",
        "rt_eq_low_db",
        "rt_eq_mid_db",
        "rt_eq_high_db",
        "rt_limiter_enabled",
        "rt_limiter_ceiling_db",
        "rt_silence_detect_enabled",
        "rt_silence_threshold_db",
        "rt_silence_timeout_secs",
        DISPLAY_SETTINGS_KEY,
    ];
    let mut validated_settings: Vec<(String, String)> = Vec::new();
    for (key, value) in payload.station_settings {
        if !ALLOWED_RESTORE_KEYS.contains(&key.as_str()) || value.len() > 8192 {
            continue;
        }
        let clean_value = match key.as_str() {
            "auto_approve"
            | "auto_dj_enabled"
            | "rt_loudness_normalize"
            | "rt_auto_duck_enabled"
            | "rt_dj_mix_into_music"
            | "rt_eq_enabled"
            | "rt_limiter_enabled"
            | "rt_silence_detect_enabled" => {
                if value == "1" || value.eq_ignore_ascii_case("true") {
                    "1".to_string()
                } else {
                    "0".to_string()
                }
            }
            "max_duration_secs" => value
                .trim()
                .parse::<i64>()
                .map_err(|_| ApiError::bad_request("Invalid max_duration_secs in backup"))?
                .clamp(0, 7200)
                .to_string(),
            "duplicate_window_minutes" => value
                .trim()
                .parse::<i64>()
                .map_err(|_| ApiError::bad_request("Invalid duplicate_window_minutes in backup"))?
                .clamp(0, 1440)
                .to_string(),
            "artist_cooldown_minutes" => value
                .trim()
                .parse::<i64>()
                .map_err(|_| ApiError::bad_request("Invalid artist_cooldown_minutes in backup"))?
                .clamp(0, 1440)
                .to_string(),
            "auto_dj_playlist_id" => {
                let trimmed = value.trim();
                if trimmed.is_empty() {
                    String::new()
                } else {
                    let parsed = trimmed
                        .parse::<i64>()
                        .map_err(|_| ApiError::bad_request("Invalid auto_dj_playlist_id in backup"))?;
                    if parsed > 0 {
                        parsed.to_string()
                    } else {
                        String::new()
                    }
                }
            }
            "library_max_mb" => value
                .trim()
                .parse::<i64>()
                .map_err(|_| ApiError::bad_request("Invalid library_max_mb in backup"))?
                .clamp(0, 102_400)
                .to_string(),
            "skip_vote_threshold" => value
                .trim()
                .parse::<i64>()
                .map_err(|_| ApiError::bad_request("Invalid skip_vote_threshold in backup"))?
                .clamp(0, 50)
                .to_string(),
            "blocked_keywords" => {
                let parsed: Vec<String> = serde_json::from_str(&value)
                    .map_err(|_| ApiError::bad_request("Invalid blocked_keywords JSON in backup"))?;
                let clean: Vec<String> = parsed
                    .into_iter()
                    .map(|k| k.trim().to_string())
                    .filter(|k| !k.is_empty())
                    .take(100)
                    .collect();
                serde_json::to_string(&clean).unwrap_or_else(|_| "[]".to_string())
            }
            "rt_session_timeout_minutes" => value
                .trim()
                .parse::<i64>()
                .map_err(|_| ApiError::bad_request("Invalid rt_session_timeout_minutes in backup"))?
                .clamp(5, 10_080)
                .to_string(),
            "rt_link_expiry_minutes" => value
                .trim()
                .parse::<i64>()
                .map_err(|_| ApiError::bad_request("Invalid rt_link_expiry_minutes in backup"))?
                .clamp(1, 43_200)
                .to_string(),
            "rt_max_requests_per_minute" => value
                .trim()
                .parse::<usize>()
                .map_err(|_| ApiError::bad_request("Invalid rt_max_requests_per_minute in backup"))?
                .clamp(10, 10_000)
                .to_string(),
            "rt_dj_stream_name" | "rt_music_stream_name" => {
                validate_backup_stream(&value).map_err(ApiError::bad_request)?
            }
            "rt_loudness_target_lufs" => {
                let f = value
                    .trim()
                    .parse::<f64>()
                    .ok()
                    .filter(|v| v.is_finite())
                    .ok_or_else(|| ApiError::bad_request("Invalid rt_loudness_target_lufs in backup"))?;
                format!("{:.2}", f.clamp(-30.0, -5.0))
            }
            "rt_crossfade_secs" => {
                let f = value
                    .trim()
                    .parse::<f32>()
                    .ok()
                    .filter(|v| v.is_finite())
                    .ok_or_else(|| ApiError::bad_request("Invalid rt_crossfade_secs in backup"))?;
                format!("{:.2}", f.clamp(0.0, 10.0))
            }
            "rt_auto_duck_db" => {
                let f = value
                    .trim()
                    .parse::<f32>()
                    .ok()
                    .filter(|v| v.is_finite())
                    .ok_or_else(|| ApiError::bad_request("Invalid rt_auto_duck_db in backup"))?;
                format!("{:.2}", f.clamp(-30.0, 0.0))
            }
            "rt_auto_duck_threshold_db" => {
                let f = value
                    .trim()
                    .parse::<f32>()
                    .ok()
                    .filter(|v| v.is_finite())
                    .ok_or_else(|| ApiError::bad_request("Invalid rt_auto_duck_threshold_db in backup"))?;
                format!("{:.2}", f.clamp(-60.0, -6.0))
            }
            "rt_eq_low_db" | "rt_eq_mid_db" | "rt_eq_high_db" => {
                let f = value
                    .trim()
                    .parse::<f32>()
                    .ok()
                    .filter(|v| v.is_finite())
                    .ok_or_else(|| ApiError::bad_request(format!("Invalid {key} in backup")))?;
                format!("{:.2}", f.clamp(-12.0, 12.0))
            }
            "rt_limiter_ceiling_db" => {
                let f = value
                    .trim()
                    .parse::<f32>()
                    .ok()
                    .filter(|v| v.is_finite())
                    .ok_or_else(|| ApiError::bad_request("Invalid rt_limiter_ceiling_db in backup"))?;
                format!("{:.2}", f.clamp(-6.0, -0.1))
            }
            "rt_silence_threshold_db" => {
                let f = value
                    .trim()
                    .parse::<f32>()
                    .ok()
                    .filter(|v| v.is_finite())
                    .ok_or_else(|| ApiError::bad_request("Invalid rt_silence_threshold_db in backup"))?;
                format!("{:.2}", f.clamp(-70.0, -30.0))
            }
            "rt_silence_timeout_secs" => value
                .trim()
                .parse::<u32>()
                .map_err(|_| ApiError::bad_request("Invalid rt_silence_timeout_secs in backup"))?
                .clamp(5, 120)
                .to_string(),
            DISPLAY_SETTINGS_KEY => {
                let parsed: DisplayConfig = serde_json::from_str(&value)
                    .map_err(|_| ApiError::bad_request("Invalid display_config JSON in backup"))?;
                parsed
                    .validate()
                    .map_err(|e| ApiError::bad_request(format!("Invalid display_config in backup: {e}")))?;
                serde_json::to_string(&parsed.normalized())
                    .map_err(|e| ApiError::internal(e.to_string()))?
            }
            _ => continue,
        };
        validated_settings.push((key, clean_value));
    }

    // Restore station_settings AND VBAN audio_channels atomically in one transaction
    let restored_settings = validated_settings.len();
    let mut tx = state
        .db
        .begin()
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;

    // Prune stale non-protected settings absent from the restored snapshot
    sqlx::query(
        "DELETE FROM station_settings WHERE key NOT IN ('webhooks_config', 'icecast_config', 'vban_routes_migrated_from_json')",
    )
    .execute(&mut *tx)
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;

    for (key, value) in &validated_settings {
        sqlx::query(
            "INSERT INTO station_settings (key, value, updated_at) VALUES (?, ?, datetime('now')) \
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = datetime('now')",
        )
        .bind(key)
        .bind(value)
        .execute(&mut *tx)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    }

    crate::vban_engine::VbanEngine::replace_all_routes_in_tx(
        &mut tx,
        &validated_routes,
        Some(user.id),
    )
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;

    tx.commit()
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;

    state
        .vban
        .sync_after_external_tx(validated_routes)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;

    let refreshed = load_runtime_settings(&state.db, &state.config).await;
    apply_runtime_settings_live(&state, &refreshed);
    let restored_rules = load_station_rules(&state.db).await;
    if restored_rules.library_max_mb > 0 {
        let _ = enforce_library_disk_quota(&state.db, restored_rules.library_max_mb).await;
    }
    state.emit_event(AppEvent::RoutesUpdated);
    state.emit_event(AppEvent::DisplayUpdated);

    let ip = get_client_ip(peer, &headers);
    let detail = format!(
        "Restored backup ({restored_settings} settings, {route_count} VBAN routes)"
    );
    let _ = add_audit_log(
        &state.db,
        Some(user.id),
        "restore_backup",
        Some(&detail),
        Some(&ip),
        Some("administration"),
        Some("POST"),
        Some("/admin/api/backup/restore"),
        None,
    )
    .await;

    Ok(Json(json!({
        "status": "restored",
        "settings_restored": restored_settings,
        "routes_restored": route_count,
    })))
}

#[derive(Deserialize)]
struct IcecastSettingsPatch {
    enabled: Option<bool>,
    host: Option<String>,
    port: Option<u16>,
    mount: Option<String>,
    username: Option<String>,
    password: Option<String>,
    clear_password: Option<bool>,
    format: Option<String>,
    bitrate_kbps: Option<u16>,
    stream_name: Option<String>,
    stream_description: Option<String>,
    stream_genre: Option<String>,
    public: Option<bool>,
}

async fn get_icecast_settings(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    state
        .require_permission(&headers, peer_ip_from_opt(connect_info), "view_dashboard")
        .await?;
    let cfg = load_icecast_config(&state.db).await;
    Ok(Json(json!({
        "config": cfg.to_public(),
        "status": state.icecast.status(),
    })))
}

async fn update_icecast_settings(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Json(patch): Json<IcecastSettingsPatch>,
) -> Result<Json<Value>, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let user = state
        .require_permission(&headers, peer, "manage_users")
        .await?;

    let mut cfg = load_icecast_config(&state.db).await;
    if let Some(v) = patch.enabled {
        cfg.enabled = v;
    }
    if let Some(v) = patch.host {
        cfg.host = v;
    }
    if let Some(v) = patch.port {
        cfg.port = v;
    }
    if let Some(v) = patch.mount {
        cfg.mount = v;
    }
    if let Some(v) = patch.username {
        cfg.username = v;
    }
    if patch.clear_password.unwrap_or(false) {
        cfg.password.clear();
    } else if let Some(pw) = patch.password {
        if !pw.is_empty() {
            cfg.password = pw;
        }
    }
    if let Some(v) = patch.format {
        cfg.format = v;
    }
    if let Some(v) = patch.bitrate_kbps {
        cfg.bitrate_kbps = v;
    }
    if let Some(v) = patch.stream_name {
        cfg.stream_name = v;
    }
    if let Some(v) = patch.stream_description {
        cfg.stream_description = v;
    }
    if let Some(v) = patch.stream_genre {
        cfg.stream_genre = v;
    }
    if let Some(v) = patch.public {
        cfg.public = v;
    }

    let validated = cfg
        .validate_and_normalize()
        .map_err(ApiError::bad_request)?;
    save_icecast_config(&state.db, &validated)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    state.icecast.apply_config(validated.clone());

    let ip = get_client_ip(peer, &headers);
    let detail = format!(
        "Updated Icecast relay (enabled={}, host={}, port={}, mount={}, format={} {}k)",
        validated.enabled,
        validated.host,
        validated.port,
        validated.mount,
        validated.format,
        validated.bitrate_kbps
    );
    let _ = add_audit_log(
        &state.db,
        Some(user.id),
        "update_icecast_settings",
        Some(&detail),
        Some(&ip),
        Some("administration"),
        Some("PATCH"),
        Some("/admin/api/icecast"),
        None,
    )
    .await;

    Ok(Json(json!({
        "config": validated.to_public(),
        "status": state.icecast.status(),
    })))
}

async fn reconnect_icecast_relay(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let user = state
        .require_permission(&headers, peer, "manage_users")
        .await?;

    state.icecast.reconnect().map_err(ApiError::bad_request)?;
    let ip = get_client_ip(peer, &headers);
    let _ = add_audit_log(
        &state.db,
        Some(user.id),
        "reconnect_icecast_relay",
        Some("Triggered Icecast relay reconnect"),
        Some(&ip),
        Some("administration"),
        Some("POST"),
        Some("/admin/api/icecast/reconnect"),
        None,
    )
    .await;

    Ok(Json(json!({
        "status": "reconnecting",
        "relay": state.icecast.status(),
    })))
}

async fn update_ytdlp_binary(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let user = state
        .require_permission(&headers, peer, "manage_users")
        .await?;

    let bin = state.config.ytdlp_path.clone();
    let mut cmd = tokio::process::Command::new(&bin);
    cmd.arg("-U")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let output = tokio::time::timeout(Duration::from_secs(90), cmd.output())
        .await
        .map_err(|_| ApiError::bad_gateway("yt-dlp self-update timed out after 90s"))?
        .map_err(|e| ApiError::bad_gateway(format!("Failed to execute yt-dlp -U: {e}")))?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let combined: String = format!("{stdout}\n{stderr}")
        .trim()
        .chars()
        .take(2048)
        .collect();
    let ok = output.status.success();
    let code = output.status.code().unwrap_or(-1);

    let ip = get_client_ip(peer, &headers);
    let detail = format!("Ran yt-dlp -U (success={ok}, exit_code={code})");
    let _ = add_audit_log(
        &state.db,
        Some(user.id),
        "update_ytdlp",
        Some(&detail),
        Some(&ip),
        Some("administration"),
        Some("POST"),
        Some("/admin/api/system/update-ytdlp"),
        None,
    )
    .await;

    Ok(Json(json!({
        "status": if ok { "success" } else { "failed" },
        "exit_code": code,
        "output": combined,
    })))
}

#[derive(Deserialize)]
struct CreateApiKeyPayload {
    name: String,
    role: Option<String>,
    expires_days: Option<i64>,
}

async fn admin_list_api_keys(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    state
        .require_permission(&headers, peer_ip_from_opt(connect_info), "manage_users")
        .await?;
    let keys = list_api_keys(&state.db)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(Json(json!(keys)))
}

async fn admin_create_api_key(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Json(payload): Json<CreateApiKeyPayload>,
) -> Result<Json<Value>, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let actor = state
        .require_permission(&headers, peer, "manage_users")
        .await?;

    let name: String = payload
        .name
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(64)
        .collect();
    if name.is_empty() {
        return Err(ApiError::bad_request("API key name is required"));
    }

    let role = payload
        .role
        .as_deref()
        .unwrap_or("moderator")
        .trim()
        .to_ascii_lowercase();
    if !validate_api_key_role(&role) {
        return Err(ApiError::bad_request(
            "API key role must be one of: admin, moderator, user, guest",
        ));
    }
    if role_level(&role) > role_level(&actor.role) {
        return Err(ApiError::forbidden(
            "Cannot create an API key with higher privileges than your own role",
        ));
    }

    let expires_days = match payload.expires_days {
        Some(d) if d <= 0 => None,
        Some(d) => Some(d.clamp(1, 3650)),
        None => None,
    };

    let (summary, plaintext) = create_api_key(&state.db, &name, &role, actor.id, expires_days)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;

    let ip = get_client_ip(peer, &headers);
    let detail = format!(
        "Created API key '{}' (id={}, prefix={}, role={})",
        summary.name, summary.id, summary.key_prefix, summary.role
    );
    let _ = add_audit_log(
        &state.db,
        Some(actor.id),
        "create_api_key",
        Some(&detail),
        Some(&ip),
        Some("security"),
        Some("POST"),
        Some("/admin/api/api-keys"),
        None,
    )
    .await;

    Ok(Json(json!({
        "key": summary,
        "plaintext_key": plaintext,
    })))
}

async fn admin_revoke_api_key(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Path(key_id): Path<i64>,
) -> Result<Json<Value>, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let actor = state
        .require_permission(&headers, peer, "manage_users")
        .await?;

    let revoked = revoke_api_key(&state.db, key_id)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    if !revoked {
        return Err(ApiError::not_found("Active API key not found"));
    }

    let ip = get_client_ip(peer, &headers);
    let detail = format!("Revoked API key id={key_id}");
    let _ = add_audit_log(
        &state.db,
        Some(actor.id),
        "revoke_api_key",
        Some(&detail),
        Some(&ip),
        Some("security"),
        Some("DELETE"),
        Some("/admin/api/api-keys"),
        None,
    )
    .await;

    Ok(Json(json!({ "status": "revoked", "id": key_id })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    use crate::audio::player::AudioPlayer;
    use crate::config::AppConfig;
    use crate::database::db::connect_in_memory;
    use crate::database::models::{init_db, seed_super_admin};
    use crate::security::tokens::generate_session_token;
    use crate::vban_engine::VbanEngine;
    use crate::web::app::create_application;

    async fn build_admin_test_app() -> (Router, sqlx::SqlitePool, String, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = AppConfig::load();
        cfg.static_dir = dir.path().join("static");
        cfg.templates_dir = dir.path().join("templates");
        let _ = std::fs::create_dir_all(&cfg.static_dir);
        let _ = std::fs::create_dir_all(&cfg.templates_dir);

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
        (create_application(state), pool, token, dir)
    }

    #[tokio::test]
    async fn admin_users_and_audit_log_support_pagination_and_total_count() {
        let (app, pool, token, _dir) = build_admin_test_app().await;

        for idx in 1..=4 {
            sqlx::query(
                "INSERT INTO users (username, password_hash, role) VALUES (?, 'hash', 'user')",
            )
            .bind(format!("member_{idx}"))
            .execute(&pool)
            .await
            .unwrap();

            add_audit_log(
                &pool,
                None,
                &format!("server_event_{idx}"),
                Some("detail"),
                Some("127.0.0.1"),
                Some("system"),
                None,
                None,
                None,
            )
            .await
            .unwrap();
        }

        // Users pagination: total = 5 (admin + 4 members)
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/admin/api/users?limit=2&offset=1")
                    .header(header::COOKIE, format!("session_token={token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(res.headers().get("x-total-count").unwrap(), "5");
        let body = axum::body::to_bytes(res.into_body(), 16 * 1024)
            .await
            .unwrap();
        let users: Vec<Value> = serde_json::from_slice(&body).unwrap();
        assert_eq!(users.len(), 2);
        assert_eq!(users[0]["username"], "member_3");
        assert_eq!(users[1]["username"], "member_2");

        // Audit log pagination: total = 4 system entries
        let res_audit = app
            .oneshot(
                Request::builder()
                    .uri("/admin/api/audit-log?category=system&limit=2&offset=2")
                    .header(header::COOKIE, format!("session_token={token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res_audit.status(), StatusCode::OK);
        assert_eq!(res_audit.headers().get("x-total-count").unwrap(), "4");
        let body = axum::body::to_bytes(res_audit.into_body(), 16 * 1024)
            .await
            .unwrap();
        let audits: Vec<Value> = serde_json::from_slice(&body).unwrap();
        assert_eq!(audits.len(), 2);
        assert_eq!(audits[0]["action"], "server_event_2");
        assert_eq!(audits[1]["action"], "server_event_1");
    }

    #[tokio::test]
    async fn system_health_requires_dashboard_permission_and_reports_binaries() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = AppConfig::load();
        cfg.static_dir = dir.path().join("static");
        cfg.templates_dir = dir.path().join("templates");
        cfg.udp_port = 6981;
        cfg.vban_dest_port = 6980;
        // Point external binaries at nonexistent sentinel paths so the test is fast and deterministic
        cfg.ffmpeg_path = "__nonexistent_ffmpeg_bin__".to_string();
        cfg.ffprobe_path = "__nonexistent_ffprobe_bin__".to_string();
        cfg.ytdlp_path = "__nonexistent_ytdlp_bin__".to_string();
        cfg.spotdl_path = "__nonexistent_spotdl_bin__".to_string();

        let pool = connect_in_memory().await.unwrap();
        init_db(&pool).await.unwrap();
        seed_super_admin(&pool, "admin", "hash").await.unwrap();
        let admin_id: i64 = sqlx::query_scalar("SELECT id FROM users WHERE username = 'admin'")
            .fetch_one(&pool)
            .await
            .unwrap();
        let guest_id: i64 = sqlx::query_scalar(
            "INSERT INTO users (username, password_hash, role, is_active) VALUES ('health_guest', '', 'guest', 1) RETURNING id",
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

        let vban = Arc::new(VbanEngine::new(dir.path().join("vban_config.json")));
        let player = AudioPlayer::new(
            Arc::clone(&vban),
            cfg.ffmpeg_path.clone(),
            cfg.ffprobe_path.clone(),
            cfg.ytdlp_path.clone(),
            cfg.vban_dest_port,
            vec![],
        );
        let state = Arc::new(AppState::new(cfg, pool, vban, player));
        let app = create_application(state);

        // Unauthenticated -> 401
        let unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/admin/api/system/health")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        // Guest -> 403
        let forbidden = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/admin/api/system/health")
                    .header(header::COOKIE, format!("session_token={guest_token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);

        // Admin -> 200 with full structured payload
        let ok = app
            .oneshot(
                Request::builder()
                    .uri("/admin/api/system/health")
                    .header(header::COOKIE, format!("session_token={admin_token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok.status(), StatusCode::OK);
        let body = axum::body::to_bytes(ok.into_body(), 16 * 1024).await.unwrap();
        let json: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["status"], "ok");
        assert_eq!(json["db_ok"], true);
        assert_eq!(json["udp_port"], 6981);
        assert_eq!(json["vban_dest_port"], 6980);
        assert_eq!(json["binaries"]["ffmpeg"]["available"], false);
        assert_eq!(json["binaries"]["ffmpeg"]["error"], "not found");
        assert_eq!(json["binaries"]["ffprobe"]["available"], false);
        assert_eq!(json["binaries"]["yt_dlp"]["available"], false);
        assert_eq!(json["binaries"]["spotdl"]["available"], false);
        assert!(json["binaries"]["cloudflared"]["available"].is_boolean());
    }

    #[test]
    fn csv_escape_cell_neutralizes_formulas_and_quotes_special_chars() {
        assert_eq!(csv_escape_cell("Normal Song"), "Normal Song");
        assert_eq!(csv_escape_cell("Hello, \"World\""), "\"Hello, \"\"World\"\"\"");
        assert_eq!(csv_escape_cell("=CMD|' /C calc'!A0"), "'=CMD|' /C calc'!A0");
        assert_eq!(csv_escape_cell("+1+1"), "'+1+1");
        assert_eq!(csv_escape_cell("-2+3"), "'-2+3");
        assert_eq!(csv_escape_cell("@SUM(A1:A2)"), "'@SUM(A1:A2)");
        assert_eq!(csv_escape_cell("  =HYPERLINK(\"x\")"), "\"'  =HYPERLINK(\"\"x\"\")\"");
        assert_eq!(csv_escape_cell("\t=1+1"), "'\t=1+1");
        assert_eq!(csv_escape_cell("Line1\nLine2"), "\"Line1\nLine2\"");
    }

    #[tokio::test]
    async fn admin_stats_csv_export_and_prometheus_metrics_enforce_rbac_and_accuracy() {
        let (app, pool, admin_token, dir) = build_admin_test_app().await;
        std::fs::copy(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("templates/admin_login.html"),
            dir.path().join("templates/admin_login.html"),
        )
        .unwrap();

        let guest_id: i64 = sqlx::query_scalar(
            "INSERT INTO users (username, password_hash, role, is_active) VALUES ('stats_guest', '', 'guest', 1) RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let guest_token = generate_session_token(&pool, guest_id, "127.0.0.1", 30)
            .await
            .unwrap();

        let req1_id: i64 = sqlx::query_scalar(
            "INSERT INTO music_requests (user_id, title, artist, status, duration_seconds, source_type, dedication) \
             VALUES (?, 'Sandstorm', 'Darude', 'approved', 225.0, 'text_request', 'For everyone!') RETURNING id",
        )
        .bind(guest_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO music_requests (user_id, title, artist, status, duration_seconds, source_type, dedication) \
             VALUES (?, 'Sandstorm', 'Darude', 'played', 225.0, 'text_request', '')",
        )
        .bind(guest_id)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO music_requests (user_id, title, artist, status, duration_seconds, source_type, dedication) \
             VALUES (?, '=CMD|calc', 'Bad, \"Actor\"', 'pending', 180.0, 'upload', '+SUM(A1:A9)')",
        )
        .bind(guest_id)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO request_votes (request_id, user_id) VALUES (?, ?)")
            .bind(req1_id)
            .bind(guest_id)
            .execute(&pool)
            .await
            .unwrap();

        // Guest cannot access stats, CSV export, or metrics
        for uri in ["/admin/api/stats", "/admin/api/history.csv", "/metrics"] {
            let res = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .header(header::COOKIE, format!("session_token={guest_token}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::FORBIDDEN, "expected 403 for {uri}");
        }

        // Admin stats
        let stats_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/admin/api/stats")
                    .header(header::COOKIE, format!("session_token={admin_token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(stats_res.status(), StatusCode::OK);
        let stats: Value = serde_json::from_slice(
            &axum::body::to_bytes(stats_res.into_body(), 32 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(stats["requests"]["total"], 3);
        assert_eq!(stats["requests"]["approved"], 1);
        assert_eq!(stats["requests"]["played"], 1);
        assert_eq!(stats["requests"]["pending"], 1);
        assert_eq!(stats["total_votes"], 1);
        assert_eq!(stats["users"]["total"], 2);
        assert_eq!(stats["users"]["guests"], 1);
        assert_eq!(stats["active_sessions"], 2);
        assert_eq!(stats["top_songs"][0]["title"], "Sandstorm");
        assert_eq!(stats["top_songs"][0]["count"], 2);
        assert!(!stats["hourly_requests"].as_array().unwrap().is_empty());

        // CSV export with formula neutralization and quoting
        let csv_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/admin/api/history.csv")
                    .header(header::COOKIE, format!("session_token={admin_token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(csv_res.status(), StatusCode::OK);
        assert_eq!(
            csv_res.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/csv; charset=utf-8"
        );
        assert!(csv_res
            .headers()
            .get(header::CONTENT_DISPOSITION)
            .unwrap()
            .to_str()
            .unwrap()
            .contains("klangdeck-history.csv"));
        let csv_text = String::from_utf8(
            axum::body::to_bytes(csv_res.into_body(), 64 * 1024)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(csv_text.starts_with(
            "id,title,artist,source_type,status,duration_seconds,votes,dedication,created_at\r\n"
        ));
        assert!(csv_text.contains("'=CMD|calc,\"Bad, \"\"Actor\"\"\",upload,pending,180.0,0,'+SUM(A1:A9),"));
        assert!(csv_text.contains("Sandstorm,Darude,text_request,approved,225.0,1,For everyone!,"));

        // Prometheus /metrics
        let metrics_res = app
            .oneshot(
                Request::builder()
                    .uri("/metrics")
                    .header(header::COOKIE, format!("session_token={admin_token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(metrics_res.status(), StatusCode::OK);
        assert_eq!(
            metrics_res.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/plain; version=0.0.4; charset=utf-8"
        );
        let metrics_text = String::from_utf8(
            axum::body::to_bytes(metrics_res.into_body(), 32 * 1024)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(metrics_text.contains("klangdeck_db_ok 1\n"));
        assert!(metrics_text.contains("klangdeck_queue_approved 1\n"));
        assert!(metrics_text.contains("klangdeck_queue_pending 1\n"));
        assert!(metrics_text.contains("klangdeck_active_sessions 2\n"));
        assert!(metrics_text.contains("klangdeck_player_playing 0\n"));
        assert!(metrics_text.contains("klangdeck_dj_live 0\n"));
    }

    #[tokio::test]
    async fn session_management_lists_revokes_and_enforces_hierarchy() {
        let (app, pool, super_token, _dir) = build_admin_test_app().await;

        let admin_id: i64 = sqlx::query_scalar(
            "INSERT INTO users (username, password_hash, role, is_active) VALUES ('sub_admin', 'hash', 'admin', 1) RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let guest_id: i64 = sqlx::query_scalar(
            "INSERT INTO users (username, password_hash, role, is_active) VALUES ('sess_guest', '', 'guest', 1) RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap();

        let admin_tok_1 = generate_session_token(&pool, admin_id, "10.0.0.1", 30)
            .await
            .unwrap();
        let admin_tok_2 = generate_session_token(&pool, admin_id, "10.0.0.2", 30)
            .await
            .unwrap();
        let guest_tok = generate_session_token(&pool, guest_id, "10.0.0.3", 30)
            .await
            .unwrap();
        // Insert an expired session that should be filtered out of GET /admin/api/sessions
        sqlx::query(
            "INSERT INTO sessions (user_id, token, ip_address, expires_at) VALUES (?, 'expired_hash_val', '10.0.0.9', '2020-01-01T00:00:00.000000')",
        )
        .bind(guest_id)
        .execute(&pool)
        .await
        .unwrap();

        let list_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/admin/api/sessions")
                    .header(header::COOKIE, format!("session_token={admin_tok_1}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(list_res.status(), StatusCode::OK);
        let sessions: Vec<Value> = serde_json::from_slice(
            &axum::body::to_bytes(list_res.into_body(), 32 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(sessions.len(), 4);
        assert!(sessions.iter().all(|s| s.get("token").is_none()));
        assert_eq!(
            sessions
                .iter()
                .filter(|s| s["is_current"] == true)
                .count(),
            1
        );

        let super_sid = sessions
            .iter()
            .find(|s| s["role"] == "super_admin")
            .unwrap()["id"]
            .as_i64()
            .unwrap();
        let guest_sid = sessions
            .iter()
            .find(|s| s["role"] == "guest")
            .unwrap()["id"]
            .as_i64()
            .unwrap();

        // Admin cannot revoke super_admin's session
        let forbid = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri(format!("/admin/api/sessions/{super_sid}"))
                    .header(header::HOST, "localhost")
                    .header(header::ORIGIN, "http://localhost")
                    .header(header::COOKIE, format!("session_token={admin_tok_1}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(forbid.status(), StatusCode::FORBIDDEN);

        // Admin CAN revoke guest's session
        let del_guest = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri(format!("/admin/api/sessions/{guest_sid}"))
                    .header(header::HOST, "localhost")
                    .header(header::ORIGIN, "http://localhost")
                    .header(header::COOKIE, format!("session_token={admin_tok_1}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(del_guest.status(), StatusCode::OK);

        // Revoked guest token is now rejected
        let guest_after = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/requests/mine")
                    .header(header::COOKIE, format!("session_token={guest_tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(guest_after.status(), StatusCode::UNAUTHORIZED);

        // Admin revokes other sessions (clears admin_tok_2 + expired guest row, preserves admin_tok_1 AND super_token)
        let revoke_others = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/admin/api/sessions/revoke-others")
                    .header(header::HOST, "localhost")
                    .header(header::ORIGIN, "http://localhost")
                    .header(header::COOKIE, format!("session_token={admin_tok_1}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(revoke_others.status(), StatusCode::OK);
        let rev_body: Value = serde_json::from_slice(
            &axum::body::to_bytes(revoke_others.into_body(), 16 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(rev_body["revoked"], 2);

        // admin_tok_2 is now invalid while admin_tok_1 remains valid
        let tok2_check = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/admin/api/sessions")
                    .header(header::COOKIE, format!("session_token={admin_tok_2}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(tok2_check.status(), StatusCode::UNAUTHORIZED);

        let tok1_still_ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/admin/api/sessions")
                    .header(header::COOKIE, format!("session_token={admin_tok_1}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(tok1_still_ok.status(), StatusCode::OK);

        // Super admin revokes all sessions of sub_admin via user_id
        let revoke_target = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/admin/api/sessions/revoke-others")
                    .header(header::HOST, "localhost")
                    .header(header::ORIGIN, "http://localhost")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, format!("session_token={super_token}"))
                    .body(Body::from(json!({ "user_id": admin_id }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(revoke_target.status(), StatusCode::OK);

        let tok1_check = app
            .oneshot(
                Request::builder()
                    .uri("/admin/api/sessions")
                    .header(header::COOKIE, format!("session_token={admin_tok_1}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(tok1_check.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn webhooks_admin_api_validates_urls_masks_secrets_and_enforces_rbac() {
        let (app, pool, admin_token, dir) = build_admin_test_app().await;
        std::fs::copy(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("templates/admin_login.html"),
            dir.path().join("templates/admin_login.html"),
        )
        .unwrap();

        let guest_id: i64 = sqlx::query(
            "INSERT INTO users (username, password_hash, role, is_active) VALUES ('guest_wh', '', 'guest', 1)",
        )
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();
        let guest_tok = generate_session_token(&pool, guest_id, "unknown", 30)
            .await
            .unwrap();

        // Guest forbidden
        let g_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/admin/api/webhooks")
                    .header(header::COOKIE, format!("session_token={guest_tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(g_res.status(), StatusCode::FORBIDDEN);

        // SSRF URL rejected with 400
        let ssrf_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri("/admin/api/webhooks")
                    .header(header::HOST, "localhost")
                    .header(header::ORIGIN, "http://localhost")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, format!("session_token={admin_token}"))
                    .body(Body::from(
                        r#"{"discord_enabled":true,"discord_webhook_url":"http://169.254.169.254/latest/meta-data"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ssrf_res.status(), StatusCode::BAD_REQUEST);

        // Valid Discord + Telegram saved and masked on response
        let ok_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri("/admin/api/webhooks")
                    .header(header::HOST, "localhost")
                    .header(header::ORIGIN, "http://localhost")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, format!("session_token={admin_token}"))
                    .body(Body::from(
                        r#"{"discord_enabled":true,"discord_webhook_url":"https://discord.com/api/webhooks/111111/superSecretTokenXYZ","telegram_enabled":true,"telegram_bot_token":"999999:AAH_superSecretBotToken","telegram_chat_id":"-100123456"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok_res.status(), StatusCode::OK);
        let body: Value = serde_json::from_slice(
            &axum::body::to_bytes(ok_res.into_body(), 8192).await.unwrap(),
        )
        .unwrap();
        assert_eq!(body["discord_configured"], true);
        assert_eq!(body["telegram_configured"], true);
        assert!(body["discord_webhook_masked"]
            .as_str()
            .unwrap()
            .starts_with("••••"));
        assert!(!body["discord_webhook_masked"]
            .as_str()
            .unwrap()
            .contains("https://"));
        assert!(!body["telegram_bot_token_masked"]
            .as_str()
            .unwrap()
            .contains("999999:"));
    }

    #[tokio::test]
    async fn totp_2fa_setup_enable_login_enforcement_and_disable_work() {
        use crate::security::passwords::hash_password;
        use crate::security::totp::totp_code_at;
        use std::time::{SystemTime, UNIX_EPOCH};

        let (app, pool, admin_token, dir) = build_admin_test_app().await;
        std::fs::copy(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("templates/admin_login.html"),
            dir.path().join("templates/admin_login.html"),
        )
        .unwrap();

        // Give admin a real bcrypt password for /admin/login test
        let real_hash = hash_password("StrongTestPass123!").unwrap();
        sqlx::query("UPDATE users SET password_hash = ? WHERE username = 'admin'")
            .bind(&real_hash)
            .execute(&pool)
            .await
            .unwrap();

        // 1. Setup 2FA generates secret and QR SVG
        let setup_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/admin/api/auth/2fa/setup")
                    .header(header::HOST, "localhost")
                    .header(header::ORIGIN, "http://localhost")
                    .header(header::COOKIE, format!("session_token={admin_token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(setup_res.status(), StatusCode::OK);
        let setup_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(setup_res.into_body(), 4096)
                .await
                .unwrap(),
        )
        .unwrap();
        let secret = setup_json["secret"].as_str().unwrap().to_string();
        assert_eq!(secret.len(), 32);

        let qr_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/admin/api/auth/2fa/qr.svg")
                    .header(header::COOKIE, format!("session_token={admin_token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(qr_res.status(), StatusCode::OK);
        let qr_bytes = axum::body::to_bytes(qr_res.into_body(), 65_536)
            .await
            .unwrap();
        assert!(std::str::from_utf8(&qr_bytes).unwrap().starts_with("<svg"));

        // 2. Wrong code rejected; valid current TOTP code enables 2FA
        let bad_en = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/admin/api/auth/2fa/enable")
                    .header(header::HOST, "localhost")
                    .header(header::ORIGIN, "http://localhost")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, format!("session_token={admin_token}"))
                    .body(Body::from(r#"{"code":"000000"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_en.status(), StatusCode::BAD_REQUEST);

        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        // Use previous 30s step to enable so the current step remains unused for login!
        let prev_code = totp_code_at(&secret, now_unix - 30).unwrap();
        let ok_en = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/admin/api/auth/2fa/enable")
                    .header(header::HOST, "localhost")
                    .header(header::ORIGIN, "http://localhost")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, format!("session_token={admin_token}"))
                    .body(Body::from(json!({ "code": prev_code }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok_en.status(), StatusCode::OK);

        // 3. Login without TOTP code is rejected with 401
        let no_totp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/admin/login")
                    .header(header::HOST, "localhost")
                    .header(header::ORIGIN, "http://localhost")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from("username=admin&password=StrongTestPass123%21"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(no_totp.status(), StatusCode::UNAUTHORIZED);

        // 4. Login with valid current-step TOTP code succeeds (303 redirect + session cookie)
        let cur_code = totp_code_at(&secret, now_unix).unwrap();
        let with_totp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/admin/login")
                    .header(header::HOST, "localhost")
                    .header(header::ORIGIN, "http://localhost")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(format!(
                        "username=admin&password=StrongTestPass123%21&totp_code={cur_code}"
                    )))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(with_totp.status(), StatusCode::SEE_OTHER);
        assert!(with_totp.headers().contains_key(header::SET_COOKIE));

        // 5. Replaying the exact same TOTP code is blocked with 401
        let replay = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/admin/login")
                    .header(header::HOST, "localhost")
                    .header(header::ORIGIN, "http://localhost")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(format!(
                        "username=admin&password=StrongTestPass123%21&totp_code={cur_code}"
                    )))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(replay.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn runtime_settings_and_backup_restore_roundtrip_work() {
        let (app, pool, admin_token, _dir) = build_admin_test_app().await;

        // 1. Update runtime settings and verify persistence + clamping
        let patch_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri("/admin/api/settings")
                    .header(header::HOST, "localhost")
                    .header(header::ORIGIN, "http://localhost")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, format!("session_token={admin_token}"))
                    .body(Body::from(
                        r#"{"max_requests_per_minute":120,"session_timeout_minutes":45,"dj_stream_name":"StudioMic","crossfade_secs":4.5}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(patch_res.status(), StatusCode::OK);
        let patched: Value = serde_json::from_slice(
            &axum::body::to_bytes(patch_res.into_body(), 8192)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(patched["max_requests_per_minute"], 120);
        assert_eq!(patched["session_timeout_minutes"], 45);
        assert_eq!(patched["dj_stream_name"], "StudioMic");

        // 2. Export backup JSON
        let export_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/admin/api/backup")
                    .header(header::COOKIE, format!("session_token={admin_token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(export_res.status(), StatusCode::OK);
        let backup: Value = serde_json::from_slice(
            &axum::body::to_bytes(export_res.into_body(), 32_768)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(backup["schema_version"], 1);
        assert_eq!(backup["station_settings"]["rt_dj_stream_name"], "StudioMic");

        // 2b. Verify runtime dj_stream_name took effect live without restart
        let dj_status_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/dj/status")
                    .header(header::COOKIE, format!("session_token={admin_token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(dj_status_res.status(), StatusCode::OK);
        let dj_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(dj_status_res.into_body(), 4096)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(dj_json["stream_name"], "StudioMic");

        // 3. Reject invalid backup restore (bad IP)
        let bad_restore = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/admin/api/backup/restore")
                    .header(header::HOST, "localhost")
                    .header(header::ORIGIN, "http://localhost")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, format!("session_token={admin_token}"))
                    .body(Body::from(
                        r#"{"schema_version":1,"station_settings":{},"vban_routes":{"127.0.0.1::A":[{"dest_ip":"0.0.0.0","new_name":"B","active":true}]}}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_restore.status(), StatusCode::BAD_REQUEST);

        // 4. Restore valid backup with a VBAN route and updated setting
        let ok_restore = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/admin/api/backup/restore")
                    .header(header::HOST, "localhost")
                    .header(header::ORIGIN, "http://localhost")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, format!("session_token={admin_token}"))
                    .body(Body::from(
                        r#"{"schema_version":1,"station_settings":{"rt_max_requests_per_minute":"250"},"vban_routes":{"127.0.0.1::MainIn":[{"dest_ip":"192.168.1.44","new_name":"HallOut","active":true,"gain":0.9,"muted":false}]}}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok_restore.status(), StatusCode::OK);
        let restored: Value = serde_json::from_slice(
            &axum::body::to_bytes(ok_restore.into_body(), 8192)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(restored["settings_restored"], 1);
        assert_eq!(restored["routes_restored"], 1);

        let stored_rl: String = sqlx::query_scalar(
            "SELECT value FROM station_settings WHERE key = 'rt_max_requests_per_minute'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(stored_rl, "250");
    }

    #[tokio::test]
    async fn api_keys_bearer_auth_and_openapi_endpoints_work() {
        let (app, pool, admin_token, _dir) = build_admin_test_app().await;

        // 1. OpenAPI 3.1 JSON & zero-JS docs HTML are accessible
        let spec_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/openapi.json")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(spec_res.status(), StatusCode::OK);
        let spec: Value = serde_json::from_slice(
            &axum::body::to_bytes(spec_res.into_body(), 128 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(spec["openapi"], "3.1.0");
        assert!(spec["paths"]["/admin/api/api-keys"].is_object());

        let docs_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/docs")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(docs_res.status(), StatusCode::OK);
        let docs_html = String::from_utf8(
            axum::body::to_bytes(docs_res.into_body(), 128 * 1024)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(docs_html.contains("KlangDeck REST API"));
        assert!(!docs_html.contains("<script"));

        // 2. Create a moderator-scoped API key via admin session
        let create_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/admin/api/api-keys")
                    .header(header::HOST, "localhost")
                    .header(header::ORIGIN, "http://localhost")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, format!("session_token={admin_token}"))
                    .body(Body::from(
                        r#"{"name":"StreamDeck","role":"moderator","expires_days":90}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(create_res.status(), StatusCode::OK);
        let created: Value = serde_json::from_slice(
            &axum::body::to_bytes(create_res.into_body(), 8192)
                .await
                .unwrap(),
        )
        .unwrap();
        let plaintext = created["plaintext_key"].as_str().unwrap().to_string();
        let key_id = created["key"]["id"].as_i64().unwrap();
        assert!(plaintext.starts_with("kd_"));

        // 3. Headless Bearer auth works on moderator endpoints (no cookie or Origin required)
        let me_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/auth/me")
                    .header(header::AUTHORIZATION, format!("Bearer {plaintext}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(me_res.status(), StatusCode::OK);
        let me_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(me_res.into_body(), 4096).await.unwrap(),
        )
        .unwrap();
        assert_eq!(me_json["role"], "moderator");

        // Moderator key can list moderation requests but CANNOT manage API keys (403)
        let reqs_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/admin/api/requests")
                    .header("x-api-key", &plaintext)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(reqs_res.status(), StatusCode::OK);

        let forbidden_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/admin/api/api-keys")
                    .header(header::AUTHORIZATION, format!("Bearer {plaintext}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(forbidden_res.status(), StatusCode::FORBIDDEN);

        // 4. Revoke key and verify immediate 401
        let del_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri(format!("/admin/api/api-keys/{key_id}"))
                    .header(header::HOST, "localhost")
                    .header(header::ORIGIN, "http://localhost")
                    .header(header::COOKIE, format!("session_token={admin_token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(del_res.status(), StatusCode::OK);

        let after_revoke = app
            .oneshot(
                Request::builder()
                    .uri("/api/auth/me")
                    .header(header::AUTHORIZATION, format!("Bearer {plaintext}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(after_revoke.status(), StatusCode::UNAUTHORIZED);
        let _ = pool;
    }

    #[tokio::test]
    async fn rbac_hierarchy_api_key_isolation_and_non_consuming_invite_validation() {
        let (app, pool, super_token, dir) = build_admin_test_app().await;
        std::fs::copy(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("templates/admin_dashboard.html"),
            dir.path().join("templates/admin_dashboard.html"),
        )
        .unwrap();

        let super_id: i64 = sqlx::query_scalar("SELECT id FROM users WHERE username = 'admin'")
            .fetch_one(&pool)
            .await
            .unwrap();
        let regular_admin_id: i64 = sqlx::query(
            "INSERT INTO users (username, password_hash, role, is_active) VALUES ('reg_admin', 'hash', 'admin', 1)",
        )
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();
        let mod_id: i64 = sqlx::query(
            "INSERT INTO users (username, password_hash, role, is_active) VALUES ('mod_user', 'hash', 'moderator', 1)",
        )
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();

        let reg_admin_tok = generate_session_token(&pool, regular_admin_id, "unknown", 30)
            .await
            .unwrap();
        let mod_tok = generate_session_token(&pool, mod_id, "unknown", 30)
            .await
            .unwrap();

        // 1. Moderator CAN access /admin/dashboard
        let mod_dash = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/admin/dashboard")
                    .header(header::COOKIE, format!("session_token={mod_tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(mod_dash.status(), StatusCode::OK);

        // 2. Regular admin CANNOT create super_admin, deactivate super_admin, or ban super_admin
        let esc_create = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/admin/api/users")
                    .header(header::HOST, "localhost")
                    .header(header::ORIGIN, "http://localhost")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, format!("session_token={reg_admin_tok}"))
                    .body(Body::from(
                        r#"{"username":"rogue_sa","password":"StrongPassword123!","role":"super_admin"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(esc_create.status(), StatusCode::FORBIDDEN);

        let esc_deact = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri(format!("/admin/api/users/{super_id}"))
                    .header(header::HOST, "localhost")
                    .header(header::ORIGIN, "http://localhost")
                    .header(header::COOKIE, format!("session_token={reg_admin_tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(esc_deact.status(), StatusCode::FORBIDDEN);

        let esc_ban = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/admin/api/users/{super_id}/ban"))
                    .header(header::HOST, "localhost")
                    .header(header::ORIGIN, "http://localhost")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, format!("session_token={reg_admin_tok}"))
                    .body(Body::from(r#"{"reason":"nope","minutes":60}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(esc_ban.status(), StatusCode::FORBIDDEN);

        // 3. API key owned by super_admin CANNOT manage 2FA, reset own 2FA, or revoke self sessions
        let (_, key_plain) = create_api_key(&pool, "AdminKey", "admin", super_id, None)
            .await
            .unwrap();
        for (method, uri) in [
            ("GET", "/admin/api/auth/2fa/status"),
            ("POST", "/admin/api/auth/2fa/setup"),
            ("POST", &format!("/admin/api/users/{super_id}/reset-2fa")),
        ] {
            let res = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(method)
                        .uri(uri)
                        .header(header::AUTHORIZATION, format!("Bearer {key_plain}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::FORBIDDEN, "expected 403 for {method} {uri}");
        }

        let revoke_self_key = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/admin/api/sessions/revoke-others")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::AUTHORIZATION, format!("Bearer {key_plain}"))
                    .body(Body::from(r#"{"scope":"self"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(revoke_self_key.status(), StatusCode::FORBIDDEN);

        // 4. Invite code validation is non-destructive and supports non-guest roles
        let inv_code = generate_invite_code(&pool, super_id, Some("USER-INV"), "user", 60, 1, true, true)
            .await
            .unwrap();
        let val_res = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/admin/api/invite-codes/{inv_code}/validate"))
                    .header(header::HOST, "localhost")
                    .header(header::ORIGIN, "http://localhost")
                    .header(header::COOKIE, format!("session_token={super_token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(val_res.status(), StatusCode::OK);
        let val_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(val_res.into_body(), 4096).await.unwrap(),
        )
        .unwrap();
        assert_eq!(val_json["valid"], true);
        assert_eq!(val_json["role"], "user");
        let used_count: i64 =
            sqlx::query_scalar("SELECT used_count FROM invite_codes WHERE code = ?")
                .bind(&inv_code)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(used_count, 0);
    }

    #[tokio::test]
    async fn icecast_relay_admin_api_enforces_rbac_redacts_secrets_and_preserves_password() {
        let (app, pool, admin_token, _dir) = build_admin_test_app().await;

        let mod_id: i64 = sqlx::query_scalar(
            "INSERT INTO users (username, password_hash, role, is_active) VALUES ('ice_mod', 'h', 'moderator', 1) RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let mod_token = generate_session_token(&pool, mod_id, "unknown", 30)
            .await
            .unwrap();

        // Moderator can read status (view_dashboard) but cannot mutate (manage_users)
        let mod_get = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/admin/api/icecast")
                    .header(header::COOKIE, format!("session_token={mod_token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(mod_get.status(), StatusCode::OK);

        let mod_patch = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri("/admin/api/icecast")
                    .header(header::HOST, "localhost")
                    .header(header::ORIGIN, "http://localhost")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, format!("session_token={mod_token}"))
                    .body(Body::from(r#"{"host":"radio.example.com"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(mod_patch.status(), StatusCode::FORBIDDEN);

        // Admin saves disabled config with password -> password redacted in response & backup
        let save_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri("/admin/api/icecast")
                    .header(header::HOST, "localhost")
                    .header(header::ORIGIN, "http://localhost")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, format!("session_token={admin_token}"))
                    .body(Body::from(
                        r#"{"enabled":false,"host":"radio.example.com","port":8000,"mount":"/live.mp3","password":"super-secret-icecast-pw","format":"ogg","bitrate_kbps":128}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(save_res.status(), StatusCode::OK);
        let save_bytes = axum::body::to_bytes(save_res.into_body(), 8192).await.unwrap();
        let save_text = String::from_utf8_lossy(&save_bytes);
        assert!(!save_text.contains("super-secret-icecast-pw"));
        let save_json: Value = serde_json::from_slice(&save_bytes).unwrap();
        assert_eq!(save_json["config"]["password_configured"], true);
        assert_eq!(save_json["config"]["format"], "ogg");
        assert_eq!(save_json["status"]["state"], "disabled");

        // Subsequent partial PATCH omitting password preserves the existing password
        let patch2 = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri("/admin/api/icecast")
                    .header(header::HOST, "localhost")
                    .header(header::ORIGIN, "http://localhost")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, format!("session_token={admin_token}"))
                    .body(Body::from(r#"{"stream_name":"Venue Live"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(patch2.status(), StatusCode::OK);
        let stored = load_icecast_config(&pool).await;
        assert_eq!(stored.password, "super-secret-icecast-pw");
        assert_eq!(stored.stream_name, "Venue Live");

        // Exported backup JSON must never leak icecast_config / password
        let bak_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/admin/api/backup")
                    .header(header::COOKIE, format!("session_token={admin_token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bak_res.status(), StatusCode::OK);
        let bak_text = String::from_utf8(
            axum::body::to_bytes(bak_res.into_body(), 64 * 1024)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(!bak_text.contains("super-secret-icecast-pw"));
        assert!(!bak_text.contains("icecast_config"));

        // Reconnect while disabled returns 400
        let recon_res = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/admin/api/icecast/reconnect")
                    .header(header::HOST, "localhost")
                    .header(header::ORIGIN, "http://localhost")
                    .header(header::COOKIE, format!("session_token={admin_token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(recon_res.status(), StatusCode::BAD_REQUEST);
    }
}
