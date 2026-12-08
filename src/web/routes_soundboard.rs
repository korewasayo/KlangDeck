//! Soundboard & Jingles CRUD and real-time playback trigger endpoints.

use axum::{
    extract::{ConnectInfo, Multipart, Path, State},
    http::HeaderMap,
    routing::{delete, get, post},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::FromRow;
use std::fs;
use std::net::{IpAddr, SocketAddr};
use std::path::Path as StdPath;
use std::sync::Arc;
use tokio::io::AsyncWriteExt;
use tracing::warn;

use crate::database::models::add_audit_log;
use crate::security::client_ip::get_client_ip;
use crate::security::file_validator::{
    extract_mp3_metadata, quarantine_file_from_path, safe_audio_temp_suffix,
    sanitize_metadata_value, save_mp3_from_path, validate_streamed_mp3, StreamingThreatScanner,
};
use crate::security::rbac::{has_permission, AuthenticatedUser};
use crate::web::app::{peer_ip_from_opt, ApiError, AppState};

const MAX_SOUNDBOARD_BYTES: usize = 10 * 1024 * 1024;
const MAX_SOUNDBOARD_DURATION_SECS: f64 = 30.0;

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/soundboard", get(list_clips).post(upload_clip))
        .route("/api/soundboard/stop", post(stop_all_clips))
        .route("/api/soundboard/:clip_id/trigger", post(trigger_clip))
        .route("/api/soundboard/:clip_id", delete(delete_clip))
}

#[derive(Debug, Serialize, FromRow)]
struct SoundboardClipRow {
    id: i64,
    name: String,
    emoji: String,
    duration_seconds: f64,
    gain: f64,
    created_at: String,
}

#[derive(Deserialize, Default)]
struct TriggerClipPayload {
    gain: Option<f32>,
}

async fn require_soundboard_trigger_user(
    state: &AppState,
    headers: &HeaderMap,
    peer_ip: Option<IpAddr>,
) -> Result<AuthenticatedUser, ApiError> {
    let user = state.require_auth(headers, peer_ip).await?;
    if has_permission(&user.role, "live_mic") || has_permission(&user.role, "manage_requests") {
        Ok(user)
    } else {
        Err(ApiError::forbidden(
            "Soundboard access requires DJ or moderator privileges",
        ))
    }
}

async fn read_bounded_text(
    mut field: axum::extract::multipart::Field<'_>,
    max_bytes: usize,
) -> String {
    let mut buf = Vec::new();
    while let Ok(Some(chunk)) = field.chunk().await {
        let rem = max_bytes.saturating_sub(buf.len());
        if rem == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..chunk.len().min(rem)]);
    }
    String::from_utf8_lossy(&buf).into_owned()
}

async fn list_clips(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
) -> Result<Json<Vec<SoundboardClipRow>>, ApiError> {
    require_soundboard_trigger_user(&state, &headers, peer_ip_from_opt(connect_info)).await?;

    let rows: Vec<SoundboardClipRow> = sqlx::query_as(
        "SELECT id, name, emoji, duration_seconds, gain, created_at \
         FROM soundboard_clips ORDER BY id ASC",
    )
    .fetch_all(&state.db)
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;

    Ok(Json(rows))
}

