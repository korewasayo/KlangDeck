//! Audio download, search preview, and live-stream resolution via `yt-dlp` and `spotdl`.

use serde_json::Value;
use sqlx::SqlitePool;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{broadcast, Semaphore};
use tracing::{error, info, warn};

use crate::config::AppConfig;
use crate::database::models::{add_audit_log, load_station_rules};
use crate::security::file_validator::{extract_mp3_metadata, sanitize_metadata_value, Mp3Metadata};
use crate::security::tokens::random_urlsafe_token;
use crate::web::app::{AppEvent, DownloadQueueGuard};

#[derive(Debug, Clone, serde::Serialize, PartialEq)]
pub struct SearchPreviewItem {
    pub title: String,
    pub artist: String,
    pub url: String,
    pub duration_seconds: f64,
    pub thumbnail_url: String,
}

#[derive(Debug, Clone)]
pub struct ExtractedMedia {
    pub url: String,
    pub http_headers: HashMap<String, String>,
    pub proxy: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum DownloadOutcome {
    File {
        mp3_path: PathBuf,
        title: String,
        artist: String,
        thumbnail_url: String,
        duration_seconds: f64,
        has_embedded_cover: bool,
        webpage_url: String,
    },
    LiveStream {
        title: String,
        artist: String,
        thumbnail_url: String,
        source_url: String,
    },
}

const MAX_URL_LEN: usize = 2048;
const MAX_SEARCH_QUERY_LEN: usize = 300;

const ALLOWED_MEDIA_HOSTS: &[&str] = &[
    "youtube.com",
    "youtu.be",
    "spotify.com",
    "spotify.link",
    "soundcloud.com",
    "snd.sc",
    "bandcamp.com",
    "mixcloud.com",
    "twitch.tv",
    "vimeo.com",
    "dailymotion.com",
    "audiomack.com",
    "deezer.com",
];

const SPOTIFY_HOSTS: &[&str] = &["spotify.com", "spotify.link"];

const BLOCKED_URI_PREFIXES: &[&str] = &[
    "file:",
    "ftp:",
    "ftps:",
    "data:",
    "javascript:",
    "smb:",
    "mailto:",
    "about:",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValidatedQuery {
    SpotifyUrl(String),
    MediaUrl(String),
    Search(String),
}

fn host_matches_domain(host: &str, domain: &str) -> bool {
    host == domain
        || (host.len() > domain.len()
            && host.ends_with(domain)
            && host.as_bytes()[host.len() - domain.len() - 1] == b'.')
}

fn extract_http_host(url: &str) -> Result<String, String> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Err("URL must not be empty.".to_string());
    }
    if trimmed.len() > MAX_URL_LEN {
        return Err("URL is too long.".to_string());
    }
    if trimmed.starts_with('-') {
        return Err("URL must not start with '-'.".to_string());
    }
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("URL contains invalid whitespace or control characters.".to_string());
    }

    let rest = if let Some(r) = trimmed.strip_prefix("https://") {
        r
    } else if let Some(r) = trimmed.strip_prefix("http://") {
        r
    } else if trimmed
        .get(..8)
        .is_some_and(|p| p.eq_ignore_ascii_case("https://"))
    {
        &trimmed[8..]
    } else if trimmed
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("http://"))
    {
        &trimmed[7..]
    } else {
        return Err("Only http:// and https:// URLs are allowed.".to_string());
    };

    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() {
        return Err("URL is missing a host.".to_string());
    }
    if authority.contains('@') {
        return Err("URLs with embedded credentials are not allowed.".to_string());
    }
    if authority.starts_with('[') || authority.contains(']') {
        return Err("Direct IPv6 host URLs are not allowed.".to_string());
    }

    let host_part = match authority.split_once(':') {
        Some((h, port_str)) => {
            if port_str.is_empty() || port_str.parse::<u16>().is_err() {
                return Err("URL contains an invalid port.".to_string());
            }
            h
        }
        None => authority,
    };

    let host = host_part.to_ascii_lowercase();
    if host.is_empty()
        || host.starts_with('.')
        || host.ends_with('.')
        || host.split('.').any(|label| {
            label.is_empty()
                || !label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
    {
        return Err("URL contains an invalid hostname.".to_string());
    }

    Ok(host)
}

/// Validate that `raw` is an `http(s)://` URL belonging to an allowlisted media host.
pub fn validate_media_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let host = extract_http_host(trimmed)?;
    if !ALLOWED_MEDIA_HOSTS
        .iter()
        .any(|domain| host_matches_domain(&host, domain))
    {
        return Err(format!("Unsupported media host '{host}'."));
    }
    Ok(trimmed.to_string())
}

/// Validate a user-supplied song request (URL or plain search query) against
/// CLI argument injection and disallowed URL schemes/hosts.
pub fn validate_download_query(raw: &str) -> Result<ValidatedQuery, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Song title or link is required.".to_string());
    }
    if trimmed.chars().any(|c| c.is_control()) {
        return Err("Query contains invalid control characters.".to_string());
    }
    if trimmed.starts_with('-') {
        return Err("Query must not start with '-'.".to_string());
    }

    let lower = trimmed.to_ascii_lowercase();
    if BLOCKED_URI_PREFIXES.iter().any(|p| lower.starts_with(p)) {
        return Err("Unsupported URL scheme.".to_string());
    }

    if trimmed.contains("://") {
        let validated_url = validate_media_url(trimmed)?;
        let host = extract_http_host(&validated_url)?;
        if SPOTIFY_HOSTS
            .iter()
            .any(|domain| host_matches_domain(&host, domain))
        {
            return Ok(ValidatedQuery::SpotifyUrl(validated_url));
        }
        return Ok(ValidatedQuery::MediaUrl(validated_url));
    }

    if trimmed.chars().count() > MAX_SEARCH_QUERY_LEN {
        return Err("Search query is too long.".to_string());
    }

    Ok(ValidatedQuery::Search(trimmed.to_string()))
}

fn build_extract_media_cmd(ytdlp_bin: &str, source_url: &str, proxy: Option<&str>) -> Command {
    let mut cmd = Command::new(ytdlp_bin);
    cmd.args([
        "--dump-single-json",
        "--no-playlist",
        "--format",
        "bestaudio/best",
        "--quiet",
        "--no-warnings",
        "--retries",
        "3",
        "--extractor-retries",
        "3",
        "--socket-timeout",
        "20",
    ]);
    if let Some(p) = proxy {
        cmd.args(["--proxy", p]);
    }
    cmd.arg("--").arg(source_url);
    cmd
}

