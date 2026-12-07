//! Database schema, idempotent migrations, seeding, and core row models.
//!
//! Mirrors `database/models.py` while keeping 100% SQLite schema compatibility
//! with existing `vban_bridge.db` files.

use serde::{Deserialize, Serialize};
use sqlx::{FromRow, SqlitePool};

const TABLES_SQL: &[&str] = &[
    r#"
    CREATE TABLE IF NOT EXISTS users (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        username TEXT UNIQUE NOT NULL,
        password_hash TEXT NOT NULL,
        role TEXT NOT NULL DEFAULT 'user' CHECK(role IN ('super_admin', 'admin', 'moderator', 'user', 'guest')),
        is_active INTEGER NOT NULL DEFAULT 1,
        source_link_id INTEGER,
        created_at TEXT NOT NULL DEFAULT (datetime('now')),
        FOREIGN KEY (source_link_id) REFERENCES access_links(id)
    );
    "#,
    r#"
    CREATE TABLE IF NOT EXISTS sessions (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        user_id INTEGER NOT NULL,
        token TEXT UNIQUE NOT NULL,
        ip_address TEXT,
        created_at TEXT NOT NULL DEFAULT (datetime('now')),
        expires_at TEXT NOT NULL,
        FOREIGN KEY (user_id) REFERENCES users(id)
    );
    "#,
    r#"
    CREATE TABLE IF NOT EXISTS access_links (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        token TEXT UNIQUE NOT NULL,
        created_by INTEGER NOT NULL,
        used_by INTEGER,
        created_at TEXT NOT NULL DEFAULT (datetime('now')),
        used_at TEXT,
        expires_at TEXT NOT NULL,
        is_used INTEGER NOT NULL DEFAULT 0,
        purpose TEXT NOT NULL DEFAULT 'all',
        allowed_role TEXT NOT NULL DEFAULT 'guest',
        can_request INTEGER NOT NULL DEFAULT 1,
        can_upload INTEGER NOT NULL DEFAULT 1,
        max_uses INTEGER NOT NULL DEFAULT 1,
        used_count INTEGER NOT NULL DEFAULT 0,
        per_ip_limit INTEGER NOT NULL DEFAULT 1,
        per_user_agent_limit INTEGER NOT NULL DEFAULT 1,
        per_user_limit INTEGER NOT NULL DEFAULT 1,
        quota_window_minutes INTEGER NOT NULL DEFAULT 60,
        cooldown_minutes INTEGER NOT NULL DEFAULT 0,
        max_uploads_per_window INTEGER NOT NULL DEFAULT 1,
        upload_window_minutes INTEGER NOT NULL DEFAULT 60,
        is_public INTEGER NOT NULL DEFAULT 0,
        FOREIGN KEY (created_by) REFERENCES users(id),
        FOREIGN KEY (used_by) REFERENCES users(id)
    );
    "#,
    r#"
    CREATE TABLE IF NOT EXISTS access_link_usage (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        link_id INTEGER NOT NULL,
        ip_address TEXT,
        user_agent_hash TEXT,
        used_at TEXT NOT NULL DEFAULT (datetime('now')),
        FOREIGN KEY (link_id) REFERENCES access_links(id)
    );
    "#,
    r#"
    CREATE TABLE IF NOT EXISTS invite_codes (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        code TEXT UNIQUE NOT NULL,
        created_by INTEGER NOT NULL,
        role TEXT NOT NULL DEFAULT 'guest',
        expires_at TEXT NOT NULL,
        max_uses INTEGER NOT NULL DEFAULT 1,
        used_count INTEGER NOT NULL DEFAULT 0,
        allow_uploads INTEGER NOT NULL DEFAULT 1,
        allow_urls INTEGER NOT NULL DEFAULT 1,
        is_active INTEGER NOT NULL DEFAULT 1,
        created_at TEXT NOT NULL DEFAULT (datetime('now')),
        FOREIGN KEY (created_by) REFERENCES users(id)
    );
    "#,
    r#"
    CREATE TABLE IF NOT EXISTS access_attempts (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        user_id INTEGER,
        ip_address TEXT,
        reason TEXT NOT NULL DEFAULT 'invalid_access',
        created_at TEXT NOT NULL DEFAULT (datetime('now'))
    );
    "#,
    r#"
    CREATE TABLE IF NOT EXISTS user_bans (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        user_id INTEGER,
        ip_address TEXT,
        reason TEXT NOT NULL DEFAULT 'security_violation',
        banned_until TEXT,
        is_active INTEGER NOT NULL DEFAULT 1,
        created_at TEXT NOT NULL DEFAULT (datetime('now'))
    );
    "#,
    r#"
    CREATE TABLE IF NOT EXISTS music_requests (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        user_id INTEGER,
        title TEXT NOT NULL,
        artist TEXT DEFAULT '',
        status TEXT NOT NULL DEFAULT 'pending' CHECK(status IN ('pending', 'approved', 'rejected', 'playing', 'played')),
        mp3_path TEXT,
        source_url TEXT,
        duration_seconds REAL NOT NULL DEFAULT 0,
        source_type TEXT NOT NULL DEFAULT 'text_request' CHECK(source_type IN ('upload', 'text_request')),
        created_at TEXT NOT NULL DEFAULT (datetime('now')),
        reviewed_by INTEGER,
        reviewed_at TEXT,
        reject_reason TEXT,
        is_looping INTEGER NOT NULL DEFAULT 0,
        thumbnail_url TEXT,
        loudness_lufs REAL,
        dedication TEXT DEFAULT '',
        priority INTEGER NOT NULL DEFAULT 0,
        FOREIGN KEY (user_id) REFERENCES users(id),
        FOREIGN KEY (reviewed_by) REFERENCES users(id)
    );
    "#,
    r#"
    CREATE TABLE IF NOT EXISTS audio_channels (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        name TEXT NOT NULL,
        source_ip TEXT NOT NULL,
        stream_name TEXT NOT NULL,
        dest_ip TEXT NOT NULL,
        dest_port INTEGER NOT NULL DEFAULT 6980,
        is_active INTEGER NOT NULL DEFAULT 1,
        created_by INTEGER,
        created_at TEXT NOT NULL DEFAULT (datetime('now')),
        FOREIGN KEY (created_by) REFERENCES users(id)
    );
    "#,
    r#"
    CREATE TABLE IF NOT EXISTS audit_log (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        user_id INTEGER,
        action TEXT NOT NULL,
        details TEXT,
        ip_address TEXT,
        category TEXT NOT NULL DEFAULT 'system',
        request_method TEXT,
        request_path TEXT,
        user_agent TEXT,
        timestamp TEXT NOT NULL DEFAULT (datetime('now')),
        FOREIGN KEY (user_id) REFERENCES users(id)
    );
    "#,
    r#"
    CREATE TABLE IF NOT EXISTS request_votes (
        request_id INTEGER NOT NULL,
        user_id INTEGER NOT NULL,
        created_at TEXT NOT NULL DEFAULT (datetime('now')),
        PRIMARY KEY (request_id, user_id),
        FOREIGN KEY (request_id) REFERENCES music_requests(id) ON DELETE CASCADE,
        FOREIGN KEY (user_id) REFERENCES users(id) ON DELETE CASCADE
    );
    "#,
    r#"
    CREATE TABLE IF NOT EXISTS station_settings (
        key TEXT PRIMARY KEY,
        value TEXT NOT NULL,
        updated_at TEXT NOT NULL DEFAULT (datetime('now'))
    );
    "#,
];

