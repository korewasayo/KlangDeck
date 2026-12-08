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

use crate::audio::player::{AudioPlayer, PlaybackEvent};
use crate::database::automation::{
    advance_track_jingles_and_pick_due, is_generic_artist, load_recent_cooldown_sets,
    mark_request_history_skipped, pick_due_time_jingle, record_play_history,
    record_request_play_history, resolve_active_auto_dj_source, DueJingle, PlayHistoryInsert,
    RecentCooldownSets,
};
use crate::database::library::{record_library_play_by_path, MediaLibraryRow};
use crate::database::models::{add_audit_log, load_station_rules, StationRules};
use crate::web::app::AppEvent;
use crate::webhooks::{spawn_webhook_dispatch, WebhookNotification};

const MAX_AUTO_SKIP_BROKEN: usize = 5;

#[derive(FromRow)]
struct CurrentPlayingRow {
    id: i64,
    is_looping: i64,
}

#[derive(FromRow)]
struct AdvanceCandidateRow {
    id: i64,
    title: String,
    artist: Option<String>,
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
        let _ = sqlx::query("DELETE FROM skip_votes WHERE request_id = ?")
            .bind(cur.id)
            .execute(db)
            .await;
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
            r#"WITH ranked AS (
                   SELECT r.id, r.title, r.artist, r.mp3_path, r.source_url, r.loudness_lufs,
                          r.priority, r.queue_position, r.created_at,
                          (SELECT COUNT(*) FROM request_votes v WHERE v.request_id = r.id) AS vote_count,
                          (ROW_NUMBER() OVER (
                              PARTITION BY COALESCE(r.user_id, -r.id)
                              ORDER BY
                                  CASE WHEN r.queue_position IS NOT NULL THEN 0 ELSE 1 END ASC,
                                  r.queue_position ASC,
                                  r.priority DESC,
                                  r.created_at ASC,
                                  r.id ASC
                          ) - 1) AS user_slot
                   FROM music_requests r
                   WHERE r.status = 'approved'
                     AND (
                         (r.mp3_path IS NOT NULL AND r.mp3_path != '')
                         OR (r.source_url IS NOT NULL AND r.source_url != '')
                     )
               )
               SELECT id, title, artist, mp3_path, source_url, loudness_lufs
               FROM ranked
               ORDER BY
                   CASE WHEN queue_position IS NOT NULL THEN 0 ELSE 1 END ASC,
                   queue_position ASC,
                   priority DESC,
                   (vote_count - (user_slot * 2)) DESC,
                   created_at ASC,
                   id ASC
               LIMIT 1"#,
        )
        .fetch_optional(db)
        .await
        .map_err(StationAdvanceError::Db)?;

        let Some(next) = next_req else {
            // Optional Auto-DJ fallback: replay a random local track from history when queue empties
            let rules = load_station_rules(db).await;
            if rules.auto_dj_enabled {
                let avoid_id = current_playing.as_ref().map_or(-1, |c| c.id);
                if let Some(auto_id) =
                    try_start_auto_dj(db, player, events, avoid_id, &rules).await?
                {
                    if current_playing.is_some() {
                        maybe_trigger_track_jingle(db, player).await;
                    }
                    return Ok(Some(auto_id));
                }
            }
            player.stop();
            player.send_now_playing_text("", "");
            let _ = events.send(AppEvent::QueueUpdated);
            let _ = events.send(AppEvent::PlayerUpdated);
            return Ok(None);
        };

        let started = if let Some(url) = next.source_url.as_deref().filter(|s| !s.is_empty()) {
            player.play_live(url)
        } else if let Some(path) = next.mp3_path.as_deref().filter(|s| !s.is_empty()) {
            player.play_with_loudness(path, 0.0, next.loudness_lufs)
        } else {
            false
        };

        if started {
            let _ = sqlx::query("DELETE FROM skip_votes WHERE request_id = ?")
                .bind(next.id)
                .execute(db)
                .await;
            sqlx::query(
                "UPDATE music_requests SET status = 'playing', queue_position = NULL WHERE id = ?",
            )
                .bind(next.id)
                .execute(db)
                .await
                .map_err(StationAdvanceError::Db)?;
            if let Some(ref path) = next.mp3_path {
                record_library_play_by_path(db, path).await;
            }
            record_request_play_history(db, next.id, "queue", None).await;
            player.send_now_playing_text(&next.title, next.artist.as_deref().unwrap_or(""));
            let _ = events.send(AppEvent::QueueUpdated);
            let _ = events.send(AppEvent::PlayerUpdated);
            refresh_preload(db, player).await;
            if current_playing.is_some() {
                maybe_trigger_track_jingle(db, player).await;
            }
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
    player.send_now_playing_text("", "");
    let _ = events.send(AppEvent::QueueUpdated);
    let _ = events.send(AppEvent::PlayerUpdated);
    Ok(None)
}