async fn upload_clip(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    mut multipart: Multipart,
) -> Result<Json<Value>, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let user = state
        .require_permission(&headers, peer, "manage_requests")
        .await?;
    let ip = get_client_ip(peer, &headers);

    let mut raw_name = String::new();
    let mut raw_emoji = String::new();
    let mut raw_gain = String::new();
    let mut filename = String::new();
    let mut temp_path: Option<tempfile::TempPath> = None;
    let mut total_bytes: usize = 0;
    let mut header_bytes = Vec::with_capacity(8192);
    let mut scanner = StreamingThreatScanner::new();

    while let Some(mut field) = multipart.next_field().await.map_err(|e| {
        warn!("Invalid multipart upload on /api/soundboard: {e}");
        ApiError::bad_request("Invalid multipart upload")
    })? {
        match field.name().unwrap_or("") {
            "name" => raw_name = read_bounded_text(field, 128).await,
            "emoji" => raw_emoji = read_bounded_text(field, 32).await,
            "gain" => raw_gain = read_bounded_text(field, 32).await,
            "file" => {
                filename = field.file_name().unwrap_or("clip.mp3").to_string();
                let named_tmp = tempfile::Builder::new()
                    .suffix(safe_audio_temp_suffix(&filename))
                    .tempfile()
                    .map_err(|e| ApiError::internal(format!("Failed creating temp file: {e}")))?;
                let (std_file, path_guard) = named_tmp.into_parts();
                let mut async_file = tokio::fs::File::from_std(std_file);
                total_bytes = 0;
                header_bytes.clear();
                scanner = StreamingThreatScanner::new();

                while let Some(chunk) = field.chunk().await.map_err(|e| {
                    warn!("Failed reading soundboard upload chunk: {e}");
                    ApiError::bad_request("Failed reading upload")
                })? {
                    let next_total = total_bytes.saturating_add(chunk.len());
                    if next_total > MAX_SOUNDBOARD_BYTES {
                        drop(async_file);
                        drop(path_guard);
                        return Err(ApiError::payload_too_large(
                            "Soundboard clip exceeds 10 MB limit",
                        ));
                    }
                    if header_bytes.len() < 8192 {
                        let take = (8192 - header_bytes.len()).min(chunk.len());
                        header_bytes.extend_from_slice(&chunk[..take]);
                    }
                    scanner.feed(&chunk);
                    async_file
                        .write_all(&chunk)
                        .await
                        .map_err(|e| ApiError::internal(format!("Failed buffering clip: {e}")))?;
                    total_bytes = next_total;
                }
                async_file
                    .flush()
                    .await
                    .map_err(|e| ApiError::internal(format!("Failed flushing clip: {e}")))?;
                drop(async_file);
                temp_path = Some(path_guard);
            }
            _ => {}
        }
    }

    let uploaded_path = temp_path.ok_or_else(|| ApiError::bad_request("Missing MP3 file"))?;
    if let Err(err_msg) = validate_streamed_mp3(
        &filename,
        total_bytes,
        MAX_SOUNDBOARD_BYTES,
        &header_bytes,
        &scanner,
    ) {
        let _ = quarantine_file_from_path(
            uploaded_path.as_ref(),
            &filename,
            &err_msg,
            &state.config.quarantine_dir,
        );
        return Err(ApiError::bad_request(err_msg));
    }

    let sb_dir = state.config.upload_dir.join("soundboard");
    let ffmpeg_path = state.config.ffmpeg_path.clone();
    let ffprobe_path = state.config.ffprobe_path.clone();

    let (saved_path, meta) = tokio::task::spawn_blocking(move || {
        let _ = fs::create_dir_all(&sb_dir);
        // Extract original ID3 tags BEFORE ffmpeg strips metadata during re-encoding.
        let mut orig_meta = extract_mp3_metadata(&ffprobe_path, uploaded_path.as_ref());
        let saved = save_mp3_from_path(uploaded_path.as_ref(), &sb_dir, &ffmpeg_path)?;
        let saved_meta = extract_mp3_metadata(&ffprobe_path, &saved);
        if saved_meta.duration > 0.0 {
            orig_meta.duration = saved_meta.duration;
        }
        orig_meta.has_cover_art = saved_meta.has_cover_art;
        drop(uploaded_path);
        Ok::<_, String>((saved, orig_meta))
    })
    .await
    .map_err(|e| ApiError::internal(format!("Soundboard processing panicked: {e}")))?
    .map_err(ApiError::internal)?;

    if meta.duration.is_finite() && meta.duration > MAX_SOUNDBOARD_DURATION_SECS {
        let _ = fs::remove_file(&saved_path);
        return Err(ApiError::bad_request(
            "Soundboard clips must be 30 seconds or shorter",
        ));
    }

    let mut clean_name = sanitize_metadata_value(Some(&raw_name), 64);
    if clean_name.is_empty() {
        clean_name = sanitize_metadata_value(Some(&meta.title), 64);
    }
    if clean_name.is_empty() {
        clean_name = "Sound Effect".to_string();
    }

    let clean_emoji: String = raw_emoji
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(4)
        .collect();
    let emoji = if clean_emoji.is_empty() {
        "🔊".to_string()
    } else {
        clean_emoji
    };

    let gain: f64 = raw_gain
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|g| g.is_finite())
        .unwrap_or(1.0)
        .clamp(0.1, 2.0);

    let saved_str = saved_path.to_string_lossy().into_owned();
    let res = sqlx::query(
        "INSERT INTO soundboard_clips (name, emoji, file_path, duration_seconds, gain, created_by) \
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(&clean_name)
    .bind(&emoji)
    .bind(&saved_str)
    .bind(meta.duration)
    .bind(gain)
    .bind(user.id)
    .execute(&state.db)
    .await
    .map_err(|e| {
        let _ = fs::remove_file(&saved_path);
        ApiError::internal(e.to_string())
    })?;

    let clip_id = res.last_insert_rowid();
    let detail = format!("Uploaded soundboard clip {clip_id} ('{clean_name}')");
    let _ = add_audit_log(
        &state.db,
        Some(user.id),
        "soundboard_upload",
        Some(&detail),
        Some(&ip),
        Some("media"),
        Some("POST"),
        Some("/api/soundboard"),
        None,
    )
    .await;

    Ok(Json(json!({
        "status": "success",
        "id": clip_id,
        "name": clean_name,
        "emoji": emoji,
        "gain": gain,
        "duration_seconds": meta.duration,
    })))
}

