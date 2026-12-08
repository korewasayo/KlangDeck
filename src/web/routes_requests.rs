//! Music request submission, streaming MP3 upload, queue management, player controls,
//! and HTTP Range / live-stream audio monitoring routes.

use axum::{
    body::Body,
    extract::{ConnectInfo, Form, FromRequest, Multipart, Path, Query, Request, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Redirect, Response},
    routing::{delete, get, post},
    Json, Router,
};
use minijinja::context;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::FromRow;
use std::collections::HashMap;
use std::fs;
use std::net::SocketAddr;
use std::path::Path as StdPath;
use std::process::Stdio;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::broadcast::error::RecvError;
use tokio_util::io::ReaderStream;
use tracing::warn;

use crate::audio::downloader::{
    download_audio_task, extract_media_url, resolve_playlist_async, search_media_preview_async,
    validate_download_query, SearchPreviewItem,
};
use crate::audio::loudness::measure_loudness_lufs_async;
use crate::audio::metadata_enricher::{
    apply_enriched_metadata, enrich_track_metadata, spawn_background_enrichment, TrackMetaSnapshot,
};
use crate::audio::mixer::{AudioMetersSnapshot, MixerConfig};
use crate::audio::station::{advance_queue, StationAdvanceError};
use crate::database::automation::{
    check_request_cooldowns, get_library_playlist_memberships, mark_request_history_skipped,
    record_request_play_history,
};
use crate::database::guest::{
    get_track_reactions, is_request_favorited_by_user, load_display_config,
    resolve_public_tv_qr_link, ReactionCounts,
};
use crate::database::library::{
    enforce_library_disk_quota, find_library_by_source_url, get_library_usage,
    record_library_play_by_path, register_or_dedup_media, remove_mp3_if_unreferenced,
    MediaLibraryRow,
};
use crate::database::models::{
    add_audit_log, load_station_rules, save_station_rules, StationRules,
};
use crate::security::auth::{check_user_link_quota, get_ban_status, LinkQuotaCheck};
use crate::security::client_ip::get_client_ip;
use crate::security::file_validator::{
    extract_mp3_metadata, quarantine_file_from_path, safe_audio_temp_suffix,
    sanitize_metadata_value, save_mp3_from_path, validate_streamed_mp3, StreamingThreatScanner,
};
use crate::security::rbac::has_permission;
use crate::web::app::{peer_ip_from_opt, ApiError, AppEvent, AppState};
use crate::webhooks::{spawn_webhook_dispatch, WebhookNotification};

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/request", get(request_page))
        .route("/now-playing", get(now_playing_tv_page))
        .route("/overlay/obs", get(obs_overlay_page))
        .route("/api/public/now-playing", get(get_public_now_playing))
        .route("/api/public/cover/:request_id", get(get_public_playing_cover))
        .route("/api/stream/live.mp3", get(stream_live_mp3))
        .route("/api/stream/status", get(get_live_stream_status))
        .route("/api/events", get(sse_events))
        .route("/api/requests/search", get(search_requests_preview))
        .route("/api/requests/submit", post(submit_request))
        .route("/api/requests/upload", post(upload_request))
        .route("/api/requests/queue", get(get_queue))
        .route("/api/requests/mine", get(get_my_requests))
        .route("/api/requests/now-playing", get(get_now_playing))
        .route(
            "/api/requests/now-playing/skip-vote",
            post(toggle_skip_vote),
        )
        .route("/api/requests/:request_id/vote", post(toggle_vote))
        .route("/api/requests/:request_id/cancel", delete(cancel_own_request))
        .route("/admin/api/requests", get(admin_get_requests))
        .route("/admin/api/requests/bulk", post(bulk_moderate_requests))
        .route(
            "/admin/api/requests/reorder",
            post(reorder_requests).delete(reset_requests_order),
        )
        .route("/admin/api/requests/:request_id/approve", post(approve_request))
        .route("/admin/api/requests/:request_id/reject", post(reject_request))
        .route("/admin/api/requests/:request_id/play-next", post(play_next_request))
        .route("/admin/api/requests/:request_id/play", post(play_request))
        .route("/admin/api/requests/:request_id/stop", post(stop_request))
        .route(
            "/admin/api/station/rules",
            get(get_station_rules).patch(update_station_rules),
        )
        .route(
            "/admin/api/requests/:request_id/audio",
            get(stream_audio_request),
        )
        .route(
            "/admin/api/requests/:request_id/cover",
            get(get_request_cover),
        )
        .route("/admin/api/player/pause", post(pause_player))
        .route("/admin/api/player/status", get(player_status))
        .route("/admin/api/player/volume", post(set_player_volume))
        .route("/admin/api/player/seek", post(seek_player))
        .route("/admin/api/player/advance", post(advance_player))
        .route(
            "/admin/api/audio/settings",
            get(get_audio_settings).patch(update_audio_settings),
        )
        .route("/admin/api/audio/meters", get(get_audio_meters))
        .route(
            "/admin/api/requests/:request_id/toggle_loop",
            post(toggle_loop),
        )
        .route("/admin/api/requests/:request_id/enrich", post(enrich_request_metadata))
        .route("/admin/api/requests/:request_id", delete(delete_request))
        .route("/admin/api/library", get(admin_list_library))
        .route(
            "/admin/api/library/:library_id/queue",
            post(admin_queue_library_item),
        )
        .route(
            "/admin/api/library/:library_id",
            delete(admin_delete_library_item),
        )
        .route("/admin/api/playlists/import", post(admin_import_playlist))
}

#[derive(Deserialize)]
struct SubmitRequestForm {
    title: String,
    #[serde(default)]
    artist: String,
    #[serde(default)]
    dedication: String,
}

#[derive(Deserialize)]
struct SearchPreviewQuery {
    q: Option<String>,
    limit: Option<usize>,
}

#[derive(Deserialize)]
struct AdminRequestsQuery {
    status: Option<String>,
    limit: Option<i64>,
    offset: Option<i64>,
}

#[derive(Deserialize)]
struct RejectPayload {
    reason: Option<String>,
}

#[derive(Deserialize)]
struct BulkModeratePayload {
    action: String,
    ids: Vec<i64>,
    reason: Option<String>,
}

#[derive(Deserialize)]
struct ReorderRequestsPayload {
    ids: Vec<i64>,
}

fn deserialize_optional_nullable_i64<'de, D>(
    deserializer: D,
) -> Result<Option<Option<i64>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Some(Option::<i64>::deserialize(deserializer)?))
}

#[derive(Deserialize)]
struct StationRulesPatch {
    auto_approve: Option<bool>,
    auto_dj_enabled: Option<bool>,
    max_duration_secs: Option<i64>,
    duplicate_window_minutes: Option<i64>,
    artist_cooldown_minutes: Option<i64>,
    #[serde(default, deserialize_with = "deserialize_optional_nullable_i64")]
    auto_dj_playlist_id: Option<Option<i64>>,
    blocked_keywords: Option<Vec<String>>,
    library_max_mb: Option<i64>,
    skip_vote_threshold: Option<i64>,
}

#[derive(Deserialize)]
struct AdminLibraryQuery {
    q: Option<String>,
    playlist_id: Option<i64>,
    limit: Option<i64>,
    offset: Option<i64>,
}

#[derive(Deserialize, Default)]
struct QueueLibraryPayload {
    #[serde(default)]
    play_next: bool,
}

#[derive(Deserialize)]
struct PlaylistImportPayload {
    url: String,
    max_tracks: Option<usize>,
    auto_approve: Option<bool>,
}

#[derive(Deserialize)]
struct VolumePayload {
    volume: Option<f32>,
}

#[derive(Deserialize)]
struct SeekPayload {
    time: Option<f64>,
}

#[derive(Deserialize)]
struct AudioSettingsPatch {
    loudness_normalize: Option<bool>,
    loudness_target_lufs: Option<f64>,
    auto_duck_enabled: Option<bool>,
    auto_duck_db: Option<f32>,
    auto_duck_threshold_db: Option<f32>,
    dj_mix_into_music: Option<bool>,
    crossfade_secs: Option<f32>,
    eq_enabled: Option<bool>,
    eq_low_db: Option<f32>,
    eq_mid_db: Option<f32>,
    eq_high_db: Option<f32>,
    limiter_enabled: Option<bool>,
    limiter_ceiling_db: Option<f32>,
    silence_detect_enabled: Option<bool>,
    silence_threshold_db: Option<f32>,
    silence_timeout_secs: Option<u32>,
}

#[derive(Serialize)]
struct AudioSettingsResponse {
    loudness_normalize: bool,
    loudness_target_lufs: f64,
    auto_duck_enabled: bool,
    auto_duck_db: f32,
    auto_duck_threshold_db: f32,
    dj_mix_into_music: bool,
    ducking_active: bool,
    duck_gain: f32,
    crossfade_secs: f32,
    eq_enabled: bool,
    eq_low_db: f32,
    eq_mid_db: f32,
    eq_high_db: f32,
    limiter_enabled: bool,
    limiter_ceiling_db: f32,
    silence_detect_enabled: bool,
    silence_threshold_db: f32,
    silence_timeout_secs: u32,
}

#[derive(FromRow)]
struct QueueItemRow {
    id: i64,
    user_id: Option<i64>,
    title: String,
    artist: Option<String>,
    duration_seconds: f64,
    status: String,
    source_type: String,
    created_at: String,
    is_looping: i64,
    thumbnail_url: Option<String>,
    dedication: Option<String>,
    vote_count: i64,
    user_voted: bool,
}

#[derive(Serialize)]
struct QueueItem {
    id: i64,
    title: String,
    artist: Option<String>,
    duration_seconds: f64,
    status: String,
    source_type: String,
    created_at: String,
    is_looping: i64,
    thumbnail_url: Option<String>,
    dedication: Option<String>,
    vote_count: i64,
    user_voted: bool,
    is_mine: bool,
    queue_position: Option<usize>,
    estimated_wait_seconds: Option<f64>,
}

#[derive(FromRow)]
struct MyRequestRow {
    id: i64,
    title: String,
    artist: Option<String>,
    duration_seconds: f64,
    status: String,
    source_type: String,
    created_at: String,
    reject_reason: Option<String>,
    dedication: Option<String>,
    thumbnail_url: Option<String>,
    vote_count: i64,
}

#[derive(Serialize)]
struct MyRequestItem {
    id: i64,
    title: String,
    artist: Option<String>,
    duration_seconds: f64,
    status: String,
    source_type: String,
    created_at: String,
    reject_reason: Option<String>,
    dedication: Option<String>,
    thumbnail_url: Option<String>,
    vote_count: i64,
    queue_position: Option<usize>,
    estimated_wait_seconds: Option<f64>,
    can_cancel: bool,
}

#[derive(Serialize, FromRow)]
struct NowPlayingTrack {
    id: i64,
    title: String,
    artist: Option<String>,
    thumbnail_url: Option<String>,
    dedication: Option<String>,
    is_looping: i64,
    vote_count: i64,
}

#[derive(Serialize)]
struct NowPlayingResponse {
    is_playing: bool,
    is_paused: bool,
    is_live: bool,
    elapsed: f64,
    duration: f64,
    track: Option<NowPlayingTrack>,
    skip_votes: i64,
    skip_threshold: i64,
    user_voted_skip: bool,
    reactions: ReactionCounts,
    user_favorited: bool,
    dj_live: Option<String>,
    public_guest_library_browse: bool,
    venue_name: String,
    accent_color: String,
}

#[derive(Serialize, FromRow)]
struct PublicUpNextItem {
    title: String,
    artist: Option<String>,
    dedication: Option<String>,
    vote_count: i64,
}

#[derive(Serialize)]
struct PublicNowPlayingTrack {
    id: i64,
    title: String,
    artist: Option<String>,
    thumbnail_url: Option<String>,
    dedication: Option<String>,
    is_looping: i64,
}

#[derive(Serialize)]
struct PublicDisplayMeta {
    venue_name: String,
    accent_color: String,
    ticker_text: String,
    show_qr_on_tv: bool,
    has_public_qr: bool,
    show_visualizer: bool,
    show_reactions_on_tv: bool,
    show_dj_banner: bool,
}

#[derive(Serialize)]
struct PublicNowPlayingResponse {
    is_playing: bool,
    is_paused: bool,
    is_live: bool,
    elapsed: f64,
    duration: f64,
    track: Option<PublicNowPlayingTrack>,
    up_next: Vec<PublicUpNextItem>,
    display: PublicDisplayMeta,
    dj_live: Option<String>,
    reactions: ReactionCounts,
}

#[derive(Serialize, FromRow)]
struct AdminRequestItem {
    id: i64,
    title: String,
    artist: Option<String>,
    status: String,
    source_type: String,
    created_at: String,
    mp3_path: Option<String>,
    duration_seconds: f64,
    is_looping: i64,
    thumbnail_url: Option<String>,
    source_url: Option<String>,
    requested_by: Option<String>,
    loudness_lufs: Option<f64>,
    dedication: Option<String>,
    priority: i64,
    queue_position: Option<i64>,
    vote_count: i64,
}

#[derive(FromRow)]
struct AudioSourceRow {
    mp3_path: Option<String>,
    source_url: Option<String>,
}

#[derive(FromRow)]
struct PlayableRequestRow {
    title: String,
    artist: Option<String>,
    mp3_path: Option<String>,
    source_url: Option<String>,
    loudness_lufs: Option<f64>,
}

async fn request_page(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let Some(user) = state
        .current_user(&headers, peer_ip_from_opt(connect_info))
        .await?
    else {
        return Ok(Redirect::to("/login").into_response());
    };

    Ok(state
        .render_template("request_page.html", context!(user => user))?
        .into_response())
}

async fn now_playing_tv_page(
    State(state): State<Arc<AppState>>,
) -> Result<axum::response::Html<String>, ApiError> {
    state.render_template("now_playing.html", context!())
}

async fn obs_overlay_page(
    State(state): State<Arc<AppState>>,
) -> Result<axum::response::Html<String>, ApiError> {
    state.render_template("obs_overlay.html", context!())
}

#[derive(FromRow)]
struct PublicPlayingRow {
    id: i64,
    title: String,
    artist: Option<String>,
    thumbnail_url: Option<String>,
    dedication: Option<String>,
    is_looping: i64,
}

async fn get_public_now_playing(
    State(state): State<Arc<AppState>>,
) -> Result<Json<PublicNowPlayingResponse>, ApiError> {
    let status = state.player.get_status();
    let playing: Option<PublicPlayingRow> = sqlx::query_as(
        "SELECT id, title, artist, thumbnail_url, dedication, is_looping \
         FROM music_requests WHERE status = 'playing' ORDER BY id DESC LIMIT 1",
    )
    .fetch_optional(&state.db)
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;

    let track = playing.map(|row| {
        let public_thumb = row.thumbnail_url.map(|url| {
            if url.starts_with("/admin/api/requests/") && url.ends_with("/cover") {
                format!("/api/public/cover/{}", row.id)
            } else {
                url
            }
        });
        PublicNowPlayingTrack {
            id: row.id,
            title: row.title,
            artist: row.artist,
            thumbnail_url: public_thumb,
            dedication: row.dedication.filter(|d| !d.is_empty()),
            is_looping: row.is_looping,
        }
    });

    let up_next: Vec<PublicUpNextItem> = sqlx::query_as(
        r#"WITH ranked AS (
               SELECT r.id, r.title, r.artist, r.dedication, r.priority, r.queue_position, r.created_at,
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
           )
           SELECT title, artist, dedication, vote_count
           FROM ranked
           ORDER BY
               CASE WHEN queue_position IS NOT NULL THEN 0 ELSE 1 END ASC,
               queue_position ASC,
               priority DESC,
               (vote_count - (user_slot * 2)) DESC,
               created_at ASC,
               id ASC
           LIMIT 3"#,
    )
    .fetch_all(&state.db)
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?
    .into_iter()
    .map(|mut item: PublicUpNextItem| {
        item.dedication = item.dedication.filter(|d| !d.is_empty());
        item
    })
    .collect();

    let display_cfg = load_display_config(&state.db).await;
    let has_public_qr = if display_cfg.show_qr_on_tv {
        resolve_public_tv_qr_link(&state.db, display_cfg.qr_link_id)
            .await
            .ok()
            .flatten()
            .is_some()
    } else {
        false
    };
    let dj_live = if display_cfg.show_dj_banner {
        state
            .active_dj
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|u| u.username.clone()))
    } else {
        None
    };
    let reactions = if let Some(ref t) = track {
        get_track_reactions(&state.db, t.id)
            .await
            .unwrap_or_default()
    } else {
        ReactionCounts::default()
    };

    Ok(Json(PublicNowPlayingResponse {
        is_playing: status.is_playing || track.is_some(),
        is_paused: status.is_paused,
        is_live: status.is_live,
        elapsed: status.elapsed,
        duration: status.duration,
        track,
        up_next,
        display: PublicDisplayMeta {
            venue_name: display_cfg.venue_name,
            accent_color: display_cfg.accent_color,
            ticker_text: display_cfg.ticker_text,
            show_qr_on_tv: display_cfg.show_qr_on_tv,
            has_public_qr,
            show_visualizer: display_cfg.show_visualizer,
            show_reactions_on_tv: display_cfg.show_reactions_on_tv,
            show_dj_banner: display_cfg.show_dj_banner,
        },
        dj_live,
        reactions,
    }))
}

async fn get_public_playing_cover(
    State(state): State<Arc<AppState>>,
    Path(request_id): Path<i64>,
) -> Result<Response, ApiError> {
    let mp3_path: Option<String> = sqlx::query_scalar(
        "SELECT mp3_path FROM music_requests WHERE id = ? AND status = 'playing'",
    )
    .bind(request_id)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?
    .flatten();

    let Some(path) = mp3_path.filter(|p| StdPath::new(p).exists()) else {
        return Err(ApiError::not_found("Cover art not found"));
    };

    let ffmpeg_bin = if state.config.ffmpeg_path.is_empty() {
        "ffmpeg"
    } else {
        &state.config.ffmpeg_path
    };

    let mut cmd = Command::new(ffmpeg_bin);
    cmd.args([
        "-nostdin",
        "-hide_banner",
        "-loglevel",
        "error",
        "-i",
        &path,
        "-an",
        "-vcodec",
        "mjpeg",
        "-frames:v",
        "1",
        "-f",
        "image2pipe",
        "-",
    ])
    .stdout(Stdio::piped())
    .stderr(Stdio::null())
    .kill_on_drop(true);

    let output = tokio::time::timeout(std::time::Duration::from_secs(10), cmd.output())
        .await
        .map_err(|_| ApiError::not_found("Cover art not found"))?
        .map_err(|_| ApiError::not_found("Cover art not found"))?;

    if !output.status.success() || output.stdout.is_empty() {
        return Err(ApiError::not_found("Cover art not found"));
    }

    Ok(([(header::CONTENT_TYPE, "image/jpeg")], output.stdout).into_response())
}

async fn get_live_stream_status(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    state
        .require_permission(&headers, peer_ip_from_opt(connect_info), "view_queue")
        .await?;
    Ok(Json(json!(state.live_stream.status())))
}

/// Wraps an `AsyncRead` stream with an arbitrary drop guard so downstream resources
/// (such as listener slots or child processes) are notified immediately when Hyper drops the body.
struct DropGuardReader<R, G> {
    inner: R,
    _guard: G,
}

impl<R: tokio::io::AsyncRead + Unpin, G: Unpin> tokio::io::AsyncRead for DropGuardReader<R, G> {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

async fn stream_live_mp3(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    state
        .require_permission(&headers, peer_ip_from_opt(connect_info), "view_queue")
        .await?;

    let mut sub = state
        .live_stream
        .subscribe()
        .map_err(ApiError::too_many_requests)?;

    let (mut writer, reader) = tokio::io::duplex(64 * 1024);
    let (close_tx, mut close_rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut close_rx => break,
                recv = sub.rx.recv() => {
                    match recv {
                        Ok(chunk) => {
                            if writer.write_all(&chunk).await.is_err() {
                                break;
                            }
                        }
                        Err(RecvError::Lagged(_)) => continue,
                        Err(RecvError::Closed) => break,
                    }
                }
            }
        }
        // Dropping `sub` decrements the active listener count automatically.
        drop(sub);
    });

    let stream = ReaderStream::new(DropGuardReader {
        inner: reader,
        _guard: close_tx,
    });
    let mut resp = Response::new(Body::from_stream(stream));
    let resp_headers = resp.headers_mut();
    resp_headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("audio/mpeg"),
    );
    resp_headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store, no-cache"),
    );
    resp_headers.insert(
        header::HeaderName::from_static("x-accel-buffering"),
        HeaderValue::from_static("no"),
    );
    resp_headers.insert(
        header::HeaderName::from_static("icy-name"),
        HeaderValue::from_static("KlangDeck Live"),
    );
    Ok(resp)
}

async fn search_requests_preview(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Query(query): Query<SearchPreviewQuery>,
) -> Result<Json<Vec<SearchPreviewItem>>, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let user = state
        .require_permission(&headers, peer, "submit_request")
        .await?;
    let ip = get_client_ip(peer, &headers);

    if let Some(ban) = get_ban_status(&state.db, Some(user.id), Some(&ip))
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
    {
        return Err(ApiError::forbidden(format!("Access blocked: {}", ban.reason)));
    }

    let raw_q = query.q.unwrap_or_default();
    let trimmed = raw_q.trim();
    if trimmed.len() < 2 {
        return Err(ApiError::bad_request(
            "Enter at least 2 characters to search.",
        ));
    }
    validate_download_query(trimmed).map_err(ApiError::bad_request)?;

    let limit = query.limit.unwrap_or(5).clamp(1, 5);
    let results = search_media_preview_async(
        trimmed,
        &state.config.ytdlp_path,
        &state.config.downloader_proxies,
        limit,
        std::time::Duration::from_secs(25),
    )
    .await
    .map_err(ApiError::bad_gateway)?;

    Ok(Json(results))
}

