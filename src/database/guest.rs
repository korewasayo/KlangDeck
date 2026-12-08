//! Venue display branding settings, live crowd reactions, guest catalog browsing,
//! and guest favorite/bookmark persistence.

#![allow(dead_code)]

use serde::{Deserialize, Serialize};
use sqlx::{FromRow, SqlitePool};
use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const DISPLAY_SETTINGS_KEY: &str = "display_config";
pub const DEFAULT_VENUE_NAME: &str = "KlangDeck";
pub const DEFAULT_ACCENT_COLOR: &str = "#1db954";
pub const MAX_VENUE_NAME_LEN: usize = 64;
pub const MAX_TICKER_TEXT_LEN: usize = 200;

pub const ALLOWED_REACTIONS: &[&str] = &["fire", "heart", "party", "clap", "dance", "hands"];
pub const REACTION_COOLDOWN: Duration = Duration::from_secs(2);
const REACTION_RING_CAPACITY: usize = 64;
const MAX_COOLDOWN_ENTRIES: usize = 4096;

fn default_venue_name() -> String {
    DEFAULT_VENUE_NAME.to_string()
}

fn default_accent_color() -> String {
    DEFAULT_ACCENT_COLOR.to_string()
}

fn default_true() -> bool {
    true
}

/// Venue Display & Guest Portal configuration persisted as JSON in `station_settings`.
///
/// Contains strictly non-secret presentation/feature flags safe to expose to
/// public display views and include in JSON backups.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DisplayConfig {
    #[serde(default = "default_venue_name")]
    pub venue_name: String,
    #[serde(default = "default_accent_color")]
    pub accent_color: String,
    #[serde(default)]
    pub ticker_text: String,
    #[serde(default = "default_true")]
    pub show_qr_on_tv: bool,
    #[serde(default)]
    pub qr_link_id: Option<i64>,
    #[serde(default = "default_true")]
    pub show_visualizer: bool,
    #[serde(default = "default_true")]
    pub show_reactions_on_tv: bool,
    #[serde(default = "default_true")]
    pub show_dj_banner: bool,
    #[serde(default = "default_true")]
    pub public_guest_library_browse: bool,
}

impl Default for DisplayConfig {
    fn default() -> Self {
        Self {
            venue_name: default_venue_name(),
            accent_color: default_accent_color(),
            ticker_text: String::new(),
            show_qr_on_tv: true,
            qr_link_id: None,
            show_visualizer: true,
            show_reactions_on_tv: true,
            show_dj_banner: true,
            public_guest_library_browse: true,
        }
    }
}

fn sanitize_single_line(raw: &str, max_chars: usize) -> String {
    raw.chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .chars()
        .take(max_chars)
        .collect()
}

pub fn is_valid_hex_color(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    bytes.len() == 7
        && bytes[0] == b'#'
        && bytes[1..].iter().all(|b| b.is_ascii_hexdigit())
}

impl DisplayConfig {
    pub fn validate(&self) -> Result<(), String> {
        let name = sanitize_single_line(&self.venue_name, MAX_VENUE_NAME_LEN + 1);
        if name.is_empty() {
            return Err("venue_name must not be empty".to_string());
        }
        if name.chars().count() > MAX_VENUE_NAME_LEN {
            return Err(format!(
                "venue_name must be at most {MAX_VENUE_NAME_LEN} characters"
            ));
        }

        let color = self.accent_color.trim();
        if !is_valid_hex_color(color) {
            return Err("accent_color must be a valid 6-digit hex color like #1db954".to_string());
        }

        let ticker = sanitize_single_line(&self.ticker_text, MAX_TICKER_TEXT_LEN + 1);
        if ticker.chars().count() > MAX_TICKER_TEXT_LEN {
            return Err(format!(
                "ticker_text must be at most {MAX_TICKER_TEXT_LEN} characters"
            ));
        }

        if let Some(id) = self.qr_link_id {
            if id <= 0 {
                return Err("qr_link_id must be a positive integer".to_string());
            }
        }

        Ok(())
    }

    pub fn normalized(mut self) -> Self {
        let clean_name = sanitize_single_line(&self.venue_name, MAX_VENUE_NAME_LEN);
        self.venue_name = if clean_name.is_empty() {
            default_venue_name()
        } else {
            clean_name
        };

        let clean_color = self.accent_color.trim().to_ascii_lowercase();
        self.accent_color = if is_valid_hex_color(&clean_color) {
            clean_color
        } else {
            default_accent_color()
        };

        self.ticker_text = sanitize_single_line(&self.ticker_text, MAX_TICKER_TEXT_LEN);
        if let Some(id) = self.qr_link_id {
            if id <= 0 {
                self.qr_link_id = None;
            }
        }
        self
    }
}

