//! Access links, invite codes, quota enforcement, and automated/manual bans.

use chrono::{Duration, Utc};
use rand::RngCore;
use serde::Serialize;
use sha2::{Digest, Sha256};
use sqlx::{FromRow, SqlitePool};
use tracing::warn;

use crate::database::models::add_audit_log;
use crate::security::tokens::{parse_utc_timestamp, random_urlsafe_token, utc_offset_iso};

#[derive(Debug, Clone)]
pub struct AccessLinkOptions {
    pub expiry_minutes: Option<i64>,
    pub purpose: String,
    pub allowed_role: String,
    pub can_request: bool,
    pub can_upload: bool,
    pub max_uses: i64,
    pub per_ip_limit: i64,
    pub per_user_agent_limit: i64,
    pub per_user_limit: i64,
    pub quota_window_minutes: i64,
    pub cooldown_minutes: i64,
    pub max_uploads_per_window: i64,
    pub upload_window_minutes: i64,
    pub is_public: bool,
}

impl Default for AccessLinkOptions {
    fn default() -> Self {
        Self {
            expiry_minutes: None,
            purpose: "all".to_string(),
            allowed_role: "guest".to_string(),
            can_request: true,
            can_upload: true,
            max_uses: 1,
            per_ip_limit: 1,
            per_user_agent_limit: 1,
            per_user_limit: 1,
            quota_window_minutes: 60,
            cooldown_minutes: 0,
            max_uploads_per_window: 1,
            upload_window_minutes: 60,
            is_public: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsumedLink {
    pub id: i64,
    pub allowed_role: String,
    pub can_request: bool,
    pub can_upload: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkQuotaCheck {
    Allowed,
    Forbidden(String),
    RateLimited(String),
}

#[derive(Debug, Clone, Serialize)]
pub struct InviteValidation {
    pub id: i64,
    pub code: String,
    pub role: String,
    pub allow_uploads: bool,
    pub allow_urls: bool,
    pub used_count: i64,
}

#[derive(Debug, Clone, Serialize, FromRow)]
pub struct BanStatus {
    pub id: i64,
    pub user_id: Option<i64>,
    pub ip_address: Option<String>,
    pub reason: String,
    pub banned_until: Option<String>,
    pub is_active: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct AccessLinkView {
    pub id: i64,
    pub token: String,
    pub status: String,
    pub purpose: String,
    pub allowed_role: String,
    pub can_request: bool,
    pub can_upload: bool,
    pub max_uses: i64,
    pub used_count: i64,
    pub per_ip_limit: i64,
    pub per_user_agent_limit: i64,
    pub per_user_limit: i64,
    pub quota_window_minutes: i64,
    pub cooldown_minutes: i64,
    pub max_uploads_per_window: i64,
    pub upload_window_minutes: i64,
    pub created_at: String,
    pub used_at: Option<String>,
    pub expires_at: String,
    pub created_by: String,
}

#[derive(FromRow)]
struct InviteRow {
    id: i64,
    code: String,
    role: String,
    expires_at: String,
    max_uses: i64,
    used_count: i64,
    allow_uploads: i64,
    allow_urls: i64,
    is_active: i64,
}

#[derive(FromRow)]
struct ConsumedLinkRow {
    id: i64,
    expires_at: String,
    purpose: String,
    allowed_role: String,
    can_request: i64,
    can_upload: i64,
    per_ip_limit: i64,
    per_user_agent_limit: i64,
    quota_window_minutes: i64,
}

#[derive(FromRow)]
struct LinkQuotaRow {
    can_request: i64,
    can_upload: i64,
    expires_at: String,
    per_user_limit: i64,
    quota_window_minutes: i64,
    cooldown_minutes: i64,
    max_uploads_per_window: i64,
    upload_window_minutes: i64,
}

#[derive(FromRow)]
struct AccessLinkJoinRow {
    id: i64,
    token: String,
    is_used: i64,
    created_at: String,
    used_at: Option<String>,
    expires_at: String,
    purpose: String,
    allowed_role: String,
    can_request: i64,
    can_upload: i64,
    max_uses: i64,
    used_count: i64,
    per_ip_limit: i64,
    per_user_agent_limit: i64,
    per_user_limit: i64,
    quota_window_minutes: i64,
    cooldown_minutes: i64,
    max_uploads_per_window: i64,
    upload_window_minutes: i64,
    created_by_name: String,
}

pub fn safe_log_field(value: &str, max_length: usize) -> String {
    let sanitized: String = value
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '/' | '-' | '%') {
                c
            } else {
                '_'
            }
        })
        .take(max_length)
        .collect();
    if sanitized.is_empty() {
        "-".to_string()
    } else {
        sanitized
    }
}

pub fn fingerprint_user_agent(user_agent: &str) -> String {
    if user_agent.is_empty() {
        return "unknown".to_string();
    }
    let mut hasher = Sha256::new();
    hasher.update(user_agent.as_bytes());
    let digest = hex::encode(hasher.finalize());
    digest.chars().take(32).collect()
}

pub async fn generate_access_link(
    pool: &SqlitePool,
    created_by_user_id: i64,
    default_expiry_minutes: i64,
    opts: AccessLinkOptions,
) -> Result<String, sqlx::Error> {
    let token = random_urlsafe_token(32);
    let expiry = opts.expiry_minutes.unwrap_or(default_expiry_minutes).max(1);
    let expires_at = utc_offset_iso(expiry);

    let purpose: String = opts.purpose.trim().to_lowercase().chars().take(32).collect();
    let purpose = if purpose.is_empty() {
        "all".to_string()
    } else {
        purpose
    };
    let allowed_role = opts.allowed_role.trim().to_lowercase();
    let allowed_role = if allowed_role.is_empty() {
        "guest".to_string()
    } else {
        allowed_role
    };

    sqlx::query(
        r#"INSERT INTO access_links
           (token, created_by, expires_at, purpose, allowed_role, can_request, can_upload,
            max_uses, per_ip_limit, per_user_agent_limit, per_user_limit,
            quota_window_minutes, cooldown_minutes, max_uploads_per_window,
            upload_window_minutes, is_public)
           VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"#,
    )
    .bind(&token)
    .bind(created_by_user_id)
    .bind(&expires_at)
    .bind(&purpose)
    .bind(&allowed_role)
    .bind(if opts.can_request { 1 } else { 0 })
    .bind(if opts.can_upload { 1 } else { 0 })
    .bind(opts.max_uses.max(1))
    .bind(opts.per_ip_limit.max(1))
    .bind(opts.per_user_agent_limit.max(1))
    .bind(opts.per_user_limit.max(1))
    .bind(opts.quota_window_minutes.max(1))
    .bind(opts.cooldown_minutes.max(0))
    .bind(opts.max_uploads_per_window.max(1))
    .bind(opts.upload_window_minutes.max(1))
    .bind(if opts.is_public { 1 } else { 0 })
    .execute(pool)
    .await?;

    Ok(token)
}

#[allow(clippy::too_many_arguments)]
pub async fn generate_invite_code(
    pool: &SqlitePool,
    created_by_user_id: i64,
    code: Option<&str>,
    role: &str,
    expires_minutes: i64,
    max_uses: i64,
    allow_uploads: bool,
    allow_urls: bool,
) -> Result<String, sqlx::Error> {
    let mut code_value = match code {
        Some(c) => c.trim().to_uppercase().replace(' ', "-"),
        None => random_urlsafe_token(8).to_uppercase(),
    };
    code_value = code_value.chars().take(32).collect();
    if code_value.is_empty() {
        let mut raw = [0u8; 4];
        rand::thread_rng().fill_bytes(&mut raw);
        code_value = format!("ACCESS-{}", hex::encode(raw).to_uppercase());
    }

    let expires_at = utc_offset_iso(expires_minutes.max(1));
    let role_name = if role.trim().is_empty() {
        "guest".to_string()
    } else {
        role.trim().to_lowercase()
    };

    sqlx::query(
        r#"INSERT INTO invite_codes
           (code, created_by, role, expires_at, max_uses, allow_uploads, allow_urls, is_active)
           VALUES (?, ?, ?, ?, ?, ?, ?, 1)"#,
    )
    .bind(&code_value)
    .bind(created_by_user_id)
    .bind(&role_name)
    .bind(&expires_at)
    .bind(max_uses.max(1))
    .bind(if allow_uploads { 1 } else { 0 })
    .bind(if allow_urls { 1 } else { 0 })
    .execute(pool)
    .await?;

    Ok(code_value)
}

/// Non-destructive read-only invite code check (does NOT increment `used_count`).
pub async fn check_invite_code(
    pool: &SqlitePool,
    code: &str,
    required_role: Option<&str>,
) -> Result<Option<InviteValidation>, sqlx::Error> {
    let trimmed = code.trim().to_uppercase();
    if trimmed.is_empty() {
        return Ok(None);
    }

    let row: Option<InviteRow> = sqlx::query_as(
        "SELECT id, code, role, expires_at, max_uses, used_count, allow_uploads, allow_urls, is_active FROM invite_codes WHERE code = ?",
    )
    .bind(&trimmed)
    .fetch_optional(pool)
    .await?;

    let Some(row) = row else {
        return Ok(None);
    };

    if row.is_active != 1 {
        return Ok(None);
    }
    if let Some(req_role) = required_role {
        if !row.role.is_empty() && row.role != req_role {
            return Ok(None);
        }
    }

    let now = Utc::now().naive_utc();
    if parse_utc_timestamp(&row.expires_at).is_none_or(|exp| now > exp) {
        return Ok(None);
    }
    if row.used_count >= row.max_uses.max(1) {
        return Ok(None);
    }

    Ok(Some(InviteValidation {
        id: row.id,
        code: row.code,
        role: row.role,
        allow_uploads: row.allow_uploads != 0,
        allow_urls: row.allow_urls != 0,
        used_count: row.used_count,
    }))
}

pub async fn validate_invite_code(
    pool: &SqlitePool,
    code: &str,
    required_role: Option<&str>,
) -> Result<Option<InviteValidation>, sqlx::Error> {
    let trimmed = code.trim().to_uppercase();
    if trimmed.is_empty() {
        return Ok(None);
    }

    let row: Option<InviteRow> = sqlx::query_as(
        "SELECT id, code, role, expires_at, max_uses, used_count, allow_uploads, allow_urls, is_active FROM invite_codes WHERE code = ?",
    )
    .bind(&trimmed)
    .fetch_optional(pool)
    .await?;

    let Some(row) = row else {
        return Ok(None);
    };

    if row.is_active != 1 {
        return Ok(None);
    }
    if let Some(req_role) = required_role {
        if !row.role.is_empty() && row.role != req_role {
            return Ok(None);
        }
    }

    let now = Utc::now().naive_utc();
    if parse_utc_timestamp(&row.expires_at).is_none_or(|exp| now > exp) {
        return Ok(None);
    }
    if row.used_count >= row.max_uses.max(1) {
        return Ok(None);
    }

    let updated_count: Option<i64> = sqlx::query_scalar(
        r#"UPDATE invite_codes
           SET used_count = used_count + 1
           WHERE id = ?
             AND is_active = 1
             AND used_count < MAX(max_uses, 1)
           RETURNING used_count"#,
    )
    .bind(row.id)
    .fetch_optional(pool)
    .await?;

    let Some(used_count) = updated_count else {
        return Ok(None);
    };

    Ok(Some(InviteValidation {
        id: row.id,
        code: row.code,
        role: row.role,
        allow_uploads: row.allow_uploads != 0,
        allow_urls: row.allow_urls != 0,
        used_count,
    }))
}

pub async fn validate_and_consume_link(
    pool: &SqlitePool,
    token: &str,
    purpose: Option<&str>,
    required_role: Option<&str>,
    client_ip: Option<&str>,
    user_agent: Option<&str>,
) -> Result<Option<ConsumedLink>, sqlx::Error> {
    let mut tx = pool.begin().await?;

    // Perform the conditional UPDATE first inside the transaction so SQLite acquires a
    // write lock immediately (respecting busy_timeout and avoiding read->write upgrade races).
    // Any subsequent policy failure rolls back the increment cleanly.
    let link: Option<ConsumedLinkRow> = sqlx::query_as(
        r#"UPDATE access_links
           SET used_count = used_count + 1,
               is_used = CASE WHEN used_count + 1 >= MAX(max_uses, 1) THEN 1 ELSE 0 END,
               used_at = datetime('now')
           WHERE token = ?
             AND is_used = 0
             AND used_count < MAX(max_uses, 1)
           RETURNING id, expires_at, purpose, allowed_role, can_request, can_upload,
                     per_ip_limit, per_user_agent_limit, quota_window_minutes"#,
    )
    .bind(token)
    .fetch_optional(&mut *tx)
    .await?;

    let Some(link) = link else {
        tx.rollback().await?;
        return Ok(None);
    };

    if let Some(req_purpose) = purpose {
        if !link.purpose.is_empty() && link.purpose != req_purpose {
            tx.rollback().await?;
            return Ok(None);
        }
    }
    if let Some(req_role) = required_role {
        if !link.allowed_role.is_empty() && link.allowed_role != req_role {
            tx.rollback().await?;
            return Ok(None);
        }
    }

    let now = Utc::now().naive_utc();
    if parse_utc_timestamp(&link.expires_at).is_none_or(|exp| now > exp) {
        tx.rollback().await?;
        return Ok(None);
    }

    let window_mins = link.quota_window_minutes.max(1);

    if let Some(ip) = client_ip {
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM access_link_usage WHERE link_id = ? AND ip_address = ? AND datetime(used_at) >= datetime('now', '-' || ? || ' minutes')",
        )
        .bind(link.id)
        .bind(ip)
        .bind(window_mins)
        .fetch_one(&mut *tx)
        .await?;
        if count >= link.per_ip_limit.max(1) {
            tx.rollback().await?;
            return Ok(None);
        }
    }

    let ua_hash = user_agent.map(fingerprint_user_agent);
    if let Some(ref hash) = ua_hash {
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM access_link_usage WHERE link_id = ? AND user_agent_hash = ? AND datetime(used_at) >= datetime('now', '-' || ? || ' minutes')",
        )
        .bind(link.id)
        .bind(hash)
        .bind(window_mins)
        .fetch_one(&mut *tx)
        .await?;
        if count >= link.per_user_agent_limit.max(1) {
            tx.rollback().await?;
            return Ok(None);
        }
    }

