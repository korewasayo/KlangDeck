//! Station automation persistence: repeat cooldowns, play history, playlists,
//! Auto-DJ time-slot schedules, and scheduled jingles.

use chrono::{DateTime, Datelike, Local, Timelike, Weekday};
use serde::Serialize;
use sqlx::{FromRow, SqlitePool};
use std::collections::{HashMap, HashSet};

use crate::database::models::StationRules;

/// Returns `true` when an artist string is empty or a generic placeholder that
/// should never trigger artist-level repeat cooldowns across unrelated tracks.
pub fn is_generic_artist(artist: &str) -> bool {
    let norm = artist.trim().to_ascii_lowercase();
    norm.is_empty()
        || matches!(
            norm.as_str(),
            "unknown"
                | "unknown artist"
                | "various"
                | "various artists"
                | "va"
                | "n/a"
                | "none"
                | "-"
        )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CooldownViolation {
    DuplicateTrack,
    ArtistCooldown { artist: String, minutes: i64 },
}

impl CooldownViolation {
    pub fn client_message(&self) -> String {
        match self {
            Self::DuplicateTrack => {
                "This track is already in the queue or was played recently.".to_string()
            }
            Self::ArtistCooldown { artist, minutes } => format!(
                "Artist cooldown active: '{artist}' was already queued or played within the last {minutes} minute(s)."
            ),
        }
    }
}

/// Check both track duplicate window and artist repeat cooldown across active
/// queue rows, recent requests, and timestamped `play_history`.
pub async fn check_request_cooldowns(
    pool: &SqlitePool,
    rules: &StationRules,
    title: &str,
    artist: &str,
    library_id: Option<i64>,
) -> Result<Option<CooldownViolation>, sqlx::Error> {
    let trimmed_title = title.trim();
    if rules.duplicate_window_minutes > 0 && (!trimmed_title.is_empty() || library_id.is_some()) {
        let dup_window = format!("-{} minutes", rules.duplicate_window_minutes);
        let req_dups: i64 = if let Some(lib_id) = library_id {
            sqlx::query_scalar(
                "SELECT COUNT(*) FROM music_requests \
                 WHERE status != 'rejected' \
                   AND (LOWER(TRIM(title)) = LOWER(TRIM(?)) OR library_id = ?) \
                   AND (status IN ('pending', 'approved', 'playing') \
                        OR datetime(created_at) >= datetime('now', ?))",
            )
            .bind(trimmed_title)
            .bind(lib_id)
            .bind(&dup_window)
            .fetch_one(pool)
            .await?
        } else {
            sqlx::query_scalar(
                "SELECT COUNT(*) FROM music_requests \
                 WHERE status != 'rejected' \
                   AND LOWER(TRIM(title)) = LOWER(TRIM(?)) \
                   AND (status IN ('pending', 'approved', 'playing') \
                        OR datetime(created_at) >= datetime('now', ?))",
            )
            .bind(trimmed_title)
            .bind(&dup_window)
            .fetch_one(pool)
            .await?
        };
        if req_dups > 0 {
            return Ok(Some(CooldownViolation::DuplicateTrack));
        }

        let hist_dups: i64 = if let Some(lib_id) = library_id {
            sqlx::query_scalar(
                "SELECT COUNT(*) FROM play_history \
                 WHERE datetime(played_at) >= datetime('now', ?) \
                   AND (LOWER(TRIM(title)) = LOWER(TRIM(?)) OR library_id = ?)",
            )
            .bind(&dup_window)
            .bind(trimmed_title)
            .bind(lib_id)
            .fetch_one(pool)
            .await?
        } else {
            sqlx::query_scalar(
                "SELECT COUNT(*) FROM play_history \
                 WHERE datetime(played_at) >= datetime('now', ?) \
                   AND LOWER(TRIM(title)) = LOWER(TRIM(?))",
            )
            .bind(&dup_window)
            .bind(trimmed_title)
            .fetch_one(pool)
            .await?
        };
        if hist_dups > 0 {
            return Ok(Some(CooldownViolation::DuplicateTrack));
        }
    }

    let trimmed_artist = artist.trim();
    if rules.artist_cooldown_minutes > 0 && !is_generic_artist(trimmed_artist) {
        let artist_window = format!("-{} minutes", rules.artist_cooldown_minutes);
        let req_artist_hits: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM music_requests \
             WHERE status != 'rejected' \
               AND LOWER(TRIM(COALESCE(artist, ''))) = LOWER(TRIM(?)) \
               AND (status IN ('pending', 'approved', 'playing') \
                    OR datetime(created_at) >= datetime('now', ?))",
        )
        .bind(trimmed_artist)
        .bind(&artist_window)
        .fetch_one(pool)
        .await?;

        if req_artist_hits > 0 {
            return Ok(Some(CooldownViolation::ArtistCooldown {
                artist: trimmed_artist.to_string(),
                minutes: rules.artist_cooldown_minutes,
            }));
        }

        let hist_artist_hits: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM play_history \
             WHERE datetime(played_at) >= datetime('now', ?) \
               AND LOWER(TRIM(artist)) = LOWER(TRIM(?))",
        )
        .bind(&artist_window)
        .bind(trimmed_artist)
        .fetch_one(pool)
        .await?;

        if hist_artist_hits > 0 {
            return Ok(Some(CooldownViolation::ArtistCooldown {
                artist: trimmed_artist.to_string(),
                minutes: rules.artist_cooldown_minutes,
            }));
        }
    }

    Ok(None)
}

