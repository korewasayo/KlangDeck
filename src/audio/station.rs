//! Server-side station state machine owning track-end DB updates and auto-advance.
//!
//! Replaces browser-driven `/advance` polling so playback advances reliably even
//! when no admin dashboard tab is open and never double-skips when multiple tabs
//! are connected.

use sqlx::{FromRow, SqlitePool};
use std::sync::Arc;
use tokio::sync::broadcast::{self, error::RecvError};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use tracing::{error, info, warn};

use crate::audio::player::AudioPlayer;
use crate::web::app::AppEvent;

const MAX_AUTO_SKIP_BROKEN: usize = 5;

#[derive(FromRow)]
struct CurrentPlayingRow {
    id: i64,
    is_looping: i64,
}

#[derive(FromRow)]
struct AdvanceCandidateRow {
    id: i64,
    mp3_path: Option<String>,
    source_url: Option<String>,
    loudness_lufs: Option<f64>,
}

#[derive(Debug)]
pub enum StationAdvanceError {
    Db(sqlx::Error),
    PlaybackFailed { request_id: i64 },
}

/// Atomically finalize the currently playing track in SQLite and advance to the next
/// `approved` track (never unmoderated `pending` tracks).
///
/// - When `expected_generation` is `Some(gen)`, the advance only runs if `player` is
///   still on that exact playback generation (preventing stale finish events from
///   interrupting manual admin play/stop/seek actions).
/// - When `skip_broken` is `true` (used by the background station loop), unreadable
///   approved tracks are marked `rejected` and skipped (up to `MAX_AUTO_SKIP_BROKEN`)
///   so one broken file does not halt the station.
pub async fn advance_queue(
    db: &SqlitePool,
    player: &AudioPlayer,
    advance_lock: &Mutex<()>,
    events: &broadcast::Sender<AppEvent>,
    expected_generation: Option<u64>,
    skip_broken: bool,
) -> Result<Option<i64>, StationAdvanceError> {
    let _guard = advance_lock.lock().await;

    if let Some(expected_gen) = expected_generation {
        if player.current_generation() != expected_gen {
            return Ok(None);
        }
    }

    let current_playing: Option<CurrentPlayingRow> =
        sqlx::query_as("SELECT id, is_looping FROM music_requests WHERE status = 'playing'")
            .fetch_optional(db)
            .await
            .map_err(StationAdvanceError::Db)?;

    if let Some(ref cur) = current_playing {
        if cur.is_looping != 0 {
            sqlx::query(
                "UPDATE music_requests SET status = 'approved', created_at = datetime('now') WHERE id = ?",
            )
            .bind(cur.id)
            .execute(db)
            .await
            .map_err(StationAdvanceError::Db)?;
        } else {
            sqlx::query("UPDATE music_requests SET status = 'played' WHERE id = ?")
                .bind(cur.id)
                .execute(db)
                .await
                .map_err(StationAdvanceError::Db)?;
        }
    }

    let max_attempts = if skip_broken { MAX_AUTO_SKIP_BROKEN } else { 1 };
    for _ in 0..max_attempts {
        let next_req: Option<AdvanceCandidateRow> = sqlx::query_as(
            "SELECT id, mp3_path, source_url, loudness_lufs FROM music_requests WHERE status = 'approved' ORDER BY created_at ASC LIMIT 1",
        )
        .fetch_optional(db)
        .await
        .map_err(StationAdvanceError::Db)?;

        let Some(next) = next_req else {
            player.stop();
            let _ = events.send(AppEvent::QueueUpdated);
            let _ = events.send(AppEvent::PlayerUpdated);
            return Ok(None);
        };

        let started = if let Some(ref url) = next.source_url.filter(|s| !s.is_empty()) {
            player.play_live(url)
        } else if let Some(ref path) = next.mp3_path.filter(|s| !s.is_empty()) {
            player.play_with_loudness(path, 0.0, next.loudness_lufs)
        } else {
            false
        };

        if started {
            sqlx::query("UPDATE music_requests SET status = 'playing' WHERE id = ?")
                .bind(next.id)
                .execute(db)
                .await
                .map_err(StationAdvanceError::Db)?;
            let _ = events.send(AppEvent::QueueUpdated);
            let _ = events.send(AppEvent::PlayerUpdated);
            return Ok(Some(next.id));
        }

        let _ = sqlx::query(
            "UPDATE music_requests SET status = 'rejected', reject_reason = 'Failed to play audio' WHERE id = ?",
        )
        .bind(next.id)
        .execute(db)
        .await;
        let _ = events.send(AppEvent::QueueUpdated);

        if !skip_broken {
            let _ = events.send(AppEvent::PlayerUpdated);
            return Err(StationAdvanceError::PlaybackFailed {
                request_id: next.id,
            });
        }
        warn!(
            "Station skipped unplayable approved request {}; trying next approved track.",
            next.id
        );
    }

    player.stop();
    let _ = events.send(AppEvent::QueueUpdated);
    let _ = events.send(AppEvent::PlayerUpdated);
    Ok(None)
}