fn build_spotdl_cmd(
    spotdl_bin: &str,
    url: &str,
    output_template: &str,
    proxy: Option<&str>,
) -> Command {
    let mut cmd = Command::new(spotdl_bin);
    cmd.args(["--output", output_template, "--format", "mp3"]);
    if let Some(p) = proxy {
        cmd.args(["--proxy", p]);
    }
    cmd.arg("--").arg(url);
    cmd
}

fn build_ytdlp_probe_cmd(
    ytdlp_bin: &str,
    target: &str,
    is_url: bool,
    proxy: Option<&str>,
) -> Command {
    let mut cmd = Command::new(ytdlp_bin);
    cmd.args([
        "--dump-single-json",
        "--no-download",
        "--format",
        "bestaudio/best",
        "--quiet",
        "--no-warnings",
        "--retries",
        "3",
        "--fragment-retries",
        "3",
        "--extractor-retries",
        "3",
        "--socket-timeout",
        "20",
    ]);
    if is_url {
        cmd.arg("--no-playlist");
    }
    if let Some(p) = proxy {
        cmd.args(["--proxy", p]);
    }
    cmd.arg("--").arg(target);
    cmd
}

fn build_ytdlp_download_cmd(
    ytdlp_bin: &str,
    webpage_url: &str,
    output_template: &str,
    ffmpeg_location: &str,
    proxy: Option<&str>,
) -> Command {
    let mut cmd = Command::new(ytdlp_bin);
    cmd.args([
        "--no-playlist",
        "--format",
        "bestaudio/best",
        "--extract-audio",
        "--audio-format",
        "mp3",
        "--audio-quality",
        "192K",
        "--output",
        output_template,
        "--quiet",
        "--no-warnings",
        "--retries",
        "3",
        "--fragment-retries",
        "3",
        "--extractor-retries",
        "3",
        "--socket-timeout",
        "20",
    ]);
    if !ffmpeg_location.is_empty() {
        cmd.args(["--ffmpeg-location", ffmpeg_location]);
    }
    if let Some(p) = proxy {
        cmd.args(["--proxy", p]);
    }
    cmd.arg("--").arg(webpage_url);
    cmd
}

fn build_ytdlp_search_cmd(
    ytdlp_bin: &str,
    target: &str,
    is_url: bool,
    proxy: Option<&str>,
) -> Command {
    let mut cmd = Command::new(ytdlp_bin);
    cmd.args([
        "--flat-playlist",
        "--dump-json",
        "--no-download",
        "--quiet",
        "--no-warnings",
        "--socket-timeout",
        "15",
    ]);
    if is_url {
        cmd.arg("--no-playlist");
    }
    if let Some(p) = proxy {
        cmd.args(["--proxy", p]);
    }
    cmd.arg("--").arg(target);
    cmd
}

fn build_ytdlp_playlist_cmd(
    ytdlp_bin: &str,
    url: &str,
    max_items: usize,
    proxy: Option<&str>,
) -> Command {
    let limit = max_items.clamp(1, 50).to_string();
    let mut cmd = Command::new(ytdlp_bin);
    cmd.args([
        "--flat-playlist",
        "--yes-playlist",
        "--dump-json",
        "--no-download",
        "--playlist-end",
        &limit,
        "--quiet",
        "--no-warnings",
        "--ignore-errors",
        "--socket-timeout",
        "20",
    ]);
    if let Some(p) = proxy {
        cmd.args(["--proxy", p]);
    }
    cmd.arg("--").arg(url);
    cmd
}

/// Parse a `spotdl save --save-file` JSON array into bounded `SearchPreviewItem` entries.
pub fn parse_spotdl_save_json(raw: &[u8], limit: usize) -> Vec<SearchPreviewItem> {
    let clamped = limit.clamp(1, 50);
    let Ok(Value::Array(entries)) = serde_json::from_slice::<Value>(raw) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(entries.len().min(clamped));
    for item in entries {
        if out.len() >= clamped {
            break;
        }
        let Some(url) = item
            .get("url")
            .and_then(|v| v.as_str())
            .and_then(|u| validate_media_url(u).ok())
        else {
            continue;
        };
        let title = sanitize_metadata_value(item.get("name").and_then(|v| v.as_str()), 200);
        if title.is_empty() {
            continue;
        }
        let artist_raw = item
            .get("artists")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|x| x.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .or_else(|| item.get("artist").and_then(|v| v.as_str()).map(String::from))
            .unwrap_or_default();
        let artist = {
            let clean = sanitize_metadata_value(Some(&artist_raw), 200);
            if clean.is_empty() {
                "Unknown Artist".to_string()
            } else {
                clean
            }
        };
        let duration_seconds = item
            .get("duration")
            .and_then(|v| v.as_f64())
            .filter(|d| d.is_finite() && *d > 0.0)
            .unwrap_or(0.0);
        let thumbnail_url = sanitize_http_thumbnail(item.get("cover_url").and_then(|v| v.as_str()));

        out.push(SearchPreviewItem {
            title,
            artist,
            duration_seconds,
            thumbnail_url,
            url,
        });
    }
    out
}

