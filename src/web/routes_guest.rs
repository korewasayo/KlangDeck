//! Venue Display branding APIs, public TV QR SVG, live crowd reactions,
//! public normalized audio meters, and bounded public SSE stream.

use axum::{
    body::Body,
    extract::{ConnectInfo, Path, Query, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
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

use crate::database::automation::check_request_cooldowns;
use crate::database::guest::{
    delete_guest_favorite, get_track_reactions, list_guest_catalog, list_guest_catalog_playlists,
    list_guest_favorites, load_display_config, normalize_reaction, record_track_reaction,
    resolve_public_tv_qr_link, save_display_config, toggle_guest_favorite_by_library,
    toggle_guest_favorite_by_request, ReactionCounts,
};
use crate::database::models::{add_audit_log, load_station_rules};
use crate::security::auth::{check_user_link_quota, get_ban_status, LinkQuotaCheck};
use crate::security::client_ip::get_client_ip;
use crate::security::file_validator::sanitize_metadata_value;
use crate::security::rbac::has_permission;
use crate::web::app::{peer_ip_from_opt, ApiError, AppEvent, AppState};
use crate::web::qr::encode_qr_svg;
use crate::web::routes_links::build_join_url;
use crate::webhooks::{spawn_webhook_dispatch, WebhookNotification};

const MAX_PUBLIC_SSE_CLIENTS: usize = 64;

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route(
            "/admin/api/display",
            get(get_display_settings).patch(update_display_settings),
        )
        .route("/api/public/tv-qr.svg", get(get_public_tv_qr_svg))
        .route("/api/public/theme", get(get_public_theme))
        .route("/manifest.webmanifest", get(get_dynamic_manifest))
        .route("/api/public/meters", get(get_public_meters))
        .route("/api/public/events", get(public_sse_events))
        .route("/api/public/reactions", get(get_public_reactions))
        .route("/api/requests/now-playing/react", post(post_track_reaction))
        .route("/api/requests/catalog", get(get_guest_catalog))
        .route(
            "/api/requests/catalog/playlists",
            get(get_guest_catalog_playlists),
        )
        .route(
            "/api/requests/catalog/:media_id/request",
            post(request_from_guest_catalog),
        )
        .route("/api/requests/favorites", get(get_guest_favorites))
        .route(
            "/api/requests/favorites/toggle",
            post(toggle_guest_favorite),
        )
        .route(
            "/api/requests/favorites/:favorite_id",
            delete(remove_guest_favorite),
        )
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

async fn get_public_theme(State(state): State<Arc<AppState>>) -> Response {
    let cfg = load_display_config(&state.db).await;
    let body = json!({
        "venue_name": cfg.venue_name,
        "accent_color": cfg.accent_color,
    });
    (
        [(header::CACHE_CONTROL, "no-cache")],
        Json(body),
    )
        .into_response()
}

async fn get_dynamic_manifest(State(state): State<Arc<AppState>>) -> Response {
    let cfg = load_display_config(&state.db).await;
    let short_name: String = cfg.venue_name.chars().take(18).collect();
    let manifest = json!({
        "name": format!("{} — Music Requests", cfg.venue_name),
        "short_name": if short_name.is_empty() { "KlangDeck".to_string() } else { short_name },
        "description": "Live room music requests, voting, and VBAN audio routing.",
        "start_url": "/request",
        "display": "standalone",
        "background_color": "#0a0a0d",
        "theme_color": cfg.accent_color,
        "icons": [
            {
                "src": "/static/icon.svg",
                "sizes": "any",
                "type": "image/svg+xml",
                "purpose": "any maskable"
            },
            {
                "src": "/favicon.ico",
                "sizes": "48x48",
                "type": "image/x-icon"
            }
        ]
    });
    (
        [
            (header::CONTENT_TYPE, "application/manifest+json; charset=utf-8"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        manifest.to_string(),
    )
        .into_response()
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
    let peer = peer_ip_from_opt(connect_info);
    let user = state.require_permission(&headers, peer, "view_queue").await?;
    let ip = get_client_ip(peer, &headers);

    if let Some(ban) = get_ban_status(&state.db, Some(user.id), Some(&ip))
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
    {
        return Err(ApiError::forbidden(format!("Access blocked: {}", ban.reason)));
    }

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

// ---------------------------------------------------------------------------
// Guest Venue Catalog Browser & 1-Click Cached Request
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct GuestCatalogQuery {
    q: Option<String>,
    playlist_id: Option<i64>,
    limit: Option<i64>,
    offset: Option<i64>,
}

async fn get_guest_catalog(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Query(query): Query<GuestCatalogQuery>,
) -> Result<Json<Value>, ApiError> {
    let user = state
        .require_permission(&headers, peer_ip_from_opt(connect_info), "view_queue")
        .await?;

    let display_cfg = load_display_config(&state.db).await;
    if !display_cfg.public_guest_library_browse && !has_permission(&user.role, "manage_requests") {
        return Err(ApiError::forbidden(
            "Venue catalog browsing is currently disabled by the station host.",
        ));
    }

    let limit = query.limit.unwrap_or(24).clamp(1, 100);
    let offset = query.offset.unwrap_or(0).max(0);
    let (items, total) = list_guest_catalog(
        &state.db,
        user.id,
        query.q.as_deref(),
        query.playlist_id.filter(|v| *v > 0),
        limit,
        offset,
    )
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;

    Ok(Json(json!({
        "enabled": display_cfg.public_guest_library_browse,
        "items": items,
        "total": total,
        "limit": limit,
        "offset": offset,
    })))
}

async fn get_guest_catalog_playlists(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let user = state
        .require_permission(&headers, peer_ip_from_opt(connect_info), "view_queue")
        .await?;

    let display_cfg = load_display_config(&state.db).await;
    if !display_cfg.public_guest_library_browse && !has_permission(&user.role, "manage_requests") {
        return Err(ApiError::forbidden(
            "Venue catalog browsing is currently disabled by the station host.",
        ));
    }

    let playlists = list_guest_catalog_playlists(&state.db)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(Json(json!({ "playlists": playlists })))
}

#[derive(Deserialize, Default)]
struct CatalogRequestPayload {
    #[serde(default)]
    dedication: String,
}

#[derive(FromRow)]
struct CatalogMediaRow {
    id: i64,
    title: String,
    artist: String,
    mp3_path: String,
    duration_seconds: f64,
    loudness_lufs: Option<f64>,
    thumbnail_url: String,
}

fn rewrite_scoped_cover(thumb: &str, request_id: i64) -> Option<String> {
    if thumb.starts_with("/admin/api/requests/") && thumb.ends_with("/cover") {
        Some(format!("/admin/api/requests/{request_id}/cover"))
    } else {
        None
    }
}

async fn request_from_guest_catalog(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Path(media_id): Path<i64>,
    payload: Option<Json<CatalogRequestPayload>>,
) -> Result<Json<Value>, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let user = state
        .require_permission(&headers, peer, "submit_request")
        .await?;
    let ip = get_client_ip(peer, &headers);

    let display_cfg = load_display_config(&state.db).await;
    if !display_cfg.public_guest_library_browse && !has_permission(&user.role, "manage_requests") {
        return Err(ApiError::forbidden(
            "Venue catalog requests are currently disabled by the station host.",
        ));
    }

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

    let cached: Option<CatalogMediaRow> = sqlx::query_as(
        "SELECT id, title, artist, mp3_path, duration_seconds, loudness_lufs, thumbnail_url \
         FROM media_library WHERE id = ? AND mp3_path != ''",
    )
    .bind(media_id)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| ApiError::internal(e.to_string()))?;

    let Some(cached) = cached else {
        return Err(ApiError::not_found("Catalog track not found"));
    };

    let raw_dedication = payload.map(|Json(p)| p.dedication).unwrap_or_default();
    let safe_dedication = sanitize_metadata_value(Some(&raw_dedication), 160);
    let rules = load_station_rules(&state.db).await;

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

    let initial_status = if rules.auto_approve {
        "approved"
    } else {
        "pending"
    };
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
    if let Some(rewritten) = rewrite_scoped_cover(&cached.thumbnail_url, request_id) {
        let _ = sqlx::query("UPDATE music_requests SET thumbnail_url = ? WHERE id = ?")
            .bind(&rewritten)
            .bind(request_id)
            .execute(&state.db)
            .await;
    }

    let detail = format!(
        "Submitted catalog request {} from Media Library track {} ({})",
        request_id, cached.id, cached.title
    );
    let _ = add_audit_log(
        &state.db,
        Some(user.id),
        "submit_catalog_request",
        Some(&detail),
        Some(&ip),
        Some("media"),
        Some("POST"),
        Some("/api/requests/catalog"),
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
            source_type: "catalog".to_string(),
            status: initial_status.to_string(),
            dedication: safe_dedication,
        },
    );

    Ok(Json(json!({
        "status": "success",
        "request_id": request_id,
        "initial_status": initial_status,
        "title": cached.title,
        "artist": cached.artist,
        "reused_from_library": true,
    })))
}

// ---------------------------------------------------------------------------
// Guest Favorites / Bookmarks
// ---------------------------------------------------------------------------

async fn get_guest_favorites(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let user = state
        .require_permission(&headers, peer_ip_from_opt(connect_info), "view_queue")
        .await?;

    let display_cfg = load_display_config(&state.db).await;
    let allow_catalog =
        display_cfg.public_guest_library_browse || has_permission(&user.role, "manage_requests");
    let mut items = list_guest_favorites(&state.db, user.id)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    if !allow_catalog {
        for item in &mut items {
            item.can_instant_request = false;
        }
    }
    Ok(Json(json!({ "items": items })))
}

#[derive(Deserialize)]
struct ToggleFavoritePayload {
    media_library_id: Option<i64>,
    request_id: Option<i64>,
}

async fn toggle_guest_favorite(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Json(payload): Json<ToggleFavoritePayload>,
) -> Result<Json<Value>, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let user = state.require_permission(&headers, peer, "view_queue").await?;
    let ip = get_client_ip(peer, &headers);

    if let Some(ban) = get_ban_status(&state.db, Some(user.id), Some(&ip))
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?
    {
        return Err(ApiError::forbidden(format!("Access blocked: {}", ban.reason)));
    }

    let outcome = match (payload.media_library_id, payload.request_id) {
        (Some(lib_id), _) if lib_id > 0 => {
            let display_cfg = load_display_config(&state.db).await;
            if !display_cfg.public_guest_library_browse
                && !has_permission(&user.role, "manage_requests")
            {
                return Err(ApiError::forbidden(
                    "Venue catalog browsing is currently disabled by the station host.",
                ));
            }
            toggle_guest_favorite_by_library(&state.db, user.id, lib_id)
                .await
                .map_err(|e| ApiError::internal(e.to_string()))?
        }
        (None, Some(req_id)) if req_id > 0 => {
            toggle_guest_favorite_by_request(&state.db, user.id, req_id)
                .await
                .map_err(|e| ApiError::internal(e.to_string()))?
        }
        _ => {
            return Err(ApiError::bad_request(
                "Provide either media_library_id or request_id",
            ));
        }
    };

    let Some((favorited, favorite_id)) = outcome else {
        return Err(ApiError::not_found("Target track not found"));
    };

    Ok(Json(json!({
        "status": "success",
        "favorited": favorited,
        "favorite_id": favorite_id,
    })))
}

async fn remove_guest_favorite(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Path(favorite_id): Path<i64>,
) -> Result<Json<Value>, ApiError> {
    let user = state
        .require_permission(&headers, peer_ip_from_opt(connect_info), "view_queue")
        .await?;

    let removed = delete_guest_favorite(&state.db, user.id, favorite_id)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    if !removed {
        return Err(ApiError::not_found("Favorite not found"));
    }

    Ok(Json(json!({ "status": "success" })))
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

    #[tokio::test]
    async fn guest_catalog_browsing_and_one_click_request_enforce_toggle_quotas_cooldowns_and_bans()
    {
        let (app, state, _dir, admin_token, guest_token, _admin_id) = setup_test_env().await;
        state.rate_limiter.set_max_requests(100);

        // Seed library track + playlist
        let lib_id = sqlx::query(
            "INSERT INTO media_library (title, artist, mp3_path, duration_seconds, thumbnail_url, source_type, play_count) \
             VALUES ('Levels', 'Avicii', '/secret/internal/levels.mp3', 198.0, '/admin/api/requests/9/cover', 'download', 12)",
        )
        .execute(&state.db)
        .await
        .unwrap()
        .last_insert_rowid();

        let pl_id = sqlx::query("INSERT INTO library_playlists (name, description) VALUES ('Party Hits', 'Dance')")
            .execute(&state.db)
            .await
            .unwrap()
            .last_insert_rowid();
        sqlx::query("INSERT INTO library_playlist_items (playlist_id, library_id) VALUES (?, ?)")
            .bind(pl_id)
            .bind(lib_id)
            .execute(&state.db)
            .await
            .unwrap();

        // Guest can browse catalog without leaking mp3_path or /admin/ cover URL
        let cat_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/api/requests/catalog?q=levels&playlist_id={pl_id}"))
                    .header(header::COOKIE, format!("session_token={guest_token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cat_res.status(), StatusCode::OK);
        let cat_text = String::from_utf8(
            axum::body::to_bytes(cat_res.into_body(), 128 * 1024)
                .await
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(!cat_text.contains("/secret/internal/levels.mp3"));
        assert!(!cat_text.contains("/admin/api/requests/9/cover"));
        let cat_json: Value = serde_json::from_str(&cat_text).unwrap();
        assert_eq!(cat_json["total"], 1);
        assert_eq!(cat_json["items"][0]["id"], lib_id);

        // Guest can list non-empty catalog playlists
        let pls_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/requests/catalog/playlists")
                    .header(header::COOKIE, format!("session_token={guest_token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(pls_res.status(), StatusCode::OK);
        let pls_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(pls_res.into_body(), 64 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(pls_json["playlists"][0]["name"], "Party Hits");

        // 1-click catalog request inserts an instant cached music_request
        let req_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(format!("/api/requests/catalog/{lib_id}/request"))
                    .header(header::HOST, "localhost:8000")
                    .header(header::ORIGIN, "http://localhost:8000")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, format!("session_token={guest_token}"))
                    .body(Body::from(json!({ "dedication": "Turn it up!" }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(req_res.status(), StatusCode::OK);
        let req_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(req_res.into_body(), 64 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(req_json["reused_from_library"], true);

        // Duplicate request of same track is rejected with 409 Conflict (default duplicate window)
        let dup_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(format!("/api/requests/catalog/{lib_id}/request"))
                    .header(header::HOST, "localhost:8000")
                    .header(header::ORIGIN, "http://localhost:8000")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, format!("session_token={guest_token}"))
                    .body(Body::from(json!({}).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(dup_res.status(), StatusCode::CONFLICT);

        // Admin disables public_guest_library_browse -> guest gets 403, admin still gets 200
        let _ = app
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
                        json!({ "public_guest_library_browse": false }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();

        let guest_403 = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/requests/catalog")
                    .header(header::COOKIE, format!("session_token={guest_token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(guest_403.status(), StatusCode::FORBIDDEN);

        // Banned guest also blocked even after re-enabling
        let guest_id: i64 =
            sqlx::query_scalar("SELECT id FROM users WHERE username = 'guest_fan'")
                .fetch_one(&state.db)
                .await
                .unwrap();
        let _ = crate::security::auth::create_manual_ban(
            &state.db,
            Some(guest_id),
            None,
            "spam",
            60,
        )
        .await
        .unwrap();
        let _ = app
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
                        json!({ "public_guest_library_browse": true }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let banned_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(format!("/api/requests/catalog/{lib_id}/request"))
                    .header(header::HOST, "localhost:8000")
                    .header(header::ORIGIN, "http://localhost:8000")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, format!("session_token={guest_token}"))
                    .body(Body::from(json!({}).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(banned_res.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn guest_favorites_toggle_list_and_ownership_delete_work() {
        let (app, state, _dir, admin_token, guest_token, _admin_id) = setup_test_env().await;
        state.rate_limiter.set_max_requests(100);

        let lib_id = sqlx::query(
            "INSERT INTO media_library (title, artist, mp3_path, duration_seconds, thumbnail_url, source_type) \
             VALUES ('Starboy', 'The Weeknd', '/tmp/starboy.mp3', 230.0, 'https://example.com/s.jpg', 'download')",
        )
        .execute(&state.db)
        .await
        .unwrap()
        .last_insert_rowid();

        let req_id = sqlx::query(
            "INSERT INTO music_requests (title, artist, status, source_type, library_id) \
             VALUES ('Starboy', 'The Weeknd', 'playing', 'text_request', ?)",
        )
        .bind(lib_id)
        .execute(&state.db)
        .await
        .unwrap()
        .last_insert_rowid();

        // Guest toggles favorite on the currently playing request
        let toggle_on = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/requests/favorites/toggle")
                    .header(header::HOST, "localhost:8000")
                    .header(header::ORIGIN, "http://localhost:8000")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, format!("session_token={guest_token}"))
                    .body(Body::from(json!({ "request_id": req_id }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(toggle_on.status(), StatusCode::OK);
        let toggle_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(toggle_on.into_body(), 64 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(toggle_json["favorited"], true);
        let fav_id = toggle_json["favorite_id"].as_i64().unwrap();

        // /api/requests/now-playing reflects user_favorited = true for guest
        let np_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/requests/now-playing")
                    .header(header::COOKIE, format!("session_token={guest_token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let np_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(np_res.into_body(), 64 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(np_json["user_favorited"], true);

        // Another user (admin) cannot delete guest's favorite
        let other_del = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::DELETE)
                    .uri(format!("/api/requests/favorites/{fav_id}"))
                    .header(header::HOST, "localhost:8000")
                    .header(header::ORIGIN, "http://localhost:8000")
                    .header(header::COOKIE, format!("session_token={admin_token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(other_del.status(), StatusCode::NOT_FOUND);

        // Guest lists favorites and deletes their own
        let list_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/requests/favorites")
                    .header(header::COOKIE, format!("session_token={guest_token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let list_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(list_res.into_body(), 64 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(list_json["items"].as_array().unwrap().len(), 1);
        assert_eq!(list_json["items"][0]["can_instant_request"], true);

        let own_del = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::DELETE)
                    .uri(format!("/api/requests/favorites/{fav_id}"))
                    .header(header::HOST, "localhost:8000")
                    .header(header::ORIGIN, "http://localhost:8000")
                    .header(header::COOKIE, format!("session_token={guest_token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(own_del.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn public_theme_and_dynamic_pwa_manifest_reflect_venue_branding() {
        let (app, state, _dir, admin_token, _guest_token, _admin_id) = setup_test_env().await;
        state.rate_limiter.set_max_requests(100);

        let _ = app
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
                            "venue_name": "Neon Lounge",
                            "accent_color": "#a855f7"
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();

        let theme_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/public/theme")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(theme_res.status(), StatusCode::OK);
        let theme_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(theme_res.into_body(), 64 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(theme_json["venue_name"], "Neon Lounge");
        assert_eq!(theme_json["accent_color"], "#a855f7");

        let man_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/manifest.webmanifest")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(man_res.status(), StatusCode::OK);
        assert!(man_res
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .contains("application/manifest+json"));
        let man_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(man_res.into_body(), 64 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(man_json["name"], "Neon Lounge — Music Requests");
        assert_eq!(man_json["short_name"], "Neon Lounge");
        assert_eq!(man_json["theme_color"], "#a855f7");
    }

    #[tokio::test]
    async fn reactions_and_favorites_enforce_bans_and_private_catalog_flag() {
        let (app, state, _dir, admin_token, guest_token, _admin_id) = setup_test_env().await;
        state.rate_limiter.set_max_requests(100);

        let guest_id: i64 = sqlx::query_scalar("SELECT id FROM users WHERE username = 'guest_fan'")
            .fetch_one(&state.db)
            .await
            .unwrap();

        let lib_id = sqlx::query(
            "INSERT INTO media_library (title, artist, mp3_path, duration_seconds, source_type) \
             VALUES ('Secret Track', 'Private Artist', 'secret.mp3', 200.0, 'upload')",
        )
        .execute(&state.db)
        .await
        .unwrap()
        .last_insert_rowid();

        let playing_id = sqlx::query(
            "INSERT INTO music_requests (title, artist, status, source_type, library_id) \
             VALUES ('On Air Song', 'Live Band', 'playing', 'text_request', ?)",
        )
        .bind(lib_id)
        .execute(&state.db)
        .await
        .unwrap()
        .last_insert_rowid();

        // Disable public_guest_library_browse
        let _ = app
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
                        json!({ "public_guest_library_browse": false }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();

        // Guest cannot probe/bookmark arbitrary media_library_id while catalog browsing is disabled
        let probe_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/requests/favorites/toggle")
                    .header(header::HOST, "localhost:8000")
                    .header(header::ORIGIN, "http://localhost:8000")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, format!("session_token={guest_token}"))
                    .body(Body::from(json!({ "media_library_id": lib_id }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(probe_res.status(), StatusCode::FORBIDDEN);

        // Guest CAN bookmark the currently playing track by request_id, and can_instant_request
        // degrades cleanly to false while catalog browsing is disabled
        let ok_fav = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/requests/favorites/toggle")
                    .header(header::HOST, "localhost:8000")
                    .header(header::ORIGIN, "http://localhost:8000")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, format!("session_token={guest_token}"))
                    .body(Body::from(json!({ "request_id": playing_id }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok_fav.status(), StatusCode::OK);

        let favs_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/requests/favorites")
                    .header(header::COOKIE, format!("session_token={guest_token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let favs_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(favs_res.into_body(), 64 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(favs_json["items"][0]["can_instant_request"], false);

        // Ban the guest -> reactions and favorite toggles must both return 403 Forbidden
        let _ = crate::security::auth::create_manual_ban(
            &state.db,
            Some(guest_id),
            None,
            "Spam",
            60,
        )
        .await
        .unwrap();

        let react_res = app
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
        assert_eq!(react_res.status(), StatusCode::FORBIDDEN);

        let fav_banned = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/requests/favorites/toggle")
                    .header(header::HOST, "localhost:8000")
                    .header(header::ORIGIN, "http://localhost:8000")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, format!("session_token={guest_token}"))
                    .body(Body::from(json!({ "request_id": playing_id }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(fav_banned.status(), StatusCode::FORBIDDEN);
    }
}