    sqlx::query(
        "INSERT INTO access_link_usage (link_id, ip_address, user_agent_hash, used_at) VALUES (?, ?, ?, datetime('now'))",
    )
    .bind(link.id)
    .bind(client_ip)
    .bind(ua_hash.as_deref())
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;
    Ok(Some(ConsumedLink {
        id: link.id,
        allowed_role: link.allowed_role,
        can_request: link.can_request != 0,
        can_upload: link.can_upload != 0,
    }))
}

pub async fn check_user_link_quota(
    pool: &SqlitePool,
    user_id: i64,
    link_id: i64,
    is_upload: bool,
) -> Result<LinkQuotaCheck, sqlx::Error> {
    if user_id <= 0 || link_id <= 0 {
        return Ok(LinkQuotaCheck::Forbidden(
            "No access link attached to this account.".to_string(),
        ));
    }

    let link: Option<LinkQuotaRow> = sqlx::query_as(
        r#"SELECT can_request, can_upload, expires_at, per_user_limit,
                  quota_window_minutes, cooldown_minutes,
                  max_uploads_per_window, upload_window_minutes
           FROM access_links WHERE id = ?"#,
    )
    .bind(link_id)
    .fetch_optional(pool)
    .await?;

    let Some(link) = link else {
        return Ok(LinkQuotaCheck::Forbidden("Access link not found.".to_string()));
    };

    if is_upload && link.can_upload == 0 {
        return Ok(LinkQuotaCheck::Forbidden(
            "This access link does not allow MP3 uploads.".to_string(),
        ));
    }
    if !is_upload && link.can_request == 0 {
        return Ok(LinkQuotaCheck::Forbidden(
            "This access link does not allow song requests.".to_string(),
        ));
    }

    let now = Utc::now().naive_utc();
    if parse_utc_timestamp(&link.expires_at).is_none_or(|exp| now > exp) {
        return Ok(LinkQuotaCheck::Forbidden(
            "This access link has expired.".to_string(),
        ));
    }

    let quota_window = link.quota_window_minutes.max(1);
    if link.per_user_limit > 0 {
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM music_requests WHERE user_id = ? AND datetime(created_at) >= datetime('now', '-' || ? || ' minutes')",
        )
        .bind(user_id)
        .bind(quota_window)
        .fetch_one(pool)
        .await?;
        if count >= link.per_user_limit {
            return Ok(LinkQuotaCheck::RateLimited(
                "You have reached the maximum submissions allowed by this link.".to_string(),
            ));
        }
    }

    if link.cooldown_minutes > 0 {
        let last_created: Option<String> = sqlx::query_scalar(
            "SELECT created_at FROM music_requests WHERE user_id = ? ORDER BY created_at DESC LIMIT 1",
        )
        .bind(user_id)
        .fetch_optional(pool)
        .await?;

        if let Some(ts) = last_created.as_deref().and_then(parse_utc_timestamp) {
            if now - ts < Duration::minutes(link.cooldown_minutes) {
                return Ok(LinkQuotaCheck::RateLimited(format!(
                    "Please wait {} minutes between submissions.",
                    link.cooldown_minutes
                )));
            }
        }
    }

    let upload_window = link.upload_window_minutes.max(1);
    if is_upload && link.max_uploads_per_window > 0 {
        let recent_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM music_requests WHERE user_id = ? AND source_type = 'upload' AND datetime(created_at) >= datetime('now', '-' || ? || ' minutes')",
        )
        .bind(user_id)
        .bind(upload_window)
        .fetch_one(pool)
        .await?;
        if recent_count >= link.max_uploads_per_window {
            return Ok(LinkQuotaCheck::RateLimited(format!(
                "You have reached the upload limit for this window ({} in {} minutes).",
                link.max_uploads_per_window, upload_window
            )));
        }
    }

    Ok(LinkQuotaCheck::Allowed)
}