/// Resolve a YouTube, SoundCloud, Bandcamp, or Spotify playlist URL into up to `max_items`
/// individual track entries without downloading audio yet.
pub async fn resolve_playlist_async(
    raw_url: &str,
    ytdlp_path: &str,
    spotdl_path: &str,
    proxies: &[String],
    max_items: usize,
    timeout: Duration,
) -> Result<Vec<SearchPreviewItem>, String> {
    let clamped = max_items.clamp(1, 50);
    match validate_download_query(raw_url)? {
        ValidatedQuery::Search(_) => {
            Err("Playlist import requires a valid YouTube, Spotify, or SoundCloud URL.".to_string())
        }
        ValidatedQuery::MediaUrl(url) => {
            let ytdlp_bin = if ytdlp_path.is_empty() {
                "yt-dlp"
            } else {
                ytdlp_path
            };
            let mut last_error = "Playlist resolution failed.".to_string();
            for proxy in proxy_attempts(proxies) {
                let cmd = build_ytdlp_playlist_cmd(ytdlp_bin, &url, clamped, proxy);
                match run_command_with_timeout(cmd, timeout, "yt-dlp playlist").await {
                    Ok(out) if out.status.success() => {
                        let items = parse_ytdlp_search_lines(&out.stdout, clamped);
                        if !items.is_empty() {
                            return Ok(items);
                        }
                        last_error = "No playable tracks found in playlist.".to_string();
                    }
                    Ok(out) => {
                        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
                        last_error = if err.is_empty() {
                            format!("yt-dlp exited with {}", out.status)
                        } else {
                            err
                        };
                    }
                    Err(err) => last_error = err,
                }
            }
            Err(last_error)
        }
        ValidatedQuery::SpotifyUrl(url) => {
            let spotdl_bin = if spotdl_path.is_empty() {
                "spotdl"
            } else {
                spotdl_path
            };
            let tmp_dir = tempfile::tempdir()
                .map_err(|e| format!("Failed creating temp dir for Spotify playlist: {e}"))?;
            let save_file = tmp_dir.path().join("playlist.spotdl");
            let mut last_error = "Spotify playlist resolution failed.".to_string();
            for proxy in proxy_attempts(proxies) {
                let mut cmd = Command::new(spotdl_bin);
                cmd.arg("save").arg("--save-file").arg(&save_file);
                if let Some(p) = proxy {
                    cmd.args(["--proxy", p]);
                }
                cmd.arg("--").arg(&url);
                match run_command_with_timeout(cmd, timeout, "spotdl playlist save").await {
                    Ok(out) if out.status.success() && save_file.is_file() => {
                        if let Ok(bytes) = fs::read(&save_file) {
                            let items = parse_spotdl_save_json(&bytes, clamped);
                            if !items.is_empty() {
                                return Ok(items);
                            }
                        }
                        last_error = "Spotify playlist contained no tracks.".to_string();
                    }
                    Ok(out) => {
                        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
                        last_error = if err.is_empty() {
                            format!("spotdl exited with {}", out.status)
                        } else {
                            err
                        };
                    }
                    Err(err) => last_error = err,
                }
            }
            Err(last_error)
        }
    }
}

fn sanitize_http_thumbnail(raw: Option<&str>) -> String {
    raw.map(str::trim)
        .filter(|s| {
            s.len() <= MAX_URL_LEN
                && !s.chars().any(|c| c.is_control() || c.is_whitespace())
                && (s.starts_with("https://") || s.starts_with("http://"))
        })
        .unwrap_or("")
        .to_string()
}

/// Parse newline-delimited JSON objects returned by `yt-dlp --flat-playlist --dump-json`.
pub fn parse_ytdlp_search_lines(stdout: &[u8], max_items: usize) -> Vec<SearchPreviewItem> {
    let text = String::from_utf8_lossy(stdout);
    let mut items = Vec::new();

    for line in text.lines() {
        if items.len() >= max_items {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() || !trimmed.starts_with('{') {
            continue;
        }
        let Ok(obj) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };

        let live_status = obj
            .get("live_status")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if live_status == "is_upcoming" {
            continue;
        }

        let resolved_url = obj
            .get("webpage_url")
            .and_then(|v| v.as_str())
            .or_else(|| obj.get("url").and_then(|v| v.as_str()))
            .and_then(|u| validate_media_url(u).ok())
            .or_else(|| {
                obj.get("id")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|id| {
                        (6..=32).contains(&id.len())
                            && id
                                .bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
                    })
                    .map(|id| format!("https://www.youtube.com/watch?v={id}"))
            });

        let Some(url) = resolved_url else {
            continue;
        };

        let title = sanitize_metadata_value(obj.get("title").and_then(|v| v.as_str()), 200);
        if title.is_empty() {
            continue;
        }

        let raw_artist = sanitize_metadata_value(
            obj.get("channel")
                .and_then(|v| v.as_str())
                .or_else(|| obj.get("uploader").and_then(|v| v.as_str()))
                .or_else(|| obj.get("artist").and_then(|v| v.as_str())),
            200,
        );
        let artist = if raw_artist.is_empty() {
            "Unknown Artist".to_string()
        } else {
            raw_artist
        };

        let duration_seconds = obj
            .get("duration")
            .and_then(|v| v.as_f64())
            .filter(|d| d.is_finite() && *d >= 0.0)
            .unwrap_or(0.0);

        let direct_thumb = sanitize_http_thumbnail(obj.get("thumbnail").and_then(|v| v.as_str()));
        let thumbnail_url = if !direct_thumb.is_empty() {
            direct_thumb
        } else {
            obj.get("thumbnails")
                .and_then(|v| v.as_array())
                .and_then(|arr| {
                    arr.iter().rev().find_map(|entry| {
                        let url =
                            sanitize_http_thumbnail(entry.get("url").and_then(|u| u.as_str()));
                        if url.is_empty() {
                            None
                        } else {
                            Some(url)
                        }
                    })
                })
                .unwrap_or_default()
        };

        items.push(SearchPreviewItem {
            title,
            artist,
            url,
            duration_seconds,
            thumbnail_url,
        });
    }

    items
}

/// Search YouTube (or preview an allowed media URL) asynchronously via `yt-dlp`.
pub async fn search_media_preview_async(
    query: &str,
    ytdlp_path: &str,
    proxies: &[String],
    limit: usize,
    timeout: Duration,
) -> Result<Vec<SearchPreviewItem>, String> {
    let clamped_limit = limit.clamp(1, 5);
    let (target, is_url) = match validate_download_query(query)? {
        ValidatedQuery::Search(q) => (format!("ytsearch{clamped_limit}:{q}"), false),
        ValidatedQuery::MediaUrl(url) => (url, true),
        ValidatedQuery::SpotifyUrl(_) => {
            return Err("Spotify links can be submitted directly without search preview.".to_string());
        }
    };

    let ytdlp_bin = if ytdlp_path.is_empty() {
        "yt-dlp"
    } else {
        ytdlp_path
    };

    let mut last_error = "Search failed.".to_string();
    for proxy in proxy_attempts(proxies) {
        let cmd = build_ytdlp_search_cmd(ytdlp_bin, &target, is_url, proxy);
        match run_command_with_timeout(cmd, timeout, "yt-dlp search").await {
            Ok(out) if out.status.success() => {
                return Ok(parse_ytdlp_search_lines(&out.stdout, clamped_limit));
            }
            Ok(out) => {
                let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
                last_error = if err.is_empty() {
                    format!("yt-dlp exited with {}", out.status)
                } else {
                    err
                };
            }
            Err(err) => {
                last_error = err;
            }
        }
    }

    Err(last_error)
}

fn proxy_attempts(proxies: &[String]) -> Vec<Option<&str>> {
    if proxies.is_empty() {
        vec![None]
    } else {
        proxies.iter().map(|p| Some(p.as_str())).collect()
    }
}