fn spawn_jingle_playback(player: AudioPlayer, jingle: DueJingle) {
    tokio::task::spawn_blocking(move || {
        match player.trigger_jingle_file(std::path::Path::new(&jingle.file_path), jingle.gain) {
            Ok(_) => info!(
                "📣 Scheduled jingle '{}' triggered with auto-ducking.",
                jingle.name
            ),
            Err(err) => warn!("Scheduled jingle '{}' failed: {err}", jingle.name),
        }
    });
}

async fn maybe_trigger_track_jingle(db: &SqlitePool, player: &AudioPlayer) {
    if let Ok(Some(jingle)) = advance_track_jingles_and_pick_due(db).await {
        spawn_jingle_playback(player.clone(), jingle);
    }
}

/// Rank Auto-DJ library candidates across 4 repeat-guard relaxation tiers:
/// 1. Distinct from just-finished track + outside track cooldown + outside artist cooldown
/// 2. Distinct from just-finished track + outside track cooldown
/// 3. Distinct from just-finished track
/// 4. Any playable file
fn rank_auto_dj_candidates(
    candidates: Vec<MediaLibraryRow>,
    avoid_path: Option<&str>,
    cooldowns: &RecentCooldownSets,
) -> Vec<MediaLibraryRow> {
    let mut tier1 = Vec::new();
    let mut tier2 = Vec::new();
    let mut tier3 = Vec::new();
    let mut tier4 = Vec::new();

    for row in candidates {
        let same_as_prev = avoid_path.is_some_and(|p| p == row.mp3_path);
        let track_cool = cooldowns.library_ids.contains(&row.id)
            || cooldowns
                .titles_lower
                .contains(&row.title.trim().to_ascii_lowercase());
        let artist_cool = !is_generic_artist(&row.artist)
            && cooldowns
                .artists_lower
                .contains(&row.artist.trim().to_ascii_lowercase());

        if !same_as_prev && !track_cool && !artist_cool {
            tier1.push(row);
        } else if !same_as_prev && !track_cool {
            tier2.push(row);
        } else if !same_as_prev {
            tier3.push(row);
        } else {
            tier4.push(row);
        }
    }

    tier1.extend(tier2);
    tier1.extend(tier3);
    tier1.extend(tier4);
    tier1
}

async fn fetch_auto_dj_pool(
    db: &SqlitePool,
    playlist_id: Option<i64>,
) -> Result<Vec<MediaLibraryRow>, sqlx::Error> {
    if let Some(pid) = playlist_id {
        sqlx::query_as(
            "SELECT l.id, l.title, l.artist, l.mp3_path, l.file_sha256, l.canonical_source_url, \
                    l.file_size_bytes, l.duration_seconds, l.loudness_lufs, l.thumbnail_url, \
                    l.source_type, l.play_count, l.last_played_at, l.created_at \
             FROM media_library l \
             INNER JOIN library_playlist_items pi ON pi.library_id = l.id \
             WHERE pi.playlist_id = ? AND l.mp3_path != '' \
             ORDER BY COALESCE(l.last_played_at, '') ASC, RANDOM() LIMIT 64",
        )
        .bind(pid)
        .fetch_all(db)
        .await
    } else {
        sqlx::query_as(
            "SELECT id, title, artist, mp3_path, file_sha256, canonical_source_url, \
                    file_size_bytes, duration_seconds, loudness_lufs, thumbnail_url, \
                    source_type, play_count, last_played_at, created_at \
             FROM media_library \
             WHERE mp3_path != '' \
             ORDER BY COALESCE(last_played_at, '') ASC, RANDOM() LIMIT 64",
        )
        .fetch_all(db)
        .await
    }
}

