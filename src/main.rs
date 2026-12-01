//! VBAN-Bridge Server Entry Point (Rust port — Step 1).
//!
//! Current status:
//! - [x] Config & `.env` loading (`config.rs`)
//! - [x] VBAN UDP routing engine (`vban_engine.rs`)
//! - [x] Cloudflare tunnel manager (`tunnel.rs`)
//! - [ ] Database schema & SQLite pool (`database/`)
//! - [ ] Security, RBAC, rate limiter, MP3 validator (`security/`)
//! - [ ] Audio player & downloader (`audio/`)
//! - [ ] Axum web server, routes, WebSocket DJ mic, MiniJinja templates (`web/`)

mod config;
mod tunnel;
mod vban_engine;

use axum::{routing::get, Json, Router};
use clap::Parser;
use serde::Serialize;
use std::fs;
use std::net::SocketAddr;
use std::sync::Arc;
use tracing::{error, info};

use crate::config::AppConfig;
use crate::vban_engine::VbanEngine;

#[derive(Parser, Debug)]
#[command(name = "vban-bridge", about = "VBAN-Bridge Music Request System (Rust)")]
struct CliArgs {
    /// Start Cloudflare Tunnel alongside the server
    #[arg(long)]
    tunnel: bool,

    /// Web server port (overrides WEB_PORT)
    #[arg(long)]
    port: Option<u16>,
}

#[derive(Serialize)]
struct HealthResponse {
    status: &'static str,
    runtime: &'static str,
    udp_port: u16,
    route_groups: usize,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let args = CliArgs::parse();
    let cfg = AppConfig::load();

    if let Err(msg) = cfg.validate_startup() {
        error!("{msg}");
        anyhow::bail!(msg);
    }

    let web_port = args.port.unwrap_or(cfg.web_port);

    // Ensure required directories exist
    fs::create_dir_all(&cfg.data_dir)?;
    fs::create_dir_all(&cfg.upload_dir)?;
    fs::create_dir_all(&cfg.quarantine_dir)?;

    // Start VBAN UDP engine in a dedicated OS thread
    let engine = Arc::new(VbanEngine::new(&cfg.config_file));
    {
        let engine_bg = Arc::clone(&engine);
        let udp_ip = cfg.udp_ip.clone();
        let udp_port = cfg.udp_port;
        std::thread::Builder::new()
            .name("vban-udp-router".to_string())
            .spawn(move || engine_bg.run_router_loop(&udp_ip, udp_port))?;
    }
    info!("🎧 VBAN Audio Engine started.");

    // Optional Cloudflare Tunnel
    if args.tunnel {
        let token = cfg.cloudflare_tunnel_token.clone();
        std::thread::Builder::new()
            .name("cloudflare-tunnel".to_string())
            .spawn(move || tunnel::start_tunnel(web_port, &token))?;
        info!("🌐 Cloudflare Tunnel starting...");
    }

    // Minimal placeholder HTTP server until `web/`, `database/`, `security/`, and `audio/` are ported
    let app_engine = Arc::clone(&engine);
    let udp_port = cfg.udp_port;
    let app = Router::new().route(
        "/health",
        get(move || {
            let routes_len = app_engine.get_routes().len();
            async move {
                Json(HealthResponse {
                    status: "ok",
                    runtime: "rust-step1",
                    udp_port,
                    route_groups: routes_len,
                })
            }
        }),
    );

    let bind_addr: SocketAddr = format!("{}:{}", cfg.web_host, web_port).parse()?;
    info!("🌐 Starting Rust server scaffold on http://{bind_addr} (GET /health)");
    let listener = tokio::net::TcpListener::bind(bind_addr).await?;

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;

    tunnel::stop_tunnel();
    info!("🛑 Server shutting down.");
    Ok(())
}

async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
}
