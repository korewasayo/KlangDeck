//! Database schema, versioned SQLx migrations, seeding, station rules, and core row models.

use serde::{Deserialize, Serialize};
use sqlx::{FromRow, Row, SqlitePool};
use std::collections::HashSet;

/// Legacy column backfills applied strictly via `PRAGMA table_info` inspection
/// ONLY when upgrading a pre-migration database that predates `_sqlx_migrations`.
const LEGACY_COLUMN_BACKFILLS: &[(&str, &str, &str)] = &[
    (
        "audit_log",
        "category",
        "ALTER TABLE audit_log ADD COLUMN category TEXT NOT NULL DEFAULT 'system'",
    ),
    (
        "audit_log",
        "request_method",
        "ALTER TABLE audit_log ADD COLUMN request_method TEXT",
    ),
    (
        "audit_log",
        "request_path",
        "ALTER TABLE audit_log ADD COLUMN request_path TEXT",
    ),
    (
        "audit_log",
        "user_agent",
        "ALTER TABLE audit_log ADD COLUMN user_agent TEXT",
    ),
    (
        "music_requests",
        "thumbnail_url",
        "ALTER TABLE music_requests ADD COLUMN thumbnail_url TEXT",
    ),
    (
        "music_requests",
        "source_url",
        "ALTER TABLE music_requests ADD COLUMN source_url TEXT",
    ),
    (
        "music_requests",
        "duration_seconds",
        "ALTER TABLE music_requests ADD COLUMN duration_seconds REAL NOT NULL DEFAULT 0",
    ),
    (
        "music_requests",
        "loudness_lufs",
        "ALTER TABLE music_requests ADD COLUMN loudness_lufs REAL",
    ),
    (
        "music_requests",
        "dedication",
        "ALTER TABLE music_requests ADD COLUMN dedication TEXT DEFAULT ''",
    ),
    (
        "music_requests",
        "priority",
        "ALTER TABLE music_requests ADD COLUMN priority INTEGER NOT NULL DEFAULT 0",
    ),
    (
        "access_links",
        "purpose",
        "ALTER TABLE access_links ADD COLUMN purpose TEXT NOT NULL DEFAULT 'login'",
    ),
    (
        "access_links",
        "allowed_role",
        "ALTER TABLE access_links ADD COLUMN allowed_role TEXT NOT NULL DEFAULT 'guest'",
    ),
    (
        "access_links",
        "max_uses",
        "ALTER TABLE access_links ADD COLUMN max_uses INTEGER NOT NULL DEFAULT 1",
    ),
    (
        "access_links",
        "used_count",
        "ALTER TABLE access_links ADD COLUMN used_count INTEGER NOT NULL DEFAULT 0",
    ),
    (
        "access_links",
        "per_ip_limit",
        "ALTER TABLE access_links ADD COLUMN per_ip_limit INTEGER NOT NULL DEFAULT 1",
    ),
    (
        "access_links",
        "per_user_agent_limit",
        "ALTER TABLE access_links ADD COLUMN per_user_agent_limit INTEGER NOT NULL DEFAULT 1",
    ),
    (
        "access_links",
        "per_user_limit",
        "ALTER TABLE access_links ADD COLUMN per_user_limit INTEGER NOT NULL DEFAULT 1",
    ),
    (
        "access_links",
        "quota_window_minutes",
        "ALTER TABLE access_links ADD COLUMN quota_window_minutes INTEGER NOT NULL DEFAULT 60",
    ),
    (
        "access_links",
        "cooldown_minutes",
        "ALTER TABLE access_links ADD COLUMN cooldown_minutes INTEGER NOT NULL DEFAULT 0",
    ),
    (
        "access_links",
        "max_uploads_per_window",
        "ALTER TABLE access_links ADD COLUMN max_uploads_per_window INTEGER NOT NULL DEFAULT 1",
    ),
    (
        "access_links",
        "upload_window_minutes",
        "ALTER TABLE access_links ADD COLUMN upload_window_minutes INTEGER NOT NULL DEFAULT 60",
    ),
    (
        "access_links",
        "is_public",
        "ALTER TABLE access_links ADD COLUMN is_public INTEGER NOT NULL DEFAULT 0",
    ),
    (
        "access_links",
        "can_request",
        "ALTER TABLE access_links ADD COLUMN can_request INTEGER NOT NULL DEFAULT 1",
    ),
    (
        "users",
        "source_link_id",
        "ALTER TABLE users ADD COLUMN source_link_id INTEGER",
    ),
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

async fn table_columns(pool: &SqlitePool, table: &str) -> Result<HashSet<String>, sqlx::Error> {
    let pragma = format!("PRAGMA table_info({table})");
    let rows = sqlx::query(&pragma).fetch_all(pool).await?;
    let mut cols = HashSet::with_capacity(rows.len());
    for row in rows {
        let name: String = row.try_get("name")?;
        cols.insert(name);
    }
    Ok(cols)
}

/// Upgrade databases created before versioned SQLx migrations were introduced.
/// Inspects existing columns via `PRAGMA table_info` so real SQL errors are never swallowed.
async fn upgrade_legacy_pre_migration_db(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    let has_migrations_table: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = '_sqlx_migrations'",
    )
    .fetch_one(pool)
    .await?;
    if has_migrations_table > 0 {
        return Ok(());
    }

    let mut column_cache: std::collections::HashMap<&str, HashSet<String>> =
        std::collections::HashMap::new();
    for table in ["users", "access_links", "music_requests", "audit_log"] {
        let cols = table_columns(pool, table).await?;
        if !cols.is_empty() {
            column_cache.insert(table, cols);
        }
    }

    // Fresh empty database: let versioned migrations create all tables cleanly.
    if column_cache.is_empty() {
        return Ok(());
    }

    for (table, column, alter_sql) in LEGACY_COLUMN_BACKFILLS {
        if let Some(cols) = column_cache.get_mut(table) {
            if !cols.contains(*column) {
                sqlx::query(alter_sql).execute(pool).await?;
                cols.insert((*column).to_string());
            }
        }
    }

    if let Some(cols) = column_cache.get_mut("access_links") {
        if !cols.contains("can_upload") {
            sqlx::query("ALTER TABLE access_links ADD COLUMN can_upload INTEGER NOT NULL DEFAULT 1")
                .execute(pool)
                .await?;
            sqlx::query("UPDATE access_links SET can_upload = 0 WHERE purpose = 'login'")
                .execute(pool)
                .await?;
            cols.insert("can_upload".to_string());
        }
    }

    Ok(())
}

