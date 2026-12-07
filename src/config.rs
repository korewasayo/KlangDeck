//! Application configuration loaded from `.env` and environment variables,
//! including external binary discovery (`ffmpeg`, `ffprobe`, `yt-dlp`, `spotdl`).

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use crate::security::tokens::SessionIpBinding;

#[derive(Debug, Clone)]
pub struct AppConfig {
    // Server
    pub udp_ip: String,
    pub udp_port: u16,
    pub vban_dest_port: u16,
    pub web_host: String,
    pub web_port: u16,
    pub config_file: PathBuf,

    // Paths
    pub data_dir: PathBuf,
    pub database_path: PathBuf,
    pub templates_dir: PathBuf,
    pub static_dir: PathBuf,
    pub upload_dir: PathBuf,
    pub quarantine_dir: PathBuf,

    // Uploads
    pub max_upload_size_bytes: usize,

    // Audio / FFmpeg / Downloader
    pub downloader_proxies: Vec<String>,
    pub ffmpeg_path: String,
    pub ffprobe_path: String,
    pub ffmpeg_location: String,
    pub ytdlp_path: String,
    pub spotdl_path: String,
    pub max_concurrent_downloads: usize,
    pub download_timeout_secs: u64,

    // Security
    pub session_timeout_minutes: i64,
    pub session_ip_binding: SessionIpBinding,
    pub max_requests_per_minute: usize,
    pub link_expiry_minutes: i64,
    pub audit_log_retention_days: i64,

    // Admin credentials
    pub super_admin_username: String,
    pub super_admin_password: String,

    // Cloudflare
    pub cloudflare_tunnel_token: String,
    pub domain: String,

    // DJ Live Mic & Music Output
    pub dj_stream_name: String,
    pub dj_sample_rate: u32,
    pub music_stream_name: String,
    pub music_dest_ips: Vec<String>,
    pub loudness_normalize: bool,
    pub loudness_target_lufs: f64,
    pub auto_duck_enabled: bool,
    pub auto_duck_db: f32,
    pub auto_duck_threshold_db: f32,
    pub dj_mix_into_music: bool,
    pub crossfade_secs: f32,
    pub vban_text_enabled: bool,
    pub vban_text_stream_name: String,

    // Metadata enrichment (MusicBrainz / Cover Art Archive / optional Last.fm)
    pub metadata_enrichment_enabled: bool,
    pub lastfm_api_key: String,
}

