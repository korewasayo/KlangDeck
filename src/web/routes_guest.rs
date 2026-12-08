//! Venue Display branding APIs, public TV QR SVG, live crowd reactions,
//! public normalized audio meters, and bounded public SSE stream.

use axum::{
    body::Body,
    extract::{ConnectInfo, Query, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::FromRow;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::io::AsyncWriteExt;
use tokio::sync::broadcast::error::RecvError;
use tokio_util::io::ReaderStream;

use crate::database::guest::{
    get_track_reactions, load_display_config, normalize_reaction, record_track_reaction,
    resolve_public_tv_qr_link, save_display_config, ReactionCounts,
};
use crate::database::models::add_audit_log;
use crate::security::client_ip::get_client_ip;
use crate::web::app::{peer_ip_from_opt, ApiError, AppEvent, AppState};
use crate::web::qr::encode_qr_svg;
use crate::web::routes_links::build_join_url;

const MAX_PUBLIC_SSE_CLIENTS: usize = 64;

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route(
            "/admin/api/display",
            get(get_display_settings).patch(update_display_settings),
        )
        .route("/api/public/tv-qr.svg", get(get_public_tv_qr_svg))
        .route("/api/public/meters", get(get_public_meters))
        .route("/api/public/events", get(public_sse_events))
        .route("/api/public/reactions", get(get_public_reactions))
        .route("/api/requests/now-playing/react", post(post_track_reaction))
}

#[derive(FromRow)]
struct ActivePublicLinkRow {
    id: i64,
    token: String,
    purpose: String,
    expires_at: String,
}

#[derive(Serialize)]
struct PublicLinkOption {
    id: i64,
    purpose: String,
    expires_at: String,
    join_url: String,
}

async fn list_active_public_links(
    state: &AppState,
    headers: &HeaderMap,
) -> Vec<PublicLinkOption> {
    let rows: Vec<ActivePublicLinkRow> = sqlx::query_as(
        "SELECT id, token, purpose, expires_at FROM access_links \
         WHERE is_public = 1 AND is_used = 0 AND datetime(expires_at) > datetime('now') \
         ORDER BY id DESC LIMIT 25",
    )
    .fetch_all(&state.db)
    .await
    .unwrap_or_default();

    rows.into_iter()
        .map(|row| {
            let join_url = build_join_url(state, headers, &row.token);
            PublicLinkOption {
                id: row.id,
                purpose: row.purpose,
                expires_at: row.expires_at,
                join_url,
            }
        })
        .collect()
}

async fn get_display_settings(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    state
        .require_permission(&headers, peer_ip_from_opt(connect_info), "view_dashboard")
        .await?;

    let cfg = load_display_config(&state.db).await;
    let resolved = resolve_public_tv_qr_link(&state.db, cfg.qr_link_id)
        .await
        .ok()
        .flatten();
    let public_links = list_active_public_links(&state, &headers).await;

    Ok(Json(json!({
        "config": cfg,
        "has_public_qr": cfg.show_qr_on_tv && resolved.is_some(),
        "public_qr_link_id": resolved.map(|(id, _)| id),
        "public_links": public_links,
    })))
}

#[derive(Deserialize)]
struct DisplayConfigPatch {
    venue_name: Option<String>,
    accent_color: Option<String>,
    ticker_text: Option<String>,
    show_qr_on_tv: Option<bool>,
    /// Use `Some(Some(id))` to pin a public access link, `Some(None)` to reset to auto-latest.
    #[serde(default, deserialize_with = "deserialize_double_option")]
    qr_link_id: Option<Option<i64>>,
    show_visualizer: Option<bool>,
    show_reactions_on_tv: Option<bool>,
    show_dj_banner: Option<bool>,
    public_guest_library_browse: Option<bool>,
}

fn deserialize_double_option<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

async fn update_display_settings(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Json(patch): Json<DisplayConfigPatch>,
) -> Result<Json<Value>, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let user = state
        .require_permission(&headers, peer, "manage_users")
        .await?;

    let mut cfg = load_display_config(&state.db).await;
    if let Some(v) = patch.venue_name {
        cfg.venue_name = v;
    }
    if let Some(v) = patch.accent_color {
        cfg.accent_color = v;
    }
    if let Some(v) = patch.ticker_text {
        cfg.ticker_text = v;
    }
    if let Some(v) = patch.show_qr_on_tv {
        cfg.show_qr_on_tv = v;
    }
    if let Some(v) = patch.qr_link_id {
        cfg.qr_link_id = v;
    }
    if let Some(v) = patch.show_visualizer {
        cfg.show_visualizer = v;
    }
    if let Some(v) = patch.show_reactions_on_tv {
        cfg.show_reactions_on_tv = v;
    }
    if let Some(v) = patch.show_dj_banner {
        cfg.show_dj_banner = v;
    }
    if let Some(v) = patch.public_guest_library_browse {
        cfg.public_guest_library_browse = v;
    }

    cfg.validate().map_err(ApiError::bad_request)?;
    let normalized = cfg.normalized();

    // If a specific qr_link_id is requested, verify it points to an active public link.
    if let Some(id) = normalized.qr_link_id {
        let valid_pub: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM access_links \
             WHERE id = ? AND is_public = 1 AND is_used = 0 AND datetime(expires_at) > datetime('now')",
        )
        .bind(id)
        .fetch_one(&state.db)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
        if valid_pub == 0 {
            return Err(ApiError::bad_request(
                "qr_link_id must reference an active, unexpired public access link",
            ));
        }
    }

    save_display_config(&state.db, &normalized)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;

    let ip = get_client_ip(peer, &headers);
    let detail = format!(
        "Updated venue display settings (venue={}, accent={}, qr={}, catalog={})",
        normalized.venue_name,
        normalized.accent_color,
        normalized.show_qr_on_tv,
        normalized.public_guest_library_browse
    );
    let _ = add_audit_log(
        &state.db,
        Some(user.id),
        "update_display_config",
        Some(&detail),
        Some(&ip),
        Some("administration"),
        Some("PATCH"),
        Some("/admin/api/display"),
        None,
    )
    .await;

    state.emit_event(AppEvent::DisplayUpdated);

    let resolved = resolve_public_tv_qr_link(&state.db, normalized.qr_link_id)
        .await
        .ok()
        .flatten();
    let public_links = list_active_public_links(&state, &headers).await;

    Ok(Json(json!({
        "config": normalized,
        "has_public_qr": normalized.show_qr_on_tv && resolved.is_some(),
        "public_qr_link_id": resolved.map(|(id, _)| id),
        "public_links": public_links,
    })))
}