async fn submit_request(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    req: Request,
) -> Result<Json<Value>, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let headers = req.headers().clone();
    let user = state
        .require_permission(&headers, peer, "submit_request")
        .await?;
    let ip = get_client_ip(peer, &headers);

    if let Some(ban) = get_ban_status(&state.db, Some(user.id), Some(&ip))
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
    {
        return Err(ApiError::forbidden(format!("Access blocked: {}", ban.reason)));
    }

    if let Some(link_id) = user.source_link_id {
        match check_user_link_quota(&state.db, user.id, link_id, false)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?
        {
            LinkQuotaCheck::Allowed => {}
            LinkQuotaCheck::Forbidden(reason) => return Err(ApiError::forbidden(reason)),
            LinkQuotaCheck::RateLimited(reason) => return Err(ApiError::too_many_requests(reason)),
        }
    }

    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();

    let (raw_title, raw_artist, raw_dedication) = if content_type.starts_with("multipart/form-data") {
        let mut multipart = Multipart::from_request(req, &state)
            .await
            .map_err(|e| {
                warn!("Invalid multipart form on /api/requests/submit: {e}");
                ApiError::bad_request("Invalid multipart form")
            })?;
        let mut t = String::new();
        let mut a = String::new();
        let mut d = String::new();
        while let Some(field) = multipart.next_field().await.map_err(|e| {
            warn!("Invalid multipart field on /api/requests/submit: {e}");
            ApiError::bad_request("Invalid multipart field")
        })? {
            match field.name() {
                Some("title") => t = field.text().await.unwrap_or_default(),
                Some("artist") => a = field.text().await.unwrap_or_default(),
                Some("dedication") => d = field.text().await.unwrap_or_default(),
                _ => {}
            }
        }
        (t, a, d)
    } else if content_type.starts_with("application/json") {
        let Json(form) = Json::<SubmitRequestForm>::from_request(req, &state)
            .await
            .map_err(|e| {
                warn!("Invalid JSON body on /api/requests/submit: {e}");
                ApiError::bad_request("Invalid JSON body")
            })?;
        (form.title, form.artist, form.dedication)
    } else {
        let Form(form) = Form::<SubmitRequestForm>::from_request(req, &state)
            .await
            .map_err(|e| {
                warn!("Invalid form body on /api/requests/submit: {e}");
                ApiError::bad_request("Invalid form body")
            })?;
        (form.title, form.artist, form.dedication)
    };

    if raw_title.trim().is_empty() {
        return Err(ApiError::bad_request("Song title or link is required"));
    }
    validate_download_query(&raw_title).map_err(ApiError::bad_request)?;

    let mut safe_title = sanitize_metadata_value(Some(&raw_title), 200);
    if safe_title.is_empty() {
        safe_title = "Untitled Song".to_string();
    }
    let mut safe_artist = sanitize_metadata_value(Some(&raw_artist), 200);
    if safe_artist.is_empty() {
        safe_artist = "Unknown Artist".to_string();
    }
    let safe_dedication = sanitize_metadata_value(Some(&raw_dedication), 160);

    let rules = load_station_rules(&state.db).await;

    // Fast path: reuse an already-downloaded Media Library MP3 when the URL matches.
    if let Ok(Some(cached)) = find_library_by_source_url(&state.db, &raw_title).await {
        if rules
            .matching_blocked_keyword(&[&cached.title, &cached.artist, &safe_dedication])
            .is_some()
        {
            return Err(ApiError::bad_request(
                "Request blocked by the station's content filter.",
            ));
        }
        if rules.exceeds_max_duration(cached.duration_seconds) {
            return Err(ApiError::bad_request(format!(
                "Track exceeds maximum allowed duration of {} seconds.",
                rules.max_duration_secs
            )));
        }
        if let Some(violation) = check_request_cooldowns(
            &state.db,
            &rules,
            &cached.title,
            &cached.artist,
            Some(cached.id),
        )
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
        {
            return Err(ApiError::conflict(violation.client_message()));
        }

        let initial_status = if rules.auto_approve { "approved" } else { "pending" };
        let res = sqlx::query(
            "INSERT INTO music_requests \
             (user_id, title, artist, mp3_path, duration_seconds, status, source_type, \
              thumbnail_url, loudness_lufs, dedication, library_id) \
             VALUES (?, ?, ?, ?, ?, ?, 'text_request', ?, ?, ?, ?)",
        )
        .bind(user.id)
        .bind(&cached.title)
        .bind(&cached.artist)
        .bind(&cached.mp3_path)
        .bind(cached.duration_seconds)
        .bind(initial_status)
        .bind(&cached.thumbnail_url)
        .bind(cached.loudness_lufs)
        .bind(&safe_dedication)
        .bind(cached.id)
        .execute(&state.db)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;

        let request_id = res.last_insert_rowid();
        if let Some(rewritten_cover) = rewrite_scoped_cover_url(&cached.thumbnail_url, request_id) {
            let _ = sqlx::query("UPDATE music_requests SET thumbnail_url = ? WHERE id = ?")
                .bind(&rewritten_cover)
                .bind(request_id)
                .execute(&state.db)
                .await;
        }
        let detail = format!(
            "Submitted request {} reusing Media Library track {} ({})",
            request_id, cached.id, cached.title
        );
        let _ = add_audit_log(
            &state.db,
            Some(user.id),
            "submit_request_library_hit",
            Some(&detail),
            Some(&ip),
            Some("media"),
            Some("POST"),
            Some("/api/requests/submit"),
            None,
        )
        .await;
        state.emit_event(AppEvent::QueueUpdated);
        spawn_webhook_dispatch(
            state.db.clone(),
            WebhookNotification::NewRequest {
                title: cached.title.clone(),
                artist: cached.artist.clone(),
                requester: user.username.clone(),
                source_type: "library".to_string(),
                status: initial_status.to_string(),
                dedication: safe_dedication.clone(),
            },
        );

        return Ok(Json(json!({
            "status": "success",
            "request_id": request_id,
            "reused_from_library": true,
        })));
    }

    let Some(queue_guard) = state.try_reserve_download_slot() else {
        return Err(ApiError::too_many_requests(
            "Download queue is busy. Please try again shortly.",
        ));
    };

    if rules
        .matching_blocked_keyword(&[&safe_title, &safe_artist, &safe_dedication])
        .is_some()
    {
        return Err(ApiError::bad_request(
            "Request blocked by the station's content filter.",
        ));
    }
    if let Some(violation) =
        check_request_cooldowns(&state.db, &rules, &safe_title, &safe_artist, None)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?
    {
        return Err(ApiError::conflict(violation.client_message()));
    }

    let initial_status = if rules.auto_approve { "approved" } else { "pending" };
    let res = sqlx::query(
        "INSERT INTO music_requests (user_id, title, artist, duration_seconds, status, source_type, dedication) VALUES (?, ?, ?, 0, ?, 'text_request', ?)",
    )
    .bind(user.id)
    .bind(&safe_title)
    .bind(&safe_artist)
    .bind(initial_status)
    .bind(&safe_dedication)
    .execute(&state.db)
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;

    let request_id = res.last_insert_rowid();
    let detail = format!("Submitted text request: {safe_title} by {safe_artist}");
    let _ = add_audit_log(
        &state.db,
        Some(user.id),
        "submit_request",
        Some(&detail),
        Some(&ip),
        None,
        None,
        None,
        None,
    )
    .await;

    let pool = state.db.clone();
    let cfg = state.config.clone();
    let query_str = raw_title;
    let uid = Some(user.id);
    let semaphore = Arc::clone(&state.download_semaphore);
    let events = state.events.clone();
    tokio::spawn(async move {
        download_audio_task(
            pool,
            cfg,
            query_str,
            request_id,
            uid,
            ip,
            semaphore,
            queue_guard,
            events,
        )
        .await;
    });

    state.emit_event(AppEvent::QueueUpdated);
    spawn_webhook_dispatch(
        state.db.clone(),
        WebhookNotification::NewRequest {
            title: safe_title.clone(),
            artist: safe_artist.clone(),
            requester: user.username.clone(),
            source_type: "text_request".to_string(),
            status: initial_status.to_string(),
            dedication: safe_dedication.clone(),
        },
    );

    Ok(Json(json!({
        "status": "success",
        "request_id": request_id,
    })))
}

async fn read_bounded_field_text(
    mut field: axum::extract::multipart::Field<'_>,
    max_bytes: usize,
) -> String {
    let mut buf = Vec::new();
    while let Ok(Some(chunk)) = field.chunk().await {
        let remaining = max_bytes.saturating_sub(buf.len());
        if remaining == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
    }
    String::from_utf8_lossy(&buf).into_owned()
}

struct StreamedUpload {
    temp_path: tempfile::TempPath,
    total_bytes: usize,
    header_bytes: Vec<u8>,
    scanner: StreamingThreatScanner,
}

async fn upload_request(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    mut multipart: Multipart,
) -> Result<Json<Value>, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let user = state
        .require_permission(&headers, peer, "upload_media")
        .await?;
    let ip = get_client_ip(peer, &headers);

    if let Some(ban) = get_ban_status(&state.db, Some(user.id), Some(&ip))
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
    {
        return Err(ApiError::forbidden(format!("Access blocked: {}", ban.reason)));
    }

    if let Some(link_id) = user.source_link_id {
        match check_user_link_quota(&state.db, user.id, link_id, true)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?
        {
            LinkQuotaCheck::Allowed => {}
            LinkQuotaCheck::Forbidden(reason) => return Err(ApiError::forbidden(reason)),
            LinkQuotaCheck::RateLimited(reason) => return Err(ApiError::too_many_requests(reason)),
        }
    }

    let max_bytes = state.config.max_upload_size_bytes;
    let mut title = String::new();
    let mut artist = String::new();
    let mut dedication = String::new();
    let mut filename = String::new();
    let mut streamed: Option<StreamedUpload> = None;

    while let Some(mut field) = multipart.next_field().await.map_err(|e| {
        warn!("Invalid multipart upload on /api/requests/upload: {e}");
        ApiError::bad_request("Invalid multipart upload")
    })? {
        let name = field.name().unwrap_or("").to_string();
        match name.as_str() {
            "title" => {
                title = read_bounded_field_text(field, 1024).await;
            }
            "artist" => {
                artist = read_bounded_field_text(field, 1024).await;
            }
            "dedication" => {
                dedication = read_bounded_field_text(field, 1024).await;
            }
            "file" => {
                filename = field.file_name().unwrap_or("upload.mp3").to_string();
                let named_tmp = tempfile::Builder::new()
                    .suffix(safe_audio_temp_suffix(&filename))
                    .tempfile()
                    .map_err(|e| ApiError::internal(format!("Failed to create upload temp file: {e}")))?;
                let (std_file, temp_path) = named_tmp.into_parts();
                let mut async_file = tokio::fs::File::from_std(std_file);

                let mut total_bytes: usize = 0;
                let mut header_bytes = Vec::with_capacity(8192);
                let mut scanner = StreamingThreatScanner::new();

                while let Some(chunk) = field.chunk().await.map_err(|e| {
                    warn!("Failed reading upload chunk on /api/requests/upload: {e}");
                    ApiError::bad_request("Failed reading upload")
                })? {
                    let next_total = total_bytes.saturating_add(chunk.len());
                    if next_total > max_bytes {
                        drop(async_file);
                        drop(temp_path);
                        return Err(ApiError::payload_too_large("File too large"));
                    }

                    if header_bytes.len() < 8192 {
                        let take = (8192 - header_bytes.len()).min(chunk.len());
                        header_bytes.extend_from_slice(&chunk[..take]);
                    }
                    scanner.feed(&chunk);
                    async_file
                        .write_all(&chunk)
                        .await
                        .map_err(|e| ApiError::internal(format!("Failed buffering upload: {e}")))?;
                    total_bytes = next_total;
                }

                async_file
                    .flush()
                    .await
                    .map_err(|e| ApiError::internal(format!("Failed flushing upload: {e}")))?;
                drop(async_file);

                streamed = Some(StreamedUpload {
                    temp_path,
                    total_bytes,
                    header_bytes,
                    scanner,
                });
            }
            _ => {}
        }
    }

    let uploaded =
        streamed.ok_or_else(|| ApiError::bad_request("Missing uploaded MP3 file"))?;

    if let Err(err_msg) = validate_streamed_mp3(
        &filename,
        uploaded.total_bytes,
        max_bytes,
        &uploaded.header_bytes,
        &uploaded.scanner,
    ) {
        let _ = quarantine_file_from_path(
            uploaded.temp_path.as_ref(),
            &filename,
            &err_msg,
            &state.config.quarantine_dir,
        );
        return Err(ApiError::bad_request(err_msg));
    }

    let upload_dir = state.config.upload_dir.clone();
    let ffmpeg_path = state.config.ffmpeg_path.clone();
    let ffprobe_path = state.config.ffprobe_path.clone();
    let temp_path_guard = uploaded.temp_path;

    let (saved_path, metadata) = tokio::task::spawn_blocking(move || {
        // Extract original ID3 tags BEFORE ffmpeg strips metadata during re-encoding.
        let mut orig_meta = extract_mp3_metadata(&ffprobe_path, temp_path_guard.as_ref());
        let saved = save_mp3_from_path(temp_path_guard.as_ref(), &upload_dir, &ffmpeg_path)?;
        let saved_meta = extract_mp3_metadata(&ffprobe_path, &saved);
        if saved_meta.duration > 0.0 {
            orig_meta.duration = saved_meta.duration;
        }
        orig_meta.has_cover_art = saved_meta.has_cover_art;
        drop(temp_path_guard);
        Ok::<_, String>((saved, orig_meta))
    })
    .await
    .map_err(|e| ApiError::internal(format!("Upload processing task panicked: {e}")))?
    .map_err(ApiError::internal)?;
    let mut safe_title = sanitize_metadata_value(Some(&title), 200);
    if safe_title.is_empty() || safe_title == "Untitled Song" {
        let meta_title = sanitize_metadata_value(Some(&metadata.title), 200);
        safe_title = if meta_title.is_empty() {
            "Untitled Song".to_string()
        } else {
            meta_title
        };
    }

    let mut safe_artist = sanitize_metadata_value(Some(&artist), 200);
    if safe_artist.is_empty() || safe_artist == "Unknown Artist" {
        let meta_artist = sanitize_metadata_value(Some(&metadata.artist), 200);
        safe_artist = if meta_artist.is_empty() {
            "Unknown Artist".to_string()
        } else {
            meta_artist
        };
    }

    let safe_dedication = sanitize_metadata_value(Some(&dedication), 160);

    let rules = load_station_rules(&state.db).await;
    if rules
        .matching_blocked_keyword(&[&safe_title, &safe_artist, &safe_dedication])
        .is_some()
    {
        let _ = fs::remove_file(&saved_path);
        return Err(ApiError::bad_request(
            "Upload blocked by the station's content filter.",
        ));
    }
    if rules.exceeds_max_duration(metadata.duration) {
        let _ = fs::remove_file(&saved_path);
        return Err(ApiError::bad_request(format!(
            "Track exceeds maximum allowed duration of {} seconds.",
            rules.max_duration_secs
        )));
    }
    if let Some(violation) =
        check_request_cooldowns(&state.db, &rules, &safe_title, &safe_artist, None)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?
    {
        let _ = fs::remove_file(&saved_path);
        return Err(ApiError::conflict(violation.client_message()));
    }

    let initial_status = if rules.auto_approve { "approved" } else { "pending" };
    let (final_path_str, cached_lufs, library_id, reused_from_library) =
        match register_or_dedup_media(
            &state.db,
            &safe_title,
            &safe_artist,
            &saved_path,
            None,
            metadata.duration,
            None,
            "",
            "upload",
        )
        .await
        {
            Ok(reg) => (
                reg.mp3_path,
                reg.loudness_lufs,
                Some(reg.library_id),
                reg.reused_existing,
            ),
            Err(err) => {
                warn!("Media library registration failed for upload: {err}");
                (saved_path.to_string_lossy().into_owned(), None, None, false)
            }
        };

    let res = sqlx::query(
        "INSERT INTO music_requests \
         (user_id, title, artist, status, source_type, mp3_path, duration_seconds, loudness_lufs, dedication, library_id) \
         VALUES (?, ?, ?, ?, 'upload', ?, ?, ?, ?, ?)",
    )
    .bind(user.id)
    .bind(&safe_title)
    .bind(&safe_artist)
    .bind(initial_status)
    .bind(&final_path_str)
    .bind(metadata.duration)
    .bind(cached_lufs)
    .bind(&safe_dedication)
    .bind(library_id)
    .execute(&state.db)
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;

    let request_id = res.last_insert_rowid();
    if metadata.has_cover_art {
        let cover_url = format!("/admin/api/requests/{request_id}/cover");
        let _ = sqlx::query("UPDATE music_requests SET thumbnail_url = ? WHERE id = ?")
            .bind(&cover_url)
            .bind(request_id)
            .execute(&state.db)
            .await;
        if let Some(lib_id) = library_id {
            let _ = sqlx::query(
                "UPDATE media_library SET thumbnail_url = ? WHERE id = ? AND thumbnail_url = ''",
            )
            .bind(&cover_url)
            .bind(lib_id)
            .execute(&state.db)
            .await;
        }
    }
    if rules.library_max_mb > 0 {
        let _ = enforce_library_disk_quota(&state.db, rules.library_max_mb).await;
    }
    let detail = format!("Uploaded mp3 request: {safe_title} by {safe_artist}");
    let _ = add_audit_log(
        &state.db,
        Some(user.id),
        "submit_upload",
        Some(&detail),
        Some(&ip),
        None,
        None,
        None,
        None,
    )
    .await;

    state.emit_event(AppEvent::QueueUpdated);
    spawn_webhook_dispatch(
        state.db.clone(),
        WebhookNotification::NewRequest {
            title: safe_title.clone(),
            artist: safe_artist.clone(),
            requester: user.username.clone(),
            source_type: "upload".to_string(),
            status: initial_status.to_string(),
            dedication: safe_dedication.clone(),
        },
    );

    // Enrich missing artist / cover art asynchronously via MusicBrainz / Cover Art Archive / Last.fm.
    if state.config.metadata_enrichment_enabled {
        let initial_thumb = if metadata.has_cover_art {
            format!("/admin/api/requests/{request_id}/cover")
        } else {
            String::new()
        };
        spawn_background_enrichment(
            state.db.clone(),
            request_id,
            library_id,
            safe_title.clone(),
            safe_artist.clone(),
            initial_thumb,
            state.config.lastfm_api_key.clone(),
            state.events.clone(),
        );
    }

    // Analyze EBU R128 loudness asynchronously if not already cached in Media Library.
    if cached_lufs.is_none() {
        let db_loudness = state.db.clone();
        let ffmpeg_loudness = state.config.ffmpeg_path.clone();
        let events_loudness = state.events.clone();
        let loudness_path = std::path::PathBuf::from(&final_path_str);
        tokio::spawn(async move {
            if let Some(lufs) = measure_loudness_lufs_async(&ffmpeg_loudness, &loudness_path).await {
                if sqlx::query(
                    "UPDATE music_requests SET loudness_lufs = ? WHERE id = ? AND status != 'rejected'",
                )
                .bind(lufs)
                .bind(request_id)
                .execute(&db_loudness)
                .await
                .is_ok()
                {
                    if let Some(lib_id) = library_id {
                        let _ = sqlx::query(
                            "UPDATE media_library SET loudness_lufs = ? WHERE id = ?",
                        )
                        .bind(lufs)
                        .bind(lib_id)
                        .execute(&db_loudness)
                        .await;
                    }
                    let _ = events_loudness.send(AppEvent::QueueUpdated);
                }
            }
        });
    }

    Ok(Json(json!({
        "status": "success",
        "request_id": request_id,
        "reused_from_library": reused_from_library,
    })))
}

async fn sse_events(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let user = state
        .require_permission(&headers, peer_ip_from_opt(connect_info), "view_queue")
        .await?;
    let is_staff = has_permission(&user.role, "view_dashboard");

    let mut rx = state.events.subscribe();
    let (mut writer, reader) = tokio::io::duplex(4096);

    tokio::spawn(async move {
        if writer.write_all(b": connected\n\n").await.is_err() || writer.flush().await.is_err() {
            return;
        }
        let mut keepalive = tokio::time::interval(std::time::Duration::from_secs(20));
        keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        keepalive.tick().await; // consume immediate first tick

        loop {
            tokio::select! {
                recv = rx.recv() => {
                    match recv {
                        Ok(ev) => {
                            if !is_staff
                                && !matches!(
                                    ev,
                                    AppEvent::QueueUpdated
                                        | AppEvent::PlayerUpdated
                                        | AppEvent::ReactionPosted
                                        | AppEvent::DisplayUpdated
                                )
                            {
                                continue;
                            }
                            let payload = serde_json::to_string(&ev)
                                .unwrap_or_else(|_| r#"{"type":"queue_updated"}"#.to_string());
                            let frame = format!("event: {}\ndata: {payload}\n\n", ev.event_name());
                            if writer.write_all(frame.as_bytes()).await.is_err()
                                || writer.flush().await.is_err()
                            {
                                break;
                            }
                        }
                        Err(RecvError::Lagged(_)) => {
                            let frame = "event: queue_updated\ndata: {\"type\":\"queue_updated\"}\n\n";
                            if writer.write_all(frame.as_bytes()).await.is_err()
                                || writer.flush().await.is_err()
                            {
                                break;
                            }
                        }
                        Err(RecvError::Closed) => break,
                    }
                }
                _ = keepalive.tick() => {
                    if writer.write_all(b": keep-alive\n\n").await.is_err()
                        || writer.flush().await.is_err()
                    {
                        break;
                    }
                }
            }
        }
    });

    let stream = ReaderStream::new(reader);
    let mut resp = Body::from_stream(stream).into_response();
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream; charset=utf-8"),
    );
    resp.headers_mut().insert(
        header::HeaderName::from_static("x-accel-buffering"),
        HeaderValue::from_static("no"),
    );
    Ok(resp)
}

/// Compute 1-based queue position and estimated wait seconds for every `approved` track
/// in exact fair playback order.
async fn compute_approved_eta_map(
    state: &AppState,
) -> Result<HashMap<i64, (usize, f64)>, sqlx::Error> {
    let approved: Vec<(i64, f64)> = sqlx::query_as(
        r#"WITH ranked AS (
               SELECT r.id, r.duration_seconds, r.priority, r.queue_position, r.created_at,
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
           )
           SELECT id, duration_seconds
           FROM ranked
           ORDER BY
               CASE WHEN queue_position IS NOT NULL THEN 0 ELSE 1 END ASC,
               queue_position ASC,
               priority DESC,
               (vote_count - (user_slot * 2)) DESC,
               created_at ASC,
               id ASC"#,
    )
    .fetch_all(&state.db)
    .await?;

    let status = state.player.get_status();
    let mut cumulative_secs = if status.is_playing && !status.is_live && status.duration > 0.0 {
        (status.duration - status.elapsed).max(0.0)
    } else {
        0.0
    };

    let mut map = HashMap::with_capacity(approved.len());
    for (idx, (id, duration_seconds)) in approved.into_iter().enumerate() {
        map.insert(id, (idx + 1, cumulative_secs.round()));
        let track_len = if duration_seconds.is_finite() && duration_seconds > 0.0 {
            duration_seconds
        } else {
            180.0
        };
        cumulative_secs += track_len;
    }
    Ok(map)
}

async fn get_queue(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
) -> Result<Json<Vec<QueueItem>>, ApiError> {
    let user = state
        .require_permission(&headers, peer_ip_from_opt(connect_info), "view_queue")
        .await?;

    let rows: Vec<QueueItemRow> = if has_permission(&user.role, "manage_requests") {
        sqlx::query_as(
            r#"WITH ranked AS (
                   SELECT r.id, r.user_id, r.title, r.artist, r.duration_seconds, r.status, r.source_type,
                          r.created_at, r.is_looping, r.thumbnail_url, r.dedication, r.priority, r.queue_position,
                          (SELECT COUNT(*) FROM request_votes v WHERE v.request_id = r.id) AS vote_count,
                          EXISTS(SELECT 1 FROM request_votes v WHERE v.request_id = r.id AND v.user_id = ?) AS user_voted,
                          CASE
                              WHEN r.status = 'playing' THEN 0
                              WHEN r.status = 'approved' THEN 1
                              ELSE 2
                          END AS status_group,
                          CASE
                              WHEN r.status = 'approved' THEN
                                  (ROW_NUMBER() OVER (
                                      PARTITION BY r.status, COALESCE(r.user_id, -r.id)
                                      ORDER BY
                                          CASE WHEN r.queue_position IS NOT NULL THEN 0 ELSE 1 END ASC,
                                          r.queue_position ASC,
                                          r.priority DESC,
                                          r.created_at ASC,
                                          r.id ASC
                                  ) - 1)
                              ELSE 0
                          END AS user_slot
                   FROM music_requests r
                   WHERE r.status IN ('pending', 'approved', 'playing')
               )
               SELECT id, user_id, title, artist, duration_seconds, status, source_type, created_at,
                      is_looping, thumbnail_url, dedication, vote_count, user_voted
               FROM ranked
               ORDER BY
                   status_group ASC,
                   CASE WHEN status_group = 1 AND queue_position IS NOT NULL THEN 0 ELSE 1 END ASC,
                   CASE WHEN status_group = 1 THEN queue_position ELSE NULL END ASC,
                   CASE WHEN status_group = 1 THEN priority ELSE 0 END DESC,
                   CASE WHEN status_group = 1 THEN (vote_count - (user_slot * 2)) ELSE 0 END DESC,
                   created_at ASC,
                   id ASC"#,
        )
        .bind(user.id)
        .fetch_all(&state.db)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
    } else {
        sqlx::query_as(
            r#"WITH ranked AS (
                   SELECT r.id, r.user_id, r.title, r.artist, r.duration_seconds, r.status, r.source_type,
                          r.created_at, r.is_looping, r.thumbnail_url, r.dedication, r.priority, r.queue_position,
                          (SELECT COUNT(*) FROM request_votes v WHERE v.request_id = r.id) AS vote_count,
                          EXISTS(SELECT 1 FROM request_votes v WHERE v.request_id = r.id AND v.user_id = ?) AS user_voted,
                          CASE
                              WHEN r.status = 'playing' THEN 0
                              WHEN r.status = 'approved' THEN 1
                              ELSE 2
                          END AS status_group,
                          CASE
                              WHEN r.status = 'approved' THEN
                                  (ROW_NUMBER() OVER (
                                      PARTITION BY r.status, COALESCE(r.user_id, -r.id)
                                      ORDER BY
                                          CASE WHEN r.queue_position IS NOT NULL THEN 0 ELSE 1 END ASC,
                                          r.queue_position ASC,
                                          r.priority DESC,
                                          r.created_at ASC,
                                          r.id ASC
                                  ) - 1)
                              ELSE 0
                          END AS user_slot
                   FROM music_requests r
                   WHERE r.status IN ('approved', 'playing') OR (r.status = 'pending' AND r.user_id = ?)
               )
               SELECT id, user_id, title, artist, duration_seconds, status, source_type, created_at,
                      is_looping, thumbnail_url, dedication, vote_count, user_voted
               FROM ranked
               ORDER BY
                   status_group ASC,
                   CASE WHEN status_group = 1 AND queue_position IS NOT NULL THEN 0 ELSE 1 END ASC,
                   CASE WHEN status_group = 1 THEN queue_position ELSE NULL END ASC,
                   CASE WHEN status_group = 1 THEN priority ELSE 0 END DESC,
                   CASE WHEN status_group = 1 THEN (vote_count - (user_slot * 2)) ELSE 0 END DESC,
                   created_at ASC,
                   id ASC"#,
        )
        .bind(user.id)
        .bind(user.id)
        .fetch_all(&state.db)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
    };

    let eta_map = compute_approved_eta_map(&state)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;

    let items = rows
        .into_iter()
        .map(|row| {
            let (queue_position, estimated_wait_seconds) = if row.status == "playing" {
                (Some(0), Some(0.0))
            } else if let Some(&(pos, eta)) = eta_map.get(&row.id) {
                (Some(pos), Some(eta))
            } else {
                (None, None)
            };
            QueueItem {
                id: row.id,
                title: row.title,
                artist: row.artist,
                duration_seconds: row.duration_seconds,
                status: row.status,
                source_type: row.source_type,
                created_at: row.created_at,
                is_looping: row.is_looping,
                thumbnail_url: row.thumbnail_url,
                dedication: row.dedication.filter(|d| !d.is_empty()),
                vote_count: row.vote_count,
                user_voted: row.user_voted,
                is_mine: row.user_id == Some(user.id),
                queue_position,
                estimated_wait_seconds,
            }
        })
        .collect();

    Ok(Json(items))
}