async fn trigger_clip(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Path(clip_id): Path<i64>,
    payload: Option<Json<TriggerClipPayload>>,
) -> Result<Json<Value>, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let user = require_soundboard_trigger_user(&state, &headers, peer).await?;

    let row: Option<(String, String, f64)> =
        sqlx::query_as("SELECT name, file_path, gain FROM soundboard_clips WHERE id = ?")
            .bind(clip_id)
            .fetch_optional(&state.db)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?;

    let Some((name, file_path, default_gain)) = row else {
        return Err(ApiError::not_found("Soundboard clip not found"));
    };

    let gain = payload
        .and_then(|Json(p)| p.gain)
        .filter(|g| g.is_finite())
        .unwrap_or(default_gain as f32)
        .clamp(0.0, 2.0);

    let player = state.player.clone();
    let path_buf = std::path::PathBuf::from(&file_path);
    let decoded_samples = tokio::task::spawn_blocking(move || {
        player.trigger_soundboard_file(&path_buf, gain)
    })
    .await
    .map_err(|e| ApiError::internal(format!("Soundboard trigger panicked: {e}")))?
    .map_err(ApiError::bad_request)?;

    let ip = get_client_ip(peer, &headers);
    let detail = format!("Triggered soundboard clip {clip_id} ('{name}')");
    let _ = add_audit_log(
        &state.db,
        Some(user.id),
        "soundboard_trigger",
        Some(&detail),
        Some(&ip),
        Some("media"),
        Some("POST"),
        Some("/api/soundboard/trigger"),
        None,
    )
    .await;

    Ok(Json(json!({
        "status": "success",
        "clip_id": clip_id,
        "name": name,
        "samples": decoded_samples,
    })))
}

async fn stop_all_clips(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    require_soundboard_trigger_user(&state, &headers, peer_ip_from_opt(connect_info)).await?;
    state.player.stop_soundboard();
    Ok(Json(json!({"status": "success"})))
}