pub struct PlayHistoryInsert<'a> {
    pub request_id: Option<i64>,
    pub library_id: Option<i64>,
    pub title: &'a str,
    pub artist: &'a str,
    pub source_type: &'a str,
    pub requested_by: Option<&'a str>,
    pub duration_seconds: f64,
    pub play_origin: &'a str,
    pub playlist_name: Option<&'a str>,
}

/// Insert a timestamped playback event into `play_history`.
pub async fn record_play_history(
    pool: &SqlitePool,
    entry: PlayHistoryInsert<'_>,
) -> Result<i64, sqlx::Error> {
    let duration = if entry.duration_seconds.is_finite() && entry.duration_seconds >= 0.0 {
        entry.duration_seconds
    } else {
        0.0
    };
    let res = sqlx::query(
        "INSERT INTO play_history \
         (request_id, library_id, title, artist, source_type, requested_by, \
          duration_seconds, play_origin, playlist_name) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(entry.request_id)
    .bind(entry.library_id)
    .bind(entry.title.trim())
    .bind(entry.artist.trim())
    .bind(entry.source_type)
    .bind(entry.requested_by)
    .bind(duration)
    .bind(entry.play_origin)
    .bind(entry.playlist_name)
    .execute(pool)
    .await?;

    Ok(res.last_insert_rowid())
}

#[derive(FromRow)]
struct RequestHistoryMeta {
    library_id: Option<i64>,
    title: String,
    artist: Option<String>,
    source_type: String,
    requested_by: Option<String>,
    duration_seconds: f64,
}

/// Look up metadata for `request_id` and append a row to `play_history`.
pub async fn record_request_play_history(
    pool: &SqlitePool,
    request_id: i64,
    play_origin: &str,
    playlist_name: Option<&str>,
) {
    let row: Option<RequestHistoryMeta> = sqlx::query_as(
        "SELECT r.library_id, r.title, r.artist, r.source_type, u.username AS requested_by, r.duration_seconds \
         FROM music_requests r \
         LEFT JOIN users u ON u.id = r.user_id \
         WHERE r.id = ?",
    )
    .bind(request_id)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten();

    if let Some(meta) = row {
        let _ = record_play_history(
            pool,
            PlayHistoryInsert {
                request_id: Some(request_id),
                library_id: meta.library_id,
                title: &meta.title,
                artist: meta.artist.as_deref().unwrap_or(""),
                source_type: &meta.source_type,
                requested_by: meta.requested_by.as_deref(),
                duration_seconds: meta.duration_seconds,
                play_origin,
                playlist_name,
            },
        )
        .await;
    }
}

/// Mark the most recent `play_history` entry for `request_id` as skipped.
pub async fn mark_request_history_skipped(pool: &SqlitePool, request_id: i64) {
    let _ = sqlx::query(
        "UPDATE play_history SET skipped = 1 \
         WHERE id = (SELECT id FROM play_history WHERE request_id = ? ORDER BY id DESC LIMIT 1)",
    )
    .bind(request_id)
    .execute(pool)
    .await;
}

// ============================================================================
// Auto-DJ Time-Slot Schedules & Active Playlist Resolution
// ============================================================================

const CANONICAL_DAYS: [&str; 7] = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"];

fn weekday_code(day: Weekday) -> &'static str {
    match day {
        Weekday::Mon => "mon",
        Weekday::Tue => "tue",
        Weekday::Wed => "wed",
        Weekday::Thu => "thu",
        Weekday::Fri => "fri",
        Weekday::Sat => "sat",
        Weekday::Sun => "sun",
    }
}