/// Spawn the background Tokio task that listens for natural track completions and
/// updates SQLite / advances playback server-side.
pub fn spawn_station_task(
    db: SqlitePool,
    player: AudioPlayer,
    advance_lock: Arc<Mutex<()>>,
    events: broadcast::Sender<AppEvent>,
) -> JoinHandle<()> {
    let mut rx = player.subscribe_finished();

    tokio::spawn(async move {
        loop {
            match rx.recv().await {
                Ok(finished) => {
                    match advance_queue(
                        &db,
                        &player,
                        &advance_lock,
                        &events,
                        Some(finished.generation),
                        true,
                    )
                    .await
                    {
                        Ok(Some(next_id)) => {
                            info!("🎵 Station auto-advanced to request {next_id}.");
                        }
                        Ok(None) => {
                            info!("🎵 Station playback finished; no further approved tracks queued.");
                        }
                        Err(err) => {
                            error!("Station auto-advance error: {err:?}");
                        }
                    }
                }
                Err(RecvError::Lagged(skipped)) => {
                    warn!("Station event listener lagged by {skipped} event(s); reconciling.");
                    if !player.get_status().is_playing {
                        let _ =
                            advance_queue(&db, &player, &advance_lock, &events, None, true).await;
                    }
                }
                Err(RecvError::Closed) => break,
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::db::connect_in_memory;
    use crate::database::models::init_db;
    use crate::vban_engine::VbanEngine;
    use std::time::Duration;

    fn make_player(dir: &tempfile::TempDir) -> AudioPlayer {
        let engine = Arc::new(VbanEngine::new(dir.path().join("vban_config.json")));
        AudioPlayer::new(
            engine,
            "ffmpeg".to_string(),
            "ffprobe".to_string(),
            "yt-dlp".to_string(),
            6980,
            vec![],
        )
    }

    #[tokio::test]
    async fn background_station_marks_finished_track_played_and_skips_unmoderated_or_broken() {
        let dir = tempfile::tempdir().unwrap();
        let pool = connect_in_memory().await.unwrap();
        init_db(&pool).await.unwrap();
        let player = make_player(&dir);
        let lock = Arc::new(Mutex::new(()));

        let playing_id = sqlx::query(
            "INSERT INTO music_requests (title, artist, status, source_type) VALUES ('Track 1', 'A', 'playing', 'text_request')",
        )
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();

        let pending_id = sqlx::query(
            "INSERT INTO music_requests (title, artist, status, source_type, mp3_path) VALUES ('Pending Track', 'B', 'pending', 'upload', 'missing.mp3')",
        )
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();

        let broken_approved_id = sqlx::query(
            "INSERT INTO music_requests (title, artist, status, source_type, mp3_path) VALUES ('Broken Approved', 'C', 'approved', 'upload', 'does_not_exist.mp3')",
        )
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();

        let handle = spawn_station_task(
            pool.clone(),
            player.clone(),
            Arc::clone(&lock),
            broadcast::channel(16).0,
        );

        // Simulate natural track completion with zero browser tabs open
        player.trigger_finished_for_test();

        // Wait briefly for the background station task to process the finish event
        for _ in 0..40 {
            let status: String =
                sqlx::query_scalar("SELECT status FROM music_requests WHERE id = ?")
                    .bind(playing_id)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            if status == "played" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // Give any secondary skip step a brief moment to settle
        tokio::time::sleep(Duration::from_millis(30)).await;

        let playing_status: String =
            sqlx::query_scalar("SELECT status FROM music_requests WHERE id = ?")
                .bind(playing_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        let pending_status: String =
            sqlx::query_scalar("SELECT status FROM music_requests WHERE id = ?")
                .bind(pending_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        let broken_status: String =
            sqlx::query_scalar("SELECT status FROM music_requests WHERE id = ?")
                .bind(broken_approved_id)
                .fetch_one(&pool)
                .await
                .unwrap();

        assert_eq!(playing_status, "played");
        assert_eq!(pending_status, "pending");
        assert_eq!(broken_status, "rejected");

        handle.abort();
    }

    #[tokio::test]
    async fn stale_finish_generation_is_ignored_without_disturbing_current_track() {
        let dir = tempfile::tempdir().unwrap();
        let pool = connect_in_memory().await.unwrap();
        init_db(&pool).await.unwrap();
        let player = make_player(&dir);
        let lock = Arc::new(Mutex::new(()));

        let playing_id = sqlx::query(
            "INSERT INTO music_requests (title, artist, status, source_type) VALUES ('Manual Track', 'A', 'playing', 'text_request')",
        )
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();

        let stale_gen = player.current_generation();
        // Manual stop/play advances generation
        player.stop();
        assert_ne!(player.current_generation(), stale_gen);

        let (events_tx, _) = broadcast::channel(16);
        let res = advance_queue(&pool, &player, &lock, &events_tx, Some(stale_gen), true)
            .await
            .unwrap();
        assert_eq!(res, None);

        // Current row was NOT altered by the stale event
        let status: String = sqlx::query_scalar("SELECT status FROM music_requests WHERE id = ?")
            .bind(playing_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(status, "playing");
    }
}
