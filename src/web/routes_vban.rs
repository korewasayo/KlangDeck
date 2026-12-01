//! VBAN route management API endpoints.
//!
//! Mirrors `web/routes_vban.py`.

use axum::{
    extract::{ConnectInfo, Form, Path, State},
    http::HeaderMap,
    response::Redirect,
    routing::{delete, get, post},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::net::SocketAddr;
use std::sync::Arc;

use crate::vban_engine::RouteError;
use crate::web::app::{peer_ip_from_opt, ApiError, AppState};

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/vban/status", get(get_status))
        .route(
            "/api/vban/toggle/:source_ip/:stream_name/:dest_ip",
            post(toggle_route),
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
    active: bool,
}

#[derive(Deserialize)]
struct AddRouteForm {
    source_ip: String,
    stream_name: String,
    dest_ip: String,
    new_name: Option<String>,
}

async fn get_status(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
) -> Result<Json<Vec<VbanRouteItem>>, ApiError> {
    state
        .require_auth(&headers, peer_ip_from_opt(connect_info))
        .await?;

    let routes = state.vban.get_routes();
    let mut result = Vec::new();
    for (key, dests) in routes {
        if let Some((source_ip, stream_name)) = key.split_once("::") {
            for dest in dests {
                result.push(VbanRouteItem {
                    source_ip: source_ip.to_string(),
                    stream_name: stream_name.to_string(),
                    dest_ip: dest.dest_ip,
                    active: dest.active,
                });
            }
        }
    }
    Ok(Json(result))
}

async fn toggle_route(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Path((source_ip, stream_name, dest_ip)): Path<(String, String, String)>,
) -> Result<Json<Value>, ApiError> {
    state
        .require_auth(&headers, peer_ip_from_opt(connect_info))
        .await?;

    match state.vban.toggle_route(&source_ip, &stream_name, &dest_ip) {
        Ok(new_state) => Ok(Json(json!({"status": "success", "new_state": new_state}))),
        Err(RouteError::NotFound) => Err(ApiError::not_found("Route not found")),
        Err(e) => Err(ApiError::internal(e.to_string())),
    }
}

async fn delete_route(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Path((source_ip, stream_name, dest_ip)): Path<(String, String, String)>,
) -> Result<Json<Value>, ApiError> {
    state
        .require_auth(&headers, peer_ip_from_opt(connect_info))
        .await?;

    match state.vban.delete_route(&source_ip, &stream_name, &dest_ip) {
        Ok(()) => Ok(Json(json!({"status": "success"}))),
        Err(RouteError::NotFound) => Err(ApiError::not_found("Route not found")),
        Err(e) => Err(ApiError::internal(e.to_string())),
    }
}

async fn add_route(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Form(form): Form<AddRouteForm>,
) -> Result<Redirect, ApiError> {
    state
        .require_auth(&headers, peer_ip_from_opt(connect_info))
        .await?;

    let source_ip = form.source_ip.trim().to_string();
    let stream_name: String = form.stream_name.chars().take(16).collect::<String>().trim().to_string();
    let raw_new = form.new_name.unwrap_or_default();
    let trimmed_new = raw_new.trim();
    let new_name: String = if trimmed_new.is_empty() {
        stream_name.clone()
    } else {
        trimmed_new.chars().take(16).collect()
    };

    match state
        .vban
        .add_route(&source_ip, &stream_name, form.dest_ip.trim(), &new_name)
    {
        Ok(()) => Ok(Redirect::to("/admin/dashboard")),
        Err(RouteError::DuplicateDestination) => {
            Err(ApiError::conflict("Destination IP already exists for this stream"))
        }
        Err(e) => Err(ApiError::internal(e.to_string())),
    }
}