/// Parse strictly formatted 24-hour `"HH:MM"` into minutes since midnight (`0..=1439`).
pub fn parse_hhmm(raw: &str) -> Option<u16> {
    let trimmed = raw.trim();
    let (h_str, m_str) = trimmed.split_once(':')?;
    if h_str.len() != 2 || m_str.len() != 2 {
        return None;
    }
    let h: u16 = h_str.parse().ok()?;
    let m: u16 = m_str.parse().ok()?;
    if h > 23 || m > 59 {
        return None;
    }
    Some(h * 60 + m)
}

/// Validate and normalize a 24-hour `"HH:MM"` timestamp string.
pub fn normalize_hhmm(raw: &str) -> Result<String, String> {
    let mins = parse_hhmm(raw)
        .ok_or_else(|| format!("Invalid time '{raw}'; expected 24-hour HH:MM (e.g. 18:00)"))?;
    Ok(format!("{:02}:{:02}", mins / 60, mins % 60))
}

/// Validate and canonicalize a comma-separated list of weekday abbreviations (`mon..sun`).
pub fn normalize_days_of_week(raw: &str) -> Result<String, String> {
    let mut picked: HashSet<&'static str> = HashSet::new();
    for token in raw.split(',') {
        let norm = token.trim().to_ascii_lowercase();
        if norm.is_empty() {
            continue;
        }
        let matched = CANONICAL_DAYS
            .iter()
            .copied()
            .find(|d| *d == norm.as_str())
            .ok_or_else(|| {
                format!("Invalid day '{token}'; expected comma-separated mon,tue,wed,thu,fri,sat,sun")
            })?;
        picked.insert(matched);
    }
    if picked.is_empty() {
        return Err("At least one weekday must be selected".to_string());
    }
    let ordered: Vec<&str> = CANONICAL_DAYS
        .iter()
        .copied()
        .filter(|d| picked.contains(d))
        .collect();
    Ok(ordered.join(","))
}

/// Return a map of `library_id -> Vec<playlist_id>` for tagging Media Library rows in admin views.
pub async fn get_library_playlist_memberships(
    pool: &SqlitePool,
) -> Result<HashMap<i64, Vec<i64>>, sqlx::Error> {
    let rows: Vec<(i64, i64)> = sqlx::query_as(
        "SELECT library_id, playlist_id FROM library_playlist_items ORDER BY playlist_id ASC",
    )
    .fetch_all(pool)
    .await?;
    let mut map: HashMap<i64, Vec<i64>> = HashMap::new();
    for (library_id, playlist_id) in rows {
        map.entry(library_id).or_default().push(playlist_id);
    }
    Ok(map)
}

