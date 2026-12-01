//! Cloudflare Tunnel subprocess manager for VBAN-Bridge.
//!
//! Mirrors `tunnel.py`: locates `cloudflared`, launches either a named tunnel
//! (when `CLOUDFLARE_TUNNEL_TOKEN` is configured) or a quick `trycloudflare.com`
//! tunnel, and streams logs until shutdown.

use std::env;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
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

    let mut cmd = Command::new(&cloudflared);
    if !tunnel_token.is_empty() {
        cmd.args(["tunnel", "run", "--token", tunnel_token]);
        info!("🌐 Starting named Cloudflare Tunnel...");
    } else {
        let local_url = format!("http://localhost:{port}");
        cmd.args(["tunnel", "--url", &local_url, "--no-autoupdate"]);
        info!("🌐 Starting quick Cloudflare Tunnel → {local_url}");
    }

    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());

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

pub fn is_tunnel_running() -> bool {
    if let Ok(mut guard) = TUNNEL_CHILD.lock() {
        if let Some(ref mut child) = *guard {
            return matches!(child.try_wait(), Ok(None));
        }
    }
    false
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