pub async fn get_all_links(pool: &SqlitePool) -> Result<Vec<AccessLinkView>, sqlx::Error> {
    let rows: Vec<AccessLinkJoinRow> = sqlx::query_as(
        r#"SELECT al.id, al.token, al.is_used, al.created_at, al.used_at, al.expires_at,
                  al.purpose, al.allowed_role, al.can_request, al.can_upload,
                  al.max_uses, al.used_count,
                  al.per_ip_limit, al.per_user_agent_limit, al.per_user_limit,
                  al.quota_window_minutes, al.cooldown_minutes,
                  al.max_uploads_per_window, al.upload_window_minutes,
                  u.username as created_by_name
           FROM access_links al
           JOIN users u ON al.created_by = u.id
           ORDER BY al.created_at DESC
           LIMIT 100"#,
    )
    .fetch_all(pool)
    .await?;

    let now = Utc::now().naive_utc();
    Ok(rows
        .into_iter()
        .map(|row| {
            let is_expired = parse_utc_timestamp(&row.expires_at).is_none_or(|exp| now > exp);
            let status = if row.is_used != 0 {
                "used"
            } else if is_expired {
                "expired"
            } else {
                "active"
            };
            AccessLinkView {
                id: row.id,
                token: row.token,
                status: status.to_string(),
                purpose: row.purpose,
                allowed_role: row.allowed_role,
                can_request: row.can_request != 0,
                can_upload: row.can_upload != 0,
                max_uses: row.max_uses,
                used_count: row.used_count,
                per_ip_limit: row.per_ip_limit,
                per_user_agent_limit: row.per_user_agent_limit,
                per_user_limit: row.per_user_limit,
                quota_window_minutes: row.quota_window_minutes,
                cooldown_minutes: row.cooldown_minutes,
                max_uploads_per_window: row.max_uploads_per_window,
                upload_window_minutes: row.upload_window_minutes,
                created_at: row.created_at,
                used_at: row.used_at,
                expires_at: row.expires_at,
                created_by: row.created_by_name,
            }
        })
        .collect())
}

