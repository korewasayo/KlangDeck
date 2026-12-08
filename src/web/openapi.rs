//! OpenAPI 3.1 specification (`GET /api/openapi.json`) and zero-JS interactive reference
//! page (`GET /api/docs`) compliant with KlangDeck's strict Content-Security-Policy.

use axum::{
    http::{header, HeaderValue},
    response::{Html, IntoResponse, Response},
    routing::get,
    Json, Router,
};
use serde_json::{json, Map, Value};
use std::sync::Arc;

use crate::web::app::AppState;

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/openapi.json", get(get_openapi_spec))
        .route("/api/docs", get(get_api_docs_html))
}

struct EndpointSpec {
    path: &'static str,
    method: &'static str,
    tag: &'static str,
    summary: &'static str,
    secured: bool,
}

const ENDPOINTS: &[EndpointSpec] = &[
    EndpointSpec {
        path: "/health",
        method: "get",
        tag: "Public",
        summary: "Liveness & SQLite health probe",
        secured: false,
    },
    EndpointSpec {
        path: "/api/public/now-playing",
        method: "get",
        tag: "Public",
        summary: "Public now-playing track and next 3 approved tracks (TV/OBS display)",
        secured: false,
    },
    EndpointSpec {
        path: "/api/public/cover/{request_id}",
        method: "get",
        tag: "Public",
        summary: "Embedded cover art for the currently playing track",
        secured: false,
    },
    EndpointSpec {
        path: "/api/openapi.json",
        method: "get",
        tag: "Public",
        summary: "OpenAPI 3.1.0 machine-readable specification",
        secured: false,
    },
    EndpointSpec {
        path: "/api/docs",
        method: "get",
        tag: "Public",
        summary: "Human-readable zero-JS API reference page",
        secured: false,
    },
    EndpointSpec {
        path: "/api/auth/me",
        method: "get",
        tag: "Auth",
        summary: "Current authenticated user or API key principal",
        secured: true,
    },
    EndpointSpec {
        path: "/api/requests/search",
        method: "get",
        tag: "Requests",
        summary: "Search YouTube/SoundCloud tracks via yt-dlp preview",
        secured: true,
    },
    EndpointSpec {
        path: "/api/requests/submit",
        method: "post",
        tag: "Requests",
        summary: "Submit a song request (search query, YouTube/Spotify/SoundCloud URL, or Media Library hit)",
        secured: true,
    },
    EndpointSpec {
        path: "/api/requests/upload",
        method: "post",
        tag: "Requests",
        summary: "Upload a validated MP3 track (streaming multipart, max 50 MB)",
        secured: true,
    },
    EndpointSpec {
        path: "/api/requests/queue",
        method: "get",
        tag: "Requests",
        summary: "View approved queue with fair-vote ordering and ETAs",
        secured: true,
    },
    EndpointSpec {
        path: "/api/requests/mine",
        method: "get",
        tag: "Requests",
        summary: "View current user's submitted requests",
        secured: true,
    },
    EndpointSpec {
        path: "/api/requests/now-playing",
        method: "get",
        tag: "Requests",
        summary: "Current track, playback progress, and Vote-to-Skip tally",
        secured: true,
    },
    EndpointSpec {
        path: "/api/requests/now-playing/skip-vote",
        method: "post",
        tag: "Requests",
        summary: "Toggle Vote-to-Skip on the active track; advances automatically at threshold",
        secured: true,
    },
    EndpointSpec {
        path: "/api/requests/{request_id}/vote",
        method: "post",
        tag: "Requests",
        summary: "Toggle fair-queue upvote on an approved request",
        secured: true,
    },
    EndpointSpec {
        path: "/api/requests/{request_id}/cancel",
        method: "delete",
        tag: "Requests",
        summary: "Cancel own pending or approved request",
        secured: true,
    },
    EndpointSpec {
        path: "/api/events",
        method: "get",
        tag: "Stream",
        summary: "Server-Sent Events live stream (queue_updated, player_updated, routes_updated)",
        secured: true,
    },
    EndpointSpec {
        path: "/api/stream/live.mp3",
        method: "get",
        tag: "Stream",
        summary: "HTTP Listen-Along live 192 kbps MP3 stream (music, DJ mic, soundboard)",
        secured: true,
    },
    EndpointSpec {
        path: "/api/stream/status",
        method: "get",
        tag: "Stream",
        summary: "Listen-Along active listener count and encoder state",
        secured: true,
    },
    EndpointSpec {
        path: "/api/soundboard",
        method: "get",
        tag: "Soundboard",
        summary: "List configured Soundboard / Jingle clips",
        secured: true,
    },
    EndpointSpec {
        path: "/api/soundboard/{clip_id}/trigger",
        method: "post",
        tag: "Soundboard",
        summary: "Trigger a Soundboard jingle onto the real-time AudioMixer overlay bus",
        secured: true,
    },
    EndpointSpec {
        path: "/api/soundboard/stop",
        method: "post",
        tag: "Soundboard",
        summary: "Silence all currently playing Soundboard overlays",
        secured: true,
    },
    EndpointSpec {
        path: "/api/soundboard",
        method: "post",
        tag: "Soundboard",
        summary: "Upload a new Soundboard jingle clip (multipart MP3, max 30s)",
        secured: true,
    },
    EndpointSpec {
        path: "/api/soundboard/{clip_id}",
        method: "delete",
        tag: "Soundboard",
        summary: "Delete a Soundboard jingle clip",
        secured: true,
    },
    EndpointSpec {
        path: "/api/dj/status",
        method: "get",
        tag: "DJ",
        summary: "Active live DJ, FIFO handover queue, talkover state, listener count, and Icecast status",
        secured: true,
    },
    EndpointSpec {
        path: "/api/dj/handover",
        method: "post",
        tag: "DJ",
        summary: "Pass live mic to the next queued DJ or specified target user",
        secured: true,
    },
    EndpointSpec {
        path: "/api/dj/talkover",
        method: "post",
        tag: "DJ",
        summary: "Latch, release, or toggle manual DJ Talkover (smooth background music ducking)",
        secured: true,
    },
    EndpointSpec {
        path: "/api/dj/announcement",
        method: "post",
        tag: "DJ",
        summary: "Push or clear a live DJ announcement banner on the venue TV display ticker",
        secured: true,
    },
    EndpointSpec {
        path: "/api/vban/status",
        method: "get",
        tag: "VBAN",
        summary: "VBAN UDP routing engine status, routes, and discovered streams",
        secured: true,
    },
    EndpointSpec {
        path: "/api/vban/discovered",
        method: "get",
        tag: "VBAN",
        summary: "List unrouted incoming VBAN streams discovered on the UDP listener",
        secured: true,
    },
    EndpointSpec {
        path: "/api/vban/add",
        method: "post",
        tag: "VBAN",
        summary: "Create a persisted SQLite VBAN route",
        secured: true,
    },
    EndpointSpec {
        path: "/api/vban/toggle/{source_ip}/{stream_name}/{dest_ip}",
        method: "post",
        tag: "VBAN",
        summary: "Toggle an existing VBAN route active/inactive",
        secured: true,
    },
    EndpointSpec {
        path: "/api/vban/route/{source_ip}/{stream_name}/{dest_ip}/gain",
        method: "patch",
        tag: "VBAN",
        summary: "Update per-route VBAN gain and mute state",
        secured: true,
    },
    EndpointSpec {
        path: "/api/vban/delete/{source_ip}/{stream_name}/{dest_ip}",
        method: "delete",
        tag: "VBAN",
        summary: "Delete a persisted VBAN route",
        secured: true,
    },
    EndpointSpec {
        path: "/admin/api/requests",
        method: "get",
        tag: "Admin",
        summary: "Paginated moderation queue list with X-Total-Count header",
        secured: true,
    },
    EndpointSpec {
        path: "/admin/api/requests/bulk",
        method: "post",
        tag: "Admin",
        summary: "Bulk approve or reject multiple music requests",
        secured: true,
    },
    EndpointSpec {
        path: "/admin/api/requests/reorder",
        method: "post",
        tag: "Admin",
        summary: "Persist explicit drag-and-drop queue ordering",
        secured: true,
    },
    EndpointSpec {
        path: "/admin/api/requests/reorder",
        method: "delete",
        tag: "Admin",
        summary: "Clear manual queue ordering overrides",
        secured: true,
    },
    EndpointSpec {
        path: "/admin/api/requests/{request_id}/approve",
        method: "post",
        tag: "Admin",
        summary: "Approve a pending music request",
        secured: true,
    },
    EndpointSpec {
        path: "/admin/api/requests/{request_id}/reject",
        method: "post",
        tag: "Admin",
        summary: "Reject a request with optional reason and remove unreferenced MP3",
        secured: true,
    },
    EndpointSpec {
        path: "/admin/api/requests/{request_id}/play-next",
        method: "post",
        tag: "Admin",
        summary: "Promote an approved track to play strictly next",
        secured: true,
    },
    EndpointSpec {
        path: "/admin/api/requests/{request_id}/play",
        method: "post",
        tag: "Admin",
        summary: "Start playing a specific track immediately",
        secured: true,
    },
    EndpointSpec {
        path: "/admin/api/requests/{request_id}/enrich",
        method: "post",
        tag: "Admin",
        summary: "Enrich track metadata and cover art via MusicBrainz, Cover Art Archive, and Last.fm",
        secured: true,
    },
    EndpointSpec {
        path: "/admin/api/player/status",
        method: "get",
        tag: "Player",
        summary: "Playback state, elapsed time, loudness, and volume",
        secured: true,
    },
    EndpointSpec {
        path: "/admin/api/player/pause",
        method: "post",
        tag: "Player",
        summary: "Toggle pause/resume on the VBAN audio player",
        secured: true,
    },
    EndpointSpec {
        path: "/admin/api/player/volume",
        method: "post",
        tag: "Player",
        summary: "Set master playback volume (0.0..=1.0)",
        secured: true,
    },
    EndpointSpec {
        path: "/admin/api/player/seek",
        method: "post",
        tag: "Player",
        summary: "Seek within the currently playing local track",
        secured: true,
    },
    EndpointSpec {
        path: "/admin/api/player/advance",
        method: "post",
        tag: "Player",
        summary: "Advance immediately to the next approved or Auto-DJ track",
        secured: true,
    },
    EndpointSpec {
        path: "/admin/api/audio/settings",
        method: "get",
        tag: "Player",
        summary: "Get EBU R128 loudness, auto-ducking, and crossfade settings",
        secured: true,
    },
    EndpointSpec {
        path: "/admin/api/audio/settings",
        method: "patch",
        tag: "Player",
        summary: "Update and persist loudness, auto-ducking, and crossfade settings",
        secured: true,
    },
    EndpointSpec {
        path: "/admin/api/station/rules",
        method: "get",
        tag: "Station",
        summary: "Get Auto-Approve, Auto-DJ, filters, library quota, and Vote-to-Skip rules",
        secured: true,
    },
    EndpointSpec {
        path: "/admin/api/station/rules",
        method: "patch",
        tag: "Station",
        summary: "Update station moderation, Auto-DJ, and Vote-to-Skip rules",
        secured: true,
    },
    EndpointSpec {
        path: "/admin/api/library",
        method: "get",
        tag: "Library",
        summary: "Search deduplicated Media Library entries and disk quota usage",
        secured: true,
    },
    EndpointSpec {
        path: "/admin/api/library/{library_id}/queue",
        method: "post",
        tag: "Library",
        summary: "Re-queue a cached Media Library track instantaneously",
        secured: true,
    },
    EndpointSpec {
        path: "/admin/api/library/{library_id}",
        method: "delete",
        tag: "Library",
        summary: "Remove a Media Library entry and clean up unreferenced file",
        secured: true,
    },
    EndpointSpec {
        path: "/admin/api/playlists/import",
        method: "post",
        tag: "Library",
        summary: "Import up to 50 tracks from a YouTube or Spotify playlist URL",
        secured: true,
    },
    EndpointSpec {
        path: "/admin/api/webhooks",
        method: "get",
        tag: "Ops",
        summary: "Get masked Discord/Telegram webhook configuration",
        secured: true,
    },
    EndpointSpec {
        path: "/admin/api/webhooks",
        method: "patch",
        tag: "Ops",
        summary: "Update Discord/Telegram webhook configuration",
        secured: true,
    },
    EndpointSpec {
        path: "/admin/api/webhooks/test",
        method: "post",
        tag: "Ops",
        summary: "Send a test notification to configured Discord/Telegram webhooks",
        secured: true,
    },
    EndpointSpec {
        path: "/admin/api/settings",
        method: "get",
        tag: "Ops",
        summary: "Get persisted runtime settings",
        secured: true,
    },
    EndpointSpec {
        path: "/admin/api/settings",
        method: "patch",
        tag: "Ops",
        summary: "Persist and hot-apply runtime settings",
        secured: true,
    },
    EndpointSpec {
        path: "/admin/api/backup",
        method: "get",
        tag: "Ops",
        summary: "Export JSON configuration backup (secrets redacted)",
        secured: true,
    },
    EndpointSpec {
        path: "/admin/api/backup/restore",
        method: "post",
        tag: "Ops",
        summary: "Validate and restore JSON configuration backup transactionally",
        secured: true,
    },
    EndpointSpec {
        path: "/admin/api/system/update-ytdlp",
        method: "post",
        tag: "Ops",
        summary: "Run yt-dlp -U self-update with 90s timeout",
        secured: true,
    },
    EndpointSpec {
        path: "/admin/api/api-keys",
        method: "get",
        tag: "Ops",
        summary: "List scoped Bearer API keys (metadata only, hashes never returned)",
        secured: true,
    },
    EndpointSpec {
        path: "/admin/api/api-keys",
        method: "post",
        tag: "Ops",
        summary: "Generate a new scoped API key (plaintext returned once)",
        secured: true,
    },
    EndpointSpec {
        path: "/admin/api/api-keys/{key_id}",
        method: "delete",
        tag: "Ops",
        summary: "Revoke an active API key immediately",
        secured: true,
    },
    EndpointSpec {
        path: "/admin/api/auth/2fa/status",
        method: "get",
        tag: "Security",
        summary: "Check TOTP 2FA status for the current account",
        secured: true,
    },
    EndpointSpec {
        path: "/admin/api/auth/2fa/setup",
        method: "post",
        tag: "Security",
        summary: "Generate a pending TOTP secret and otpauth URI",
        secured: true,
    },
    EndpointSpec {
        path: "/admin/api/auth/2fa/enable",
        method: "post",
        tag: "Security",
        summary: "Verify 6-digit TOTP code and enable 2FA",
        secured: true,
    },
    EndpointSpec {
        path: "/admin/api/auth/2fa/disable",
        method: "post",
        tag: "Security",
        summary: "Verify current 6-digit TOTP code and disable 2FA",
        secured: true,
    },
    EndpointSpec {
        path: "/admin/api/playlists",
        method: "get",
        tag: "Automation",
        summary: "List Media Library playlists and currently active Auto-DJ source",
        secured: true,
    },
    EndpointSpec {
        path: "/admin/api/playlists",
        method: "post",
        tag: "Automation",
        summary: "Create a named Media Library playlist / mood collection",
        secured: true,
    },
    EndpointSpec {
        path: "/admin/api/playlists/{playlist_id}",
        method: "delete",
        tag: "Automation",
        summary: "Delete a Media Library playlist",
        secured: true,
    },
    EndpointSpec {
        path: "/admin/api/playlists/{playlist_id}/tracks",
        method: "post",
        tag: "Automation",
        summary: "Add a Media Library track to a playlist",
        secured: true,
    },
    EndpointSpec {
        path: "/admin/api/playlists/{playlist_id}/tracks/{library_id}",
        method: "delete",
        tag: "Automation",
        summary: "Remove a Media Library track from a playlist",
        secured: true,
    },
    EndpointSpec {
        path: "/admin/api/automation/schedules",
        method: "get",
        tag: "Automation",
        summary: "List Auto-DJ day/time-slot schedules and currently matched slot",
        secured: true,
    },
    EndpointSpec {
        path: "/admin/api/automation/schedules",
        method: "post",
        tag: "Automation",
        summary: "Create an Auto-DJ day/time-slot schedule rule",
        secured: true,
    },
    EndpointSpec {
        path: "/admin/api/automation/schedules/{schedule_id}",
        method: "patch",
        tag: "Automation",
        summary: "Update or toggle an Auto-DJ time-slot schedule",
        secured: true,
    },
    EndpointSpec {
        path: "/admin/api/automation/schedules/{schedule_id}",
        method: "delete",
        tag: "Automation",
        summary: "Delete an Auto-DJ time-slot schedule",
        secured: true,
    },
    EndpointSpec {
        path: "/admin/api/automation/jingles",
        method: "get",
        tag: "Automation",
        summary: "List scheduled Station IDs and jingle triggers",
        secured: true,
    },
    EndpointSpec {
        path: "/admin/api/automation/jingles",
        method: "post",
        tag: "Automation",
        summary: "Create a recurring track-interval or minute-interval jingle schedule",
        secured: true,
    },
    EndpointSpec {
        path: "/admin/api/automation/jingles/{jingle_id}",
        method: "patch",
        tag: "Automation",
        summary: "Update or toggle a scheduled jingle",
        secured: true,
    },
    EndpointSpec {
        path: "/admin/api/automation/jingles/{jingle_id}",
        method: "delete",
        tag: "Automation",
        summary: "Delete a scheduled jingle",
        secured: true,
    },
    EndpointSpec {
        path: "/admin/api/automation/jingles/{jingle_id}/trigger",
        method: "post",
        tag: "Automation",
        summary: "Manually test-trigger a scheduled jingle with auto-ducking",
        secured: true,
    },
    EndpointSpec {
        path: "/admin/api/play-history",
        method: "get",
        tag: "Automation",
        summary: "List paginated timestamped play history with X-Total-Count header",
        secured: true,
    },
    EndpointSpec {
        path: "/admin/api/play-history/recap",
        method: "get",
        tag: "Automation",
        summary: "Get event recap metrics (top tracks, artists, requesters, and skips)",
        secured: true,
    },
    EndpointSpec {
        path: "/admin/api/play-history/export",
        method: "get",
        tag: "Automation",
        summary: "Export play history setlist as CSV, JSON, or M3U",
        secured: true,
    },
    EndpointSpec {
        path: "/admin/api/audio/meters",
        method: "get",
        tag: "Player",
        summary: "Real-time stereo L/R RMS & peak dBFS VU meters and peak limiter gain reduction",
        secured: true,
    },
    EndpointSpec {
        path: "/admin/api/icecast",
        method: "get",
        tag: "Ops",
        summary: "Get Icecast2 / Shoutcast source relay configuration (password redacted) and live status",
        secured: true,
    },
    EndpointSpec {
        path: "/admin/api/icecast",
        method: "patch",
        tag: "Ops",
        summary: "Persist and hot-apply Icecast2 / Shoutcast source output relay settings",
        secured: true,
    },
    EndpointSpec {
        path: "/admin/api/icecast/reconnect",
        method: "post",
        tag: "Ops",
        summary: "Trigger an immediate reconnect of the active Icecast2 source relay",
        secured: true,
    },
    EndpointSpec {
        path: "/admin/api/display",
        method: "get",
        tag: "Display",
        summary: "Get venue display branding, TV QR configuration, and active public access links",
        secured: true,
    },
    EndpointSpec {
        path: "/admin/api/display",
        method: "patch",
        tag: "Display",
        summary: "Update venue display branding, ticker text, TV QR, visualizer, and guest catalog settings",
        secured: true,
    },
    EndpointSpec {
        path: "/api/public/tv-qr.svg",
        method: "get",
        tag: "Display",
        summary: "Pure-Rust QR SVG for the active public venue access link (TV display)",
        secured: false,
    },
    EndpointSpec {
        path: "/api/public/theme",
        method: "get",
        tag: "Display",
        summary: "Public station branding metadata (venue name and accent color)",
        secured: false,
    },
    EndpointSpec {
        path: "/manifest.webmanifest",
        method: "get",
        tag: "Display",
        summary: "Dynamically branded PWA Web App Manifest reflecting station name and accent color",
        secured: false,
    },
    EndpointSpec {
        path: "/api/public/meters",
        method: "get",
        tag: "Display",
        summary: "Normalized 0..1 stereo output audio levels for the TV visualizer",
        secured: false,
    },
    EndpointSpec {
        path: "/api/public/events",
        method: "get",
        tag: "Display",
        summary: "Bounded public Server-Sent Events stream for instant TV and OBS updates",
        secured: false,
    },
    EndpointSpec {
        path: "/api/public/reactions",
        method: "get",
        tag: "Display",
        summary: "Live crowd reaction tallies and recent burst events for the playing track",
        secured: false,
    },
    EndpointSpec {
        path: "/api/requests/now-playing/react",
        method: "post",
        tag: "Requests",
        summary: "Send a rate-limited crowd reaction (fire, heart, party, clap, dance, hands)",
        secured: true,
    },
    EndpointSpec {
        path: "/api/requests/catalog",
        method: "get",
        tag: "Requests",
        summary: "Browse cached venue Media Library tracks available for instant guest requests",
        secured: true,
    },
    EndpointSpec {
        path: "/api/requests/catalog/playlists",
        method: "get",
        tag: "Requests",
        summary: "List non-empty venue catalog playlists for guest mood/genre filtering",
        secured: true,
    },
    EndpointSpec {
        path: "/api/requests/catalog/{media_id}/request",
        method: "post",
        tag: "Requests",
        summary: "Submit an instant cache-hit track request from the venue catalog",
        secured: true,
    },
    EndpointSpec {
        path: "/api/requests/favorites",
        method: "get",
        tag: "Requests",
        summary: "List the current guest's bookmarked favorite tracks",
        secured: true,
    },
    EndpointSpec {
        path: "/api/requests/favorites/toggle",
        method: "post",
        tag: "Requests",
        summary: "Toggle favorite status for a catalog or playing/queued track",
        secured: true,
    },
    EndpointSpec {
        path: "/api/requests/favorites/{favorite_id}",
        method: "delete",
        tag: "Requests",
        summary: "Remove a track from the current guest's favorites",
        secured: true,
    },
    EndpointSpec {
        path: "/metrics",
        method: "get",
        tag: "Ops",
        summary: "Prometheus text exposition metrics",
        secured: true,
    },
];