async fn delete_clip(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Path(clip_id): Path<i64>,
) -> Result<Json<Value>, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let user = state
        .require_permission(&headers, peer, "manage_requests")
        .await?;

    let row: Option<(String, String)> =
        sqlx::query_as("SELECT name, file_path FROM soundboard_clips WHERE id = ?")
            .bind(clip_id)
            .fetch_optional(&state.db)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?;

    let Some((name, file_path)) = row else {
        return Err(ApiError::not_found("Soundboard clip not found"));
    };

    sqlx::query("DELETE FROM soundboard_clips WHERE id = ?")
        .bind(clip_id)
        .execute(&state.db)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;

    if StdPath::new(&file_path).is_file() {
        let _ = fs::remove_file(&file_path);
    }

    let ip = get_client_ip(peer, &headers);
    let detail = format!("Deleted soundboard clip {clip_id} ('{name}')");
    let _ = add_audit_log(
        &state.db,
        Some(user.id),
        "soundboard_delete",
        Some(&detail),
        Some(&ip),
        Some("media"),
        Some("DELETE"),
        Some("/api/soundboard"),
        None,
    )
    .await;

    Ok(Json(json!({"status": "success"})))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{header, Request, StatusCode};
    use tower::ServiceExt;

    use crate::audio::player::AudioPlayer;
    use crate::config::AppConfig;
    use crate::database::db::connect_in_memory;
    use crate::database::models::{init_db, seed_super_admin};
    use crate::security::tokens::generate_session_token;
    use crate::vban_engine::VbanEngine;
    use crate::web::app::create_application;

    #[tokio::test]
    async fn soundboard_crud_stop_and_rbac_work() {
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
            "INSERT INTO users (username, password_hash, role, is_active) VALUES ('guest_sb', '', 'guest', 1)",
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
        let state = Arc::new(AppState::new(cfg, pool.clone(), vban, player.clone()));
        let app = create_application(state);

        // Guest forbidden from listing or stopping soundboard
        let g_list = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/soundboard")
                    .header(header::COOKIE, format!("session_token={guest_tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(g_list.status(), StatusCode::FORBIDDEN);

        // Seed a soundboard clip file directly
        let clip_path = dir.path().join("mp3").join("airhorn.mp3");
        fs::write(&clip_path, b"ID3dummy").unwrap();
        let clip_id: i64 = sqlx::query(
            "INSERT INTO soundboard_clips (name, emoji, file_path, duration_seconds, gain, created_by) \
             VALUES ('Airhorn', '📯', ?, 2.5, 1.2, ?)",
        )
        .bind(clip_path.to_string_lossy().as_ref())
        .bind(admin_id)
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();

        // Admin lists clips
        let list_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/soundboard")
                    .header(header::COOKIE, format!("session_token={admin_tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(list_res.status(), StatusCode::OK);
        let list_json: Vec<Value> = serde_json::from_slice(
            &axum::body::to_bytes(list_res.into_body(), 8192)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(list_json.len(), 1);
        assert_eq!(list_json[0]["name"], "Airhorn");

        // Stop endpoint clears active overlays in mixer
        player.mixer().trigger_overlay_pcm(vec![5_000i16; 1024], 1.0);
        assert_eq!(player.mixer().active_overlay_count(), 1);
        let stop_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/soundboard/stop")
                    .header(header::HOST, "localhost")
                    .header(header::ORIGIN, "http://localhost")
                    .header(header::COOKIE, format!("session_token={admin_tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(stop_res.status(), StatusCode::OK);
        assert_eq!(player.mixer().active_overlay_count(), 0);

        // Delete removes DB row and file from disk
        let del_res = app
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri(format!("/api/soundboard/{clip_id}"))
                    .header(header::HOST, "localhost")
                    .header(header::ORIGIN, "http://localhost")
                    .header(header::COOKIE, format!("session_token={admin_tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(del_res.status(), StatusCode::OK);
        assert!(!clip_path.exists());
    }
}