pub async fn revoke_link(pool: &SqlitePool, link_id: i64) -> Result<bool, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let active_exists: Option<i64> =
        sqlx::query_scalar("SELECT id FROM access_links WHERE id = ? AND is_used = 0")
            .bind(link_id)
            .fetch_optional(&mut *tx)
            .await?;
    if active_exists.is_none() {
        return Ok(false);
    }

    // Clear foreign-key references from already-admitted multi-use guests before deleting.
    sqlx::query("UPDATE users SET source_link_id = NULL WHERE source_link_id = ?")
        .bind(link_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM access_link_usage WHERE link_id = ?")
        .bind(link_id)
        .execute(&mut *tx)
        .await?;

    let res = sqlx::query("DELETE FROM access_links WHERE id = ? AND is_used = 0")
        .bind(link_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(res.rows_affected() > 0)
}

pub async fn get_ban_status(
    pool: &SqlitePool,
    user_id: Option<i64>,
    ip_address: Option<&str>,
) -> Result<Option<BanStatus>, sqlx::Error> {
    if let Some(uid) = user_id {
        let row: Option<BanStatus> = sqlx::query_as(
            "SELECT id, user_id, ip_address, reason, banned_until, is_active FROM user_bans WHERE user_id = ? AND is_active = 1 AND (banned_until IS NULL OR datetime(banned_until) > datetime('now')) ORDER BY created_at DESC LIMIT 1",
        )
        .bind(uid)
        .fetch_optional(pool)
        .await?;
        if row.is_some() {
            return Ok(row);
        }
    }

    if let Some(ip) = ip_address {
        let row: Option<BanStatus> = sqlx::query_as(
            "SELECT id, user_id, ip_address, reason, banned_until, is_active FROM user_bans WHERE ip_address = ? AND is_active = 1 AND (banned_until IS NULL OR datetime(banned_until) > datetime('now')) ORDER BY created_at DESC LIMIT 1",
        )
        .bind(ip)
        .fetch_optional(pool)
        .await?;
        if row.is_some() {
            return Ok(row);
        }
    }

    Ok(None)
}

#[allow(clippy::too_many_arguments)]
pub async fn register_failed_access(
    pool: &SqlitePool,
    user_id: Option<i64>,
    ip_address: Option<&str>,
    reason: &str,
    request_method: Option<&str>,
    request_path: Option<&str>,
    user_agent: Option<&str>,
    details: Option<&str>,
) -> Result<bool, sqlx::Error> {
    let safe_reason = safe_log_field(&reason.to_lowercase(), 200);
    let safe_ip = safe_log_field(ip_address.unwrap_or(""), 200);
    let safe_method = safe_log_field(&request_method.unwrap_or("").to_uppercase(), 16);
    let safe_path = safe_log_field(request_path.unwrap_or(""), 200);

    sqlx::query(
        "INSERT INTO access_attempts (user_id, ip_address, reason, created_at) VALUES (?, ?, ?, datetime('now'))",
    )
    .bind(user_id)
    .bind(ip_address)
    .bind(reason)
    .execute(pool)
    .await?;

    let req_method_trunc = request_method.map(|m| m.chars().take(16).collect::<String>());
    let req_path_trunc = request_path.map(|p| p.chars().take(512).collect::<String>());
    let ua_trunc = user_agent.map(|u| u.chars().take(512).collect::<String>());

    add_audit_log(
        pool,
        user_id,
        &safe_reason,
        Some(details.unwrap_or("Failed authentication or access attempt")),
        ip_address,
        Some("authentication"),
        req_method_trunc.as_deref(),
        req_path_trunc.as_deref(),
        ua_trunc.as_deref(),
    )
    .await?;

    warn!(
        "SECURITY_EVENT category=authentication_failure ip={} method={} path={} reason={}",
        safe_ip, safe_method, safe_path, safe_reason
    );

    let failures: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM access_attempts WHERE (user_id = ? OR ip_address = ?) AND datetime(created_at) >= datetime('now', '-10 minutes')",
    )
    .bind(user_id)
    .bind(ip_address)
    .fetch_one(pool)
    .await?;

    if failures >= 5 {
        if get_ban_status(pool, user_id, ip_address).await?.is_none() {
            let ban_reason = format!("{reason}: too many failed attempts");
            sqlx::query(
                "INSERT INTO user_bans (user_id, ip_address, reason, banned_until, is_active) VALUES (?, ?, ?, datetime('now', '+30 minutes'), 1)",
            )
            .bind(user_id)
            .bind(ip_address)
            .bind(&ban_reason)
            .execute(pool)
            .await?;

            let audit_detail = format!("Automatically blocked after repeated failures: {safe_reason}");
            add_audit_log(
                pool,
                user_id,
                "automatic_ban",
                Some(&audit_detail),
                ip_address,
                Some("security"),
                req_method_trunc.as_deref(),
                req_path_trunc.as_deref(),
                ua_trunc.as_deref(),
            )
            .await?;
        }
        return Ok(true);
    }

    Ok(false)
}

