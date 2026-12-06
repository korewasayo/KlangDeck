//! Admin dashboard, user/role management, audit log, invite codes, and bans.
//!
//! Mirrors `web/routes_admin.py`.

use axum::{
    extract::{ConnectInfo, Path, Query, State},
    http::HeaderMap,
    response::Html,
    routing::{delete, get, patch, post},
    Json, Router,
};
use minijinja::context;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::{FromRow, QueryBuilder, Sqlite};
use std::net::SocketAddr;
use std::sync::Arc;

use crate::database::models::add_audit_log;
use crate::security::auth::{create_manual_ban, generate_invite_code, validate_invite_code};
use crate::security::client_ip::get_client_ip;
use crate::security::passwords::hash_password_async;
use crate::security::tokens::invalidate_all_user_sessions;
use crate::web::app::{peer_ip_from_opt, ApiError, AppState};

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
struct AuditQuery {
    category: Option<String>,
    search: Option<String>,
    limit: Option<i64>,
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

async fn admin_dashboard(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
) -> Result<Html<String>, ApiError> {
    let user = state
        .require_role(&headers, peer_ip_from_opt(connect_info), &["admin", "super_admin"])
        .await?;
    state.render_template("admin_dashboard.html", context!(user => user))
}

async fn get_users(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
) -> Result<Json<Vec<UserSummary>>, ApiError> {
    state
        .require_permission(&headers, peer_ip_from_opt(connect_info), "manage_users")
        .await?;
    let rows: Vec<UserSummary> =
        sqlx::query_as("SELECT id, username, role, is_active, created_at FROM users")
            .fetch_all(&state.db)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(Json(rows))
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
    let role = data.role.unwrap_or_else(|| "user".to_string());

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
) -> Result<Json<Vec<AuditLogJoinRow>>, ApiError> {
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

    let mut qb: QueryBuilder<Sqlite> = QueryBuilder::new(
        "SELECT a.id, a.user_id, u.username, a.category, a.action, a.details, \
         a.ip_address, a.request_method, a.request_path, a.user_agent, a.timestamp \
         FROM audit_log a LEFT JOIN users u ON a.user_id = u.id ",
    );

    let mut has_where = false;
    if !category.is_empty() {
        qb.push("WHERE a.category = ");
        qb.push_bind(category);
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

    qb.push(" ORDER BY a.timestamp DESC LIMIT ");
    qb.push_bind(limit);

    let rows: Vec<AuditLogJoinRow> = qb
        .build_query_as()
        .fetch_all(&state.db)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;

    Ok(Json(rows))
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
        .to_lowercase();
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

    let result = validate_invite_code(&state.db, &code, Some("guest"))
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;

    Ok(Json(json!({
        "valid": result.is_some(),
        "code": result.map(|r| r.code),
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