impl AppConfig {
    /// Load configuration from `.env` (if present) and environment variables.
    pub fn load() -> Self {
        let base_dir = resolve_base_dir();

        // Load .env from base_dir if it exists, otherwise fall back to standard dotenvy search.
        let env_path = base_dir.join(".env");
        if env_path.is_file() {
            let _ = dotenvy::from_path(&env_path);
        } else {
            let _ = dotenvy::dotenv();
        }

        let udp_ip = "0.0.0.0".to_string();
        let udp_port = env_parse("UDP_PORT", 6980);
        let vban_dest_port = env_parse("VBAN_DEST_PORT", 6980);
        let web_port = env_parse("WEB_PORT", 8000);
        let web_host = env_string("WEB_HOST", "127.0.0.1");
        let config_file = base_dir.join("vban_config.json");

        let data_dir = base_dir.join("data");
        let database_path = resolve_database_path(&data_dir);
        let templates_dir = base_dir.join("templates");
        let static_dir = base_dir.join("static");

        let default_upload_base = base_dir
            .parent()
            .unwrap_or(&base_dir)
            .join("vban_data_uploads");
        let upload_base = env::var("UPLOAD_BASE")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or(default_upload_base);
        let upload_dir = upload_base.join("mp3");
        let quarantine_dir = upload_base.join("quarantine");

        let max_upload_size_mb: u64 = env_parse("MAX_UPLOAD_SIZE_MB", 50);
        let max_upload_size_bytes = (max_upload_size_mb as usize) * 1024 * 1024;

        let raw_proxies = env::var("DOWNLOADER_PROXIES")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .or_else(|| {
                env::var("DOWNLOADER_PROXY")
                    .ok()
                    .map(|v| v.trim().to_string())
                    .filter(|v| !v.is_empty())
            })
            .unwrap_or_default();
        let downloader_proxies = raw_proxies
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();

        let (ffmpeg_path, ffprobe_path, ffmpeg_location) = resolve_ffmpeg_binaries(&base_dir);
        let ytdlp_path = resolve_downloader_binary("YTDLP_PATH", "yt-dlp", &base_dir);
        let spotdl_path = resolve_downloader_binary("SPOTDL_PATH", "spotdl", &base_dir);
        let max_concurrent_downloads = env_parse::<usize>("MAX_CONCURRENT_DOWNLOADS", 2).clamp(1, 16);
        let download_timeout_secs = env_parse::<u64>("DOWNLOAD_TIMEOUT_SECS", 120).clamp(10, 600);

        let session_timeout_minutes =
            env_parse::<i64>("SESSION_TIMEOUT_MINUTES", 30).clamp(5, 10_080);
        let session_ip_binding =
            SessionIpBinding::parse_env(&env_string("SESSION_IP_BINDING", "none"));
        let max_requests_per_minute =
            env_parse::<usize>("MAX_REQUESTS_PER_MINUTE", 60).clamp(10, 10_000);
        let link_expiry_minutes = env_parse::<i64>("LINK_EXPIRY_MINUTES", 10).clamp(1, 43_200);
        let audit_log_retention_days =
            env_parse::<i64>("AUDIT_LOG_RETENTION_DAYS", 30).clamp(1, 3650);

        let super_admin_username = env_string("SUPER_ADMIN_USERNAME", "admin");
        let super_admin_password = env_string("SUPER_ADMIN_PASSWORD", "");

        let cloudflare_tunnel_token = env_string("CLOUDFLARE_TUNNEL_TOKEN", "");
        let domain = env_string("DOMAIN", "localhost");

        let raw_dj_name = env_string("DJ_STREAM_NAME", "DJLive");
        let dj_stream_name: String = {
            let trimmed: String = raw_dj_name.trim().chars().take(16).collect();
            if trimmed.is_empty() {
                "DJLive".to_string()
            } else {
                trimmed
            }
        };
        let dj_sample_rate = env_parse("DJ_SAMPLE_RATE", 48000);

        let raw_music_name = env_string("MUSIC_STREAM_NAME", "CableAS1");
        let music_stream_name: String = {
            let trimmed: String = raw_music_name.trim().chars().take(16).collect();
            if trimmed.is_empty() {
                "CableAS1".to_string()
            } else {
                trimmed
            }
        };
        let music_dest_ips: Vec<String> = env_string("MUSIC_DEST_IPS", "")
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();

        let loudness_normalize = env_bool("LOUDNESS_NORMALIZE", true);
        let loudness_target_lufs = env_parse::<f64>("LOUDNESS_TARGET_LUFS", -14.0).clamp(-30.0, -5.0);
        let auto_duck_enabled = env_bool("AUTO_DUCK_ENABLED", true);
        let auto_duck_db = env_parse::<f32>("AUTO_DUCK_DB", -12.0).clamp(-30.0, 0.0);
        let auto_duck_threshold_db =
            env_parse::<f32>("AUTO_DUCK_THRESHOLD_DB", -36.0).clamp(-60.0, -6.0);
        let dj_mix_into_music = env_bool("DJ_MIX_INTO_MUSIC", false);
        let crossfade_secs = env_parse::<f32>("CROSSFADE_SECS", 2.0).clamp(0.0, 10.0);
        let vban_text_enabled = env_bool("VBAN_TEXT_ENABLED", true);
        let raw_vban_text_name = env_string("VBAN_TEXT_STREAM_NAME", "NowPlaying");
        let vban_text_stream_name: String = {
            let trimmed: String = raw_vban_text_name.trim().chars().take(16).collect();
            if trimmed.is_empty() {
                "NowPlaying".to_string()
            } else {
                trimmed
            }
        };
        let metadata_enrichment_enabled = env_bool("METADATA_ENRICHMENT_ENABLED", !cfg!(test));
        let lastfm_api_key = env_string("LASTFM_API_KEY", "");

        Self {
            udp_ip,
            udp_port,
            vban_dest_port,
            web_host,
            web_port,
            config_file,
            data_dir,
            database_path,
            templates_dir,
            static_dir,
            upload_dir,
            quarantine_dir,
            max_upload_size_bytes,
            downloader_proxies,
            ffmpeg_path,
            ffprobe_path,
            ffmpeg_location,
            ytdlp_path,
            spotdl_path,
            max_concurrent_downloads,
            download_timeout_secs,
            session_timeout_minutes,
            session_ip_binding,
            max_requests_per_minute,
            link_expiry_minutes,
            audit_log_retention_days,
            super_admin_username,
            super_admin_password,
            cloudflare_tunnel_token,
            domain,
            dj_stream_name,
            dj_sample_rate,
            music_stream_name,
            music_dest_ips,
            loudness_normalize,
            loudness_target_lufs,
            auto_duck_enabled,
            auto_duck_db,
            auto_duck_threshold_db,
            dj_mix_into_music,
            crossfade_secs,
            vban_text_enabled,
            vban_text_stream_name,
            metadata_enrichment_enabled,
            lastfm_api_key,
        }
    }

