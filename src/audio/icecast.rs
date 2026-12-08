//! Icecast2 / Shoutcast source output relay fed from `AudioPlayer`'s post-mixer PCM tap.
//!
//! Streams continuous stereo 48 kHz audio (bridged with 20 ms silence frames during gaps)
//! to an external Icecast2 mountpoint via FFmpeg with automatic reconnect backoff,
//! strict config validation, and full credential redaction in logs and API responses.

use chrono::Utc;
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use std::net::IpAddr;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::{broadcast, watch};
use tokio::task::JoinHandle;
use tracing::{info, warn};

use crate::audio::player::AudioPlayer;

pub const ICECAST_SETTINGS_KEY: &str = "icecast_config";

/// 20 ms of stereo 48 kHz s16le silence (960 frames * 4 bytes = 3840 bytes).
const SILENCE_TICK_BYTES: [u8; 3840] = [0u8; 3840];
const SILENCE_TICK_INTERVAL: Duration = Duration::from_millis(20);
const SILENCE_GAP_THRESHOLD: Duration = Duration::from_millis(60);
const HEALTHY_RUN_RESET: Duration = Duration::from_secs(15);
const ICECAST_WRITE_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_STDERR_CAPTURE_BYTES: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IcecastWriteOutcome {
    Ok,
    Reload,
    Closed,
    TimedOut,
}

async fn write_icecast_pcm<W: tokio::io::AsyncWrite + Unpin>(
    writer: &mut W,
    bytes: &[u8],
    reload_rx: &mut watch::Receiver<u64>,
    timeout: Duration,
) -> IcecastWriteOutcome {
    tokio::select! {
        _ = reload_rx.changed() => IcecastWriteOutcome::Reload,
        res = tokio::time::timeout(timeout, writer.write_all(bytes)) => match res {
            Ok(Ok(())) => IcecastWriteOutcome::Ok,
            Ok(Err(_)) => IcecastWriteOutcome::Closed,
            Err(_) => IcecastWriteOutcome::TimedOut,
        },
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IcecastConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub host: String,
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default = "default_mount")]
    pub mount: String,
    #[serde(default = "default_username")]
    pub username: String,
    #[serde(default)]
    pub password: String,
    #[serde(default = "default_format")]
    pub format: String,
    #[serde(default = "default_bitrate")]
    pub bitrate_kbps: u16,
    #[serde(default = "default_stream_name")]
    pub stream_name: String,
    #[serde(default = "default_stream_description")]
    pub stream_description: String,
    #[serde(default = "default_stream_genre")]
    pub stream_genre: String,
    #[serde(default)]
    pub public: bool,
}

fn default_port() -> u16 {
    8000
}
fn default_mount() -> String {
    "/klangdeck.mp3".to_string()
}
fn default_username() -> String {
    "source".to_string()
}
fn default_format() -> String {
    "mp3".to_string()
}
fn default_bitrate() -> u16 {
    192
}
fn default_stream_name() -> String {
    "KlangDeck Radio".to_string()
}
fn default_stream_description() -> String {
    "Live broadcast powered by KlangDeck".to_string()
}
fn default_stream_genre() -> String {
    "Various".to_string()
}

impl Default for IcecastConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            host: String::new(),
            port: default_port(),
            mount: default_mount(),
            username: default_username(),
            password: String::new(),
            format: default_format(),
            bitrate_kbps: default_bitrate(),
            stream_name: default_stream_name(),
            stream_description: default_stream_description(),
            stream_genre: default_stream_genre(),
            public: false,
        }
    }
}

/// Redacted view returned by admin APIs so Icecast passwords are never exposed.
#[derive(Debug, Clone, Serialize)]
pub struct IcecastConfigPublic {
    pub enabled: bool,
    pub host: String,
    pub port: u16,
    pub mount: String,
    pub username: String,
    pub password_configured: bool,
    pub format: String,
    pub bitrate_kbps: u16,
    pub stream_name: String,
    pub stream_description: String,
    pub stream_genre: String,
    pub public: bool,
    pub public_listen_url: Option<String>,
}