/// Initialize the database schema using versioned SQLx migrations (`migrations/`).
pub async fn init_db(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    upgrade_legacy_pre_migration_db(pool).await?;
    sqlx::migrate!("./migrations").run(pool).await?;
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
    #[serde(default)]
    pub artist_cooldown_minutes: i64,
    #[serde(default)]
    pub auto_dj_playlist_id: Option<i64>,
    pub blocked_keywords: Vec<String>,
    #[serde(default)]
    pub library_max_mb: i64,
    #[serde(default)]
    pub skip_vote_threshold: i64,
}

impl Default for StationRules {
    fn default() -> Self {
        Self {
            auto_approve: false,
            auto_dj_enabled: false,
            max_duration_secs: 600,
            duplicate_window_minutes: 60,
            artist_cooldown_minutes: 0,
            auto_dj_playlist_id: None,
            blocked_keywords: Vec::new(),
            library_max_mb: 0,
            skip_vote_threshold: 0,
        }
    }
}

impl StationRules {
    pub fn normalized(mut self) -> Self {
        self.max_duration_secs = self.max_duration_secs.clamp(0, 7200);
        self.duplicate_window_minutes = self.duplicate_window_minutes.clamp(0, 1440);
        self.artist_cooldown_minutes = self.artist_cooldown_minutes.clamp(0, 1440);
        self.auto_dj_playlist_id = self.auto_dj_playlist_id.filter(|id| *id > 0);
        self.library_max_mb = self.library_max_mb.clamp(0, 1_048_576);
        self.skip_vote_threshold = self.skip_vote_threshold.clamp(0, 100);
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
            "artist_cooldown_minutes" => {
                if let Ok(n) = v.parse::<i64>() {
                    rules.artist_cooldown_minutes = n;
                }
            }
            "auto_dj_playlist_id" => {
                let trimmed = v.trim();
                if trimmed.is_empty() {
                    rules.auto_dj_playlist_id = None;
                } else if let Ok(n) = trimmed.parse::<i64>() {
                    rules.auto_dj_playlist_id = if n > 0 { Some(n) } else { None };
                }
            }
            "blocked_keywords" => {
                if let Ok(list) = serde_json::from_str::<Vec<String>>(&v) {
                    rules.blocked_keywords = list;
                }
            }
            "library_max_mb" => {
                if let Ok(n) = v.parse::<i64>() {
                    rules.library_max_mb = n;
                }
            }
            "skip_vote_threshold" => {
                if let Ok(n) = v.parse::<i64>() {
                    rules.skip_vote_threshold = n;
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
    let pairs: [(&str, String); 9] = [
        ("auto_approve", if clean.auto_approve { "1" } else { "0" }.to_string()),
        ("auto_dj_enabled", if clean.auto_dj_enabled { "1" } else { "0" }.to_string()),
        ("max_duration_secs", clean.max_duration_secs.to_string()),
        ("duplicate_window_minutes", clean.duplicate_window_minutes.to_string()),
        ("artist_cooldown_minutes", clean.artist_cooldown_minutes.to_string()),
        (
            "auto_dj_playlist_id",
            clean
                .auto_dj_playlist_id
                .map(|id| id.to_string())
                .unwrap_or_default(),
        ),
        ("blocked_keywords", blocked_json),
        ("library_max_mb", clean.library_max_mb.to_string()),
        ("skip_vote_threshold", clean.skip_vote_threshold.to_string()),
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

/// Runtime-configurable station settings persisted in `station_settings` (with `.env` defaults).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RuntimeSettings {
    pub session_timeout_minutes: i64,
    pub link_expiry_minutes: i64,
    pub max_requests_per_minute: usize,
    pub dj_stream_name: String,
    pub music_stream_name: String,
    pub loudness_normalize: bool,
    pub loudness_target_lufs: f64,
    pub crossfade_secs: f32,
    pub auto_duck_enabled: bool,
    pub auto_duck_db: f32,
    pub auto_duck_threshold_db: f32,
    pub dj_mix_into_music: bool,
    #[serde(default)]
    pub eq_enabled: bool,
    #[serde(default)]
    pub eq_low_db: f32,
    #[serde(default)]
    pub eq_mid_db: f32,
    #[serde(default)]
    pub eq_high_db: f32,
    #[serde(default = "default_rt_limiter_enabled")]
    pub limiter_enabled: bool,
    #[serde(default = "default_rt_limiter_ceiling_db")]
    pub limiter_ceiling_db: f32,
    #[serde(default = "default_rt_silence_detect_enabled")]
    pub silence_detect_enabled: bool,
    #[serde(default = "default_rt_silence_threshold_db")]
    pub silence_threshold_db: f32,
    #[serde(default = "default_rt_silence_timeout_secs")]
    pub silence_timeout_secs: u32,
}

fn default_rt_limiter_enabled() -> bool {
    true
}

fn default_rt_limiter_ceiling_db() -> f32 {
    -0.5
}

fn default_rt_silence_detect_enabled() -> bool {
    true
}

fn default_rt_silence_threshold_db() -> f32 {
    -55.0
}

fn default_rt_silence_timeout_secs() -> u32 {
    15
}

impl RuntimeSettings {
    pub fn from_app_config(cfg: &crate::config::AppConfig) -> Self {
        Self {
            session_timeout_minutes: cfg.session_timeout_minutes,
            link_expiry_minutes: cfg.link_expiry_minutes,
            max_requests_per_minute: cfg.max_requests_per_minute,
            dj_stream_name: cfg.dj_stream_name.clone(),
            music_stream_name: cfg.music_stream_name.clone(),
            loudness_normalize: cfg.loudness_normalize,
            loudness_target_lufs: cfg.loudness_target_lufs,
            crossfade_secs: cfg.crossfade_secs,
            auto_duck_enabled: cfg.auto_duck_enabled,
            auto_duck_db: cfg.auto_duck_db,
            auto_duck_threshold_db: cfg.auto_duck_threshold_db,
            dj_mix_into_music: cfg.dj_mix_into_music,
            eq_enabled: false,
            eq_low_db: 0.0,
            eq_mid_db: 0.0,
            eq_high_db: 0.0,
            limiter_enabled: true,
            limiter_ceiling_db: -0.5,
            silence_detect_enabled: true,
            silence_threshold_db: -55.0,
            silence_timeout_secs: 15,
        }
        .normalized()
    }

    pub fn normalized(mut self) -> Self {
        self.session_timeout_minutes = self.session_timeout_minutes.clamp(5, 10_080);
        self.link_expiry_minutes = self.link_expiry_minutes.clamp(1, 43_200);
        self.max_requests_per_minute = self.max_requests_per_minute.clamp(10, 10_000);
        self.dj_stream_name = sanitize_vban_stream_label(&self.dj_stream_name, "DJLive");
        self.music_stream_name = sanitize_vban_stream_label(&self.music_stream_name, "CableAS1");
        self.loudness_target_lufs = if self.loudness_target_lufs.is_finite() {
            self.loudness_target_lufs.clamp(-30.0, -5.0)
        } else {
            -14.0
        };
        self.crossfade_secs = if self.crossfade_secs.is_finite() {
            self.crossfade_secs.clamp(0.0, 10.0)
        } else {
            2.0
        };
        self.auto_duck_db = if self.auto_duck_db.is_finite() {
            self.auto_duck_db.clamp(-30.0, 0.0)
        } else {
            -12.0
        };
        self.auto_duck_threshold_db = if self.auto_duck_threshold_db.is_finite() {
            self.auto_duck_threshold_db.clamp(-60.0, -6.0)
        } else {
            -36.0
        };
        self.eq_low_db = if self.eq_low_db.is_finite() {
            self.eq_low_db.clamp(-12.0, 12.0)
        } else {
            0.0
        };
        self.eq_mid_db = if self.eq_mid_db.is_finite() {
            self.eq_mid_db.clamp(-12.0, 12.0)
        } else {
            0.0
        };
        self.eq_high_db = if self.eq_high_db.is_finite() {
            self.eq_high_db.clamp(-12.0, 12.0)
        } else {
            0.0
        };
        self.limiter_ceiling_db = if self.limiter_ceiling_db.is_finite() {
            self.limiter_ceiling_db.clamp(-6.0, -0.1)
        } else {
            -0.5
        };
        self.silence_threshold_db = if self.silence_threshold_db.is_finite() {
            self.silence_threshold_db.clamp(-70.0, -30.0)
        } else {
            -55.0
        };
        self.silence_timeout_secs = self.silence_timeout_secs.clamp(5, 120);
        self
    }
}

fn sanitize_vban_stream_label(raw: &str, fallback: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .filter(|c| c.is_ascii_graphic() || *c == ' ')
        .take(16)
        .collect();
    if cleaned.is_empty() || cleaned.contains("::") {
        fallback.to_string()
    } else {
        cleaned
    }
}

pub async fn load_runtime_settings(
    pool: &SqlitePool,
    cfg: &crate::config::AppConfig,
) -> RuntimeSettings {
    let mut settings = RuntimeSettings::from_app_config(cfg);
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT key, value FROM station_settings WHERE key LIKE 'rt_%'")
            .fetch_all(pool)
            .await
            .unwrap_or_default();

    for (k, v) in rows {
        match k.as_str() {
            "rt_session_timeout_minutes" => {
                if let Ok(n) = v.parse::<i64>() {
                    settings.session_timeout_minutes = n;
                }
            }
            "rt_link_expiry_minutes" => {
                if let Ok(n) = v.parse::<i64>() {
                    settings.link_expiry_minutes = n;
                }
            }
            "rt_max_requests_per_minute" => {
                if let Ok(n) = v.parse::<usize>() {
                    settings.max_requests_per_minute = n;
                }
            }
            "rt_dj_stream_name" => settings.dj_stream_name = v,
            "rt_music_stream_name" => settings.music_stream_name = v,
            "rt_loudness_normalize" => {
                settings.loudness_normalize = v == "1" || v.eq_ignore_ascii_case("true");
            }
            "rt_loudness_target_lufs" => {
                if let Ok(n) = v.parse::<f64>() {
                    settings.loudness_target_lufs = n;
                }
            }
            "rt_crossfade_secs" => {
                if let Ok(n) = v.parse::<f32>() {
                    settings.crossfade_secs = n;
                }
            }
            "rt_auto_duck_enabled" => {
                settings.auto_duck_enabled = v == "1" || v.eq_ignore_ascii_case("true");
            }
            "rt_auto_duck_db" => {
                if let Ok(n) = v.parse::<f32>() {
                    settings.auto_duck_db = n;
                }
            }
            "rt_auto_duck_threshold_db" => {
                if let Ok(n) = v.parse::<f32>() {
                    settings.auto_duck_threshold_db = n;
                }
            }
            "rt_dj_mix_into_music" => {
                settings.dj_mix_into_music = v == "1" || v.eq_ignore_ascii_case("true");
            }
            "rt_eq_enabled" => {
                settings.eq_enabled = v == "1" || v.eq_ignore_ascii_case("true");
            }
            "rt_eq_low_db" => {
                if let Ok(n) = v.parse::<f32>() {
                    settings.eq_low_db = n;
                }
            }
            "rt_eq_mid_db" => {
                if let Ok(n) = v.parse::<f32>() {
                    settings.eq_mid_db = n;
                }
            }
            "rt_eq_high_db" => {
                if let Ok(n) = v.parse::<f32>() {
                    settings.eq_high_db = n;
                }
            }
            "rt_limiter_enabled" => {
                settings.limiter_enabled = v == "1" || v.eq_ignore_ascii_case("true");
            }
            "rt_limiter_ceiling_db" => {
                if let Ok(n) = v.parse::<f32>() {
                    settings.limiter_ceiling_db = n;
                }
            }
            "rt_silence_detect_enabled" => {
                settings.silence_detect_enabled = v == "1" || v.eq_ignore_ascii_case("true");
            }
            "rt_silence_threshold_db" => {
                if let Ok(n) = v.parse::<f32>() {
                    settings.silence_threshold_db = n;
                }
            }
            "rt_silence_timeout_secs" => {
                if let Ok(n) = v.parse::<u32>() {
                    settings.silence_timeout_secs = n;
                }
            }
            _ => {}
        }
    }
    settings.normalized()
}

pub async fn save_runtime_settings(
    pool: &SqlitePool,
    settings: &RuntimeSettings,
) -> Result<RuntimeSettings, sqlx::Error> {
    let clean = settings.clone().normalized();
    let pairs: [(&str, String); 21] = [
        (
            "rt_session_timeout_minutes",
            clean.session_timeout_minutes.to_string(),
        ),
        ("rt_link_expiry_minutes", clean.link_expiry_minutes.to_string()),
        (
            "rt_max_requests_per_minute",
            clean.max_requests_per_minute.to_string(),
        ),
        ("rt_dj_stream_name", clean.dj_stream_name.clone()),
        ("rt_music_stream_name", clean.music_stream_name.clone()),
        (
            "rt_loudness_normalize",
            if clean.loudness_normalize { "1" } else { "0" }.to_string(),
        ),
        (
            "rt_loudness_target_lufs",
            format!("{:.2}", clean.loudness_target_lufs),
        ),
        ("rt_crossfade_secs", format!("{:.2}", clean.crossfade_secs)),
        (
            "rt_auto_duck_enabled",
            if clean.auto_duck_enabled { "1" } else { "0" }.to_string(),
        ),
        ("rt_auto_duck_db", format!("{:.2}", clean.auto_duck_db)),
        (
            "rt_auto_duck_threshold_db",
            format!("{:.2}", clean.auto_duck_threshold_db),
        ),
        (
            "rt_dj_mix_into_music",
            if clean.dj_mix_into_music { "1" } else { "0" }.to_string(),
        ),
        (
            "rt_eq_enabled",
            if clean.eq_enabled { "1" } else { "0" }.to_string(),
        ),
        ("rt_eq_low_db", format!("{:.2}", clean.eq_low_db)),
        ("rt_eq_mid_db", format!("{:.2}", clean.eq_mid_db)),
        ("rt_eq_high_db", format!("{:.2}", clean.eq_high_db)),
        (
            "rt_limiter_enabled",
            if clean.limiter_enabled { "1" } else { "0" }.to_string(),
        ),
        (
            "rt_limiter_ceiling_db",
            format!("{:.2}", clean.limiter_ceiling_db),
        ),
        (
            "rt_silence_detect_enabled",
            if clean.silence_detect_enabled { "1" } else { "0" }.to_string(),
        ),
        (
            "rt_silence_threshold_db",
            format!("{:.2}", clean.silence_threshold_db),
        ),
        (
            "rt_silence_timeout_secs",
            clean.silence_timeout_secs.to_string(),
        ),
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

    #[tokio::test]
    async fn versioned_migrations_record_history_and_upgrade_legacy_db() {
        let pool = connect_in_memory().await.unwrap();

        // Simulate a legacy pre-migration database lacking newer columns and `_sqlx_migrations`
        sqlx::query(
            "CREATE TABLE users (id INTEGER PRIMARY KEY AUTOINCREMENT, username TEXT UNIQUE NOT NULL, password_hash TEXT NOT NULL, role TEXT NOT NULL DEFAULT 'user', is_active INTEGER NOT NULL DEFAULT 1, created_at TEXT NOT NULL DEFAULT (datetime('now')))",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "CREATE TABLE access_links (id INTEGER PRIMARY KEY AUTOINCREMENT, token TEXT UNIQUE NOT NULL, created_by INTEGER NOT NULL, used_by INTEGER, created_at TEXT NOT NULL DEFAULT (datetime('now')), used_at TEXT, expires_at TEXT NOT NULL, is_used INTEGER NOT NULL DEFAULT 0, purpose TEXT NOT NULL DEFAULT 'login')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "CREATE TABLE music_requests (id INTEGER PRIMARY KEY AUTOINCREMENT, user_id INTEGER, title TEXT NOT NULL, artist TEXT DEFAULT '', status TEXT NOT NULL DEFAULT 'pending', mp3_path TEXT, source_type TEXT NOT NULL DEFAULT 'text_request', created_at TEXT NOT NULL DEFAULT (datetime('now')), reviewed_by INTEGER, reviewed_at TEXT, reject_reason TEXT, is_looping INTEGER NOT NULL DEFAULT 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "CREATE TABLE audit_log (id INTEGER PRIMARY KEY AUTOINCREMENT, user_id INTEGER, action TEXT NOT NULL, details TEXT, ip_address TEXT, timestamp TEXT NOT NULL DEFAULT (datetime('now')))",
        )
        .execute(&pool)
        .await
        .unwrap();

        sqlx::query("INSERT INTO users (username, password_hash, role) VALUES ('admin', 'hash', 'super_admin')")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO access_links (token, created_by, expires_at, purpose) VALUES ('legacy-tok', 1, '2099-01-01 00:00:00', 'login')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO audit_log (action) VALUES ('failed_login')")
            .execute(&pool)
            .await
            .unwrap();

        init_db(&pool).await.unwrap();
        init_db(&pool).await.unwrap();

        let migrations_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM _sqlx_migrations WHERE success = 1")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(migrations_count >= 1);

        let can_upload: i64 =
            sqlx::query_scalar("SELECT can_upload FROM access_links WHERE token = 'legacy-tok'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(can_upload, 0);

        let audit_cat: String =
            sqlx::query_scalar("SELECT category FROM audit_log WHERE action = 'failed_login'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(audit_cat, "authentication");

        let req_cols = table_columns(&pool, "music_requests").await.unwrap();
        assert!(req_cols.contains("priority"));
        assert!(req_cols.contains("loudness_lufs"));
        assert!(req_cols.contains("dedication"));
    }

    #[tokio::test]
    async fn migration_0002_upgrades_non_empty_audio_channels_table() {
        let pool = connect_in_memory().await.unwrap();
        sqlx::query(
            "CREATE TABLE audio_channels (id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL, source_ip TEXT NOT NULL, stream_name TEXT NOT NULL, dest_ip TEXT NOT NULL, dest_port INTEGER NOT NULL DEFAULT 6980, is_active INTEGER NOT NULL DEFAULT 1, created_by INTEGER, created_at TEXT NOT NULL DEFAULT (datetime('now')))",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO audio_channels (name, source_ip, stream_name, dest_ip) VALUES ('Out1', '127.0.0.1', 'In1', '192.168.1.50')",
        )
        .execute(&pool)
        .await
        .unwrap();

        init_db(&pool).await.unwrap();

        let (gain, muted, updated_at): (f64, i64, String) = sqlx::query_as(
            "SELECT gain, muted, updated_at FROM audio_channels WHERE dest_ip = '192.168.1.50'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!((gain - 1.0).abs() < f64::EPSILON);
        assert_eq!(muted, 0);
        assert!(!updated_at.is_empty());
    }

    #[tokio::test]
    async fn migration_0009_creates_automation_tables_and_station_rules_roundtrip() {
        let pool = connect_in_memory().await.unwrap();
        init_db(&pool).await.unwrap();

        for table in [
            "library_playlists",
            "library_playlist_items",
            "auto_dj_schedules",
            "jingle_schedules",
            "play_history",
        ] {
            let exists: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?",
            )
            .bind(table)
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(exists, 1, "expected table {table} from migration 0009");
        }

        let saved = save_station_rules(
            &pool,
            &StationRules {
                auto_approve: true,
                auto_dj_enabled: true,
                max_duration_secs: 420,
                duplicate_window_minutes: 45,
                artist_cooldown_minutes: 25,
                auto_dj_playlist_id: Some(7),
                blocked_keywords: vec!["spam".to_string()],
                library_max_mb: 512,
                skip_vote_threshold: 3,
            },
        )
        .await
        .unwrap();
        assert_eq!(saved.artist_cooldown_minutes, 25);
        assert_eq!(saved.auto_dj_playlist_id, Some(7));

        let loaded = load_station_rules(&pool).await;
        assert_eq!(loaded, saved);

        // Zero or negative playlist ID normalizes cleanly to None
        let cleared = save_station_rules(
            &pool,
            &StationRules {
                artist_cooldown_minutes: 9999,
                auto_dj_playlist_id: Some(0),
                ..loaded
            },
        )
        .await
        .unwrap();
        assert_eq!(cleared.artist_cooldown_minutes, 1440);
        assert_eq!(cleared.auto_dj_playlist_id, None);
    }
}
