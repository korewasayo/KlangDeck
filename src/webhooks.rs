//! Outbound Discord and Telegram webhook notifications for station events
//! (new guest requests, live DJ sessions, vote-skips, and admin test pings).

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::SqlitePool;
use std::time::Duration;
use tracing::warn;

const WEBHOOKS_SETTINGS_KEY: &str = "webhooks_config";
const WEBHOOK_HTTP_TIMEOUT: Duration = Duration::from_secs(10);

const ALLOWED_DISCORD_HOSTS: &[&str] = &[
    "discord.com",
    "discordapp.com",
    "ptb.discord.com",
    "canary.discord.com",
];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WebhookConfig {
    #[serde(default)]
    pub discord_enabled: bool,
    #[serde(default)]
    pub discord_webhook_url: String,
    #[serde(default)]
    pub telegram_enabled: bool,
    #[serde(default)]
    pub telegram_bot_token: String,
    #[serde(default)]
    pub telegram_chat_id: String,
    #[serde(default = "default_true")]
    pub notify_on_new_request: bool,
    #[serde(default = "default_true")]
    pub notify_on_dj_live: bool,
    #[serde(default = "default_true")]
    pub notify_on_skip: bool,
    #[serde(default = "default_true")]
    pub notify_on_silence: bool,
}

fn default_true() -> bool {
    true
}

impl Default for WebhookConfig {
    fn default() -> Self {
        Self {
            discord_enabled: false,
            discord_webhook_url: String::new(),
            telegram_enabled: false,
            telegram_bot_token: String::new(),
            telegram_chat_id: String::new(),
            notify_on_new_request: true,
            notify_on_dj_live: true,
            notify_on_skip: true,
            notify_on_silence: true,
        }
    }
}

/// Redacted view returned by `GET /admin/api/webhooks` so secrets are never exposed in full.
#[derive(Debug, Clone, Serialize)]
pub struct WebhookConfigPublic {
    pub discord_enabled: bool,
    pub discord_configured: bool,
    pub discord_webhook_masked: String,
    pub telegram_enabled: bool,
    pub telegram_configured: bool,
    pub telegram_bot_token_masked: String,
    pub telegram_chat_id: String,
    pub notify_on_new_request: bool,
    pub notify_on_dj_live: bool,
    pub notify_on_skip: bool,
    pub notify_on_silence: bool,
}

impl WebhookConfig {
    pub fn to_public(&self) -> WebhookConfigPublic {
        WebhookConfigPublic {
            discord_enabled: self.discord_enabled,
            discord_configured: !self.discord_webhook_url.is_empty(),
            discord_webhook_masked: mask_secret(&self.discord_webhook_url, 8),
            telegram_enabled: self.telegram_enabled,
            telegram_configured: !self.telegram_bot_token.is_empty()
                && !self.telegram_chat_id.is_empty(),
            telegram_bot_token_masked: mask_secret(&self.telegram_bot_token, 6),
            telegram_chat_id: self.telegram_chat_id.clone(),
            notify_on_new_request: self.notify_on_new_request,
            notify_on_dj_live: self.notify_on_dj_live,
            notify_on_skip: self.notify_on_skip,
            notify_on_silence: self.notify_on_silence,
        }
    }
}

#[derive(Debug, Clone)]
pub enum WebhookNotification {
    NewRequest {
        title: String,
        artist: String,
        requester: String,
        source_type: String,
        status: String,
        dedication: String,
    },
    DjLive {
        username: String,
    },
    TrackSkipped {
        title: String,
        artist: String,
        reason: String,
    },
    SilenceAlert {
        title: String,
        artist: String,
        silent_secs: u32,
        recovered_to: Option<String>,
    },
    Test {
        triggered_by: String,
    },
}

#[derive(Debug, Clone, Serialize)]
pub struct WebhookDeliveryReport {
    pub discord: Option<Result<String, String>>,
    pub telegram: Option<Result<String, String>>,
}

fn mask_secret(raw: &str, visible_suffix: usize) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() <= visible_suffix {
        return "••••".to_string();
    }
    let suffix: String = chars[chars.len() - visible_suffix..].iter().collect();
    format!("••••{suffix}")
}

