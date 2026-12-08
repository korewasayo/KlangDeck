//! Admin REST endpoints for Station Automation & Auto-DJ:
//! - Named Media Library playlists & track memberships
//! - Auto-DJ day/time-slot rotation schedules
//! - Scheduled Jingles / Station IDs (track & minute cadence + manual test trigger)
//! - Timestamped Play History, Event Recap analytics, and M3U/CSV/JSON setlist export

use axum::{
    extract::{ConnectInfo, Path, Query, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::{delete, get, patch, post},
    Json, Router,
};
use chrono::{Datelike, Local, Timelike, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::FromRow;
use std::net::SocketAddr;
use std::sync::Arc;

use crate::database::automation::{
    is_generic_artist, normalize_days_of_week, normalize_hhmm, resolve_active_auto_dj_source,
};
use crate::database::models::{add_audit_log, load_station_rules};
use crate::security::client_ip::get_client_ip;
use crate::web::app::{peer_ip_from_opt, ApiError, AppState};
use crate::web::routes_admin::csv_escape_cell;

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/admin/api/playlists", get(list_playlists).post(create_playlist))
        .route("/admin/api/playlists/:playlist_id", delete(delete_playlist))
        .route(
            "/admin/api/playlists/:playlist_id/tracks",
            post(add_track_to_playlist),
        )
        .route(
            "/admin/api/playlists/:playlist_id/tracks/:library_id",
            delete(remove_track_from_playlist),
        )
        .route(
            "/admin/api/automation/schedules",
            get(list_auto_dj_schedules).post(create_auto_dj_schedule),
        )
        .route(
            "/admin/api/automation/schedules/:schedule_id",
            patch(update_auto_dj_schedule).delete(delete_auto_dj_schedule),
        )
        .route(
            "/admin/api/automation/jingles",
            get(list_jingle_schedules).post(create_jingle_schedule),
        )
        .route(
            "/admin/api/automation/jingles/:jingle_id",
            patch(update_jingle_schedule).delete(delete_jingle_schedule),
        )
        .route(
            "/admin/api/automation/jingles/:jingle_id/trigger",
            post(trigger_jingle_schedule_now),
        )
        .route("/admin/api/play-history", get(list_play_history))
        .route("/admin/api/play-history/recap", get(get_play_history_recap))
        .route("/admin/api/play-history/export", get(export_play_history))
}

// ============================================================================
// Playlists / Mood Collections
// ============================================================================

#[derive(Serialize, FromRow)]
struct PlaylistSummaryRow {
    id: i64,
    name: String,
    description: String,
    track_count: i64,
    created_at: String,
}

#[derive(Deserialize)]
struct CreatePlaylistPayload {
    name: String,
    #[serde(default)]
    description: String,
}

#[derive(Deserialize)]
struct AddPlaylistTrackPayload {
    library_id: i64,
}

async fn list_playlists(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    state
        .require_permission(&headers, peer_ip_from_opt(connect_info), "view_dashboard")
        .await?;

    let playlists: Vec<PlaylistSummaryRow> = sqlx::query_as(
        "SELECT p.id, p.name, p.description, \
                (SELECT COUNT(*) FROM library_playlist_items pi WHERE pi.playlist_id = p.id) AS track_count, \
                p.created_at \
         FROM library_playlists p \
         ORDER BY p.name COLLATE NOCASE ASC",
    )
    .fetch_all(&state.db)
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;

    let rules = load_station_rules(&state.db).await;
    let active_source =
        resolve_active_auto_dj_source(&state.db, rules.auto_dj_playlist_id, Local::now()).await;

    Ok(Json(json!({
        "playlists": playlists,
        "auto_dj_enabled": rules.auto_dj_enabled,
        "default_playlist_id": rules.auto_dj_playlist_id,
        "active_source": active_source,
    })))
}

async fn create_playlist(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Json(payload): Json<CreatePlaylistPayload>,
) -> Result<Json<Value>, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let user = state
        .require_permission(&headers, peer, "manage_requests")
        .await?;

    let name: String = payload.name.trim().chars().take(64).collect();
    if name.is_empty() {
        return Err(ApiError::bad_request("Playlist name is required"));
    }
    let description: String = payload.description.trim().chars().take(200).collect();

    let res = sqlx::query("INSERT INTO library_playlists (name, description) VALUES (?, ?)")
        .bind(&name)
        .bind(&description)
        .execute(&state.db)
        .await
        .map_err(|e| {
            let msg = e.to_string();
            if msg.contains("UNIQUE") {
                ApiError::conflict("A playlist with that name already exists")
            } else {
                ApiError::internal(msg)
            }
        })?;

    let id = res.last_insert_rowid();
    let ip = get_client_ip(peer, &headers);
    let detail = format!("Created library playlist {id} ('{name}')");
    let _ = add_audit_log(
        &state.db,
        Some(user.id),
        "create_playlist",
        Some(&detail),
        Some(&ip),
        Some("media"),
        Some("POST"),
        Some("/admin/api/playlists"),
        None,
    )
    .await;

    Ok(Json(json!({
        "status": "created",
        "id": id,
        "name": name,
        "description": description,
    })))
}

async fn delete_playlist(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Path(playlist_id): Path<i64>,
) -> Result<Json<Value>, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let user = state
        .require_permission(&headers, peer, "manage_requests")
        .await?;

    let res = sqlx::query("DELETE FROM library_playlists WHERE id = ?")
        .bind(playlist_id)
        .execute(&state.db)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    if res.rows_affected() == 0 {
        return Err(ApiError::not_found("Playlist not found"));
    }

    // Clear default Auto-DJ playlist pointer if it referenced the deleted playlist
    let _ = sqlx::query(
        "UPDATE station_settings SET value = '', updated_at = datetime('now') \
         WHERE key = 'auto_dj_playlist_id' AND value = ?",
    )
    .bind(playlist_id.to_string())
    .execute(&state.db)
    .await;

    let ip = get_client_ip(peer, &headers);
    let detail = format!("Deleted library playlist {playlist_id}");
    let _ = add_audit_log(
        &state.db,
        Some(user.id),
        "delete_playlist",
        Some(&detail),
        Some(&ip),
        Some("media"),
        Some("DELETE"),
        Some("/admin/api/playlists"),
        None,
    )
    .await;

    Ok(Json(json!({ "status": "deleted", "id": playlist_id })))
}