async fn get_public_tv_qr_svg(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let cfg = load_display_config(&state.db).await;
    if !cfg.show_qr_on_tv {
        return Err(ApiError::not_found("TV QR code display is disabled"));
    }

    let Some((_link_id, token)) = resolve_public_tv_qr_link(&state.db, cfg.qr_link_id)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
    else {
        return Err(ApiError::not_found(
            "No active public access link available for TV QR display",
        ));
    };

    let url = build_join_url(&state, &headers, &token);
    let svg = encode_qr_svg(&url).map_err(ApiError::bad_request)?;
    Ok((
        [
            (header::CONTENT_TYPE, "image/svg+xml; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        svg,
    )
        .into_response())
}

#[derive(Serialize)]
struct PublicMetersResponse {
    active: bool,
    left_level: f32,
    right_level: f32,
}

fn dbfs_to_unit_level(db: f32) -> f32 {
    if !db.is_finite() || db <= -60.0 {
        0.0
    } else {
        ((db + 60.0) / 60.0).clamp(0.0, 1.0)
    }
}

async fn get_public_meters(State(state): State<Arc<AppState>>) -> Json<PublicMetersResponse> {
    let snap = state.player.mixer().meters();
    Json(PublicMetersResponse {
        active: snap.active,
        left_level: if snap.active {
            dbfs_to_unit_level(snap.left_peak_db)
        } else {
            0.0
        },
        right_level: if snap.active {
            dbfs_to_unit_level(snap.right_peak_db)
        } else {
            0.0
        },
    })
}

struct PublicSseSlotGuard {
    counter: Arc<AtomicUsize>,
}

impl Drop for PublicSseSlotGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

fn try_acquire_public_sse_slot(counter: &Arc<AtomicUsize>) -> Option<PublicSseSlotGuard> {
    loop {
        let current = counter.load(Ordering::Acquire);
        if current >= MAX_PUBLIC_SSE_CLIENTS {
            return None;
        }
        if counter
            .compare_exchange(current, current + 1, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            return Some(PublicSseSlotGuard {
                counter: Arc::clone(counter),
            });
        }
    }
}

async fn public_sse_events(State(state): State<Arc<AppState>>) -> Result<Response, ApiError> {
    let Some(slot_guard) = try_acquire_public_sse_slot(&state.public_sse_clients) else {
        return Err(ApiError {
            status: StatusCode::SERVICE_UNAVAILABLE,
            detail: "Public display stream capacity reached".to_string(),
        });
    };

    let mut rx = state.events.subscribe();
    let (mut writer, reader) = tokio::io::duplex(4096);

    tokio::spawn(async move {
        let _guard = slot_guard;
        if writer.write_all(b": connected\n\n").await.is_err() || writer.flush().await.is_err() {
            return;
        }
        let mut keepalive = tokio::time::interval(std::time::Duration::from_secs(20));
        keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        keepalive.tick().await;

        loop {
            tokio::select! {
                recv = rx.recv() => {
                    match recv {
                        Ok(ev) => {
                            let public_event = match ev {
                                AppEvent::QueueUpdated | AppEvent::PlayerUpdated => {
                                    "event: now_playing_updated\ndata: {\"type\":\"now_playing_updated\"}\n\n"
                                }
                                AppEvent::ReactionPosted => {
                                    "event: reaction_posted\ndata: {\"type\":\"reaction_posted\"}\n\n"
                                }
                                AppEvent::DisplayUpdated => {
                                    "event: display_updated\ndata: {\"type\":\"display_updated\"}\n\n"
                                }
                                AppEvent::RoutesUpdated => continue,
                            };
                            if writer.write_all(public_event.as_bytes()).await.is_err()
                                || writer.flush().await.is_err()
                            {
                                break;
                            }
                        }
                        Err(RecvError::Lagged(_)) => {
                            let frame = "event: now_playing_updated\ndata: {\"type\":\"now_playing_updated\"}\n\n";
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

#[derive(Deserialize)]
struct PostReactionPayload {
    reaction: String,
}

async fn post_track_reaction(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Json(payload): Json<PostReactionPayload>,
) -> Result<Json<Value>, ApiError> {
    let user = state
        .require_permission(&headers, peer_ip_from_opt(connect_info), "view_queue")
        .await?;

    let Some(reaction) = normalize_reaction(&payload.reaction) else {
        return Err(ApiError::bad_request(
            "Invalid reaction. Allowed: fire, heart, party, clap, dance, hands",
        ));
    };

    let playing_id: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM music_requests WHERE status = 'playing' ORDER BY id DESC LIMIT 1",
    )
    .fetch_optional(&state.db)
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;

    let Some(track_id) = playing_id else {
        return Err(ApiError::bad_request(
            "No track is currently playing to react to",
        ));
    };

    if let Err(wait_ms) = state.reactions.check_and_record_cooldown(user.id) {
        return Err(ApiError::too_many_requests(format!(
            "Easy there! Please wait {:.1}s before reacting again.",
            (wait_ms as f64 / 1000.0).max(0.1)
        )));
    }

    let counts = record_track_reaction(&state.db, track_id, reaction)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    let event = state.reactions.push_event(track_id, reaction);
    state.emit_event(AppEvent::ReactionPosted);

    Ok(Json(json!({
        "status": "success",
        "track_id": track_id,
        "reaction": reaction,
        "seq": event.seq,
        "counts": counts,
    })))
}

#[derive(Deserialize)]
struct PublicReactionsQuery {
    since: Option<u64>,
}

async fn get_public_reactions(
    State(state): State<Arc<AppState>>,
    Query(query): Query<PublicReactionsQuery>,
) -> Result<Json<Value>, ApiError> {
    let playing_id: Option<i64> = sqlx::query_scalar(
        "SELECT id FROM music_requests WHERE status = 'playing' ORDER BY id DESC LIMIT 1",
    )
    .fetch_optional(&state.db)
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;

    let counts = match playing_id {
        Some(tid) => get_track_reactions(&state.db, tid)
            .await
            .unwrap_or_default(),
        None => ReactionCounts::default(),
    };
    let since = query.since.unwrap_or(0);
    let (latest_seq, recent) = state.reactions.events_since(playing_id, since);

    Ok(Json(json!({
        "track_id": playing_id,
        "counts": counts,
        "latest_seq": latest_seq,
        "recent": recent,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::player::AudioPlayer;
    use crate::config::AppConfig;
    use crate::database::db::connect_in_memory;
    use crate::database::models::{init_db, seed_super_admin};
    use crate::security::auth::{generate_access_link, AccessLinkOptions};
    use crate::security::tokens::generate_session_token;
    use crate::vban_engine::VbanEngine;
    use crate::web::app::create_application;
    use axum::{
        body::HttpBody,
        http::{Method, Request},
    };
    use std::pin::Pin;
    use std::time::Duration;
    use tower::ServiceExt;

    async fn setup_test_env() -> (Router, Arc<AppState>, tempfile::TempDir, String, String, i64) {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = AppConfig::load();
        cfg.static_dir = dir.path().join("static");
        cfg.templates_dir = dir.path().join("templates");
        cfg.max_requests_per_minute = 5; // Tight limit to verify meter exemption too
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

        let guest_id = sqlx::query(
            "INSERT INTO users (username, password_hash, role, is_active) VALUES ('guest_fan', 'h', 'guest', 1)",
        )
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();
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
        (app, state, dir, admin_token, guest_token, admin_id)
    }

    #[tokio::test]
    async fn venue_display_config_rbac_qr_public_only_and_backup_roundtrip() {
        let (app, state, _dir, admin_token, guest_token, admin_id) = setup_test_env().await;
        state.rate_limiter.set_max_requests(100);

        // Guest cannot read or mutate /admin/api/display
        let guest_get = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/admin/api/display")
                    .header(header::COOKIE, format!("session_token={guest_token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(guest_get.status(), StatusCode::FORBIDDEN);

        // Private access link must NOT produce a public TV QR SVG
        let _priv_tok = generate_access_link(
            &state.db,
            admin_id,
            60,
            AccessLinkOptions {
                is_public: false,
                ..AccessLinkOptions::default()
            },
        )
        .await
        .unwrap();
        let qr_404 = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/public/tv-qr.svg")
                    .header(header::HOST, "localhost:8000")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(qr_404.status(), StatusCode::NOT_FOUND);

        // Create public access link -> TV QR SVG succeeds
        let _pub_tok = generate_access_link(
            &state.db,
            admin_id,
            60,
            AccessLinkOptions {
                is_public: true,
                ..AccessLinkOptions::default()
            },
        )
        .await
        .unwrap();
        let qr_ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/public/tv-qr.svg")
                    .header(header::HOST, "localhost:8000")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(qr_ok.status(), StatusCode::OK);
        let svg_bytes = axum::body::to_bytes(qr_ok.into_body(), 256 * 1024)
            .await
            .unwrap();
        let svg = String::from_utf8(svg_bytes.to_vec()).unwrap();
        assert!(svg.contains("<svg") && svg.contains("<path"));

        // Invalid hex accent color is rejected with 400
        let bad_patch = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::PATCH)
                    .uri("/admin/api/display")
                    .header(header::HOST, "localhost:8000")
                    .header(header::ORIGIN, "http://localhost:8000")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, format!("session_token={admin_token}"))
                    .body(Body::from(
                        json!({ "accent_color": "not-a-color" }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_patch.status(), StatusCode::BAD_REQUEST);

        // Valid PATCH updates config and surfaces on /api/public/now-playing
        let ok_patch = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::PATCH)
                    .uri("/admin/api/display")
                    .header(header::HOST, "localhost:8000")
                    .header(header::ORIGIN, "http://localhost:8000")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, format!("session_token={admin_token}"))
                    .body(Body::from(
                        json!({
                            "venue_name": "Club Aurora",
                            "accent_color": "#ff4488",
                            "ticker_text": "Scan QR to request tracks!",
                            "show_qr_on_tv": true
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok_patch.status(), StatusCode::OK);

        let np_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/public/now-playing")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(np_res.status(), StatusCode::OK);
        let np_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(np_res.into_body(), 128 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(np_json["display"]["venue_name"], "Club Aurora");
        assert_eq!(np_json["display"]["accent_color"], "#ff4488");
        assert_eq!(np_json["display"]["has_public_qr"], true);

        // Backup export includes display_config and restore preserves it
        let bak_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/admin/api/backup")
                    .header(header::COOKIE, format!("session_token={admin_token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bak_res.status(), StatusCode::OK);
        let bak_bytes = axum::body::to_bytes(bak_res.into_body(), 256 * 1024)
            .await
            .unwrap();
        let bak_text = String::from_utf8(bak_bytes.to_vec()).unwrap();
        assert!(bak_text.contains("Club Aurora"));

        let restore_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/admin/api/backup/restore")
                    .header(header::HOST, "localhost:8000")
                    .header(header::ORIGIN, "http://localhost:8000")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, format!("session_token={admin_token}"))
                    .body(Body::from(bak_text))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(restore_res.status(), StatusCode::OK);
        assert_eq!(load_display_config(&state.db).await.venue_name, "Club Aurora");
    }

    #[tokio::test]
    async fn live_reactions_enforce_auth_allowlist_cooldown_and_expose_public_counts() {
        let (app, state, _dir, _admin_token, guest_token, _admin_id) = setup_test_env().await;
        state.rate_limiter.set_max_requests(100);

        // Unauthenticated reaction is rejected
        let unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/requests/now-playing/react")
                    .header(header::HOST, "localhost:8000")
                    .header(header::ORIGIN, "http://localhost:8000")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(json!({ "reaction": "fire" }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        // Nothing playing -> 400
        let none_playing = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/requests/now-playing/react")
                    .header(header::HOST, "localhost:8000")
                    .header(header::ORIGIN, "http://localhost:8000")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, format!("session_token={guest_token}"))
                    .body(Body::from(json!({ "reaction": "fire" }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(none_playing.status(), StatusCode::BAD_REQUEST);

        // Insert playing track
        let track_id = sqlx::query(
            "INSERT INTO music_requests (title, artist, status, source_type) \
             VALUES ('One More Time', 'Daft Punk', 'playing', 'text_request')",
        )
        .execute(&state.db)
        .await
        .unwrap()
        .last_insert_rowid();

        // Unknown reaction -> 400
        let bad_rx = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/requests/now-playing/react")
                    .header(header::HOST, "localhost:8000")
                    .header(header::ORIGIN, "http://localhost:8000")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, format!("session_token={guest_token}"))
                    .body(Body::from(json!({ "reaction": "skull" }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_rx.status(), StatusCode::BAD_REQUEST);

        // Valid reaction succeeds
        let ok_rx = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/requests/now-playing/react")
                    .header(header::HOST, "localhost:8000")
                    .header(header::ORIGIN, "http://localhost:8000")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, format!("session_token={guest_token}"))
                    .body(Body::from(json!({ "reaction": "fire" }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok_rx.status(), StatusCode::OK);
        let ok_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(ok_rx.into_body(), 64 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(ok_json["track_id"], track_id);
        assert_eq!(ok_json["counts"]["fire"], 1);

        // Immediate second reaction from same user hits 2 s cooldown -> 429
        let spam_rx = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/requests/now-playing/react")
                    .header(header::HOST, "localhost:8000")
                    .header(header::ORIGIN, "http://localhost:8000")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, format!("session_token={guest_token}"))
                    .body(Body::from(json!({ "reaction": "heart" }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(spam_rx.status(), StatusCode::TOO_MANY_REQUESTS);

        // Public reactions endpoint exposes counts & burst without PII
        let pub_rx = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/public/reactions?since=0")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(pub_rx.status(), StatusCode::OK);
        let pub_text = String::from_utf8(
            axum::body::to_bytes(pub_rx.into_body(), 64 * 1024)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(!pub_text.contains("guest_fan"));
        let pub_json: Value = serde_json::from_str(&pub_text).unwrap();
        assert_eq!(pub_json["counts"]["fire"], 1);
        assert_eq!(pub_json["recent"][0]["reaction"], "fire");
    }

    #[tokio::test]
    async fn public_sse_filters_admin_events_and_public_meters_bypass_rate_limit() {
        let (app, state, _dir, _admin_token, _guest_token, _admin_id) = setup_test_env().await;

        // Public meters endpoint must remain accessible well past max_requests_per_minute = 5
        for _ in 0..10 {
            let m_res = app
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/api/public/meters")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(m_res.status(), StatusCode::OK);
        }

        // Public SSE stream omits RoutesUpdated and forwards ReactionPosted / DisplayUpdated
        let sse_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/public/events")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(sse_res.status(), StatusCode::OK);
        let mut body = sse_res.into_body();

        let first = tokio::time::timeout(
            Duration::from_secs(2),
            std::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)),
        )
        .await
        .expect("timed out reading connected frame")
        .unwrap()
        .unwrap()
        .into_data()
        .unwrap();
        assert!(String::from_utf8_lossy(&first).contains(": connected"));

        // Emit admin-only RoutesUpdated first, then public DisplayUpdated
        state.emit_event(AppEvent::RoutesUpdated);
        state.emit_event(AppEvent::DisplayUpdated);

        let next = tokio::time::timeout(
            Duration::from_secs(2),
            std::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)),
        )
        .await
        .expect("timed out reading display_updated frame")
        .unwrap()
        .unwrap()
        .into_data()
        .unwrap();
        let frame = String::from_utf8_lossy(&next);
        assert!(frame.contains("event: display_updated"));
        assert!(!frame.contains("routes_updated"));
    }
}
