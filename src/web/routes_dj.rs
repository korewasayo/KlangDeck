//! DJ live microphone streaming page, status API, and WebSocket-to-VBAN bridge.

use axum::{
    body::Body,
    extract::{
        ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade},
        ConnectInfo, Request, State,
    },
    http::{header, HeaderMap, StatusCode},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::get,
    Json, Router,
};
use minijinja::context;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::Arc;
use tracing::{error, info, warn};

use crate::security::rbac::{has_permission, AuthenticatedUser};
use crate::vban_engine::{build_vban_header, sample_rate_to_vban_sr, VBAN_HEADER_LEN};
use crate::web::app::{origin_matches_host, peer_ip_from_opt, ApiError, AppState};
use crate::webhooks::{spawn_webhook_dispatch, WebhookNotification};

const STEREO_S16LE_FRAME_BYTES: usize = 4;
const MAX_VBAN_SAMPLES_PER_PACKET: usize = 256;
const MAX_VBAN_PCM_BYTES: usize = MAX_VBAN_SAMPLES_PER_PACKET * STEREO_S16LE_FRAME_BYTES;
const MAX_WS_PCM_BYTES: usize = 64 * 1024;

pub fn router() -> Router<Arc<AppState>> {
    let ws_router = Router::new()
        .route("/ws/dj", get(dj_websocket))
        .layer(middleware::from_fn(require_same_origin_ws));

    Router::new()
        .route("/dj", get(dj_page))
        .route("/api/dj/status", get(dj_status))
        .merge(ws_router)
}

async fn require_same_origin_ws(req: Request<Body>, next: Next) -> Response {
    let host = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let origin = req
        .headers()
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok());

    let allowed = origin.is_some_and(|orig| origin_matches_host(orig, host));
    if !allowed {
        return (
            StatusCode::FORBIDDEN,
            "Forbidden: invalid WebSocket origin.",
        )
            .into_response();
    }

    next.run(req).await
}

async fn dj_page(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
) -> Result<Html<String>, ApiError> {
    let user = state
        .require_permission(&headers, peer_ip_from_opt(connect_info), "live_mic")
        .await?;

    state.render_template(
        "dj_live.html",
        context!(
            user => user,
            stream_name => state.config.dj_stream_name,
            sample_rate => state.config.dj_sample_rate,
        ),
    )
}

async fn dj_status(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    state
        .require_permission(&headers, peer_ip_from_opt(connect_info), "live_mic")
        .await?;

    let guard = state.active_dj.lock().expect("active_dj lock poisoned");
    if let Some(ref dj) = *guard {
        Ok(Json(json!({
            "is_live": true,
            "dj_username": dj.username,
            "stream_name": state.config.dj_stream_name,
        })))
    } else {
        Ok(Json(json!({ "is_live": false })))
    }
}

async fn dj_websocket(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    let user = match state
        .current_user(&headers, peer_ip_from_opt(connect_info))
        .await
    {
        Ok(Some(u)) if has_permission(&u.role, "live_mic") => Some(u),
        _ => None,
    };

    ws.on_upgrade(move |socket| handle_dj_socket(socket, state, user))
}