async fn add_track_to_playlist(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Path(playlist_id): Path<i64>,
    Json(payload): Json<AddPlaylistTrackPayload>,
) -> Result<Json<Value>, ApiError> {
    state
        .require_permission(&headers, peer_ip_from_opt(connect_info), "manage_requests")
        .await?;

    let pl_exists: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM library_playlists WHERE id = ?")
            .bind(playlist_id)
            .fetch_one(&state.db)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?;
    if pl_exists == 0 {
        return Err(ApiError::not_found("Playlist not found"));
    }

    let lib_exists: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM media_library WHERE id = ?")
        .bind(payload.library_id)
        .fetch_one(&state.db)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    if lib_exists == 0 {
        return Err(ApiError::not_found("Library track not found"));
    }

    sqlx::query(
        "INSERT OR IGNORE INTO library_playlist_items (playlist_id, library_id) VALUES (?, ?)",
    )
    .bind(playlist_id)
    .bind(payload.library_id)
    .execute(&state.db)
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;

    Ok(Json(json!({
        "status": "added",
        "playlist_id": playlist_id,
        "library_id": payload.library_id,
    })))
}

async fn remove_track_from_playlist(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Path((playlist_id, library_id)): Path<(i64, i64)>,
) -> Result<Json<Value>, ApiError> {
    state
        .require_permission(&headers, peer_ip_from_opt(connect_info), "manage_requests")
        .await?;

    sqlx::query("DELETE FROM library_playlist_items WHERE playlist_id = ? AND library_id = ?")
        .bind(playlist_id)
        .bind(library_id)
        .execute(&state.db)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;

    Ok(Json(json!({
        "status": "removed",
        "playlist_id": playlist_id,
        "library_id": library_id,
    })))
}

// ============================================================================
// Auto-DJ Time-Slot Schedules
// ============================================================================

#[derive(Serialize, FromRow)]
struct AutoDjScheduleItem {
    id: i64,
    name: String,
    playlist_id: i64,
    playlist_name: String,
    days_of_week: String,
    start_time: String,
    end_time: String,
    priority: i64,
    enabled: i64,
    created_at: String,
}

#[derive(Deserialize)]
struct CreateSchedulePayload {
    name: String,
    playlist_id: i64,
    #[serde(default = "default_all_days")]
    days_of_week: String,
    start_time: String,
    end_time: String,
    #[serde(default)]
    priority: i64,
    #[serde(default = "default_true")]
    enabled: bool,
}

#[derive(Deserialize)]
struct UpdateSchedulePayload {
    name: Option<String>,
    playlist_id: Option<i64>,
    days_of_week: Option<String>,
    start_time: Option<String>,
    end_time: Option<String>,
    priority: Option<i64>,
    enabled: Option<bool>,
}

fn default_all_days() -> String {
    "mon,tue,wed,thu,fri,sat,sun".to_string()
}

fn default_true() -> bool {
    true
}

async fn list_auto_dj_schedules(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    state
        .require_permission(&headers, peer_ip_from_opt(connect_info), "view_dashboard")
        .await?;

    let schedules: Vec<AutoDjScheduleItem> = sqlx::query_as(
        "SELECT s.id, s.name, s.playlist_id, p.name AS playlist_name, \
                s.days_of_week, s.start_time, s.end_time, s.priority, s.enabled, s.created_at \
         FROM auto_dj_schedules s \
         INNER JOIN library_playlists p ON p.id = s.playlist_id \
         ORDER BY s.priority DESC, s.id ASC",
    )
    .fetch_all(&state.db)
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;

    let now = Local::now();
    let rules = load_station_rules(&state.db).await;
    let active_source =
        resolve_active_auto_dj_source(&state.db, rules.auto_dj_playlist_id, now).await;

    Ok(Json(json!({
        "schedules": schedules,
        "active_source": active_source,
        "auto_dj_enabled": rules.auto_dj_enabled,
        "server_local_time": format!("{:02}:{:02} ({})", now.hour(), now.minute(), now.weekday()),
    })))
}

async fn create_auto_dj_schedule(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Json(payload): Json<CreateSchedulePayload>,
) -> Result<Json<Value>, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let user = state
        .require_permission(&headers, peer, "manage_requests")
        .await?;

    let name: String = payload.name.trim().chars().take(80).collect();
    if name.is_empty() {
        return Err(ApiError::bad_request("Schedule name is required"));
    }
    let days = normalize_days_of_week(&payload.days_of_week).map_err(ApiError::bad_request)?;
    let start = normalize_hhmm(&payload.start_time).map_err(ApiError::bad_request)?;
    let end = normalize_hhmm(&payload.end_time).map_err(ApiError::bad_request)?;
    let priority = payload.priority.clamp(-100, 100);

    let pl_exists: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM library_playlists WHERE id = ?")
            .bind(payload.playlist_id)
            .fetch_one(&state.db)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?;
    if pl_exists == 0 {
        return Err(ApiError::bad_request("Selected playlist does not exist"));
    }

    let res = sqlx::query(
        "INSERT INTO auto_dj_schedules (name, playlist_id, days_of_week, start_time, end_time, priority, enabled) \
         VALUES (?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&name)
    .bind(payload.playlist_id)
    .bind(&days)
    .bind(&start)
    .bind(&end)
    .bind(priority)
    .bind(if payload.enabled { 1i64 } else { 0i64 })
    .execute(&state.db)
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;

    let id = res.last_insert_rowid();
    let ip = get_client_ip(peer, &headers);
    let detail = format!(
        "Created Auto-DJ schedule {id} ('{name}', {days} {start}-{end}, playlist={})",
        payload.playlist_id
    );
    let _ = add_audit_log(
        &state.db,
        Some(user.id),
        "create_auto_dj_schedule",
        Some(&detail),
        Some(&ip),
        Some("administration"),
        Some("POST"),
        Some("/admin/api/automation/schedules"),
        None,
    )
    .await;

    Ok(Json(json!({
        "status": "created",
        "id": id,
        "name": name,
        "days_of_week": days,
        "start_time": start,
        "end_time": end,
        "priority": priority,
        "enabled": payload.enabled,
    })))
}