async fn try_start_auto_dj(
    db: &SqlitePool,
    player: &AudioPlayer,
    events: &broadcast::Sender<AppEvent>,
    avoid_id: i64,
    rules: &StationRules,
) -> Result<Option<i64>, StationAdvanceError> {
    let avoid_path: Option<String> = if avoid_id >= 0 {
        sqlx::query_scalar("SELECT mp3_path FROM music_requests WHERE id = ?")
            .bind(avoid_id)
            .fetch_optional(db)
            .await
            .ok()
            .flatten()
            .flatten()
    } else {
        None
    };

    let active_source =
        resolve_active_auto_dj_source(db, rules.auto_dj_playlist_id, chrono::Local::now()).await;
    let cooldowns = load_recent_cooldown_sets(db, rules).await;

    // 1. Try the active scheduled / default playlist first, then gracefully fall back
    // to the full Media Library if the playlist has no playable files on disk.
    let mut pools: Vec<(Option<String>, Vec<MediaLibraryRow>)> = Vec::new();
    if let Some(pid) = active_source.playlist_id {
        let scoped = fetch_auto_dj_pool(db, Some(pid))
            .await
            .map_err(StationAdvanceError::Db)?;
        if !scoped.is_empty() {
            pools.push((active_source.playlist_name.clone(), scoped));
        }
    }
    let all_lib = fetch_auto_dj_pool(db, None)
        .await
        .map_err(StationAdvanceError::Db)?;
    if !all_lib.is_empty() {
        pools.push((None, all_lib));
    }

    for (playlist_label, raw_candidates) in pools {
        let ranked = rank_auto_dj_candidates(raw_candidates, avoid_path.as_deref(), &cooldowns);
        for lib in ranked {
            if !std::path::Path::new(&lib.mp3_path).is_file() {
                continue;
            }
            if player.play_with_loudness(&lib.mp3_path, 0.0, lib.loudness_lufs) {
                let dedication = match &playlist_label {
                    Some(pl_name) => format!("Auto-DJ · {pl_name}"),
                    None => "Auto-DJ".to_string(),
                };
                let inserted = sqlx::query(
                    "INSERT INTO music_requests \
                     (user_id, title, artist, status, mp3_path, duration_seconds, source_type, \
                      thumbnail_url, loudness_lufs, dedication, library_id) \
                     VALUES (NULL, ?, ?, 'playing', ?, ?, 'text_request', ?, ?, ?, ?)",
                )
                .bind(&lib.title)
                .bind(&lib.artist)
                .bind(&lib.mp3_path)
                .bind(lib.duration_seconds)
                .bind(&lib.thumbnail_url)
                .bind(lib.loudness_lufs)
                .bind(&dedication)
                .bind(lib.id)
                .execute(db)
                .await
                .map_err(StationAdvanceError::Db)?;
                let req_id = inserted.last_insert_rowid();
                record_library_play_by_path(db, &lib.mp3_path).await;
                let _ = record_play_history(
                    db,
                    PlayHistoryInsert {
                        request_id: Some(req_id),
                        library_id: Some(lib.id),
                        title: &lib.title,
                        artist: &lib.artist,
                        source_type: "auto_dj",
                        requested_by: None,
                        duration_seconds: lib.duration_seconds,
                        play_origin: "auto_dj",
                        playlist_name: playlist_label.as_deref(),
                    },
                )
                .await;
                player.send_now_playing_text(&lib.title, &lib.artist);
                let _ = events.send(AppEvent::QueueUpdated);
                let _ = events.send(AppEvent::PlayerUpdated);
                info!(
                    "🤖 Auto-DJ ({}) playing Media Library track {} ('{}') as request {}.",
                    dedication, lib.id, lib.title, req_id
                );
                return Ok(Some(req_id));
            }
        }
    }

    // 2. Fallback to historical played rows if Media Library has no eligible tracks yet.
    let mut candidates: Vec<AdvanceCandidateRow> = sqlx::query_as(
        "SELECT id, title, artist, mp3_path, source_url, loudness_lufs \
         FROM music_requests \
         WHERE status = 'played' \
           AND mp3_path IS NOT NULL AND mp3_path != '' \
           AND (source_url IS NULL OR source_url = '') \
           AND id != ? \
         ORDER BY RANDOM() LIMIT 5",
    )
    .bind(avoid_id)
    .fetch_all(db)
    .await
    .map_err(StationAdvanceError::Db)?;

    if candidates.is_empty() && avoid_id >= 0 {
        candidates = sqlx::query_as(
            "SELECT id, title, artist, mp3_path, source_url, loudness_lufs \
             FROM music_requests \
             WHERE status = 'played' \
               AND mp3_path IS NOT NULL AND mp3_path != '' \
               AND (source_url IS NULL OR source_url = '') \
             ORDER BY RANDOM() LIMIT 3",
        )
        .fetch_all(db)
        .await
        .map_err(StationAdvanceError::Db)?;
    }

    for cand in candidates {
        let Some(ref path) = cand.mp3_path.filter(|p| !p.is_empty()) else {
            continue;
        };
        if !std::path::Path::new(path).is_file() {
            continue;
        }
        if player.play_with_loudness(path, 0.0, cand.loudness_lufs) {
            let _ = sqlx::query("DELETE FROM skip_votes WHERE request_id = ?")
                .bind(cand.id)
                .execute(db)
                .await;
            sqlx::query("UPDATE music_requests SET status = 'playing', priority = 0 WHERE id = ?")
                .bind(cand.id)
                .execute(db)
                .await
                .map_err(StationAdvanceError::Db)?;
            record_library_play_by_path(db, path).await;
            record_request_play_history(db, cand.id, "auto_dj", None).await;
            player.send_now_playing_text(&cand.title, cand.artist.as_deref().unwrap_or(""));
            let _ = events.send(AppEvent::QueueUpdated);
            let _ = events.send(AppEvent::PlayerUpdated);
            info!("🤖 Auto-DJ replaying history track {} ('{}').", cand.id, cand.title);
            return Ok(Some(cand.id));
        }
    }

    Ok(None)
}