    /// Validate that `SUPER_ADMIN_PASSWORD` is configured securely before startup.
    pub fn validate_startup(&self) -> Result<(), String> {
        let lower = self.super_admin_password.to_lowercase();
        if self.super_admin_password.len() < 12
            || matches!(
                lower.as_str(),
                "changeme123" | "change-me" | "replace-with-a-unique-password"
            )
        {
            return Err(
                "Set SUPER_ADMIN_PASSWORD to a unique password with at least 12 characters before starting."
                    .to_string(),
            );
        }
        Ok(())
    }
}

/// Resolve the SQLite database path: honors `DATABASE_PATH`, falls back to legacy
/// `data/vban_bridge.db` if it exists without `data/klangdeck.db`, and defaults to `data/klangdeck.db`.
fn resolve_database_path(data_dir: &Path) -> PathBuf {
    if let Ok(explicit) = env::var("DATABASE_PATH") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    let preferred = data_dir.join("klangdeck.db");
    let legacy = data_dir.join("vban_bridge.db");
    if !preferred.exists() && legacy.exists() {
        legacy
    } else {
        preferred
    }
}

/// Resolve the project root directory (honoring `KLANGDECK_BASE_DIR` or legacy `VBAN_BASE_DIR`).
fn resolve_base_dir() -> PathBuf {
    for key in ["KLANGDECK_BASE_DIR", "VBAN_BASE_DIR"] {
        if let Ok(explicit) = env::var(key) {
            let p = PathBuf::from(explicit.trim());
            if p.is_dir() {
                return p;
            }
        }
    }

    env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

fn env_string(key: &str, default: &str) -> String {
    env::var(key).unwrap_or_else(|_| default.to_string())
}

fn env_parse<T: std::str::FromStr>(key: &str, default: T) -> T {
    env::var(key)
        .ok()
        .and_then(|v| v.trim().parse::<T>().ok())
        .unwrap_or(default)
}

fn env_bool(key: &str, default: bool) -> bool {
    match env::var(key) {
        Ok(raw) => match raw.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => true,
            "0" | "false" | "no" | "off" => false,
            _ => default,
        },
        Err(_) => default,
    }
}