pub fn build_openapi_spec() -> Value {
    let bearer_or_cookie = json!([
        { "BearerApiKey": [] },
        { "ApiKeyHeader": [] },
        { "SessionCookie": [] }
    ]);

    let mut paths = Map::new();
    for ep in ENDPOINTS {
        let mut op = Map::new();
        op.insert("tags".to_string(), json!([ep.tag]));
        op.insert("summary".to_string(), json!(ep.summary));
        if ep.secured {
            op.insert("security".to_string(), bearer_or_cookie.clone());
        }
        op.insert("responses".to_string(), json!({ "200": { "description": "OK" } }));

        let path_entry = paths
            .entry(ep.path.to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        if let Value::Object(methods) = path_entry {
            methods.insert(ep.method.to_string(), Value::Object(op));
        }
    }

    json!({
        "openapi": "3.1.0",
        "info": {
            "title": "KlangDeck API",
            "version": env!("CARGO_PKG_VERSION"),
            "summary": "Self-Hosted Music Request Jukebox, Live DJ Console & VBAN Audio Router",
            "description": "Authenticate headless integrations (Stream Deck, Home Assistant, bots, scripts) using `Authorization: Bearer kd_...` or `X-API-Key: kd_...`, created in Admin Dashboard -> System & Insights."
        },
        "servers": [
            { "url": "/", "description": "Current KlangDeck server" }
        ],
        "components": {
            "securitySchemes": {
                "BearerApiKey": {
                    "type": "http",
                    "scheme": "bearer",
                    "bearerFormat": "kd_<48-hex>",
                    "description": "Scoped API key passed via `Authorization: Bearer kd_...`"
                },
                "ApiKeyHeader": {
                    "type": "apiKey",
                    "in": "header",
                    "name": "X-API-Key",
                    "description": "Scoped API key passed via `X-API-Key: kd_...`"
                },
                "SessionCookie": {
                    "type": "apiKey",
                    "in": "cookie",
                    "name": "session_token",
                    "description": "HttpOnly browser session cookie"
                }
            }
        },
        "paths": Value::Object(paths)
    })
}

fn escape_html(raw: &str) -> String {
    raw.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

async fn get_openapi_spec() -> Response {
    let mut resp = Json(build_openapi_spec()).into_response();
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-cache"),
    );
    resp
}

async fn get_api_docs_html() -> Html<String> {
    let mut rows = String::new();
    for ep in ENDPOINTS {
        let tag = escape_html(ep.tag);
        let method_up = ep.method.to_ascii_uppercase();
        let path = escape_html(ep.path);
        let summary = escape_html(ep.summary);
        rows.push_str(&format!(
            "<tr><td><span class=\"badge\">{tag}</span></td><td><code>{method_up}</code></td><td><code>{path}</code></td><td>{summary}</td></tr>"
        ));
    }

    Html(format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="UTF-8">
<meta name="viewport" content="width=device-width, initial-scale=1.0">
<title>KlangDeck API Reference (OpenAPI 3.1)</title>
<link rel="stylesheet" href="/static/css/style.css?v=15">
</head>
<body>
<div class="container" style="max-width: 1080px; margin: 28px auto; padding: 0 16px;">
  <div class="card" style="margin-bottom: 18px;">
    <div style="display:flex; justify-content:space-between; align-items:center; flex-wrap:wrap; gap:12px;">
      <div>
        <h1 style="margin:0 0 6px 0;">KlangDeck REST API (OpenAPI 3.1.0)</h1>
        <p style="margin:0; color:var(--text-secondary);">Headless integration reference for Stream Deck, Home Assistant, Discord/Twitch bots, and scripts.</p>
      </div>
      <div style="display:flex; gap:8px;">
        <a href="/api/openapi.json" class="btn btn-primary btn-sm">Download openapi.json</a>
        <a href="/admin/dashboard" class="btn btn-secondary btn-sm">Admin Dashboard</a>
      </div>
    </div>
    <pre style="margin-top:14px; padding:12px; border-radius:8px; background:rgba(255,255,255,0.04); overflow-x:auto;"><code># Example: trigger playback advance or submit a track with a scoped Bearer API key
curl -X POST -H "Authorization: Bearer kd_your_api_key_here" http://localhost:8000/admin/api/player/advance
curl -X POST -H "X-API-Key: kd_your_api_key_here" -H "Content-Type: application/json" \
  -d '{{"title":"Darude Sandstorm"}}' http://localhost:8000/api/requests/submit</code></pre>
  </div>
  <div class="card">
    <div class="table-responsive">
      <table class="table">
        <thead><tr><th>Group</th><th>Method</th><th>Endpoint</th><th>Description</th></tr></thead>
        <tbody>{rows}</tbody>
      </table>
    </div>
  </div>
</div>
</body>
</html>"#
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn openapi_spec_is_valid_3_1_document_with_security_schemes_and_paths() {
        let spec = build_openapi_spec();
        assert_eq!(spec["openapi"], "3.1.0");
        assert_eq!(spec["info"]["title"], "KlangDeck API");
        assert!(spec["components"]["securitySchemes"]["BearerApiKey"].is_object());
        assert!(spec["components"]["securitySchemes"]["ApiKeyHeader"].is_object());
        let paths = spec["paths"].as_object().expect("paths object");
        assert!(paths.len() >= 45);
        assert!(paths.contains_key("/api/requests/submit"));
        assert!(paths.contains_key("/api/stream/live.mp3"));
        assert!(paths.contains_key("/admin/api/api-keys"));
    }
}