pub async fn load_display_config(pool: &SqlitePool) -> DisplayConfig {
    let raw: Option<String> =
        sqlx::query_scalar("SELECT value FROM station_settings WHERE key = ?")
            .bind(DISPLAY_SETTINGS_KEY)
            .fetch_optional(pool)
            .await
            .ok()
            .flatten();

    match raw {
        Some(json) => serde_json::from_str::<DisplayConfig>(&json)
            .unwrap_or_default()
            .normalized(),
        None => DisplayConfig::default(),
    }
}

pub async fn save_display_config(
    pool: &SqlitePool,
    cfg: &DisplayConfig,
) -> Result<(), sqlx::Error> {
    let normalized = cfg.clone().normalized();
    let serialized = serde_json::to_string(&normalized).unwrap_or_else(|_| "{}".to_string());
    sqlx::query(
        "INSERT INTO station_settings (key, value, updated_at) VALUES (?, ?, datetime('now')) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = datetime('now')",
    )
    .bind(DISPLAY_SETTINGS_KEY)
    .bind(serialized)
    .execute(pool)
    .await?;
    Ok(())
}

/// Resolve an active, unexpired **`is_public = 1`** access link for TV QR rendering.
///
/// Never returns private (`is_public = 0`), revoked/used, or expired tokens.
pub async fn resolve_public_tv_qr_link(
    pool: &SqlitePool,
    preferred_link_id: Option<i64>,
) -> Result<Option<(i64, String)>, sqlx::Error> {
    if let Some(id) = preferred_link_id.filter(|v| *v > 0) {
        let preferred: Option<(i64, String)> = sqlx::query_as(
            "SELECT id, token FROM access_links \
             WHERE id = ? AND is_public = 1 AND is_used = 0 AND datetime(expires_at) > datetime('now') \
             LIMIT 1",
        )
        .bind(id)
        .fetch_optional(pool)
        .await?;
        if preferred.is_some() {
            return Ok(preferred);
        }
    }

    sqlx::query_as(
        "SELECT id, token FROM access_links \
         WHERE is_public = 1 AND is_used = 0 AND datetime(expires_at) > datetime('now') \
         ORDER BY id DESC LIMIT 1",
    )
    .fetch_optional(pool)
    .await
}

// ---------------------------------------------------------------------------
// Live Crowd Reactions
// ---------------------------------------------------------------------------

pub fn normalize_reaction(raw: &str) -> Option<&'static str> {
    let cleaned = raw.trim().to_ascii_lowercase();
    ALLOWED_REACTIONS
        .iter()
        .copied()
        .find(|allowed| *allowed == cleaned)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReactionCounts {
    pub fire: i64,
    pub heart: i64,
    pub party: i64,
    pub clap: i64,
    pub dance: i64,
    pub hands: i64,
    pub total: i64,
}

impl ReactionCounts {
    fn from_rows(rows: Vec<(String, i64)>) -> Self {
        let mut counts = Self::default();
        for (key, value) in rows {
            let v = value.max(0);
            match key.as_str() {
                "fire" => counts.fire = v,
                "heart" => counts.heart = v,
                "party" => counts.party = v,
                "clap" => counts.clap = v,
                "dance" => counts.dance = v,
                "hands" => counts.hands = v,
                _ => continue,
            }
            counts.total += v;
        }
        counts
    }
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ReactionBurstEvent {
    pub seq: u64,
    pub track_id: i64,
    pub reaction: String,
}

struct ReactionHubInner {
    next_seq: u64,
    events: VecDeque<ReactionBurstEvent>,
    user_last_reacted: HashMap<i64, Instant>,
}

/// Thread-safe ephemeral ring buffer & per-user rate limiter for live TV/guest reactions.
pub struct ReactionHub {
    inner: Mutex<ReactionHubInner>,
    cooldown: Duration,
}

impl Default for ReactionHub {
    fn default() -> Self {
        Self::new(REACTION_COOLDOWN)
    }
}

impl ReactionHub {
    pub fn new(cooldown: Duration) -> Self {
        Self {
            inner: Mutex::new(ReactionHubInner {
                next_seq: 1,
                events: VecDeque::with_capacity(REACTION_RING_CAPACITY),
                user_last_reacted: HashMap::new(),
            }),
            cooldown,
        }
    }

