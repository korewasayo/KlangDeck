//! VBAN route management, live telemetry, discovery, and per-route gain/mute API endpoints.

use axum::{
    extract::{ConnectInfo, Form, Path, State},
    http::{header, HeaderMap},
    response::Redirect,
    routing::{delete, get, patch, post},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use crate::database::models::add_audit_log;
use crate::security::client_ip::get_client_ip;
use crate::vban_engine::{DiscoveredStream, RouteError};
use crate::web::app::{peer_ip_from_opt, ApiError, AppEvent, AppState};

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/vban/status", get(get_status))
        .route("/api/vban/discovered", get(get_discovered))
        .route(
            "/api/vban/toggle/:source_ip/:stream_name/:dest_ip",
            post(toggle_route),
        )
        .route(
            "/api/vban/route/:source_ip/:stream_name/:dest_ip/gain",
            patch(update_route_gain),
        )
        .route(
            "/api/vban/delete/:source_ip/:stream_name/:dest_ip",
            delete(delete_route),
        )
        .route("/api/vban/add", post(add_route))
}

#[derive(Serialize)]
struct VbanRouteItem {
    source_ip: String,
    stream_name: String,
    dest_ip: String,
    new_name: String,
    active: bool,
    gain: f32,
    muted: bool,
    online: bool,
    packets_per_sec: f64,
    sample_rate: u32,
    channels: u8,
    rms_db: f32,
}

#[derive(Deserialize)]
struct RouteGainPayload {
    gain: Option<f32>,
    muted: Option<bool>,
}

#[derive(Deserialize)]
struct AddRouteForm {
    source_ip: String,
    stream_name: String,
    dest_ip: String,
    new_name: Option<String>,
}

fn validate_route_ip(raw: &str, field_name: &str) -> Result<String, ApiError> {
    let trimmed = raw.trim();
    let parsed: IpAddr = trimmed
        .parse()
        .map_err(|_| ApiError::bad_request(format!("Invalid {field_name}: must be a valid IP address")))?;

    if parsed.is_unspecified() || parsed.is_multicast() {
        return Err(ApiError::bad_request(format!(
            "Invalid {field_name}: unspecified or multicast addresses are not allowed"
        )));
    }
    if let IpAddr::V4(v4) = parsed {
        if v4.is_broadcast() {
            return Err(ApiError::bad_request(format!(
                "Invalid {field_name}: broadcast addresses are not allowed"
            )));
        }
    }

    Ok(parsed.to_string())
}

fn validate_stream_name(raw: &str, field_name: &str) -> Result<String, ApiError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ApiError::bad_request(format!("{field_name} is required")));
    }
    if trimmed.len() > 16 {
        return Err(ApiError::bad_request(format!(
            "{field_name} must be at most 16 ASCII characters"
        )));
    }
    if !trimmed.bytes().all(|b| b.is_ascii_graphic() || b == b' ') {
        return Err(ApiError::bad_request(format!(
            "{field_name} must contain only printable ASCII characters"
        )));
    }
    if trimmed.contains("::") {
        return Err(ApiError::bad_request(format!(
            "{field_name} must not contain '::'"
        )));
    }
    Ok(trimmed.to_string())
}

fn user_agent(headers: &HeaderMap) -> Option<String> {
    headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.chars().take(512).collect())
}

async fn get_status(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
) -> Result<Json<Vec<VbanRouteItem>>, ApiError> {
    state
        .require_permission(&headers, peer_ip_from_opt(connect_info), "manage_channels")
        .await?;

    let routes = state.vban.get_routes();
    let stats_map = state.vban.get_route_stats();
    let mut result = Vec::new();
    for (key, dests) in routes {
        if let Some((source_ip, stream_name)) = key.rsplit_once("::") {
            let stats = stats_map.get(&key);
            for dest in dests {
                result.push(VbanRouteItem {
                    source_ip: source_ip.to_string(),
                    stream_name: stream_name.to_string(),
                    dest_ip: dest.dest_ip,
                    new_name: dest.new_name,
                    active: dest.active,
                    gain: dest.gain,
                    muted: dest.muted,
                    online: stats.is_some_and(|s| s.online),
                    packets_per_sec: stats.map_or(0.0, |s| s.packets_per_sec),
                    sample_rate: stats.map_or(0, |s| s.sample_rate),
                    channels: stats.map_or(0, |s| s.channels),
                    rms_db: stats.map_or(-120.0, |s| s.rms_db),
                });
            }
        }
    }
    result.sort_by(|a, b| {
        a.source_ip
            .cmp(&b.source_ip)
            .then_with(|| a.stream_name.cmp(&b.stream_name))
            .then_with(|| a.dest_ip.cmp(&b.dest_ip))
    });
    Ok(Json(result))
}