fn resolve_ffmpeg_binaries(base_dir: &Path) -> (String, String, String) {
    let exe_name = |stem: &str| {
        if cfg!(windows) {
            format!("{stem}.exe")
        } else {
            stem.to_string()
        }
    };

    let mut ffmpeg_bin: Option<PathBuf> = None;
    let mut ffmpeg_dir: Option<PathBuf> = None;

    if let Ok(ffmpeg_env) = env::var("FFMPEG_PATH") {
        let trimmed = ffmpeg_env.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            if p.is_dir() {
                let cand = p.join(exe_name("ffmpeg"));
                if cand.is_file() {
                    ffmpeg_dir = Some(p);
                    ffmpeg_bin = Some(cand);
                }
            } else if p.is_file() {
                ffmpeg_dir = p.parent().map(Path::to_path_buf);
                ffmpeg_bin = Some(p);
            }
        }
    }

    if ffmpeg_bin.is_none() {
        if let Ok(found) = which::which("ffmpeg") {
            ffmpeg_dir = found.parent().map(Path::to_path_buf);
            ffmpeg_bin = Some(found);
        }
    }

    if ffmpeg_bin.is_none() {
        let local_app_data = env::var("LOCALAPPDATA").unwrap_or_default();
        let user_profile = env::var("USERPROFILE").unwrap_or_default();
        let mut candidates = vec![base_dir.join("bin").join(exe_name("ffmpeg"))];
        if cfg!(windows) {
            if !local_app_data.is_empty() {
                candidates.push(
                    PathBuf::from(&local_app_data)
                        .join("Microsoft")
                        .join("WinGet")
                        .join("Links")
                        .join("ffmpeg.exe"),
                );
            }
            if !user_profile.is_empty() {
                candidates.push(
                    PathBuf::from(&user_profile)
                        .join("scoop")
                        .join("shims")
                        .join("ffmpeg.exe"),
                );
            }
            candidates.push(PathBuf::from(r"C:\ProgramData\chocolatey\bin\ffmpeg.exe"));
            candidates.push(PathBuf::from(r"C:\ffmpeg\bin\ffmpeg.exe"));
        }

        for c in candidates {
            if c.exists() {
                ffmpeg_dir = c.parent().map(Path::to_path_buf);
                ffmpeg_bin = Some(c);
                break;
            }
        }

        if ffmpeg_bin.is_none() && cfg!(windows) && !local_app_data.is_empty() {
            let winget_pkgs = PathBuf::from(&local_app_data)
                .join("Microsoft")
                .join("WinGet")
                .join("Packages");
            if winget_pkgs.is_dir() {
                if let Some(found) = find_file_recursive(&winget_pkgs, "ffmpeg.exe", 4) {
                    ffmpeg_dir = found.parent().map(Path::to_path_buf);
                    ffmpeg_bin = Some(found);
                }
            }
        }
    }

    let ffmpeg_str = ffmpeg_bin
        .as_ref()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| "ffmpeg".to_string());

    let ffprobe_str = resolve_companion_binary("FFPROBE_PATH", "ffprobe", ffmpeg_dir.as_deref());

    let location = ffmpeg_dir
        .as_ref()
        .filter(|d| d.is_dir())
        .map(|d| d.to_string_lossy().into_owned())
        .unwrap_or_else(|| ffmpeg_str.clone());

    (ffmpeg_str, ffprobe_str, location)
}

fn resolve_companion_binary(env_key: &str, name: &str, ffmpeg_dir: Option<&Path>) -> String {
    let bin_name = if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_string()
    };

    if let Ok(val) = env::var(env_key) {
        let p = PathBuf::from(val.trim());
        if !val.trim().is_empty() && p.exists() {
            return p.to_string_lossy().into_owned();
        }
    }

    if let Some(dir) = ffmpeg_dir {
        let cand = dir.join(&bin_name);
        if cand.exists() {
            return cand.to_string_lossy().into_owned();
        }
    }

    which::which(name)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| name.to_string())
}

fn find_file_recursive(dir: &Path, target: &str, max_depth: usize) -> Option<PathBuf> {
    if max_depth == 0 {
        return None;
    }
    let entries = fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file() && path.file_name().and_then(|n| n.to_str()) == Some(target) {
            return Some(path);
        }
        if path.is_dir() {
            if let Some(found) = find_file_recursive(&path, target, max_depth - 1) {
                return Some(found);
            }
        }
    }
    None
}

fn python_dir_sort_key(name: &str) -> (Vec<u64>, String) {
    let mut nums = Vec::new();
    let mut current: Option<u64> = None;
    for b in name.bytes() {
        if b.is_ascii_digit() {
            let d = (b - b'0') as u64;
            current = Some(current.unwrap_or(0).saturating_mul(10).saturating_add(d));
        } else if let Some(n) = current.take() {
            nums.push(n);
        }
    }
    if let Some(n) = current {
        nums.push(n);
    }
    (nums, name.to_ascii_lowercase())
}