impl IcecastConfig {
    pub fn to_public(&self) -> IcecastConfigPublic {
        let public_listen_url = if !self.host.trim().is_empty() && !self.mount.trim().is_empty() {
            let host_fmt = format_host_for_url(&self.host);
            Some(format!("http://{host_fmt}:{}{}", self.port, self.mount))
        } else {
            None
        };
        IcecastConfigPublic {
            enabled: self.enabled,
            host: self.host.clone(),
            port: self.port,
            mount: self.mount.clone(),
            username: self.username.clone(),
            password_configured: !self.password.is_empty(),
            format: self.format.clone(),
            bitrate_kbps: self.bitrate_kbps,
            stream_name: self.stream_name.clone(),
            stream_description: self.stream_description.clone(),
            stream_genre: self.stream_genre.clone(),
            public: self.public,
            public_listen_url,
        }
    }

    /// Validate and normalize all Icecast relay settings, rejecting CLI/URI injection.
    pub fn validate_and_normalize(mut self) -> Result<Self, String> {
        self.host = self.host.trim().to_string();
        if !self.host.is_empty() {
            validate_icecast_host(&self.host)?;
        }
        if self.port == 0 {
            return Err("Icecast port must be between 1 and 65535".to_string());
        }

        let mut mount = self.mount.trim().to_string();
        if mount.is_empty() {
            mount = default_mount();
        }
        if !mount.starts_with('/') {
            mount.insert(0, '/');
        }
        if mount.len() < 2
            || mount.len() > 128
            || mount.contains("..")
            || !mount
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.'))
        {
            return Err(
                "Icecast mountpoint must start with '/' and use only letters, digits, '/', '-', '_', '.'"
                    .to_string(),
            );
        }
        self.mount = mount;

        let user = self.username.trim().to_string();
        let user = if user.is_empty() {
            default_username()
        } else {
            user
        };
        if user.len() > 64
            || user
                .bytes()
                .any(|b| b.is_ascii_control() || matches!(b, b' ' | b'@' | b':' | b'/' | b'?' | b'#'))
        {
            return Err("Invalid Icecast source username".to_string());
        }
        self.username = user;

        if self.password.len() > 256 || self.password.bytes().any(|b| b.is_ascii_control()) {
            return Err("Invalid Icecast source password".to_string());
        }

        self.format = match self.format.trim().to_ascii_lowercase().as_str() {
            "ogg" | "opus" => "ogg".to_string(),
            "mp3" | "" => "mp3".to_string(),
            other => {
                return Err(format!(
                    "Unsupported Icecast format '{other}'; expected 'mp3' or 'ogg'"
                ));
            }
        };

        self.bitrate_kbps = match self.bitrate_kbps {
            0..=80 => 64,
            81..=112 => 96,
            113..=160 => 128,
            161..=224 => 192,
            225..=288 => 256,
            _ => 320,
        };

        self.stream_name = sanitize_ice_text(&self.stream_name, 100, "KlangDeck Radio");
        self.stream_description = sanitize_ice_text(
            &self.stream_description,
            200,
            "Live broadcast powered by KlangDeck",
        );
        self.stream_genre = sanitize_ice_text(&self.stream_genre, 64, "Various");

        if self.enabled {
            if self.host.is_empty() {
                return Err("Icecast host is required when relay is enabled".to_string());
            }
            if self.password.is_empty() {
                return Err("Icecast source password is required when relay is enabled".to_string());
            }
        }

        Ok(self)
    }
}

fn validate_icecast_host(host: &str) -> Result<(), String> {
    if host.len() > 253
        || host.starts_with('-')
        || host
            .bytes()
            .any(|b| b.is_ascii_control() || matches!(b, b' ' | b'@' | b'/' | b'?' | b'#' | b'\\'))
    {
        return Err("Invalid Icecast host".to_string());
    }
    if host.parse::<IpAddr>().is_ok() {
        return Ok(());
    }
    // Validate DNS hostname labels
    let valid_dns = host.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    });
    if !valid_dns {
        return Err("Icecast host must be a valid hostname or IP address".to_string());
    }
    Ok(())
}

fn format_host_for_url(host: &str) -> String {
    let trimmed = host.trim();
    if trimmed.contains(':') && !trimmed.starts_with('[') {
        format!("[{trimmed}]")
    } else {
        trimmed.to_string()
    }
}

fn sanitize_ice_text(raw: &str, max_len: usize, fallback: &str) -> String {
    let clean: String = raw
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .chars()
        .take(max_len)
        .collect();
    if clean.is_empty() {
        fallback.to_string()
    } else {
        clean
    }
}