async fn update_auto_dj_schedule(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Path(schedule_id): Path<i64>,
    Json(patch): Json<UpdateSchedulePayload>,
) -> Result<Json<Value>, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let user = state
        .require_permission(&headers, peer, "manage_requests")
        .await?;

    #[derive(FromRow)]
    struct ExistingSched {
        name: String,
        playlist_id: i64,
        days_of_week: String,
        start_time: String,
        end_time: String,
        priority: i64,
        enabled: i64,
    }

    let existing: Option<ExistingSched> = sqlx::query_as(
        "SELECT name, playlist_id, days_of_week, start_time, end_time, priority, enabled \
         FROM auto_dj_schedules WHERE id = ?",
    )
    .bind(schedule_id)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;
    let Some(mut cur) = existing else {
        return Err(ApiError::not_found("Auto-DJ schedule not found"));
    };

    if let Some(raw_name) = patch.name {
        let clean: String = raw_name.trim().chars().take(80).collect();
        if clean.is_empty() {
            return Err(ApiError::bad_request("Schedule name cannot be empty"));
        }
        cur.name = clean;
    }
    if let Some(pid) = patch.playlist_id {
        let pl_exists: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM library_playlists WHERE id = ?")
                .bind(pid)
                .fetch_one(&state.db)
                .await
                .map_err(|e| ApiError::internal(e.to_string()))?;
        if pl_exists == 0 {
            return Err(ApiError::bad_request("Selected playlist does not exist"));
        }
        cur.playlist_id = pid;
    }
    if let Some(raw_days) = patch.days_of_week {
        cur.days_of_week = normalize_days_of_week(&raw_days).map_err(ApiError::bad_request)?;
    }
    if let Some(raw_start) = patch.start_time {
        cur.start_time = normalize_hhmm(&raw_start).map_err(ApiError::bad_request)?;
    }
    if let Some(raw_end) = patch.end_time {
        cur.end_time = normalize_hhmm(&raw_end).map_err(ApiError::bad_request)?;
    }
    if let Some(prio) = patch.priority {
        cur.priority = prio.clamp(-100, 100);
    }
    if let Some(en) = patch.enabled {
        cur.enabled = if en { 1 } else { 0 };
    }

    sqlx::query(
        "UPDATE auto_dj_schedules \
         SET name = ?, playlist_id = ?, days_of_week = ?, start_time = ?, end_time = ?, priority = ?, enabled = ? \
         WHERE id = ?",
    )
    .bind(&cur.name)
    .bind(cur.playlist_id)
    .bind(&cur.days_of_week)
    .bind(&cur.start_time)
    .bind(&cur.end_time)
    .bind(cur.priority)
    .bind(cur.enabled)
    .bind(schedule_id)
    .execute(&state.db)
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;

    let ip = get_client_ip(peer, &headers);
    let detail = format!("Updated Auto-DJ schedule {schedule_id} (enabled={})", cur.enabled);
    let _ = add_audit_log(
        &state.db,
        Some(user.id),
        "update_auto_dj_schedule",
        Some(&detail),
        Some(&ip),
        Some("administration"),
        Some("PATCH"),
        Some("/admin/api/automation/schedules"),
        None,
    )
    .await;

    Ok(Json(json!({
        "status": "updated",
        "id": schedule_id,
        "enabled": cur.enabled != 0,
    })))
}

async fn delete_auto_dj_schedule(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Path(schedule_id): Path<i64>,
) -> Result<Json<Value>, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let user = state
        .require_permission(&headers, peer, "manage_requests")
        .await?;

    let res = sqlx::query("DELETE FROM auto_dj_schedules WHERE id = ?")
        .bind(schedule_id)
        .execute(&state.db)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    if res.rows_affected() == 0 {
        return Err(ApiError::not_found("Auto-DJ schedule not found"));
    }

    let ip = get_client_ip(peer, &headers);
    let detail = format!("Deleted Auto-DJ schedule {schedule_id}");
    let _ = add_audit_log(
        &state.db,
        Some(user.id),
        "delete_auto_dj_schedule",
        Some(&detail),
        Some(&ip),
        Some("administration"),
        Some("DELETE"),
        Some("/admin/api/automation/schedules"),
        None,
    )
    .await;

    Ok(Json(json!({ "status": "deleted", "id": schedule_id })))
}

// ============================================================================
// Scheduled Jingles / Station IDs
// ============================================================================

#[derive(Serialize, FromRow)]
struct JingleScheduleItem {
    id: i64,
    name: String,
    clip_id: i64,
    clip_name: String,
    clip_emoji: String,
    clip_duration_seconds: f64,
    every_n_tracks: i64,
    every_n_minutes: i64,
    gain: f64,
    enabled: i64,
    last_triggered_at: Option<String>,
    tracks_since_trigger: i64,
    created_at: String,
}

#[derive(Deserialize)]
struct CreateJingleSchedulePayload {
    name: String,
    clip_id: i64,
    #[serde(default)]
    every_n_tracks: i64,
    #[serde(default)]
    every_n_minutes: i64,
    #[serde(default = "default_gain")]
    gain: f64,
    #[serde(default = "default_true")]
    enabled: bool,
}

#[derive(Deserialize)]
struct UpdateJingleSchedulePayload {
    name: Option<String>,
    clip_id: Option<i64>,
    every_n_tracks: Option<i64>,
    every_n_minutes: Option<i64>,
    gain: Option<f64>,
    enabled: Option<bool>,
}

fn default_gain() -> f64 {
    1.0
}

async fn list_jingle_schedules(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
) -> Result<Json<Vec<JingleScheduleItem>>, ApiError> {
    state
        .require_permission(&headers, peer_ip_from_opt(connect_info), "view_dashboard")
        .await?;

    let rows: Vec<JingleScheduleItem> = sqlx::query_as(
        "SELECT j.id, j.name, j.clip_id, c.name AS clip_name, c.emoji AS clip_emoji, \
                c.duration_seconds AS clip_duration_seconds, \
                j.every_n_tracks, j.every_n_minutes, j.gain, j.enabled, \
                j.last_triggered_at, j.tracks_since_trigger, j.created_at \
         FROM jingle_schedules j \
         INNER JOIN soundboard_clips c ON c.id = j.clip_id \
         ORDER BY j.id ASC",
    )
    .fetch_all(&state.db)
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;

    Ok(Json(rows))
}