async fn get_my_requests(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
) -> Result<Json<Vec<MyRequestItem>>, ApiError> {
    let user = state
        .require_permission(&headers, peer_ip_from_opt(connect_info), "view_queue")
        .await?;

    let rows: Vec<MyRequestRow> = sqlx::query_as(
        "SELECT r.id, r.title, r.artist, r.duration_seconds, r.status, r.source_type, \
                r.created_at, r.reject_reason, r.dedication, r.thumbnail_url, \
                (SELECT COUNT(*) FROM request_votes v WHERE v.request_id = r.id) AS vote_count \
         FROM music_requests r \
         WHERE r.user_id = ? \
         ORDER BY r.created_at DESC, r.id DESC \
         LIMIT 50",
    )
    .bind(user.id)
    .fetch_all(&state.db)
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;

    let eta_map = compute_approved_eta_map(&state)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;

    let items = rows
        .into_iter()
        .map(|row| {
            let (queue_position, estimated_wait_seconds) = if row.status == "playing" {
                (Some(0), Some(0.0))
            } else if let Some(&(pos, eta)) = eta_map.get(&row.id) {
                (Some(pos), Some(eta))
            } else {
                (None, None)
            };
            let can_cancel = matches!(row.status.as_str(), "pending" | "approved");
            MyRequestItem {
                id: row.id,
                title: row.title,
                artist: row.artist,
                duration_seconds: row.duration_seconds,
                status: row.status,
                source_type: row.source_type,
                created_at: row.created_at,
                reject_reason: row.reject_reason.filter(|s| !s.is_empty()),
                dedication: row.dedication.filter(|s| !s.is_empty()),
                thumbnail_url: row.thumbnail_url,
                vote_count: row.vote_count,
                queue_position,
                estimated_wait_seconds,
                can_cancel,
            }
        })
        .collect();

    Ok(Json(items))
}

async fn get_now_playing(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
) -> Result<Json<NowPlayingResponse>, ApiError> {
    let user = state
        .require_permission(&headers, peer_ip_from_opt(connect_info), "view_queue")
        .await?;

    let status = state.player.get_status();
    let track: Option<NowPlayingTrack> = sqlx::query_as(
        "SELECT r.id, r.title, r.artist, r.thumbnail_url, r.dedication, r.is_looping, \
                (SELECT COUNT(*) FROM request_votes v WHERE v.request_id = r.id) AS vote_count \
         FROM music_requests r \
         WHERE r.status = 'playing' \
         ORDER BY r.id DESC LIMIT 1",
    )
    .fetch_optional(&state.db)
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?
    .map(|mut t: NowPlayingTrack| {
        t.dedication = t.dedication.filter(|d| !d.is_empty());
        t
    });

    let rules = load_station_rules(&state.db).await;
    let display_cfg = load_display_config(&state.db).await;
    let (skip_votes, user_voted_skip, reactions, user_favorited) = if let Some(ref t) = track {
        let count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM skip_votes WHERE request_id = ?")
                .bind(t.id)
                .fetch_one(&state.db)
                .await
                .unwrap_or(0);
        let voted: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM skip_votes WHERE request_id = ? AND user_id = ?",
        )
        .bind(t.id)
        .bind(user.id)
        .fetch_one(&state.db)
        .await
        .unwrap_or(0);
        let rx = get_track_reactions(&state.db, t.id)
            .await
            .unwrap_or_default();
        let fav = is_request_favorited_by_user(&state.db, user.id, t.id).await;
        (count, voted > 0, rx, fav)
    } else {
        (0, false, ReactionCounts::default(), false)
    };
    let dj_live = if display_cfg.show_dj_banner {
        state
            .active_dj
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|u| u.username.clone()))
    } else {
        None
    };

    Ok(Json(NowPlayingResponse {
        is_playing: status.is_playing || track.is_some(),
        is_paused: status.is_paused,
        is_live: status.is_live,
        elapsed: status.elapsed,
        duration: status.duration,
        track,
        skip_votes,
        skip_threshold: rules.skip_vote_threshold,
        user_voted_skip,
        reactions,
        user_favorited,
        dj_live,
        public_guest_library_browse: display_cfg.public_guest_library_browse,
        venue_name: display_cfg.venue_name,
        accent_color: display_cfg.accent_color,
    }))
}

async fn toggle_skip_vote(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let user = state
        .require_permission(&headers, peer, "view_queue")
        .await?;
    let ip = get_client_ip(peer, &headers);

    if let Some(ban) = get_ban_status(&state.db, Some(user.id), Some(&ip))
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
    {
        return Err(ApiError::forbidden(format!("Access blocked: {}", ban.reason)));
    }

    let rules = load_station_rules(&state.db).await;
    if rules.skip_vote_threshold <= 0 {
        return Err(ApiError::forbidden(
            "Vote-to-Skip is disabled on this station.",
        ));
    }

    let expected_gen = state.player.current_generation();
    let playing: Option<(i64, String, Option<String>)> = sqlx::query_as(
        "SELECT id, title, artist FROM music_requests WHERE status = 'playing' ORDER BY id DESC LIMIT 1",
    )
    .fetch_optional(&state.db)
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;

    let Some((req_id, title, artist)) = playing else {
        return Err(ApiError::not_found("No track is currently playing."));
    };

    let already: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM skip_votes WHERE request_id = ? AND user_id = ?",
    )
    .bind(req_id)
    .bind(user.id)
    .fetch_one(&state.db)
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;

    let voted = if already > 0 {
        sqlx::query("DELETE FROM skip_votes WHERE request_id = ? AND user_id = ?")
            .bind(req_id)
            .bind(user.id)
            .execute(&state.db)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?;
        false
    } else {
        sqlx::query("INSERT OR IGNORE INTO skip_votes (request_id, user_id) VALUES (?, ?)")
            .bind(req_id)
            .bind(user.id)
            .execute(&state.db)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?;
        true
    };

    let skip_votes: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM skip_votes WHERE request_id = ?")
            .bind(req_id)
            .fetch_one(&state.db)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?;

    if skip_votes >= rules.skip_vote_threshold {
        // Atomically claim the skip transition so concurrent threshold-crossing votes never double-skip.
        let claimed = sqlx::query("DELETE FROM skip_votes WHERE request_id = ?")
            .bind(req_id)
            .execute(&state.db)
            .await
            .map(|r| r.rows_affected() > 0)
            .unwrap_or(false);

        if claimed {
            mark_request_history_skipped(&state.db, req_id).await;
            let _ = advance_queue(
                &state.db,
                &state.player,
                &state.advance_lock,
                &state.events,
                Some(expected_gen),
                true,
            )
            .await;

            let detail = format!(
                "Vote-to-Skip triggered on track {req_id} ('{title}') with {skip_votes}/{} votes",
                rules.skip_vote_threshold
            );
            let _ = add_audit_log(
                &state.db,
                Some(user.id),
                "vote_skip_triggered",
                Some(&detail),
                Some(&ip),
                Some("media"),
                Some("POST"),
                Some("/api/requests/now-playing/skip-vote"),
                None,
            )
            .await;

            spawn_webhook_dispatch(
                state.db.clone(),
                WebhookNotification::TrackSkipped {
                    title,
                    artist: artist.unwrap_or_else(|| "Unknown Artist".to_string()),
                    reason: format!(
                        "Reached {skip_votes}/{} guest skip votes",
                        rules.skip_vote_threshold
                    ),
                },
            );
        }

        return Ok(Json(json!({
            "status": "skipped",
            "skipped": true,
            "voted": false,
            "skip_votes": skip_votes,
            "skip_threshold": rules.skip_vote_threshold,
        })));
    }

    state.emit_event(AppEvent::PlayerUpdated);
    Ok(Json(json!({
        "status": "success",
        "skipped": false,
        "voted": voted,
        "skip_votes": skip_votes,
        "skip_threshold": rules.skip_vote_threshold,
    })))
}

async fn cancel_own_request(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Path(request_id): Path<i64>,
) -> Result<Json<Value>, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let user = state
        .require_permission(&headers, peer, "view_queue")
        .await?;
    let ip = get_client_ip(peer, &headers);

    if let Some(ban) = get_ban_status(&state.db, Some(user.id), Some(&ip))
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
    {
        return Err(ApiError::forbidden(format!("Access blocked: {}", ban.reason)));
    }

    let row: Option<(Option<i64>, String, Option<String>)> =
        sqlx::query_as("SELECT user_id, status, mp3_path FROM music_requests WHERE id = ?")
            .bind(request_id)
            .fetch_optional(&state.db)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?;

    let Some((owner_id, status, mp3_path)) = row else {
        return Err(ApiError::not_found("Request not found"));
    };

    if owner_id != Some(user.id) {
        return Err(ApiError::forbidden(
            "You can only cancel your own requests.",
        ));
    }

    if !matches!(status.as_str(), "pending" | "approved") {
        return Err(ApiError::conflict(
            "Only pending or queued requests can be cancelled.",
        ));
    }

    sqlx::query("DELETE FROM music_requests WHERE id = ? AND user_id = ?")
        .bind(request_id)
        .bind(user.id)
        .execute(&state.db)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;

    if let Some(path) = mp3_path.filter(|p| !p.is_empty()) {
        remove_mp3_if_unreferenced(&state.db, &path, None).await;
    }

    let detail = format!("Guest cancelled own request {request_id}");
    let _ = add_audit_log(
        &state.db,
        Some(user.id),
        "cancel_own_request",
        Some(&detail),
        Some(&ip),
        Some("media"),
        Some("DELETE"),
        Some("/api/requests/cancel"),
        None,
    )
    .await;

    state.emit_event(AppEvent::QueueUpdated);
    Ok(Json(json!({"status": "success", "request_id": request_id})))
}

async fn toggle_vote(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Path(request_id): Path<i64>,
) -> Result<Json<Value>, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let user = state
        .require_permission(&headers, peer, "view_queue")
        .await?;
    let ip = get_client_ip(peer, &headers);

    if let Some(ban) = get_ban_status(&state.db, Some(user.id), Some(&ip))
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
    {
        return Err(ApiError::forbidden(format!("Access blocked: {}", ban.reason)));
    }

    let status: Option<String> =
        sqlx::query_scalar("SELECT status FROM music_requests WHERE id = ?")
            .bind(request_id)
            .fetch_optional(&state.db)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?;

    let Some(status) = status else {
        return Err(ApiError::not_found("Request not found"));
    };
    if status != "approved" {
        return Err(ApiError::bad_request(
            "Only approved queued tracks can be voted on.",
        ));
    }

    let deleted = sqlx::query("DELETE FROM request_votes WHERE request_id = ? AND user_id = ?")
        .bind(request_id)
        .bind(user.id)
        .execute(&state.db)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
        .rows_affected();

    let voted = if deleted > 0 {
        false
    } else {
        sqlx::query("INSERT OR IGNORE INTO request_votes (request_id, user_id) VALUES (?, ?)")
            .bind(request_id)
            .bind(user.id)
            .execute(&state.db)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?;
        true
    };

    let vote_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM request_votes WHERE request_id = ?")
            .bind(request_id)
            .fetch_one(&state.db)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?;

    state.emit_event(AppEvent::QueueUpdated);

    Ok(Json(json!({
        "status": "success",
        "request_id": request_id,
        "voted": voted,
        "vote_count": vote_count,
    })))
}

async fn admin_get_requests(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Query(query): Query<AdminRequestsQuery>,
) -> Result<Response, ApiError> {
    state
        .require_permission(&headers, peer_ip_from_opt(connect_info), "manage_requests")
        .await?;

    let limit = query.limit.unwrap_or(200).clamp(1, 500);
    let offset = query.offset.unwrap_or(0).max(0);
    let status = query.status.filter(|s| !s.is_empty());

    let (total, rows): (i64, Vec<AdminRequestItem>) = match status {
        Some(status) => {
            let total: i64 =
                sqlx::query_scalar("SELECT COUNT(*) FROM music_requests WHERE status = ?")
                    .bind(&status)
                    .fetch_one(&state.db)
                    .await
                    .map_err(|e| ApiError::internal(e.to_string()))?;
            let rows = sqlx::query_as(
                r#"WITH ranked AS (
                       SELECT r.id, r.title, r.artist, r.status, r.source_type, r.created_at, r.mp3_path,
                              r.duration_seconds, r.is_looping, r.thumbnail_url, r.source_url,
                              u.username AS requested_by, r.loudness_lufs, r.dedication, r.priority,
                              r.queue_position,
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
                       FROM music_requests r LEFT JOIN users u ON r.user_id = u.id
                       WHERE r.status = ?
                   )
                   SELECT id, title, artist, status, source_type, created_at, mp3_path,
                          duration_seconds, is_looping, thumbnail_url, source_url,
                          requested_by, loudness_lufs, dedication, priority,
                          queue_position, vote_count
                   FROM ranked
                   ORDER BY CASE WHEN queue_position IS NOT NULL THEN 0 ELSE 1 END ASC,
                            queue_position ASC, priority DESC,
                            (vote_count - (user_slot * 2)) DESC,
                            created_at ASC, id ASC
                   LIMIT ? OFFSET ?"#,
            )
            .bind(&status)
            .bind(limit)
            .bind(offset)
            .fetch_all(&state.db)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?;
            (total, rows)
        }
        None => {
            let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM music_requests")
                .fetch_one(&state.db)
                .await
                .map_err(|e| ApiError::internal(e.to_string()))?;
            let rows = sqlx::query_as(
                r#"WITH ranked AS (
                       SELECT r.id, r.title, r.artist, r.status, r.source_type, r.created_at, r.mp3_path,
                              r.duration_seconds, r.is_looping, r.thumbnail_url, r.source_url,
                              u.username AS requested_by, r.loudness_lufs, r.dedication, r.priority,
                              r.queue_position,
                              (SELECT COUNT(*) FROM request_votes v WHERE v.request_id = r.id) AS vote_count,
                              (ROW_NUMBER() OVER (
                                  PARTITION BY r.status, COALESCE(r.user_id, -r.id)
                                  ORDER BY
                                      CASE WHEN r.queue_position IS NOT NULL THEN 0 ELSE 1 END ASC,
                                      r.queue_position ASC,
                                      r.priority DESC,
                                      r.created_at ASC,
                                      r.id ASC
                              ) - 1) AS user_slot
                       FROM music_requests r LEFT JOIN users u ON r.user_id = u.id
                   )
                   SELECT id, title, artist, status, source_type, created_at, mp3_path,
                          duration_seconds, is_looping, thumbnail_url, source_url,
                          requested_by, loudness_lufs, dedication, priority,
                          queue_position, vote_count
                   FROM ranked
                   ORDER BY CASE status
                                WHEN 'playing' THEN 0
                                WHEN 'approved' THEN 1
                                WHEN 'pending' THEN 2
                                WHEN 'played' THEN 3
                                ELSE 4
                            END ASC,
                            CASE WHEN queue_position IS NOT NULL THEN 0 ELSE 1 END ASC,
                            queue_position ASC, priority DESC,
                            CASE WHEN status = 'approved' THEN (vote_count - (user_slot * 2)) ELSE 0 END DESC,
                            created_at ASC, id ASC
                   LIMIT ? OFFSET ?"#,
            )
            .bind(limit)
            .bind(offset)
            .fetch_all(&state.db)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?;
            (total, rows)
        }
    };

    let mut resp = Json(rows).into_response();
    if let Ok(val) = HeaderValue::from_str(&total.to_string()) {
        resp.headers_mut()
            .insert(header::HeaderName::from_static("x-total-count"), val);
    }
    Ok(resp)
}

async fn approve_request(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Path(request_id): Path<i64>,
) -> Result<Json<Value>, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let user = state
        .require_permission(&headers, peer, "manage_requests")
        .await?;

    sqlx::query(
        "UPDATE music_requests SET status = 'approved', reviewed_by = ?, reviewed_at = datetime('now') WHERE id = ? AND status != 'playing'",
    )
    .bind(user.id)
    .bind(request_id)
    .execute(&state.db)
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;

    let ip = get_client_ip(peer, &headers);
    let detail = format!("Approved request {request_id}");
    let _ = add_audit_log(
        &state.db,
        Some(user.id),
        "approve_request",
        Some(&detail),
        Some(&ip),
        None,
        None,
        None,
        None,
    )
    .await;

    state.emit_event(AppEvent::QueueUpdated);
    Ok(Json(json!({"status": "success"})))
}

async fn play_next_request(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Path(request_id): Path<i64>,
) -> Result<Json<Value>, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let user = state
        .require_permission(&headers, peer, "manage_requests")
        .await?;

    let status: Option<String> =
        sqlx::query_scalar("SELECT status FROM music_requests WHERE id = ?")
            .bind(request_id)
            .fetch_optional(&state.db)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?;

    let Some(status) = status else {
        return Err(ApiError::not_found("Request not found"));
    };
    if status == "playing" {
        return Err(ApiError::bad_request("Request is already playing"));
    }

    let max_priority: i64 = sqlx::query_scalar(
        "SELECT COALESCE(MAX(priority), 0) FROM music_requests WHERE status = 'approved'",
    )
    .fetch_one(&state.db)
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;
    let next_priority = max_priority.saturating_add(1);

    let min_pos: Option<i64> = sqlx::query_scalar(
        "SELECT MIN(queue_position) FROM music_requests WHERE status = 'approved' AND queue_position IS NOT NULL",
    )
    .fetch_one(&state.db)
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;
    let next_pos = min_pos.map(|m| m.saturating_sub(1));

    sqlx::query(
        "UPDATE music_requests \
         SET status = 'approved', priority = ?, queue_position = ?, reviewed_by = ?, reviewed_at = datetime('now') \
         WHERE id = ?",
    )
    .bind(next_priority)
    .bind(next_pos)
    .bind(user.id)
    .bind(request_id)
    .execute(&state.db)
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;

    let ip = get_client_ip(peer, &headers);
    let detail = format!("Prioritized request {request_id} as Play Next (priority={next_priority})");
    let _ = add_audit_log(
        &state.db,
        Some(user.id),
        "play_next_request",
        Some(&detail),
        Some(&ip),
        Some("media"),
        Some("POST"),
        Some("/admin/api/requests/play-next"),
        None,
    )
    .await;

    state.emit_event(AppEvent::QueueUpdated);
    Ok(Json(json!({"status": "success", "priority": next_priority})))
}

async fn reorder_requests(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Json(payload): Json<ReorderRequestsPayload>,
) -> Result<Json<Value>, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let user = state
        .require_permission(&headers, peer, "manage_requests")
        .await?;

    if payload.ids.is_empty() || payload.ids.len() > 500 {
        return Err(ApiError::bad_request(
            "Provide between 1 and 500 request IDs to reorder",
        ));
    }

    let mut seen = std::collections::HashSet::with_capacity(payload.ids.len());
    let ordered_ids: Vec<i64> = payload
        .ids
        .into_iter()
        .filter(|id| *id > 0 && seen.insert(*id))
        .collect();
    if ordered_ids.is_empty() {
        return Err(ApiError::bad_request("No valid request IDs provided"));
    }

    let mut tx = state
        .db
        .begin()
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;

    // Clear stale queue_position values on all approved rows first so omitted rows never collide.
    sqlx::query("UPDATE music_requests SET queue_position = NULL WHERE status = 'approved'")
        .execute(&mut *tx)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;

    let mut reordered = 0i64;
    for (idx, req_id) in ordered_ids.iter().enumerate() {
        let pos = (idx as i64) + 1;
        let res = sqlx::query(
            "UPDATE music_requests SET queue_position = ? WHERE id = ? AND status = 'approved'",
        )
        .bind(pos)
        .bind(*req_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
        if res.rows_affected() > 0 {
            reordered += 1;
        }
    }
    tx.commit()
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;

    let ip = get_client_ip(peer, &headers);
    let detail = format!("Reordered {reordered} approved queue item(s)");
    let _ = add_audit_log(
        &state.db,
        Some(user.id),
        "reorder_queue",
        Some(&detail),
        Some(&ip),
        Some("media"),
        Some("POST"),
        Some("/admin/api/requests/reorder"),
        None,
    )
    .await;

    state.emit_event(AppEvent::QueueUpdated);
    Ok(Json(json!({
        "status": "success",
        "reordered": reordered,
    })))
}

async fn reset_requests_order(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let user = state
        .require_permission(&headers, peer, "manage_requests")
        .await?;

    let res = sqlx::query(
        "UPDATE music_requests SET queue_position = NULL WHERE queue_position IS NOT NULL",
    )
    .execute(&state.db)
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;

    let ip = get_client_ip(peer, &headers);
    let detail = format!("Reset custom queue order on {} item(s)", res.rows_affected());
    let _ = add_audit_log(
        &state.db,
        Some(user.id),
        "reset_queue_order",
        Some(&detail),
        Some(&ip),
        Some("media"),
        Some("DELETE"),
        Some("/admin/api/requests/reorder"),
        None,
    )
    .await;

    state.emit_event(AppEvent::QueueUpdated);
    Ok(Json(json!({
        "status": "success",
        "cleared": res.rows_affected(),
    })))
}

