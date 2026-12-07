//! Scoped Bearer / X-API-Key authentication for headless KlangDeck integrations
//! (Stream Deck, Home Assistant, Discord/Twitch bots, scripts, and CI tooling).

use axum::http::{header, HeaderMap};
use chrono::{Duration, Utc};
use rand::RngCore;
use serde::Serialize;
use sha2::{Digest, Sha256};
use sqlx::{FromRow, SqlitePool};

use crate::security::rbac::{role_level, AuthenticatedUser};

pub const API_KEY_PREFIX: &str = "kd_";

#[derive(Debug, Clone, Serialize, FromRow)]
pub struct ApiKeySummary {
    pub id: i64,
    pub name: String,
    pub key_prefix: String,
    pub role: String,
    pub user_id: i64,
    pub owner_username: Option<String>,
    pub is_active: i64,
    pub last_used_at: Option<String>,
    pub expires_at: Option<String>,
    pub created_at: String,
}

#[derive(FromRow)]
struct ApiKeyAuthRow {
    id: i64,
    name: String,
    key_role: String,
    expires_at: Option<String>,
    user_id: i64,
    owner_username: String,
    owner_role: String,
}

/// Extract a KlangDeck API key (`kd_...`) from `Authorization: Bearer <key>` or `X-API-Key: <key>`.
pub fn extract_api_key(headers: &HeaderMap) -> Option<String> {
    if let Some(auth_val) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        let trimmed = auth_val.trim();
        if trimmed.len() > 7 && trimmed[..7].eq_ignore_ascii_case("bearer ") {
            let token = trimmed[7..].trim();
            if is_valid_api_key_shape(token) {
                return Some(token.to_string());
            }
        }
    }

    if let Some(x_key) = headers.get("x-api-key").and_then(|v| v.to_str().ok()) {
        let token = x_key.trim();
        if is_valid_api_key_shape(token) {
            return Some(token.to_string());
        }
    }

    None
}

