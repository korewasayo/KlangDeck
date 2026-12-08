//! DJ live microphone streaming page, status API, and WebSocket-to-VBAN bridge.

use axum::{
    body::Body,
    extract::{
        ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade},
        ConnectInfo, Query, Request, State,
    },
    http::{header, HeaderMap, StatusCode},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use minijinja::context;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashSet, VecDeque};
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command as TokioCommand;
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tracing::{error, info, warn};

use crate::database::guest::{load_display_config, save_display_config, MAX_TICKER_TEXT_LEN};
use crate::database::models::add_audit_log;
use crate::security::client_ip::get_client_ip;
use crate::security::rbac::{has_permission, AuthenticatedUser};
use crate::vban_engine::{build_vban_header, sample_rate_to_vban_sr, VBAN_HEADER_LEN};
use crate::web::app::{origin_matches_host, peer_ip_from_opt, ApiError, AppState};
use crate::webhooks::{spawn_webhook_dispatch, WebhookNotification};

const STEREO_S16LE_FRAME_BYTES: usize = 4;
const MAX_VBAN_SAMPLES_PER_PACKET: usize = 256;
const MAX_VBAN_PCM_BYTES: usize = MAX_VBAN_SAMPLES_PER_PACKET * STEREO_S16LE_FRAME_BYTES;
const MAX_WS_PCM_BYTES: usize = 64 * 1024;
const MAX_WS_OPUS_BYTES: usize = 256 * 1024;
const MAX_DJ_HANDOVER_QUEUE: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DjCodec {
    Pcm,
    Opus,
}

impl DjCodec {
    pub fn parse(raw: Option<&str>) -> Self {
        match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("opus") | Some("webm") | Some("webm-opus") => Self::Opus,
            _ => Self::Pcm,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pcm => "pcm",
            Self::Opus => "opus",
        }
    }
}

#[derive(Deserialize, Default)]
struct DjWsQuery {
    codec: Option<String>,
}

fn build_opus_decoder_cmd(ffmpeg_path: &str, sample_rate: u32) -> TokioCommand {
    let sr = sample_rate.to_string();
    let mut cmd = TokioCommand::new(ffmpeg_path);
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-fflags",
        "nobuffer",
        "-flags",
        "low_delay",
        "-f",
        "webm",
        "-i",
        "pipe:0",
        "-f",
        "s16le",
        "-acodec",
        "pcm_s16le",
        "-ar",
        &sr,
        "-ac",
        "2",
        "pipe:1",
    ])
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::null())
    .kill_on_drop(true);
    cmd
}

struct DjVbanEmitter {
    udp_sock: UdpSocket,
    stream_name: String,
    udp_port: u16,
    sr_byte: u8,
    frame_counter: u32,
    cached_route_version: u64,
    cached_destinations: Vec<IpAddr>,
}

impl DjVbanEmitter {
    fn new(state: &AppState) -> std::io::Result<Self> {
        let udp_sock = UdpSocket::bind("0.0.0.0:0")?;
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
        Ok(Self {
            udp_sock,
            stream_name: state.runtime_settings_snapshot().dj_stream_name,
            udp_port: state.config.vban_dest_port,
            sr_byte,
            frame_counter: 0,
            cached_route_version: 0,
            cached_destinations: Vec::new(),
        })
    }

    fn emit_pcm(&mut self, state: &AppState, pcm: &[u8]) {
        let status = state.player.get_status();
        let music_actively_streaming = status.is_playing && !status.is_paused;
        if state
            .player
            .mixer()
            .feed_dj_pcm(pcm, music_actively_streaming)
        {
            return;
        }

        if !music_actively_streaming && self.sr_byte == 3 && pcm.len() >= 4 {
            let aligned_len = pcm.len() - (pcm.len() % 4);
            state.player.publish_pcm_tap(&pcm[..aligned_len]);
        }

        let packets =
            build_dj_vban_packets(pcm, self.sr_byte, &self.stream_name, &mut self.frame_counter);
        if packets.is_empty() {
            return;
        }

        let current_version = state.vban.routes_version();
        if current_version != self.cached_route_version {
            let routes = state.vban.get_routes();
            let mut dest_set = HashSet::new();
            for dest_list in routes.into_values() {
                for dest in dest_list {
                    if dest.active && !dest.muted {
                        if let Ok(ip) = dest.dest_ip.parse::<IpAddr>() {
                            dest_set.insert(ip);
                        }
                    }
                }
            }
            if dest_set.is_empty() {
                dest_set.insert(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST));
            }
            self.cached_destinations = dest_set.into_iter().collect();
            self.cached_route_version = current_version;
        }