async fn bulk_moderate_requests(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Json(payload): Json<BulkModeratePayload>,
) -> Result<Json<Value>, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let user = state
        .require_permission(&headers, peer, "manage_requests")
        .await?;

    let action = payload.action.trim().to_ascii_lowercase();
    if action != "approve" && action != "reject" {
        return Err(ApiError::bad_request(
            "Invalid bulk action: expected 'approve' or 'reject'",
        ));
    }
    if payload.ids.is_empty() || payload.ids.len() > 100 {
        return Err(ApiError::bad_request(
            "Provide between 1 and 100 request IDs",
        ));
    }

    let reason = payload.reason.unwrap_or_default();
    let mut updated = 0u64;

    for id in &payload.ids {
        if action == "approve" {
            let res = sqlx::query(
                "UPDATE music_requests SET status = 'approved', reviewed_by = ?, reviewed_at = datetime('now') \
                 WHERE id = ? AND status IN ('pending', 'rejected')",
            )
            .bind(user.id)
            .bind(id)
            .execute(&state.db)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?;
            updated += res.rows_affected();
        } else {
            let mp3_path: Option<String> = sqlx::query_scalar(
                "SELECT mp3_path FROM music_requests WHERE id = ? AND status != 'playing'",
            )
            .bind(id)
            .fetch_optional(&state.db)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?
            .flatten();
            let res = sqlx::query(
                "UPDATE music_requests SET status = 'rejected', mp3_path = NULL, priority = 0, \
                 reviewed_by = ?, reviewed_at = datetime('now'), reject_reason = ? \
                 WHERE id = ? AND status != 'playing'",
            )
            .bind(user.id)
            .bind(&reason)
            .bind(id)
            .execute(&state.db)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?;
            if res.rows_affected() > 0 {
                if let Some(path) = mp3_path.filter(|p| !p.is_empty()) {
                    remove_mp3_if_unreferenced(&state.db, &path, None).await;
                }
            }
            updated += res.rows_affected();
        }
    }

    let ip = get_client_ip(peer, &headers);
    let detail = format!("Bulk {action} applied to {updated} request(s)");
    let _ = add_audit_log(
        &state.db,
        Some(user.id),
        &format!("bulk_{action}_requests"),
        Some(&detail),
        Some(&ip),
        Some("media"),
        Some("POST"),
        Some("/admin/api/requests/bulk"),
        None,
    )
    .await;

    state.emit_event(AppEvent::QueueUpdated);
    Ok(Json(json!({"status": "success", "updated": updated})))
}

async fn get_station_rules(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
) -> Result<Json<StationRules>, ApiError> {
    state
        .require_permission(&headers, peer_ip_from_opt(connect_info), "view_dashboard")
        .await?;
    Ok(Json(load_station_rules(&state.db).await))
}

async fn update_station_rules(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Json(patch): Json<StationRulesPatch>,
) -> Result<Json<StationRules>, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let user = state
        .require_permission(&headers, peer, "manage_requests")
        .await?;

    let mut rules = load_station_rules(&state.db).await;
    if let Some(v) = patch.auto_approve {
        rules.auto_approve = v;
    }
    if let Some(v) = patch.auto_dj_enabled {
        rules.auto_dj_enabled = v;
    }
    if let Some(v) = patch.max_duration_secs {
        rules.max_duration_secs = v;
    }
    if let Some(v) = patch.duplicate_window_minutes {
        rules.duplicate_window_minutes = v;
    }
    if let Some(v) = patch.artist_cooldown_minutes {
        rules.artist_cooldown_minutes = v;
    }
    if let Some(opt_pid) = patch.auto_dj_playlist_id {
        match opt_pid.filter(|id| *id > 0) {
            Some(pid) => {
                let exists: i64 =
                    sqlx::query_scalar("SELECT COUNT(*) FROM library_playlists WHERE id = ?")
                        .bind(pid)
                        .fetch_one(&state.db)
                        .await
                        .map_err(|e| ApiError::internal(e.to_string()))?;
                if exists == 0 {
                    return Err(ApiError::bad_request(
                        "Selected Auto-DJ playlist does not exist",
                    ));
                }
                rules.auto_dj_playlist_id = Some(pid);
            }
            None => {
                rules.auto_dj_playlist_id = None;
            }
        }
    }
    if let Some(v) = patch.blocked_keywords {
        rules.blocked_keywords = v;
    }
    if let Some(v) = patch.library_max_mb {
        rules.library_max_mb = v;
    }
    if let Some(v) = patch.skip_vote_threshold {
        rules.skip_vote_threshold = v;
    }

    let saved = save_station_rules(&state.db, &rules)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;

    if saved.library_max_mb > 0 {
        let _ = enforce_library_disk_quota(&state.db, saved.library_max_mb).await;
    }

    let ip = get_client_ip(peer, &headers);
    let detail = format!(
        "Updated station rules (auto_approve={}, auto_dj={}, max_dur={}s, dup_win={}m, artist_cd={}m, playlist={:?}, blocked={})",
        saved.auto_approve,
        saved.auto_dj_enabled,
        saved.max_duration_secs,
        saved.duplicate_window_minutes,
        saved.artist_cooldown_minutes,
        saved.auto_dj_playlist_id,
        saved.blocked_keywords.len()
    );
    let _ = add_audit_log(
        &state.db,
        Some(user.id),
        "update_station_rules",
        Some(&detail),
        Some(&ip),
        Some("administration"),
        Some("PATCH"),
        Some("/admin/api/station/rules"),
        None,
    )
    .await;

    state.emit_event(AppEvent::PlayerUpdated);
    Ok(Json(saved))
}

async fn reject_request(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Path(request_id): Path<i64>,
    Json(data): Json<RejectPayload>,
) -> Result<Json<Value>, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let user = state
        .require_permission(&headers, peer, "manage_requests")
        .await?;

    let _advance_guard = state.advance_lock.lock().await;
    let existing: Option<(String, Option<String>)> =
        sqlx::query_as("SELECT status, mp3_path FROM music_requests WHERE id = ?")
            .bind(request_id)
            .fetch_optional(&state.db)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?;

    let was_playing = existing.as_ref().is_some_and(|(st, _)| st == "playing");
    let mp3_path = existing.and_then(|(_, p)| p);

    if was_playing {
        state.player.stop();
        state.player.send_now_playing_text("", "");
        let _ = sqlx::query("DELETE FROM skip_votes WHERE request_id = ?")
            .bind(request_id)
            .execute(&state.db)
            .await;
    }

    let reason = data.reason.unwrap_or_default();
    sqlx::query(
        "UPDATE music_requests SET status = 'rejected', mp3_path = NULL, queue_position = NULL, reviewed_by = ?, reviewed_at = datetime('now'), reject_reason = ? WHERE id = ?",
    )
    .bind(user.id)
    .bind(&reason)
    .bind(request_id)
    .execute(&state.db)
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;

    if let Some(path) = mp3_path {
        remove_mp3_if_unreferenced(&state.db, &path, None).await;
    }

    let ip = get_client_ip(peer, &headers);
    let detail = format!("Rejected request {request_id}");
    let _ = add_audit_log(
        &state.db,
        Some(user.id),
        "reject_request",
        Some(&detail),
        Some(&ip),
        None,
        None,
        None,
        None,
    )
    .await;

    state.emit_event(AppEvent::QueueUpdated);
    if was_playing {
        state.emit_event(AppEvent::PlayerUpdated);
    }
    Ok(Json(json!({"status": "success"})))
}

async fn play_request(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Path(request_id): Path<i64>,
) -> Result<Json<Value>, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let user = state
        .require_permission(&headers, peer, "manage_requests")
        .await?;

    let _advance_guard = state.advance_lock.lock().await;
    let req: Option<PlayableRequestRow> = sqlx::query_as(
        "SELECT title, artist, mp3_path, source_url, loudness_lufs FROM music_requests WHERE id = ?",
    )
    .bind(request_id)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;

    let req = req.ok_or_else(|| ApiError::not_found("Request not found"))?;
    let started = if let Some(url) = req.source_url.as_deref().filter(|s| !s.is_empty()) {
        state.player.play_live(url)
    } else if let Some(path) = req.mp3_path.as_deref().filter(|s| !s.is_empty()) {
        state.player.play_with_loudness(path, 0.0, req.loudness_lufs)
    } else {
        false
    };

    if !started {
        return Err(ApiError::bad_request(
            "This request has no playable audio source",
        ));
    }
    state
        .player
        .send_now_playing_text(&req.title, req.artist.as_deref().unwrap_or(""));

    let _ = sqlx::query(
        "DELETE FROM skip_votes WHERE request_id = ? OR request_id IN (SELECT id FROM music_requests WHERE status = 'playing')",
    )
    .bind(request_id)
    .execute(&state.db)
    .await;

    sqlx::query("UPDATE music_requests SET status = 'played' WHERE status = 'playing' AND id != ?")
        .bind(request_id)
        .execute(&state.db)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;

    sqlx::query("UPDATE music_requests SET status = 'playing', queue_position = NULL WHERE id = ?")
        .bind(request_id)
        .execute(&state.db)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;

    if let Some(ref path) = req.mp3_path {
        record_library_play_by_path(&state.db, path).await;
    }
    record_request_play_history(&state.db, request_id, "manual", None).await;

    let ip = get_client_ip(peer, &headers);
    let detail = format!("Playing request {request_id}");
    let _ = add_audit_log(
        &state.db,
        Some(user.id),
        "play_request",
        Some(&detail),
        Some(&ip),
        None,
        None,
        None,
        None,
    )
    .await;

    state.emit_event(AppEvent::QueueUpdated);
    state.emit_event(AppEvent::PlayerUpdated);
    Ok(Json(json!({"status": "success"})))
}

async fn stop_request(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Path(request_id): Path<i64>,
) -> Result<Json<Value>, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let user = state
        .require_permission(&headers, peer, "manage_requests")
        .await?;

    let _advance_guard = state.advance_lock.lock().await;
    let _ = sqlx::query(
        "DELETE FROM skip_votes WHERE request_id = ? OR request_id IN (SELECT id FROM music_requests WHERE status = 'playing')",
    )
    .bind(request_id)
    .execute(&state.db)
    .await;
    sqlx::query("UPDATE music_requests SET status = 'played' WHERE id = ? OR status = 'playing'")
        .bind(request_id)
        .execute(&state.db)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;

    state.player.stop();
    state.player.send_now_playing_text("", "");

    let ip = get_client_ip(peer, &headers);
    let detail = format!("Stopped request {request_id}");
    let _ = add_audit_log(
        &state.db,
        Some(user.id),
        "stop_request",
        Some(&detail),
        Some(&ip),
        None,
        None,
        None,
        None,
    )
    .await;

    state.emit_event(AppEvent::QueueUpdated);
    state.emit_event(AppEvent::PlayerUpdated);
    Ok(Json(json!({"status": "success"})))
}

async fn stream_audio_request(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Path(request_id): Path<i64>,
) -> Result<Response, ApiError> {
    state
        .require_permission(&headers, peer_ip_from_opt(connect_info), "view_dashboard")
        .await?;

    let req: Option<AudioSourceRow> =
        sqlx::query_as("SELECT mp3_path, source_url FROM music_requests WHERE id = ?")
            .bind(request_id)
            .fetch_optional(&state.db)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?;

    let Some(req) = req else {
        return Err(ApiError::not_found("Audio file not found"));
    };

    if let Some(source_url) = req.source_url.filter(|s| !s.is_empty()) {
        let proxies = state.config.downloader_proxies.clone();
        let ytdlp_path = state.config.ytdlp_path.clone();
        let media = tokio::task::spawn_blocking(move || {
            extract_media_url(&source_url, &ytdlp_path, &proxies)
        })
        .await
        .map_err(|e| ApiError::bad_gateway(format!("Could not open live audio monitor: {e}")))?
        .map_err(|e| {
            ApiError::bad_gateway(format!("Could not open live audio monitor: {e}"))
        })?;

        let ffmpeg_bin = if state.config.ffmpeg_path.is_empty() {
            "ffmpeg"
        } else {
            &state.config.ffmpeg_path
        };

        let mut cmd = Command::new(ffmpeg_bin);
        if !media.http_headers.is_empty() {
            let hdrs: String = media
                .http_headers
                .iter()
                .map(|(k, v)| format!("{k}: {v}\r\n"))
                .collect();
            cmd.args(["-headers", &hdrs]);
        }
        cmd.args([
            "-i",
            &media.url,
            "-vn",
            "-codec:a",
            "libmp3lame",
            "-b:a",
            "128k",
            "-f",
            "mp3",
            "pipe:1",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);

        let mut child = cmd.spawn().map_err(|e| {
            ApiError::bad_gateway(format!("Could not open live audio monitor: {e}"))
        })?;
        let stdout = child.stdout.take().ok_or_else(|| {
            ApiError::bad_gateway("Could not open live audio monitor: missing stdout")
        })?;

        // Tie ffmpeg child lifetime directly to the HTTP stream so client disconnect kills it immediately.
        let stream = ReaderStream::new(DropGuardReader {
            inner: stdout,
            _guard: child,
        });
        return Ok((
            [(header::CONTENT_TYPE, "audio/mpeg")],
            Body::from_stream(stream),
        )
            .into_response());
    }

    if let Some(mp3_path) = req.mp3_path.filter(|p| StdPath::new(p).exists()) {
        return range_file_response(&headers, StdPath::new(&mp3_path), "audio/mpeg").await;
    }

    Err(ApiError::not_found("Audio file not found"))
}

async fn get_request_cover(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Path(request_id): Path<i64>,
) -> Result<Response, ApiError> {
    let user = state
        .require_permission(&headers, peer_ip_from_opt(connect_info), "view_queue")
        .await?;

    let row: Option<(Option<i64>, String, Option<String>)> =
        sqlx::query_as("SELECT user_id, status, mp3_path FROM music_requests WHERE id = ?")
            .bind(request_id)
            .fetch_optional(&state.db)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?;

    let Some((owner_id, status, mp3_path)) = row else {
        return Err(ApiError::not_found("Cover art not found"));
    };

    let mut can_view = has_permission(&user.role, "view_dashboard")
        || matches!(status.as_str(), "approved" | "playing")
        || owner_id == Some(user.id);
    if !can_view {
        if let Some(ref shared_path) = mp3_path {
            let active_refs: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM music_requests WHERE mp3_path = ? AND status IN ('approved', 'playing')",
            )
            .bind(shared_path)
            .fetch_one(&state.db)
            .await
            .unwrap_or(0);
            if active_refs > 0 {
                can_view = true;
            }
        }
    }
    if !can_view {
        return Err(ApiError::forbidden("Forbidden"));
    }

    let Some(path) = mp3_path.filter(|p| StdPath::new(p).exists()) else {
        return Err(ApiError::not_found("Cover art not found"));
    };

    let ffmpeg_bin = if state.config.ffmpeg_path.is_empty() {
        "ffmpeg"
    } else {
        &state.config.ffmpeg_path
    };

    let mut cmd = Command::new(ffmpeg_bin);
    cmd.args([
        "-v",
        "error",
        "-i",
        &path,
        "-an",
        "-frames:v",
        "1",
        "-f",
        "image2pipe",
        "-vcodec",
        "mjpeg",
        "pipe:1",
    ])
    .stdout(Stdio::piped())
    .stderr(Stdio::null())
    .kill_on_drop(true);

    let output = tokio::time::timeout(std::time::Duration::from_secs(5), cmd.output())
        .await
        .map_err(|_| ApiError::not_found("Cover art extraction timed out"))?
        .map_err(|_| ApiError::not_found("Cover art not available"))?;

    if !output.status.success() || output.stdout.is_empty() {
        return Err(ApiError::not_found("Cover art not found"));
    }

    Ok(([(header::CONTENT_TYPE, "image/jpeg")], output.stdout).into_response())
}

async fn range_file_response(
    headers: &HeaderMap,
    file_path: &StdPath,
    content_type: &str,
) -> Result<Response, ApiError> {
    let meta = tokio::fs::metadata(file_path)
        .await
        .map_err(|_| ApiError::not_found("Audio file not found"))?;
    let file_size = meta.len();

    let range_header = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
    let mut file = tokio::fs::File::open(file_path)
        .await
        .map_err(|_| ApiError::not_found("Audio file not found"))?;

    let Some(range_raw) = range_header else {
        let stream = ReaderStream::new(file);
        let mut resp = Body::from_stream(stream).into_response();
        resp.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_str(content_type).unwrap(),
        );
        resp.headers_mut().insert(
            header::ACCEPT_RANGES,
            HeaderValue::from_static("bytes"),
        );
        resp.headers_mut().insert(
            header::CONTENT_LENGTH,
            HeaderValue::from_str(&file_size.to_string()).unwrap(),
        );
        return Ok(resp);
    };

    let Some((start, end)) = parse_byte_range(range_raw, file_size) else {
        let mut resp =
            (StatusCode::RANGE_NOT_SATISFIABLE, "Range Not Satisfiable").into_response();
        if let Ok(cr) = HeaderValue::from_str(&format!("bytes */{file_size}")) {
            resp.headers_mut().insert(header::CONTENT_RANGE, cr);
        }
        return Ok(resp);
    };

    let chunk_size = end - start + 1;
    file.seek(std::io::SeekFrom::Start(start))
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    let limited = file.take(chunk_size);
    let stream = ReaderStream::new(limited);

    let mut resp = (StatusCode::PARTIAL_CONTENT, Body::from_stream(stream)).into_response();
    resp.headers_mut().insert(
        header::CONTENT_RANGE,
        HeaderValue::from_str(&format!("bytes {start}-{end}/{file_size}")).unwrap(),
    );
    resp.headers_mut().insert(
        header::ACCEPT_RANGES,
        HeaderValue::from_static("bytes"),
    );
    resp.headers_mut().insert(
        header::CONTENT_LENGTH,
        HeaderValue::from_str(&chunk_size.to_string()).unwrap(),
    );
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(content_type).unwrap(),
    );
    Ok(resp)
}

fn parse_byte_range(range_header: &str, file_size: u64) -> Option<(u64, u64)> {
    if file_size == 0 {
        return None;
    }
    let spec = range_header.strip_prefix("bytes=")?;
    let (start_str, end_str) = spec.split_once('-')?;
    let start: u64 = start_str.trim().parse().ok()?;
    if start >= file_size {
        return None;
    }
    let raw_end: u64 = if end_str.trim().is_empty() {
        file_size - 1
    } else {
        end_str.trim().parse().ok()?
    };
    // RFC 9110 §14.1.2: clamp end position to last byte of representation when end >= file_size.
    let end = raw_end.min(file_size - 1);
    if start > end {
        return None;
    }
    Some((start, end))
}

fn rewrite_scoped_cover_url(thumbnail_url: &str, new_request_id: i64) -> Option<String> {
    if thumbnail_url.starts_with("/admin/api/requests/") && thumbnail_url.ends_with("/cover") {
        Some(format!("/admin/api/requests/{new_request_id}/cover"))
    } else {
        None
    }
}

async fn pause_player(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    state
        .require_permission(&headers, peer_ip_from_opt(connect_info), "manage_requests")
        .await?;
    let is_paused = state.player.toggle_pause();
    state.emit_event(AppEvent::PlayerUpdated);
    Ok(Json(json!({"status": "success", "is_paused": is_paused})))
}

async fn player_status(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    state
        .require_permission(&headers, peer_ip_from_opt(connect_info), "manage_requests")
        .await?;
    let status = state.player.get_status();
    Ok(Json(serde_json::to_value(status).map_err(|e| ApiError::internal(e.to_string()))?))
}

async fn set_player_volume(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Json(data): Json<VolumePayload>,
) -> Result<Json<Value>, ApiError> {
    state
        .require_permission(&headers, peer_ip_from_opt(connect_info), "manage_requests")
        .await?;
    let vol = data.volume.unwrap_or(0.8);
    state.player.set_volume(vol);
    state.emit_event(AppEvent::PlayerUpdated);
    Ok(Json(json!({"status": "success", "volume": state.player.get_status().volume})))
}

async fn seek_player(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Json(data): Json<SeekPayload>,
) -> Result<Json<Value>, ApiError> {
    state
        .require_permission(&headers, peer_ip_from_opt(connect_info), "manage_requests")
        .await?;
    let target = data.time.unwrap_or(0.0);
    if !state.player.seek(target) {
        return Err(ApiError::bad_request("Could not seek to that time"));
    }
    state.emit_event(AppEvent::PlayerUpdated);
    Ok(Json(json!({"status": "success", "time": target})))
}

fn build_audio_settings_response(state: &AppState) -> AudioSettingsResponse {
    let (loudness_normalize, loudness_target_lufs) = state.player.loudness_config();
    let mixer = state.player.mixer().status();
    AudioSettingsResponse {
        loudness_normalize,
        loudness_target_lufs,
        auto_duck_enabled: mixer.auto_duck_enabled,
        auto_duck_db: mixer.auto_duck_db,
        auto_duck_threshold_db: mixer.auto_duck_threshold_db,
        dj_mix_into_music: mixer.dj_mix_into_music,
        ducking_active: mixer.ducking_active,
        duck_gain: mixer.duck_gain,
        crossfade_secs: state.player.crossfade_secs(),
        eq_enabled: mixer.eq_enabled,
        eq_low_db: mixer.eq_low_db,
        eq_mid_db: mixer.eq_mid_db,
        eq_high_db: mixer.eq_high_db,
        limiter_enabled: mixer.limiter_enabled,
        limiter_ceiling_db: mixer.limiter_ceiling_db,
        silence_detect_enabled: state.player.silence_detection_config().enabled,
        silence_threshold_db: state.player.silence_detection_config().threshold_db,
        silence_timeout_secs: state.player.silence_detection_config().timeout_secs,
    }
}

async fn get_audio_meters(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
) -> Result<Json<AudioMetersSnapshot>, ApiError> {
    let user = state
        .require_auth(&headers, peer_ip_from_opt(connect_info))
        .await?;
    if !has_permission(&user.role, "view_dashboard") && !has_permission(&user.role, "live_mic") {
        return Err(ApiError::forbidden(
            "Audio meters require dashboard or DJ privileges",
        ));
    }
    Ok(Json(state.player.mixer().meters()))
}

async fn get_audio_settings(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
) -> Result<Json<AudioSettingsResponse>, ApiError> {
    state
        .require_permission(&headers, peer_ip_from_opt(connect_info), "view_dashboard")
        .await?;
    Ok(Json(build_audio_settings_response(&state)))
}

