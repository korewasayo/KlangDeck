//! Admin dashboard, user/role management, audit log, invite codes, and bans.
//!
//! Mirrors `web/routes_admin.py`.

use axum::{
    extract::{ConnectInfo, Path, Query, State},
    http::{header, HeaderMap, HeaderValue},
    response::{Html, IntoResponse, Response},
    routing::{delete, get, patch, post},
    Json, Router,
};
use minijinja::context;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::{FromRow, QueryBuilder, Sqlite};
use std::net::SocketAddr;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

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
        .route("/admin/api/system/health", get(get_system_health))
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
        .require_role(&headers, peer_ip_from_opt(connect_info), &["admin", "super_admin"])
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
}