pub async fn create_manual_ban(
    pool: &SqlitePool,
    user_id: Option<i64>,
    ip_address: Option<&str>,
    reason: &str,
    minutes: i64,
) -> Result<(i64, String), sqlx::Error> {
    let banned_until = utc_offset_iso(minutes.max(1));
    let res = sqlx::query(
        "INSERT INTO user_bans (user_id, ip_address, reason, banned_until, is_active) VALUES (?, ?, ?, ?, 1)",
    )
    .bind(user_id)
    .bind(ip_address)
    .bind(reason)
    .bind(&banned_until)
    .execute(pool)
    .await?;

    Ok((res.last_insert_rowid(), banned_until))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::db::connect_in_memory;
    use crate::database::models::{init_db, seed_super_admin};

    #[tokio::test]
    async fn access_link_quotas_and_auto_ban_work() {
        let pool = connect_in_memory().await.unwrap();
        init_db(&pool).await.unwrap();
        seed_super_admin(&pool, "admin", "hash").await.unwrap();
        let admin_id: i64 = sqlx::query_scalar("SELECT id FROM users WHERE username = 'admin'")
            .fetch_one(&pool)
            .await
            .unwrap();

        let token = generate_access_link(&pool, admin_id, 10, AccessLinkOptions::default())
            .await
            .unwrap();

        let link = validate_and_consume_link(
            &pool,
            &token,
            None,
            Some("guest"),
            Some("203.0.113.5"),
            Some("Mozilla/5.0"),
        )
        .await
        .unwrap();
        assert!(link.is_some());

        // Second use of single-use link must fail
        let second = validate_and_consume_link(
            &pool,
            &token,
            None,
            Some("guest"),
            Some("203.0.113.5"),
            Some("Mozilla/5.0"),
        )
        .await
        .unwrap();
        assert!(second.is_none());

        // 5 failed attempts from same IP trigger automatic 30-minute ban
        for i in 0..4 {
            let banned = register_failed_access(
                &pool,
                None,
                Some("198.51.100.99"),
                "failed_admin_login",
                Some("POST"),
                Some("/admin/login"),
                Some("TestUA"),
                Some(&format!("attempt {i}")),
            )
            .await
            .unwrap();
            assert!(!banned);
        }

        let banned_on_fifth = register_failed_access(
            &pool,
            None,
            Some("198.51.100.99"),
            "failed_admin_login",
            Some("POST"),
            Some("/admin/login"),
            Some("TestUA"),
            Some("attempt 5"),
        )
        .await
        .unwrap();
        assert!(banned_on_fifth);
        assert!(get_ban_status(&pool, None, Some("198.51.100.99"))
            .await
            .unwrap()
            .is_some());
    }

    #[tokio::test]
    async fn concurrent_link_and_invite_consumption_never_exceeds_limits() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("concurrency.db");
        let pool = crate::database::db::connect(&db_path).await.unwrap();
        init_db(&pool).await.unwrap();
        seed_super_admin(&pool, "admin", "hash").await.unwrap();
        let admin_id: i64 = sqlx::query_scalar("SELECT id FROM users WHERE username = 'admin'")
            .fetch_one(&pool)
            .await
            .unwrap();

        // 1. Access link with max_uses = 3 raced by 10 parallel requests
        let token = generate_access_link(
            &pool,
            admin_id,
            30,
            AccessLinkOptions {
                purpose: "login".to_string(),
                allowed_role: "guest".to_string(),
                max_uses: 3,
                per_ip_limit: 5,
                per_user_agent_limit: 5,
                ..AccessLinkOptions::default()
            },
        )
        .await
        .unwrap();

        let mut handles = Vec::new();
        for i in 0..10 {
            let p = pool.clone();
            let tok = token.clone();
            handles.push(tokio::spawn(async move {
                let ip = format!("203.0.113.{}", i + 1);
                let ua = format!("Agent/{i}");
                validate_and_consume_link(
                    &p,
                    &tok,
                    Some("login"),
                    Some("guest"),
                    Some(&ip),
                    Some(&ua),
                )
                .await
                .unwrap()
                .is_some()
            }));
        }
        let mut successes = 0;
        for h in handles {
            if h.await.unwrap() {
                successes += 1;
            }
        }
        assert_eq!(successes, 3);
        let (used_count, is_used): (i64, i64) =
            sqlx::query_as("SELECT used_count, is_used FROM access_links WHERE token = ?")
                .bind(&token)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(used_count, 3);
        assert_eq!(is_used, 1);

        // 2. Access link with per_ip_limit = 2 raced by 10 parallel requests from same IP
        //    Rejected attempts must roll back used_count cleanly.
        let ip_limited_token = generate_access_link(
            &pool,
            admin_id,
            30,
            AccessLinkOptions {
                purpose: "login".to_string(),
                allowed_role: "guest".to_string(),
                max_uses: 10,
                per_ip_limit: 2,
                per_user_agent_limit: 10,
                ..AccessLinkOptions::default()
            },
        )
        .await
        .unwrap();

        let mut ip_handles = Vec::new();
        for i in 0..10 {
            let p = pool.clone();
            let tok = ip_limited_token.clone();
            ip_handles.push(tokio::spawn(async move {
                let ua = format!("Agent/{i}");
                validate_and_consume_link(
                    &p,
                    &tok,
                    Some("login"),
                    Some("guest"),
                    Some("198.51.100.77"),
                    Some(&ua),
                )
                .await
                .unwrap()
                .is_some()
            }));
        }
        let mut ip_successes = 0;
        for h in ip_handles {
            if h.await.unwrap() {
                ip_successes += 1;
            }
        }
        assert_eq!(ip_successes, 2);
        let ip_used_count: i64 =
            sqlx::query_scalar("SELECT used_count FROM access_links WHERE token = ?")
                .bind(&ip_limited_token)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(ip_used_count, 2);

        // Wrong-purpose attempt must also roll back used_count
        let wrong_purpose = validate_and_consume_link(
            &pool,
            &ip_limited_token,
            Some("upload"),
            Some("guest"),
            Some("198.51.100.88"),
            Some("UniqueUA"),
        )
        .await
        .unwrap();
        assert!(wrong_purpose.is_none());
        let after_wrong_purpose: i64 =
            sqlx::query_scalar("SELECT used_count FROM access_links WHERE token = ?")
                .bind(&ip_limited_token)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(after_wrong_purpose, 2);

        // 3. Invite code with max_uses = 2 raced by 10 parallel requests
        let code = generate_invite_code(&pool, admin_id, Some("RACE-TEST"), "guest", 30, 2, true, true)
            .await
            .unwrap();
        let mut invite_handles = Vec::new();
        for _ in 0..10 {
            let p = pool.clone();
            let c = code.clone();
            invite_handles.push(tokio::spawn(async move {
                validate_invite_code(&p, &c, Some("guest"))
                    .await
                    .unwrap()
                    .is_some()
            }));
        }
        let mut invite_successes = 0;
        for h in invite_handles {
            if h.await.unwrap() {
                invite_successes += 1;
            }
        }
        assert_eq!(invite_successes, 2);
        let invite_used: i64 =
            sqlx::query_scalar("SELECT used_count FROM invite_codes WHERE code = ?")
                .bind(&code)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(invite_used, 2);

        pool.close().await;
    }

    #[tokio::test]
    async fn partially_used_link_revokes_cleanly_and_upload_quota_only_caps_uploads() {
        let pool = connect_in_memory().await.unwrap();
        init_db(&pool).await.unwrap();
        seed_super_admin(&pool, "admin", "hash").await.unwrap();
        let admin_id: i64 = sqlx::query_scalar("SELECT id FROM users WHERE username = 'admin'")
            .fetch_one(&pool)
            .await
            .unwrap();

        let token = generate_access_link(
            &pool,
            admin_id,
            60,
            AccessLinkOptions {
                purpose: "all".to_string(),
                allowed_role: "guest".to_string(),
                can_request: true,
                can_upload: true,
                max_uses: 5,
                per_ip_limit: 5,
                per_user_agent_limit: 5,
                per_user_limit: 3,
                quota_window_minutes: 60,
                cooldown_minutes: 0,
                max_uploads_per_window: 1,
                upload_window_minutes: 60,
                is_public: false,
                ..AccessLinkOptions::default()
            },
        )
        .await
        .unwrap();

        let consumed = validate_and_consume_link(
            &pool,
            &token,
            None,
            Some("guest"),
            Some("192.0.2.10"),
            Some("Browser/1"),
        )
        .await
        .unwrap()
        .unwrap();

        let guest_id: i64 = sqlx::query(
            "INSERT INTO users (username, password_hash, role, source_link_id) VALUES ('q_guest', '', 'guest', ?)",
        )
        .bind(consumed.id)
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();

        // After 1 text_request, a 2nd text_request MUST still be allowed (max_uploads_per_window=1 only caps uploads)
        sqlx::query(
            "INSERT INTO music_requests (user_id, title, artist, source_type) VALUES (?, 'Track 1', 'Art', 'text_request')",
        )
        .bind(guest_id)
        .execute(&pool)
        .await
        .unwrap();
        assert!(matches!(
            check_user_link_quota(&pool, guest_id, consumed.id, false)
                .await
                .unwrap(),
            LinkQuotaCheck::Allowed
        ));
        // And an upload is also still allowed since 0 uploads exist so far
        assert!(matches!(
            check_user_link_quota(&pool, guest_id, consumed.id, true)
                .await
                .unwrap(),
            LinkQuotaCheck::Allowed
        ));

        // Insert 1 upload -> 2nd upload hits max_uploads_per_window, while 3rd text_request is still allowed
        sqlx::query(
            "INSERT INTO music_requests (user_id, title, artist, source_type) VALUES (?, 'Up 1', 'Art', 'upload')",
        )
        .bind(guest_id)
        .execute(&pool)
        .await
        .unwrap();
        assert!(matches!(
            check_user_link_quota(&pool, guest_id, consumed.id, true)
                .await
                .unwrap(),
            LinkQuotaCheck::RateLimited(_)
        ));
        assert!(matches!(
            check_user_link_quota(&pool, guest_id, consumed.id, false)
                .await
                .unwrap(),
            LinkQuotaCheck::Allowed
        ));

        // Revoking this partially-used multi-use link must succeed cleanly without FK errors
        assert!(revoke_link(&pool, consumed.id).await.unwrap());
        let cleared_ref: Option<i64> =
            sqlx::query_scalar("SELECT source_link_id FROM users WHERE id = ?")
                .bind(guest_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(cleared_ref, None);
    }
}