async fn update_audio_settings(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Json(patch): Json<AudioSettingsPatch>,
) -> Result<Json<AudioSettingsResponse>, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let user = state
        .require_permission(&headers, peer, "manage_requests")
        .await?;

    let (cur_norm, cur_lufs) = state.player.loudness_config();
    let next_norm = patch.loudness_normalize.unwrap_or(cur_norm);
    let next_lufs = patch.loudness_target_lufs.unwrap_or(cur_lufs);
    state
        .player
        .set_loudness_normalization(next_norm, next_lufs);

    let cur_mixer = state.player.mixer().config();
    let next_mixer = MixerConfig {
        auto_duck_enabled: patch
            .auto_duck_enabled
            .unwrap_or(cur_mixer.auto_duck_enabled),
        auto_duck_db: patch.auto_duck_db.unwrap_or(cur_mixer.auto_duck_db),
        auto_duck_threshold_db: patch
            .auto_duck_threshold_db
            .unwrap_or(cur_mixer.auto_duck_threshold_db),
        dj_mix_into_music: patch
            .dj_mix_into_music
            .unwrap_or(cur_mixer.dj_mix_into_music),
        eq_enabled: patch.eq_enabled.unwrap_or(cur_mixer.eq_enabled),
        eq_low_db: patch.eq_low_db.unwrap_or(cur_mixer.eq_low_db),
        eq_mid_db: patch.eq_mid_db.unwrap_or(cur_mixer.eq_mid_db),
        eq_high_db: patch.eq_high_db.unwrap_or(cur_mixer.eq_high_db),
        limiter_enabled: patch.limiter_enabled.unwrap_or(cur_mixer.limiter_enabled),
        limiter_ceiling_db: patch
            .limiter_ceiling_db
            .unwrap_or(cur_mixer.limiter_ceiling_db),
    };
    state.player.mixer().set_config(next_mixer);

    if let Some(xfade) = patch.crossfade_secs {
        state.player.set_crossfade_secs(xfade);
    }

    let cur_silence = state.player.silence_detection_config();
    state
        .player
        .set_silence_detection(crate::audio::player::SilenceDetectConfig {
            enabled: patch.silence_detect_enabled.unwrap_or(cur_silence.enabled),
            threshold_db: patch
                .silence_threshold_db
                .unwrap_or(cur_silence.threshold_db),
            timeout_secs: patch
                .silence_timeout_secs
                .unwrap_or(cur_silence.timeout_secs),
        });

    let resp = build_audio_settings_response(&state);
    // Persist audio settings into station_settings so changes survive restarts
    let mut rt = crate::database::models::load_runtime_settings(&state.db, &state.config).await;
    rt.loudness_normalize = resp.loudness_normalize;
    rt.loudness_target_lufs = resp.loudness_target_lufs;
    rt.crossfade_secs = resp.crossfade_secs;
    rt.auto_duck_enabled = resp.auto_duck_enabled;
    rt.auto_duck_db = resp.auto_duck_db;
    rt.auto_duck_threshold_db = resp.auto_duck_threshold_db;
    rt.dj_mix_into_music = resp.dj_mix_into_music;
    rt.eq_enabled = resp.eq_enabled;
    rt.eq_low_db = resp.eq_low_db;
    rt.eq_mid_db = resp.eq_mid_db;
    rt.eq_high_db = resp.eq_high_db;
    rt.limiter_enabled = resp.limiter_enabled;
    rt.limiter_ceiling_db = resp.limiter_ceiling_db;
    rt.silence_detect_enabled = resp.silence_detect_enabled;
    rt.silence_threshold_db = resp.silence_threshold_db;
    rt.silence_timeout_secs = resp.silence_timeout_secs;
    let _ = crate::database::models::save_runtime_settings(&state.db, &rt).await;
    state.set_runtime_settings(rt);
    let ip = get_client_ip(peer, &headers);
    let detail = format!(
        "Updated audio settings (loudnorm={} {:.1} LUFS, duck={} {:.1} dB, mix_dj={}, crossfade={:.1}s, eq={} [{:.1}/{:.1}/{:.1} dB], limiter={} {:.1} dBFS)",
        resp.loudness_normalize,
        resp.loudness_target_lufs,
        resp.auto_duck_enabled,
        resp.auto_duck_db,
        resp.dj_mix_into_music,
        resp.crossfade_secs,
        resp.eq_enabled,
        resp.eq_low_db,
        resp.eq_mid_db,
        resp.eq_high_db,
        resp.limiter_enabled,
        resp.limiter_ceiling_db
    );
    let _ = add_audit_log(
        &state.db,
        Some(user.id),
        "update_audio_settings",
        Some(&detail),
        Some(&ip),
        Some("administration"),
        Some("PATCH"),
        Some("/admin/api/audio/settings"),
        None,
    )
    .await;

    state.emit_event(AppEvent::PlayerUpdated);
    Ok(Json(resp))
}

async fn advance_player(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    state
        .require_permission(&headers, peer_ip_from_opt(connect_info), "manage_requests")
        .await?;

    let cur_status = state.player.get_status();
    if let Ok(Some(cur_playing_id)) = sqlx::query_scalar::<_, i64>(
        "SELECT id FROM music_requests WHERE status = 'playing' ORDER BY id DESC LIMIT 1",
    )
    .fetch_optional(&state.db)
    .await
    {
        let finished_naturally = !cur_status.is_live
            && cur_status.duration > 0.0
            && cur_status.elapsed >= cur_status.duration * 0.85;
        if !finished_naturally {
            mark_request_history_skipped(&state.db, cur_playing_id).await;
        }
    }

    match advance_queue(
        &state.db,
        &state.player,
        &state.advance_lock,
        &state.events,
        None,
        false,
    )
    .await
    {
        Ok(playing_id) => Ok(Json(json!({"status": "success", "playing_id": playing_id}))),
        Err(StationAdvanceError::Db(e)) => Err(ApiError::internal(e.to_string())),
        Err(StationAdvanceError::PlaybackFailed { request_id }) => {
            Err(ApiError::internal_with_client_message(
                format!("advance_player failed to start VBAN playback for request {request_id}"),
                "Failed to play the next audio file via VBAN.",
            ))
        }
    }
}

async fn toggle_loop(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Path(request_id): Path<i64>,
) -> Result<Json<Value>, ApiError> {
    state
        .require_permission(&headers, peer_ip_from_opt(connect_info), "manage_requests")
        .await?;

    let current: Option<i64> =
        sqlx::query_scalar("SELECT is_looping FROM music_requests WHERE id = ?")
            .bind(request_id)
            .fetch_optional(&state.db)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?;

    let Some(cur) = current else {
        return Err(ApiError::not_found("Request not found"));
    };

    let new_loop_status = if cur == 0 { 1 } else { 0 };
    sqlx::query("UPDATE music_requests SET is_looping = ? WHERE id = ?")
        .bind(new_loop_status)
        .bind(request_id)
        .execute(&state.db)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;

    state.emit_event(AppEvent::QueueUpdated);
    Ok(Json(json!({"status": "success", "is_looping": new_loop_status})))
}

#[derive(FromRow)]
struct EnrichRequestRow {
    title: String,
    artist: Option<String>,
    thumbnail_url: Option<String>,
    library_id: Option<i64>,
}

async fn enrich_request_metadata(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Path(request_id): Path<i64>,
) -> Result<Json<Value>, ApiError> {
    state
        .require_permission(&headers, peer_ip_from_opt(connect_info), "manage_requests")
        .await?;

    let row: Option<EnrichRequestRow> = sqlx::query_as(
        "SELECT title, artist, thumbnail_url, library_id FROM music_requests WHERE id = ?",
    )
    .bind(request_id)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;

    let Some(req_row) = row else {
        return Err(ApiError::not_found("Request not found"));
    };
    let title = req_row.title;
    let current_artist = req_row.artist.unwrap_or_default();
    let current_thumb = req_row.thumbnail_url.unwrap_or_default();

    let Some(enriched) =
        enrich_track_metadata(&title, &current_artist, &state.config.lastfm_api_key).await
    else {
        return Ok(Json(json!({
            "status": "no_match",
            "title": title,
            "artist": current_artist,
            "thumbnail_url": current_thumb,
        })));
    };

    let snapshot = TrackMetaSnapshot {
        request_id,
        library_id: req_row.library_id,
        title: &title,
        artist: &current_artist,
        thumbnail_url: &current_thumb,
    };
    let updated = apply_enriched_metadata(&state.db, &snapshot, &enriched, true)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;

    if updated {
        state.emit_event(AppEvent::QueueUpdated);
    }

    Ok(Json(json!({
        "status": if updated { "enriched" } else { "unchanged" },
        "source": enriched.source,
        "title": enriched.title.unwrap_or(title),
        "artist": enriched.artist.unwrap_or(current_artist),
        "thumbnail_url": enriched.thumbnail_url.unwrap_or(current_thumb),
    })))
}

async fn delete_request(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Path(request_id): Path<i64>,
) -> Result<Json<Value>, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let user = state
        .require_permission(&headers, peer, "manage_requests")
        .await?;

    let _advance_guard = state.advance_lock.lock().await;
    let existing: Option<(String, Option<String>)> =
        sqlx::query_as("SELECT status, mp3_path FROM music_requests WHERE id = ?")
            .bind(request_id)
            .fetch_optional(&state.db)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?;

    let was_playing = existing.as_ref().is_some_and(|(st, _)| st == "playing");
    let mp3_path = existing.and_then(|(_, p)| p);

    if was_playing {
        state.player.stop();
        state.player.send_now_playing_text("", "");
    }

    sqlx::query("DELETE FROM music_requests WHERE id = ?")
        .bind(request_id)
        .execute(&state.db)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;

    if let Some(path) = mp3_path {
        remove_mp3_if_unreferenced(&state.db, &path, None).await;
    }

    let ip = get_client_ip(peer, &headers);
    let detail = format!("Deleted request {request_id}");
    let _ = add_audit_log(
        &state.db,
        Some(user.id),
        "delete_request",
        Some(&detail),
        Some(&ip),
        None,
        None,
        None,
        None,
    )
    .await;

    state.emit_event(AppEvent::QueueUpdated);
    if was_playing {
        state.emit_event(AppEvent::PlayerUpdated);
    }
    Ok(Json(json!({"status": "success"})))
}

async fn admin_list_library(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Query(params): Query<AdminLibraryQuery>,
) -> Result<Json<Value>, ApiError> {
    state
        .require_permission(&headers, peer_ip_from_opt(connect_info), "view_dashboard")
        .await?;

    let limit = params.limit.unwrap_or(100).clamp(1, 500);
    let offset = params.offset.unwrap_or(0).max(0);
    let playlist_id = params.playlist_id.filter(|id| *id > 0);
    let pattern = params
        .q
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| format!("%{}%", s.to_lowercase()));

    let (items, filtered_total): (Vec<MediaLibraryRow>, i64) = if let Some(pid) = playlist_id {
        let rows: Vec<MediaLibraryRow> = sqlx::query_as(
            "SELECT l.id, l.title, l.artist, l.mp3_path, l.file_sha256, l.canonical_source_url, \
                    l.file_size_bytes, l.duration_seconds, l.loudness_lufs, l.thumbnail_url, \
                    l.source_type, l.play_count, l.last_played_at, l.created_at \
             FROM media_library l \
             INNER JOIN library_playlist_items pi ON pi.library_id = l.id \
             WHERE pi.playlist_id = ?1 \
               AND (?2 IS NULL OR LOWER(l.title) LIKE ?2 OR LOWER(l.artist) LIKE ?2) \
             ORDER BY l.play_count DESC, l.id DESC LIMIT ?3 OFFSET ?4",
        )
        .bind(pid)
        .bind(pattern.as_deref())
        .bind(limit)
        .bind(offset)
        .fetch_all(&state.db)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
        let total: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM media_library l \
             INNER JOIN library_playlist_items pi ON pi.library_id = l.id \
             WHERE pi.playlist_id = ?1 \
               AND (?2 IS NULL OR LOWER(l.title) LIKE ?2 OR LOWER(l.artist) LIKE ?2)",
        )
        .bind(pid)
        .bind(pattern.as_deref())
        .fetch_one(&state.db)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
        (rows, total)
    } else {
        let rows: Vec<MediaLibraryRow> = sqlx::query_as(
            "SELECT id, title, artist, mp3_path, file_sha256, canonical_source_url, \
                    file_size_bytes, duration_seconds, loudness_lufs, thumbnail_url, \
                    source_type, play_count, last_played_at, created_at \
             FROM media_library \
             WHERE (?1 IS NULL OR LOWER(title) LIKE ?1 OR LOWER(artist) LIKE ?1) \
             ORDER BY play_count DESC, id DESC LIMIT ?2 OFFSET ?3",
        )
        .bind(pattern.as_deref())
        .bind(limit)
        .bind(offset)
        .fetch_all(&state.db)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
        let total: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM media_library \
             WHERE (?1 IS NULL OR LOWER(title) LIKE ?1 OR LOWER(artist) LIKE ?1)",
        )
        .bind(pattern.as_deref())
        .fetch_one(&state.db)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
        (rows, total)
    };

    #[derive(Serialize)]
    struct LibraryItemWithPlaylists {
        #[serde(flatten)]
        row: MediaLibraryRow,
        playlist_ids: Vec<i64>,
    }

    let memberships = get_library_playlist_memberships(&state.db)
        .await
        .unwrap_or_default();
    let enriched_items: Vec<LibraryItemWithPlaylists> = items
        .into_iter()
        .map(|row| {
            let playlist_ids = memberships.get(&row.id).cloned().unwrap_or_default();
            LibraryItemWithPlaylists { row, playlist_ids }
        })
        .collect();

    let (total_tracks, total_bytes) = get_library_usage(&state.db)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    let rules = load_station_rules(&state.db).await;

    Ok(Json(json!({
        "items": enriched_items,
        "total": filtered_total,
        "total_tracks": total_tracks,
        "total_bytes": total_bytes,
        "quota_mb": rules.library_max_mb,
    })))
}

async fn admin_queue_library_item(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Path(library_id): Path<i64>,
    payload: Option<Json<QueueLibraryPayload>>,
) -> Result<Json<Value>, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let user = state
        .require_permission(&headers, peer, "manage_requests")
        .await?;

    let item: Option<MediaLibraryRow> = sqlx::query_as(
        "SELECT id, title, artist, mp3_path, file_sha256, canonical_source_url, \
                file_size_bytes, duration_seconds, loudness_lufs, thumbnail_url, \
                source_type, play_count, last_played_at, created_at \
         FROM media_library WHERE id = ?",
    )
    .bind(library_id)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;

    let item = item.ok_or_else(|| ApiError::not_found("Library track not found"))?;
    if !StdPath::new(&item.mp3_path).is_file() {
        return Err(ApiError::not_found(
            "Library audio file is missing on disk",
        ));
    }

    let play_next = payload.map(|Json(p)| p.play_next).unwrap_or(false);
    let (priority, queue_position): (i64, Option<i64>) = if play_next {
        let max_prio: i64 = sqlx::query_scalar(
            "SELECT COALESCE(MAX(priority), 0) FROM music_requests WHERE status = 'approved'",
        )
        .fetch_one(&state.db)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
        let min_pos: Option<i64> = sqlx::query_scalar(
            "SELECT MIN(queue_position) FROM music_requests WHERE status = 'approved' AND queue_position IS NOT NULL",
        )
        .fetch_one(&state.db)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
        (max_prio.saturating_add(1), min_pos.map(|m| m.saturating_sub(1)))
    } else {
        (0, None)
    };

    let res = sqlx::query(
        "INSERT INTO music_requests \
         (user_id, title, artist, status, mp3_path, duration_seconds, source_type, \
          reviewed_by, reviewed_at, thumbnail_url, loudness_lufs, priority, queue_position, library_id) \
         VALUES (?, ?, ?, 'approved', ?, ?, 'text_request', ?, datetime('now'), ?, ?, ?, ?, ?)",
    )
    .bind(user.id)
    .bind(&item.title)
    .bind(&item.artist)
    .bind(&item.mp3_path)
    .bind(item.duration_seconds)
    .bind(user.id)
    .bind(&item.thumbnail_url)
    .bind(item.loudness_lufs)
    .bind(priority)
    .bind(queue_position)
    .bind(item.id)
    .execute(&state.db)
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;

    let request_id = res.last_insert_rowid();
    if let Some(rewritten_cover) = rewrite_scoped_cover_url(&item.thumbnail_url, request_id) {
        let _ = sqlx::query("UPDATE music_requests SET thumbnail_url = ? WHERE id = ?")
            .bind(&rewritten_cover)
            .bind(request_id)
            .execute(&state.db)
            .await;
    }
    let ip = get_client_ip(peer, &headers);
    let detail = format!(
        "Queued Media Library track {} ('{}') as request {} (play_next={})",
        item.id, item.title, request_id, play_next
    );
    let _ = add_audit_log(
        &state.db,
        Some(user.id),
        "queue_library_track",
        Some(&detail),
        Some(&ip),
        Some("media"),
        Some("POST"),
        Some("/admin/api/library/queue"),
        None,
    )
    .await;

    state.emit_event(AppEvent::QueueUpdated);
    Ok(Json(json!({
        "status": "success",
        "request_id": request_id,
        "priority": priority,
    })))
}

async fn admin_delete_library_item(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Path(library_id): Path<i64>,
) -> Result<Json<Value>, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let user = state
        .require_permission(&headers, peer, "manage_requests")
        .await?;

    let row: Option<(String, String)> =
        sqlx::query_as("SELECT title, mp3_path FROM media_library WHERE id = ?")
            .bind(library_id)
            .fetch_optional(&state.db)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?;
    let Some((title, mp3_path)) = row else {
        return Err(ApiError::not_found("Library track not found"));
    };

    sqlx::query("DELETE FROM media_library WHERE id = ?")
        .bind(library_id)
        .execute(&state.db)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;

    let _ = sqlx::query(
        "UPDATE music_requests SET mp3_path = NULL, library_id = NULL \
         WHERE mp3_path = ? AND status IN ('played', 'rejected')",
    )
    .bind(&mp3_path)
    .execute(&state.db)
    .await;

    let file_removed = remove_mp3_if_unreferenced(&state.db, &mp3_path, None).await;

    let ip = get_client_ip(peer, &headers);
    let detail = format!("Deleted Media Library track {library_id} ('{title}')");
    let _ = add_audit_log(
        &state.db,
        Some(user.id),
        "delete_library_track",
        Some(&detail),
        Some(&ip),
        Some("media"),
        Some("DELETE"),
        Some("/admin/api/library"),
        None,
    )
    .await;

    Ok(Json(json!({
        "status": "success",
        "file_removed": file_removed,
    })))
}