/// Percent-encode userinfo characters so credentials containing `@`, `:`, `/`, `%`, `#`, etc.
/// never corrupt the `icecast://user:pass@host:port/mount` URI.
pub fn percent_encode_userinfo(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for b in raw.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Scrub both raw and percent-encoded secret values from error text before logging or returning.
pub fn scrub_secret(text: &str, secret: &str) -> String {
    if secret.is_empty() {
        return text.to_string();
    }
    let encoded = percent_encode_userinfo(secret);
    text.replace(secret, "[REDACTED]")
        .replace(&encoded, "[REDACTED]")
}

pub fn build_icecast_ffmpeg_cmd(ffmpeg_path: &str, cfg: &IcecastConfig) -> Command {
    let bin = if ffmpeg_path.is_empty() {
        "ffmpeg"
    } else {
        ffmpeg_path
    };
    let enc_user = percent_encode_userinfo(&cfg.username);
    let enc_pass = percent_encode_userinfo(&cfg.password);
    let host_fmt = format_host_for_url(&cfg.host);
    let icecast_url = format!("icecast://{enc_user}:{enc_pass}@{host_fmt}:{}{}", cfg.port, cfg.mount);
    let bitrate_arg = format!("{}k", cfg.bitrate_kbps);

    let mut cmd = Command::new(bin);
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-f",
        "s16le",
        "-ar",
        "48000",
        "-ac",
        "2",
        "-i",
        "pipe:0",
    ]);

    if cfg.format == "ogg" {
        cmd.args([
            "-c:a",
            "libopus",
            "-b:a",
            &bitrate_arg,
            "-content_type",
            "application/ogg",
            "-f",
            "ogg",
        ]);
    } else {
        cmd.args([
            "-c:a",
            "libmp3lame",
            "-b:a",
            &bitrate_arg,
            "-content_type",
            "audio/mpeg",
            "-f",
            "mp3",
        ]);
    }

    cmd.args([
        "-ice_name",
        &cfg.stream_name,
        "-ice_description",
        &cfg.stream_description,
        "-ice_genre",
        &cfg.stream_genre,
        "-ice_public",
        if cfg.public { "1" } else { "0" },
        &icecast_url,
    ])
    .stdin(Stdio::piped())
    .stdout(Stdio::null())
    .stderr(Stdio::piped())
    .kill_on_drop(true);
    cmd
}

pub async fn load_icecast_config(pool: &SqlitePool) -> IcecastConfig {
    let raw: Option<String> =
        sqlx::query_scalar("SELECT value FROM station_settings WHERE key = ?")
            .bind(ICECAST_SETTINGS_KEY)
            .fetch_optional(pool)
            .await
            .ok()
            .flatten();

    raw.and_then(|s| serde_json::from_str::<IcecastConfig>(&s).ok())
        .unwrap_or_default()
}

pub async fn save_icecast_config(
    pool: &SqlitePool,
    cfg: &IcecastConfig,
) -> Result<(), sqlx::Error> {
    let serialized = serde_json::to_string(cfg).unwrap_or_else(|_| "{}".to_string());
    sqlx::query(
        "INSERT INTO station_settings (key, value, updated_at) VALUES (?, ?, datetime('now')) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = datetime('now')",
    )
    .bind(ICECAST_SETTINGS_KEY)
    .bind(serialized)
    .execute(pool)
    .await?;
    Ok(())
}

#[derive(Debug, Clone, Serialize)]
pub struct IcecastStatus {
    pub state: String,
    pub connected_since: Option<String>,
    pub reconnect_count: u64,
    pub last_error: Option<String>,
}

struct RelayInner {
    config: IcecastConfig,
    state: String,
    connected_since: Option<String>,
    reconnect_count: u64,
    last_error: Option<String>,
    reload_seq: u64,
    task: Option<JoinHandle<()>>,
}

pub struct IcecastRelay {
    ffmpeg_path: String,
    player: AudioPlayer,
    inner: Mutex<RelayInner>,
    reload_tx: watch::Sender<u64>,
}

impl IcecastRelay {
    pub fn new(ffmpeg_path: String, player: AudioPlayer) -> Self {
        let (reload_tx, _) = watch::channel(0u64);
        Self {
            ffmpeg_path,
            player,
            inner: Mutex::new(RelayInner {
                config: IcecastConfig::default(),
                state: "disabled".to_string(),
                connected_since: None,
                reconnect_count: 0,
                last_error: None,
                reload_seq: 0,
                task: None,
            }),
            reload_tx,
        }
    }

