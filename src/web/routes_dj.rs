//! DJ live microphone streaming page, status API, and WebSocket-to-VBAN bridge.
//!
//! Mirrors `web/routes_dj.py`.

use axum::{
    extract::{
        ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade},
        ConnectInfo, State,
    },
    http::HeaderMap,
    response::{Html, Response},
    routing::get,
    Json, Router,
};
use minijinja::context;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::Arc;
use tracing::{error, info};

use crate::security::rbac::{has_permission, AuthenticatedUser};
use crate::vban_engine::build_vban_header;
use crate::web::app::{peer_ip_from_opt, ApiError, AppState};

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/dj", get(dj_page))
        .route("/api/dj/status", get(dj_status))
        .route("/ws/dj", get(dj_websocket))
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
    let sr_byte: u8 = 3; // 48000 Hz index in VBAN spec

    while let Some(msg_res) = socket.recv().await {
        match msg_res {
            Ok(Message::Binary(mut data)) => {
                if data.is_empty() {
                    continue;
                }
                if data.len() < 1024 {
                    data.resize(1024, 0);
                }

                let num_samples = ((data.len() / 4).saturating_sub(1)) as u8;
                let header = build_vban_header(
                    sr_byte,
                    num_samples,
                    1,
                    1,
                    stream_name,
                    frame_counter,
                );

                let mut packet = Vec::with_capacity(28 + data.len());
                packet.extend_from_slice(&header);
                packet.extend_from_slice(&data);

                let routes = state.vban.get_routes();
                let mut destinations = HashSet::new();
                for dest_list in routes.into_values() {
                    for dest in dest_list {
                        if dest.active {
                            destinations.insert(dest.dest_ip);
                        }
                    }
                }
                if destinations.is_empty() {
                    destinations.insert("127.0.0.1".to_string());
                }

                for dest_ip in destinations {
                    if let Ok(ip) = dest_ip.parse::<IpAddr>() {
                        let _ = udp_sock.send_to(&packet, SocketAddr::new(ip, udp_port));
                    }
                }

                frame_counter = frame_counter.wrapping_add(1);
            }
            Ok(Message::Close(_)) => break,
            Ok(_) => {}
            Err(err) => {
                error!("DJ WebSocket error: {err}");
                break;
            }
        }
    }

    *state.active_dj.lock().expect("active_dj lock poisoned") = None;
    info!("🎤 DJ '{}' disconnected; live mic stream ended.", user.username);
}
