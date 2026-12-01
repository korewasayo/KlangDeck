//! Access links, invite codes, quota enforcement, and automated/manual bans.
//!
//! Mirrors `security/auth.py`.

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
            purpose: "login".to_string(),
            allowed_role: "guest".to_string(),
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
struct AccessLinkRow {
    id: i64,
    is_used: i64,
    expires_at: String,
    purpose: String,
    allowed_role: String,
    max_uses: i64,
    used_count: i64,
    per_ip_limit: i64,
    per_user_agent_limit: i64,
    quota_window_minutes: i64,
}

#[derive(FromRow)]
struct UploadLinkRow {
    purpose: String,
    expires_at: String,
    max_uses: i64,
    used_count: i64,
    per_user_limit: i64,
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
        "login".to_string()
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
           (token, created_by, expires_at, purpose, allowed_role, max_uses,
            per_ip_limit, per_user_agent_limit, per_user_limit,
            quota_window_minutes, cooldown_minutes, max_uploads_per_window,
            upload_window_minutes, is_public)
           VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"#,
    )
    .bind(&token)
    .bind(created_by_user_id)
    .bind(&expires_at)
    .bind(&purpose)
    .bind(&allowed_role)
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

    sqlx::query("UPDATE invite_codes SET used_count = used_count + 1 WHERE id = ?")
        .bind(row.id)
        .execute(pool)
        .await?;

    Ok(Some(InviteValidation {
        id: row.id,
        code: row.code,
        role: row.role,
        allow_uploads: row.allow_uploads != 0,
        allow_urls: row.allow_urls != 0,
        used_count: row.used_count + 1,
    }))
}

pub async fn validate_and_consume_link(
    pool: &SqlitePool,
    token: &str,
    purpose: Option<&str>,
    required_role: Option<&str>,
    client_ip: Option<&str>,
    user_agent: Option<&str>,
) -> Result<Option<i64>, sqlx::Error> {
    let link: Option<AccessLinkRow> = sqlx::query_as(
        r#"SELECT id, is_used, expires_at, purpose, allowed_role, max_uses, used_count,
                  per_ip_limit, per_user_agent_limit, quota_window_minutes
           FROM access_links WHERE token = ?"#,
    )
    .bind(token)
    .fetch_optional(pool)
    .await?;

    let Some(link) = link else {
        return Ok(None);
    };

    if let Some(req_purpose) = purpose {
        if !link.purpose.is_empty() && link.purpose != req_purpose {
            return Ok(None);
        }
    }
    if let Some(req_role) = required_role {
        if !link.allowed_role.is_empty() && link.allowed_role != req_role {
            return Ok(None);
        }
    }
    if link.is_used != 0 || link.used_count >= link.max_uses {
        return Ok(None);
    }

    let now = Utc::now().naive_utc();
    if parse_utc_timestamp(&link.expires_at).is_none_or(|exp| now > exp) {
        return Ok(None);
    }

    let window_mins = link.quota_window_minutes.max(1);
    let cutoff = (now - Duration::minutes(window_mins))
        .format("%Y-%m-%dT%H:%M:%S%.6f")
        .to_string();

    if let Some(ip) = client_ip {
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM access_link_usage WHERE link_id = ? AND ip_address = ? AND used_at >= ?",
        )
        .bind(link.id)
        .bind(ip)
        .bind(&cutoff)
        .fetch_one(pool)
        .await?;
        if count >= link.per_ip_limit.max(1) {
            return Ok(None);
        }
    }

    let ua_hash = user_agent.map(fingerprint_user_agent);
    if let Some(ref hash) = ua_hash {
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM access_link_usage WHERE link_id = ? AND user_agent_hash = ? AND used_at >= ?",
        )
        .bind(link.id)
        .bind(hash)
        .bind(&cutoff)
        .fetch_one(pool)
        .await?;
        if count >= link.per_user_agent_limit.max(1) {
            return Ok(None);
        }
    }

    sqlx::query(
        "UPDATE access_links SET used_count = used_count + 1, is_used = CASE WHEN used_count + 1 >= max_uses THEN 1 ELSE 0 END, used_at = datetime('now') WHERE id = ?",
    )
    .bind(link.id)
    .execute(pool)
    .await?;

    sqlx::query(
        "INSERT INTO access_link_usage (link_id, ip_address, user_agent_hash, used_at) VALUES (?, ?, ?, datetime('now'))",
    )
    .bind(link.id)
    .bind(client_ip)
    .bind(ua_hash.as_deref())
    .execute(pool)
    .await?;

    Ok(Some(link.id))
}