    pub fn status(&self) -> IcecastStatus {
        let guard = self.inner.lock().expect("icecast relay lock poisoned");
        IcecastStatus {
            state: guard.state.clone(),
            connected_since: guard.connected_since.clone(),
            reconnect_count: guard.reconnect_count,
            last_error: guard.last_error.clone(),
        }
    }

    /// Apply an updated Icecast configuration, starting, reconnecting, or stopping the relay.
    pub fn apply_config(self: &Arc<Self>, cfg: IcecastConfig) {
        let mut guard = self.inner.lock().expect("icecast relay lock poisoned");
        guard.config = cfg.clone();
        guard.reload_seq = guard.reload_seq.wrapping_add(1);
        let seq = guard.reload_seq;
        let _ = self.reload_tx.send(seq);

        if !cfg.enabled {
            guard.state = "disabled".to_string();
            guard.connected_since = None;
            guard.last_error = None;
            if let Some(handle) = guard.task.take() {
                handle.abort();
            }
            return;
        }

        let needs_spawn = guard.task.as_ref().is_none_or(JoinHandle::is_finished);
        if needs_spawn {
            guard.state = "connecting".to_string();
            let relay = Arc::clone(self);
            let reload_rx = self.reload_tx.subscribe();
            guard.task = Some(tokio::spawn(async move {
                relay.run_supervisor(reload_rx).await;
            }));
        }
    }

    /// Force an immediate disconnect & reconnect of an active Icecast relay.
    pub fn reconnect(self: &Arc<Self>) -> Result<(), String> {
        let mut guard = self.inner.lock().expect("icecast relay lock poisoned");
        if !guard.config.enabled {
            return Err("Icecast relay is currently disabled".to_string());
        }
        guard.reload_seq = guard.reload_seq.wrapping_add(1);
        let _ = self.reload_tx.send(guard.reload_seq);
        Ok(())
    }

    /// Gracefully stop the Icecast relay during server shutdown.
    pub fn stop(&self) {
        let mut guard = self.inner.lock().expect("icecast relay lock poisoned");
        guard.config.enabled = false;
        guard.state = "disabled".to_string();
        guard.connected_since = None;
        guard.reload_seq = guard.reload_seq.wrapping_add(1);
        let _ = self.reload_tx.send(guard.reload_seq);
        if let Some(handle) = guard.task.take() {
            handle.abort();
        }
    }

    async fn run_supervisor(self: Arc<Self>, mut reload_rx: watch::Receiver<u64>) {
        let mut backoff_secs: u64 = 2;
        loop {
            let cfg = {
                let mut guard = self.inner.lock().expect("icecast relay lock poisoned");
                if !guard.config.enabled {
                    guard.state = "disabled".to_string();
                    guard.connected_since = None;
                    return;
                }
                guard.state = "connecting".to_string();
                guard.config.clone()
            };

            let started = tokio::time::Instant::now();
            let exit_err = self.run_single_session(&cfg, &mut reload_rx).await;

            let still_enabled = {
                let mut guard = self.inner.lock().expect("icecast relay lock poisoned");
                guard.connected_since = None;
                if !guard.config.enabled {
                    guard.state = "disabled".to_string();
                    return;
                }
                if let Some(err) = exit_err {
                    guard.state = "error".to_string();
                    guard.last_error = Some(scrub_secret(&err, &cfg.password));
                    guard.reconnect_count = guard.reconnect_count.saturating_add(1);
                } else {
                    guard.state = "connecting".to_string();
                }
                true
            };
            if !still_enabled {
                return;
            }

            if started.elapsed() >= HEALTHY_RUN_RESET {
                backoff_secs = 2;
            }
            let delay = Duration::from_secs(backoff_secs);
            backoff_secs = (backoff_secs * 2).min(30);

            tokio::select! {
                _ = tokio::time::sleep(delay) => {}
                _ = reload_rx.changed() => {
                    backoff_secs = 2;
                }
            }
        }
    }