const MIGRATION_ALTERS: &[&str] = &[
    "ALTER TABLE audit_log ADD COLUMN category TEXT NOT NULL DEFAULT 'system'",
    "ALTER TABLE audit_log ADD COLUMN request_method TEXT",
    "ALTER TABLE audit_log ADD COLUMN request_path TEXT",
    "ALTER TABLE audit_log ADD COLUMN user_agent TEXT",
    "ALTER TABLE music_requests ADD COLUMN thumbnail_url TEXT",
    "ALTER TABLE music_requests ADD COLUMN source_url TEXT",
    "ALTER TABLE access_links ADD COLUMN purpose TEXT NOT NULL DEFAULT 'login'",
    "ALTER TABLE access_links ADD COLUMN allowed_role TEXT NOT NULL DEFAULT 'guest'",
    "ALTER TABLE access_links ADD COLUMN max_uses INTEGER NOT NULL DEFAULT 1",
    "ALTER TABLE access_links ADD COLUMN used_count INTEGER NOT NULL DEFAULT 0",
    "ALTER TABLE access_links ADD COLUMN per_ip_limit INTEGER NOT NULL DEFAULT 1",
    "ALTER TABLE access_links ADD COLUMN per_user_agent_limit INTEGER NOT NULL DEFAULT 1",
    "ALTER TABLE access_links ADD COLUMN per_user_limit INTEGER NOT NULL DEFAULT 1",
    "ALTER TABLE access_links ADD COLUMN quota_window_minutes INTEGER NOT NULL DEFAULT 60",
    "ALTER TABLE access_links ADD COLUMN cooldown_minutes INTEGER NOT NULL DEFAULT 0",
    "ALTER TABLE access_links ADD COLUMN max_uploads_per_window INTEGER NOT NULL DEFAULT 1",
    "ALTER TABLE access_links ADD COLUMN upload_window_minutes INTEGER NOT NULL DEFAULT 60",
    "ALTER TABLE access_links ADD COLUMN is_public INTEGER NOT NULL DEFAULT 0",
    "ALTER TABLE access_links ADD COLUMN can_request INTEGER NOT NULL DEFAULT 1",
    "ALTER TABLE users ADD COLUMN source_link_id INTEGER",
    "ALTER TABLE music_requests ADD COLUMN duration_seconds REAL NOT NULL DEFAULT 0",
    "ALTER TABLE music_requests ADD COLUMN loudness_lufs REAL",
    "ALTER TABLE music_requests ADD COLUMN dedication TEXT DEFAULT ''",
    "ALTER TABLE music_requests ADD COLUMN priority INTEGER NOT NULL DEFAULT 0",
];