/// Reconcile SQLite when the audio emitter crossfades or transitions gaplessly into
/// a preloaded track without pausing the VBAN packet stream.
pub async fn record_auto_transition(
    db: &SqlitePool,
    player: &AudioPlayer,
    advance_lock: &Mutex<()>,
    events: &broadcast::Sender<AppEvent>,
    to_request_id: i64,
    new_generation: u64,
) -> Result<bool, sqlx::Error> {
    let _guard = advance_lock.lock().await;
    let cur_gen = player.current_generation();
    let status = player.get_status();
    // Accept the exact generation, or a bumped generation (e.g. an immediate seek on the
    // newly promoted track) as long as playback is still active and `to_request_id` is still approved.
    if cur_gen < new_generation {
        return Ok(false);
    }
    if cur_gen > new_generation {
        if !status.is_playing {
            return Ok(false);
        }
        let target_row: Option<(String, Option<String>)> =
            sqlx::query_as("SELECT status, mp3_path FROM music_requests WHERE id = ?")
                .bind(to_request_id)
                .fetch_optional(db)
                .await?;
        let matches_active = target_row.is_some_and(|(st, path)| {
            st == "approved" && path.is_some() && path == status.current_file
        });
        if !matches_active {
            return Ok(false);
        }
    }

    let previous_playing: Vec<CurrentPlayingRow> =
        sqlx::query_as("SELECT id, is_looping FROM music_requests WHERE status = 'playing' AND id != ?")
            .bind(to_request_id)
            .fetch_all(db)
            .await?;

    for cur in previous_playing {
        let _ = sqlx::query("DELETE FROM skip_votes WHERE request_id = ?")
            .bind(cur.id)
            .execute(db)
            .await;
        if cur.is_looping != 0 {
            sqlx::query(
                "UPDATE music_requests SET status = 'approved', created_at = datetime('now') WHERE id = ?",
            )
            .bind(cur.id)
            .execute(db)
            .await?;
        } else {
            sqlx::query("UPDATE music_requests SET status = 'played' WHERE id = ?")
                .bind(cur.id)
                .execute(db)
                .await?;
        }
    }

    let _ = sqlx::query("DELETE FROM skip_votes WHERE request_id = ?")
        .bind(to_request_id)
        .execute(db)
        .await;
    sqlx::query("UPDATE music_requests SET status = 'playing', queue_position = NULL WHERE id = ?")
        .bind(to_request_id)
        .execute(db)
        .await?;

    if let Ok(Some((title, artist, mp3_path))) =
        sqlx::query_as::<_, (String, Option<String>, Option<String>)>(
            "SELECT title, artist, mp3_path FROM music_requests WHERE id = ?",
        )
        .bind(to_request_id)
        .fetch_optional(db)
        .await
    {
        if let Some(path) = mp3_path {
            record_library_play_by_path(db, &path).await;
        }
        record_request_play_history(db, to_request_id, "crossfade", None).await;
        player.send_now_playing_text(&title, artist.as_deref().unwrap_or(""));
    }

    let _ = events.send(AppEvent::QueueUpdated);
    let _ = events.send(AppEvent::PlayerUpdated);
    refresh_preload(db, player).await;
    maybe_trigger_track_jingle(db, player).await;
    Ok(true)
}