/// Check whether a schedule row matches a given local weekday & minute-of-day.
/// Supports overnight windows (e.g. `22:00`–`02:00`, where the post-midnight portion
/// matches the previous weekday in `days_of_week`).
pub fn schedule_matches_local_time(
    days_of_week: &str,
    start_time: &str,
    end_time: &str,
    weekday: Weekday,
    minute_of_day: u16,
) -> bool {
    let Some(start) = parse_hhmm(start_time) else {
        return false;
    };
    let Some(end) = parse_hhmm(end_time) else {
        return false;
    };

    let active_days: HashSet<String> = days_of_week
        .split(',')
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| CANONICAL_DAYS.contains(&s.as_str()))
        .collect();
    if active_days.is_empty() {
        return false;
    }

    let today = weekday_code(weekday);
    if start == end {
        return active_days.contains(today);
    }
    if start < end {
        active_days.contains(today) && minute_of_day >= start && minute_of_day < end
    } else {
        // Overnight wrap: [start, 24:00) on listed weekday, or [00:00, end) on the following morning.
        let prev_day = weekday_code(weekday.pred());
        (active_days.contains(today) && minute_of_day >= start)
            || (active_days.contains(prev_day) && minute_of_day < end)
    }
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ActiveAutoDjSource {
    pub mode: String,
    pub playlist_id: Option<i64>,
    pub playlist_name: Option<String>,
    pub schedule_id: Option<i64>,
    pub schedule_name: Option<String>,
}

#[derive(FromRow)]
struct EnabledScheduleRow {
    id: i64,
    name: String,
    playlist_id: i64,
    playlist_name: String,
    days_of_week: String,
    start_time: String,
    end_time: String,
}

/// Resolve which playlist Auto-DJ should pull from at `now`:
/// 1. Highest-priority enabled `auto_dj_schedules` row matching `now`.
/// 2. Configured `fallback_playlist_id` from `StationRules`.
/// 3. Full Media Library (`playlist_id = None`).
pub async fn resolve_active_auto_dj_source(
    pool: &SqlitePool,
    fallback_playlist_id: Option<i64>,
    now: DateTime<Local>,
) -> ActiveAutoDjSource {
    let schedules: Vec<EnabledScheduleRow> = sqlx::query_as(
        "SELECT s.id, s.name, s.playlist_id, p.name AS playlist_name, \
                s.days_of_week, s.start_time, s.end_time \
         FROM auto_dj_schedules s \
         INNER JOIN library_playlists p ON p.id = s.playlist_id \
         WHERE s.enabled = 1 \
         ORDER BY s.priority DESC, s.id ASC",
    )
    .fetch_all(pool)
    .await
    .unwrap_or_default();

    let weekday = now.weekday();
    let minute_of_day = (now.hour() * 60 + now.minute()) as u16;
    for sched in schedules {
        if schedule_matches_local_time(
            &sched.days_of_week,
            &sched.start_time,
            &sched.end_time,
            weekday,
            minute_of_day,
        ) {
            return ActiveAutoDjSource {
                mode: "scheduled".to_string(),
                playlist_id: Some(sched.playlist_id),
                playlist_name: Some(sched.playlist_name),
                schedule_id: Some(sched.id),
                schedule_name: Some(sched.name),
            };
        }
    }

    if let Some(pid) = fallback_playlist_id.filter(|id| *id > 0) {
        if let Ok(Some(name)) =
            sqlx::query_scalar::<_, String>("SELECT name FROM library_playlists WHERE id = ?")
                .bind(pid)
                .fetch_optional(pool)
                .await
        {
            return ActiveAutoDjSource {
                mode: "default_playlist".to_string(),
                playlist_id: Some(pid),
                playlist_name: Some(name),
                schedule_id: None,
                schedule_name: None,
            };
        }
    }

    ActiveAutoDjSource {
        mode: "all_library".to_string(),
        playlist_id: None,
        playlist_name: None,
        schedule_id: None,
        schedule_name: None,
    }
}