async fn create_jingle_schedule(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Json(payload): Json<CreateJingleSchedulePayload>,
) -> Result<Json<Value>, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let user = state
        .require_permission(&headers, peer, "manage_requests")
        .await?;

    let name: String = payload.name.trim().chars().take(80).collect();
    if name.is_empty() {
        return Err(ApiError::bad_request("Jingle schedule name is required"));
    }
    let every_n_tracks = payload.every_n_tracks.clamp(0, 500);
    let every_n_minutes = payload.every_n_minutes.clamp(0, 1440);
    if every_n_tracks == 0 && every_n_minutes == 0 {
        return Err(ApiError::bad_request(
            "Configure either every_n_tracks (> 0) or every_n_minutes (> 0)",
        ));
    }
    let gain = if payload.gain.is_finite() {
        payload.gain.clamp(0.1, 2.0)
    } else {
        1.0
    };

    let clip_exists: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM soundboard_clips WHERE id = ?")
        .bind(payload.clip_id)
        .fetch_one(&state.db)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    if clip_exists == 0 {
        return Err(ApiError::bad_request("Selected soundboard clip does not exist"));
    }

    let res = sqlx::query(
        "INSERT INTO jingle_schedules (name, clip_id, every_n_tracks, every_n_minutes, gain, enabled) \
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(&name)
    .bind(payload.clip_id)
    .bind(every_n_tracks)
    .bind(every_n_minutes)
    .bind(gain)
    .bind(if payload.enabled { 1i64 } else { 0i64 })
    .execute(&state.db)
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;

    let id = res.last_insert_rowid();
    let ip = get_client_ip(peer, &headers);
    let detail = format!(
        "Created jingle schedule {id} ('{name}', clip={}, tracks={every_n_tracks}, mins={every_n_minutes})",
        payload.clip_id
    );
    let _ = add_audit_log(
        &state.db,
        Some(user.id),
        "create_jingle_schedule",
        Some(&detail),
        Some(&ip),
        Some("media"),
        Some("POST"),
        Some("/admin/api/automation/jingles"),
        None,
    )
    .await;

    Ok(Json(json!({
        "status": "created",
        "id": id,
        "name": name,
        "every_n_tracks": every_n_tracks,
        "every_n_minutes": every_n_minutes,
        "gain": gain,
        "enabled": payload.enabled,
    })))
}

async fn update_jingle_schedule(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Path(jingle_id): Path<i64>,
    Json(patch): Json<UpdateJingleSchedulePayload>,
) -> Result<Json<Value>, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let user = state
        .require_permission(&headers, peer, "manage_requests")
        .await?;

    #[derive(FromRow)]
    struct ExistingJingle {
        name: String,
        clip_id: i64,
        every_n_tracks: i64,
        every_n_minutes: i64,
        gain: f64,
        enabled: i64,
    }

    let existing: Option<ExistingJingle> = sqlx::query_as(
        "SELECT name, clip_id, every_n_tracks, every_n_minutes, gain, enabled \
         FROM jingle_schedules WHERE id = ?",
    )
    .bind(jingle_id)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;
    let Some(mut cur) = existing else {
        return Err(ApiError::not_found("Jingle schedule not found"));
    };

    if let Some(raw_name) = patch.name {
        let clean: String = raw_name.trim().chars().take(80).collect();
        if clean.is_empty() {
            return Err(ApiError::bad_request("Jingle schedule name cannot be empty"));
        }
        cur.name = clean;
    }
    if let Some(cid) = patch.clip_id {
        let clip_exists: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM soundboard_clips WHERE id = ?")
                .bind(cid)
                .fetch_one(&state.db)
                .await
                .map_err(|e| ApiError::internal(e.to_string()))?;
        if clip_exists == 0 {
            return Err(ApiError::bad_request("Selected soundboard clip does not exist"));
        }
        cur.clip_id = cid;
    }
    if let Some(n) = patch.every_n_tracks {
        cur.every_n_tracks = n.clamp(0, 500);
    }
    if let Some(m) = patch.every_n_minutes {
        cur.every_n_minutes = m.clamp(0, 1440);
    }
    if cur.every_n_tracks == 0 && cur.every_n_minutes == 0 {
        return Err(ApiError::bad_request(
            "Configure either every_n_tracks (> 0) or every_n_minutes (> 0)",
        ));
    }
    if let Some(g) = patch.gain.filter(|g| g.is_finite()) {
        cur.gain = g.clamp(0.1, 2.0);
    }
    if let Some(en) = patch.enabled {
        cur.enabled = if en { 1 } else { 0 };
    }

    sqlx::query(
        "UPDATE jingle_schedules \
         SET name = ?, clip_id = ?, every_n_tracks = ?, every_n_minutes = ?, gain = ?, enabled = ? \
         WHERE id = ?",
    )
    .bind(&cur.name)
    .bind(cur.clip_id)
    .bind(cur.every_n_tracks)
    .bind(cur.every_n_minutes)
    .bind(cur.gain)
    .bind(cur.enabled)
    .bind(jingle_id)
    .execute(&state.db)
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;

    let ip = get_client_ip(peer, &headers);
    let detail = format!("Updated jingle schedule {jingle_id} (enabled={})", cur.enabled);
    let _ = add_audit_log(
        &state.db,
        Some(user.id),
        "update_jingle_schedule",
        Some(&detail),
        Some(&ip),
        Some("media"),
        Some("PATCH"),
        Some("/admin/api/automation/jingles"),
        None,
    )
    .await;

    Ok(Json(json!({
        "status": "updated",
        "id": jingle_id,
        "enabled": cur.enabled != 0,
    })))
}

async fn delete_jingle_schedule(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Path(jingle_id): Path<i64>,
) -> Result<Json<Value>, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let user = state
        .require_permission(&headers, peer, "manage_requests")
        .await?;

    let res = sqlx::query("DELETE FROM jingle_schedules WHERE id = ?")
        .bind(jingle_id)
        .execute(&state.db)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    if res.rows_affected() == 0 {
        return Err(ApiError::not_found("Jingle schedule not found"));
    }

    let ip = get_client_ip(peer, &headers);
    let detail = format!("Deleted jingle schedule {jingle_id}");
    let _ = add_audit_log(
        &state.db,
        Some(user.id),
        "delete_jingle_schedule",
        Some(&detail),
        Some(&ip),
        Some("media"),
        Some("DELETE"),
        Some("/admin/api/automation/jingles"),
        None,
    )
    .await;

    Ok(Json(json!({ "status": "deleted", "id": jingle_id })))
}