    async fn run_single_session(
        &self,
        cfg: &IcecastConfig,
        reload_rx: &mut watch::Receiver<u64>,
    ) -> Option<String> {
        let mut cmd = build_icecast_ffmpeg_cmd(&self.ffmpeg_path, cfg);
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(err) => {
                let safe = scrub_secret(&format!("Failed spawning ffmpeg: {err}"), &cfg.password);
                warn!("Icecast relay failed to spawn ffmpeg: {safe}");
                return Some(safe);
            }
        };

        let Some(mut stdin) = child.stdin.take() else {
            let _ = child.kill().await;
            return Some("FFmpeg Icecast stdin pipe unavailable".to_string());
        };
        // Drain stderr continuously in a bounded ring buffer so FFmpeg can never
        // block on a full OS pipe buffer during long streaming sessions.
        let stderr_task = child.stderr.take().map(|mut err_pipe| {
            tokio::spawn(async move {
                let mut ring = Vec::<u8>::new();
                let mut tmp = [0u8; 512];
                loop {
                    match err_pipe.read(&mut tmp).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            ring.extend_from_slice(&tmp[..n]);
                            if ring.len() > MAX_STDERR_CAPTURE_BYTES {
                                let excess = ring.len() - MAX_STDERR_CAPTURE_BYTES;
                                ring.drain(..excess);
                            }
                        }
                    }
                }
                ring
            })
        });

        {
            let mut guard = self.inner.lock().expect("icecast relay lock poisoned");
            guard.state = "streaming".to_string();
            guard.connected_since = Some(Utc::now().to_rfc3339());
            guard.last_error = None;
        }
        info!(
            "📡 Icecast relay started -> {}:{}{} ({} {}k)",
            cfg.host, cfg.port, cfg.mount, cfg.format, cfg.bitrate_kbps
        );

        let mut pcm_rx = self.player.subscribe_pcm_tap();
        let mut last_audio_at = tokio::time::Instant::now()
            .checked_sub(SILENCE_GAP_THRESHOLD)
            .unwrap_or_else(tokio::time::Instant::now);
        let mut silence_tick = tokio::time::interval(SILENCE_TICK_INTERVAL);
        silence_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        let mut reload_requested = false;
        let mut write_failure: Option<&'static str> = None;

        loop {
            tokio::select! {
                _ = reload_rx.changed() => {
                    reload_requested = true;
                    break;
                }
                res = pcm_rx.recv() => match res {
                    Ok(pcm) => {
                        last_audio_at = tokio::time::Instant::now();
                        match write_icecast_pcm(&mut stdin, &pcm, reload_rx, ICECAST_WRITE_TIMEOUT).await {
                            IcecastWriteOutcome::Ok => {}
                            IcecastWriteOutcome::Reload => {
                                reload_requested = true;
                                break;
                            }
                            IcecastWriteOutcome::Closed => {
                                write_failure = Some("Icecast stream connection closed by remote server");
                                break;
                            }
                            IcecastWriteOutcome::TimedOut => {
                                write_failure = Some("Icecast stream stalled while writing audio");
                                break;
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => break,
                },
                _ = silence_tick.tick() => {
                    if last_audio_at.elapsed() >= SILENCE_GAP_THRESHOLD {
                        match write_icecast_pcm(&mut stdin, &SILENCE_TICK_BYTES, reload_rx, ICECAST_WRITE_TIMEOUT).await {
                            IcecastWriteOutcome::Ok => {}
                            IcecastWriteOutcome::Reload => {
                                reload_requested = true;
                                break;
                            }
                            IcecastWriteOutcome::Closed => {
                                write_failure = Some("Icecast stream connection closed by remote server");
                                break;
                            }
                            IcecastWriteOutcome::TimedOut => {
                                write_failure = Some("Icecast stream stalled while writing audio");
                                break;
                            }
                        }
                    }
                }
            }
        }

        drop(stdin);
        let _ = child.kill().await;
        let _ = child.wait().await;

        if reload_requested {
            if let Some(handle) = stderr_task {
                handle.abort();
            }
            info!("📡 Icecast relay reloading configuration...");
            return None;
        }

        let err_buf = if let Some(handle) = stderr_task {
            match tokio::time::timeout(Duration::from_millis(250), handle).await {
                Ok(Ok(bytes)) => bytes,
                _ => Vec::new(),
            }
        } else {
            Vec::new()
        };
        let stderr_text = String::from_utf8_lossy(&err_buf).trim().to_string();
        let reason = if !stderr_text.is_empty() {
            scrub_secret(&stderr_text, &cfg.password)
        } else if let Some(msg) = write_failure {
            msg.to_string()
        } else {
            "Icecast encoder exited unexpectedly".to_string()
        };
        warn!("📡 Icecast relay disconnected: {reason}");
        Some(reason)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icecast_config_validates_fields_encodes_credentials_and_scrubs_secrets() {
        // Enabled without host or password is rejected
        let missing_host = IcecastConfig {
            enabled: true,
            host: String::new(),
            password: "secret".to_string(),
            ..IcecastConfig::default()
        };
        assert!(missing_host.validate_and_normalize().is_err());

        let missing_pass = IcecastConfig {
            enabled: true,
            host: "icecast.example.com".to_string(),
            password: String::new(),
            ..IcecastConfig::default()
        };
        assert!(missing_pass.validate_and_normalize().is_err());

        // Injection / bad host / traversal mount rejected
        let bad_host = IcecastConfig {
            enabled: false,
            host: "-evil-flag".to_string(),
            ..IcecastConfig::default()
        };
        assert!(bad_host.validate_and_normalize().is_err());

        let bad_mount = IcecastConfig {
            enabled: false,
            host: "127.0.0.1".to_string(),
            mount: "/../etc/passwd".to_string(),
            ..IcecastConfig::default()
        };
        assert!(bad_mount.validate_and_normalize().is_err());

        // Valid config normalizes mount, clamps bitrate, encodes special chars, and never exposes password
        let ok = IcecastConfig {
            enabled: true,
            host: "radio.example.com".to_string(),
            port: 8000,
            mount: "live.mp3".to_string(),
            username: "source".to_string(),
            password: "p@ss:word/100%".to_string(),
            format: "mp3".to_string(),
            bitrate_kbps: 200,
            stream_name: "Club Night".to_string(),
            stream_description: "Live".to_string(),
            stream_genre: "House".to_string(),
            public: true,
        }
        .validate_and_normalize()
        .unwrap();

        assert_eq!(ok.mount, "/live.mp3");
        assert_eq!(ok.bitrate_kbps, 192);

        let pub_view = ok.to_public();
        assert!(pub_view.password_configured);
        assert_eq!(
            pub_view.public_listen_url.as_deref(),
            Some("http://radio.example.com:8000/live.mp3")
        );

        let cmd = build_icecast_ffmpeg_cmd("ffmpeg", &ok);
        let args: Vec<String> = cmd
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(args.contains(&"libmp3lame".to_string()));
        assert!(args.contains(&"192k".to_string()));
        let url_arg = args.last().unwrap();
        assert!(url_arg.starts_with("icecast://source:p%40ss%3Aword%2F100%25@radio.example.com:8000/live.mp3"));

        // Secret scrubbing removes both raw and percent-encoded passwords
        let scrubbed = scrub_secret(
            &format!("Error connecting to {url_arg} with p@ss:word/100%"),
            &ok.password,
        );
        assert!(!scrubbed.contains("p@ss"));
        assert!(!scrubbed.contains("p%40ss"));
        assert!(scrubbed.contains("[REDACTED]"));
    }

    #[tokio::test]
    async fn write_icecast_pcm_cancels_stalled_pipe_on_reload_and_times_out() {
        // Tiny 16-byte duplex pipe with nobody reading -> write_all blocks immediately
        let (mut writer, _reader) = tokio::io::duplex(16);
        let (reload_tx, mut reload_rx) = watch::channel(0u64);
        let big_payload = vec![0u8; 1024];

        let tx_bg = reload_tx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(25)).await;
            let _ = tx_bg.send(1);
        });

        let outcome =
            write_icecast_pcm(&mut writer, &big_payload, &mut reload_rx, Duration::from_secs(5))
                .await;
        assert_eq!(outcome, IcecastWriteOutcome::Reload);

        // Without a reload signal, a stalled pipe times out cleanly instead of hanging forever
        let (mut writer2, _reader2) = tokio::io::duplex(16);
        let (_tx2, mut rx2) = watch::channel(0u64);
        let timed_out = write_icecast_pcm(
            &mut writer2,
            &big_payload,
            &mut rx2,
            Duration::from_millis(30),
        )
        .await;
        assert_eq!(timed_out, IcecastWriteOutcome::TimedOut);
    }
}