/// Resolve a webpage URL to a direct playable audio URL and its HTTP headers via `yt-dlp`.
pub fn extract_media_url(
    source_url: &str,
    ytdlp_path: &str,
    proxies: &[String],
) -> Result<ExtractedMedia, String> {
    let validated_url = validate_media_url(source_url)?;
    let ytdlp_bin = if ytdlp_path.is_empty() {
        "yt-dlp"
    } else {
        ytdlp_path
    };
    let mut last_error = "Media URL resolution failed.".to_string();

    for proxy in proxy_attempts(proxies) {
        let mut cmd = build_extract_media_cmd(ytdlp_bin, &validated_url, proxy);

        match cmd.output() {
            Ok(out) if out.status.success() => {
                match parse_extracted_media_json(&out.stdout, proxy) {
                    Ok(media) => return Ok(media),
                    Err(err) => {
                        warn!(
                            "Media URL resolution failed through proxy {}: {err}",
                            proxy.unwrap_or("direct")
                        );
                        last_error = err;
                    }
                }
            }
            Ok(out) => {
                let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
                let msg = if err.is_empty() {
                    format!("yt-dlp exited with {}", out.status)
                } else {
                    err
                };
                warn!(
                    "Media URL resolution failed through proxy {}: {msg}",
                    proxy.unwrap_or("direct")
                );
                last_error = msg;
            }
            Err(err) => {
                let msg = format!("Failed to invoke yt-dlp: {err}");
                warn!(
                    "Media URL resolution failed through proxy {}: {msg}",
                    proxy.unwrap_or("direct")
                );
                last_error = msg;
            }
        }
    }

    Err(last_error)
}

fn unwrap_ytdlp_entry(mut root: Value) -> Option<Value> {
    if let Some(entries) = root.get_mut("entries").and_then(|e| e.as_array_mut()) {
        return entries.drain(..).find(|entry| !entry.is_null());
    }
    if root.is_null() {
        None
    } else {
        Some(root)
    }
}

fn parse_extracted_media_json(raw: &[u8], proxy: Option<&str>) -> Result<ExtractedMedia, String> {
    let parsed: Value =
        serde_json::from_slice(raw).map_err(|e| format!("Invalid yt-dlp JSON: {e}"))?;
    let info = unwrap_ytdlp_entry(parsed)
        .ok_or_else(|| "The video or live stream has no playable audio source.".to_string())?;

    let url = info
        .get("url")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "The video or live stream has no playable audio source.".to_string())?
        .to_string();

    let mut http_headers = HashMap::new();
    if let Some(obj) = info.get("http_headers").and_then(|h| h.as_object()) {
        for (k, v) in obj {
            if let Some(val_str) = v.as_str() {
                http_headers.insert(k.clone(), val_str.to_string());
            }
        }
    }

    Ok(ExtractedMedia {
        url,
        http_headers,
        proxy: proxy.map(ToString::to_string),
    })
}

async fn run_command_with_timeout(
    std_cmd: Command,
    timeout: Duration,
    label: &str,
) -> Result<Output, String> {
    let mut cmd = tokio::process::Command::from(std_cmd);
    cmd.kill_on_drop(true);

    match tokio::time::timeout(timeout, cmd.output()).await {
        Ok(Ok(output)) => Ok(output),
        Ok(Err(err)) => Err(format!("Failed to invoke {label}: {err}")),
        Err(_) => Err(format!(
            "{label} timed out after {} seconds.",
            timeout.as_secs()
        )),
    }
}

fn resolve_spotify_metadata(meta: Mp3Metadata) -> (String, String, f64, bool) {
    let title = if meta.title.is_empty() {
        "Spotify Download".to_string()
    } else {
        meta.title
    };
    let artist = if meta.artist.is_empty() {
        "Unknown Artist".to_string()
    } else {
        meta.artist
    };
    (title, artist, meta.duration.max(0.0), meta.has_cover_art)
}

async fn probe_mp3_metadata_async(ffprobe_path: String, mp3_path: PathBuf) -> Mp3Metadata {
    tokio::task::spawn_blocking(move || extract_mp3_metadata(&ffprobe_path, &mp3_path))
        .await
        .unwrap_or_default()
}