#[derive(FromRow)]
struct PreloadCandidateRow {
    id: i64,
    mp3_path: Option<String>,
    source_url: Option<String>,
    loudness_lufs: Option<f64>,
}

/// Pre-decode the #1 next approved track when it is a ready local MP3.
/// Ranks ALL ready approved tracks (including live streams) identically to `advance_queue()`
/// so queued live streams are never bypassed or starved by behind-the-scenes preloading.
pub async fn refresh_preload(db: &SqlitePool, player: &AudioPlayer) {
    if !player.get_status().is_playing {
        player.clear_preload();
        return;
    }

    let next_ready: Option<PreloadCandidateRow> = sqlx::query_as(
        r#"WITH ranked AS (
               SELECT r.id, r.mp3_path, r.source_url, r.loudness_lufs, r.priority, r.queue_position, r.created_at,
                      (SELECT COUNT(*) FROM request_votes v WHERE v.request_id = r.id) AS vote_count,
                      (ROW_NUMBER() OVER (
                          PARTITION BY COALESCE(r.user_id, -r.id)
                          ORDER BY
                              CASE WHEN r.queue_position IS NOT NULL THEN 0 ELSE 1 END ASC,
                              r.queue_position ASC,
                              r.priority DESC,
                              r.created_at ASC,
                              r.id ASC
                      ) - 1) AS user_slot
               FROM music_requests r
               WHERE r.status = 'approved'
                 AND (
                     (r.mp3_path IS NOT NULL AND r.mp3_path != '')
                     OR (r.source_url IS NOT NULL AND r.source_url != '')
                 )
           )
           SELECT id, mp3_path, source_url, loudness_lufs
           FROM ranked
           ORDER BY
               CASE WHEN queue_position IS NOT NULL THEN 0 ELSE 1 END ASC,
               queue_position ASC,
               priority DESC,
               (vote_count - (user_slot * 2)) DESC,
               created_at ASC,
               id ASC
           LIMIT 1"#,
    )
    .fetch_optional(db)
    .await
    .ok()
    .flatten();

    match next_ready {
        Some(PreloadCandidateRow {
            id,
            mp3_path: Some(path),
            source_url,
            loudness_lufs: lufs,
        }) if !path.is_empty() && source_url.as_deref().unwrap_or("").is_empty() => {
            let player_bg = player.clone();
            let _ = tokio::task::spawn_blocking(move || {
                player_bg.preload_next(id, &path, lufs);
            })
            .await;
        }
        _ => {
            player.clear_preload();
        }
    }
}