async fn handle_dj_socket(
    mut socket: WebSocket,
    state: Arc<AppState>,
    maybe_user: Option<AuthenticatedUser>,
) {
    let Some(user) = maybe_user else {
        let _ = socket
            .send(Message::Close(Some(CloseFrame {
                code: 4401,
                reason: "Authentication required".into(),
            })))
            .await;
        return;
    };

    // Single active DJ lock check (drop guard before any `.await`)
    let conflict_reason = {
        let mut guard = state.active_dj.lock().expect("active_dj lock poisoned");
        if let Some(ref existing) = *guard {
            Some(format!("Another DJ ({}) is already live", existing.username))
        } else {
            *guard = Some(user.clone());
            None
        }
    };

    if let Some(reason) = conflict_reason {
        let _ = socket
            .send(Message::Close(Some(CloseFrame {
                code: 4409,
                reason: reason.into(),
            })))
            .await;
        return;
    }

    info!("🎤 DJ '{}' started live mic stream.", user.username);
    spawn_webhook_dispatch(
        state.db.clone(),
        WebhookNotification::DjLive {
            username: user.username.clone(),
        },
    );

    let udp_sock = match UdpSocket::bind("0.0.0.0:0") {
        Ok(s) => s,
        Err(err) => {
            error!("DJ WebSocket failed to bind UDP socket: {err}");
            *state.active_dj.lock().expect("active_dj lock poisoned") = None;
            return;
        }
    };

    let mut frame_counter: u32 = 0;
    let stream_name = &state.config.dj_stream_name;
    let udp_port = state.config.vban_dest_port;
    let sr_byte: u8 = match sample_rate_to_vban_sr(state.config.dj_sample_rate) {
        Some(sr) => sr,
        None => {
            warn!(
                "Unsupported DJ_SAMPLE_RATE={}, falling back to 48000 Hz (VBAN index 3)",
                state.config.dj_sample_rate
            );
            3
        }
    };

    let mut cached_route_version: u64 = 0;
    let mut cached_destinations: Vec<IpAddr> = Vec::new();

    while let Some(msg_res) = socket.recv().await {
        match msg_res {
            Ok(Message::Binary(data)) => {
                if data.len() > MAX_WS_PCM_BYTES {
                    warn!(
                        "Dropping oversized DJ WebSocket audio frame ({} bytes > max {})",
                        data.len(),
                        MAX_WS_PCM_BYTES
                    );
                    continue;
                }

                // Drive music auto-ducking and optionally mix DJ mic directly into the music bus.
                let status = state.player.get_status();
                let music_actively_streaming = status.is_playing && !status.is_paused;
                let mixed_into_music = state
                    .player
                    .mixer()
                    .feed_dj_pcm(&data, music_actively_streaming);
                if mixed_into_music {
                    continue;
                }

                let packets =
                    build_dj_vban_packets(&data, sr_byte, stream_name, &mut frame_counter);
                if packets.is_empty() {
                    continue;
                }

                let current_version = state.vban.routes_version();
                if current_version != cached_route_version {
                    let routes = state.vban.get_routes();
                    let mut dest_set = HashSet::new();
                    for dest_list in routes.into_values() {
                        for dest in dest_list {
                            if dest.active {
                                if let Ok(ip) = dest.dest_ip.parse::<IpAddr>() {
                                    dest_set.insert(ip);
                                }
                            }
                        }
                    }
                    if dest_set.is_empty() {
                        dest_set.insert(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST));
                    }
                    cached_destinations = dest_set.into_iter().collect();
                    cached_route_version = current_version;
                }

                for packet in &packets {
                    for ip in &cached_destinations {
                        let _ = udp_sock.send_to(packet, SocketAddr::new(*ip, udp_port));
                    }
                }
            }
            Ok(Message::Close(_)) => break,
            Ok(_) => {}
            Err(err) => {
                error!("DJ WebSocket error: {err}");
                break;
            }
        }
    }

    state.player.mixer().on_dj_disconnect();
    *state.active_dj.lock().expect("active_dj lock poisoned") = None;
    info!("🎤 DJ '{}' disconnected; live mic stream ended.", user.username);
}