async fn get_discovered(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
) -> Result<Json<Vec<DiscoveredStream>>, ApiError> {
    state
        .require_permission(&headers, peer_ip_from_opt(connect_info), "manage_channels")
        .await?;
    Ok(Json(state.vban.get_discovered_streams()))
}

async fn update_route_gain(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Path((source_ip, stream_name, dest_ip)): Path<(String, String, String)>,
    Json(payload): Json<RouteGainPayload>,
) -> Result<Json<Value>, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let user = state
        .require_permission(&headers, peer, "manage_channels")
        .await?;

    match state
        .vban
        .set_route_gain_persisted(&source_ip, &stream_name, &dest_ip, payload.gain, payload.muted)
        .await
    {
        Ok((gain, muted)) => {
            let ip = get_client_ip(peer, &headers);
            let ua = user_agent(&headers);
            let detail = format!(
                "Updated VBAN route gain {source_ip}::{stream_name} -> {dest_ip} (gain={gain:.2}, muted={muted})"
            );
            let path = format!("/api/vban/route/{source_ip}/{stream_name}/{dest_ip}/gain");
            let _ = add_audit_log(
                &state.db,
                Some(user.id),
                "vban_update_gain",
                Some(&detail),
                Some(&ip),
                Some("administration"),
                Some("PATCH"),
                Some(&path),
                ua.as_deref(),
            )
            .await;
            state.emit_event(AppEvent::RoutesUpdated);
            Ok(Json(json!({
                "status": "success",
                "gain": gain,
                "muted": muted,
            })))
        }
        Err(RouteError::NotFound) => Err(ApiError::not_found("Route not found")),
        Err(RouteError::DuplicateDestination) => {
            Err(ApiError::conflict("Destination IP already exists for this stream"))
        }
        Err(RouteError::Database(err)) => Err(ApiError::internal(err.to_string())),
    }
}

async fn toggle_route(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Path((source_ip, stream_name, dest_ip)): Path<(String, String, String)>,
) -> Result<Json<Value>, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let user = state
        .require_permission(&headers, peer, "manage_channels")
        .await?;

    match state
        .vban
        .toggle_route_persisted(&source_ip, &stream_name, &dest_ip)
        .await
    {
        Ok(new_state) => {
            let ip = get_client_ip(peer, &headers);
            let ua = user_agent(&headers);
            let detail = format!(
                "Toggled VBAN route {source_ip}::{stream_name} -> {dest_ip} (active={new_state})"
            );
            let path = format!("/api/vban/toggle/{source_ip}/{stream_name}/{dest_ip}");
            let _ = add_audit_log(
                &state.db,
                Some(user.id),
                "vban_toggle_route",
                Some(&detail),
                Some(&ip),
                Some("administration"),
                Some("POST"),
                Some(&path),
                ua.as_deref(),
            )
            .await;
            state.emit_event(AppEvent::RoutesUpdated);
            Ok(Json(json!({"status": "success", "new_state": new_state})))
        }
        Err(RouteError::NotFound) => Err(ApiError::not_found("Route not found")),
        Err(RouteError::DuplicateDestination) => {
            Err(ApiError::conflict("Destination IP already exists for this stream"))
        }
        Err(RouteError::Database(err)) => Err(ApiError::internal(err.to_string())),
    }
}

async fn delete_route(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Path((source_ip, stream_name, dest_ip)): Path<(String, String, String)>,
) -> Result<Json<Value>, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let user = state
        .require_permission(&headers, peer, "manage_channels")
        .await?;

    match state
        .vban
        .delete_route_persisted(&source_ip, &stream_name, &dest_ip)
        .await
    {
        Ok(()) => {
            let ip = get_client_ip(peer, &headers);
            let ua = user_agent(&headers);
            let detail = format!("Deleted VBAN route {source_ip}::{stream_name} -> {dest_ip}");
            let path = format!("/api/vban/delete/{source_ip}/{stream_name}/{dest_ip}");
            let _ = add_audit_log(
                &state.db,
                Some(user.id),
                "vban_delete_route",
                Some(&detail),
                Some(&ip),
                Some("administration"),
                Some("DELETE"),
                Some(&path),
                ua.as_deref(),
            )
            .await;
            state.emit_event(AppEvent::RoutesUpdated);
            Ok(Json(json!({"status": "success"})))
        }
        Err(RouteError::NotFound) => Err(ApiError::not_found("Route not found")),
        Err(RouteError::DuplicateDestination) => {
            Err(ApiError::conflict("Destination IP already exists for this stream"))
        }
        Err(RouteError::Database(err)) => Err(ApiError::internal(err.to_string())),
    }
}