async fn trigger_jingle_schedule_now(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Path(jingle_id): Path<i64>,
) -> Result<Json<Value>, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let user = state
        .require_permission(&headers, peer, "manage_requests")
        .await?;

    let row: Option<(String, String, f64)> = sqlx::query_as(
        "SELECT j.name, c.file_path, j.gain \
         FROM jingle_schedules j \
         INNER JOIN soundboard_clips c ON c.id = j.clip_id \
         WHERE j.id = ?",
    )
    .bind(jingle_id)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;

    let Some((name, file_path, gain_f64)) = row else {
        return Err(ApiError::not_found("Jingle schedule not found"));
    };

    let gain = if gain_f64.is_finite() {
        (gain_f64 as f32).clamp(0.0, 2.0)
    } else {
        1.0
    };
    let player = state.player.clone();
    let path_buf = std::path::PathBuf::from(&file_path);
    let samples = tokio::task::spawn_blocking(move || player.trigger_jingle_file(&path_buf, gain))
        .await
        .map_err(|e| ApiError::internal(format!("Jingle playback task panicked: {e}")))?
        .map_err(ApiError::bad_request)?;

    let _ = sqlx::query(
        "UPDATE jingle_schedules \
         SET tracks_since_trigger = 0, last_triggered_at = datetime('now') \
         WHERE id = ?",
    )
    .bind(jingle_id)
    .execute(&state.db)
    .await;

    let ip = get_client_ip(peer, &headers);
    let detail = format!("Manually triggered jingle schedule {jingle_id} ('{name}')");
    let _ = add_audit_log(
        &state.db,
        Some(user.id),
        "trigger_jingle_schedule",
        Some(&detail),
        Some(&ip),
        Some("media"),
        Some("POST"),
        Some("/admin/api/automation/jingles/trigger"),
        None,
    )
    .await;

    Ok(Json(json!({
        "status": "triggered",
        "id": jingle_id,
        "name": name,
        "samples": samples,
    })))
}

// ============================================================================
// Play History, Event Recap & Setlist Export (M3U / CSV / JSON)
// ============================================================================

#[derive(Deserialize, Default)]
struct PlayHistoryQuery {
    hours: Option<i64>,
    q: Option<String>,
    limit: Option<i64>,
    offset: Option<i64>,
}

#[derive(Deserialize, Default)]
struct RecapQuery {
    hours: Option<i64>,
}

#[derive(Deserialize, Default)]
struct ExportQuery {
    hours: Option<i64>,
    format: Option<String>,
}

#[derive(Debug, Clone, Serialize, FromRow)]
struct PlayHistoryItem {
    id: i64,
    request_id: Option<i64>,
    library_id: Option<i64>,
    title: String,
    artist: String,
    source_type: String,
    requested_by: Option<String>,
    duration_seconds: f64,
    play_origin: String,
    playlist_name: Option<String>,
    skipped: i64,
    played_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    canonical_source_url: Option<String>,
}

#[derive(Serialize)]
struct RankedCount {
    label: String,
    secondary: Option<String>,
    count: i64,
}

#[derive(Serialize)]
struct EventRecapResponse {
    hours: i64,
    total_plays: i64,
    unique_tracks: i64,
    unique_artists: i64,
    total_duration_seconds: f64,
    guest_plays: i64,
    auto_dj_plays: i64,
    skipped_count: i64,
    top_tracks: Vec<RankedCount>,
    top_artists: Vec<RankedCount>,
    top_requesters: Vec<RankedCount>,
    most_skipped: Vec<RankedCount>,
}

async fn fetch_history_rows(
    pool: &sqlx::SqlitePool,
    hours: i64,
    q: Option<&str>,
    limit: i64,
    offset: i64,
) -> Result<(i64, Vec<PlayHistoryItem>), sqlx::Error> {
    let time_clause = if hours > 0 {
        Some(format!("-{hours} hours"))
    } else {
        None
    };
    let pattern = q
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| format!("%{}%", s.to_lowercase()));

    let total: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM play_history h \
         WHERE (?1 IS NULL OR datetime(h.played_at) >= datetime('now', ?1)) \
           AND (?2 IS NULL \
                OR LOWER(h.title) LIKE ?2 \
                OR LOWER(h.artist) LIKE ?2 \
                OR LOWER(COALESCE(h.requested_by, '')) LIKE ?2 \
                OR LOWER(COALESCE(h.playlist_name, '')) LIKE ?2)",
    )
    .bind(time_clause.as_deref())
    .bind(pattern.as_deref())
    .fetch_one(pool)
    .await?;

    let rows: Vec<PlayHistoryItem> = sqlx::query_as(
        "SELECT h.id, h.request_id, h.library_id, h.title, h.artist, h.source_type, \
                h.requested_by, h.duration_seconds, h.play_origin, h.playlist_name, \
                h.skipped, h.played_at, l.canonical_source_url \
         FROM play_history h \
         LEFT JOIN media_library l ON l.id = h.library_id \
         WHERE (?1 IS NULL OR datetime(h.played_at) >= datetime('now', ?1)) \
           AND (?2 IS NULL \
                OR LOWER(h.title) LIKE ?2 \
                OR LOWER(h.artist) LIKE ?2 \
                OR LOWER(COALESCE(h.requested_by, '')) LIKE ?2 \
                OR LOWER(COALESCE(h.playlist_name, '')) LIKE ?2) \
         ORDER BY h.played_at DESC, h.id DESC \
         LIMIT ?3 OFFSET ?4",
    )
    .bind(time_clause.as_deref())
    .bind(pattern.as_deref())
    .bind(limit)
    .bind(offset)
    .fetch_all(pool)
    .await?;

    Ok((total, rows))
}