/// Split raw stereo `s16le` PCM into spec-compliant VBAN packets of at most 256 samples (1024 bytes).
fn build_dj_vban_packets(
    pcm: &[u8],
    sr_byte: u8,
    stream_name: &str,
    frame_counter: &mut u32,
) -> Vec<Vec<u8>> {
    let aligned_len = (pcm.len().min(MAX_WS_PCM_BYTES) / STEREO_S16LE_FRAME_BYTES)
        * STEREO_S16LE_FRAME_BYTES;
    if aligned_len == 0 {
        return Vec::new();
    }

    let mut packets = Vec::with_capacity(aligned_len.div_ceil(MAX_VBAN_PCM_BYTES));
    for chunk in pcm[..aligned_len].chunks(MAX_VBAN_PCM_BYTES) {
        let sample_count = chunk.len() / STEREO_S16LE_FRAME_BYTES;
        let num_samples_minus_one = (sample_count - 1) as u8;
        let header = build_vban_header(
            sr_byte,
            num_samples_minus_one,
            1,
            1,
            stream_name,
            *frame_counter,
        );

        let mut packet = Vec::with_capacity(VBAN_HEADER_LEN + chunk.len());
        packet.extend_from_slice(&header);
        packet.extend_from_slice(chunk);
        packets.push(packet);

        *frame_counter = frame_counter.wrapping_add(1);
    }

    packets
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::player::AudioPlayer;
    use crate::config::AppConfig;
    use crate::database::db::connect_in_memory;
    use crate::database::models::init_db;
    use crate::vban_engine::VbanEngine;
    use crate::web::app::create_application;
    use tower::ServiceExt;

    async fn setup_app() -> (Router, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = AppConfig::load();
        cfg.static_dir = dir.path().join("static");
        cfg.templates_dir = dir.path().join("templates");
        let pool = connect_in_memory().await.unwrap();
        init_db(&pool).await.unwrap();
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
        (create_application(state), dir)
    }

    #[test]
    fn origin_matching_handles_schemes_case_and_default_ports() {
        assert!(origin_matches_host("http://localhost:8000", "localhost:8000"));
        assert!(origin_matches_host("https://KlangDeck.Example/", "klangdeck.example"));
        assert!(origin_matches_host("https://example.com", "example.com:443"));
        assert!(origin_matches_host("http://example.com:80", "example.com"));

        assert!(!origin_matches_host("https://evil.example", "localhost:8000"));
        assert!(!origin_matches_host("http://localhost:8000", ""));
        assert!(!origin_matches_host("http://localhost:8000/extra", "localhost:8000"));
        assert!(!origin_matches_host("ws://localhost:8000", "localhost:8000"));
    }

    #[tokio::test]
    async fn ws_dj_rejects_cross_origin_and_missing_origin_before_upgrade() {
        let (app, _dir) = setup_app().await;

        // Cross-origin request is blocked with 403
        let cross_origin = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/ws/dj")
                    .header(header::HOST, "localhost:8000")
                    .header(header::ORIGIN, "https://evil.example")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cross_origin.status(), StatusCode::FORBIDDEN);

        // Missing Origin is blocked with 403
        let missing_origin = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/ws/dj")
                    .header(header::HOST, "localhost:8000")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(missing_origin.status(), StatusCode::FORBIDDEN);

        // Same-origin passes origin check and reaches WebSocketUpgrade extractor (not 403)
        let same_origin = app
            .oneshot(
                Request::builder()
                    .uri("/ws/dj")
                    .header(header::HOST, "localhost:8000")
                    .header(header::ORIGIN, "http://localhost:8000")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_ne!(same_origin.status(), StatusCode::FORBIDDEN);
    }

    #[test]
    fn dj_packetizer_chunks_large_frames_and_sets_configured_sample_rate() {
        let sr_44100 = sample_rate_to_vban_sr(44100).unwrap();
        assert_eq!(sr_44100, 16);

        // Empty or sub-frame (< 4 bytes) produces no packets and does not advance counter
        let mut counter = 5;
        assert!(build_dj_vban_packets(&[], sr_44100, "DJLive", &mut counter).is_empty());
        assert!(build_dj_vban_packets(&[1, 2, 3], sr_44100, "DJLive", &mut counter).is_empty());
        assert_eq!(counter, 5);

        // 512 bytes = 128 stereo s16le samples -> 1 packet with nbc = 127 (no silence padding)
        let small = vec![0xAA; 512];
        let pkts = build_dj_vban_packets(&small, sr_44100, "DJLive", &mut counter);
        assert_eq!(pkts.len(), 1);
        assert_eq!(pkts[0].len(), VBAN_HEADER_LEN + 512);
        assert_eq!(pkts[0][4], 16); // 44.1 kHz
        assert_eq!(pkts[0][5], 127); // 128 samples - 1
        assert_eq!(u32::from_le_bytes(pkts[0][24..28].try_into().unwrap()), 5);
        assert_eq!(counter, 6);

        // 2500 bytes = 625 samples -> 3 packets (256, 256, 113 samples), zero u8 wraparound
        let large = vec![0x55; 2500];
        let pkts = build_dj_vban_packets(&large, sr_44100, "DJLive", &mut counter);
        assert_eq!(pkts.len(), 3);
        assert_eq!(pkts[0].len(), VBAN_HEADER_LEN + 1024);
        assert_eq!(pkts[0][5], 255);
        assert_eq!(u32::from_le_bytes(pkts[0][24..28].try_into().unwrap()), 6);

        assert_eq!(pkts[1].len(), VBAN_HEADER_LEN + 1024);
        assert_eq!(pkts[1][5], 255);
        assert_eq!(u32::from_le_bytes(pkts[1][24..28].try_into().unwrap()), 7);

        assert_eq!(pkts[2].len(), VBAN_HEADER_LEN + 452);
        assert_eq!(pkts[2][5], 112); // 113 samples - 1
        assert_eq!(u32::from_le_bytes(pkts[2][24..28].try_into().unwrap()), 8);
        assert_eq!(counter, 9);
    }
}