/// Spawn the background Tokio task that listens for playback events (completions and
/// gapless/crossfade auto-transitions) plus queue updates to keep pre-decoding fresh.
pub fn spawn_station_task(
    db: SqlitePool,
    player: AudioPlayer,
    advance_lock: Arc<Mutex<()>>,
    events: broadcast::Sender<AppEvent>,
) -> JoinHandle<()> {
    let mut playback_rx = player.subscribe_events();
    let mut app_events_rx = events.subscribe();
    let mut jingle_tick = tokio::time::interval(std::time::Duration::from_secs(30));
    jingle_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    tokio::spawn(async move {
        // Consume immediate initial tick so startup doesn't fire prematurely before audio starts.
        jingle_tick.tick().await;
        loop {
            tokio::select! {
                _ = jingle_tick.tick() => {
                    let st = player.get_status();
                    if st.is_playing && !st.is_paused {
                        if let Ok(Some(jingle)) = pick_due_time_jingle(&db).await {
                            spawn_jingle_playback(player.clone(), jingle);
                        }
                    }
                }
                ev = playback_rx.recv() => match ev {
                    Ok(PlaybackEvent::Finished { generation }) => {
                        match advance_queue(
                            &db,
                            &player,
                            &advance_lock,
                            &events,
                            Some(generation),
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
                    Ok(PlaybackEvent::AutoTransitioned {
                        from_generation: _,
                        to_request_id,
                        new_generation,
                    }) => {
                        match record_auto_transition(
                            &db,
                            &player,
                            &advance_lock,
                            &events,
                            to_request_id,
                            new_generation,
                        )
                        .await
                        {
                            Ok(true) => {
                                info!("🎵 Station seamlessly transitioned to preloaded request {to_request_id}.");
                            }
                            Ok(false) => {}
                            Err(err) => {
                                error!("Station auto-transition DB update error: {err}");
                            }
                        }
                    }
                    Ok(PlaybackEvent::SilenceTimeout {
                        generation,
                        silent_secs,
                    }) => {
                        handle_silence_timeout(
                            &db,
                            &player,
                            &advance_lock,
                            &events,
                            generation,
                            silent_secs,
                        )
                        .await;
                    }
                    Err(RecvError::Lagged(skipped)) => {
                        warn!("Station event listener lagged by {skipped} event(s); reconciling.");
                        if !player.get_status().is_playing {
                            let _ =
                                advance_queue(&db, &player, &advance_lock, &events, None, true).await;
                        }
                    }
                    Err(RecvError::Closed) => break,
                },
                app_ev = app_events_rx.recv() => match app_ev {
                    Ok(AppEvent::QueueUpdated) | Err(RecvError::Lagged(_)) => {
                        refresh_preload(&db, &player).await;
                    }
                    Ok(_) => {}
                    Err(RecvError::Closed) => break,
                }
            }
        }
    })
}

async fn handle_silence_timeout(
    db: &SqlitePool,
    player: &AudioPlayer,
    advance_lock: &Mutex<()>,
    events: &broadcast::Sender<AppEvent>,
    generation: u64,
    silent_secs: u32,
) {
    let (stalled_title, stalled_artist) = {
        let _guard = advance_lock.lock().await;
        if player.current_generation() != generation {
            return;
        }

        let stalled: Option<(i64, String, Option<String>)> = sqlx::query_as(
            "SELECT id, title, artist FROM music_requests WHERE status = 'playing' ORDER BY id DESC LIMIT 1",
        )
        .fetch_optional(db)
        .await
        .ok()
        .flatten();

        if let Some((id, title, artist)) = stalled {
            // Clear `is_looping` so failover never re-queues a broken/silent looping track forever.
            let _ = sqlx::query(
                "UPDATE music_requests SET is_looping = 0 WHERE id = ? AND status = 'playing'",
            )
            .bind(id)
            .execute(db)
            .await;
            mark_request_history_skipped(db, id).await;
            (title, artist.unwrap_or_default())
        } else {
            ("Active Stream".to_string(), String::new())
        }
    };

    let recovered_id = match advance_queue(
        db,
        player,
        advance_lock,
        events,
        Some(generation),
        true,
    )
    .await
    {
        Ok(next_id) => next_id,
        Err(err) => {
            error!("Silence watchdog failover advance error: {err:?}");
            None
        }
    };

    let recovered_to: Option<String> = if let Some(next_id) = recovered_id {
        sqlx::query_scalar("SELECT title FROM music_requests WHERE id = ?")
            .bind(next_id)
            .fetch_optional(db)
            .await
            .ok()
            .flatten()
    } else {
        None
    };

    warn!(
        "🔇 Silence watchdog triggered after {silent_secs}s on '{}' -> recovered to {:?}",
        stalled_title, recovered_to
    );

    let detail = format!(
        "Silence watchdog skipped '{}' after {}s dead air (recovered -> {})",
        stalled_title,
        silent_secs,
        recovered_to.as_deref().unwrap_or("stopped")
    );
    let _ = add_audit_log(
        db,
        None,
        "silence_failover",
        Some(&detail),
        None,
        Some("system"),
        None,
        None,
        None,
    )
    .await;

    spawn_webhook_dispatch(
        db.clone(),
        WebhookNotification::SilenceAlert {
            title: stalled_title,
            artist: stalled_artist,
            silent_secs,
            recovered_to,
        },
    );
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

    #[tokio::test]
    async fn auto_transition_updates_outgoing_and_incoming_rows_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let pool = connect_in_memory().await.unwrap();
        init_db(&pool).await.unwrap();
        let player = make_player(&dir);
        let lock = Arc::new(Mutex::new(()));
        let (events_tx, _) = broadcast::channel(16);

        let track_a = sqlx::query(
            "INSERT INTO music_requests (title, artist, status, source_type) VALUES ('Track A', 'A', 'playing', 'upload')",
        )
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();

        let track_b = sqlx::query(
            "INSERT INTO music_requests (title, artist, status, source_type) VALUES ('Track B', 'B', 'approved', 'upload')",
        )
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();

        let handle = spawn_station_task(pool.clone(), player.clone(), Arc::clone(&lock), events_tx);

        player.trigger_auto_transition_for_test(track_b);

        for _ in 0..40 {
            let status_b: String =
                sqlx::query_scalar("SELECT status FROM music_requests WHERE id = ?")
                    .bind(track_b)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            if status_b == "playing" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let status_a: String =
            sqlx::query_scalar("SELECT status FROM music_requests WHERE id = ?")
                .bind(track_a)
                .fetch_one(&pool)
                .await
                .unwrap();
        let status_b: String =
            sqlx::query_scalar("SELECT status FROM music_requests WHERE id = ?")
                .bind(track_b)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(status_a, "played");
        assert_eq!(status_b, "playing");

        handle.abort();
    }

    #[tokio::test]
    async fn advance_preserves_in_flight_downloads_and_auto_transition_clears_skip_votes() {
        let dir = tempfile::tempdir().unwrap();
        let pool = connect_in_memory().await.unwrap();
        init_db(&pool).await.unwrap();
        let player = make_player(&dir);
        let lock = Arc::new(Mutex::new(()));
        let (events_tx, _) = broadcast::channel(16);

        let voter_id: i64 = sqlx::query(
            "INSERT INTO users (username, password_hash, role) VALUES ('v1', '', 'guest')",
        )
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();

        let playing_id = sqlx::query(
            "INSERT INTO music_requests (title, artist, status, source_type) VALUES ('Now', 'A', 'playing', 'upload')",
        )
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();

        // In-flight download: status='approved', mp3_path=NULL, source_url=NULL
        let downloading_id = sqlx::query(
            "INSERT INTO music_requests (title, artist, status, source_type) VALUES ('Downloading...', 'B', 'approved', 'text_request')",
        )
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();

        let res = advance_queue(&pool, &player, &lock, &events_tx, None, true)
            .await
            .unwrap();
        assert_eq!(res, None);

        let dl_status: String =
            sqlx::query_scalar("SELECT status FROM music_requests WHERE id = ?")
                .bind(downloading_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(
            dl_status, "approved",
            "in-flight downloading track must not be rejected during advance_queue"
        );

        // record_auto_transition must clear stale skip_votes on both outgoing and incoming tracks
        sqlx::query("UPDATE music_requests SET status = 'playing' WHERE id = ?")
            .bind(playing_id)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO skip_votes (request_id, user_id) VALUES (?, ?), (?, ?)")
            .bind(playing_id)
            .bind(voter_id)
            .bind(downloading_id)
            .bind(voter_id)
            .execute(&pool)
            .await
            .unwrap();

        let (_, new_gen) = player.trigger_auto_transition_for_test(downloading_id);
        assert!(record_auto_transition(
            &pool,
            &player,
            &lock,
            &events_tx,
            downloading_id,
            new_gen
        )
        .await
        .unwrap());
        let remaining_votes: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM skip_votes")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(remaining_votes, 0);
    }

    #[test]
    fn auto_dj_candidate_ranking_prefers_non_cooldown_tracks_and_artists() {
        let make_row = |id: i64, title: &str, artist: &str, path: &str| MediaLibraryRow {
            id,
            title: title.to_string(),
            artist: artist.to_string(),
            mp3_path: path.to_string(),
            file_sha256: None,
            canonical_source_url: None,
            file_size_bytes: 1024,
            duration_seconds: 180.0,
            loudness_lufs: None,
            thumbnail_url: String::new(),
            source_type: "upload".to_string(),
            play_count: 0,
            last_played_at: None,
            created_at: String::new(),
        };

        let mut cooldowns = RecentCooldownSets {
            library_ids: std::collections::HashSet::new(),
            titles_lower: std::collections::HashSet::new(),
            artists_lower: std::collections::HashSet::new(),
        };
        cooldowns.library_ids.insert(2);
        cooldowns.artists_lower.insert("daft punk".to_string());

        let candidates = vec![
            make_row(1, "Prev Track", "Other", "/a.mp3"),        // tier 4 (same as avoid_path)
            make_row(2, "Recent Track", "Clean", "/b.mp3"),      // tier 3 (track cooldown)
            make_row(3, "Same Artist", "Daft Punk", "/c.mp3"),   // tier 2 (artist cooldown)
            make_row(4, "Fresh Track", "Fresh Artist", "/d.mp3"),// tier 1 (clean!)
        ];

        let ranked = rank_auto_dj_candidates(candidates, Some("/a.mp3"), &cooldowns);
        let ids: Vec<i64> = ranked.iter().map(|r| r.id).collect();
        assert_eq!(ids, vec![4, 3, 2, 1]);
    }

    #[tokio::test]
    async fn silence_timeout_clears_loop_flag_so_silent_track_does_not_replay_forever() {
        let dir = tempfile::tempdir().unwrap();
        let pool = connect_in_memory().await.unwrap();
        init_db(&pool).await.unwrap();
        let player = make_player(&dir);
        let lock = Arc::new(Mutex::new(()));
        let (events_tx, _) = broadcast::channel(16);

        let looping_id = sqlx::query(
            "INSERT INTO music_requests (title, artist, status, is_looping, source_type) \
             VALUES ('Silent Loop Track', 'Dead Air', 'playing', 1, 'upload')",
        )
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();

        let gen = player.current_generation();
        handle_silence_timeout(&pool, &player, &lock, &events_tx, gen, 15).await;

        let (status, is_looping): (String, i64) =
            sqlx::query_as("SELECT status, is_looping FROM music_requests WHERE id = ?")
                .bind(looping_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(status, "played");
        assert_eq!(is_looping, 0);
    }
}