async fn add_route(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Form(form): Form<AddRouteForm>,
) -> Result<Redirect, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let user = state
        .require_permission(&headers, peer, "manage_channels")
        .await?;

    let source_ip = validate_route_ip(&form.source_ip, "source_ip")?;
    let dest_ip = validate_route_ip(&form.dest_ip, "dest_ip")?;
    let stream_name = validate_stream_name(&form.stream_name, "stream_name")?;

    let raw_new = form.new_name.unwrap_or_default();
    let trimmed_new = raw_new.trim();
    let new_name = if trimmed_new.is_empty() {
        stream_name.clone()
    } else {
        validate_stream_name(trimmed_new, "new_name")?
    };

    match state
        .vban
        .add_route_persisted(&source_ip, &stream_name, &dest_ip, &new_name, Some(user.id))
        .await
    {
        Ok(()) => {
            let ip = get_client_ip(peer, &headers);
            let ua = user_agent(&headers);
            let detail =
                format!("Added VBAN route {source_ip}::{stream_name} -> {dest_ip} ({new_name})");
            let _ = add_audit_log(
                &state.db,
                Some(user.id),
                "vban_add_route",
                Some(&detail),
                Some(&ip),
                Some("administration"),
                Some("POST"),
                Some("/api/vban/add"),
                ua.as_deref(),
            )
            .await;
            state.emit_event(AppEvent::RoutesUpdated);
            Ok(Redirect::to("/admin/dashboard"))
        }
        Err(RouteError::DuplicateDestination) => {
            Err(ApiError::conflict("Destination IP already exists for this stream"))
        }
        Err(RouteError::NotFound) => Err(ApiError::not_found("Route not found")),
        Err(RouteError::Database(err)) => Err(ApiError::internal(err.to_string())),
    }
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
    use axum::{
        body::Body,
        http::{Method, Request, StatusCode},
    };
    use tower::ServiceExt;

    async fn setup_app() -> (Router, Arc<AppState>, tempfile::TempDir, String, String) {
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
        let guest_res = sqlx::query(
            "INSERT INTO users (username, password_hash, role, is_active) VALUES ('guest_1', '', 'guest', 1)",
        )
        .execute(&pool)
        .await
        .unwrap();
        let guest_id = guest_res.last_insert_rowid();

        let admin_token = generate_session_token(&pool, admin_id, "unknown", 30)
            .await
            .unwrap();
        let guest_token = generate_session_token(&pool, guest_id, "unknown", 30)
            .await
            .unwrap();

        let vban = Arc::new(VbanEngine::with_db(
            pool.clone(),
            Some(dir.path().join("vban_config.json")),
        ));
        vban.init_from_db().await.unwrap();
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
        (app, state, dir, admin_token, guest_token)
    }

    #[tokio::test]
    async fn unauthenticated_and_guest_users_cannot_view_or_mutate_vban_routes() {
        let (app, _state, _dir, _admin_token, guest_token) = setup_app().await;

        let unauth_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/vban/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unauth_res.status(), StatusCode::UNAUTHORIZED);

        let status_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/vban/status")
                    .header(header::COOKIE, format!("session_token={guest_token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(status_res.status(), StatusCode::FORBIDDEN);

        let add_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/vban/add")
                    .header(header::HOST, "localhost:8000")
                    .header(header::ORIGIN, "http://localhost:8000")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .header(header::COOKIE, format!("session_token={guest_token}"))
                    .body(Body::from(
                        "source_ip=127.0.0.1&stream_name=CableAS1&dest_ip=192.168.1.50",
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(add_res.status(), StatusCode::FORBIDDEN);

        let toggle_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/vban/toggle/127.0.0.1/CableAS1/192.168.1.50")
                    .header(header::HOST, "localhost:8000")
                    .header(header::ORIGIN, "http://localhost:8000")
                    .header(header::COOKIE, format!("session_token={guest_token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(toggle_res.status(), StatusCode::FORBIDDEN);

        let disc_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/vban/discovered")
                    .header(header::COOKIE, format!("session_token={guest_token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(disc_res.status(), StatusCode::FORBIDDEN);

        let gain_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::PATCH)
                    .uri("/api/vban/route/127.0.0.1/CableAS1/192.168.1.50/gain")
                    .header(header::HOST, "localhost:8000")
                    .header(header::ORIGIN, "http://localhost:8000")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, format!("session_token={guest_token}"))
                    .body(Body::from(r#"{"gain":0.5}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(gain_res.status(), StatusCode::FORBIDDEN);

        let delete_res = app
            .oneshot(
                Request::builder()
                    .method(Method::DELETE)
                    .uri("/api/vban/delete/127.0.0.1/CableAS1/192.168.1.50")
                    .header(header::HOST, "localhost:8000")
                    .header(header::ORIGIN, "http://localhost:8000")
                    .header(header::COOKIE, format!("session_token={guest_token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(delete_res.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn admin_can_manage_valid_routes_and_invalid_inputs_are_rejected() {
        let (app, state, _dir, admin_token, _guest_token) = setup_app().await;

        // Invalid destination IP is rejected
        for bad_dest in ["not-an-ip", "0.0.0.0", "255.255.255.255", "224.0.0.1"] {
            let res = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri("/api/vban/add")
                        .header(header::HOST, "localhost:8000")
                        .header(header::ORIGIN, "http://localhost:8000")
                        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                        .header(header::COOKIE, format!("session_token={admin_token}"))
                        .body(Body::from(format!(
                            "source_ip=127.0.0.1&stream_name=CableAS1&dest_ip={bad_dest}"
                        )))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                res.status(),
                StatusCode::BAD_REQUEST,
                "expected 400 for dest_ip={bad_dest}"
            );
        }

        // Invalid stream name containing delimiter "::" is rejected
        let bad_stream = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/vban/add")
                    .header(header::HOST, "localhost:8000")
                    .header(header::ORIGIN, "http://localhost:8000")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .header(header::COOKIE, format!("session_token={admin_token}"))
                    .body(Body::from(
                        "source_ip=127.0.0.1&stream_name=bad%3A%3Aname&dest_ip=192.168.1.50",
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_stream.status(), StatusCode::BAD_REQUEST);

        // Valid add succeeds and writes audit log
        let add_ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/vban/add")
                    .header(header::HOST, "localhost:8000")
                    .header(header::ORIGIN, "http://localhost:8000")
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .header(header::COOKIE, format!("session_token={admin_token}"))
                    .body(Body::from(
                        "source_ip=127.0.0.1&stream_name=CableAS1&dest_ip=192.168.1.50&new_name=Studio",
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(add_ok.status(), StatusCode::SEE_OTHER);

        // Toggle succeeds
        let toggle_ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/vban/toggle/127.0.0.1/CableAS1/192.168.1.50")
                    .header(header::HOST, "localhost:8000")
                    .header(header::ORIGIN, "http://localhost:8000")
                    .header(header::COOKIE, format!("session_token={admin_token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(toggle_ok.status(), StatusCode::OK);

        // Gain & mute PATCH succeeds and clamps out-of-range gain to 2.0
        let gain_ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::PATCH)
                    .uri("/api/vban/route/127.0.0.1/CableAS1/192.168.1.50/gain")
                    .header(header::HOST, "localhost:8000")
                    .header(header::ORIGIN, "http://localhost:8000")
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::COOKIE, format!("session_token={admin_token}"))
                    .body(Body::from(r#"{"gain":5.0,"muted":true}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(gain_ok.status(), StatusCode::OK);
        let gain_body = axum::body::to_bytes(gain_ok.into_body(), 4096)
            .await
            .unwrap();
        let gain_json: Value = serde_json::from_slice(&gain_body).unwrap();
        assert_eq!(gain_json["gain"], 2.0);
        assert_eq!(gain_json["muted"], true);

        // Discovered streams endpoint works for admin
        let disc_ok = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/vban/discovered")
                    .header(header::COOKIE, format!("session_token={admin_token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(disc_ok.status(), StatusCode::OK);

        // Delete succeeds
        let delete_ok = app
            .oneshot(
                Request::builder()
                    .method(Method::DELETE)
                    .uri("/api/vban/delete/127.0.0.1/CableAS1/192.168.1.50")
                    .header(header::HOST, "localhost:8000")
                    .header(header::ORIGIN, "http://localhost:8000")
                    .header(header::COOKIE, format!("session_token={admin_token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(delete_ok.status(), StatusCode::OK);

        // All 4 mutations recorded in audit_log
        let actions: Vec<String> = sqlx::query_scalar(
            "SELECT action FROM audit_log WHERE action LIKE 'vban_%' ORDER BY id ASC",
        )
        .fetch_all(&state.db)
        .await
        .unwrap();
        assert_eq!(
            actions,
            vec![
                "vban_add_route",
                "vban_toggle_route",
                "vban_update_gain",
                "vban_delete_route"
            ]
        );
    }
}