/// Recent playback sets used by Auto-DJ to avoid repeating tracks or artists within cooldown windows.
pub struct RecentCooldownSets {
    pub library_ids: HashSet<i64>,
    pub titles_lower: HashSet<String>,
    pub artists_lower: HashSet<String>,
}

pub async fn load_recent_cooldown_sets(
    pool: &SqlitePool,
    rules: &StationRules,
) -> RecentCooldownSets {
    let mut library_ids = HashSet::new();
    let mut titles_lower = HashSet::new();
    let mut artists_lower = HashSet::new();

    if rules.duplicate_window_minutes > 0 {
        let win = format!("-{} minutes", rules.duplicate_window_minutes);
        let rows: Vec<(Option<i64>, String)> = sqlx::query_as(
            "SELECT library_id, title FROM play_history \
             WHERE datetime(played_at) >= datetime('now', ?)",
        )
        .bind(&win)
        .fetch_all(pool)
        .await
        .unwrap_or_default();
        for (lib_id, title) in rows {
            if let Some(id) = lib_id {
                library_ids.insert(id);
            }
            let norm = title.trim().to_ascii_lowercase();
            if !norm.is_empty() {
                titles_lower.insert(norm);
            }
        }
    }

    if rules.artist_cooldown_minutes > 0 {
        let win = format!("-{} minutes", rules.artist_cooldown_minutes);
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT artist FROM play_history \
             WHERE datetime(played_at) >= datetime('now', ?)",
        )
        .bind(&win)
        .fetch_all(pool)
        .await
        .unwrap_or_default();
        for artist in rows {
            if !is_generic_artist(&artist) {
                artists_lower.insert(artist.trim().to_ascii_lowercase());
            }
        }
    }

    RecentCooldownSets {
        library_ids,
        titles_lower,
        artists_lower,
    }
}

// ============================================================================
// Scheduled Jingles / Station IDs Evaluation
// ============================================================================

#[derive(Debug, Clone)]
pub struct DueJingle {
    pub name: String,
    pub file_path: String,
    pub gain: f32,
}

#[derive(FromRow)]
struct DueJingleRow {
    id: i64,
    name: String,
    file_path: String,
    gain: f64,
}

/// Increment track counters for all enabled track-cadence jingle schedules and
/// return at most one due jingle (resetting its counter & `last_triggered_at`).
pub async fn advance_track_jingles_and_pick_due(
    pool: &SqlitePool,
) -> Result<Option<DueJingle>, sqlx::Error> {
    sqlx::query(
        "UPDATE jingle_schedules \
         SET tracks_since_trigger = tracks_since_trigger + 1 \
         WHERE enabled = 1 AND every_n_tracks > 0",
    )
    .execute(pool)
    .await?;

    let due: Option<DueJingleRow> = sqlx::query_as(
        "SELECT j.id, j.name, c.file_path, j.gain \
         FROM jingle_schedules j \
         INNER JOIN soundboard_clips c ON c.id = j.clip_id \
         WHERE j.enabled = 1 \
           AND j.every_n_tracks > 0 \
           AND j.tracks_since_trigger >= j.every_n_tracks \
         ORDER BY j.id ASC LIMIT 1",
    )
    .fetch_optional(pool)
    .await?;

    if let Some(row) = due {
        sqlx::query(
            "UPDATE jingle_schedules \
             SET tracks_since_trigger = 0, last_triggered_at = datetime('now') \
             WHERE id = ?",
        )
        .bind(row.id)
        .execute(pool)
        .await?;
        let gain = if row.gain.is_finite() {
            (row.gain as f32).clamp(0.0, 2.0)
        } else {
            1.0
        };
        return Ok(Some(DueJingle {
            name: row.name,
            file_path: row.file_path,
            gain,
        }));
    }

    Ok(None)
}