/// Download MP3 audio (or resolve an active live stream) asynchronously with timeouts
/// and `kill_on_drop` cleanup via `spotdl` or `yt-dlp`.
#[allow(clippy::too_many_arguments)]
pub async fn download_audio_async(
    query: &str,
    upload_dir: &Path,
    ffmpeg_location: &str,
    ffprobe_path: &str,
    ytdlp_path: &str,
    spotdl_path: &str,
    proxies: &[String],
    timeout: Duration,
) -> Result<DownloadOutcome, String> {
    let validated = validate_download_query(query)?;

    let ytdlp_bin = if ytdlp_path.is_empty() {
        "yt-dlp"
    } else {
        ytdlp_path
    };
    let spotdl_bin = if spotdl_path.is_empty() {
        "spotdl"
    } else {
        spotdl_path
    };
    fs::create_dir_all(upload_dir).map_err(|e| format!("Failed to create upload dir: {e}"))?;
    let file_id = random_urlsafe_token(12).replace(['-', '_'], "");

    if let ValidatedQuery::SpotifyUrl(spotify_url) = validated {
        let output_template = upload_dir
            .join(format!("{file_id}.{{ext}}"))
            .to_string_lossy()
            .into_owned();
        let mut last_error = "Failed to download from Spotify.".to_string();

        for proxy in proxy_attempts(proxies) {
            let cmd = build_spotdl_cmd(spotdl_bin, &spotify_url, &output_template, proxy);

            match run_command_with_timeout(cmd, timeout, "spotdl").await {
                Ok(out) if out.status.success() => {
                    let final_path = upload_dir.join(format!("{file_id}.mp3"));
                    let found_path = if final_path.exists() {
                        Some(final_path)
                    } else {
                        fs::read_dir(upload_dir).ok().and_then(|entries| {
                            entries.flatten().find_map(|entry| {
                                let name = entry.file_name().to_string_lossy().into_owned();
                                (name.starts_with(&file_id) && name.ends_with(".mp3"))
                                    .then(|| entry.path())
                            })
                        })
                    };

                    if let Some(mp3_path) = found_path {
                        let meta =
                            probe_mp3_metadata_async(ffprobe_path.to_string(), mp3_path.clone())
                                .await;
                        let (title, artist, duration_seconds, has_embedded_cover) =
                            resolve_spotify_metadata(meta);
                        return Ok(DownloadOutcome::File {
                            mp3_path,
                            title,
                            artist,
                            thumbnail_url: String::new(),
                            duration_seconds,
                            has_embedded_cover,
                            webpage_url: query.to_string(),
                        });
                    }
                    last_error = "spotdl finished but file not found.".to_string();
                }
                Ok(out) => {
                    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                    last_error = format!("Failed to download from Spotify: {stderr}");
                }
                Err(err) => {
                    last_error = err;
                }
            }
            warn!(
                "spotdl failed through proxy {}: {last_error}",
                proxy.unwrap_or("direct")
            );
        }
        return Err(last_error);
    }

    let (probe_target, is_url, fallback_url) = match validated {
        ValidatedQuery::MediaUrl(url) => (url.clone(), true, url),
        ValidatedQuery::Search(text) => (format!("ytsearch1:{text}"), false, String::new()),
        ValidatedQuery::SpotifyUrl(_) => unreachable!(),
    };

    let output_template = upload_dir
        .join(format!("{file_id}.%(ext)s"))
        .to_string_lossy()
        .into_owned();
    let mut last_error = "Audio download failed.".to_string();

    for proxy in proxy_attempts(proxies) {
        let probe_cmd = build_ytdlp_probe_cmd(ytdlp_bin, &probe_target, is_url, proxy);

        let probe_out = match run_command_with_timeout(probe_cmd, timeout, "yt-dlp").await {
            Ok(o) if o.status.success() => o,
            Ok(o) => {
                let err = String::from_utf8_lossy(&o.stderr).trim().to_string();
                last_error = if err.is_empty() {
                    format!("yt-dlp exited with {}", o.status)
                } else {
                    err
                };
                warn!(
                    "Audio probe failed through proxy {}: {last_error}",
                    proxy.unwrap_or("direct")
                );
                continue;
            }
            Err(err) => {
                last_error = err;
                warn!(
                    "Audio probe failed through proxy {}: {last_error}",
                    proxy.unwrap_or("direct")
                );
                continue;
            }
        };

        let meta = match inspect_ytdlp_metadata(&probe_out.stdout, &fallback_url) {
            Ok(m) => m,
            Err(YtdlpMetaError::Terminal(msg)) => return Err(msg),
            Err(YtdlpMetaError::Retryable(msg)) => {
                last_error = msg;
                continue;
            }
        };

        let validated_webpage_url = validate_media_url(&meta.webpage_url)?;

        if meta.is_live {
            return Ok(DownloadOutcome::LiveStream {
                title: meta.title,
                artist: meta.artist,
                thumbnail_url: meta.thumbnail,
                source_url: validated_webpage_url,
            });
        }

        let dl_cmd = build_ytdlp_download_cmd(
            ytdlp_bin,
            &validated_webpage_url,
            &output_template,
            ffmpeg_location,
            proxy,
        );

        match run_command_with_timeout(dl_cmd, timeout, "yt-dlp").await {
            Ok(out) if out.status.success() => {
                let final_path = upload_dir.join(format!("{file_id}.mp3"));
                if !final_path.is_file() {
                    cleanup_partial_download_files(upload_dir, &file_id);
                    last_error = "yt-dlp finished without producing an MP3 file.".to_string();
                } else {
                    let duration_seconds = if meta.duration > 0.0 {
                        meta.duration
                    } else {
                        probe_mp3_metadata_async(ffprobe_path.to_string(), final_path.clone())
                            .await
                            .duration
                    };
                    return Ok(DownloadOutcome::File {
                        mp3_path: final_path,
                        title: meta.title,
                        artist: meta.artist,
                        thumbnail_url: meta.thumbnail,
                        duration_seconds,
                        has_embedded_cover: false,
                        webpage_url: meta.webpage_url,
                    });
                }
            }
            Ok(out) => {
                cleanup_partial_download_files(upload_dir, &file_id);
                let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
                last_error = if err.is_empty() {
                    format!("yt-dlp download exited with {}", out.status)
                } else {
                    err
                };
            }
            Err(err) => {
                cleanup_partial_download_files(upload_dir, &file_id);
                last_error = err;
            }
        }
        warn!(
            "Audio download failed through proxy {}: {last_error}",
            proxy.unwrap_or("direct")
        );
    }

    Err(last_error)
}