pub async fn can_user_upload_for_link(
    pool: &SqlitePool,
    user_id: i64,
    link_id: i64,
) -> Result<(bool, String), sqlx::Error> {
    if user_id <= 0 || link_id <= 0 {
        return Ok((false, "No upload link attached to this account.".to_string()));
    }

    let link: Option<UploadLinkRow> = sqlx::query_as(
        r#"SELECT purpose, expires_at, max_uses, used_count, per_user_limit,
                  cooldown_minutes, max_uploads_per_window, upload_window_minutes
           FROM access_links WHERE id = ?"#,
    )
    .bind(link_id)
    .fetch_optional(pool)
    .await?;

    let Some(link) = link else {
        return Ok((false, "Upload link not found.".to_string()));
    };

    if link.purpose != "upload" {
        return Ok((false, "This link is not configured for uploads.".to_string()));
    }

    let now = Utc::now().naive_utc();
    if parse_utc_timestamp(&link.expires_at).is_none_or(|exp| now > exp) {
        return Ok((false, "This upload link has expired.".to_string()));
    }

    if link.used_count >= link.max_uses.max(1) {
        return Ok((false, "This link has reached its total usage limit.".to_string()));
    }

    let upload_window = link.upload_window_minutes.max(1);
    if link.per_user_limit > 0 {
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM music_requests WHERE user_id = ? AND source_type = 'upload' AND created_at >= datetime('now', '-' || ? || ' minutes')",
        )
        .bind(user_id)
        .bind(upload_window)
        .fetch_one(pool)
        .await?;
        if count >= link.per_user_limit {
            return Ok((
                false,
                "This user has reached the maximum uploads allowed by this link.".to_string(),
            ));
        }
    }

    if link.cooldown_minutes > 0 {
        let last_created: Option<String> = sqlx::query_scalar(
            "SELECT created_at FROM music_requests WHERE user_id = ? AND source_type = 'upload' ORDER BY created_at DESC LIMIT 1",
        )
        .bind(user_id)
        .fetch_optional(pool)
        .await?;

        if let Some(ts) = last_created.as_deref().and_then(parse_utc_timestamp) {
            if now - ts < Duration::minutes(link.cooldown_minutes) {
                return Ok((
                    false,
                    format!("You can upload again in {} minutes.", link.cooldown_minutes),
                ));
            }
        }
    }

    if link.max_uploads_per_window > 0 {
        let recent_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM music_requests WHERE user_id = ? AND source_type = 'upload' AND created_at >= datetime('now', '-' || ? || ' minutes')",
        )
        .bind(user_id)
        .bind(upload_window)
        .fetch_one(pool)
        .await?;
        if recent_count >= link.max_uploads_per_window {
            return Ok((
                false,
                format!(
                    "You have reached the upload limit for this window ({} in {} minutes).",
                    link.max_uploads_per_window, upload_window
                ),
            ));
        }
    }

    Ok((true, String::new()))
}

pub async fn get_all_links(pool: &SqlitePool) -> Result<Vec<AccessLinkView>, sqlx::Error> {
    let rows: Vec<AccessLinkJoinRow> = sqlx::query_as(
        r#"SELECT al.id, al.token, al.is_used, al.created_at, al.used_at, al.expires_at,
                  al.purpose, al.allowed_role, al.max_uses, al.used_count,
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
    let res = sqlx::query("DELETE FROM access_links WHERE id = ? AND is_used = 0")
        .bind(link_id)
        .execute(pool)
        .await?;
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

        let link_id = validate_and_consume_link(
            &pool,
            &token,
            Some("login"),
            Some("guest"),
            Some("203.0.113.5"),
            Some("Mozilla/5.0"),
        )
        .await
        .unwrap();
        assert!(link_id.is_some());

        // Second use of single-use link must fail
        let second = validate_and_consume_link(
            &pool,
            &token,
            Some("login"),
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
}