    /// Enforce per-user reaction cooldown. Returns `Err(wait_ms)` when throttled.
    pub fn check_and_record_cooldown(&self, user_id: i64) -> Result<(), u64> {
        let now = Instant::now();
        let mut guard = self.inner.lock().expect("reaction hub lock poisoned");
        if let Some(last) = guard.user_last_reacted.get(&user_id) {
            let elapsed = now.saturating_duration_since(*last);
            if elapsed < self.cooldown {
                let remaining = self.cooldown - elapsed;
                return Err(remaining.as_millis().max(1) as u64);
            }
        }
        if guard.user_last_reacted.len() >= MAX_COOLDOWN_ENTRIES {
            let cutoff = self.cooldown.saturating_mul(2);
            guard
                .user_last_reacted
                .retain(|_, ts| now.saturating_duration_since(*ts) < cutoff);
            if guard.user_last_reacted.len() >= MAX_COOLDOWN_ENTRIES {
                guard.user_last_reacted.clear();
            }
        }
        guard.user_last_reacted.insert(user_id, now);
        Ok(())
    }

    pub fn push_event(&self, track_id: i64, reaction: &str) -> ReactionBurstEvent {
        let mut guard = self.inner.lock().expect("reaction hub lock poisoned");
        let seq = guard.next_seq;
        guard.next_seq = guard.next_seq.saturating_add(1);
        let event = ReactionBurstEvent {
            seq,
            track_id,
            reaction: reaction.to_string(),
        };
        if guard.events.len() >= REACTION_RING_CAPACITY {
            guard.events.pop_front();
        }
        guard.events.push_back(event.clone());
        event
    }

    /// Return `(latest_seq, new_events)` for reactions strictly newer than `since_seq`.
    pub fn events_since(
        &self,
        track_id: Option<i64>,
        since_seq: u64,
    ) -> (u64, Vec<ReactionBurstEvent>) {
        let guard = self.inner.lock().expect("reaction hub lock poisoned");
        let latest_seq = guard.next_seq.saturating_sub(1);
        let recent = guard
            .events
            .iter()
            .filter(|ev| {
                ev.seq > since_seq && track_id.is_none_or(|tid| ev.track_id == tid)
            })
            .cloned()
            .collect();
        (latest_seq, recent)
    }
}

pub async fn record_track_reaction(
    pool: &SqlitePool,
    request_id: i64,
    reaction: &str,
) -> Result<ReactionCounts, sqlx::Error> {
    sqlx::query(
        "INSERT INTO track_reactions (request_id, reaction, count, updated_at) \
         VALUES (?, ?, 1, datetime('now')) \
         ON CONFLICT(request_id, reaction) DO UPDATE SET \
             count = track_reactions.count + 1, \
             updated_at = datetime('now')",
    )
    .bind(request_id)
    .bind(reaction)
    .execute(pool)
    .await?;

    get_track_reactions(pool, request_id).await
}

pub async fn get_track_reactions(
    pool: &SqlitePool,
    request_id: i64,
) -> Result<ReactionCounts, sqlx::Error> {
    let rows: Vec<(String, i64)> = sqlx::query_as(
        "SELECT reaction, count FROM track_reactions WHERE request_id = ?",
    )
    .bind(request_id)
    .fetch_all(pool)
    .await?;
    Ok(ReactionCounts::from_rows(rows))
}

// ---------------------------------------------------------------------------
// Guest Venue Catalog Browser (safe projection of media_library)
// ---------------------------------------------------------------------------

pub fn sanitize_guest_thumbnail_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
        trimmed.to_string()
    } else {
        String::new()
    }
}

#[derive(Debug, Clone, Serialize, FromRow)]
pub struct GuestCatalogPlaylist {
    pub id: i64,
    pub name: String,
    pub description: String,
    pub track_count: i64,
}

pub async fn list_guest_catalog_playlists(
    pool: &SqlitePool,
) -> Result<Vec<GuestCatalogPlaylist>, sqlx::Error> {
    sqlx::query_as(
        "SELECT p.id, p.name, p.description, COUNT(m.id) AS track_count \
         FROM library_playlists p \
         INNER JOIN library_playlist_items lpi ON lpi.playlist_id = p.id \
         INNER JOIN media_library m ON m.id = lpi.library_id AND m.mp3_path != '' \
         GROUP BY p.id \
         HAVING COUNT(m.id) > 0 \
         ORDER BY LOWER(p.name) ASC, p.id ASC",
    )
    .fetch_all(pool)
    .await
}

