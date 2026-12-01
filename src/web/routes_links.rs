//! Access link generation, listing, and revocation endpoints.
//!
//! Mirrors `web/routes_links.py`.

use axum::{
    extract::{ConnectInfo, Path, State},
    http::HeaderMap,
    routing::{delete, get, post},
    Json, Router,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::net::SocketAddr;
use std::sync::Arc;

use crate::database::models::add_audit_log;
use crate::security::auth::{
    generate_access_link, get_all_links, revoke_link, AccessLinkOptions, AccessLinkView,
};
use crate::security::client_ip::get_client_ip;
use crate::web::app::{peer_ip_from_opt, ApiError, AppState};

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/admin/api/links/generate", post(generate_links))
        .route("/admin/api/links", get(list_links))
        .route("/admin/api/links/:link_id", delete(delete_link))
}

#[derive(Deserialize)]
struct GenerateLinksPayload {
    count: Option<i64>,
    expiry_minutes: Option<i64>,
    purpose: Option<String>,
    allowed_role: Option<String>,
    max_uses: Option<i64>,
    per_ip_limit: Option<i64>,
    per_user_agent_limit: Option<i64>,
    per_user_limit: Option<i64>,
    quota_window_minutes: Option<i64>,
    cooldown_minutes: Option<i64>,
    max_uploads_per_window: Option<i64>,
    upload_window_minutes: Option<i64>,
    is_public: Option<bool>,
}

async fn generate_links(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Json(data): Json<GenerateLinksPayload>,
) -> Result<Json<Value>, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let user = state
        .require_permission(&headers, peer, "generate_links")
        .await?;

    let count = data.count.unwrap_or(1).max(1);
    let purpose = data
        .purpose
        .unwrap_or_else(|| "upload".to_string())
        .to_lowercase();
    let allowed_role = data
        .allowed_role
        .unwrap_or_else(|| "guest".to_string())
        .to_lowercase();
    let max_uses = data.max_uses.unwrap_or(1).max(1);
    let per_ip_limit = data.per_ip_limit.unwrap_or(1).max(1);
    let per_user_agent_limit = data.per_user_agent_limit.unwrap_or(1).max(1);
    let per_user_limit = data.per_user_limit.unwrap_or(1).max(1);
    let quota_window_minutes = data.quota_window_minutes.unwrap_or(60).max(1);
    let cooldown_minutes = data.cooldown_minutes.unwrap_or(0).max(0);
    let max_uploads_per_window = data.max_uploads_per_window.unwrap_or(1).max(1);
    let upload_window_minutes = data.upload_window_minutes.unwrap_or(60).max(1);
    let is_public = data.is_public.unwrap_or(true);

    let base_url = if state.config.domain != "localhost" {
        format!("https://{}/", state.config.domain)
    } else {
        format!("http://localhost:{}/", state.config.web_port)
    };

    let mut urls = Vec::with_capacity(count as usize);
    for _ in 0..count {
        let token = generate_access_link(
            &state.db,
            user.id,
            state.config.link_expiry_minutes,
            AccessLinkOptions {
                expiry_minutes: data.expiry_minutes,
                purpose: purpose.clone(),
                allowed_role: allowed_role.clone(),
                max_uses,
                per_ip_limit,
                per_user_agent_limit,
                per_user_limit,
                quota_window_minutes,
                cooldown_minutes,
                max_uploads_per_window,
                upload_window_minutes,
                is_public,
            },
        )
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;

        urls.push(format!("{base_url}login?token={token}"));
    }

    let ip = get_client_ip(peer, &headers);
    let detail = format!("Generated {count} {purpose} access link(s)");
    let _ = add_audit_log(
        &state.db,
        Some(user.id),
        "generate_links",
        Some(&detail),
        Some(&ip),
        None,
        None,
        None,
        None,
    )
    .await;

    Ok(Json(json!({
        "urls": urls,
        "purpose": purpose,
        "allowed_role": allowed_role,
        "max_uses": max_uses,
        "per_ip_limit": per_ip_limit,
        "per_user_agent_limit": per_user_agent_limit,
        "per_user_limit": per_user_limit,
        "quota_window_minutes": quota_window_minutes,
        "cooldown_minutes": cooldown_minutes,
        "max_uploads_per_window": max_uploads_per_window,
        "upload_window_minutes": upload_window_minutes,
        "is_public": is_public,
    })))
}

async fn list_links(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
) -> Result<Json<Vec<AccessLinkView>>, ApiError> {
    state
        .require_permission(&headers, peer_ip_from_opt(connect_info), "generate_links")
        .await?;

    let links = get_all_links(&state.db)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(Json(links))
}

async fn delete_link(
    State(state): State<Arc<AppState>>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Path(link_id): Path<i64>,
) -> Result<Json<Value>, ApiError> {
    let peer = peer_ip_from_opt(connect_info);
    let user = state
        .require_permission(&headers, peer, "generate_links")
        .await?;

    let revoked = revoke_link(&state.db, link_id)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    if !revoked {
        return Err(ApiError::not_found("Link not found or already revoked"));
    }

    let ip = get_client_ip(peer, &headers);
    let detail = format!("Revoked link {link_id}");
    let _ = add_audit_log(
        &state.db,
        Some(user.id),
        "revoke_link",
        Some(&detail),
        Some(&ip),
        None,
        None,
        None,
        None,
    )
    .await;

    Ok(Json(json!({"status": "success"})))
}