async fn admin_import_playlist(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Json(payload): Json<PlaylistImportPayload>,
) -> Result<Json<Value>, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let user = state
        .require_permission(&headers, peer, "manage_requests")
        .await?;
    let ip = get_client_ip(peer, &headers);

    let raw_url = payload.url.trim();
    if raw_url.is_empty() {
        return Err(ApiError::bad_request("Playlist URL is required"));
    }
    let max_tracks = payload.max_tracks.unwrap_or(20).clamp(1, 50);
    let auto_approve = payload.auto_approve.unwrap_or(true);
    let status_val = if auto_approve { "approved" } else { "pending" };

    let timeout = std::time::Duration::from_secs(state.config.download_timeout_secs.clamp(15, 180));
    let entries = resolve_playlist_async(
        raw_url,
        &state.config.ytdlp_path,
        &state.config.spotdl_path,
        &state.config.downloader_proxies,
        max_tracks,
        timeout,
    )
    .await
    .map_err(ApiError::bad_request)?;

    let rules = load_station_rules(&state.db).await;
    let mut queued_ids = Vec::new();
    let mut to_download: Vec<(i64, String)> = Vec::new();
    let mut reused_from_library = 0usize;
    let mut skipped_filtered = 0usize;

    for entry in &entries {
        if rules
            .matching_blocked_keyword(&[&entry.title, &entry.artist])
            .is_some()
            || rules.exceeds_max_duration(entry.duration_seconds)
        {
            skipped_filtered += 1;
            continue;
        }

        if let Ok(Some(cached)) = find_library_by_source_url(&state.db, &entry.url).await {
            let res = sqlx::query(
                "INSERT INTO music_requests \
                 (user_id, title, artist, mp3_path, duration_seconds, status, source_type, \
                  reviewed_by, reviewed_at, thumbnail_url, loudness_lufs, library_id) \
                 VALUES (?, ?, ?, ?, ?, ?, 'text_request', ?, datetime('now'), ?, ?, ?)",
            )
            .bind(user.id)
            .bind(&cached.title)
            .bind(&cached.artist)
            .bind(&cached.mp3_path)
            .bind(cached.duration_seconds)
            .bind(status_val)
            .bind(user.id)
            .bind(&cached.thumbnail_url)
            .bind(cached.loudness_lufs)
            .bind(cached.id)
            .execute(&state.db)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?;
            let req_id = res.last_insert_rowid();
            if let Some(rewritten_cover) = rewrite_scoped_cover_url(&cached.thumbnail_url, req_id) {
                let _ = sqlx::query("UPDATE music_requests SET thumbnail_url = ? WHERE id = ?")
                    .bind(&rewritten_cover)
                    .bind(req_id)
                    .execute(&state.db)
                    .await;
            }
            queued_ids.push(req_id);
            reused_from_library += 1;
        } else {
            let res = sqlx::query(
                "INSERT INTO music_requests \
                 (user_id, title, artist, duration_seconds, status, source_type, \
                  reviewed_by, reviewed_at, thumbnail_url) \
                 VALUES (?, ?, ?, ?, ?, 'text_request', ?, datetime('now'), ?)",
            )
            .bind(user.id)
            .bind(&entry.title)
            .bind(&entry.artist)
            .bind(entry.duration_seconds)
            .bind(status_val)
            .bind(user.id)
            .bind(&entry.thumbnail_url)
            .execute(&state.db)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?;
            let req_id = res.last_insert_rowid();
            queued_ids.push(req_id);
            to_download.push((req_id, entry.url.clone()));
        }
    }

    if !to_download.is_empty() {
        let state_bg = Arc::clone(&state);
        let uid = Some(user.id);
        let ip_bg = ip.clone();
        tokio::spawn(async move {
            for (req_id, track_url) in to_download {
                // Wait cleanly if download slots are busy before starting next track in batch
                let guard = loop {
                    if let Some(g) = state_bg.try_reserve_download_slot() {
                        break g;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                };
                download_audio_task(
                    state_bg.db.clone(),
                    state_bg.config.clone(),
                    track_url,
                    req_id,
                    uid,
                    ip_bg.clone(),
                    Arc::clone(&state_bg.download_semaphore),
                    guard,
                    state_bg.events.clone(),
                )
                .await;
            }
        });
    }

    let detail = format!(
        "Imported playlist ({} resolved, {} queued, {} library cache hits, {} filtered)",
        entries.len(),
        queued_ids.len(),
        reused_from_library,
        skipped_filtered
    );
    let _ = add_audit_log(
        &state.db,
        Some(user.id),
        "import_playlist",
        Some(&detail),
        Some(&ip),
        Some("media"),
        Some("POST"),
        Some("/admin/api/playlists/import"),
        None,
    )
    .await;

    state.emit_event(AppEvent::QueueUpdated);
    Ok(Json(json!({
        "status": "success",
        "resolved": entries.len(),
        "queued": queued_ids.len(),
        "reused_from_library": reused_from_library,
        "skipped_filtered": skipped_filtered,
        "request_ids": queued_ids,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::player::AudioPlayer;
    use crate::config::AppConfig;
    use crate::database::db::connect_in_memory;
    use crate::database::models::{init_db, seed_super_admin};
    use crate::security::tokens::generate_session_token;
    use crate::vban_engine::VbanEngine;
    use crate::web::app::create_application;
    use axum::http::Method;
    use tower::ServiceExt;

    #[test]
    fn parses_valid_and_invalid_byte_ranges() {
        assert_eq!(parse_byte_range("bytes=0-99", 1000), Some((0, 99)));
        assert_eq!(parse_byte_range("bytes=500-", 1000), Some((500, 999)));
        // RFC 9110 §14.1.2: end >= file_size clamps to file_size - 1
        assert_eq!(parse_byte_range("bytes=0-1048575", 1000), Some((0, 999)));
        assert_eq!(parse_byte_range("bytes=1000-1010", 1000), None);
        assert_eq!(parse_byte_range("bytes=200-100", 1000), None);
    }

    #[tokio::test]
    async fn auto_advance_never_plays_unmoderated_pending_requests() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = AppConfig::load();
        cfg.static_dir = dir.path().join("static");
        cfg.templates_dir = dir.path().join("templates");
        let pool = connect_in_memory().await.unwrap();
        init_db(&pool).await.unwrap();
        seed_super_admin(&pool, "admin", "hash").await.unwrap();

        let admin_id: i64 = sqlx::query_scalar("SELECT id FROM users WHERE username = 'admin'")
            .fetch_one(&pool)
            .await
            .unwrap();
        let admin_token = generate_session_token(&pool, admin_id, "unknown", 30)
            .await
            .unwrap();

        // Currently playing track (id 1) followed by a pending unmoderated request (id 2)
        let playing_id = sqlx::query(
            "INSERT INTO music_requests (user_id, title, artist, status, source_type) VALUES (?, 'Playing Track', 'Artist', 'playing', 'text_request')",
        )
        .bind(admin_id)
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();

        let pending_id = sqlx::query(
            "INSERT INTO music_requests (user_id, title, artist, status, source_type, source_url) VALUES (?, 'Unmoderated Track', 'Guest', 'pending', 'text_request', 'https://www.youtube.com/watch?v=dQw4w9WgXcQ')",
        )
        .bind(admin_id)
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();

        let vban = Arc::new(VbanEngine::new(dir.path().join("vban_config.json")));
        let player = AudioPlayer::new(
            Arc::clone(&vban),
            "ffmpeg".to_string(),
            "ffprobe".to_string(),
            "yt-dlp".to_string(),
            6980,
            vec![],
        );
        let state = Arc::new(AppState::new(cfg, pool.clone(), vban, player));
        let app = create_application(state);

        let res = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/admin/api/player/advance")
                    .header(header::HOST, "localhost:8000")
                    .header(header::ORIGIN, "http://localhost:8000")
                    .header(header::COOKIE, format!("session_token={admin_token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(res.status(), StatusCode::OK);
        let body_bytes = axum::body::to_bytes(res.into_body(), 1024 * 16)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&body_bytes).unwrap();
        assert_eq!(body["playing_id"], Value::Null);

        let playing_status: String =
            sqlx::query_scalar("SELECT status FROM music_requests WHERE id = ?")
                .bind(playing_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(playing_status, "played");

        let pending_status: String =
            sqlx::query_scalar("SELECT status FROM music_requests WHERE id = ?")
                .bind(pending_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(pending_status, "pending");
    }

    #[tokio::test]
    async fn guest_queue_hides_other_users_pending_requests() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = AppConfig::load();
        cfg.static_dir = dir.path().join("static");
        cfg.templates_dir = dir.path().join("templates");
        let pool = connect_in_memory().await.unwrap();
        init_db(&pool).await.unwrap();
        seed_super_admin(&pool, "admin", "hash").await.unwrap();

        let admin_id: i64 = sqlx::query_scalar("SELECT id FROM users WHERE username = 'admin'")
            .fetch_one(&pool)
            .await
            .unwrap();
        let guest_a_id = sqlx::query(
            "INSERT INTO users (username, password_hash, role, is_active) VALUES ('guest_a', '', 'guest', 1)",
        )
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();
        let guest_b_id = sqlx::query(
            "INSERT INTO users (username, password_hash, role, is_active) VALUES ('guest_b', '', 'guest', 1)",
        )
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();

        let admin_token = generate_session_token(&pool, admin_id, "unknown", 30)
            .await
            .unwrap();
        let guest_a_token = generate_session_token(&pool, guest_a_id, "unknown", 30)
            .await
            .unwrap();

        for (uid, title, status) in [
            (guest_a_id, "Now Playing Song", "playing"),
            (guest_b_id, "Approved Song", "approved"),
            (guest_a_id, "Guest A Pending", "pending"),
            (guest_b_id, "Guest B Secret Pending", "pending"),
            (guest_b_id, "Rejected Song", "rejected"),
        ] {
            sqlx::query(
                "INSERT INTO music_requests (user_id, title, artist, status, source_type) VALUES (?, ?, 'Artist', ?, 'text_request')",
            )
            .bind(uid)
            .bind(title)
            .bind(status)
            .execute(&pool)
            .await
            .unwrap();
        }

        let vban = Arc::new(VbanEngine::new(dir.path().join("vban_config.json")));
        let player = AudioPlayer::new(
            Arc::clone(&vban),
            "ffmpeg".to_string(),
            "ffprobe".to_string(),
            "yt-dlp".to_string(),
            6980,
            vec![],
        );
        let state = Arc::new(AppState::new(cfg, pool, vban, player));
        let app = create_application(state);

        // Guest A sees playing, approved, and their own pending track — never Guest B's pending track
        let guest_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/requests/queue")
                    .header(header::COOKIE, format!("session_token={guest_a_token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(guest_res.status(), StatusCode::OK);
        let guest_bytes = axum::body::to_bytes(guest_res.into_body(), 1024 * 64)
            .await
            .unwrap();
        let guest_items: Vec<Value> = serde_json::from_slice(&guest_bytes).unwrap();
        let guest_titles: Vec<&str> = guest_items
            .iter()
            .map(|v| v["title"].as_str().unwrap())
            .collect();
        assert_eq!(
            guest_titles,
            vec!["Now Playing Song", "Approved Song", "Guest A Pending"]
        );

        // Admin still sees all pending/approved/playing tracks (and not rejected)
        let admin_res = app
            .oneshot(
                Request::builder()
                    .uri("/api/requests/queue")
                    .header(header::COOKIE, format!("session_token={admin_token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(admin_res.status(), StatusCode::OK);
        let admin_bytes = axum::body::to_bytes(admin_res.into_body(), 1024 * 64)
            .await
            .unwrap();
        let admin_items: Vec<Value> = serde_json::from_slice(&admin_bytes).unwrap();
        let admin_titles: Vec<&str> = admin_items
            .iter()
            .map(|v| v["title"].as_str().unwrap())
            .collect();
        assert_eq!(
            admin_titles,
            vec![
                "Now Playing Song",
                "Approved Song",
                "Guest A Pending",
                "Guest B Secret Pending"
            ]
        );
    }

    #[tokio::test]
    async fn submit_request_enforces_bans_link_quotas_and_queue_capacity() {
        use crate::security::auth::{create_manual_ban, generate_access_link, AccessLinkOptions};

        let dir = tempfile::tempdir().unwrap();
        let mut cfg = AppConfig::load();
        cfg.static_dir = dir.path().join("static");
        cfg.templates_dir = dir.path().join("templates");
        cfg.max_concurrent_downloads = 1; // queue capacity = 4
        let pool = connect_in_memory().await.unwrap();
        init_db(&pool).await.unwrap();
        seed_super_admin(&pool, "admin", "hash").await.unwrap();

        let admin_id: i64 = sqlx::query_scalar("SELECT id FROM users WHERE username = 'admin'")
            .fetch_one(&pool)
            .await
            .unwrap();

        // 1. Banned guest is rejected with 403
        let banned_guest_id = sqlx::query(
            "INSERT INTO users (username, password_hash, role, is_active) VALUES ('banned_guest', '', 'guest', 1)",
        )
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();
        create_manual_ban(&pool, Some(banned_guest_id), None, "spam", 60)
            .await
            .unwrap();
        let banned_token = generate_session_token(&pool, banned_guest_id, "unknown", 30)
            .await
            .unwrap();

        // 2. Upload-only link guest cannot submit text requests (403)
        let upload_only_tok = generate_access_link(
            &pool,
            admin_id,
            30,
            AccessLinkOptions {
                can_request: false,
                can_upload: true,
                ..AccessLinkOptions::default()
            },
        )
        .await
        .unwrap();
        let upload_only_link_id: i64 =
            sqlx::query_scalar("SELECT id FROM access_links WHERE token = ?")
                .bind(&upload_only_tok)
                .fetch_one(&pool)
                .await
                .unwrap();
        let upload_only_guest_id = sqlx::query(
            "INSERT INTO users (username, password_hash, role, is_active, source_link_id) VALUES ('upload_only_g', '', 'guest', 1, ?)",
        )
        .bind(upload_only_link_id)
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();
        let upload_only_session =
            generate_session_token(&pool, upload_only_guest_id, "unknown", 30)
                .await
                .unwrap();

        // 3. Normal guest for queue-saturation test (429)
        let normal_guest_id = sqlx::query(
            "INSERT INTO users (username, password_hash, role, is_active) VALUES ('normal_g', '', 'guest', 1)",
        )
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();
        let normal_session = generate_session_token(&pool, normal_guest_id, "unknown", 30)
            .await
            .unwrap();

        let vban = Arc::new(VbanEngine::new(dir.path().join("vban_config.json")));
        let player = AudioPlayer::new(
            Arc::clone(&vban),
            "ffmpeg".to_string(),
            "ffprobe".to_string(),
            "yt-dlp".to_string(),
            6980,
            vec![],
        );
        let state = Arc::new(AppState::new(cfg, pool.clone(), vban, player));
        let app = create_application(Arc::clone(&state));

        let banned_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/requests/submit")
                    .header(header::HOST, "localhost:8000")
                    .header(header::ORIGIN, "http://localhost:8000")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .header(header::COOKIE, format!("session_token={banned_token}"))
                    .body(Body::from("title=Darude+Sandstorm&artist=Darude"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(banned_res.status(), StatusCode::FORBIDDEN);

        let upload_only_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/requests/submit")
                    .header(header::HOST, "localhost:8000")
                    .header(header::ORIGIN, "http://localhost:8000")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .header(
                        header::COOKIE,
                        format!("session_token={upload_only_session}"),
                    )
                    .body(Body::from("title=Darude+Sandstorm&artist=Darude"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(upload_only_res.status(), StatusCode::FORBIDDEN);

        // Saturate all 4 download queue slots and assert next submit returns 429 without DB insert
        let _held: Vec<_> = (0..4)
            .map(|_| state.try_reserve_download_slot().unwrap())
            .collect();
        let busy_res = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/requests/submit")
                    .header(header::HOST, "localhost:8000")
                    .header(header::ORIGIN, "http://localhost:8000")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .header(header::COOKIE, format!("session_token={normal_session}"))
                    .body(Body::from("title=Darude+Sandstorm&artist=Darude"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(busy_res.status(), StatusCode::TOO_MANY_REQUESTS);

        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM music_requests")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 0);
    }

    #[tokio::test]
    async fn reject_request_removes_mp3_from_disk_and_clears_path() {
        let dir = tempfile::tempdir().unwrap();
        let mp3_file = dir.path().join("rejected_song.mp3");
        std::fs::write(&mp3_file, b"ID3dummy").unwrap();
        assert!(mp3_file.exists());

        let mut cfg = AppConfig::load();
        cfg.static_dir = dir.path().join("static");
        cfg.templates_dir = dir.path().join("templates");
        let pool = connect_in_memory().await.unwrap();
        init_db(&pool).await.unwrap();
        seed_super_admin(&pool, "admin", "hash").await.unwrap();

        let admin_id: i64 = sqlx::query_scalar("SELECT id FROM users WHERE username = 'admin'")
            .fetch_one(&pool)
            .await
            .unwrap();
        let admin_token = generate_session_token(&pool, admin_id, "unknown", 30)
            .await
            .unwrap();

        let req_id = sqlx::query(
            "INSERT INTO music_requests (user_id, title, artist, status, source_type, mp3_path) VALUES (?, 'Bad Song', 'X', 'pending', 'upload', ?)",
        )
        .bind(admin_id)
        .bind(mp3_file.to_string_lossy().as_ref())
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();

        let vban = Arc::new(VbanEngine::new(dir.path().join("vban_config.json")));
        let player = AudioPlayer::new(
            Arc::clone(&vban),
            "ffmpeg".to_string(),
            "ffprobe".to_string(),
            "yt-dlp".to_string(),
            6980,
            vec![],
        );
        let state = Arc::new(AppState::new(cfg, pool.clone(), vban, player));
        let app = create_application(state);

        let res = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(format!("/admin/api/requests/{req_id}/reject"))
                    .header(header::HOST, "localhost:8000")
                    .header(header::ORIGIN, "http://localhost:8000")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, format!("session_token={admin_token}"))
                    .body(Body::from(r#"{"reason":"inappropriate"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert!(!mp3_file.exists());

        let (status, path): (String, Option<String>) =
            sqlx::query_as("SELECT status, mp3_path FROM music_requests WHERE id = ?")
                .bind(req_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(status, "rejected");
        assert!(path.is_none());
    }

    #[tokio::test]
    async fn sse_events_requires_auth_and_filters_admin_only_events() {
        use axum::body::HttpBody;
        use std::pin::Pin;
        use std::time::Duration;

        let dir = tempfile::tempdir().unwrap();
        let mut cfg = AppConfig::load();
        cfg.static_dir = dir.path().join("static");
        cfg.templates_dir = dir.path().join("templates");
        let pool = connect_in_memory().await.unwrap();
        init_db(&pool).await.unwrap();
        seed_super_admin(&pool, "admin", "hash").await.unwrap();

        let admin_id: i64 = sqlx::query_scalar("SELECT id FROM users WHERE username = 'admin'")
            .fetch_one(&pool)
            .await
            .unwrap();
        let guest_id = sqlx::query(
            "INSERT INTO users (username, password_hash, role, is_active) VALUES ('sse_guest', '', 'guest', 1)",
        )
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();

        let admin_token = generate_session_token(&pool, admin_id, "unknown", 30)
            .await
            .unwrap();
        let guest_token = generate_session_token(&pool, guest_id, "unknown", 30)
            .await
            .unwrap();

        let vban = Arc::new(VbanEngine::new(dir.path().join("vban_config.json")));
        let player = AudioPlayer::new(
            Arc::clone(&vban),
            "ffmpeg".to_string(),
            "ffprobe".to_string(),
            "yt-dlp".to_string(),
            6980,
            vec![],
        );
        let state = Arc::new(AppState::new(cfg, pool, vban, player));
        let app = create_application(Arc::clone(&state));

        // 1. Unauthenticated SSE request is rejected with 401
        let unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/events")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        // Helper to read the next data frame from an Axum Body with a timeout
        async fn next_chunk(body: &mut Body) -> String {
            let frame = tokio::time::timeout(
                Duration::from_secs(2),
                std::future::poll_fn(|cx| Pin::new(&mut *body).poll_frame(cx)),
            )
            .await
            .expect("timed out waiting for SSE chunk")
            .expect("stream ended unexpectedly")
            .expect("frame error");
            let data = frame.into_data().expect("expected data frame");
            String::from_utf8(data.to_vec()).unwrap()
        }

        // 2. Guest connects: receives ': connected', skips admin-only RoutesUpdated, receives QueueUpdated
        let guest_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/events")
                    .header(header::COOKIE, format!("session_token={guest_token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(guest_resp.status(), StatusCode::OK);
        assert!(guest_resp
            .headers()
            .get(header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap()
            .contains("text/event-stream"));
        assert_eq!(
            guest_resp.headers().get("x-accel-buffering").unwrap(),
            "no"
        );
        let mut guest_body = guest_resp.into_body();
        let hello = next_chunk(&mut guest_body).await;
        assert!(hello.contains(": connected"));

        // Emit admin-only event first, then public QueueUpdated
        state.emit_event(AppEvent::RoutesUpdated);
        state.emit_event(AppEvent::QueueUpdated);

        let guest_ev = next_chunk(&mut guest_body).await;
        assert!(!guest_ev.contains("routes_updated"));
        assert!(guest_ev.contains("event: queue_updated"));

        // 3. Admin connects and receives admin-only RoutesUpdated
        let admin_resp = app
            .oneshot(
                Request::builder()
                    .uri("/api/events")
                    .header(header::COOKIE, format!("session_token={admin_token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(admin_resp.status(), StatusCode::OK);
        let mut admin_body = admin_resp.into_body();
        let _ = next_chunk(&mut admin_body).await; // : connected
        state.emit_event(AppEvent::RoutesUpdated);
        let admin_ev = next_chunk(&mut admin_body).await;
        assert!(admin_ev.contains("event: routes_updated"));
    }

    #[tokio::test]
    async fn admin_requests_supports_pagination_and_total_count_header() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = AppConfig::load();
        cfg.static_dir = dir.path().join("static");
        cfg.templates_dir = dir.path().join("templates");
        let pool = connect_in_memory().await.unwrap();
        init_db(&pool).await.unwrap();
        seed_super_admin(&pool, "admin", "hash").await.unwrap();

        let admin_id: i64 = sqlx::query_scalar("SELECT id FROM users WHERE username = 'admin'")
            .fetch_one(&pool)
            .await
            .unwrap();
        let admin_token = generate_session_token(&pool, admin_id, "unknown", 30)
            .await
            .unwrap();

        let vban = Arc::new(VbanEngine::new(dir.path().join("vban_config.json")));
        let player = AudioPlayer::new(
            Arc::clone(&vban),
            "ffmpeg".to_string(),
            "ffprobe".to_string(),
            "yt-dlp".to_string(),
            6980,
            vec![],
        );
        let state = Arc::new(AppState::new(cfg, pool.clone(), vban, player));
        let app = create_application(state);

        for idx in 1..=5 {
            let status = if idx <= 3 { "approved" } else { "pending" };
            sqlx::query(
                "INSERT INTO music_requests (user_id, title, artist, status, source_type) VALUES (?, ?, 'Artist', ?, 'text_request')",
            )
            .bind(admin_id)
            .bind(format!("Track {idx}"))
            .bind(status)
            .execute(&pool)
            .await
            .unwrap();
        }

        // Page 2 with limit=2, offset=2 across all 5 requests
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/admin/api/requests?limit=2&offset=2")
                    .header(header::COOKIE, format!("session_token={admin_token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(res.headers().get("x-total-count").unwrap(), "5");
        let body = axum::body::to_bytes(res.into_body(), 16 * 1024)
            .await
            .unwrap();
        let rows: Vec<Value> = serde_json::from_slice(&body).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["title"], "Track 3");
        assert_eq!(rows[1]["title"], "Track 4");

        // Status filter + clamping negative offset and 0 limit
        let res_filtered = app
            .oneshot(
                Request::builder()
                    .uri("/admin/api/requests?status=approved&limit=0&offset=-5")
                    .header(header::COOKIE, format!("session_token={admin_token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res_filtered.status(), StatusCode::OK);
        assert_eq!(res_filtered.headers().get("x-total-count").unwrap(), "3");
        let body = axum::body::to_bytes(res_filtered.into_body(), 16 * 1024)
            .await
            .unwrap();
        let rows: Vec<Value> = serde_json::from_slice(&body).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["title"], "Track 1");
    }

    #[tokio::test]
    async fn audio_settings_endpoint_enforces_rbac_and_clamps_updates() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = AppConfig::load();
        cfg.static_dir = dir.path().join("static");
        cfg.templates_dir = dir.path().join("templates");
        let pool = connect_in_memory().await.unwrap();
        init_db(&pool).await.unwrap();
        seed_super_admin(&pool, "admin", "hash").await.unwrap();

        let admin_id: i64 = sqlx::query_scalar("SELECT id FROM users WHERE username = 'admin'")
            .fetch_one(&pool)
            .await
            .unwrap();
        let guest_id: i64 = sqlx::query_scalar(
            "INSERT INTO users (username, password_hash, role, is_active) VALUES ('audio_guest', '', 'guest', 1) RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap();

        let admin_token = generate_session_token(&pool, admin_id, "unknown", 30)
            .await
            .unwrap();
        let guest_token = generate_session_token(&pool, guest_id, "unknown", 30)
            .await
            .unwrap();

        let vban = Arc::new(VbanEngine::new(dir.path().join("vban_config.json")));
        let player = AudioPlayer::new(
            Arc::clone(&vban),
            "ffmpeg".to_string(),
            "ffprobe".to_string(),
            "yt-dlp".to_string(),
            6980,
            vec![],
        );
        let state = Arc::new(AppState::new(cfg, pool, vban, player));
        let app = create_application(state);

        // Guest cannot read or mutate audio settings
        let guest_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/admin/api/audio/settings")
                    .header(header::COOKIE, format!("session_token={guest_token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(guest_res.status(), StatusCode::FORBIDDEN);

        // Admin PATCH clamps out-of-range values and persists runtime settings
        let patch_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::PATCH)
                    .uri("/admin/api/audio/settings")
                    .header(header::HOST, "localhost:8000")
                    .header(header::ORIGIN, "http://localhost:8000")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, format!("session_token={admin_token}"))
                    .body(Body::from(
                        r#"{"loudness_normalize":false,"loudness_target_lufs":-99.0,"auto_duck_db":-80.0,"dj_mix_into_music":true,"crossfade_secs":42.0,"eq_enabled":true,"eq_low_db":24.0,"eq_mid_db":-24.0,"eq_high_db":4.5,"limiter_enabled":true,"limiter_ceiling_db":2.0}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(patch_res.status(), StatusCode::OK);
        let body = axum::body::to_bytes(patch_res.into_body(), 16 * 1024)
            .await
            .unwrap();
        let updated: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(updated["loudness_normalize"], false);
        assert_eq!(updated["loudness_target_lufs"], -30.0);
        assert_eq!(updated["auto_duck_db"], -30.0);
        assert_eq!(updated["dj_mix_into_music"], true);
        assert_eq!(updated["crossfade_secs"], 10.0);
        assert_eq!(updated["eq_enabled"], true);
        assert_eq!(updated["eq_low_db"], 12.0);
        assert_eq!(updated["eq_mid_db"], -12.0);
        assert_eq!(updated["eq_high_db"], 4.5);
        assert_eq!(updated["limiter_enabled"], true);
        assert!((updated["limiter_ceiling_db"].as_f64().unwrap() - (-0.1)).abs() < 1e-3);

        // Live meters endpoint enforces RBAC (guest forbidden, admin allowed)
        let guest_meters = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/admin/api/audio/meters")
                    .header(header::COOKIE, format!("session_token={guest_token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(guest_meters.status(), StatusCode::FORBIDDEN);

        let admin_meters = app
            .oneshot(
                Request::builder()
                    .uri("/admin/api/audio/meters")
                    .header(header::COOKIE, format!("session_token={admin_token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(admin_meters.status(), StatusCode::OK);
        let m_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(admin_meters.into_body(), 4096).await.unwrap(),
        )
        .unwrap();
        assert_eq!(m_json["active"], false);
        assert_eq!(m_json["left_rms_db"], -120.0);
    }

    #[tokio::test]
    async fn search_preview_enforces_auth_bans_and_input_validation() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = AppConfig::load();
        cfg.static_dir = dir.path().join("static");
        cfg.templates_dir = dir.path().join("templates");
        let pool = connect_in_memory().await.unwrap();
        init_db(&pool).await.unwrap();
        seed_super_admin(&pool, "admin", "hash").await.unwrap();

        let guest_id: i64 = sqlx::query_scalar(
            "INSERT INTO users (username, password_hash, role, is_active) VALUES ('search_guest', '', 'guest', 1) RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let guest_token = generate_session_token(&pool, guest_id, "unknown", 30)
            .await
            .unwrap();

        let vban = Arc::new(VbanEngine::new(dir.path().join("vban_config.json")));
        let player = AudioPlayer::new(
            Arc::clone(&vban),
            "ffmpeg".to_string(),
            "ffprobe".to_string(),
            "yt-dlp".to_string(),
            6980,
            vec![],
        );
        let state = Arc::new(AppState::new(cfg, pool.clone(), vban, player));
        let app = create_application(state);

        // Unauthenticated -> 401
        let unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/requests/search?q=daft+punk")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        // Short query or CLI flag injection -> 400
        for bad_q in ["a", "--exec=calc", "file:///etc/passwd"] {
            let bad = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(format!("/api/requests/search?q={bad_q}"))
                        .header(header::COOKIE, format!("session_token={guest_token}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(bad.status(), StatusCode::BAD_REQUEST, "expected 400 for {bad_q}");
        }

        // Banned user -> 403
        sqlx::query("INSERT INTO user_bans (user_id, reason, is_active) VALUES (?, 'spam', 1)")
            .bind(guest_id)
            .execute(&pool)
            .await
            .unwrap();
        let banned = app
            .oneshot(
                Request::builder()
                    .uri("/api/requests/search?q=daft+punk")
                    .header(header::COOKIE, format!("session_token={guest_token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(banned.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn queue_upvotes_toggle_and_fair_ordering_prevents_hogging() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = AppConfig::load();
        cfg.static_dir = dir.path().join("static");
        cfg.templates_dir = dir.path().join("templates");
        let pool = connect_in_memory().await.unwrap();
        init_db(&pool).await.unwrap();
        seed_super_admin(&pool, "admin", "hash").await.unwrap();

        let alice_id: i64 = sqlx::query_scalar(
            "INSERT INTO users (username, password_hash, role, is_active) VALUES ('alice', '', 'guest', 1) RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let bob_id: i64 = sqlx::query_scalar(
            "INSERT INTO users (username, password_hash, role, is_active) VALUES ('bob', '', 'guest', 1) RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let charlie_id: i64 = sqlx::query_scalar(
            "INSERT INTO users (username, password_hash, role, is_active) VALUES ('charlie', '', 'guest', 1) RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap();

        let alice_tok = generate_session_token(&pool, alice_id, "unknown", 30)
            .await
            .unwrap();
        let bob_tok = generate_session_token(&pool, bob_id, "unknown", 30)
            .await
            .unwrap();

        // Alice queues two tracks first, then Bob queues one, then Charlie queues one, plus a pending track
        let a1 = sqlx::query("INSERT INTO music_requests (user_id, title, status, source_type) VALUES (?, 'Alice 1', 'approved', 'text_request')")
            .bind(alice_id).execute(&pool).await.unwrap().last_insert_rowid();
        let a2 = sqlx::query("INSERT INTO music_requests (user_id, title, status, source_type) VALUES (?, 'Alice 2', 'approved', 'text_request')")
            .bind(alice_id).execute(&pool).await.unwrap().last_insert_rowid();
        let b1 = sqlx::query("INSERT INTO music_requests (user_id, title, status, source_type) VALUES (?, 'Bob 1', 'approved', 'text_request')")
            .bind(bob_id).execute(&pool).await.unwrap().last_insert_rowid();
        let c1 = sqlx::query("INSERT INTO music_requests (user_id, title, status, source_type) VALUES (?, 'Charlie 1', 'approved', 'text_request')")
            .bind(charlie_id).execute(&pool).await.unwrap().last_insert_rowid();
        let pending_id = sqlx::query("INSERT INTO music_requests (user_id, title, status, source_type) VALUES (?, 'Unmoderated', 'pending', 'text_request')")
            .bind(bob_id).execute(&pool).await.unwrap().last_insert_rowid();

        let vban = Arc::new(VbanEngine::new(dir.path().join("vban_config.json")));
        let player = AudioPlayer::new(
            Arc::clone(&vban),
            "ffmpeg".to_string(),
            "ffprobe".to_string(),
            "yt-dlp".to_string(),
            6980,
            vec![],
        );
        let state = Arc::new(AppState::new(cfg, pool, vban, player));
        let app = create_application(state);

        // Cannot vote on pending tracks
        let bad_vote = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(format!("/api/requests/{pending_id}/vote"))
                    .header(header::HOST, "localhost:8000")
                    .header(header::ORIGIN, "http://localhost:8000")
                    .header(header::COOKIE, format!("session_token={bob_tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_vote.status(), StatusCode::BAD_REQUEST);

        // With 0 votes: fair ordering places Bob 1 and Charlie 1 ahead of Alice's 2nd track
        let q1 = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/requests/queue")
                    .header(header::COOKIE, format!("session_token={alice_tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = axum::body::to_bytes(q1.into_body(), 32 * 1024).await.unwrap();
        let rows: Vec<Value> = serde_json::from_slice(&body).unwrap();
        let ids: Vec<i64> = rows.iter().map(|r| r["id"].as_i64().unwrap()).collect();
        assert_eq!(ids, vec![a1, b1, c1, a2]);

        // Alice and Bob upvote Charlie 1 -> Charlie 1 jumps to the front (vote_count = 2)
        for tok in [&alice_tok, &bob_tok] {
            let v = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri(format!("/api/requests/{c1}/vote"))
                        .header(header::HOST, "localhost:8000")
                        .header(header::ORIGIN, "http://localhost:8000")
                        .header(header::COOKIE, format!("session_token={tok}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(v.status(), StatusCode::OK);
        }

        let q2 = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/requests/queue")
                    .header(header::COOKIE, format!("session_token={alice_tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = axum::body::to_bytes(q2.into_body(), 32 * 1024).await.unwrap();
        let rows: Vec<Value> = serde_json::from_slice(&body).unwrap();
        assert_eq!(rows[0]["id"], c1);
        assert_eq!(rows[0]["vote_count"], 2);
        assert_eq!(rows[0]["user_voted"], true);

        // Calling vote again toggles Alice's vote back off (vote_count = 1)
        let toggle_off = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(format!("/api/requests/{c1}/vote"))
                    .header(header::HOST, "localhost:8000")
                    .header(header::ORIGIN, "http://localhost:8000")
                    .header(header::COOKIE, format!("session_token={alice_tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(toggle_off.status(), StatusCode::OK);
        let body = axum::body::to_bytes(toggle_off.into_body(), 4096)
            .await
            .unwrap();
        let resp: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(resp["voted"], false);
        assert_eq!(resp["vote_count"], 1);
    }

    #[tokio::test]
    async fn my_requests_eta_dedications_now_playing_and_cancel_work() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = AppConfig::load();
        cfg.static_dir = dir.path().join("static");
        cfg.templates_dir = dir.path().join("templates");
        let pool = connect_in_memory().await.unwrap();
        init_db(&pool).await.unwrap();
        seed_super_admin(&pool, "admin", "hash").await.unwrap();

        let alice_id: i64 = sqlx::query_scalar(
            "INSERT INTO users (username, password_hash, role, is_active) VALUES ('eta_alice', '', 'guest', 1) RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let bob_id: i64 = sqlx::query_scalar(
            "INSERT INTO users (username, password_hash, role, is_active) VALUES ('eta_bob', '', 'guest', 1) RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap();

        let alice_tok = generate_session_token(&pool, alice_id, "unknown", 30)
            .await
            .unwrap();
        let bob_tok = generate_session_token(&pool, bob_id, "unknown", 30)
            .await
            .unwrap();

        let mp3_path = dir.path().join("cancel_me.mp3");
        std::fs::write(&mp3_path, b"ID3dummy").unwrap();

        let playing_id = sqlx::query(
            "INSERT INTO music_requests (user_id, title, artist, duration_seconds, status, source_type, dedication) VALUES (?, 'Now Song', 'Band', 200, 'playing', 'upload', 'Happy Birthday Sam!')",
        )
        .bind(alice_id).execute(&pool).await.unwrap().last_insert_rowid();

        let q1_id = sqlx::query(
            "INSERT INTO music_requests (user_id, title, artist, duration_seconds, status, source_type, mp3_path) VALUES (?, 'Next Song', 'DJ', 120, 'approved', 'upload', ?)",
        )
        .bind(alice_id)
        .bind(mp3_path.to_string_lossy().as_ref())
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();

        let q2_id = sqlx::query(
            "INSERT INTO music_requests (user_id, title, artist, duration_seconds, status, source_type) VALUES (?, 'Third Song', 'Crew', 240, 'approved', 'text_request')",
        )
        .bind(bob_id).execute(&pool).await.unwrap().last_insert_rowid();

        let _rej_id = sqlx::query(
            "INSERT INTO music_requests (user_id, title, artist, status, source_type, reject_reason) VALUES (?, 'Noisy Track', 'X', 'rejected', 'text_request', 'Too loud')",
        )
        .bind(alice_id).execute(&pool).await.unwrap().last_insert_rowid();

        let vban = Arc::new(VbanEngine::new(dir.path().join("vban_config.json")));
        let player = AudioPlayer::new(
            Arc::clone(&vban),
            "ffmpeg".to_string(),
            "ffprobe".to_string(),
            "yt-dlp".to_string(),
            6980,
            vec![],
        );
        let state = Arc::new(AppState::new(cfg, pool.clone(), vban, player));
        let app = create_application(state);

        // 1. Now Playing exposes dedication without leaking filesystem paths
        let np = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/requests/now-playing")
                    .header(header::COOKIE, format!("session_token={bob_tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(np.status(), StatusCode::OK);
        let np_json: Value =
            serde_json::from_slice(&axum::body::to_bytes(np.into_body(), 8192).await.unwrap())
                .unwrap();
        assert_eq!(np_json["track"]["id"], playing_id);
        assert_eq!(np_json["track"]["dedication"], "Happy Birthday Sam!");

        // 2. Queue ETA accumulates durations (q1: 0s wait pos 1, q2: 120s wait pos 2)
        let q = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/requests/queue")
                    .header(header::COOKIE, format!("session_token={bob_tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let q_rows: Vec<Value> =
            serde_json::from_slice(&axum::body::to_bytes(q.into_body(), 16 * 1024).await.unwrap())
                .unwrap();
        let q1_row = q_rows.iter().find(|r| r["id"] == q1_id).unwrap();
        let q2_row = q_rows.iter().find(|r| r["id"] == q2_id).unwrap();
        assert_eq!(q1_row["queue_position"], 1);
        assert_eq!(q1_row["estimated_wait_seconds"], 0.0);
        assert_eq!(q2_row["queue_position"], 2);
        assert_eq!(q2_row["estimated_wait_seconds"], 120.0);
        assert_eq!(q2_row["is_mine"], true);
        assert_eq!(q1_row["is_mine"], false);

        // 3. My Requests returns rejected reason, can_cancel flags, and positions
        let mine = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/requests/mine")
                    .header(header::COOKIE, format!("session_token={alice_tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(mine.status(), StatusCode::OK);
        let mine_rows: Vec<Value> =
            serde_json::from_slice(&axum::body::to_bytes(mine.into_body(), 16 * 1024).await.unwrap())
                .unwrap();
        assert_eq!(mine_rows.len(), 3);
        let rej_row = mine_rows.iter().find(|r| r["status"] == "rejected").unwrap();
        assert_eq!(rej_row["reject_reason"], "Too loud");
        assert_eq!(rej_row["can_cancel"], false);

        // 4. Bob cannot cancel Alice's request (403)
        let forbidden_cancel = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::DELETE)
                    .uri(format!("/api/requests/{q1_id}/cancel"))
                    .header(header::HOST, "localhost:8000")
                    .header(header::ORIGIN, "http://localhost:8000")
                    .header(header::COOKIE, format!("session_token={bob_tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(forbidden_cancel.status(), StatusCode::FORBIDDEN);

        // 5. Alice cannot cancel her currently playing track (409)
        let playing_cancel = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::DELETE)
                    .uri(format!("/api/requests/{playing_id}/cancel"))
                    .header(header::HOST, "localhost:8000")
                    .header(header::ORIGIN, "http://localhost:8000")
                    .header(header::COOKIE, format!("session_token={alice_tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(playing_cancel.status(), StatusCode::CONFLICT);

        // 6. Alice cancels her queued approved request -> deletes row and MP3 file
        let ok_cancel = app
            .oneshot(
                Request::builder()
                    .method(Method::DELETE)
                    .uri(format!("/api/requests/{q1_id}/cancel"))
                    .header(header::HOST, "localhost:8000")
                    .header(header::ORIGIN, "http://localhost:8000")
                    .header(header::COOKIE, format!("session_token={alice_tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok_cancel.status(), StatusCode::OK);
        assert!(!mp3_path.exists());
        let exists: Option<i64> =
            sqlx::query_scalar("SELECT id FROM music_requests WHERE id = ?")
                .bind(q1_id)
                .fetch_optional(&pool)
                .await
                .unwrap();
        assert!(exists.is_none());
    }

    #[tokio::test]
    async fn play_next_bulk_moderation_content_filters_and_auto_approve_work() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = AppConfig::load();
        cfg.static_dir = dir.path().join("static");
        cfg.templates_dir = dir.path().join("templates");
        let pool = connect_in_memory().await.unwrap();
        init_db(&pool).await.unwrap();
        seed_super_admin(&pool, "admin", "hash").await.unwrap();

        let admin_id: i64 = sqlx::query_scalar("SELECT id FROM users WHERE username = 'admin'")
            .fetch_one(&pool)
            .await
            .unwrap();
        let guest_id: i64 = sqlx::query_scalar(
            "INSERT INTO users (username, password_hash, role, is_active) VALUES ('rules_guest', '', 'guest', 1) RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap();

        let admin_tok = generate_session_token(&pool, admin_id, "unknown", 30)
            .await
            .unwrap();
        let guest_tok = generate_session_token(&pool, guest_id, "unknown", 30)
            .await
            .unwrap();

        let vban = Arc::new(VbanEngine::new(dir.path().join("vban_config.json")));
        let player = AudioPlayer::new(
            Arc::clone(&vban),
            "ffmpeg".to_string(),
            "ffprobe".to_string(),
            "yt-dlp".to_string(),
            6980,
            vec![],
        );
        let state = Arc::new(AppState::new(cfg, pool.clone(), vban, player));
        let app = create_application(state);

        // 1. Update station rules via PATCH: enable auto_approve, block "bannedword", duplicate window 60m
        let rules_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::PATCH)
                    .uri("/admin/api/station/rules")
                    .header(header::HOST, "localhost:8000")
                    .header(header::ORIGIN, "http://localhost:8000")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, format!("session_token={admin_tok}"))
                    .body(Body::from(
                        r#"{"auto_approve":true,"auto_dj_enabled":true,"max_duration_secs":300,"duplicate_window_minutes":60,"blocked_keywords":["BannedWord"]}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(rules_res.status(), StatusCode::OK);

        // 2. Submitting a track matching blocked keyword is rejected with 400
        let blocked_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/requests/submit")
                    .header(header::HOST, "localhost:8000")
                    .header(header::ORIGIN, "http://localhost:8000")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .header(header::COOKIE, format!("session_token={guest_tok}"))
                    .body(Body::from("title=Some+bannedword+Remix&artist=DJ"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(blocked_res.status(), StatusCode::BAD_REQUEST);

        // 3. Duplicate submission within window is rejected with 409
        sqlx::query(
            "INSERT INTO music_requests (user_id, title, artist, status, source_type) VALUES (?, 'Existing Hit', 'Band', 'approved', 'text_request')",
        )
        .bind(guest_id)
        .execute(&pool)
        .await
        .unwrap();

        let dup_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/requests/submit")
                    .header(header::HOST, "localhost:8000")
                    .header(header::ORIGIN, "http://localhost:8000")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .header(header::COOKIE, format!("session_token={guest_tok}"))
                    .body(Body::from("title=existing+hit&artist=Band"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(dup_res.status(), StatusCode::CONFLICT);

        // 4. Play Next bumps a later track to the very front of the queue
        let t1 = sqlx::query("INSERT INTO music_requests (user_id, title, status, source_type) VALUES (?, 'First', 'approved', 'text_request')")
            .bind(guest_id).execute(&pool).await.unwrap().last_insert_rowid();
        let t2 = sqlx::query("INSERT INTO music_requests (user_id, title, status, source_type) VALUES (?, 'VIP Song', 'pending', 'text_request')")
            .bind(guest_id).execute(&pool).await.unwrap().last_insert_rowid();

        let pn = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(format!("/admin/api/requests/{t2}/play-next"))
                    .header(header::HOST, "localhost:8000")
                    .header(header::ORIGIN, "http://localhost:8000")
                    .header(header::COOKIE, format!("session_token={admin_tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(pn.status(), StatusCode::OK);

        let q = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/requests/queue")
                    .header(header::COOKIE, format!("session_token={guest_tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let rows: Vec<Value> =
            serde_json::from_slice(&axum::body::to_bytes(q.into_body(), 16 * 1024).await.unwrap())
                .unwrap();
        assert_eq!(rows[0]["id"], t2);

        // 5. Bulk reject removes MP3 from disk and updates all targeted IDs
        let bulk_mp3 = dir.path().join("bulk_drop.mp3");
        std::fs::write(&bulk_mp3, b"ID3bulk").unwrap();
        let t3 = sqlx::query("INSERT INTO music_requests (user_id, title, status, source_type, mp3_path) VALUES (?, 'Spam', 'pending', 'upload', ?)")
            .bind(guest_id)
            .bind(bulk_mp3.to_string_lossy().as_ref())
            .execute(&pool)
            .await
            .unwrap()
            .last_insert_rowid();

        let bulk_res = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/admin/api/requests/bulk")
                    .header(header::HOST, "localhost:8000")
                    .header(header::ORIGIN, "http://localhost:8000")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, format!("session_token={admin_tok}"))
                    .body(Body::from(
                        json!({"action": "reject", "ids": [t1, t3], "reason": "cleanup"}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bulk_res.status(), StatusCode::OK);
        assert!(!bulk_mp3.exists());
        let rejected_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM music_requests WHERE id IN (?, ?) AND status = 'rejected'",
        )
        .bind(t1)
        .bind(t3)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(rejected_count, 2);
    }

    #[tokio::test]
    async fn public_tv_and_obs_displays_expose_only_playing_and_approved_tracks() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = AppConfig::load();
        let manifest_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        cfg.static_dir = manifest_dir.join("static");
        cfg.templates_dir = manifest_dir.join("templates");
        let pool = connect_in_memory().await.unwrap();
        init_db(&pool).await.unwrap();

        let playing_id = sqlx::query(
            "INSERT INTO music_requests (title, artist, status, source_type, dedication, thumbnail_url) \
             VALUES ('Live Anthem', 'DJ Room', 'playing', 'upload', 'Cheers!', '/admin/api/requests/1/cover')",
        )
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();

        let pending_id = sqlx::query(
            "INSERT INTO music_requests (title, artist, status, source_type) VALUES ('Secret Pending', 'X', 'pending', 'text_request')",
        )
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();

        sqlx::query(
            "INSERT INTO music_requests (title, artist, status, source_type) VALUES ('Next Approved', 'Band', 'approved', 'text_request')",
        )
        .execute(&pool)
        .await
        .unwrap();

        let vban = Arc::new(VbanEngine::new(dir.path().join("vban_config.json")));
        let player = AudioPlayer::new(
            Arc::clone(&vban),
            "ffmpeg".to_string(),
            "ffprobe".to_string(),
            "yt-dlp".to_string(),
            6980,
            vec![],
        );
        let state = Arc::new(AppState::new(cfg, pool, vban, player));
        let app = create_application(state);

        // Public JSON works without session cookie, rewrites cover URL, hides pending tracks
        let api_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/public/now-playing")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(api_res.status(), StatusCode::OK);
        let body: Value =
            serde_json::from_slice(&axum::body::to_bytes(api_res.into_body(), 16 * 1024).await.unwrap())
                .unwrap();
        assert_eq!(body["track"]["title"], "Live Anthem");
        assert_eq!(body["track"]["dedication"], "Cheers!");
        assert_eq!(
            body["track"]["thumbnail_url"],
            format!("/api/public/cover/{playing_id}")
        );
        let up_next = body["up_next"].as_array().unwrap();
        assert_eq!(up_next.len(), 1);
        assert_eq!(up_next[0]["title"], "Next Approved");

        // Public cover endpoint refuses non-playing tracks
        let non_playing_cover = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/api/public/cover/{pending_id}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(non_playing_cover.status(), StatusCode::NOT_FOUND);

        // TV and OBS pages render 200 OK without cookies
        for page in ["/now-playing", "/overlay/obs"] {
            let res = app
                .clone()
                .oneshot(Request::builder().uri(page).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::OK, "expected 200 for {page}");
        }
    }

    #[tokio::test]
    async fn streaming_upload_rejects_oversized_payloads_with_413() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = AppConfig::load();
        cfg.upload_dir = dir.path().join("uploads");
        cfg.quarantine_dir = dir.path().join("quarantine");
        cfg.static_dir = dir.path().join("static");
        cfg.templates_dir = dir.path().join("templates");
        cfg.max_upload_size_bytes = 512;

        let pool = connect_in_memory().await.unwrap();
        init_db(&pool).await.unwrap();
        let guest_id: i64 = sqlx::query_scalar(
            "INSERT INTO users (username, password_hash, role, is_active) VALUES ('up_guest', '', 'guest', 1) RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let tok = generate_session_token(&pool, guest_id, "unknown", 30)
            .await
            .unwrap();

        let vban = Arc::new(VbanEngine::new(dir.path().join("vban_config.json")));
        let player = AudioPlayer::new(
            Arc::clone(&vban),
            "ffmpeg".to_string(),
            "ffprobe".to_string(),
            "yt-dlp".to_string(),
            6980,
            vec![],
        );
        let state = Arc::new(AppState::new(cfg, pool.clone(), vban, player));
        let app = create_application(state);

        let boundary = "----KlangDeckTestBoundary";
        let mut payload = Vec::new();
        payload.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"title\"\r\n\r\nBig Song\r\n\
                 --{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"big.mp3\"\r\nContent-Type: audio/mpeg\r\n\r\n"
            )
            .as_bytes(),
        );
        payload.extend_from_slice(b"ID3");
        payload.extend(std::iter::repeat_n(0x41u8, 2048));
        payload.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

        let res = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/requests/upload")
                    .header(header::HOST, "localhost")
                    .header(header::ORIGIN, "http://localhost")
                    .header(header::COOKIE, format!("session_token={tok}"))
                    .header(
                        header::CONTENT_TYPE,
                        format!("multipart/form-data; boundary={boundary}"),
                    )
                    .body(Body::from(payload))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::PAYLOAD_TOO_LARGE);

        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM music_requests")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 0);
    }

    #[tokio::test]
    async fn media_library_reuses_cached_url_preserves_shared_mp3_and_supports_admin_crud() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = AppConfig::load();
        cfg.static_dir = dir.path().join("static");
        cfg.templates_dir = dir.path().join("templates");
        cfg.upload_dir = dir.path().join("mp3");
        fs::create_dir_all(&cfg.upload_dir).unwrap();

        let pool = connect_in_memory().await.unwrap();
        init_db(&pool).await.unwrap();
        seed_super_admin(&pool, "admin", "hash").await.unwrap();

        let admin_id: i64 = sqlx::query_scalar("SELECT id FROM users WHERE username = 'admin'")
            .fetch_one(&pool)
            .await
            .unwrap();
        let guest_id: i64 = sqlx::query(
            "INSERT INTO users (username, password_hash, role, is_active) VALUES ('guest_lib', '', 'guest', 1)",
        )
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();

        let admin_tok = generate_session_token(&pool, admin_id, "unknown", 30)
            .await
            .unwrap();
        let guest_tok = generate_session_token(&pool, guest_id, "unknown", 30)
            .await
            .unwrap();

        let vban = Arc::new(VbanEngine::new(dir.path().join("vban_config.json")));
        let player = AudioPlayer::new(
            Arc::clone(&vban),
            "ffmpeg".to_string(),
            "ffprobe".to_string(),
            "yt-dlp".to_string(),
            6980,
            vec![],
        );
        let state = Arc::new(AppState::new(cfg, pool.clone(), vban, player));
        let app = create_application(state);

        // Seed a real MP3 file in media_library for a canonical YouTube URL
        let cached_file = dir.path().join("mp3").join("cached_song.mp3");
        fs::write(&cached_file, b"ID3fake-mp3-audio-payload").unwrap();
        let reg = register_or_dedup_media(
            &pool,
            "Cached Hit",
            "Cached Artist",
            &cached_file,
            Some("https://www.youtube.com/watch?v=dQw4w9WgXcQ"),
            212.0,
            Some(-13.5),
            "https://img.example.com/thumb.jpg",
            "download",
        )
        .await
        .unwrap();

        // 1. Guest submitting a variant URL hits Media Library cache immediately without downloading
        let submit_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/requests/submit")
                    .header(header::HOST, "localhost")
                    .header(header::ORIGIN, "http://localhost")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .header(header::COOKIE, format!("session_token={guest_tok}"))
                    .body(Body::from(
                        "title=https%3A%2F%2Fyoutu.be%2FdQw4w9WgXcQ%3Fsi%3Dshare123&dedication=Party",
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(submit_res.status(), StatusCode::OK);
        let submit_body = axum::body::to_bytes(submit_res.into_body(), 4096)
            .await
            .unwrap();
        let submit_json: Value = serde_json::from_slice(&submit_body).unwrap();
        assert_eq!(submit_json["reused_from_library"], true);
        let req_id = submit_json["request_id"].as_i64().unwrap();

        let (stored_title, stored_lib_id): (String, Option<i64>) =
            sqlx::query_as("SELECT title, library_id FROM music_requests WHERE id = ?")
                .bind(req_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(stored_title, "Cached Hit");
        assert_eq!(stored_lib_id, Some(reg.library_id));

        // 2. Rejecting that request must NOT delete the shared library MP3 from disk
        let reject_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/admin/api/requests/{req_id}/reject"))
                    .header(header::HOST, "localhost")
                    .header(header::ORIGIN, "http://localhost")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, format!("session_token={admin_tok}"))
                    .body(Body::from(r#"{"reason":"Not now"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(reject_res.status(), StatusCode::OK);
        assert!(
            cached_file.exists(),
            "shared Media Library MP3 must survive rejecting an individual request"
        );

        // 3. Guest cannot access /admin/api/library
        let guest_lib = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/admin/api/library")
                    .header(header::COOKIE, format!("session_token={guest_tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(guest_lib.status(), StatusCode::FORBIDDEN);

        // 4. Admin lists/searches library and queues with play_next=true
        let list_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/admin/api/library?q=Cached")
                    .header(header::COOKIE, format!("session_token={admin_tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(list_res.status(), StatusCode::OK);
        let list_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(list_res.into_body(), 16384)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(list_json["total"], 1);
        assert_eq!(list_json["items"][0]["title"], "Cached Hit");

        let queue_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/admin/api/library/{}/queue", reg.library_id))
                    .header(header::HOST, "localhost")
                    .header(header::ORIGIN, "http://localhost")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, format!("session_token={admin_tok}"))
                    .body(Body::from(r#"{"play_next":true}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(queue_res.status(), StatusCode::OK);
        let queue_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(queue_res.into_body(), 4096)
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(queue_json["priority"].as_i64().unwrap() >= 1);

        // 5. Deleting library entry while an approved request still points to it keeps the file,
        //    then deleting that request cleans up the unreferenced MP3.
        let del_lib = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri(format!("/admin/api/library/{}", reg.library_id))
                    .header(header::HOST, "localhost")
                    .header(header::ORIGIN, "http://localhost")
                    .header(header::COOKIE, format!("session_token={admin_tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(del_lib.status(), StatusCode::OK);
        assert!(cached_file.exists(), "still referenced by queued request");

        let queued_req_id = queue_json["request_id"].as_i64().unwrap();
        let del_req = app
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri(format!("/admin/api/requests/{queued_req_id}"))
                    .header(header::HOST, "localhost")
                    .header(header::ORIGIN, "http://localhost")
                    .header(header::COOKIE, format!("session_token={admin_tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(del_req.status(), StatusCode::OK);
        assert!(
            !cached_file.exists(),
            "unreferenced MP3 should be deleted once no library or request rows reference it"
        );
    }

    #[tokio::test]
    async fn drag_and_drop_queue_reorder_overrides_order_and_play_next_jumps_top() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = AppConfig::load();
        cfg.static_dir = dir.path().join("static");
        cfg.templates_dir = dir.path().join("templates");

        let pool = connect_in_memory().await.unwrap();
        init_db(&pool).await.unwrap();
        seed_super_admin(&pool, "admin", "hash").await.unwrap();

        let admin_id: i64 = sqlx::query_scalar("SELECT id FROM users WHERE username = 'admin'")
            .fetch_one(&pool)
            .await
            .unwrap();
        let guest_id: i64 = sqlx::query(
            "INSERT INTO users (username, password_hash, role, is_active) VALUES ('guest_ord', '', 'guest', 1)",
        )
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();

        let admin_tok = generate_session_token(&pool, admin_id, "unknown", 30)
            .await
            .unwrap();
        let guest_tok = generate_session_token(&pool, guest_id, "unknown", 30)
            .await
            .unwrap();

        let vban = Arc::new(VbanEngine::new(dir.path().join("vban_config.json")));
        let player = AudioPlayer::new(
            Arc::clone(&vban),
            "ffmpeg".to_string(),
            "ffprobe".to_string(),
            "yt-dlp".to_string(),
            6980,
            vec![],
        );
        let state = Arc::new(AppState::new(cfg, pool.clone(), vban, player));
        let app = create_application(state);

        let mut ids = Vec::new();
        for name in ["Alpha", "Beta", "Gamma"] {
            let id = sqlx::query(
                "INSERT INTO music_requests (user_id, title, artist, status, source_type) VALUES (?, ?, 'Art', 'approved', 'text_request')",
            )
            .bind(guest_id)
            .bind(name)
            .execute(&pool)
            .await
            .unwrap()
            .last_insert_rowid();
            ids.push(id);
        }

        // Guest cannot reorder
        let guest_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/admin/api/requests/reorder")
                    .header(header::HOST, "localhost")
                    .header(header::ORIGIN, "http://localhost")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, format!("session_token={guest_tok}"))
                    .body(Body::from(format!(r#"{{"ids":[{},{},{}]}}"#, ids[2], ids[0], ids[1])))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(guest_res.status(), StatusCode::FORBIDDEN);

        // Admin reorders to [Gamma, Alpha, Beta]
        let reorder_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/admin/api/requests/reorder")
                    .header(header::HOST, "localhost")
                    .header(header::ORIGIN, "http://localhost")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, format!("session_token={admin_tok}"))
                    .body(Body::from(format!(r#"{{"ids":[{},{},{}]}}"#, ids[2], ids[0], ids[1])))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(reorder_res.status(), StatusCode::OK);

        // Guest queue reflects exact custom order [Gamma, Alpha, Beta]
        let q_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/requests/queue")
                    .header(header::COOKIE, format!("session_token={guest_tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let q_json: Vec<Value> = serde_json::from_slice(
            &axum::body::to_bytes(q_res.into_body(), 16384).await.unwrap(),
        )
        .unwrap();
        let titles: Vec<&str> = q_json.iter().map(|i| i["title"].as_str().unwrap()).collect();
        assert_eq!(titles, vec!["Gamma", "Alpha", "Beta"]);

        // Play Next on Beta jumps strictly ahead of Gamma
        let pn_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/admin/api/requests/{}/play-next", ids[1]))
                    .header(header::HOST, "localhost")
                    .header(header::ORIGIN, "http://localhost")
                    .header(header::COOKIE, format!("session_token={admin_tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(pn_res.status(), StatusCode::OK);

        let q2_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/public/now-playing")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let q2_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(q2_res.into_body(), 16384)
                .await
                .unwrap(),
        )
        .unwrap();
        let up_next: Vec<&str> = q2_json["up_next"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["title"].as_str().unwrap())
            .collect();
        assert_eq!(up_next, vec!["Beta", "Gamma", "Alpha"]);

        // DELETE /admin/api/requests/reorder clears custom positions
        let reset_res = app
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/admin/api/requests/reorder")
                    .header(header::HOST, "localhost")
                    .header(header::ORIGIN, "http://localhost")
                    .header(header::COOKIE, format!("session_token={admin_tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(reset_res.status(), StatusCode::OK);
        let pinned_left: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM music_requests WHERE queue_position IS NOT NULL",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(pinned_left, 0);
    }

    #[tokio::test]
    async fn vote_to_skip_counts_distinct_guests_and_advances_at_threshold() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = AppConfig::load();
        cfg.static_dir = dir.path().join("static");
        cfg.templates_dir = dir.path().join("templates");

        let pool = connect_in_memory().await.unwrap();
        init_db(&pool).await.unwrap();
        seed_super_admin(&pool, "admin", "hash").await.unwrap();

        let g1: i64 = sqlx::query(
            "INSERT INTO users (username, password_hash, role, is_active) VALUES ('skip_g1', '', 'guest', 1)",
        )
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();
        let g2: i64 = sqlx::query(
            "INSERT INTO users (username, password_hash, role, is_active) VALUES ('skip_g2', '', 'guest', 1)",
        )
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();

        let tok1 = generate_session_token(&pool, g1, "unknown", 30)
            .await
            .unwrap();
        let tok2 = generate_session_token(&pool, g2, "unknown", 30)
            .await
            .unwrap();

        let vban = Arc::new(VbanEngine::new(dir.path().join("vban_config.json")));
        let player = AudioPlayer::new(
            Arc::clone(&vban),
            "ffmpeg".to_string(),
            "ffprobe".to_string(),
            "yt-dlp".to_string(),
            6980,
            vec![],
        );
        let state = Arc::new(AppState::new(cfg, pool.clone(), vban, player));
        let app = create_application(state);

        let playing_id: i64 = sqlx::query(
            "INSERT INTO music_requests (user_id, title, artist, status, source_type) VALUES (?, 'Skippable Song', 'Band', 'playing', 'text_request')",
        )
        .bind(g1)
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();

        // Disabled by default (skip_vote_threshold = 0) -> 403
        let disabled_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/requests/now-playing/skip-vote")
                    .header(header::HOST, "localhost")
                    .header(header::ORIGIN, "http://localhost")
                    .header(header::COOKIE, format!("session_token={tok1}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(disabled_res.status(), StatusCode::FORBIDDEN);

        // Enable vote-to-skip with threshold = 2
        let mut rules = load_station_rules(&pool).await;
        rules.skip_vote_threshold = 2;
        save_station_rules(&pool, &rules).await.unwrap();

        // Guest 1 casts 1st vote -> 1/2, still playing
        let v1 = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/requests/now-playing/skip-vote")
                    .header(header::HOST, "localhost")
                    .header(header::ORIGIN, "http://localhost")
                    .header(header::COOKIE, format!("session_token={tok1}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(v1.status(), StatusCode::OK);
        let v1_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(v1.into_body(), 4096).await.unwrap(),
        )
        .unwrap();
        assert_eq!(v1_json["voted"], true);
        assert_eq!(v1_json["skip_votes"], 1);
        assert_eq!(v1_json["skipped"], false);

        // Now-playing reflects 1/2 skip votes and user_voted_skip = true for guest 1
        let np = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/requests/now-playing")
                    .header(header::COOKIE, format!("session_token={tok1}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let np_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(np.into_body(), 4096).await.unwrap(),
        )
        .unwrap();
        assert_eq!(np_json["skip_votes"], 1);
        assert_eq!(np_json["skip_threshold"], 2);
        assert_eq!(np_json["user_voted_skip"], true);

        // Guest 2 casts 2nd vote -> reaches 2/2 -> triggers automatic skip!
        let v2 = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/requests/now-playing/skip-vote")
                    .header(header::HOST, "localhost")
                    .header(header::ORIGIN, "http://localhost")
                    .header(header::COOKIE, format!("session_token={tok2}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(v2.status(), StatusCode::OK);
        let v2_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(v2.into_body(), 4096).await.unwrap(),
        )
        .unwrap();
        assert_eq!(v2_json["skipped"], true);

        let new_status: String =
            sqlx::query_scalar("SELECT status FROM music_requests WHERE id = ?")
                .bind(playing_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(new_status, "played");
    }

    #[tokio::test]
    async fn playlist_import_enforces_rbac_and_url_validation() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = AppConfig::load();
        cfg.static_dir = dir.path().join("static");
        cfg.templates_dir = dir.path().join("templates");

        let pool = connect_in_memory().await.unwrap();
        init_db(&pool).await.unwrap();
        seed_super_admin(&pool, "admin", "hash").await.unwrap();

        let admin_id: i64 = sqlx::query_scalar("SELECT id FROM users WHERE username = 'admin'")
            .fetch_one(&pool)
            .await
            .unwrap();
        let guest_id: i64 = sqlx::query(
            "INSERT INTO users (username, password_hash, role, is_active) VALUES ('guest_pl', '', 'guest', 1)",
        )
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();

        let admin_tok = generate_session_token(&pool, admin_id, "unknown", 30)
            .await
            .unwrap();
        let guest_tok = generate_session_token(&pool, guest_id, "unknown", 30)
            .await
            .unwrap();

        let vban = Arc::new(VbanEngine::new(dir.path().join("vban_config.json")));
        let player = AudioPlayer::new(
            Arc::clone(&vban),
            "ffmpeg".to_string(),
            "ffprobe".to_string(),
            "yt-dlp".to_string(),
            6980,
            vec![],
        );
        let state = Arc::new(AppState::new(cfg, pool.clone(), vban, player));
        let app = create_application(state);

        // Guest forbidden
        let g_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/admin/api/playlists/import")
                    .header(header::HOST, "localhost")
                    .header(header::ORIGIN, "http://localhost")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, format!("session_token={guest_tok}"))
                    .body(Body::from(
                        r#"{"url":"https://www.youtube.com/playlist?list=PL123"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(g_res.status(), StatusCode::FORBIDDEN);

        // Disallowed host & CLI flag injection rejected with 400
        for bad in ["https://evil.example/playlist", "--exec calc", "plain search"] {
            let res = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/admin/api/playlists/import")
                        .header(header::HOST, "localhost")
                        .header(header::ORIGIN, "http://localhost")
                        .header(header::CONTENT_TYPE, "application/json")
                        .header(header::COOKIE, format!("session_token={admin_tok}"))
                        .body(Body::from(json!({ "url": bad }).to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::BAD_REQUEST, "expected 400 for {bad}");
        }
    }

    #[tokio::test]
    async fn live_stream_status_and_auth_enforce_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = AppConfig::load();
        cfg.static_dir = dir.path().join("static");
        cfg.templates_dir = dir.path().join("templates");
        cfg.ffmpeg_path = "nonexistent-ffmpeg-bin".to_string();

        let pool = connect_in_memory().await.unwrap();
        init_db(&pool).await.unwrap();

        let guest_id: i64 = sqlx::query(
            "INSERT INTO users (username, password_hash, role, is_active) VALUES ('listener', '', 'guest', 1)",
        )
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();
        let guest_tok = generate_session_token(&pool, guest_id, "unknown", 30)
            .await
            .unwrap();

        let vban = Arc::new(VbanEngine::new(dir.path().join("vban_config.json")));
        let player = AudioPlayer::new(
            Arc::clone(&vban),
            cfg.ffmpeg_path.clone(),
            "ffprobe".to_string(),
            "yt-dlp".to_string(),
            6980,
            vec![],
        );
        let state = Arc::new(AppState::new(cfg, pool, vban, player));
        let app = create_application(state);

        // Unauthenticated requests are rejected with 401
        for uri in ["/api/stream/status", "/api/stream/live.mp3"] {
            let res = app
                .clone()
                .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::UNAUTHORIZED, "expected 401 for {uri}");
        }

        // Authenticated guest can read Listen-Along status
        let status_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/stream/status")
                    .header(header::COOKIE, format!("session_token={guest_tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(status_res.status(), StatusCode::OK);
        let body: Value = serde_json::from_slice(
            &axum::body::to_bytes(status_res.into_body(), 4096)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(body["listeners"], 0);
        assert_eq!(body["max_listeners"], 64);
        assert_eq!(body["encoder_active"], false);
        assert_eq!(body["stream_url"], "/api/stream/live.mp3");

        // Connecting and immediately dropping the stream response body must release the listener slot
        // cleanly even when ffmpeg is unavailable and zero MP3 chunks are broadcast.
        let live_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/stream/live.mp3")
                    .header(header::COOKIE, format!("session_token={guest_tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(live_res.status(), StatusCode::OK);
        drop(live_res);
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let after_drop = app
            .oneshot(
                Request::builder()
                    .uri("/api/stream/status")
                    .header(header::COOKIE, format!("session_token={guest_tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let after_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(after_drop.into_body(), 4096)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(after_json["listeners"], 0);
    }

    #[tokio::test]
    async fn enrich_request_endpoint_enforces_rbac_and_handles_missing_track() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = AppConfig::load();
        cfg.static_dir = dir.path().join("static");
        cfg.templates_dir = dir.path().join("templates");

        let pool = connect_in_memory().await.unwrap();
        init_db(&pool).await.unwrap();
        seed_super_admin(&pool, "admin", "hash").await.unwrap();
        let admin_id: i64 = sqlx::query_scalar("SELECT id FROM users WHERE username = 'admin'")
            .fetch_one(&pool)
            .await
            .unwrap();
        let guest_id: i64 = sqlx::query(
            "INSERT INTO users (username, password_hash, role, is_active) VALUES ('enr_guest', '', 'guest', 1)",
        )
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();

        let admin_tok = generate_session_token(&pool, admin_id, "unknown", 30)
            .await
            .unwrap();
        let guest_tok = generate_session_token(&pool, guest_id, "unknown", 30)
            .await
            .unwrap();

        let vban = Arc::new(VbanEngine::new(dir.path().join("vban_config.json")));
        let player = AudioPlayer::new(
            Arc::clone(&vban),
            "ffmpeg".to_string(),
            "ffprobe".to_string(),
            "yt-dlp".to_string(),
            6980,
            vec![],
        );
        let state = Arc::new(AppState::new(cfg, pool, vban, player));
        let app = create_application(state);

        // Guest forbidden
        let g = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/admin/api/requests/9999/enrich")
                    .header(header::HOST, "localhost")
                    .header(header::ORIGIN, "http://localhost")
                    .header(header::COOKIE, format!("session_token={guest_tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(g.status(), StatusCode::FORBIDDEN);

        // Admin receives 404 for nonexistent track
        let a = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/admin/api/requests/9999/enrich")
                    .header(header::HOST, "localhost")
                    .header(header::ORIGIN, "http://localhost")
                    .header(header::COOKIE, format!("session_token={admin_tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(a.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn json_submit_library_play_next_and_reorder_stale_clear_work() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = AppConfig::load();
        cfg.static_dir = dir.path().join("static");
        cfg.templates_dir = dir.path().join("templates");
        cfg.upload_dir = dir.path().join("mp3");
        std::fs::create_dir_all(&cfg.upload_dir).unwrap();

        let pool = connect_in_memory().await.unwrap();
        init_db(&pool).await.unwrap();
        seed_super_admin(&pool, "admin", "hash").await.unwrap();
        let admin_id: i64 = sqlx::query_scalar("SELECT id FROM users WHERE username = 'admin'")
            .fetch_one(&pool)
            .await
            .unwrap();
        let admin_tok = generate_session_token(&pool, admin_id, "unknown", 30)
            .await
            .unwrap();

        let vban = Arc::new(VbanEngine::new(dir.path().join("vban_config.json")));
        let player = AudioPlayer::new(
            Arc::clone(&vban),
            "ffmpeg".to_string(),
            "ffprobe".to_string(),
            "yt-dlp".to_string(),
            6980,
            vec![],
        );
        let state = Arc::new(AppState::new(cfg.clone(), pool.clone(), vban, player));
        let app = create_application(state);

        // Create a real dummy MP3 file in media_library with request-scoped cover URL
        let mp3_file = cfg.upload_dir.join("cached.mp3");
        std::fs::write(&mp3_file, b"ID3dummy").unwrap();
        let mp3_str = mp3_file.to_string_lossy().into_owned();
        let lib_id: i64 = sqlx::query(
            "INSERT INTO media_library (title, artist, mp3_path, file_sha256, canonical_source_url, file_size_bytes, duration_seconds, thumbnail_url, source_type) \
             VALUES ('Sandstorm', 'Darude', ?, 'deadbeef', 'https://www.youtube.com/watch?v=y6120QOlsfU', 8, 180.0, '/admin/api/requests/777/cover', 'download')",
        )
        .bind(&mp3_str)
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();

        // 1. application/json submit works cleanly and rewrites request-scoped cover URL to the new request ID
        let sub_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/requests/submit")
                    .header(header::HOST, "localhost")
                    .header(header::ORIGIN, "http://localhost")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, format!("session_token={admin_tok}"))
                    .body(Body::from(
                        r#"{"title":"https://www.youtube.com/watch?v=y6120QOlsfU","dedication":"Party!"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(sub_res.status(), StatusCode::OK);
        let sub_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(sub_res.into_body(), 8192).await.unwrap(),
        )
        .unwrap();
        let first_req_id = sub_json["request_id"].as_i64().unwrap();
        let stored_thumb: String =
            sqlx::query_scalar("SELECT thumbnail_url FROM music_requests WHERE id = ?")
                .bind(first_req_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(stored_thumb, format!("/admin/api/requests/{first_req_id}/cover"));

        // 2. Manual reorder clears stale queue_position on omitted approved tracks
        let r1: i64 = sqlx::query(
            "INSERT INTO music_requests (title, artist, status, source_type, queue_position) VALUES ('A', 'X', 'approved', 'upload', 1)",
        )
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();
        let r2: i64 = sqlx::query(
            "INSERT INTO music_requests (title, artist, status, source_type, queue_position) VALUES ('B', 'Y', 'approved', 'upload', 2)",
        )
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();

        let reo = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/admin/api/requests/reorder")
                    .header(header::HOST, "localhost")
                    .header(header::ORIGIN, "http://localhost")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, format!("session_token={admin_tok}"))
                    .body(Body::from(json!({ "ids": [r2] }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(reo.status(), StatusCode::OK);
        let r1_pos: Option<i64> =
            sqlx::query_scalar("SELECT queue_position FROM music_requests WHERE id = ?")
                .bind(r1)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(r1_pos, None, "omitted approved row must have stale queue_position cleared");

        // 3. Queueing a Media Library track with play_next: true places it strictly ahead of manual queue_position
        let qlib = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/admin/api/library/{lib_id}/queue"))
                    .header(header::HOST, "localhost")
                    .header(header::ORIGIN, "http://localhost")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, format!("session_token={admin_tok}"))
                    .body(Body::from(r#"{"play_next":true}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(qlib.status(), StatusCode::OK);
        let qlib_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(qlib.into_body(), 4096).await.unwrap(),
        )
        .unwrap();
        let new_lib_req_id = qlib_json["request_id"].as_i64().unwrap();
        let new_pos: Option<i64> =
            sqlx::query_scalar("SELECT queue_position FROM music_requests WHERE id = ?")
                .bind(new_lib_req_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(new_pos, Some(0), "play_next from Media Library must jump ahead of position 1");
    }

    #[tokio::test]
    async fn artist_cooldown_blocks_same_artist_and_vote_skip_marks_play_history() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = AppConfig::load();
        cfg.static_dir = dir.path().join("static");
        cfg.templates_dir = dir.path().join("templates");

        let pool = connect_in_memory().await.unwrap();
        init_db(&pool).await.unwrap();
        seed_super_admin(&pool, "admin", "hash").await.unwrap();

        let admin_id: i64 = sqlx::query_scalar("SELECT id FROM users WHERE username = 'admin'")
            .fetch_one(&pool)
            .await
            .unwrap();
        let guest_id: i64 = sqlx::query(
            "INSERT INTO users (username, password_hash, role, is_active) VALUES ('cd_guest', '', 'guest', 1)",
        )
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();

        let admin_tok = generate_session_token(&pool, admin_id, "unknown", 30)
            .await
            .unwrap();
        let guest_tok = generate_session_token(&pool, guest_id, "unknown", 30)
            .await
            .unwrap();

        let vban = Arc::new(VbanEngine::new(dir.path().join("vban_config.json")));
        let player = AudioPlayer::new(
            Arc::clone(&vban),
            "ffmpeg".to_string(),
            "ffprobe".to_string(),
            "yt-dlp".to_string(),
            6980,
            vec![],
        );
        let state = Arc::new(AppState::new(cfg, pool.clone(), vban, player));
        let app = create_application(state);

        // Configure 30-minute artist cooldown + 1-vote skip threshold
        let rules_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri("/admin/api/station/rules")
                    .header(header::HOST, "localhost")
                    .header(header::ORIGIN, "http://localhost")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, format!("session_token={admin_tok}"))
                    .body(Body::from(
                        r#"{"artist_cooldown_minutes":30,"duplicate_window_minutes":60,"skip_vote_threshold":1}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(rules_res.status(), StatusCode::OK);

        // Seed a playing track by "Daft Punk" + corresponding play_history entry
        let playing_id: i64 = sqlx::query(
            "INSERT INTO music_requests (user_id, title, artist, status, source_type) VALUES (?, 'Around the World', 'Daft Punk', 'playing', 'text_request')",
        )
        .bind(guest_id)
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();
        record_request_play_history(&pool, playing_id, "queue", None).await;

        // Submitting a different song by "Daft Punk" is blocked with 409 Conflict
        let same_artist = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/requests/submit")
                    .header(header::HOST, "localhost")
                    .header(header::ORIGIN, "http://localhost")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, format!("session_token={guest_tok}"))
                    .body(Body::from(r#"{"title":"Digital Love","artist":"daft punk"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(same_artist.status(), StatusCode::CONFLICT);

        // Vote-skip marks the play_history row as skipped = 1
        let skip_res = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/requests/now-playing/skip-vote")
                    .header(header::HOST, "localhost")
                    .header(header::ORIGIN, "http://localhost")
                    .header(header::COOKIE, format!("session_token={guest_tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(skip_res.status(), StatusCode::OK);

        let skipped: i64 =
            sqlx::query_scalar("SELECT skipped FROM play_history WHERE request_id = ?")
                .bind(playing_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(skipped, 1);
    }
}