/// Strictly validate a Discord webhook URL against official Discord hosts (prevents SSRF).
pub fn validate_discord_webhook_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if trimmed.len() > 512 || trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("Discord webhook URL contains invalid characters or is too long".to_string());
    }
    let Some(rest) = trimmed.strip_prefix("https://") else {
        return Err("Discord webhook URL must use https://".to_string());
    };
    let Some((authority, path)) = rest.split_once('/') else {
        return Err("Invalid Discord webhook URL path".to_string());
    };
    if authority.contains('@') || authority.contains(':') {
        return Err("Discord webhook URL must not include credentials or custom ports".to_string());
    }
    let host = authority.to_ascii_lowercase();
    if !ALLOWED_DISCORD_HOSTS.contains(&host.as_str()) {
        return Err(
            "Discord webhook URL must point to discord.com or discordapp.com".to_string(),
        );
    }
    if !path.starts_with("api/webhooks/") || path.len() < "api/webhooks/1/a".len() {
        return Err("Discord webhook URL path must start with /api/webhooks/".to_string());
    }
    Ok(trimmed.to_string())
}

/// Validate a Telegram bot token (`<digits>:<token>`).
pub fn validate_telegram_bot_token(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if trimmed.len() > 128 {
        return Err("Telegram bot token is too long".to_string());
    }
    let Some((bot_id, secret)) = trimmed.split_once(':') else {
        return Err("Telegram bot token must match <digits>:<secret>".to_string());
    };
    if bot_id.is_empty()
        || !bot_id.bytes().all(|b| b.is_ascii_digit())
        || secret.len() < 10
        || !secret
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err("Invalid Telegram bot token format".to_string());
    }
    Ok(trimmed.to_string())
}

/// Validate a Telegram chat ID (signed integer or `@channel_username`).
pub fn validate_telegram_chat_id(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if trimmed.len() > 64 {
        return Err("Telegram chat ID is too long".to_string());
    }
    if let Some(handle) = trimmed.strip_prefix('@') {
        if handle.len() >= 3
            && handle
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            return Ok(trimmed.to_string());
        }
        return Err("Invalid Telegram @channel handle".to_string());
    }
    let digits = trimmed.strip_prefix('-').unwrap_or(trimmed);
    if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(trimmed.to_string());
    }
    Err("Telegram chat ID must be numeric or start with @".to_string())
}

pub async fn load_webhook_config(pool: &SqlitePool) -> WebhookConfig {
    let raw: Option<String> =
        sqlx::query_scalar("SELECT value FROM station_settings WHERE key = ?")
            .bind(WEBHOOKS_SETTINGS_KEY)
            .fetch_optional(pool)
            .await
            .ok()
            .flatten();

    raw.and_then(|s| serde_json::from_str::<WebhookConfig>(&s).ok())
        .unwrap_or_default()
}

pub async fn save_webhook_config(
    pool: &SqlitePool,
    cfg: &WebhookConfig,
) -> Result<(), sqlx::Error> {
    let serialized = serde_json::to_string(cfg).unwrap_or_else(|_| "{}".to_string());
    sqlx::query(
        "INSERT INTO station_settings (key, value, updated_at) VALUES (?, ?, datetime('now')) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = datetime('now')",
    )
    .bind(WEBHOOKS_SETTINGS_KEY)
    .bind(serialized)
    .execute(pool)
    .await?;
    Ok(())
}

