//! Station automation persistence: repeat cooldowns, play history, playlists,
//! Auto-DJ time-slot schedules, and scheduled jingles.

use sqlx::{FromRow, SqlitePool};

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
}