async fn compute_event_recap(
    pool: &sqlx::SqlitePool,
    hours: i64,
) -> Result<EventRecapResponse, sqlx::Error> {
    let (_total, rows) = fetch_history_rows(pool, hours, None, 10_000, 0).await?;

    let mut track_counts: std::collections::HashMap<String, (String, String, i64)> =
        std::collections::HashMap::new();
    let mut artist_counts: std::collections::HashMap<String, (String, i64)> =
        std::collections::HashMap::new();
    let mut requester_counts: std::collections::HashMap<String, (String, i64)> =
        std::collections::HashMap::new();
    let mut skipped_counts: std::collections::HashMap<String, (String, String, i64)> =
        std::collections::HashMap::new();

    let mut total_duration = 0.0f64;
    let mut auto_dj_plays = 0i64;
    let mut guest_plays = 0i64;
    let mut skipped_count = 0i64;

    for r in &rows {
        if r.duration_seconds.is_finite() && r.duration_seconds > 0.0 {
            total_duration += r.duration_seconds;
        }
        if r.play_origin == "auto_dj" {
            auto_dj_plays += 1;
        } else {
            guest_plays += 1;
        }
        if r.skipped != 0 {
            skipped_count += 1;
            let key = format!(
                "{}|{}",
                r.title.trim().to_ascii_lowercase(),
                r.artist.trim().to_ascii_lowercase()
            );
            let entry = skipped_counts
                .entry(key)
                .or_insert_with(|| (r.title.clone(), r.artist.clone(), 0));
            entry.2 += 1;
        }

        let tkey = format!(
            "{}|{}",
            r.title.trim().to_ascii_lowercase(),
            r.artist.trim().to_ascii_lowercase()
        );
        let tentry = track_counts
            .entry(tkey)
            .or_insert_with(|| (r.title.clone(), r.artist.clone(), 0));
        tentry.2 += 1;

        if !is_generic_artist(&r.artist) {
            let akey = r.artist.trim().to_ascii_lowercase();
            let aentry = artist_counts
                .entry(akey)
                .or_insert_with(|| (r.artist.trim().to_string(), 0));
            aentry.1 += 1;
        }

        if let Some(req_by) = r.requested_by.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            let ukey = req_by.to_ascii_lowercase();
            let uentry = requester_counts
                .entry(ukey)
                .or_insert_with(|| (req_by.to_string(), 0));
            uentry.1 += 1;
        }
    }

    let mut top_tracks: Vec<RankedCount> = track_counts
        .into_values()
        .map(|(title, artist, count)| RankedCount {
            label: title,
            secondary: if artist.is_empty() { None } else { Some(artist) },
            count,
        })
        .collect();
    top_tracks.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.label.cmp(&b.label)));
    top_tracks.truncate(10);

    let mut top_artists: Vec<RankedCount> = artist_counts
        .into_values()
        .map(|(artist, count)| RankedCount {
            label: artist,
            secondary: None,
            count,
        })
        .collect();
    top_artists.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.label.cmp(&b.label)));
    top_artists.truncate(10);

    let mut top_requesters: Vec<RankedCount> = requester_counts
        .into_values()
        .map(|(user, count)| RankedCount {
            label: user,
            secondary: None,
            count,
        })
        .collect();
    top_requesters.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.label.cmp(&b.label)));
    top_requesters.truncate(10);

    let mut most_skipped: Vec<RankedCount> = skipped_counts
        .into_values()
        .map(|(title, artist, count)| RankedCount {
            label: title,
            secondary: if artist.is_empty() { None } else { Some(artist) },
            count,
        })
        .collect();
    most_skipped.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.label.cmp(&b.label)));
    most_skipped.truncate(10);

    let unique_tracks = rows
        .iter()
        .map(|r| {
            format!(
                "{}|{}",
                r.title.trim().to_ascii_lowercase(),
                r.artist.trim().to_ascii_lowercase()
            )
        })
        .collect::<std::collections::HashSet<_>>()
        .len() as i64;
    let unique_artists = rows
        .iter()
        .filter(|r| !is_generic_artist(&r.artist))
        .map(|r| r.artist.trim().to_ascii_lowercase())
        .collect::<std::collections::HashSet<_>>()
        .len() as i64;

    Ok(EventRecapResponse {
        hours,
        total_plays: rows.len() as i64,
        unique_tracks,
        unique_artists,
        total_duration_seconds: total_duration,
        guest_plays,
        auto_dj_plays,
        skipped_count,
        top_tracks,
        top_artists,
        top_requesters,
        most_skipped,
    })
}

async fn list_play_history(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Query(query): Query<PlayHistoryQuery>,
) -> Result<Response, ApiError> {
    state
        .require_permission(&headers, peer_ip_from_opt(connect_info), "view_dashboard")
        .await?;

    let hours = query.hours.unwrap_or(0).clamp(0, 8760);
    let limit = query.limit.unwrap_or(100).clamp(1, 500);
    let offset = query.offset.unwrap_or(0).max(0);

    let (total, rows) =
        fetch_history_rows(&state.db, hours, query.q.as_deref(), limit, offset)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?;

    let mut resp = Json(rows).into_response();
    if let Ok(val) = HeaderValue::from_str(&total.to_string()) {
        resp.headers_mut()
            .insert(header::HeaderName::from_static("x-total-count"), val);
    }
    Ok(resp)
}

async fn get_play_history_recap(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Query(query): Query<RecapQuery>,
) -> Result<Json<EventRecapResponse>, ApiError> {
    state
        .require_permission(&headers, peer_ip_from_opt(connect_info), "view_dashboard")
        .await?;

    let hours = query.hours.unwrap_or(24).clamp(0, 8760);
    let recap = compute_event_recap(&state.db, hours)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(Json(recap))
}

fn sanitize_m3u_line(raw: &str) -> String {
    raw.chars()
        .filter(|c| !matches!(c, '\r' | '\n' | '\0'))
        .collect::<String>()
        .trim()
        .to_string()
}

fn sanitize_m3u_filename(artist: &str, title: &str) -> String {
    let combined = if artist.trim().is_empty() {
        title.trim().to_string()
    } else {
        format!("{} - {}", artist.trim(), title.trim())
    };
    let clean: String = combined
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || matches!(c, ' ' | '-' | '_' | '(' | ')' | '.') {
                c
            } else {
                '_'
            }
        })
        .take(120)
        .collect();
    let trimmed = clean.trim_matches(|c| c == ' ' || c == '.');
    if trimmed.is_empty() {
        "track.mp3".to_string()
    } else {
        format!("{trimmed}.mp3")
    }
}