fn escape_telegram_html(raw: &str) -> String {
    raw.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

pub fn build_discord_payload(event: &WebhookNotification) -> Value {
    match event {
        WebhookNotification::NewRequest {
            title,
            artist,
            requester,
            source_type,
            status,
            dedication,
        } => {
            let mut fields = vec![
                json!({"name": "Requested By", "value": requester, "inline": true}),
                json!({"name": "Source", "value": source_type, "inline": true}),
                json!({"name": "Status", "value": status, "inline": true}),
            ];
            if !dedication.trim().is_empty() {
                fields.push(json!({"name": "Dedication", "value": dedication, "inline": false}));
            }
            json!({
                "embeds": [{
                    "title": "🎵 New Music Request",
                    "description": format!("**{title}** — {artist}"),
                    "color": 0x1DB954u32,
                    "fields": fields,
                }]
            })
        }
        WebhookNotification::DjLive { username } => json!({
            "embeds": [{
                "title": "🎤 Live DJ On Air",
                "description": format!("**{username}** connected to the live DJ microphone console."),
                "color": 0xE91E63u32,
            }]
        }),
        WebhookNotification::TrackSkipped {
            title,
            artist,
            reason,
        } => json!({
            "embeds": [{
                "title": "⏭️ Track Skipped",
                "description": format!("**{title}** — {artist}\nReason: {reason}"),
                "color": 0xF59E0Bu32,
            }]
        }),
        WebhookNotification::SilenceAlert {
            title,
            artist,
            silent_secs,
            recovered_to,
        } => {
            let recovery = recovered_to
                .as_deref()
                .map(|next| format!("Recovered to **{next}**"))
                .unwrap_or_else(|| "Playback stopped (queue empty)".to_string());
            json!({
                "embeds": [{
                    "title": "🔇 Silence Watchdog Auto-Failover",
                    "description": format!("Detected **{silent_secs}s** of silence on **{title}** — {artist}.\n{recovery}"),
                    "color": 0xEF4444u32,
                }]
            })
        }
        WebhookNotification::Test { triggered_by } => json!({
            "embeds": [{
                "title": "✅ KlangDeck Webhook Test",
                "description": format!("Test notification triggered by **{triggered_by}**."),
                "color": 0x1DB954u32,
            }]
        }),
    }
}

pub fn build_telegram_payload(chat_id: &str, event: &WebhookNotification) -> Value {
    let text = match event {
        WebhookNotification::NewRequest {
            title,
            artist,
            requester,
            source_type,
            status,
            dedication,
        } => {
            let mut msg = format!(
                "🎵 <b>New Music Request</b>\n<b>{}</b> — {}\nBy: {} | Source: {} | Status: {}",
                escape_telegram_html(title),
                escape_telegram_html(artist),
                escape_telegram_html(requester),
                escape_telegram_html(source_type),
                escape_telegram_html(status),
            );
            if !dedication.trim().is_empty() {
                msg.push_str(&format!("\n💬 <i>{}</i>", escape_telegram_html(dedication)));
            }
            msg
        }
        WebhookNotification::DjLive { username } => format!(
            "🎤 <b>Live DJ On Air</b>\n<b>{}</b> started broadcasting.",
            escape_telegram_html(username)
        ),
        WebhookNotification::TrackSkipped {
            title,
            artist,
            reason,
        } => format!(
            "⏭️ <b>Track Skipped</b>\n<b>{}</b> — {}\nReason: {}",
            escape_telegram_html(title),
            escape_telegram_html(artist),
            escape_telegram_html(reason)
        ),
        WebhookNotification::SilenceAlert {
            title,
            artist,
            silent_secs,
            recovered_to,
        } => {
            let recovery = recovered_to
                .as_deref()
                .map(|next| format!("Recovered to <b>{}</b>", escape_telegram_html(next)))
                .unwrap_or_else(|| "Playback stopped (queue empty)".to_string());
            format!(
                "🔇 <b>Silence Watchdog Auto-Failover</b>\nDetected <b>{silent_secs}s</b> of silence on <b>{}</b> — {}\n{recovery}",
                escape_telegram_html(title),
                escape_telegram_html(artist),
            )
        }
        WebhookNotification::Test { triggered_by } => format!(
            "✅ <b>KlangDeck Webhook Test</b>\nTriggered by <b>{}</b>.",
            escape_telegram_html(triggered_by)
        ),
    };
    json!({
        "chat_id": chat_id,
        "text": text,
        "parse_mode": "HTML",
        "disable_web_page_preview": true,
    })
}

fn should_send_event(cfg: &WebhookConfig, event: &WebhookNotification) -> bool {
    match event {
        WebhookNotification::NewRequest { .. } => cfg.notify_on_new_request,
        WebhookNotification::DjLive { .. } => cfg.notify_on_dj_live,
        WebhookNotification::TrackSkipped { .. } => cfg.notify_on_skip,
        WebhookNotification::SilenceAlert { .. } => cfg.notify_on_silence,
        WebhookNotification::Test { .. } => true,
    }
}

async fn post_json(client: &reqwest::Client, url: &str, body: &Value) -> Result<String, String> {
    let resp = client
        .post(url)
        .json(body)
        .send()
        .await
        .map_err(|e| format!("HTTP request failed: {}", e.without_url()))?;
    let status = resp.status();
    if status.is_success() {
        Ok(format!("HTTP {}", status.as_u16()))
    } else {
        Err(format!("HTTP {}", status.as_u16()))
    }
}

/// Deliver a notification synchronously (used by the admin test endpoint and tests).
pub async fn deliver_webhook_notification(
    cfg: &WebhookConfig,
    event: &WebhookNotification,
) -> WebhookDeliveryReport {
    deliver_webhook_notification_with_endpoints(cfg, event, None, None).await
}

async fn deliver_webhook_notification_with_endpoints(
    cfg: &WebhookConfig,
    event: &WebhookNotification,
    discord_url_override: Option<&str>,
    telegram_url_override: Option<&str>,
) -> WebhookDeliveryReport {
    if !should_send_event(cfg, event) {
        return WebhookDeliveryReport {
            discord: None,
            telegram: None,
        };
    }

    let client = match reqwest::Client::builder()
        .timeout(WEBHOOK_HTTP_TIMEOUT)
        .user_agent("KlangDeck/0.1")
        .build()
    {
        Ok(c) => c,
        Err(err) => {
            let msg = format!("Client init error: {err}");
            return WebhookDeliveryReport {
                discord: cfg.discord_enabled.then(|| Err(msg.clone())),
                telegram: cfg.telegram_enabled.then_some(Err(msg)),
            };
        }
    };

    let discord_res = if cfg.discord_enabled && !cfg.discord_webhook_url.is_empty() {
        let target = discord_url_override.unwrap_or(&cfg.discord_webhook_url);
        let payload = build_discord_payload(event);
        Some(post_json(&client, target, &payload).await)
    } else {
        None
    };

    let telegram_res = if cfg.telegram_enabled
        && !cfg.telegram_bot_token.is_empty()
        && !cfg.telegram_chat_id.is_empty()
    {
        let default_tg = format!(
            "https://api.telegram.org/bot{}/sendMessage",
            cfg.telegram_bot_token
        );
        let target = telegram_url_override.unwrap_or(&default_tg);
        let payload = build_telegram_payload(&cfg.telegram_chat_id, event);
        Some(post_json(&client, target, &payload).await)
    } else {
        None
    };

    WebhookDeliveryReport {
        discord: discord_res,
        telegram: telegram_res,
    }
}

/// Fire-and-forget async webhook dispatch so HTTP handlers never block on third-party APIs.
pub fn spawn_webhook_dispatch(pool: SqlitePool, event: WebhookNotification) {
    tokio::spawn(async move {
        let cfg = load_webhook_config(&pool).await;
        if !cfg.discord_enabled && !cfg.telegram_enabled {
            return;
        }
        let report = deliver_webhook_notification(&cfg, &event).await;
        if let Some(Err(err)) = report.discord {
            warn!("Discord webhook delivery failed: {err}");
        }
        if let Some(Err(err)) = report.telegram {
            warn!("Telegram webhook delivery failed: {err}");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{routing::post, Json, Router};
    use std::sync::{Arc, Mutex};

    #[test]
    fn validates_discord_and_telegram_credentials_strictly() {
        assert!(validate_discord_webhook_url(
            "https://discord.com/api/webhooks/123456789/abcdefTOKEN"
        )
        .is_ok());
        assert!(validate_discord_webhook_url("http://discord.com/api/webhooks/1/a").is_err());
        assert!(validate_discord_webhook_url("https://127.0.0.1/api/webhooks/1/a").is_err());
        assert!(validate_discord_webhook_url("https://169.254.169.254/latest").is_err());
        assert!(validate_discord_webhook_url("https://discord.com/other/path").is_err());

        assert!(validate_telegram_bot_token("123456789:AAH_valid_Token-12345").is_ok());
        assert!(validate_telegram_bot_token("not_a_token").is_err());
        assert!(validate_telegram_bot_token("123:short").is_err());

        assert!(validate_telegram_chat_id("-1001234567890").is_ok());
        assert!(validate_telegram_chat_id("@klangdeck_mods").is_ok());
        assert!(validate_telegram_chat_id("bad chat!").is_err());
    }

    #[tokio::test]
    async fn delivers_formatted_discord_and_telegram_payloads_to_mock_endpoints() {
        let received: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
        let rec_d = Arc::clone(&received);
        let rec_t = Arc::clone(&received);

        let app = Router::new()
            .route(
                "/discord",
                post(move |Json(body): Json<Value>| {
                    let rec = Arc::clone(&rec_d);
                    async move {
                        rec.lock().unwrap().push(("discord".to_string(), body));
                        axum::http::StatusCode::NO_CONTENT
                    }
                }),
            )
            .route(
                "/telegram",
                post(move |Json(body): Json<Value>| {
                    let rec = Arc::clone(&rec_t);
                    async move {
                        rec.lock().unwrap().push(("telegram".to_string(), body));
                        axum::http::StatusCode::OK
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let cfg = WebhookConfig {
            discord_enabled: true,
            discord_webhook_url: "https://discord.com/api/webhooks/1/abc".to_string(),
            telegram_enabled: true,
            telegram_bot_token: "123456:AAH_valid_Token-12345".to_string(),
            telegram_chat_id: "-100999".to_string(),
            notify_on_new_request: true,
            notify_on_dj_live: true,
            notify_on_skip: true,
            notify_on_silence: true,
        };
        let event = WebhookNotification::NewRequest {
            title: "Song <Live>".to_string(),
            artist: "A & B".to_string(),
            requester: "guest1".to_string(),
            source_type: "text_request".to_string(),
            status: "pending".to_string(),
            dedication: "For <all>".to_string(),
        };

        let discord_url = format!("http://{addr}/discord");
        let telegram_url = format!("http://{addr}/telegram");
        let report = deliver_webhook_notification_with_endpoints(
            &cfg,
            &event,
            Some(&discord_url),
            Some(&telegram_url),
        )
        .await;
        server.abort();

        assert!(report.discord.unwrap().is_ok());
        assert!(report.telegram.unwrap().is_ok());

        let payloads = received.lock().unwrap();
        assert_eq!(payloads.len(), 2);
        let d_body = &payloads.iter().find(|(k, _)| k == "discord").unwrap().1;
        assert!(d_body["embeds"][0]["description"]
            .as_str()
            .unwrap()
            .contains("Song <Live>"));

        let t_body = &payloads.iter().find(|(k, _)| k == "telegram").unwrap().1;
        assert_eq!(t_body["chat_id"], "-100999");
        // Telegram HTML must escape angle brackets & ampersands
        let t_text = t_body["text"].as_str().unwrap();
        assert!(t_text.contains("Song &lt;Live&gt;"));
        assert!(t_text.contains("A &amp; B"));
        assert!(t_text.contains("For &lt;all&gt;"));

        let silence_ev = WebhookNotification::SilenceAlert {
            title: "Stalled <Stream>".to_string(),
            artist: "Live".to_string(),
            silent_secs: 15,
            recovered_to: Some("Backup <Mix>".to_string()),
        };
        let d_sil = build_discord_payload(&silence_ev);
        assert!(d_sil["embeds"][0]["title"]
            .as_str()
            .unwrap()
            .contains("Silence Watchdog"));
        assert!(d_sil["embeds"][0]["description"]
            .as_str()
            .unwrap()
            .contains("15s"));
        let t_sil = build_telegram_payload("-100999", &silence_ev);
        let t_sil_text = t_sil["text"].as_str().unwrap();
        assert!(t_sil_text.contains("Stalled &lt;Stream&gt;"));
        assert!(t_sil_text.contains("Backup &lt;Mix&gt;"));
    }
}