fn is_valid_api_key_shape(token: &str) -> bool {
    token.starts_with(API_KEY_PREFIX)
        && token.len() >= 16
        && token.len() <= 128
        && token.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Compute lowercase hex SHA-256 hash of a raw API key for storage and lookup.
pub fn hash_api_key(raw_key: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(raw_key.as_bytes());
    hex::encode(hasher.finalize())
}

/// Generate a fresh 192-bit random API key: `(plaintext, display_prefix, sha256_hash)`.
pub fn generate_api_key() -> (String, String, String) {
    let mut raw_bytes = [0u8; 24];
    rand::rngs::OsRng.fill_bytes(&mut raw_bytes);
    let plaintext = format!("{API_KEY_PREFIX}{}", hex::encode(raw_bytes));
    let prefix: String = plaintext.chars().take(11).collect();
    let hash = hash_api_key(&plaintext);
    (plaintext, prefix, hash)
}

pub fn validate_api_key_role(role: &str) -> bool {
    matches!(role, "admin" | "moderator" | "user" | "guest")
}

/// Create and persist a hashed API key, returning `(summary, plaintext_key_once)`.
pub async fn create_api_key(
    pool: &SqlitePool,
    name: &str,
    role: &str,
    user_id: i64,
    expires_days: Option<i64>,
) -> Result<(ApiKeySummary, String), sqlx::Error> {
    let (plaintext, prefix, key_hash) = generate_api_key();
    let expires_at = expires_days.map(|days| {
        (Utc::now() + Duration::days(days.clamp(1, 3650)))
            .format("%Y-%m-%d %H:%M:%S")
            .to_string()
    });

    let inserted_id: i64 = sqlx::query(
        "INSERT INTO api_keys (name, key_prefix, key_hash, role, user_id, expires_at) \
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(name)
    .bind(&prefix)
    .bind(&key_hash)
    .bind(role)
    .bind(user_id)
    .bind(&expires_at)
    .execute(pool)
    .await?
    .last_insert_rowid();

    let summary: ApiKeySummary = sqlx::query_as(
        "SELECT k.id, k.name, k.key_prefix, k.role, k.user_id, u.username AS owner_username, \
                k.is_active, k.last_used_at, k.expires_at, k.created_at \
         FROM api_keys k \
         LEFT JOIN users u ON u.id = k.user_id \
         WHERE k.id = ?",
    )
    .bind(inserted_id)
    .fetch_one(pool)
    .await?;

    Ok((summary, plaintext))
}

pub async fn list_api_keys(pool: &SqlitePool) -> Result<Vec<ApiKeySummary>, sqlx::Error> {
    sqlx::query_as(
        "SELECT k.id, k.name, k.key_prefix, k.role, k.user_id, u.username AS owner_username, \
                k.is_active, k.last_used_at, k.expires_at, k.created_at \
         FROM api_keys k \
         LEFT JOIN users u ON u.id = k.user_id \
         ORDER BY k.is_active DESC, k.created_at DESC, k.id DESC",
    )
    .fetch_all(pool)
    .await
}

pub async fn revoke_api_key(pool: &SqlitePool, key_id: i64) -> Result<bool, sqlx::Error> {
    let res = sqlx::query("UPDATE api_keys SET is_active = 0 WHERE id = ? AND is_active = 1")
        .bind(key_id)
        .execute(pool)
        .await?;
    Ok(res.rows_affected() > 0)
}

/// Authenticate a raw API key (`kd_...`) against `api_keys` joined with active `users`.
/// Effective privilege is capped at `min(api_key.role, owner.role)` so owner demotion
/// takes effect immediately.
pub async fn authenticate_api_key(
    pool: &SqlitePool,
    raw_key: &str,
) -> Result<Option<AuthenticatedUser>, sqlx::Error> {
    let hash = hash_api_key(raw_key);
    let row: Option<ApiKeyAuthRow> = sqlx::query_as(
        "SELECT k.id, k.name, k.role AS key_role, k.expires_at, \
                u.id AS user_id, u.username AS owner_username, u.role AS owner_role \
         FROM api_keys k \
         JOIN users u ON u.id = k.user_id \
         WHERE k.key_hash = ? AND k.is_active = 1 AND u.is_active = 1",
    )
    .bind(&hash)
    .fetch_optional(pool)
    .await?;

    let Some(found) = row else {
        return Ok(None);
    };

    if let Some(ref exp_str) = found.expires_at {
        let now_str = Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
        if exp_str.as_str() <= now_str.as_str() {
            return Ok(None);
        }
    }

    // Never allow a key to exceed its owner's current role level.
    let effective_role = if role_level(&found.key_role) <= role_level(&found.owner_role) {
        found.key_role
    } else {
        found.owner_role
    };

    let _ = sqlx::query("UPDATE api_keys SET last_used_at = datetime('now') WHERE id = ?")
        .bind(found.id)
        .execute(pool)
        .await;

    Ok(Some(AuthenticatedUser {
        id: found.user_id,
        username: format!("{} [key:{}]", found.owner_username, found.name),
        role: effective_role,
        source_link_id: None,
        is_api_key: true,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::db::connect_in_memory;
    use crate::database::models::{init_db, seed_super_admin};
    use axum::http::HeaderValue;

    #[test]
    fn extracts_bearer_and_x_api_key_headers_safely() {
        let mut h = HeaderMap::new();
        let (key, prefix, hash) = generate_api_key();
        assert!(key.starts_with("kd_"));
        assert_eq!(prefix.len(), 11);
        assert_eq!(hash.len(), 64);

        h.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {key}")).unwrap(),
        );
        assert_eq!(extract_api_key(&h).as_deref(), Some(key.as_str()));

        let mut h2 = HeaderMap::new();
        h2.insert("x-api-key", HeaderValue::from_str(&key).unwrap());
        assert_eq!(extract_api_key(&h2).as_deref(), Some(key.as_str()));

        let mut h3 = HeaderMap::new();
        h3.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer not-a-kd-token"),
        );
        assert_eq!(extract_api_key(&h3), None);
    }

    #[tokio::test]
    async fn api_key_lifecycle_expiry_role_cap_and_revocation() {
        let pool = connect_in_memory().await.unwrap();
        init_db(&pool).await.unwrap();
        seed_super_admin(&pool, "admin", "hash").await.unwrap();
        let admin_id: i64 = sqlx::query_scalar("SELECT id FROM users WHERE username = 'admin'")
            .fetch_one(&pool)
            .await
            .unwrap();

        let (summary, raw_key) = create_api_key(&pool, "StreamDeck", "moderator", admin_id, Some(30))
            .await
            .unwrap();
        assert_eq!(summary.name, "StreamDeck");
        assert_eq!(summary.role, "moderator");
        assert_eq!(summary.is_active, 1);

        let user = authenticate_api_key(&pool, &raw_key).await.unwrap().unwrap();
        assert_eq!(user.id, admin_id);
        assert_eq!(user.role, "moderator");
        assert!(user.username.contains("StreamDeck"));

        // Revoking immediately rejects subsequent auth
        assert!(revoke_api_key(&pool, summary.id).await.unwrap());
        assert!(authenticate_api_key(&pool, &raw_key).await.unwrap().is_none());

        // Expired key is rejected
        let (exp_summary, exp_key) = create_api_key(&pool, "OldBot", "guest", admin_id, Some(1))
            .await
            .unwrap();
        sqlx::query("UPDATE api_keys SET expires_at = '2000-01-01 00:00:00' WHERE id = ?")
            .bind(exp_summary.id)
            .execute(&pool)
            .await
            .unwrap();
        assert!(authenticate_api_key(&pool, &exp_key).await.unwrap().is_none());

        // Owner demotion caps key role immediately
        let (mod_sum, mod_key) = create_api_key(&pool, "AdminHook", "admin", admin_id, None)
            .await
            .unwrap();
        assert_eq!(mod_sum.role, "admin");
        sqlx::query("UPDATE users SET role = 'user' WHERE id = ?")
            .bind(admin_id)
            .execute(&pool)
            .await
            .unwrap();
        let capped = authenticate_api_key(&pool, &mod_key)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(capped.role, "user");
    }
}