fn cleanup_partial_download_files(upload_dir: &Path, file_prefix: &str) {
    let prefix = format!("{file_prefix}.");
    if let Ok(entries) = fs::read_dir(upload_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name.to_string_lossy().starts_with(&prefix) {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
}

struct YtdlpMetadata {
    title: String,
    artist: String,
    thumbnail: String,
    webpage_url: String,
    duration: f64,
    is_live: bool,
}

enum YtdlpMetaError {
    Terminal(String),
    Retryable(String),
}

fn inspect_ytdlp_metadata(raw: &[u8], fallback_query: &str) -> Result<YtdlpMetadata, YtdlpMetaError> {
    let parsed: Value = serde_json::from_slice(raw)
        .map_err(|e| YtdlpMetaError::Retryable(format!("Invalid yt-dlp JSON: {e}")))?;

    let info = unwrap_ytdlp_entry(parsed)
        .ok_or_else(|| YtdlpMetaError::Terminal("No results found.".to_string()))?;

    let live_status = info
        .get("live_status")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if live_status == "is_upcoming" {
        return Err(YtdlpMetaError::Terminal(
            "This live stream has not started yet. Request it again after the broadcast begins."
                .to_string(),
        ));
    }

    let is_live = info
        .get("is_live")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
        || live_status == "is_live";

    let raw_title = sanitize_metadata_value(
        info.get("title").and_then(|v| v.as_str()),
        200,
    );
    let title = if raw_title.is_empty() {
        "Unknown Title".to_string()
    } else {
        raw_title
    };
    let raw_artist = sanitize_metadata_value(
        info.get("uploader")
            .and_then(|v| v.as_str())
            .or_else(|| info.get("artist").and_then(|v| v.as_str())),
        200,
    );
    let artist = if raw_artist.is_empty() {
        "Unknown Artist".to_string()
    } else {
        raw_artist
    };
    let thumbnail = info
        .get("thumbnail")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| {
            s.len() <= MAX_URL_LEN
                && !s.chars().any(|c| c.is_control() || c.is_whitespace())
                && (s.starts_with("https://") || s.starts_with("http://"))
        })
        .unwrap_or("")
        .to_string();
    let webpage_url = info
        .get("webpage_url")
        .and_then(|v| v.as_str())
        .unwrap_or(fallback_query)
        .to_string();

    let duration = info
        .get("duration")
        .and_then(|v| v.as_f64())
        .filter(|d| d.is_finite() && *d > 0.0)
        .unwrap_or(0.0);

    Ok(YtdlpMetadata {
        title,
        artist,
        thumbnail,
        webpage_url,
        duration,
        is_live,
    })
}

/// Async background download task guarded by a bounded concurrency semaphore and queue slot.
#[allow(clippy::too_many_arguments)]
pub async fn download_audio_task(
    pool: SqlitePool,
    cfg: AppConfig,
    query: String,
    request_id: i64,
    user_id: Option<i64>,
    ip: String,
    semaphore: Arc<Semaphore>,
    _queue_guard: DownloadQueueGuard,
    events: broadcast::Sender<AppEvent>,
) {
    let Ok(_permit) = semaphore.acquire_owned().await else {
        return;
    };

    // Skip work if an admin deleted or rejected the request while it waited in the queue.
    let current_status: Option<String> =
        sqlx::query_scalar("SELECT status FROM music_requests WHERE id = ?")
            .bind(request_id)
            .fetch_optional(&pool)
            .await
            .ok()
            .flatten();
    if matches!(current_status.as_deref(), None | Some("rejected")) {
        info!("Skipping download for request {request_id}: already deleted or rejected.");
        return;
    }

    let timeout = Duration::from_secs(cfg.download_timeout_secs.max(10));
    let outcome = match download_audio_async(
        &query,
        &cfg.upload_dir,
        &cfg.ffmpeg_location,
        &cfg.ffprobe_path,
        &cfg.ytdlp_path,
        &cfg.spotdl_path,
        &cfg.downloader_proxies,
        timeout,
    )
    .await
    {
        Ok(o) => o,
        Err(err) => {
            record_download_failure(&pool, request_id, user_id, &ip, &err).await;
            let _ = events.send(AppEvent::QueueUpdated);
            return;
        }
    };

    match outcome {
        DownloadOutcome::LiveStream {
            title,
            artist,
            thumbnail_url,
            source_url,
        } => {
            let rules = load_station_rules(&pool).await;
            if rules.matching_blocked_keyword(&[&title, &artist]).is_some() {
                let _ = sqlx::query(
                    "UPDATE music_requests SET status = 'rejected', source_url = NULL, reject_reason = 'Blocked by station content filter.' WHERE id = ? AND status != 'playing'",
                )
                .bind(request_id)
                .execute(&pool)
                .await;
                let _ = events.send(AppEvent::QueueUpdated);
                return;
            }
            if let Err(err) = sqlx::query(
                "UPDATE music_requests SET source_url = ?, title = ?, artist = ?, thumbnail_url = ?, duration_seconds = 0 WHERE id = ? AND status != 'rejected'",
            )
            .bind(&source_url)
            .bind(&title)
            .bind(&artist)
            .bind(&thumbnail_url)
            .bind(request_id)
            .execute(&pool)
            .await
            {
                error!("Failed to update live stream request {request_id}: {err}");
            } else {
                info!("Prepared live stream request {request_id}: {source_url}");
                let _ = events.send(AppEvent::QueueUpdated);
            }
        }
        DownloadOutcome::File {
            mp3_path,
            title,
            artist,
            thumbnail_url,
            duration_seconds,
            has_embedded_cover,
            webpage_url,
        } => {
            // Re-verify the request wasn't rejected/deleted while downloading BEFORE registering in media_library.
            let live_status: Option<String> =
                sqlx::query_scalar("SELECT status FROM music_requests WHERE id = ?")
                    .bind(request_id)
                    .fetch_optional(&pool)
                    .await
                    .ok()
                    .flatten();
            if matches!(live_status.as_deref(), None | Some("rejected")) {
                let _ = fs::remove_file(&mp3_path);
                info!("Discarded finished download for already-rejected/deleted request {request_id}.");
                return;
            }

            let rules = load_station_rules(&pool).await;
            let filter_rejection = if rules.matching_blocked_keyword(&[&title, &artist]).is_some() {
                Some("Blocked by station content filter.".to_string())
            } else if rules.exceeds_max_duration(duration_seconds) {
                Some(format!(
                    "Track duration ({:.0}s) exceeds station limit ({}s).",
                    duration_seconds, rules.max_duration_secs
                ))
            } else {
                None
            };
            if let Some(reason) = filter_rejection {
                let _ = fs::remove_file(&mp3_path);
                let _ = sqlx::query(
                    "UPDATE music_requests SET status = 'rejected', mp3_path = NULL, reject_reason = ? WHERE id = ? AND status != 'playing'",
                )
                .bind(&reason)
                .bind(request_id)
                .execute(&pool)
                .await;
                let _ = events.send(AppEvent::QueueUpdated);
                return;
            }

            let loudness_lufs =
                crate::audio::loudness::measure_loudness_lufs_async(&cfg.ffmpeg_path, &mp3_path)
                    .await;
            let resolved_thumb = if thumbnail_url.is_empty() && has_embedded_cover {
                format!("/admin/api/requests/{request_id}/cover")
            } else {
                thumbnail_url
            };

            let source_hint = if !webpage_url.is_empty() {
                Some(webpage_url.as_str())
            } else {
                Some(query.as_str())
            };

            let (final_path_str, final_lufs, library_id, was_dedup) =
                match crate::database::library::register_or_dedup_media(
                    &pool,
                    &title,
                    &artist,
                    &mp3_path,
                    source_hint,
                    duration_seconds,
                    loudness_lufs,
                    &resolved_thumb,
                    "download",
                )
                .await
                {
                    Ok(reg) => (
                        reg.mp3_path,
                        reg.loudness_lufs,
                        Some(reg.library_id),
                        reg.reused_existing,
                    ),
                    Err(err) => {
                        warn!("Media library registration failed for request {request_id}: {err}");
                        (mp3_path.to_string_lossy().into_owned(), loudness_lufs, None, false)
                    }
                };

            match sqlx::query(
                "UPDATE music_requests SET mp3_path = ?, title = ?, artist = ?, thumbnail_url = ?, duration_seconds = ?, loudness_lufs = ?, library_id = ? WHERE id = ? AND status != 'rejected'",
            )
            .bind(&final_path_str)
            .bind(&title)
            .bind(&artist)
            .bind(&resolved_thumb)
            .bind(duration_seconds)
            .bind(final_lufs)
            .bind(library_id)
            .bind(request_id)
            .execute(&pool)
            .await
            {
                Ok(res) if res.rows_affected() == 0 => {
                    // Request was deleted/rejected right during registration — remove any freshly
                    // created library row so the MP3 is no longer pinned by media_library.
                    if !was_dedup {
                        if let Some(lib_id) = library_id {
                            let _ = sqlx::query("DELETE FROM media_library WHERE id = ?")
                                .bind(lib_id)
                                .execute(&pool)
                                .await;
                        }
                    }
                    crate::database::library::remove_mp3_if_unreferenced(
                        &pool,
                        &final_path_str,
                        Some(request_id),
                    )
                    .await;
                    info!("Cleaned up download for already-rejected/deleted request {request_id}.");
                }
                Ok(_) => {
                    if rules.library_max_mb > 0 {
                        let _ = crate::database::library::enforce_library_disk_quota(
                            &pool,
                            rules.library_max_mb,
                        )
                        .await;
                    }
                    if cfg.metadata_enrichment_enabled {
                        crate::audio::metadata_enricher::spawn_background_enrichment(
                            pool.clone(),
                            request_id,
                            library_id,
                            title.clone(),
                            artist.clone(),
                            resolved_thumb.clone(),
                            cfg.lastfm_api_key.clone(),
                            events.clone(),
                        );
                    }
                    info!("Successfully prepared request {request_id} at {final_path_str}");
                    let _ = events.send(AppEvent::QueueUpdated);
                }
                Err(err) => {
                    error!("Failed to update downloaded request {request_id}: {err}");
                }
            }
        }
    }
}

async fn record_download_failure(
    pool: &SqlitePool,
    request_id: i64,
    user_id: Option<i64>,
    ip: &str,
    raw_error: &str,
) {
    error!("Failed to download audio for request {request_id}: {raw_error}");
    let error_msg = if raw_error.to_lowercase().contains("video unavailable") {
        "YouTube reports this video as unavailable to the server. Check that it still plays in a browser \
         and is not private, deleted, or region-restricted. Updating yt-dlp may help with temporary extractor issues."
            .to_string()
    } else {
        raw_error.to_string()
    };

    // Never overwrite an admin's prior approval (or active playback) with 'rejected'.
    let reject_reason = format!("Download failed: {error_msg}");
    let _ = sqlx::query(
        "UPDATE music_requests SET status = CASE WHEN status = 'pending' THEN 'rejected' ELSE status END, reject_reason = ? WHERE id = ?",
    )
    .bind(&reject_reason)
    .bind(request_id)
    .execute(pool)
    .await;

    let detail = format!("Failed to download request {request_id}: {error_msg}");
    let _ = add_audit_log(
        pool,
        user_id,
        "download_failed",
        Some(&detail),
        Some(ip),
        None,
        None,
        None,
        None,
    )
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_live_upcoming_and_playlist_ytdlp_json() {
        let upcoming = br#"{"title":"Premiere","live_status":"is_upcoming"}"#;
        assert!(matches!(
            inspect_ytdlp_metadata(upcoming, "q"),
            Err(YtdlpMetaError::Terminal(_))
        ));

        let live = br#"{"entries":[{"title":"  Rock & Roll\nLive ","uploader":"DJ <3","thumbnail":"javascript:alert(1)","is_live":true,"webpage_url":"https://example.com/live"}]}"#;
        let meta = inspect_ytdlp_metadata(live, "q").ok().unwrap();
        assert!(meta.is_live);
        assert_eq!(meta.title, "Rock & Roll Live");
        assert_eq!(meta.artist, "DJ <3");
        assert_eq!(meta.thumbnail, "");
        assert_eq!(meta.webpage_url, "https://example.com/live");

        let direct = br#"{"url":"https://cdn.example.com/audio.webm","http_headers":{"User-Agent":"UA"}}"#;
        let media = parse_extracted_media_json(direct, Some("http://proxy:8080")).unwrap();
        assert_eq!(media.url, "https://cdn.example.com/audio.webm");
        assert_eq!(media.http_headers.get("User-Agent").unwrap(), "UA");
        assert_eq!(media.proxy.as_deref(), Some("http://proxy:8080"));
    }

    #[test]
    fn rejects_cli_flag_injection_and_disallowed_urls() {
        for bad in [
            "",
            "   ",
            "--config-location /tmp/evil.conf",
            "-o /tmp/pwned",
            "  --batch-file /etc/passwd",
            "--exec calc.exe",
            "file:///etc/passwd",
            // Multi-byte UTF-8 around byte offsets 7/8 must never panic
            "aaaaaaaé://evil.example/x",
            "aaaaaaé://evil.example/x",
            "a🎵🎵://evil.example/x",
            "file:/etc/passwd",
            "ftp://example.com/audio.mp3",
            "javascript:alert(1)",
            "http://127.0.0.1:8000/admin",
            "http://169.254.169.254/latest/meta-data",
            "https://[::1]/secret",
            "https://evil.example/spotify.com/track/123",
            "https://youtube.com@evil.example/watch?v=1",
            "https://notyoutube.com/watch?v=1",
            "https://youtube.com:notaport/watch?v=1",
            "Darude\n--exec calc",
        ] {
            assert!(
                validate_download_query(bad).is_err(),
                "expected query to be rejected: {bad:?}"
            );
        }
    }

    #[test]
    fn classifies_allowed_media_urls_spotify_urls_and_searches() {
        assert_eq!(
            validate_download_query("https://www.youtube.com/watch?v=dQw4w9WgXcQ").unwrap(),
            ValidatedQuery::MediaUrl("https://www.youtube.com/watch?v=dQw4w9WgXcQ".to_string())
        );
        assert_eq!(
            validate_download_query("https://youtu.be/dQw4w9WgXcQ").unwrap(),
            ValidatedQuery::MediaUrl("https://youtu.be/dQw4w9WgXcQ".to_string())
        );
        assert_eq!(
            validate_download_query("https://open.spotify.com/track/4cOdK2wGLETKBW3PvgPWqT")
                .unwrap(),
            ValidatedQuery::SpotifyUrl(
                "https://open.spotify.com/track/4cOdK2wGLETKBW3PvgPWqT".to_string()
            )
        );
        assert_eq!(
            validate_download_query("https://soundcloud.com/artist/track").unwrap(),
            ValidatedQuery::MediaUrl("https://soundcloud.com/artist/track".to_string())
        );
        assert_eq!(
            validate_download_query("  Star Wars: Main Theme  ").unwrap(),
            ValidatedQuery::Search("Star Wars: Main Theme".to_string())
        );
    }

    #[test]
    fn subprocess_builders_always_place_double_dash_before_target() {
        let extract = build_extract_media_cmd("yt-dlp", "https://youtu.be/abc", None);
        let extract_args: Vec<_> = extract
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            &extract_args[extract_args.len() - 2..],
            &["--".to_string(), "https://youtu.be/abc".to_string()]
        );

        let spotdl = build_spotdl_cmd(
            "spotdl",
            "https://open.spotify.com/track/123",
            "/tmp/out.{ext}",
            None,
        );
        let spotdl_args: Vec<_> = spotdl
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            &spotdl_args[spotdl_args.len() - 2..],
            &[
                "--".to_string(),
                "https://open.spotify.com/track/123".to_string()
            ]
        );

        let probe = build_ytdlp_probe_cmd("yt-dlp", "ytsearch1:Darude Sandstorm", false, None);
        let probe_args: Vec<_> = probe
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            &probe_args[probe_args.len() - 2..],
            &["--".to_string(), "ytsearch1:Darude Sandstorm".to_string()]
        );

        let dl = build_ytdlp_download_cmd(
            "yt-dlp",
            "https://www.youtube.com/watch?v=abc",
            "/tmp/out.%(ext)s",
            "",
            None,
        );
        let dl_args: Vec<_> = dl
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            &dl_args[dl_args.len() - 2..],
            &[
                "--".to_string(),
                "https://www.youtube.com/watch?v=abc".to_string()
            ]
        );

        let pl_cmd = build_ytdlp_playlist_cmd(
            "yt-dlp",
            "https://www.youtube.com/playlist?list=PL123",
            15,
            None,
        );
        let pl_args: Vec<_> = pl_cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(pl_args.contains(&"--yes-playlist".to_string()));
        assert!(pl_args.contains(&"15".to_string()));
        assert_eq!(
            &pl_args[pl_args.len() - 2..],
            &[
                "--".to_string(),
                "https://www.youtube.com/playlist?list=PL123".to_string()
            ]
        );

        let spotdl_json = br#"[
            {"name":"Track A","artists":["Artist 1","Artist 2"],"url":"https://open.spotify.com/track/abc123","duration":185,"cover_url":"https://i.scdn.co/image/a.jpg"},
            {"name":"Bad URL","artists":["X"],"url":"https://evil.example/track/1","duration":100},
            {"name":"Track B","artists":["Solo"],"url":"https://open.spotify.com/track/def456","duration":200}
        ]"#;
        let parsed = parse_spotdl_save_json(spotdl_json, 2);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].title, "Track A");
        assert_eq!(parsed[0].artist, "Artist 1, Artist 2");
        assert_eq!(parsed[1].title, "Track B");

        let search = build_ytdlp_search_cmd("yt-dlp", "ytsearch5:daft punk", false, None);
        let search_args: Vec<_> = search
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            &search_args[search_args.len() - 2..],
            &["--".to_string(), "ytsearch5:daft punk".to_string()]
        );
    }

    #[test]
    fn parses_ytdlp_search_preview_ndjson_safely() {
        let ndjson = concat!(
            r#"{"id":"dQw4w9WgXcQ","title":"Never Gonna Give You Up","channel":"Rick Astley","duration":213,"thumbnails":[{"url":"javascript:alert(1)"},{"url":"https://i.ytimg.com/vi/dQw4w9WgXcQ/hqdefault.jpg"}]}"#,
            "\n",
            r#"{"id":"upcoming123","title":"Future Premiere","live_status":"is_upcoming","duration":0}"#,
            "\n",
            r#"{"webpage_url":"https://soundcloud.com/artist/track","title":"Club Mix","uploader":"DJ Test","duration":185.5,"thumbnail":"https://i1.sndcdn.com/art.jpg"}"#,
            "\n",
            "not json\n"
        );

        let results = parse_ytdlp_search_lines(ndjson.as_bytes(), 5);
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].title, "Never Gonna Give You Up");
        assert_eq!(results[0].artist, "Rick Astley");
        assert_eq!(results[0].url, "https://www.youtube.com/watch?v=dQw4w9WgXcQ");
        assert_eq!(results[0].duration_seconds, 213.0);
        assert_eq!(
            results[0].thumbnail_url,
            "https://i.ytimg.com/vi/dQw4w9WgXcQ/hqdefault.jpg"
        );
        assert_eq!(results[1].title, "Club Mix");
        assert_eq!(results[1].artist, "DJ Test");
        assert_eq!(results[1].url, "https://soundcloud.com/artist/track");
        assert_eq!(results[1].thumbnail_url, "https://i1.sndcdn.com/art.jpg");
    }

    #[tokio::test]
    async fn download_failure_preserves_prior_admin_approval() {
        let pool = crate::database::db::connect_in_memory().await.unwrap();
        crate::database::models::init_db(&pool).await.unwrap();

        let pending_id = sqlx::query(
            "INSERT INTO music_requests (title, artist, status, source_type) VALUES ('Pending', 'A', 'pending', 'text_request')",
        )
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();

        let approved_id = sqlx::query(
            "INSERT INTO music_requests (title, artist, status, source_type) VALUES ('Approved', 'B', 'approved', 'text_request')",
        )
        .execute(&pool)
        .await
        .unwrap()
        .last_insert_rowid();

        record_download_failure(&pool, pending_id, None, "127.0.0.1", "network timeout").await;
        record_download_failure(&pool, approved_id, None, "127.0.0.1", "network timeout").await;

        let (p_status, p_reason): (String, Option<String>) =
            sqlx::query_as("SELECT status, reject_reason FROM music_requests WHERE id = ?")
                .bind(pending_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(p_status, "rejected");
        assert!(p_reason.unwrap().contains("network timeout"));

        let (a_status, a_reason): (String, Option<String>) =
            sqlx::query_as("SELECT status, reject_reason FROM music_requests WHERE id = ?")
                .bind(approved_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(a_status, "approved");
        assert!(a_reason.unwrap().contains("network timeout"));
    }

    #[test]
    fn resolves_spotify_id3_metadata_with_fallbacks() {
        let tagged = resolve_spotify_metadata(Mp3Metadata {
            title: "One More Time".to_string(),
            artist: "Daft Punk".to_string(),
            duration: 320.5,
            has_cover_art: true,
        });
        assert_eq!(
            tagged,
            ("One More Time".to_string(), "Daft Punk".to_string(), 320.5, true)
        );

        let empty = resolve_spotify_metadata(Mp3Metadata::default());
        assert_eq!(
            empty,
            (
                "Spotify Download".to_string(),
                "Unknown Artist".to_string(),
                0.0,
                false
            )
        );
    }
}