async fn export_play_history(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Query(query): Query<ExportQuery>,
) -> Result<Response, ApiError> {
    state
        .require_permission(&headers, peer_ip_from_opt(connect_info), "view_dashboard")
        .await?;

    let hours = query.hours.unwrap_or(24).clamp(0, 8760);
    let fmt = query
        .format
        .as_deref()
        .unwrap_or("csv")
        .trim()
        .to_ascii_lowercase();

    let (_total, mut rows) = fetch_history_rows(&state.db, hours, None, 5_000, 0)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;

    match fmt.as_str() {
        "csv" => {
            let mut out = String::from(
                "id,played_at,title,artist,duration_seconds,play_origin,playlist_name,requested_by,source_type,skipped\r\n",
            );
            for r in &rows {
                out.push_str(&format!(
                    "{},{},{},{},{:.1},{},{},{},{},{}\r\n",
                    r.id,
                    csv_escape_cell(&r.played_at),
                    csv_escape_cell(&r.title),
                    csv_escape_cell(&r.artist),
                    r.duration_seconds,
                    csv_escape_cell(&r.play_origin),
                    csv_escape_cell(r.playlist_name.as_deref().unwrap_or("")),
                    csv_escape_cell(r.requested_by.as_deref().unwrap_or("")),
                    csv_escape_cell(&r.source_type),
                    if r.skipped != 0 { "yes" } else { "no" },
                ));
            }
            let mut resp = (StatusCode::OK, out).into_response();
            resp.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/csv; charset=utf-8"),
            );
            resp.headers_mut().insert(
                header::CONTENT_DISPOSITION,
                HeaderValue::from_static("attachment; filename=\"klangdeck-setlist.csv\""),
            );
            Ok(resp)
        }
        "json" => {
            let recap = compute_event_recap(&state.db, hours)
                .await
                .map_err(|e| ApiError::internal(e.to_string()))?;
            let payload = serde_json::to_string_pretty(&json!({
                "exported_at": Utc::now().to_rfc3339(),
                "hours": hours,
                "recap": recap,
                "tracks": rows,
            }))
            .map_err(|e| ApiError::internal(e.to_string()))?;
            let mut resp = (StatusCode::OK, payload).into_response();
            resp.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json; charset=utf-8"),
            );
            resp.headers_mut().insert(
                header::CONTENT_DISPOSITION,
                HeaderValue::from_static("attachment; filename=\"klangdeck-setlist.json\""),
            );
            Ok(resp)
        }
        "m3u" => {
            // Chronological order (oldest -> newest) matches natural setlist playback order
            rows.reverse();
            let mut out = String::from("#EXTM3U\n#PLAYLIST:KlangDeck Setlist\n");
            for r in &rows {
                let secs = r.duration_seconds.round().max(-1.0) as i64;
                let artist_clean = sanitize_m3u_line(&r.artist);
                let title_clean = sanitize_m3u_line(&r.title);
                let display = if artist_clean.is_empty() {
                    title_clean.clone()
                } else {
                    format!("{artist_clean} - {title_clean}")
                };
                out.push_str(&format!("#EXTINF:{secs},{display}\n"));
                let location = r
                    .canonical_source_url
                    .as_deref()
                    .map(sanitize_m3u_line)
                    .filter(|s| s.starts_with("http://") || s.starts_with("https://"))
                    .unwrap_or_else(|| sanitize_m3u_filename(&artist_clean, &title_clean));
                out.push_str(&location);
                out.push('\n');
            }
            let mut resp = (StatusCode::OK, out).into_response();
            resp.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("audio/x-mpegurl; charset=utf-8"),
            );
            resp.headers_mut().insert(
                header::CONTENT_DISPOSITION,
                HeaderValue::from_static("attachment; filename=\"klangdeck-setlist.m3u\""),
            );
            Ok(resp)
        }
        _ => Err(ApiError::bad_request(
            "Invalid export format; expected 'csv', 'json', or 'm3u'",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::player::AudioPlayer;
    use crate::config::AppConfig;
    use crate::database::automation::{record_play_history, PlayHistoryInsert};
    use crate::database::db::connect_in_memory;
    use crate::database::models::{init_db, seed_super_admin};
    use crate::security::tokens::generate_session_token;
    use crate::vban_engine::VbanEngine;
    use crate::web::app::create_application;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    async fn setup_automation_app() -> (Router, sqlx::SqlitePool, String, String, tempfile::TempDir) {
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
            "INSERT INTO users (username, password_hash, role, is_active) VALUES ('auto_guest', '', 'guest', 1)",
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
        (create_application(state), pool, admin_tok, guest_tok, dir)
    }

    #[tokio::test]
    async fn playlists_schedules_jingles_and_recap_exports_work_with_rbac() {
        let (app, pool, admin_tok, guest_tok, _dir) = setup_automation_app().await;

        // 1. Guest is forbidden across automation endpoints
        for uri in [
            "/admin/api/playlists",
            "/admin/api/automation/schedules",
            "/admin/api/automation/jingles",
            "/admin/api/play-history",
            "/admin/api/play-history/recap",
            "/admin/api/play-history/export?format=m3u",
        ] {
            let res = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri(uri)
                        .header(header::COOKIE, format!("session_token={guest_tok}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::FORBIDDEN, "expected 403 for {uri}");
        }

        // 2. Create playlist, verify duplicate 409, assign a library track, filter /admin/api/library
        let pl_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/admin/api/playlists")
                    .header(header::HOST, "localhost")
                    .header(header::ORIGIN, "http://localhost")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, format!("session_token={admin_tok}"))
                    .body(Body::from(r#"{"name":"Peak Hour","description":"High energy"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(pl_res.status(), StatusCode::OK);
        let pl_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(pl_res.into_body(), 4096).await.unwrap(),
        )
        .unwrap();
        let pl_id = pl_json["id"].as_i64().unwrap();

        let dup_pl = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/admin/api/playlists")
                    .header(header::HOST, "localhost")
                    .header(header::ORIGIN, "http://localhost")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, format!("session_token={admin_tok}"))
                    .body(Body::from(r#"{"name":"Peak Hour"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(dup_pl.status(), StatusCode::CONFLICT);

        let lib_id: i64 = sqlx::query(
            "INSERT INTO media_library (title, artist, mp3_path, canonical_source_url, duration_seconds, source_type) \
             VALUES ('One More Time', 'Daft Punk', '/tmp/omt.mp3', 'https://www.youtube.com/watch?v=FGBhQbmPwH8', 320.0, 'download')",
        )
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();

        let add_tr = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/admin/api/playlists/{pl_id}/tracks"))
                    .header(header::HOST, "localhost")
                    .header(header::ORIGIN, "http://localhost")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, format!("session_token={admin_tok}"))
                    .body(Body::from(json!({"library_id": lib_id}).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(add_tr.status(), StatusCode::OK);

        let lib_filtered = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/admin/api/library?playlist_id={pl_id}"))
                    .header(header::COOKIE, format!("session_token={admin_tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(lib_filtered.status(), StatusCode::OK);
        let lib_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(lib_filtered.into_body(), 8192).await.unwrap(),
        )
        .unwrap();
        assert_eq!(lib_json["items"].as_array().unwrap().len(), 1);
        assert_eq!(lib_json["items"][0]["playlist_ids"], json!([pl_id]));

        // 3. Auto-DJ schedule validation & CRUD
        let bad_sched = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/admin/api/automation/schedules")
                    .header(header::HOST, "localhost")
                    .header(header::ORIGIN, "http://localhost")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, format!("session_token={admin_tok}"))
                    .body(Body::from(
                        json!({"name":"Bad","playlist_id":pl_id,"days_of_week":"mon","start_time":"25:99","end_time":"02:00"}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_sched.status(), StatusCode::BAD_REQUEST);

        let ok_sched = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/admin/api/automation/schedules")
                    .header(header::HOST, "localhost")
                    .header(header::ORIGIN, "http://localhost")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, format!("session_token={admin_tok}"))
                    .body(Body::from(
                        json!({"name":"Friday Night","playlist_id":pl_id,"days_of_week":"FRI, sat","start_time":"22:00","end_time":"02:00","priority":10}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok_sched.status(), StatusCode::OK);
        let sched_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(ok_sched.into_body(), 4096).await.unwrap(),
        )
        .unwrap();
        assert_eq!(sched_json["days_of_week"], "fri,sat");

        // 4. Jingle schedule validation (0/0 rejected, valid accepted)
        let clip_id: i64 = sqlx::query(
            "INSERT INTO soundboard_clips (name, emoji, file_path, duration_seconds, gain) VALUES ('Station ID', '📻', '/tmp/sid.mp3', 3.5, 1.0)",
        )
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();

        let bad_jingle = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/admin/api/automation/jingles")
                    .header(header::HOST, "localhost")
                    .header(header::ORIGIN, "http://localhost")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, format!("session_token={admin_tok}"))
                    .body(Body::from(
                        json!({"name":"Zero","clip_id":clip_id,"every_n_tracks":0,"every_n_minutes":0}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_jingle.status(), StatusCode::BAD_REQUEST);

        let ok_jingle = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/admin/api/automation/jingles")
                    .header(header::HOST, "localhost")
                    .header(header::ORIGIN, "http://localhost")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, format!("session_token={admin_tok}"))
                    .body(Body::from(
                        json!({"name":"Every 5 Songs","clip_id":clip_id,"every_n_tracks":5,"gain":1.1}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok_jingle.status(), StatusCode::OK);

        // 5. Play history recap & CSV / M3U / JSON exports
        record_play_history(
            &pool,
            PlayHistoryInsert {
                request_id: None,
                library_id: Some(lib_id),
                title: "One More Time",
                artist: "Daft Punk",
                source_type: "text_request",
                requested_by: Some("alice"),
                duration_seconds: 320.0,
                play_origin: "queue",
                playlist_name: None,
            },
        )
        .await
        .unwrap();
        let h2 = record_play_history(
            &pool,
            PlayHistoryInsert {
                request_id: None,
                library_id: None,
                title: "=CMD|evil",
                artist: "Bad Actor",
                source_type: "auto_dj",
                requested_by: None,
                duration_seconds: 180.0,
                play_origin: "auto_dj",
                playlist_name: Some("Peak Hour"),
            },
        )
        .await
        .unwrap();
        sqlx::query("UPDATE play_history SET skipped = 1 WHERE id = ?")
            .bind(h2)
            .execute(&pool)
            .await
            .unwrap();

        let recap_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/admin/api/play-history/recap?hours=24")
                    .header(header::COOKIE, format!("session_token={admin_tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(recap_res.status(), StatusCode::OK);
        let recap: Value = serde_json::from_slice(
            &axum::body::to_bytes(recap_res.into_body(), 8192).await.unwrap(),
        )
        .unwrap();
        assert_eq!(recap["total_plays"], 2);
        assert_eq!(recap["guest_plays"], 1);
        assert_eq!(recap["auto_dj_plays"], 1);
        assert_eq!(recap["skipped_count"], 1);
        assert_eq!(recap["top_requesters"][0]["label"], "alice");

        let csv_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/admin/api/play-history/export?format=csv&hours=24")
                    .header(header::COOKIE, format!("session_token={admin_tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(csv_res.status(), StatusCode::OK);
        let csv_text = String::from_utf8(
            axum::body::to_bytes(csv_res.into_body(), 16 * 1024)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(csv_text.contains("'=CMD|evil"), "CSV formula injection must be neutralized");

        let m3u_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/admin/api/play-history/export?format=m3u&hours=24")
                    .header(header::COOKIE, format!("session_token={admin_tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(m3u_res.status(), StatusCode::OK);
        let m3u_text = String::from_utf8(
            axum::body::to_bytes(m3u_res.into_body(), 16 * 1024)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(m3u_text.starts_with("#EXTM3U\n"));
        assert!(m3u_text.contains("#EXTINF:320,Daft Punk - One More Time\n"));
        assert!(m3u_text.contains("https://www.youtube.com/watch?v=FGBhQbmPwH8\n"));
        assert!(!m3u_text.contains("/tmp/omt.mp3"), "internal server paths must never leak in M3U");

        // 6. Deleting default Auto-DJ playlist clears station_settings pointer
        sqlx::query(
            "INSERT INTO station_settings (key, value) VALUES ('auto_dj_playlist_id', ?) \
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        )
        .bind(pl_id.to_string())
        .execute(&pool)
        .await
        .unwrap();
        let del_pl = app
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri(format!("/admin/api/playlists/{pl_id}"))
                    .header(header::HOST, "localhost")
                    .header(header::ORIGIN, "http://localhost")
                    .header(header::COOKIE, format!("session_token={admin_tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(del_pl.status(), StatusCode::OK);
        assert_eq!(load_station_rules(&pool).await.auto_dj_playlist_id, None);
    }
}