fn find_in_python_scripts_dir(
    root: &Path,
    bin_name: &str,
    python_prefix_only: bool,
) -> Option<PathBuf> {
    if !root.is_dir() {
        return None;
    }
    let mut subdirs: Vec<(String, PathBuf)> = fs::read_dir(root)
        .ok()?
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if !path.is_dir() {
                return None;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if python_prefix_only && !name.to_ascii_lowercase().starts_with("python") {
                return None;
            }
            Some((name, path))
        })
        .collect();

    // Prefer newer Python installations deterministically (e.g. pythoncore-3.15-64 > 3.9, Python312 > Python39).
    subdirs.sort_by_key(|(a, _)| std::cmp::Reverse(python_dir_sort_key(a)));

    for (_, dir) in subdirs {
        let cand = dir.join("Scripts").join(bin_name);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

fn resolve_downloader_binary(env_key: &str, name: &str, base_dir: &Path) -> String {
    let explicit_env = env::var(env_key).ok();
    let local_app_data = env::var_os("LOCALAPPDATA").map(PathBuf::from);
    let app_data = env::var_os("APPDATA").map(PathBuf::from);
    let user_profile = if cfg!(windows) {
        env::var_os("USERPROFILE").map(PathBuf::from)
    } else {
        env::var_os("HOME").map(PathBuf::from)
    };
    let program_files = env::var_os("ProgramFiles").map(PathBuf::from);

    resolve_downloader_binary_with_roots(
        explicit_env.as_deref(),
        name,
        base_dir,
        |bin| which::which(bin).ok(),
        local_app_data.as_deref(),
        app_data.as_deref(),
        user_profile.as_deref(),
        program_files.as_deref(),
        cfg!(windows),
        true,
    )
}

#[allow(clippy::too_many_arguments)]
fn resolve_downloader_binary_with_roots<F>(
    explicit_env: Option<&str>,
    name: &str,
    base_dir: &Path,
    which_fn: F,
    local_app_data: Option<&Path>,
    app_data: Option<&Path>,
    user_profile: Option<&Path>,
    program_files: Option<&Path>,
    is_windows: bool,
    include_system_defaults: bool,
) -> String
where
    F: Fn(&str) -> Option<PathBuf>,
{
    let bin_name = if is_windows {
        format!("{name}.exe")
    } else {
        name.to_string()
    };

    if let Some(val) = explicit_env {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            if p.is_file() {
                return p.to_string_lossy().into_owned();
            }
            if p.is_dir() {
                let cand = p.join(&bin_name);
                if cand.is_file() {
                    return cand.to_string_lossy().into_owned();
                }
            }
        }
    }

    if let Some(found) = which_fn(name) {
        if found.is_file() {
            return found.to_string_lossy().into_owned();
        }
    }

    let scripts_dir = if is_windows { "Scripts" } else { "bin" };
    let mut candidates = vec![
        base_dir.join("bin").join(&bin_name),
        base_dir.join("venv").join(scripts_dir).join(&bin_name),
        base_dir.join(".venv").join(scripts_dir).join(&bin_name),
    ];

    if is_windows {
        if let Some(lad) = local_app_data {
            candidates.push(
                lad.join("Microsoft")
                    .join("WinGet")
                    .join("Links")
                    .join(&bin_name),
            );
            candidates.push(lad.join("Python").join("bin").join(&bin_name));
        }
        if let Some(profile) = user_profile {
            candidates.push(profile.join("scoop").join("shims").join(&bin_name));
            candidates.push(profile.join(".local").join("bin").join(&bin_name));
        }
        if include_system_defaults {
            candidates.push(PathBuf::from(r"C:\ProgramData\chocolatey\bin").join(&bin_name));
        }
    } else {
        if let Some(home) = user_profile {
            candidates.push(home.join(".local").join("bin").join(&bin_name));
        }
        if include_system_defaults {
            candidates.push(PathBuf::from("/opt/homebrew/bin").join(&bin_name));
            candidates.push(PathBuf::from("/usr/local/bin").join(&bin_name));
        }
    }

    for cand in candidates {
        if cand.is_file() {
            return cand.to_string_lossy().into_owned();
        }
    }

    if is_windows {
        // Check standard Windows Python Scripts directories (Python Install Manager,
        // official python.org per-user/all-users installers, and `pip install --user`).
        if let Some(lad) = local_app_data {
            if let Some(found) = find_in_python_scripts_dir(&lad.join("Python"), &bin_name, false) {
                return found.to_string_lossy().into_owned();
            }
            if let Some(found) = find_in_python_scripts_dir(
                &lad.join("Programs").join("Python"),
                &bin_name,
                false,
            ) {
                return found.to_string_lossy().into_owned();
            }
        }
        if let Some(roaming) = app_data {
            if let Some(found) =
                find_in_python_scripts_dir(&roaming.join("Python"), &bin_name, false)
            {
                return found.to_string_lossy().into_owned();
            }
        }
        if let Some(pf) = program_files {
            if let Some(found) = find_in_python_scripts_dir(pf, &bin_name, true) {
                return found.to_string_lossy().into_owned();
            }
        }

        // Check sibling `Scripts` directory of any `python` / `python3` executable on PATH
        // (covers custom installs, Conda, etc. when Python is on PATH but Scripts is not).
        for py_cmd in ["python", "python3"] {
            if let Some(py_exe) = which_fn(py_cmd) {
                if let Some(py_dir) = py_exe.parent() {
                    let cand = py_dir.join("Scripts").join(&bin_name);
                    if cand.is_file() {
                        return cand.to_string_lossy().into_owned();
                    }
                }
            }
        }

        // Fallback to WinGet Packages directory (matches ffmpeg discovery).
        if let Some(lad) = local_app_data {
            let winget_pkgs = lad.join("Microsoft").join("WinGet").join("Packages");
            if winget_pkgs.is_dir() {
                if let Some(found) = find_file_recursive(&winget_pkgs, &bin_name, 4) {
                    return found.to_string_lossy().into_owned();
                }
            }
        }
    }

    name.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_database_path_prefers_klangdeck_db_with_legacy_fallback() {
        let dir = tempfile::tempdir().unwrap();
        // Fresh data directory defaults to klangdeck.db
        assert_eq!(
            resolve_database_path(dir.path()),
            dir.path().join("klangdeck.db")
        );

        // Existing legacy vban_bridge.db is preserved automatically
        let legacy = dir.path().join("vban_bridge.db");
        fs::write(&legacy, b"").unwrap();
        assert_eq!(resolve_database_path(dir.path()), legacy);

        // Once klangdeck.db exists, it takes precedence
        let preferred = dir.path().join("klangdeck.db");
        fs::write(&preferred, b"").unwrap();
        assert_eq!(resolve_database_path(dir.path()), preferred);
    }

    #[test]
    fn resolve_downloader_binary_supports_explicit_file_and_dir() {
        let dir = tempfile::tempdir().unwrap();
        let tools_dir = dir.path().join("tools");
        fs::create_dir_all(&tools_dir).unwrap();
        let exe = tools_dir.join("yt-dlp.exe");
        fs::write(&exe, b"").unwrap();

        // Explicit file path
        let found_file = resolve_downloader_binary_with_roots(
            Some(exe.to_str().unwrap()),
            "yt-dlp",
            dir.path(),
            |_| None,
            None,
            None,
            None,
            None,
            true,
            false,
        );
        assert_eq!(PathBuf::from(found_file), exe);

        // Explicit directory path resolves to <dir>/yt-dlp.exe
        let found_dir = resolve_downloader_binary_with_roots(
            Some(tools_dir.to_str().unwrap()),
            "yt-dlp",
            dir.path(),
            |_| None,
            None,
            None,
            None,
            None,
            true,
            false,
        );
        assert_eq!(PathBuf::from(found_dir), exe);
    }

    #[test]
    fn resolve_downloader_binary_discovers_windows_python_install_manager_scripts() {
        let dir = tempfile::tempdir().unwrap();
        let lad = dir.path().join("LocalAppData");
        let old_py = lad.join("Python").join("pythoncore-3.9-64").join("Scripts");
        let new_py = lad.join("Python").join("pythoncore-3.15-64").join("Scripts");
        fs::create_dir_all(&old_py).unwrap();
        fs::create_dir_all(&new_py).unwrap();
        fs::write(old_py.join("yt-dlp.exe"), b"").unwrap();
        let expected = new_py.join("yt-dlp.exe");
        fs::write(&expected, b"").unwrap();

        let found = resolve_downloader_binary_with_roots(
            None,
            "yt-dlp",
            dir.path(),
            |_| None,
            Some(&lad),
            None,
            None,
            None,
            true,
            false,
        );
        assert_eq!(PathBuf::from(found), expected);
    }

    #[test]
    fn resolve_downloader_binary_discovers_programs_python_roaming_and_winget_packages() {
        let dir = tempfile::tempdir().unwrap();
        let lad = dir.path().join("LocalAppData");
        let roaming = dir.path().join("AppData");

        // 1. WinGet Packages recursive fallback
        let winget_bin = lad
            .join("Microsoft")
            .join("WinGet")
            .join("Packages")
            .join("yt-dlp.yt-dlp_Microsoft")
            .join("yt-dlp.exe");
        fs::create_dir_all(winget_bin.parent().unwrap()).unwrap();
        fs::write(&winget_bin, b"").unwrap();

        let found_winget = resolve_downloader_binary_with_roots(
            None,
            "yt-dlp",
            dir.path(),
            |_| None,
            Some(&lad),
            Some(&roaming),
            None,
            None,
            true,
            false,
        );
        assert_eq!(PathBuf::from(found_winget), winget_bin);

        // 2. Roaming AppData\Python\Python312\Scripts takes priority over recursive WinGet scan
        let roaming_bin = roaming
            .join("Python")
            .join("Python312")
            .join("Scripts")
            .join("yt-dlp.exe");
        fs::create_dir_all(roaming_bin.parent().unwrap()).unwrap();
        fs::write(&roaming_bin, b"").unwrap();

        let found_roaming = resolve_downloader_binary_with_roots(
            None,
            "yt-dlp",
            dir.path(),
            |_| None,
            Some(&lad),
            Some(&roaming),
            None,
            None,
            true,
            false,
        );
        assert_eq!(PathBuf::from(found_roaming), roaming_bin);

        // 3. LocalAppData\Programs\Python\Python312\Scripts prefers 312 over 39
        let prog_old = lad
            .join("Programs")
            .join("Python")
            .join("Python39")
            .join("Scripts")
            .join("yt-dlp.exe");
        let prog_new = lad
            .join("Programs")
            .join("Python")
            .join("Python312")
            .join("Scripts")
            .join("yt-dlp.exe");
        fs::create_dir_all(prog_old.parent().unwrap()).unwrap();
        fs::create_dir_all(prog_new.parent().unwrap()).unwrap();
        fs::write(&prog_old, b"").unwrap();
        fs::write(&prog_new, b"").unwrap();

        let found_prog = resolve_downloader_binary_with_roots(
            None,
            "yt-dlp",
            dir.path(),
            |_| None,
            Some(&lad),
            Some(&roaming),
            None,
            None,
            true,
            false,
        );
        assert_eq!(PathBuf::from(found_prog), prog_new);
    }

    #[test]
    fn resolve_downloader_binary_discovers_dot_venv_python_sibling_and_unix_local_bin() {
        let dir = tempfile::tempdir().unwrap();

        // Sibling Scripts dir of python on PATH
        let custom_py_dir = dir.path().join("CustomPy");
        let custom_scripts = custom_py_dir.join("Scripts");
        fs::create_dir_all(&custom_scripts).unwrap();
        let py_exe = custom_py_dir.join("python.exe");
        let sibling_ytdlp = custom_scripts.join("yt-dlp.exe");
        fs::write(&py_exe, b"").unwrap();
        fs::write(&sibling_ytdlp, b"").unwrap();

        let found_sibling = resolve_downloader_binary_with_roots(
            None,
            "yt-dlp",
            dir.path(),
            |bin| if bin == "python" { Some(py_exe.clone()) } else { None },
            None,
            None,
            None,
            None,
            true,
            false,
        );
        assert_eq!(PathBuf::from(found_sibling), sibling_ytdlp);

        // Project-local .venv
        let dot_venv_bin = dir.path().join(".venv").join("Scripts").join("yt-dlp.exe");
        fs::create_dir_all(dot_venv_bin.parent().unwrap()).unwrap();
        fs::write(&dot_venv_bin, b"").unwrap();

        let found_venv = resolve_downloader_binary_with_roots(
            None,
            "yt-dlp",
            dir.path(),
            |_| None,
            None,
            None,
            None,
            None,
            true,
            false,
        );
        assert_eq!(PathBuf::from(found_venv), dot_venv_bin);

        // Unix ~/.local/bin
        let home = dir.path().join("home");
        let unix_bin = home.join(".local").join("bin").join("yt-dlp");
        fs::create_dir_all(unix_bin.parent().unwrap()).unwrap();
        fs::write(&unix_bin, b"").unwrap();

        let found_unix = resolve_downloader_binary_with_roots(
            None,
            "yt-dlp",
            dir.path(),
            |_| None,
            None,
            None,
            Some(&home),
            None,
            false,
            false,
        );
        assert_eq!(PathBuf::from(found_unix), unix_bin);

        // Fallback to bare name when nothing exists
        let missing = resolve_downloader_binary_with_roots(
            None,
            "spotdl",
            dir.path(),
            |_| None,
            None,
            None,
            None,
            None,
            true,
            false,
        );
        assert_eq!(missing, "spotdl");
    }
}