#[allow(dead_code)]
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct UserRow {
    pub id: i64,
    pub username: String,
    pub password_hash: String,
    pub role: String,
    pub is_active: i64,
    pub source_link_id: Option<i64>,
    pub created_at: String,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct AuditLogRow {
    pub id: i64,
    pub user_id: Option<i64>,
    pub action: String,
    pub details: Option<String>,
    pub ip_address: Option<String>,
    pub category: String,
    pub request_method: Option<String>,
    pub request_path: Option<String>,
    pub user_agent: Option<String>,
    pub timestamp: String,
}

/// Initialize all tables, indexes, and idempotent schema migrations.
pub async fn init_db(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    for sql in TABLES_SQL {
        sqlx::query(sql).execute(pool).await?;
    }

    for stmt in MIGRATION_ALTERS {
        // Columns may already exist in databases created with the current schema.
        let _ = sqlx::query(stmt).execute(pool).await;
    }

    // Backfill legacy login-only links once when adding `can_upload` to an older DB.
    if sqlx::query("ALTER TABLE access_links ADD COLUMN can_upload INTEGER NOT NULL DEFAULT 1")
        .execute(pool)
        .await
        .is_ok()
    {
        let _ = sqlx::query("UPDATE access_links SET can_upload = 0 WHERE purpose = 'login'")
            .execute(pool)
            .await;
    }

    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_audit_log_category_timestamp ON audit_log(category, timestamp)",
    )
    .execute(pool)
    .await?;

    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_request_votes_request_id ON request_votes(request_id)",
    )
    .execute(pool)
    .await?;

    sqlx::query(
        r#"UPDATE audit_log SET category = CASE
               WHEN action LIKE '%ban%' OR action LIKE '%rate_limit%' OR action LIKE '%security%' THEN 'security'
               WHEN action LIKE '%login%' OR action LIKE '%failed_access%' OR action LIKE '%invalid_code%' THEN 'authentication'
               WHEN action LIKE '%link%' OR action LIKE '%invite%' THEN 'access'
               WHEN action LIKE '%request%' OR action LIKE '%upload%' OR action LIKE '%download%' OR action LIKE '%play%' OR action LIKE '%stop%' THEN 'media'
               WHEN action LIKE '%user%' OR action LIKE '%role%' OR action LIKE '%password%' THEN 'administration'
               ELSE 'system'
           END WHERE category = 'system'"#,
    )
    .execute(pool)
    .await?;

    Ok(())
}

