//! Cloudflare Tunnel subprocess manager for VBAN-Bridge.
//!
//! Mirrors `tunnel.py`: locates `cloudflared`, launches either a named tunnel
//! (when `CLOUDFLARE_TUNNEL_TOKEN` is configured) or a quick `trycloudflare.com`
//! tunnel, and streams logs until shutdown.

use std::env;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use tracing::{debug, error, info, warn};

static TUNNEL_CHILD: Mutex<Option<Child>> = Mutex::new(None);
static SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);

/// Locate the `cloudflared` binary in PATH or standard Windows install locations.
pub fn find_cloudflared() -> Option<PathBuf> {
    if let Ok(path) = which::which("cloudflared") {
        return Some(path);
    }

    if cfg!(windows) {
        let mut common_paths = Vec::new();
        if let Ok(profile) = env::var("USERPROFILE") {
            common_paths.push(
                PathBuf::from(profile)
                    .join("cloudflared")
                    .join("cloudflared.exe"),
            );
        }
        common_paths.push(PathBuf::from(r"C:\Program Files\cloudflared\cloudflared.exe"));
        common_paths.push(PathBuf::from(
            r"C:\Program Files (x86)\cloudflared\cloudflared.exe",
        ));

        for p in common_paths {
            if p.exists() {
                return Some(p);
            }
        }
    }

    None
}

fn build_cloudflared_command(cloudflared: &Path, port: u16, tunnel_token: &str) -> Command {
    let mut cmd = Command::new(cloudflared);
    let token = tunnel_token.trim();
    if !token.is_empty() {
        cmd.args(["tunnel", "run"]);
        cmd.env("TUNNEL_TOKEN", token);
    } else {
        let local_url = format!("http://localhost:{port}");
        cmd.args(["tunnel", "--url", &local_url, "--no-autoupdate"]);
        cmd.env_remove("TUNNEL_TOKEN");
    }
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    cmd
}

/// Start a Cloudflare Tunnel pointing at `http://localhost:{port}`.
///
/// Blocks until the `cloudflared` process exits; intended for a background thread.
pub fn start_tunnel(port: u16, tunnel_token: &str) {
    let Some(cloudflared) = find_cloudflared() else {
        error!(
            "❌ cloudflared not found. Install it:\n   \
             winget install Cloudflare.cloudflared\n   \
             or download from https://developers.cloudflare.com/cloudflare-one/connections/connect-networks/downloads/"
        );
        return;
    };

    SHUTDOWN_REQUESTED.store(false, Ordering::SeqCst);

    let mut cmd = build_cloudflared_command(&cloudflared, port, tunnel_token);
    if !tunnel_token.trim().is_empty() {
        info!("🌐 Starting named Cloudflare Tunnel...");
    } else {
        info!("🌐 Starting quick Cloudflare Tunnel → http://localhost:{port}");
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) => {
            error!("❌ Failed to start cloudflared: {err}");
            return;
        }
    };

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    {
        let mut guard = TUNNEL_CHILD.lock().expect("tunnel mutex poisoned");
        *guard = Some(child);
    }

    let log_reader = |pipe: Option<std::process::ChildStdout>| {
        if let Some(out) = pipe {
            let reader = BufReader::new(out);
            for line in reader.lines().map_while(Result::ok) {
                log_tunnel_line(&line);
                if SHUTDOWN_REQUESTED.load(Ordering::SeqCst) {
                    break;
                }
            }
        }
    };

    let stderr_handle = std::thread::spawn(move || {
        if let Some(err_pipe) = stderr {
            let reader = BufReader::new(err_pipe);
            for line in reader.lines().map_while(Result::ok) {
                log_tunnel_line(&line);
                if SHUTDOWN_REQUESTED.load(Ordering::SeqCst) {
                    break;
                }
            }
        }
    });

    log_reader(stdout);
    let _ = stderr_handle.join();

    if let Ok(mut guard) = TUNNEL_CHILD.lock() {
        if let Some(ref mut proc) = *guard {
            let _ = proc.wait();
        }
        *guard = None;
    }
    info!("🌐 Cloudflare Tunnel stopped.");
}

/// Terminate the running `cloudflared` subprocess, if any.
pub fn stop_tunnel() {
    SHUTDOWN_REQUESTED.store(true, Ordering::SeqCst);
    if let Ok(mut guard) = TUNNEL_CHILD.lock() {
        if let Some(ref mut child) = *guard {
            if let Err(err) = child.kill() {
                error!("Error stopping tunnel: {err}");
            }
            let _ = child.wait();
            info!("🌐 Tunnel process terminated.");
        }
        *guard = None;
    }
}

fn log_tunnel_line(raw: &str) {
    let line = raw.trim();
    if line.is_empty() {
        return;
    }
    let lower = line.to_lowercase();
    if line.contains("trycloudflare.com") || line.contains("https://") {
        info!("🌐 Tunnel URL: {line}");
    } else if lower.contains("registered tunnel connection") {
        info!("🌐 Tunnel: {line}");
    } else if line.contains(" WRN ") || line.starts_with("WRN") || line.contains("trying another address") {
        warn!("🌐 Tunnel: {line}");
    } else if line.contains(" ERR ") || line.starts_with("ERR") || (lower.contains("error") && !lower.contains("wrn")) {
        error!("🌐 Tunnel: {line}");
    } else {
        debug!("🌐 Tunnel: {line}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn named_tunnel_passes_token_via_env_not_cli_args() {
        let secret = "super-secret-cf-token-value";
        let cmd = build_cloudflared_command(Path::new("cloudflared"), 8000, secret);

        let args: Vec<_> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args, vec!["tunnel", "run"]);
        assert!(!args.iter().any(|a| a == "--token" || a.contains(secret)));

        let envs: Vec<_> = cmd.get_envs().collect();
        assert!(envs
            .iter()
            .any(|(k, v)| *k == OsStr::new("TUNNEL_TOKEN") && *v == Some(OsStr::new(secret))));
    }

    #[test]
    fn quick_tunnel_omits_token_and_clears_inherited_env() {
        let cmd = build_cloudflared_command(Path::new("cloudflared"), 8080, "   ");

        let args: Vec<_> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            vec!["tunnel", "--url", "http://localhost:8080", "--no-autoupdate"]
        );

        let envs: Vec<_> = cmd.get_envs().collect();
        assert!(envs
            .iter()
            .any(|(k, v)| *k == OsStr::new("TUNNEL_TOKEN") && v.is_none()));
    }
}