        for packet in &packets {
            for ip in &self.cached_destinations {
                let _ = self
                    .udp_sock
                    .send_to(packet, SocketAddr::new(*ip, self.udp_port));
            }
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct DjQueueEntryInfo {
    pub user_id: i64,
    pub username: String,
    pub role: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct DjQueueSnapshot {
    pub is_live: bool,
    pub live_user_id: Option<i64>,
    pub live_username: Option<String>,
    pub queue: Vec<DjQueueEntryInfo>,
}

struct LiveDjSlot {
    session_id: u64,
    user: AuthenticatedUser,
    revoke_tx: watch::Sender<bool>,
}

struct QueuedDjSlot {
    session_id: u64,
    user: AuthenticatedUser,
    promote_tx: oneshot::Sender<watch::Receiver<bool>>,
}

struct DjCoordinatorInner {
    next_session_id: u64,
    live: Option<LiveDjSlot>,
    queue: VecDeque<QueuedDjSlot>,
}

pub enum DjJoinOutcome {
    Live {
        session_id: u64,
        revoke_rx: watch::Receiver<bool>,
    },
    Queued {
        session_id: u64,
        position: usize,
        promote_rx: oneshot::Receiver<watch::Receiver<bool>>,
    },
    Rejected(String),
}

/// Coordinates a live DJ slot with a FIFO handover queue so multiple DJs can
/// wait in line, pass the mic smoothly, or perform admin handovers.
pub struct DjCoordinator {
    inner: Mutex<DjCoordinatorInner>,
    updates_tx: broadcast::Sender<DjQueueSnapshot>,
}

impl DjCoordinator {
    pub fn new() -> Self {
        let (updates_tx, _) = broadcast::channel(32);
        Self {
            inner: Mutex::new(DjCoordinatorInner {
                next_session_id: 1,
                live: None,
                queue: VecDeque::new(),
            }),
            updates_tx,
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<DjQueueSnapshot> {
        self.updates_tx.subscribe()
    }

    pub fn snapshot(&self) -> DjQueueSnapshot {
        let guard = self.inner.lock().expect("dj_coordinator lock poisoned");
        Self::snapshot_locked(&guard)
    }

    fn snapshot_locked(inner: &DjCoordinatorInner) -> DjQueueSnapshot {
        DjQueueSnapshot {
            is_live: inner.live.is_some(),
            live_user_id: inner.live.as_ref().map(|l| l.user.id),
            live_username: inner.live.as_ref().map(|l| l.user.username.clone()),
            queue: inner
                .queue
                .iter()
                .map(|q| DjQueueEntryInfo {
                    user_id: q.user.id,
                    username: q.user.username.clone(),
                    role: q.user.role.clone(),
                })
                .collect(),
        }
    }

    fn broadcast_locked(&self, inner: &DjCoordinatorInner) {
        let _ = self.updates_tx.send(Self::snapshot_locked(inner));
    }

    pub fn join(
        &self,
        user: AuthenticatedUser,
        active_dj: &Mutex<Option<AuthenticatedUser>>,
    ) -> DjJoinOutcome {
        let mut guard = self.inner.lock().expect("dj_coordinator lock poisoned");
        let session_id = guard.next_session_id;
        guard.next_session_id = guard.next_session_id.saturating_add(1);

        if guard.live.is_none() {
            let (revoke_tx, revoke_rx) = watch::channel(false);
            *active_dj.lock().expect("active_dj lock poisoned") = Some(user.clone());
            guard.live = Some(LiveDjSlot {
                session_id,
                user,
                revoke_tx,
            });
            self.broadcast_locked(&guard);
            return DjJoinOutcome::Live {
                session_id,
                revoke_rx,
            };
        }

        if guard
            .live
            .as_ref()
            .is_some_and(|l| l.user.id == user.id)
        {
            return DjJoinOutcome::Rejected(
                "You already have an active live DJ session open.".to_string(),
            );
        }
        if guard.queue.iter().any(|q| q.user.id == user.id) {
            return DjJoinOutcome::Rejected(
                "You are already waiting in the DJ handover queue.".to_string(),
            );
        }
        if guard.queue.len() >= MAX_DJ_HANDOVER_QUEUE {
            return DjJoinOutcome::Rejected(
                "DJ handover queue is full. Please try again shortly.".to_string(),
            );
        }

        let (promote_tx, promote_rx) = oneshot::channel();
        guard.queue.push_back(QueuedDjSlot {
            session_id,
            user,
            promote_tx,
        });
        let position = guard.queue.len();
        self.broadcast_locked(&guard);
        DjJoinOutcome::Queued {
            session_id,
            position,
            promote_rx,
        }
    }

    /// Remove a queued DJ who disconnected before being promoted.
    #[cfg(test)]
    pub fn cancel_waiter(&self, session_id: u64) {
        let mut guard = self.inner.lock().expect("dj_coordinator lock poisoned");
        let before = guard.queue.len();
        guard.queue.retain(|q| q.session_id != session_id);
        if guard.queue.len() != before {
            self.broadcast_locked(&guard);
        }
    }

    /// Clean up a queued DJ connection that aborted or errored before entering
    /// the live loop. If this session was already promoted to live right before
    /// disconnecting, release the live slot and promote the next waiter instead
    /// of leaking `live` / `active_dj`.
    pub fn abandon_waiter(
        &self,
        session_id: u64,
        active_dj: &Mutex<Option<AuthenticatedUser>>,
    ) -> Option<String> {
        let mut guard = self.inner.lock().expect("dj_coordinator lock poisoned");
        let before = guard.queue.len();
        guard.queue.retain(|q| q.session_id != session_id);
        if guard.queue.len() != before {
            self.broadcast_locked(&guard);
            return None;
        }
        if guard
            .live
            .as_ref()
            .is_some_and(|l| l.session_id == session_id)
        {
            guard.live = None;
            let promoted = self.promote_next_locked(&mut guard, active_dj);
            self.broadcast_locked(&guard);
            return promoted;
        }
        None
    }

    /// Promote the next live waiter (or `target_user_id` if specified), revoking
    /// the current live DJ if one is active. Returns the promoted DJ's username.
    #[cfg(test)]
    pub fn handover(
        &self,
        target_user_id: Option<i64>,
        active_dj: &Mutex<Option<AuthenticatedUser>>,
    ) -> Result<Option<String>, String> {
        let mut guard = self.inner.lock().expect("dj_coordinator lock poisoned");
        self.handover_locked(&mut guard, target_user_id, active_dj)
    }

    /// Same as `handover`, but verifies atomically under lock that `session_id`
    /// is still the active live DJ so a stale/revoked WebSocket cannot kick a
    /// newly promoted DJ.
    pub fn handover_for_session(
        &self,
        session_id: u64,
        target_user_id: Option<i64>,
        active_dj: &Mutex<Option<AuthenticatedUser>>,
    ) -> Result<Option<String>, String> {
        let mut guard = self.inner.lock().expect("dj_coordinator lock poisoned");
        if guard
            .live
            .as_ref()
            .is_none_or(|l| l.session_id != session_id)
        {
            return Err("Your DJ session is no longer live.".to_string());
        }
        self.handover_locked(&mut guard, target_user_id, active_dj)
    }

    /// Same as `handover`, but for non-admin HTTP callers enforces atomically
    /// under lock that `required_owner_user_id` still owns the live slot.
    pub fn handover_checked_user(
        &self,
        required_owner_user_id: Option<i64>,
        target_user_id: Option<i64>,
        active_dj: &Mutex<Option<AuthenticatedUser>>,
    ) -> Result<Option<String>, (StatusCode, String)> {
        let mut guard = self.inner.lock().expect("dj_coordinator lock poisoned");
        if let Some(owner_uid) = required_owner_user_id {
            if guard.live.as_ref().is_none_or(|l| l.user.id != owner_uid) {
                return Err((
                    StatusCode::FORBIDDEN,
                    "Only the active DJ or an administrator can trigger mic handover".to_string(),
                ));
            }
        }
        self.handover_locked(&mut guard, target_user_id, active_dj)
            .map_err(|msg| (StatusCode::BAD_REQUEST, msg))
    }

    fn handover_locked(
        &self,
        guard: &mut DjCoordinatorInner,
        target_user_id: Option<i64>,
        active_dj: &Mutex<Option<AuthenticatedUser>>,
    ) -> Result<Option<String>, String> {
        if guard.live.is_none() {
            return Err("No DJ is currently live.".to_string());
        }

        // Prune any waiters whose promotion receiver has already been dropped
        // so we don't revoke the live DJ for a dead queue entry.
        let before_prune = guard.queue.len();
        guard.queue.retain(|q| !q.promote_tx.is_closed());
        if guard.queue.len() != before_prune {
            self.broadcast_locked(guard);
        }

        let target_idx = match target_user_id {
            Some(uid) => Some(
                guard
                    .queue
                    .iter()
                    .position(|q| q.user.id == uid)
                    .ok_or_else(|| "Target DJ is not in the handover queue.".to_string())?,
            ),
            None => {
                if guard.queue.is_empty() {
                    return Err("No DJ is waiting in the handover queue.".to_string());
                }
                None
            }
        };

        if let Some(prev) = guard.live.take() {
            let _ = prev.revoke_tx.send(true);
        }

        let promoted = match target_idx {
            Some(idx) => {
                let res = self.promote_at_locked(guard, idx, active_dj);
                if res.is_none() && guard.live.is_none() {
                    *active_dj.lock().expect("active_dj lock poisoned") = None;
                }
                res
            }
            None => self.promote_next_locked(guard, active_dj),
        };
        self.broadcast_locked(guard);
        Ok(promoted)
    }

    /// Release the live slot when the live DJ disconnects (only if `session_id` still owns it)
    /// and automatically promote the next waiting DJ if any.
    pub fn release_live(
        &self,
        session_id: u64,
        active_dj: &Mutex<Option<AuthenticatedUser>>,
    ) -> Option<String> {
        self.release_live_checked(session_id, active_dj).1
    }

    /// Like `release_live`, but also reports whether `session_id` still owned the
    /// live slot so a previously revoked DJ does not reset the new DJ's mixer state.
    pub fn release_live_checked(
        &self,
        session_id: u64,
        active_dj: &Mutex<Option<AuthenticatedUser>>,
    ) -> (bool, Option<String>) {
        let mut guard = self.inner.lock().expect("dj_coordinator lock poisoned");
        if guard.live.as_ref().is_none_or(|l| l.session_id != session_id) {
            return (false, None);
        }
        guard.live = None;
        let promoted = self.promote_next_locked(&mut guard, active_dj);
        self.broadcast_locked(&guard);
        (true, promoted)
    }

    fn promote_next_locked(
        &self,
        guard: &mut DjCoordinatorInner,
        active_dj: &Mutex<Option<AuthenticatedUser>>,
    ) -> Option<String> {
        while !guard.queue.is_empty() {
            if let Some(name) = self.promote_at_locked(guard, 0, active_dj) {
                return Some(name);
            }
        }
        *active_dj.lock().expect("active_dj lock poisoned") = None;
        None
    }

    fn promote_at_locked(
        &self,
        guard: &mut DjCoordinatorInner,
        index: usize,
        active_dj: &Mutex<Option<AuthenticatedUser>>,
    ) -> Option<String> {
        let waiter = guard.queue.remove(index)?;
        let (revoke_tx, revoke_rx) = watch::channel(false);
        let username = waiter.user.username.clone();
        if waiter.promote_tx.send(revoke_rx).is_ok() {
            *active_dj.lock().expect("active_dj lock poisoned") = Some(waiter.user.clone());
            guard.live = Some(LiveDjSlot {
                session_id: waiter.session_id,
                user: waiter.user,
                revoke_tx,
            });
            Some(username)
        } else {
            None
        }
    }
}

pub fn router() -> Router<Arc<AppState>> {
    let ws_router = Router::new()
        .route("/ws/dj", get(dj_websocket))
        .layer(middleware::from_fn(require_same_origin_ws));

    Router::new()
        .route("/dj", get(dj_page))
        .route("/api/dj/status", get(dj_status))
        .route("/api/dj/handover", post(dj_handover))
        .route("/api/dj/talkover", post(dj_talkover))
        .route("/api/dj/announcement", post(dj_announcement))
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
            stream_name => state.runtime_settings_snapshot().dj_stream_name,
            sample_rate => state.config.dj_sample_rate,
        ),
    )
}

#[derive(Deserialize, Default)]
struct DjHandoverPayload {
    target_user_id: Option<i64>,
}

async fn dj_status(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    state
        .require_permission(&headers, peer_ip_from_opt(connect_info), "live_mic")
        .await?;

    let snap = state.dj_coordinator.snapshot();
    let display = load_display_config(&state.db).await;
    Ok(Json(json!({
        "is_live": snap.is_live,
        "dj_username": snap.live_username,
        "dj_user_id": snap.live_user_id,
        "stream_name": state.runtime_settings_snapshot().dj_stream_name,
        "queue": snap.queue,
        "queue_len": snap.queue.len(),
        "talkover_active": state.player.mixer().manual_talkover(),
        "listeners": state.live_stream.listener_count(),
        "icecast_state": state.icecast.status().state,
        "ticker_text": display.ticker_text,
    })))
}

async fn dj_handover(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    payload: Option<Json<DjHandoverPayload>>,
) -> Result<Json<Value>, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let user = state
        .require_permission(&headers, peer, "live_mic")
        .await?;

    let is_admin = has_permission(&user.role, "manage_users");
    let required_owner = if is_admin { None } else { Some(user.id) };

    let target_uid = payload.and_then(|Json(p)| p.target_user_id);
    let promoted = state
        .dj_coordinator
        .handover_checked_user(required_owner, target_uid, &state.active_dj)
        .map_err(|(status, msg)| match status {
            StatusCode::FORBIDDEN => ApiError::forbidden(msg),
            _ => ApiError::bad_request(msg),
        })?;

    let ip = get_client_ip(peer, &headers);
    let detail = format!(
        "DJ handover triggered by '{}' -> next DJ: {}",
        user.username,
        promoted.as_deref().unwrap_or("none")
    );
    let _ = add_audit_log(
        &state.db,
        Some(user.id),
        "dj_handover",
        Some(&detail),
        Some(&ip),
        Some("media"),
        Some("POST"),
        Some("/api/dj/handover"),
        None,
    )
    .await;

    state.player.mixer().on_dj_disconnect();
    state.emit_event(crate::web::app::AppEvent::PlayerUpdated);

    Ok(Json(json!({
        "status": "success",
        "promoted_username": promoted,
    })))
}

#[derive(Deserialize, Default)]
struct DjTalkoverPayload {
    active: Option<bool>,
}

async fn dj_talkover(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    payload: Option<Json<DjTalkoverPayload>>,
) -> Result<Json<Value>, ApiError> {
    let user = state
        .require_permission(&headers, peer_ip_from_opt(connect_info), "live_mic")
        .await?;

    let snap = state.dj_coordinator.snapshot();
    let is_admin = has_permission(&user.role, "manage_users");
    if let Some(live_uid) = snap.live_user_id {
        if live_uid != user.id && !is_admin {
            return Err(ApiError::forbidden(
                "Only the currently live DJ or an administrator can toggle Talkover while a DJ is on air.",
            ));
        }
    }

    let next_state = match payload.and_then(|Json(p)| p.active) {
        Some(v) => v,
        None => !state.player.mixer().manual_talkover(),
    };
    let active = state.player.mixer().set_manual_talkover(next_state);
    Ok(Json(json!({
        "status": "success",
        "talkover_active": active,
    })))
}

#[derive(Deserialize)]
struct DjAnnouncementPayload {
    #[serde(default)]
    message: String,
}

async fn dj_announcement(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Json(payload): Json<DjAnnouncementPayload>,
) -> Result<Json<Value>, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let user = state
        .require_permission(&headers, peer, "live_mic")
        .await?;

    let cleaned: String = payload
        .message
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .to_string();
    if cleaned.chars().count() > MAX_TICKER_TEXT_LEN {
        return Err(ApiError::bad_request(format!(
            "Announcement must be at most {MAX_TICKER_TEXT_LEN} characters"
        )));
    }

    let mut cfg = load_display_config(&state.db).await;
    cfg.ticker_text = cleaned.clone();
    let normalized = cfg.normalized();
    save_display_config(&state.db, &normalized)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;

    let ip = get_client_ip(peer, &headers);
    let detail = if normalized.ticker_text.is_empty() {
        "Cleared live TV ticker announcement from DJ console".to_string()
    } else {
        format!("Updated live TV ticker announcement: {}", normalized.ticker_text)
    };
    let _ = add_audit_log(
        &state.db,
        Some(user.id),
        "dj_announcement",
        Some(&detail),
        Some(&ip),
        Some("media"),
        Some("POST"),
        Some("/api/dj/announcement"),
        None,
    )
    .await;

    state.emit_event(crate::web::app::AppEvent::DisplayUpdated);

    Ok(Json(json!({
        "status": "success",
        "ticker_text": normalized.ticker_text,
    })))
}

fn format_dj_state_message(snap: &DjQueueSnapshot, user_id: i64, is_live_self: bool) -> String {
    let position = snap
        .queue
        .iter()
        .position(|q| q.user_id == user_id)
        .map(|i| i + 1);
    json!({
        "type": "dj_state",
        "state": if is_live_self { "live" } else { "queued" },
        "position": position,
        "live_dj": snap.live_username,
        "live_user_id": snap.live_user_id,
        "queue": snap.queue,
    })
    .to_string()
}

async fn dj_websocket(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Query(query): Query<DjWsQuery>,
    ws: WebSocketUpgrade,
) -> Response {
    let user = match state
        .current_user(&headers, peer_ip_from_opt(connect_info))
        .await
    {
        Ok(Some(u)) if has_permission(&u.role, "live_mic") => Some(u),
        _ => None,
    };
    let codec = DjCodec::parse(query.codec.as_deref());

    ws.on_upgrade(move |socket| handle_dj_socket(socket, state, user, codec))
}

async fn handle_dj_socket(
    mut socket: WebSocket,
    state: Arc<AppState>,
    maybe_user: Option<AuthenticatedUser>,
    requested_codec: DjCodec,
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

    let mut updates_rx = state.dj_coordinator.subscribe();
    let (session_id, mut revoke_rx) = match state.dj_coordinator.join(user.clone(), &state.active_dj)
    {
        DjJoinOutcome::Live {
            session_id,
            revoke_rx,
        } => (session_id, revoke_rx),
        DjJoinOutcome::Rejected(reason) => {
            let _ = socket
                .send(Message::Close(Some(CloseFrame {
                    code: 4409,
                    reason: reason.into(),
                })))
                .await;
            return;
        }
        DjJoinOutcome::Queued {
            session_id,
            position,
            mut promote_rx,
        } => {
            info!(
                "🎤 DJ '{}' joined handover queue at position #{position}.",
                user.username
            );
            let initial_snap = state.dj_coordinator.snapshot();
            if initial_snap.live_user_id != Some(user.id)
                && socket
                    .send(Message::Text(format_dj_state_message(
                        &initial_snap,
                        user.id,
                        false,
                    )))
                    .await
                    .is_err()
            {
                state
                    .dj_coordinator
                    .abandon_waiter(session_id, &state.active_dj);
                return;
            }

            let promoted_revoke_rx = loop {
                tokio::select! {
                    promoted = &mut promote_rx => {
                        match promoted {
                            Ok(rx) => break Some(rx),
                            Err(_) => break None,
                        }
                    }
                    upd = updates_rx.recv() => {
                        if let Ok(snap) = upd {
                            // If this broadcast reflects our own promotion, let `promote_rx`
                            // exit the wait loop so the Opus decoder is initialized before
                            // notifying the browser to start streaming audio.
                            if snap.live_user_id == Some(user.id) {
                                continue;
                            }
                            if socket
                                .send(Message::Text(format_dj_state_message(&snap, user.id, false)))
                                .await
                                .is_err()
                            {
                                state
                                    .dj_coordinator
                                    .abandon_waiter(session_id, &state.active_dj);
                                return;
                            }
                        }
                    }
                    msg = socket.recv() => {
                        match msg {
                            Some(Ok(Message::Close(_))) | None | Some(Err(_)) => {
                                state
                                    .dj_coordinator
                                    .abandon_waiter(session_id, &state.active_dj);
                                return;
                            }
                            Some(Ok(_)) => {}
                        }
                    }
                }
            };

            match promoted_revoke_rx {
                Some(rx) => (session_id, rx),
                None => {
                    state
                        .dj_coordinator
                        .abandon_waiter(session_id, &state.active_dj);
                    return;
                }
            }
        }
    };

    info!(
        "🎤 DJ '{}' started live mic stream (codec={}).",
        user.username,
        requested_codec.as_str()
    );
    state.emit_event(crate::web::app::AppEvent::PlayerUpdated);
    spawn_webhook_dispatch(
        state.db.clone(),
        WebhookNotification::DjLive {
            username: user.username.clone(),
        },
    );

    let mut emitter = match DjVbanEmitter::new(&state) {
        Ok(e) => e,
        Err(err) => {
            error!("DJ WebSocket failed to bind UDP socket: {err}");
            state.dj_coordinator.release_live(session_id, &state.active_dj);
            return;
        }
    };

    // Optional streaming WebM/Opus -> PCM decoder backed by ffmpeg.
    // Writes are decoupled through a bounded channel so FFmpeg backpressure
    // never blocks WebSocket control frames or mic handover revocations.
    let mut active_codec = requested_codec;
    let mut opus_tx: Option<mpsc::Sender<Vec<u8>>> = None;
    let mut opus_child: Option<tokio::process::Child> = None;
    let mut opus_writer_task: Option<tokio::task::JoinHandle<()>> = None;
    let mut opus_reader_task: Option<tokio::task::JoinHandle<()>> = None;

    if active_codec == DjCodec::Opus {
        match build_opus_decoder_cmd(&state.config.ffmpeg_path, state.config.dj_sample_rate).spawn()
        {
            Ok(mut child) => {
                let stdin = child.stdin.take();
                let stdout = child.stdout.take();
                if let (Some(mut stdin), Some(mut stdout)) = (stdin, stdout) {
                    let state_bg = Arc::clone(&state);
                    let mut bg_emitter = match DjVbanEmitter::new(&state) {
                        Ok(e) => e,
                        Err(err) => {
                            error!("Failed creating Opus emitter socket: {err}");
                            state.dj_coordinator.release_live(session_id, &state.active_dj);
                            return;
                        }
                    };
                    let (tx, mut rx) = mpsc::channel::<Vec<u8>>(32);
                    opus_tx = Some(tx);
                    opus_child = Some(child);
                    opus_writer_task = Some(tokio::spawn(async move {
                        while let Some(chunk) = rx.recv().await {
                            if stdin.write_all(&chunk).await.is_err() {
                                break;
                            }
                        }
                        let _ = stdin.shutdown().await;
                    }));
                    opus_reader_task = Some(tokio::spawn(async move {
                        let mut buf = [0u8; MAX_VBAN_PCM_BYTES];
                        let mut leftover: Vec<u8> = Vec::with_capacity(MAX_VBAN_PCM_BYTES);
                        loop {
                            match stdout.read(&mut buf).await {
                                Ok(0) => break,
                                Ok(n) => {
                                    leftover.extend_from_slice(&buf[..n]);
                                    let emit_len =
                                        (leftover.len() / STEREO_S16LE_FRAME_BYTES) * STEREO_S16LE_FRAME_BYTES;
                                    if emit_len > 0 {
                                        bg_emitter.emit_pcm(&state_bg, &leftover[..emit_len]);
                                        leftover.drain(..emit_len);
                                    }
                                }
                                Err(_) => break,
                            }
                        }
                    }));
                } else {
                    warn!("FFmpeg Opus decoder pipes unavailable; falling back to PCM");
                    active_codec = DjCodec::Pcm;
                }
            }
            Err(err) => {
                warn!("Failed to spawn FFmpeg Opus decoder ({err}); falling back to PCM");
                active_codec = DjCodec::Pcm;
            }
        }
        if active_codec == DjCodec::Pcm {
            let _ = socket
                .send(Message::Text(
                    json!({
                        "type": "codec_fallback",
                        "codec": "pcm",
                        "reason": "Opus decoder unavailable on server; switched to raw PCM.",
                    })
                    .to_string(),
                ))
                .await;
        }
    }

    let live_snap = state.dj_coordinator.snapshot();
    let _ = socket
        .send(Message::Text(format_dj_state_message(
            &live_snap, user.id, true,
        )))
        .await;

    loop {
        tokio::select! {
            revoked = revoke_rx.changed() => {
                if revoked.is_ok() && *revoke_rx.borrow() {
                    let _ = socket
                        .send(Message::Close(Some(CloseFrame {
                            code: 1000,
                            reason: "Mic handed over to next DJ".into(),
                        })))
                        .await;
                    break;
                }
            }
            upd = updates_rx.recv() => {
                if let Ok(snap) = upd {
                    if socket
                        .send(Message::Text(format_dj_state_message(&snap, user.id, true)))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            }
            msg_opt = socket.recv() => {
                let Some(msg_res) = msg_opt else {
                    break;
                };
                match msg_res {
                    Ok(Message::Text(text)) => {
                        if let Ok(ctrl) = serde_json::from_str::<Value>(&text) {
                            match ctrl.get("type").and_then(|v| v.as_str()) {
                                Some("pass_mic") => {
                                    let target = ctrl.get("target_user_id").and_then(|v| v.as_i64());
                                    if state
                                        .dj_coordinator
                                        .handover_for_session(session_id, target, &state.active_dj)
                                        .is_ok()
                                    {
                                        state.player.mixer().on_dj_disconnect();
                                        state.emit_event(crate::web::app::AppEvent::PlayerUpdated);
                                        let _ = socket
                                            .send(Message::Close(Some(CloseFrame {
                                                code: 1000,
                                                reason: "Mic passed to next DJ".into(),
                                            })))
                                            .await;
                                        break;
                                    }
                                }
                                Some("talkover") => {
                                    let snap = state.dj_coordinator.snapshot();
                                    if snap.live_user_id == Some(user.id) {
                                        let next = ctrl
                                            .get("active")
                                            .and_then(|v| v.as_bool())
                                            .unwrap_or_else(|| {
                                                !state.player.mixer().manual_talkover()
                                            });
                                        let active =
                                            state.player.mixer().set_manual_talkover(next);
                                        let _ = socket
                                            .send(Message::Text(
                                                json!({
                                                    "type": "talkover_state",
                                                    "active": active,
                                                })
                                                .to_string(),
                                            ))
                                            .await;
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    Ok(Message::Binary(data)) => {
                        if active_codec == DjCodec::Opus {
                            if data.len() > MAX_WS_OPUS_BYTES {
                                warn!("Dropping oversized DJ Opus chunk ({} bytes)", data.len());
                                continue;
                            }
                            if let Some(ref tx) = opus_tx {
                                match tx.try_send(data) {
                                    Ok(()) => {}
                                    Err(mpsc::error::TrySendError::Full(_)) => {
                                        warn!("DJ Opus decoder backpressure; dropping audio chunk");
                                    }
                                    Err(mpsc::error::TrySendError::Closed(_)) => {
                                        warn!("DJ Opus decoder stdin closed unexpectedly");
                                        break;
                                    }
                                }
                            }
                            continue;
                        }

                        if data.len() > MAX_WS_PCM_BYTES {
                            warn!(
                                "Dropping oversized DJ WebSocket audio frame ({} bytes > max {})",
                                data.len(),
                                MAX_WS_PCM_BYTES
                            );
                            continue;
                        }
                        emitter.emit_pcm(&state, &data);
                    }
                    Ok(Message::Close(_)) => break,
                    Ok(_) => {}
                    Err(err) => {
                        error!("DJ WebSocket error: {err}");
                        break;
                    }
                }
            }
        }
    }

    drop(opus_tx);
    if let Some(handle) = opus_writer_task {
        handle.abort();
    }
    if let Some(handle) = opus_reader_task {
        handle.abort();
    }
    if let Some(mut child) = opus_child {
        let _ = child.start_kill();
    }

    let (was_owner, promoted) = state
        .dj_coordinator
        .release_live_checked(session_id, &state.active_dj);
    if was_owner {
        // Always clear talkover and flush the outgoing DJ's PCM ring buffer — even when
        // another queued DJ is promoted — so stale talkover/audio never leaks to the next DJ.
        state.player.mixer().on_dj_disconnect();
        state.emit_event(crate::web::app::AppEvent::PlayerUpdated);
    }
    if let Some(next_name) = promoted {
        info!(
            "🎤 DJ '{}' disconnected; automatically handed mic over to '{}'.",
            user.username, next_name
        );
    } else if was_owner {
        info!("🎤 DJ '{}' disconnected; live mic stream ended.", user.username);
    } else {
        info!("🎤 Revoked DJ '{}' session closed.", user.username);
    }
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

    #[tokio::test]
    async fn dj_coordinator_handles_handover_queue_promotion_and_cancel() {
        let coord = DjCoordinator::new();
        let active_dj: Mutex<Option<AuthenticatedUser>> = Mutex::new(None);

        let dj1 = AuthenticatedUser {
            id: 1,
            username: "dj_alpha".to_string(),
            role: "admin".to_string(),
            source_link_id: None,
            is_api_key: false,
        };
        let dj2 = AuthenticatedUser {
            id: 2,
            username: "dj_beta".to_string(),
            role: "moderator".to_string(),
            source_link_id: None,
            is_api_key: false,
        };
        let dj3 = AuthenticatedUser {
            id: 3,
            username: "dj_gamma".to_string(),
            role: "moderator".to_string(),
            source_link_id: None,
            is_api_key: false,
        };

        let (sid1, revoke1) = match coord.join(dj1.clone(), &active_dj) {
            DjJoinOutcome::Live {
                session_id,
                revoke_rx,
            } => (session_id, revoke_rx),
            _ => panic!("expected DJ Alpha to go live"),
        };
        assert_eq!(active_dj.lock().unwrap().as_ref().unwrap().username, "dj_alpha");

        let (_sid2, pos2, mut promote2) = match coord.join(dj2.clone(), &active_dj) {
            DjJoinOutcome::Queued {
                session_id,
                position,
                promote_rx,
            } => (session_id, position, promote_rx),
            _ => panic!("expected DJ Beta to be queued"),
        };
        assert_eq!(pos2, 1);

        let (sid3, pos3, _promote3) = match coord.join(dj3.clone(), &active_dj) {
            DjJoinOutcome::Queued {
                session_id,
                position,
                promote_rx,
            } => (session_id, position, promote_rx),
            _ => panic!("expected DJ Gamma to be queued"),
        };
        assert_eq!(pos3, 2);

        assert!(matches!(
            coord.join(dj2.clone(), &active_dj),
            DjJoinOutcome::Rejected(_)
        ));

        coord.cancel_waiter(sid3);
        assert_eq!(coord.snapshot().queue.len(), 1);

        let promoted = coord.handover(None, &active_dj).unwrap();
        assert_eq!(promoted.as_deref(), Some("dj_beta"));
        assert!(*revoke1.borrow(), "Alpha revoke channel must be signaled");
        assert!(
            promote2.try_recv().is_ok(),
            "Beta must receive live promotion channel"
        );
        assert_eq!(active_dj.lock().unwrap().as_ref().unwrap().username, "dj_beta");

        assert!(coord.release_live(sid1, &active_dj).is_none());
        assert_eq!(active_dj.lock().unwrap().as_ref().unwrap().username, "dj_beta");
    }

    #[tokio::test]
    async fn dj_coordinator_prevents_stale_handover_dead_waiter_leak_and_abandon_race() {
        let coord = DjCoordinator::new();
        let active_dj: Mutex<Option<AuthenticatedUser>> = Mutex::new(None);

        let dj1 = AuthenticatedUser {
            id: 10,
            username: "dj_one".to_string(),
            role: "moderator".to_string(),
            source_link_id: None,
            is_api_key: false,
        };
        let dj2 = AuthenticatedUser {
            id: 20,
            username: "dj_two".to_string(),
            role: "moderator".to_string(),
            source_link_id: None,
            is_api_key: false,
        };
        let dj3 = AuthenticatedUser {
            id: 30,
            username: "dj_three".to_string(),
            role: "moderator".to_string(),
            source_link_id: None,
            is_api_key: false,
        };

        let (sid1, _revoke1) = match coord.join(dj1.clone(), &active_dj) {
            DjJoinOutcome::Live {
                session_id,
                revoke_rx,
            } => (session_id, revoke_rx),
            _ => panic!("expected dj_one live"),
        };

        // Queue dj2 then immediately drop its promote_rx (simulating closed tab before cleanup)
        let (_sid2, _pos2, promote2) = match coord.join(dj2.clone(), &active_dj) {
            DjJoinOutcome::Queued {
                session_id,
                position,
                promote_rx,
            } => (session_id, position, promote_rx),
            _ => panic!("expected dj_two queued"),
        };
        drop(promote2);

        // Handover with only a dead waiter must prune it and NOT revoke dj_one or corrupt active_dj
        assert!(coord.handover(None, &active_dj).is_err());
        assert_eq!(
            active_dj.lock().unwrap().as_ref().map(|u| u.username.as_str()),
            Some("dj_one")
        );
        assert_eq!(coord.snapshot().queue.len(), 0);

        // Queue dj3 (alive) and perform handover from sid1
        let (sid3, _pos3, _promote3) = match coord.join(dj3.clone(), &active_dj) {
            DjJoinOutcome::Queued {
                session_id,
                position,
                promote_rx,
            } => (session_id, position, promote_rx),
            _ => panic!("expected dj_three queued"),
        };
        let promoted = coord.handover_for_session(sid1, None, &active_dj).unwrap();
        assert_eq!(promoted.as_deref(), Some("dj_three"));

        // Stale sid1 must NOT be able to handover again or claim ownership on release
        assert!(coord.handover_for_session(sid1, None, &active_dj).is_err());
        assert_eq!(coord.release_live_checked(sid1, &active_dj), (false, None));
        assert_eq!(
            active_dj.lock().unwrap().as_ref().map(|u| u.username.as_str()),
            Some("dj_three")
        );

        // Simulate dj3 disconnecting right after promotion before entering live loop:
        // abandon_waiter must release the live slot and clear active_dj!
        let _ = coord.abandon_waiter(sid3, &active_dj);
        assert!(coord.snapshot().live_user_id.is_none());
        assert!(active_dj.lock().unwrap().is_none());
    }

    #[test]
    fn dj_codec_parsing_and_opus_decoder_args_are_safe() {
        assert_eq!(DjCodec::parse(Some("opus")), DjCodec::Opus);
        assert_eq!(DjCodec::parse(Some("WebM-Opus")), DjCodec::Opus);
        assert_eq!(DjCodec::parse(Some("pcm")), DjCodec::Pcm);
        assert_eq!(DjCodec::parse(Some("anything")), DjCodec::Pcm);
        assert_eq!(DjCodec::parse(None), DjCodec::Pcm);

        let cmd = build_opus_decoder_cmd("ffmpeg", 48000);
        let args: Vec<String> = cmd
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(args.contains(&"webm".to_string()));
        assert!(args.contains(&"pcm_s16le".to_string()));
        assert!(args.contains(&"48000".to_string()));
    }

    #[tokio::test]
    async fn dj_talkover_endpoint_enforces_rbac_live_ownership_and_updates_mixer() {
        use crate::audio::player::AudioPlayer;
        use crate::config::AppConfig;
        use crate::database::db::connect_in_memory;
        use crate::database::models::{init_db, seed_super_admin};
        use crate::security::tokens::generate_session_token;
        use crate::vban_engine::VbanEngine;
        use crate::web::app::create_application;
        use axum::http::Method;
        use tower::ServiceExt;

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
        let admin_tok = generate_session_token(&pool, admin_id, "unknown", 30)
            .await
            .unwrap();

        let mod1_id = sqlx::query(
            "INSERT INTO users (username, password_hash, role, is_active) VALUES ('dj_mod1', 'h', 'moderator', 1)",
        )
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();
        let mod1_tok = generate_session_token(&pool, mod1_id, "unknown", 30)
            .await
            .unwrap();

        let mod2_id = sqlx::query(
            "INSERT INTO users (username, password_hash, role, is_active) VALUES ('dj_mod2', 'h', 'moderator', 1)",
        )
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();
        let mod2_tok = generate_session_token(&pool, mod2_id, "unknown", 30)
            .await
            .unwrap();

        let guest_id = sqlx::query(
            "INSERT INTO users (username, password_hash, role, is_active) VALUES ('guest1', 'h', 'guest', 1)",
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
            "ffmpeg".to_string(),
            "ffprobe".to_string(),
            "yt-dlp".to_string(),
            6980,
            vec![],
        );
        let state = Arc::new(AppState::new(cfg, pool, vban, player));
        let app = create_application(Arc::clone(&state));

        // Guest cannot toggle talkover
        let guest_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/dj/talkover")
                    .header(header::HOST, "localhost:8000")
                    .header(header::ORIGIN, "http://localhost:8000")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, format!("session_token={guest_tok}"))
                    .body(Body::from(json!({ "active": true }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(guest_res.status(), StatusCode::FORBIDDEN);

        // When dj_mod1 is live on air, dj_mod1 can enable talkover, dj_mod2 is forbidden, admin can override
        let dj1 = AuthenticatedUser {
            id: mod1_id,
            username: "dj_mod1".to_string(),
            role: "moderator".to_string(),
            source_link_id: None,
            is_api_key: false,
        };
        let _ = state.dj_coordinator.join(dj1, &state.active_dj);

        let mod1_on = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/dj/talkover")
                    .header(header::HOST, "localhost:8000")
                    .header(header::ORIGIN, "http://localhost:8000")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, format!("session_token={mod1_tok}"))
                    .body(Body::from(json!({ "active": true }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(mod1_on.status(), StatusCode::OK);
        assert!(state.player.mixer().manual_talkover());

        let mod2_hijack = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/dj/talkover")
                    .header(header::HOST, "localhost:8000")
                    .header(header::ORIGIN, "http://localhost:8000")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, format!("session_token={mod2_tok}"))
                    .body(Body::from(json!({ "active": false }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(mod2_hijack.status(), StatusCode::FORBIDDEN);
        assert!(state.player.mixer().manual_talkover());

        let admin_off = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/dj/talkover")
                    .header(header::HOST, "localhost:8000")
                    .header(header::ORIGIN, "http://localhost:8000")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, format!("session_token={admin_tok}"))
                    .body(Body::from(json!({ "active": false }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(admin_off.status(), StatusCode::OK);
        assert!(!state.player.mixer().manual_talkover());

        // /api/dj/status includes talkover_active, listeners, and icecast_state
        let status_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/dj/status")
                    .header(header::COOKIE, format!("session_token={mod1_tok}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(status_res.status(), StatusCode::OK);
        let st_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(status_res.into_body(), 64 * 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(st_json["talkover_active"], false);
        assert_eq!(st_json["listeners"], 0);
        assert_eq!(st_json["icecast_state"], "disabled");
        assert_eq!(st_json["ticker_text"], "");
    }

    #[tokio::test]
    async fn dj_announcement_endpoint_enforces_rbac_sanitizes_and_updates_display_ticker() {
        use crate::audio::player::AudioPlayer;
        use crate::config::AppConfig;
        use crate::database::db::connect_in_memory;
        use crate::database::models::{init_db, seed_super_admin};
        use crate::security::tokens::generate_session_token;
        use crate::vban_engine::VbanEngine;
        use crate::web::app::create_application;
        use axum::http::Method;
        use tower::ServiceExt;

        let dir = tempfile::tempdir().unwrap();
        let mut cfg = AppConfig::load();
        cfg.static_dir = dir.path().join("static");
        cfg.templates_dir = dir.path().join("templates");
        let pool = connect_in_memory().await.unwrap();
        init_db(&pool).await.unwrap();
        seed_super_admin(&pool, "admin", "hash").await.unwrap();

        let mod_id = sqlx::query(
            "INSERT INTO users (username, password_hash, role, is_active) VALUES ('dj_host', 'h', 'moderator', 1)",
        )
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();
        let mod_tok = generate_session_token(&pool, mod_id, "unknown", 30)
            .await
            .unwrap();

        let guest_id = sqlx::query(
            "INSERT INTO users (username, password_hash, role, is_active) VALUES ('fan1', 'h', 'guest', 1)",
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
            "ffmpeg".to_string(),
            "ffprobe".to_string(),
            "yt-dlp".to_string(),
            6980,
            vec![],
        );
        let state = Arc::new(AppState::new(cfg, pool, vban, player));
        let app = create_application(Arc::clone(&state));

        // Guest forbidden
        let g_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/dj/announcement")
                    .header(header::HOST, "localhost:8000")
                    .header(header::ORIGIN, "http://localhost:8000")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, format!("session_token={guest_tok}"))
                    .body(Body::from(json!({ "message": "Hi!" }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(g_res.status(), StatusCode::FORBIDDEN);

        // Overlong announcement rejected
        let too_long = "a".repeat(MAX_TICKER_TEXT_LEN + 5);
        let bad_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/dj/announcement")
                    .header(header::HOST, "localhost:8000")
                    .header(header::ORIGIN, "http://localhost:8000")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, format!("session_token={mod_tok}"))
                    .body(Body::from(json!({ "message": too_long }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_res.status(), StatusCode::BAD_REQUEST);

        // DJ updates TV ticker cleanly (strips control chars)
        let ok_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/dj/announcement")
                    .header(header::HOST, "localhost:8000")
                    .header(header::ORIGIN, "http://localhost:8000")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, format!("session_token={mod_tok}"))
                    .body(Body::from(
                        json!({ "message": "  Happy Birthday\r\nAlex!  " }).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok_res.status(), StatusCode::OK);
        assert_eq!(
            load_display_config(&state.db).await.ticker_text,
            "Happy BirthdayAlex!"
        );

        // Clearing with empty message clears the TV ticker
        let clr_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/dj/announcement")
                    .header(header::HOST, "localhost:8000")
                    .header(header::ORIGIN, "http://localhost:8000")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, format!("session_token={mod_tok}"))
                    .body(Body::from(json!({ "message": "   " }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(clr_res.status(), StatusCode::OK);
        assert_eq!(load_display_config(&state.db).await.ticker_text, "");
    }
}