/// Seed the super admin user if absent, or update credentials/role to match config.
pub async fn seed_super_admin(
    pool: &SqlitePool,
    username: &str,
    password_hash: &str,
) -> Result<(), sqlx::Error> {
    let clean_username = username.trim();
    let existing_id: Option<i64> =
        sqlx::query_scalar("SELECT id FROM users WHERE LOWER(username) = LOWER(?)")
            .bind(clean_username)
            .fetch_optional(pool)
            .await?;

    match existing_id {
        None => {
            sqlx::query(
                "INSERT INTO users (username, password_hash, role, is_active) VALUES (?, ?, 'super_admin', 1)",
            )
            .bind(clean_username)
            .bind(password_hash)
            .execute(pool)
            .await?;
        }
        Some(user_id) => {
            sqlx::query(
                "UPDATE users SET username = ?, password_hash = ?, is_active = 1, role = 'super_admin' WHERE id = ?",
            )
            .bind(clean_username)
            .bind(password_hash)
            .bind(user_id)
            .execute(pool)
            .await?;
        }
    }

    Ok(())
}

/// Group audit actions into categories useful for admin filtering.
pub fn get_audit_category(action: &str) -> &'static str {
    let action_name = action.to_lowercase();
    if ["ban", "rate_limit", "security", "suspicious"]
        .iter()
        .any(|term| action_name.contains(term))
    {
        return "security";
    }
    if ["login", "authentication", "failed_access", "invalid_code"]
        .iter()
        .any(|term| action_name.contains(term))
    {
        return "authentication";
    }
    if ["link", "invite"]
        .iter()
        .any(|term| action_name.contains(term))
    {
        return "access";
    }
    if ["request", "upload", "download", "play", "stop"]
        .iter()
        .any(|term| action_name.contains(term))
    {
        return "media";
    }
    if ["user", "role", "password"]
        .iter()
        .any(|term| action_name.contains(term))
    {
        return "administration";
    }
    "system"
}

/// Insert a categorized audit log entry with optional HTTP request context.
#[allow(clippy::too_many_arguments)]
pub async fn add_audit_log(
    pool: &SqlitePool,
    user_id: Option<i64>,
    action: &str,
    details: Option<&str>,
    ip_address: Option<&str>,
    category: Option<&str>,
    request_method: Option<&str>,
    request_path: Option<&str>,
    user_agent: Option<&str>,
) -> Result<(), sqlx::Error> {
    let resolved_category = category.unwrap_or_else(|| get_audit_category(action));
    sqlx::query(
        "INSERT INTO audit_log (user_id, action, details, ip_address, category, request_method, request_path, user_agent) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(user_id)
    .bind(action)
    .bind(details)
    .bind(ip_address)
    .bind(resolved_category)
    .bind(request_method)
    .bind(request_path)
    .bind(user_agent)
    .execute(pool)
    .await?;

    Ok(())
}

/// Persistent station moderation rules, content filters, and Auto-DJ settings.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StationRules {
    pub auto_approve: bool,
    pub auto_dj_enabled: bool,
    pub max_duration_secs: i64,
    pub duplicate_window_minutes: i64,
    pub blocked_keywords: Vec<String>,
}

impl Default for StationRules {
    fn default() -> Self {
        Self {
            auto_approve: false,
            auto_dj_enabled: false,
            max_duration_secs: 600,
            duplicate_window_minutes: 60,
            blocked_keywords: Vec::new(),
        }
    }
}

impl StationRules {
    pub fn normalized(mut self) -> Self {
        self.max_duration_secs = self.max_duration_secs.clamp(0, 7200);
        self.duplicate_window_minutes = self.duplicate_window_minutes.clamp(0, 1440);
        let mut seen = std::collections::HashSet::new();
        self.blocked_keywords = self
            .blocked_keywords
            .into_iter()
            .map(|k| k.trim().chars().take(64).collect::<String>())
            .filter(|k| !k.is_empty())
            .filter(|k| seen.insert(k.to_lowercase()))
            .take(100)
            .collect();
        self
    }

    /// Return the first blocked keyword matched case-insensitively in any of `fields`.
    pub fn matching_blocked_keyword(&self, fields: &[&str]) -> Option<&str> {
        for kw in &self.blocked_keywords {
            let needle = kw.to_lowercase();
            if needle.is_empty() {
                continue;
            }
            if fields
                .iter()
                .any(|f| !f.is_empty() && f.to_lowercase().contains(&needle))
            {
                return Some(kw.as_str());
            }
        }
        None
    }

    pub fn exceeds_max_duration(&self, duration_seconds: f64) -> bool {
        self.max_duration_secs > 0
            && duration_seconds.is_finite()
            && duration_seconds > self.max_duration_secs as f64
    }
}