#[derive(FromRow)]
struct RawGuestCatalogRow {
    id: i64,
    title: String,
    artist: String,
    duration_seconds: f64,
    thumbnail_url: String,
    play_count: i64,
    is_favorite: i64,
    in_queue: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct GuestCatalogItem {
    pub id: i64,
    pub title: String,
    pub artist: String,
    pub duration_seconds: f64,
    pub thumbnail_url: String,
    pub play_count: i64,
    pub is_favorite: bool,
    pub in_queue: bool,
}

pub async fn list_guest_catalog(
    pool: &SqlitePool,
    user_id: i64,
    search: Option<&str>,
    playlist_id: Option<i64>,
    limit: i64,
    offset: i64,
) -> Result<(Vec<GuestCatalogItem>, i64), sqlx::Error> {
    let clean_limit = limit.clamp(1, 100);
    let clean_offset = offset.max(0);
    let q_like = search
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| format!("%{}%", s.to_lowercase()));

    let total: i64 = match (playlist_id, &q_like) {
        (Some(pid), Some(like)) => {
            sqlx::query_scalar(
                "SELECT COUNT(*) FROM media_library m \
                 INNER JOIN library_playlist_items lpi ON lpi.library_id = m.id AND lpi.playlist_id = ? \
                 WHERE m.mp3_path != '' AND (LOWER(m.title) LIKE ? OR LOWER(m.artist) LIKE ?)",
            )
            .bind(pid)
            .bind(like)
            .bind(like)
            .fetch_one(pool)
            .await?
        }
        (Some(pid), None) => {
            sqlx::query_scalar(
                "SELECT COUNT(*) FROM media_library m \
                 INNER JOIN library_playlist_items lpi ON lpi.library_id = m.id AND lpi.playlist_id = ? \
                 WHERE m.mp3_path != ''",
            )
            .bind(pid)
            .fetch_one(pool)
            .await?
        }
        (None, Some(like)) => {
            sqlx::query_scalar(
                "SELECT COUNT(*) FROM media_library m \
                 WHERE m.mp3_path != '' AND (LOWER(m.title) LIKE ? OR LOWER(m.artist) LIKE ?)",
            )
            .bind(like)
            .bind(like)
            .fetch_one(pool)
            .await?
        }
        (None, None) => {
            sqlx::query_scalar("SELECT COUNT(*) FROM media_library m WHERE m.mp3_path != ''")
                .fetch_one(pool)
                .await?
        }
    };

    let rows: Vec<RawGuestCatalogRow> = match (playlist_id, &q_like) {
        (Some(pid), Some(like)) => {
            sqlx::query_as(
                "SELECT m.id, m.title, m.artist, m.duration_seconds, m.thumbnail_url, m.play_count, \
                        EXISTS(SELECT 1 FROM guest_favorites f WHERE f.user_id = ? AND f.media_library_id = m.id) AS is_favorite, \
                        EXISTS(SELECT 1 FROM music_requests r WHERE r.status IN ('playing','approved','pending') \
                               AND (r.library_id = m.id OR (LOWER(TRIM(r.title)) = LOWER(TRIM(m.title)) AND LOWER(TRIM(COALESCE(r.artist,''))) = LOWER(TRIM(m.artist))))) AS in_queue \
                 FROM media_library m \
                 INNER JOIN library_playlist_items lpi ON lpi.library_id = m.id AND lpi.playlist_id = ? \
                 WHERE m.mp3_path != '' AND (LOWER(m.title) LIKE ? OR LOWER(m.artist) LIKE ?) \
                 ORDER BY m.play_count DESC, LOWER(m.title) ASC, m.id DESC \
                 LIMIT ? OFFSET ?",
            )
            .bind(user_id)
            .bind(pid)
            .bind(like)
            .bind(like)
            .bind(clean_limit)
            .bind(clean_offset)
            .fetch_all(pool)
            .await?
        }
        (Some(pid), None) => {
            sqlx::query_as(
                "SELECT m.id, m.title, m.artist, m.duration_seconds, m.thumbnail_url, m.play_count, \
                        EXISTS(SELECT 1 FROM guest_favorites f WHERE f.user_id = ? AND f.media_library_id = m.id) AS is_favorite, \
                        EXISTS(SELECT 1 FROM music_requests r WHERE r.status IN ('playing','approved','pending') \
                               AND (r.library_id = m.id OR (LOWER(TRIM(r.title)) = LOWER(TRIM(m.title)) AND LOWER(TRIM(COALESCE(r.artist,''))) = LOWER(TRIM(m.artist))))) AS in_queue \
                 FROM media_library m \
                 INNER JOIN library_playlist_items lpi ON lpi.library_id = m.id AND lpi.playlist_id = ? \
                 WHERE m.mp3_path != '' \
                 ORDER BY m.play_count DESC, LOWER(m.title) ASC, m.id DESC \
                 LIMIT ? OFFSET ?",
            )
            .bind(user_id)
            .bind(pid)
            .bind(clean_limit)
            .bind(clean_offset)
            .fetch_all(pool)
            .await?
        }
        (None, Some(like)) => {
            sqlx::query_as(
                "SELECT m.id, m.title, m.artist, m.duration_seconds, m.thumbnail_url, m.play_count, \
                        EXISTS(SELECT 1 FROM guest_favorites f WHERE f.user_id = ? AND f.media_library_id = m.id) AS is_favorite, \
                        EXISTS(SELECT 1 FROM music_requests r WHERE r.status IN ('playing','approved','pending') \
                               AND (r.library_id = m.id OR (LOWER(TRIM(r.title)) = LOWER(TRIM(m.title)) AND LOWER(TRIM(COALESCE(r.artist,''))) = LOWER(TRIM(m.artist))))) AS in_queue \
                 FROM media_library m \
                 WHERE m.mp3_path != '' AND (LOWER(m.title) LIKE ? OR LOWER(m.artist) LIKE ?) \
                 ORDER BY m.play_count DESC, LOWER(m.title) ASC, m.id DESC \
                 LIMIT ? OFFSET ?",
            )
            .bind(user_id)
            .bind(like)
            .bind(like)
            .bind(clean_limit)
            .bind(clean_offset)
            .fetch_all(pool)
            .await?
        }
        (None, None) => {
            sqlx::query_as(
                "SELECT m.id, m.title, m.artist, m.duration_seconds, m.thumbnail_url, m.play_count, \
                        EXISTS(SELECT 1 FROM guest_favorites f WHERE f.user_id = ? AND f.media_library_id = m.id) AS is_favorite, \
                        EXISTS(SELECT 1 FROM music_requests r WHERE r.status IN ('playing','approved','pending') \
                               AND (r.library_id = m.id OR (LOWER(TRIM(r.title)) = LOWER(TRIM(m.title)) AND LOWER(TRIM(COALESCE(r.artist,''))) = LOWER(TRIM(m.artist))))) AS in_queue \
                 FROM media_library m \
                 WHERE m.mp3_path != '' \
                 ORDER BY m.play_count DESC, LOWER(m.title) ASC, m.id DESC \
                 LIMIT ? OFFSET ?",
            )
            .bind(user_id)
            .bind(clean_limit)
            .bind(clean_offset)
            .fetch_all(pool)
            .await?
        }
    };

