//! Audio download and live-stream resolution via `yt-dlp` and `spotdl`.
//!
//! Mirrors `audio/downloader.py`.

use serde_json::Value;
use sqlx::SqlitePool;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use tracing::{error, info, warn};

use crate::config::AppConfig;
use crate::database::models::add_audit_log;
use crate::security::tokens::random_urlsafe_token;

#[derive(Debug, Clone)]
pub struct ExtractedMedia {
    pub url: String,
    pub http_headers: HashMap<String, String>,
    pub proxy: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DownloadOutcome {
    File {
        mp3_path: PathBuf,
        title: String,
        artist: String,
        thumbnail_url: String,
    },
    LiveStream {
        title: String,
        artist: String,
        thumbnail_url: String,
        source_url: String,
    },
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
    let ytdlp_bin = if ytdlp_path.is_empty() {
        "yt-dlp"
    } else {
        ytdlp_path
    };
    let mut last_error = "Media URL resolution failed.".to_string();

    for proxy in proxy_attempts(proxies) {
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
        cmd.arg(source_url);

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

/// Download MP3 audio (or resolve an active live stream) synchronously via `spotdl` or `yt-dlp`.
pub fn download_audio_sync(
    query: &str,
    upload_dir: &Path,
    ffmpeg_location: &str,
    ytdlp_path: &str,
    spotdl_path: &str,
    proxies: &[String],
) -> Result<DownloadOutcome, String> {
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

    if query.contains("spotify.com") {
        let output_template = upload_dir
            .join(format!("{file_id}.{{ext}}"))
            .to_string_lossy()
            .into_owned();
        let mut last_error = "Failed to download from Spotify.".to_string();

        for proxy in proxy_attempts(proxies) {
            let mut cmd = Command::new(spotdl_bin);
            cmd.args([query, "--output", &output_template, "--format", "mp3"]);
            if let Some(p) = proxy {
                cmd.args(["--proxy", p]);
            }

            match cmd.output() {
                Ok(out) if out.status.success() => {
                    let final_path = upload_dir.join(format!("{file_id}.mp3"));
                    if final_path.exists() {
                        return Ok(DownloadOutcome::File {
                            mp3_path: final_path,
                            title: "Spotify Download".to_string(),
                            artist: String::new(),
                            thumbnail_url: String::new(),
                        });
                    }
                    if let Ok(entries) = fs::read_dir(upload_dir) {
                        for entry in entries.flatten() {
                            let name = entry.file_name().to_string_lossy().into_owned();
                            if name.starts_with(&file_id) && name.ends_with(".mp3") {
                                return Ok(DownloadOutcome::File {
                                    mp3_path: entry.path(),
                                    title: "Spotify Download".to_string(),
                                    artist: String::new(),
                                    thumbnail_url: String::new(),
                                });
                            }
                        }
                    }
                    last_error = "spotdl finished but file not found.".to_string();
                }
                Ok(out) => {
                    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                    last_error = format!("Failed to download from Spotify: {stderr}");
                }
                Err(err) => {
                    last_error = format!("Failed to invoke spotdl: {err}");
                }
            }
            warn!(
                "spotdl failed through proxy {}: {last_error}",
                proxy.unwrap_or("direct")
            );
        }
        return Err(last_error);
    }

    let output_template = upload_dir
        .join(format!("{file_id}.%(ext)s"))
        .to_string_lossy()
        .into_owned();
    let mut last_error = "Audio download failed.".to_string();

    for proxy in proxy_attempts(proxies) {
        let mut probe_cmd = Command::new(ytdlp_bin);
        probe_cmd.args([
            "--dump-single-json",
            "--no-download",
            "--default-search",
            "ytsearch",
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
        if let Some(p) = proxy {
            probe_cmd.args(["--proxy", p]);
        }
        probe_cmd.arg(query);

        let probe_out = match probe_cmd.output() {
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
                last_error = format!("Failed to invoke yt-dlp: {err}");
                warn!(
                    "Audio probe failed through proxy {}: {last_error}",
                    proxy.unwrap_or("direct")
                );
                continue;
            }
        };

        let meta = match inspect_ytdlp_metadata(&probe_out.stdout, query) {
            Ok(m) => m,
            Err(YtdlpMetaError::Terminal(msg)) => return Err(msg),
            Err(YtdlpMetaError::Retryable(msg)) => {
                last_error = msg;
                continue;
            }
        };

        if meta.is_live {
            return Ok(DownloadOutcome::LiveStream {
                title: meta.title,
                artist: meta.artist,
                thumbnail_url: meta.thumbnail,
                source_url: meta.webpage_url,
            });
        }

        let mut dl_cmd = Command::new(ytdlp_bin);
        dl_cmd.args([
            "--format",
            "bestaudio/best",
            "--extract-audio",
            "--audio-format",
            "mp3",
            "--audio-quality",
            "192K",
            "--output",
            &output_template,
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
            dl_cmd.args(["--ffmpeg-location", ffmpeg_location]);
        }
        if let Some(p) = proxy {
            dl_cmd.args(["--proxy", p]);
        }
        dl_cmd.arg(&meta.webpage_url);

        match dl_cmd.output() {
            Ok(out) if out.status.success() => {
                let final_path = upload_dir.join(format!("{file_id}.mp3"));
                return Ok(DownloadOutcome::File {
                    mp3_path: final_path,
                    title: meta.title,
                    artist: meta.artist,
                    thumbnail_url: meta.thumbnail,
                });
            }
            Ok(out) => {
                let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
                last_error = if err.is_empty() {
                    format!("yt-dlp download exited with {}", out.status)
                } else {
                    err
                };
            }
            Err(err) => {
                last_error = format!("Failed to invoke yt-dlp: {err}");
            }
        }
        warn!(
            "Audio download failed through proxy {}: {last_error}",
            proxy.unwrap_or("direct")
        );
    }

    Err(last_error)
}

struct YtdlpMetadata {
    title: String,
    artist: String,
    thumbnail: String,
    webpage_url: String,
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

    let title = info
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or("Unknown Title")
        .to_string();
    let artist = info
        .get("uploader")
        .and_then(|v| v.as_str())
        .or_else(|| info.get("artist").and_then(|v| v.as_str()))
        .unwrap_or("Unknown Artist")
        .to_string();
    let thumbnail = info
        .get("thumbnail")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let webpage_url = info
        .get("webpage_url")
        .and_then(|v| v.as_str())
        .unwrap_or(fallback_query)
        .to_string();

    Ok(YtdlpMetadata {
        title,
        artist,
        thumbnail,
        webpage_url,
        is_live,
    })
}

/// Async background download task updating `music_requests` and `audit_log`.
#[allow(dead_code)]
pub async fn download_audio_task(
    pool: SqlitePool,
    cfg: AppConfig,
    query: String,
    request_id: i64,
    user_id: Option<i64>,
    ip: String,
) {
    let upload_dir = cfg.upload_dir.clone();
    let ffmpeg_location = cfg.ffmpeg_location.clone();
    let ytdlp_path = cfg.ytdlp_path.clone();
    let spotdl_path = cfg.spotdl_path.clone();
    let proxies = cfg.downloader_proxies.clone();
    let query_clone = query.clone();

    let result = tokio::task::spawn_blocking(move || {
        download_audio_sync(
            &query_clone,
            &upload_dir,
            &ffmpeg_location,
            &ytdlp_path,
            &spotdl_path,
            &proxies,
        )
    })
    .await;

    let outcome = match result {
        Ok(Ok(o)) => o,
        Ok(Err(err)) => {
            record_download_failure(&pool, request_id, user_id, &ip, &err).await;
            return;
        }
        Err(join_err) => {
            record_download_failure(
                &pool,
                request_id,
                user_id,
                &ip,
                &format!("Download worker panicked: {join_err}"),
            )
            .await;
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
            if let Err(err) = sqlx::query(
                "UPDATE music_requests SET source_url = ?, title = ?, artist = ?, thumbnail_url = ?, duration_seconds = 0 WHERE id = ?",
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
            }
        }
        DownloadOutcome::File {
            mp3_path,
            title,
            artist,
            thumbnail_url,
        } => {
            let path_str = mp3_path.to_string_lossy().into_owned();
            if let Err(err) = sqlx::query(
                "UPDATE music_requests SET mp3_path = ?, title = ?, artist = ?, thumbnail_url = ? WHERE id = ?",
            )
            .bind(&path_str)
            .bind(&title)
            .bind(&artist)
            .bind(&thumbnail_url)
            .bind(request_id)
            .execute(&pool)
            .await
            {
                error!("Failed to update downloaded request {request_id}: {err}");
            } else {
                info!("Successfully downloaded request {request_id} to {path_str}");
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

    let reject_reason = format!("Download failed: {error_msg}");
    let _ = sqlx::query("UPDATE music_requests SET status = 'rejected', reject_reason = ? WHERE id = ?")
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

        let live = br#"{"entries":[{"title":"Radio","uploader":"DJ","is_live":true,"webpage_url":"https://example.com/live"}]}"#;
        let meta = inspect_ytdlp_metadata(live, "q").ok().unwrap();
        assert!(meta.is_live);
        assert_eq!(meta.title, "Radio");
        assert_eq!(meta.artist, "DJ");
        assert_eq!(meta.webpage_url, "https://example.com/live");

        let direct = br#"{"url":"https://cdn.example.com/audio.webm","http_headers":{"User-Agent":"UA"}}"#;
        let media = parse_extracted_media_json(direct, Some("http://proxy:8080")).unwrap();
        assert_eq!(media.url, "https://cdn.example.com/audio.webm");
        assert_eq!(media.http_headers.get("User-Agent").unwrap(), "UA");
        assert_eq!(media.proxy.as_deref(), Some("http://proxy:8080"));
    }
}