pub async fn load_station_rules(pool: &SqlitePool) -> StationRules {
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT key, value FROM station_settings")
            .fetch_all(pool)
            .await
            .unwrap_or_default();

    let mut rules = StationRules::default();
    for (k, v) in rows {
        match k.as_str() {
            "auto_approve" => rules.auto_approve = v == "1" || v.eq_ignore_ascii_case("true"),
            "auto_dj_enabled" => rules.auto_dj_enabled = v == "1" || v.eq_ignore_ascii_case("true"),
            "max_duration_secs" => {
                if let Ok(n) = v.parse::<i64>() {
                    rules.max_duration_secs = n;
                }
            }
            "duplicate_window_minutes" => {
                if let Ok(n) = v.parse::<i64>() {
                    rules.duplicate_window_minutes = n;
                }
            }
            "blocked_keywords" => {
                if let Ok(list) = serde_json::from_str::<Vec<String>>(&v) {
                    rules.blocked_keywords = list;
                }
            }
            _ => {}
        }
    }
    rules.normalized()
}

pub async fn save_station_rules(
    pool: &SqlitePool,
    rules: &StationRules,
) -> Result<StationRules, sqlx::Error> {
    let clean = rules.clone().normalized();
    let blocked_json = serde_json::to_string(&clean.blocked_keywords).unwrap_or_else(|_| "[]".to_string());
    let pairs: [(&str, String); 5] = [
        ("auto_approve", if clean.auto_approve { "1" } else { "0" }.to_string()),
        ("auto_dj_enabled", if clean.auto_dj_enabled { "1" } else { "0" }.to_string()),
        ("max_duration_secs", clean.max_duration_secs.to_string()),
        ("duplicate_window_minutes", clean.duplicate_window_minutes.to_string()),
        ("blocked_keywords", blocked_json),
    ];
    for (key, val) in pairs {
        sqlx::query(
            "INSERT INTO station_settings (key, value, updated_at) VALUES (?, ?, datetime('now')) \
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = datetime('now')",
        )
        .bind(key)
        .bind(val)
        .execute(pool)
        .await?;
    }
    Ok(clean)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::db::connect_in_memory;

    #[tokio::test]
    async fn init_db_and_seed_super_admin_works() {
        let pool = connect_in_memory().await.unwrap();
        init_db(&pool).await.unwrap();
        // Calling init_db twice must remain idempotent
        init_db(&pool).await.unwrap();

        seed_super_admin(&pool, "  AdminUser  ", "$2b$12$examplehash1")
            .await
            .unwrap();

        let user: UserRow =
            sqlx::query_as("SELECT * FROM users WHERE LOWER(username) = LOWER(?)")
                .bind("adminuser")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(user.username, "AdminUser");
        assert_eq!(user.role, "super_admin");
        assert_eq!(user.is_active, 1);
        assert_eq!(user.password_hash, "$2b$12$examplehash1");

        // Re-seeding updates existing user rather than inserting a duplicate
        seed_super_admin(&pool, "AdminUser", "$2b$12$examplehash2")
            .await
            .unwrap();
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 1);

        let updated_hash: String =
            sqlx::query_scalar("SELECT password_hash FROM users WHERE id = ?")
                .bind(user.id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(updated_hash, "$2b$12$examplehash2");
    }

    #[tokio::test]
    async fn audit_log_categorizes_and_inserts() {
        assert_eq!(get_audit_category("rate_limit"), "security");
        assert_eq!(get_audit_category("failed_login"), "authentication");
        assert_eq!(get_audit_category("create_invite"), "access");
        assert_eq!(get_audit_category("play_request"), "media");
        assert_eq!(get_audit_category("change_user_role"), "administration");
        assert_eq!(get_audit_category("server_start"), "system");

        let pool = connect_in_memory().await.unwrap();
        init_db(&pool).await.unwrap();

        add_audit_log(
            &pool,
            None,
            "rate_limit",
            Some("Too many requests"),
            Some("203.0.113.10"),
            None,
            Some("POST"),
            Some("/login"),
            Some("TestAgent/1.0"),
        )
        .await
        .unwrap();

        let row: AuditLogRow = sqlx::query_as("SELECT * FROM audit_log LIMIT 1")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(row.category, "security");
        assert_eq!(row.ip_address.as_deref(), Some("203.0.113.10"));
        assert_eq!(row.request_method.as_deref(), Some("POST"));
    }
}