    let items = rows
        .into_iter()
        .map(|r| GuestCatalogItem {
            id: r.id,
            title: r.title,
            artist: r.artist,
            duration_seconds: r.duration_seconds,
            thumbnail_url: sanitize_guest_thumbnail_url(&r.thumbnail_url),
            play_count: r.play_count,
            is_favorite: r.is_favorite != 0,
            in_queue: r.in_queue != 0,
        })
        .collect();

    Ok((items, total))
}

// ---------------------------------------------------------------------------
// Guest Favorites / Bookmarks
// ---------------------------------------------------------------------------

#[derive(FromRow)]
struct RawGuestFavoriteRow {
    id: i64,
    media_library_id: Option<i64>,
    title: String,
    artist: String,
    source_url: String,
    thumbnail_url: String,
    created_at: String,
    has_cached_mp3: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct GuestFavoriteItem {
    pub id: i64,
    pub media_library_id: Option<i64>,
    pub title: String,
    pub artist: String,
    pub source_url: String,
    pub thumbnail_url: String,
    pub created_at: String,
    pub can_instant_request: bool,
}

pub async fn list_guest_favorites(
    pool: &SqlitePool,
    user_id: i64,
) -> Result<Vec<GuestFavoriteItem>, sqlx::Error> {
    let rows: Vec<RawGuestFavoriteRow> = sqlx::query_as(
        "SELECT f.id, f.media_library_id, f.title, f.artist, f.source_url, f.thumbnail_url, f.created_at, \
                CASE WHEN m.id IS NOT NULL AND m.mp3_path != '' THEN 1 ELSE 0 END AS has_cached_mp3 \
         FROM guest_favorites f \
         LEFT JOIN media_library m ON m.id = f.media_library_id \
         WHERE f.user_id = ? \
         ORDER BY f.created_at DESC, f.id DESC \
         LIMIT 200",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await?;

    Ok(rows
        .into_iter()
        .map(|r| GuestFavoriteItem {
            id: r.id,
            media_library_id: r.media_library_id,
            title: r.title,
            artist: r.artist,
            source_url: r.source_url,
            thumbnail_url: sanitize_guest_thumbnail_url(&r.thumbnail_url),
            created_at: r.created_at,
            can_instant_request: r.has_cached_mp3 != 0,
        })
        .collect())
}

#[derive(FromRow)]
struct LibraryMetaForFav {
    id: i64,
    title: String,
    artist: String,
    canonical_source_url: Option<String>,
    thumbnail_url: String,
}

/// Toggle favorite for a `media_library` item. Returns `None` if the library item does not exist.
pub async fn toggle_guest_favorite_by_library(
    pool: &SqlitePool,
    user_id: i64,
    media_library_id: i64,
) -> Result<Option<(bool, Option<i64>)>, sqlx::Error> {
    let lib: Option<LibraryMetaForFav> = sqlx::query_as(
        "SELECT id, title, artist, canonical_source_url, thumbnail_url \
         FROM media_library WHERE id = ?",
    )
    .bind(media_library_id)
    .fetch_optional(pool)
    .await?;
    let Some(lib) = lib else {
        return Ok(None);
    };

    let existing: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM guest_favorites \
         WHERE user_id = ? AND (media_library_id = ? \
             OR (media_library_id IS NULL AND LOWER(TRIM(title)) = LOWER(TRIM(?)) AND LOWER(TRIM(artist)) = LOWER(TRIM(?)))) \
         LIMIT 1",
    )
    .bind(user_id)
    .bind(lib.id)
    .bind(&lib.title)
    .bind(&lib.artist)
    .fetch_optional(pool)
    .await?;

    if let Some(fav_id) = existing {
        sqlx::query("DELETE FROM guest_favorites WHERE id = ? AND user_id = ?")
            .bind(fav_id)
            .bind(user_id)
            .execute(pool)
            .await?;
        return Ok(Some((false, None)));
    }

    let safe_thumb = sanitize_guest_thumbnail_url(&lib.thumbnail_url);
    let source_url = lib.canonical_source_url.unwrap_or_default();
    let res = sqlx::query(
        "INSERT INTO guest_favorites (user_id, media_library_id, title, artist, source_url, thumbnail_url) \
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(user_id)
    .bind(lib.id)
    .bind(&lib.title)
    .bind(&lib.artist)
    .bind(&source_url)
    .bind(&safe_thumb)
    .execute(pool)
    .await?;

    Ok(Some((true, Some(res.last_insert_rowid()))))
}

#[derive(FromRow)]
struct RequestMetaForFav {
    library_id: Option<i64>,
    title: String,
    artist: Option<String>,
    source_url: Option<String>,
    thumbnail_url: Option<String>,
}

/// Toggle favorite for a `music_requests` item (e.g. currently playing or queued track).
pub async fn toggle_guest_favorite_by_request(
    pool: &SqlitePool,
    user_id: i64,
    request_id: i64,
) -> Result<Option<(bool, Option<i64>)>, sqlx::Error> {
    let req: Option<RequestMetaForFav> = sqlx::query_as(
        "SELECT library_id, title, artist, source_url, thumbnail_url \
         FROM music_requests WHERE id = ?",
    )
    .bind(request_id)
    .fetch_optional(pool)
    .await?;
    let Some(req) = req else {
        return Ok(None);
    };

    if let Some(lib_id) = req.library_id {
        if let Some(toggled) = toggle_guest_favorite_by_library(pool, user_id, lib_id).await? {
            return Ok(Some(toggled));
        }
    }

    let artist = req.artist.unwrap_or_default();
    let existing: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM guest_favorites \
         WHERE user_id = ? AND LOWER(TRIM(title)) = LOWER(TRIM(?)) AND LOWER(TRIM(artist)) = LOWER(TRIM(?)) \
         LIMIT 1",
    )
    .bind(user_id)
    .bind(&req.title)
    .bind(&artist)
    .fetch_optional(pool)
    .await?;

    if let Some(fav_id) = existing {
        sqlx::query("DELETE FROM guest_favorites WHERE id = ? AND user_id = ?")
            .bind(fav_id)
            .bind(user_id)
            .execute(pool)
            .await?;
        return Ok(Some((false, None)));
    }

    let safe_thumb = sanitize_guest_thumbnail_url(req.thumbnail_url.as_deref().unwrap_or(""));
    let source_url = req.source_url.unwrap_or_default();
    let res = sqlx::query(
        "INSERT INTO guest_favorites (user_id, media_library_id, title, artist, source_url, thumbnail_url) \
         VALUES (?, NULL, ?, ?, ?, ?)",
    )
    .bind(user_id)
    .bind(&req.title)
    .bind(&artist)
    .bind(&source_url)
    .bind(&safe_thumb)
    .execute(pool)
    .await?;

    Ok(Some((true, Some(res.last_insert_rowid()))))
}

pub async fn is_request_favorited_by_user(
    pool: &SqlitePool,
    user_id: i64,
    request_id: i64,
) -> bool {
    let req: Option<(Option<i64>, String, String)> = sqlx::query_as(
        "SELECT library_id, title, COALESCE(artist, '') FROM music_requests WHERE id = ?",
    )
    .bind(request_id)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten();

    let Some((lib_id, title, artist)) = req else {
        return false;
    };

    let found: i64 = if let Some(lid) = lib_id {
        sqlx::query_scalar(
            "SELECT COUNT(*) FROM guest_favorites \
             WHERE user_id = ? AND (media_library_id = ? \
                 OR (LOWER(TRIM(title)) = LOWER(TRIM(?)) AND LOWER(TRIM(artist)) = LOWER(TRIM(?))))",
        )
        .bind(user_id)
        .bind(lid)
        .bind(&title)
        .bind(&artist)
        .fetch_one(pool)
        .await
        .unwrap_or(0)
    } else {
        sqlx::query_scalar(
            "SELECT COUNT(*) FROM guest_favorites \
             WHERE user_id = ? AND LOWER(TRIM(title)) = LOWER(TRIM(?)) AND LOWER(TRIM(artist)) = LOWER(TRIM(?))",
        )
        .bind(user_id)
        .bind(&title)
        .bind(&artist)
        .fetch_one(pool)
        .await
        .unwrap_or(0)
    };

    found > 0
}

pub async fn delete_guest_favorite(
    pool: &SqlitePool,
    user_id: i64,
    favorite_id: i64,
) -> Result<bool, sqlx::Error> {
    let res = sqlx::query("DELETE FROM guest_favorites WHERE id = ? AND user_id = ?")
        .bind(favorite_id)
        .bind(user_id)
        .execute(pool)
        .await?;
    Ok(res.rows_affected() > 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::db::connect_in_memory;
    use crate::database::models::{init_db, seed_super_admin};
    use crate::security::auth::{generate_access_link, AccessLinkOptions};

    #[test]
    fn display_config_validates_hex_color_and_sanitizes_control_chars() {
        let mut cfg = DisplayConfig::default();
        assert!(cfg.validate().is_ok());

        cfg.accent_color = "red".to_string();
        assert!(cfg.validate().is_err());

        cfg.accent_color = "#ff00aa".to_string();
        cfg.venue_name = "  Club \n Neon\t ".to_string();
        cfg.ticker_text = "Welcome!\r\nScan QR!".to_string();
        assert!(cfg.validate().is_ok());

        let norm = cfg.normalized();
        assert_eq!(norm.venue_name, "Club  Neon");
        assert_eq!(norm.ticker_text, "Welcome!Scan QR!");
        assert_eq!(norm.accent_color, "#ff00aa");

        let bad_norm = DisplayConfig {
            venue_name: "   ".to_string(),
            accent_color: "#zzzzzz".to_string(),
            qr_link_id: Some(-5),
            ..DisplayConfig::default()
        }
        .normalized();
        assert_eq!(bad_norm.venue_name, DEFAULT_VENUE_NAME);
        assert_eq!(bad_norm.accent_color, DEFAULT_ACCENT_COLOR);
        assert_eq!(bad_norm.qr_link_id, None);
    }

    #[test]
    fn reaction_hub_enforces_cooldown_and_tracks_ring_sequence() {
        let hub = ReactionHub::new(Duration::from_secs(60));
        assert!(hub.check_and_record_cooldown(10).is_ok());
        assert!(hub.check_and_record_cooldown(10).is_err());
        assert!(hub.check_and_record_cooldown(11).is_ok());

        let e1 = hub.push_event(42, "fire");
        let e2 = hub.push_event(42, "heart");
        let e3 = hub.push_event(99, "party");
        assert_eq!((e1.seq, e2.seq, e3.seq), (1, 2, 3));

        let (latest, evs) = hub.events_since(Some(42), 1);
        assert_eq!(latest, 3);
        assert_eq!(evs.len(), 1);
        assert_eq!(evs[0].reaction, "heart");
        assert_eq!(normalize_reaction("FIRE"), Some("fire"));
        assert_eq!(normalize_reaction("invalid"), None);
    }

    #[tokio::test]
    async fn display_config_public_qr_reactions_catalog_and_favorites_roundtrip() {
        let pool = connect_in_memory().await.unwrap();
        init_db(&pool).await.unwrap();
        seed_super_admin(&pool, "admin", "hash").await.unwrap();
        let admin_id: i64 = sqlx::query_scalar("SELECT id FROM users WHERE username = 'admin'")
            .fetch_one(&pool)
            .await
            .unwrap();

        // Display config persistence
        let cfg = DisplayConfig {
            venue_name: "RoofBar Live".to_string(),
            accent_color: "#ff5500".to_string(),
            ticker_text: "Happy Hour until 22:00!".to_string(),
            show_qr_on_tv: true,
            qr_link_id: None,
            show_visualizer: true,
            show_reactions_on_tv: true,
            show_dj_banner: true,
            public_guest_library_browse: true,
        };
        save_display_config(&pool, &cfg).await.unwrap();
        assert_eq!(load_display_config(&pool).await, cfg);

        // Private access link must NEVER be exposed by resolve_public_tv_qr_link
        let _priv_tok = generate_access_link(
            &pool,
            admin_id,
            60,
            AccessLinkOptions {
                is_public: false,
                ..AccessLinkOptions::default()
            },
        )
        .await
        .unwrap();
        assert!(resolve_public_tv_qr_link(&pool, None)
            .await
            .unwrap()
            .is_none());

        // Public access link IS resolved
        let pub_tok = generate_access_link(
            &pool,
            admin_id,
            60,
            AccessLinkOptions {
                is_public: true,
                ..AccessLinkOptions::default()
            },
        )
        .await
        .unwrap();
        let resolved = resolve_public_tv_qr_link(&pool, None)
            .await
            .unwrap()
            .expect("public link should resolve");
        assert_eq!(resolved.1, pub_tok);

        // Media library + playlist + guest catalog + favorites + reactions
        let lib_id = sqlx::query(
            "INSERT INTO media_library (title, artist, mp3_path, duration_seconds, thumbnail_url, source_type, play_count) \
             VALUES ('Midnight City', 'M83', '/tmp/midnight.mp3', 243.0, 'https://example.com/art.jpg', 'download', 7)",
        )
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();

        let pl_id = sqlx::query("INSERT INTO library_playlists (name, description) VALUES ('Synthwave', 'Neon')")
            .execute(&pool)
            .await
            .unwrap()
            .last_insert_rowid();
        sqlx::query("INSERT INTO library_playlist_items (playlist_id, library_id) VALUES (?, ?)")
            .bind(pl_id)
            .bind(lib_id)
            .execute(&pool)
            .await
            .unwrap();

        let req_id = sqlx::query(
            "INSERT INTO music_requests (title, artist, status, source_type, library_id) \
             VALUES ('Midnight City', 'M83', 'playing', 'text_request', ?)",
        )
        .bind(lib_id)
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();

        // Reactions tally
        let c1 = record_track_reaction(&pool, req_id, "fire").await.unwrap();
        assert_eq!((c1.fire, c1.total), (1, 1));
        let c2 = record_track_reaction(&pool, req_id, "heart").await.unwrap();
        assert_eq!((c2.fire, c2.heart, c2.total), (1, 1, 2));

        // Catalog browse & playlist filter
        let playlists = list_guest_catalog_playlists(&pool).await.unwrap();
        assert_eq!(playlists.len(), 1);
        assert_eq!(playlists[0].track_count, 1);

        let (items, total) = list_guest_catalog(&pool, admin_id, Some("midnight"), Some(pl_id), 20, 0)
            .await
            .unwrap();
        assert_eq!(total, 1);
        assert_eq!(items[0].id, lib_id);
        assert!(items[0].in_queue);
        assert!(!items[0].is_favorite);

        // Toggle favorite via request_id -> links media_library_id & updates is_request_favorited_by_user
        let (fav_on, fav_id) = toggle_guest_favorite_by_request(&pool, admin_id, req_id)
            .await
            .unwrap()
            .unwrap();
        assert!(fav_on);
        assert!(fav_id.is_some());
        assert!(is_request_favorited_by_user(&pool, admin_id, req_id).await);

        let favs = list_guest_favorites(&pool, admin_id).await.unwrap();
        assert_eq!(favs.len(), 1);
        assert_eq!(favs[0].media_library_id, Some(lib_id));
        assert!(favs[0].can_instant_request);

        // Toggle again removes it
        let (fav_off, _) = toggle_guest_favorite_by_library(&pool, admin_id, lib_id)
            .await
            .unwrap()
            .unwrap();
        assert!(!fav_off);
        assert!(!is_request_favorited_by_user(&pool, admin_id, req_id).await);

        // Re-add and verify delete_guest_favorite enforces user ownership
        let (fav_on_again, Some(new_fav_id)) =
            toggle_guest_favorite_by_library(&pool, admin_id, lib_id)
                .await
                .unwrap()
                .unwrap()
        else {
            panic!("expected re-added favorite");
        };
        assert!(fav_on_again);
        assert!(!delete_guest_favorite(&pool, admin_id + 999, new_fav_id)
            .await
            .unwrap());
        assert!(delete_guest_favorite(&pool, admin_id, new_fav_id)
            .await
            .unwrap());
        assert!(list_guest_favorites(&pool, admin_id).await.unwrap().is_empty());
    }
}