/// Pick at most one enabled time-interval jingle whose `every_n_minutes` interval
/// has elapsed since `last_triggered_at` (or `created_at` on first run).
pub async fn pick_due_time_jingle(pool: &SqlitePool) -> Result<Option<DueJingle>, sqlx::Error> {
    let due: Option<DueJingleRow> = sqlx::query_as(
        "SELECT j.id, j.name, c.file_path, j.gain \
         FROM jingle_schedules j \
         INNER JOIN soundboard_clips c ON c.id = j.clip_id \
         WHERE j.enabled = 1 \
           AND j.every_n_minutes > 0 \
           AND datetime(COALESCE(j.last_triggered_at, j.created_at)) \
               <= datetime('now', '-' || j.every_n_minutes || ' minutes') \
         ORDER BY j.id ASC LIMIT 1",
    )
    .fetch_optional(pool)
    .await?;

    if let Some(row) = due {
        sqlx::query(
            "UPDATE jingle_schedules \
             SET tracks_since_trigger = 0, last_triggered_at = datetime('now') \
             WHERE id = ?",
        )
        .bind(row.id)
        .execute(pool)
        .await?;
        let gain = if row.gain.is_finite() {
            (row.gain as f32).clamp(0.0, 2.0)
        } else {
            1.0
        };
        return Ok(Some(DueJingle {
            name: row.name,
            file_path: row.file_path,
            gain,
        }));
    }

    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::db::connect_in_memory;
    use crate::database::models::init_db;

    #[test]
    fn generic_artist_detection_filters_placeholders() {
        assert!(is_generic_artist(""));
        assert!(is_generic_artist("  Unknown Artist  "));
        assert!(is_generic_artist("Various Artists"));
        assert!(is_generic_artist("N/A"));
        assert!(!is_generic_artist("Darude"));
        assert!(!is_generic_artist("Daft Punk"));
    }

    #[tokio::test]
    async fn cooldowns_enforce_track_and_artist_windows_across_history_and_queue() {
        let pool = connect_in_memory().await.unwrap();
        init_db(&pool).await.unwrap();

        let rules = StationRules {
            duplicate_window_minutes: 60,
            artist_cooldown_minutes: 30,
            ..StationRules::default()
        };

        // Record a recent Auto-DJ play in play_history
        let hist_id = record_play_history(
            &pool,
            PlayHistoryInsert {
                request_id: None,
                library_id: None,
                title: "One More Time",
                artist: "Daft Punk",
                source_type: "auto_dj",
                requested_by: None,
                duration_seconds: 320.0,
                play_origin: "auto_dj",
                playlist_name: Some("Peak Hour"),
            },
        )
        .await
        .unwrap();
        assert!(hist_id > 0);

        // Same track blocked by DuplicateTrack
        assert_eq!(
            check_request_cooldowns(&pool, &rules, "one more time", "Daft Punk", None)
                .await
                .unwrap(),
            Some(CooldownViolation::DuplicateTrack)
        );

        // Different track by same artist blocked by ArtistCooldown
        assert_eq!(
            check_request_cooldowns(&pool, &rules, "Harder Better Faster", "daft punk", None)
                .await
                .unwrap(),
            Some(CooldownViolation::ArtistCooldown {
                artist: "daft punk".to_string(),
                minutes: 30,
            })
        );

        // Different artist is allowed
        assert_eq!(
            check_request_cooldowns(&pool, &rules, "Sandstorm", "Darude", None)
                .await
                .unwrap(),
            None
        );

        // Generic "Unknown Artist" never trips artist cooldown
        record_play_history(
            &pool,
            PlayHistoryInsert {
                request_id: None,
                library_id: None,
                title: "Track A",
                artist: "Unknown Artist",
                source_type: "upload",
                requested_by: Some("guest1"),
                duration_seconds: 180.0,
                play_origin: "queue",
                playlist_name: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(
            check_request_cooldowns(&pool, &rules, "Track B", "Unknown Artist", None)
                .await
                .unwrap(),
            None
        );
    }

    #[test]
    fn schedule_matching_handles_same_day_overnight_and_24h_slots() {
        // Normal same-day window: Mon/Wed 18:00-22:00
        assert!(schedule_matches_local_time(
            "mon,wed",
            "18:00",
            "22:00",
            Weekday::Mon,
            18 * 60
        ));
        assert!(schedule_matches_local_time(
            "mon,wed",
            "18:00",
            "22:00",
            Weekday::Wed,
            21 * 60 + 59
        ));
        assert!(!schedule_matches_local_time(
            "mon,wed",
            "18:00",
            "22:00",
            Weekday::Mon,
            22 * 60
        ));
        assert!(!schedule_matches_local_time(
            "mon,wed",
            "18:00",
            "22:00",
            Weekday::Tue,
            19 * 60
        ));

        // Overnight wrap: Fri 22:00-02:00 continues into early Sat 01:30
        assert!(schedule_matches_local_time(
            "fri",
            "22:00",
            "02:00",
            Weekday::Fri,
            23 * 60 + 15
        ));
        assert!(schedule_matches_local_time(
            "fri",
            "22:00",
            "02:00",
            Weekday::Sat,
            60 + 30
        ));
        assert!(!schedule_matches_local_time(
            "fri",
            "22:00",
            "02:00",
            Weekday::Sat,
            2 * 60
        ));
        assert!(!schedule_matches_local_time(
            "fri",
            "22:00",
            "02:00",
            Weekday::Thu,
            23 * 60
        ));

        // 24-hour slot when start == end
        assert!(schedule_matches_local_time(
            "sun",
            "00:00",
            "00:00",
            Weekday::Sun,
            12 * 60
        ));
        assert!(!schedule_matches_local_time(
            "sun",
            "00:00",
            "00:00",
            Weekday::Mon,
            12 * 60
        ));
    }

    #[tokio::test]
    async fn track_and_time_jingle_schedules_trigger_and_reset_accurately() {
        let pool = connect_in_memory().await.unwrap();
        init_db(&pool).await.unwrap();

        let clip_id: i64 = sqlx::query(
            "INSERT INTO soundboard_clips (name, emoji, file_path, duration_seconds, gain) \
             VALUES ('Station ID', '📻', '/tmp/id.mp3', 4.0, 1.1)",
        )
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();

        sqlx::query(
            "INSERT INTO jingle_schedules (name, clip_id, every_n_tracks, every_n_minutes, gain, enabled) \
             VALUES ('Every 3 Tracks', ?, 3, 0, 0.9, 1)",
        )
        .bind(clip_id)
        .execute(&pool)
        .await
        .unwrap();

        assert!(advance_track_jingles_and_pick_due(&pool)
            .await
            .unwrap()
            .is_none());
        assert!(advance_track_jingles_and_pick_due(&pool)
            .await
            .unwrap()
            .is_none());
        let due = advance_track_jingles_and_pick_due(&pool)
            .await
            .unwrap()
            .expect("3rd track must trigger jingle");
        assert_eq!(due.name, "Every 3 Tracks");
        assert!((due.gain - 0.9).abs() < 1e-5);

        // Counter reset -> next call does not trigger
        assert!(advance_track_jingles_and_pick_due(&pool)
            .await
            .unwrap()
            .is_none());

        // Time-based jingle created 20 minutes ago with 15-minute cadence triggers once
        sqlx::query(
            "INSERT INTO jingle_schedules (name, clip_id, every_n_tracks, every_n_minutes, gain, enabled, created_at) \
             VALUES ('Every 15m', ?, 0, 15, 1.0, 1, datetime('now', '-20 minutes'))",
        )
        .bind(clip_id)
        .execute(&pool)
        .await
        .unwrap();
        let time_due = pick_due_time_jingle(&pool)
            .await
            .unwrap()
            .expect("15m jingle created 20m ago must trigger");
        assert_eq!(time_due.name, "Every 15m");
        assert!(
            pick_due_time_jingle(&pool).await.unwrap().is_none(),
            "time jingle must not fire twice within the same minute"
        );
    }
}
