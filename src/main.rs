//! KlangDeck Server Entry Point.
//!
//! Starts the SQLite database, seeds the super admin, launches the VBAN UDP
//! routing engine, optionally spawns a Cloudflare Tunnel, and serves the Axum
//! web application (HTML dashboard, REST APIs, and `/ws/dj` live mic WebSocket).

mod audio;
mod config;
mod database;
mod security;
mod tunnel;
mod vban_engine;
mod web;
mod webhooks;

use clap::Parser;
use std::fs;
use std::net::SocketAddr;
use std::sync::Arc;
use tracing::{error, info, warn};

use crate::audio::mixer::MixerConfig;
use crate::audio::player::AudioPlayer;
use crate::config::AppConfig;
use crate::vban_engine::VbanEngine;
use crate::web::app::{create_application, AppState};

#[derive(Parser, Debug)]
#[command(name = "klangdeck", about = "KlangDeck — Music Request Jukebox, Live DJ Console & VBAN Router")]
struct CliArgs {
    /// Start Cloudflare Tunnel alongside the server
    #[arg(long)]
    tunnel: bool,

    /// Web server port (overrides WEB_PORT)
    #[arg(long)]
    port: Option<u16>,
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
    let mut cfg = AppConfig::load();

    if let Err(msg) = cfg.validate_startup() {
        error!("{msg}");
        anyhow::bail!(msg);
    }

    let web_port = args.port.unwrap_or(cfg.web_port);
    cfg.web_port = web_port;

    info!(
        "🔧 Media tools: ffmpeg='{}', yt-dlp='{}', spotdl='{}'",
        cfg.ffmpeg_path, cfg.ytdlp_path, cfg.spotdl_path
    );
    if cfg.ytdlp_path == "yt-dlp" && which::which("yt-dlp").is_err() {
        warn!(
            "⚠️  yt-dlp was not found on PATH or standard install locations; YouTube search and downloads will fail until yt-dlp is installed or YTDLP_PATH is set in .env."
        );
    }

    // Ensure required directories exist
    fs::create_dir_all(&cfg.data_dir)?;
    fs::create_dir_all(&cfg.upload_dir)?;
    fs::create_dir_all(&cfg.quarantine_dir)?;

    // Initialize SQLite database and seed super admin
    info!("🗄️  Initializing database...");
    let db_pool = database::db::connect(&cfg.database_path).await?;
    database::models::init_db(&db_pool).await?;
    let pw_hash = security::passwords::hash_password(&cfg.super_admin_password)?;
    database::models::seed_super_admin(&db_pool, &cfg.super_admin_username, &pw_hash).await?;
    // Clear any stale 'playing' state left behind by an unclean previous shutdown
    let _ = sqlx::query("UPDATE music_requests SET status = 'played' WHERE status = 'playing'")
        .execute(&db_pool)
        .await;
    info!("👑 Super admin '{}' ready.", cfg.super_admin_username);

    // Start VBAN UDP engine in a dedicated OS thread (backed by SQLite audio_channels)
    let engine = Arc::new(VbanEngine::with_db(
        db_pool.clone(),
        Some(cfg.config_file.clone()),
    ));
    engine.init_from_db().await?;
    {
        let engine_bg = Arc::clone(&engine);
        let udp_ip = cfg.udp_ip.clone();
        let udp_port = cfg.udp_port;
        let vban_dest_port = cfg.vban_dest_port;
        std::thread::Builder::new()
            .name("vban-udp-router".to_string())
            .spawn(move || engine_bg.run_router_loop(&udp_ip, udp_port, vban_dest_port))?;
    }
    info!("🎧 VBAN Audio Engine started.");

    // Initialize audio player and overlay persisted runtime settings from SQLite
    let rt_settings = database::models::load_runtime_settings(&db_pool, &cfg).await;
    let player = AudioPlayer::new(
        Arc::clone(&engine),
        cfg.ffmpeg_path.clone(),
        cfg.ffprobe_path.clone(),
        cfg.ytdlp_path.clone(),
        cfg.vban_dest_port,
        cfg.downloader_proxies.clone(),
    )
    .with_music_output(rt_settings.music_stream_name.clone(), cfg.music_dest_ips.clone())
    .with_dj_stream_name(rt_settings.dj_stream_name.clone())
    .with_loudness_normalization(rt_settings.loudness_normalize, rt_settings.loudness_target_lufs)
    .with_mixer_config(MixerConfig {
        auto_duck_enabled: rt_settings.auto_duck_enabled,
        auto_duck_db: rt_settings.auto_duck_db,
        auto_duck_threshold_db: rt_settings.auto_duck_threshold_db,
        dj_mix_into_music: rt_settings.dj_mix_into_music,
        eq_enabled: rt_settings.eq_enabled,
        eq_low_db: rt_settings.eq_low_db,
        eq_mid_db: rt_settings.eq_mid_db,
        eq_high_db: rt_settings.eq_high_db,
        limiter_enabled: rt_settings.limiter_enabled,
        limiter_ceiling_db: rt_settings.limiter_ceiling_db,
    })
    .with_crossfade_secs(rt_settings.crossfade_secs)
    .with_silence_detection(audio::player::SilenceDetectConfig {
        enabled: rt_settings.silence_detect_enabled,
        threshold_db: rt_settings.silence_threshold_db,
        timeout_secs: rt_settings.silence_timeout_secs,
    })
    .with_vban_text(cfg.vban_text_enabled, cfg.vban_text_stream_name.clone());

    // Optional Cloudflare Tunnel
    if args.tunnel {
        let token = cfg.cloudflare_tunnel_token.clone();
        std::thread::Builder::new()
            .name("cloudflare-tunnel".to_string())
            .spawn(move || tunnel::start_tunnel(web_port, &token))?;
        info!("🌐 Cloudflare Tunnel starting...");
    }

    let bind_addr: SocketAddr = format!("{}:{}", cfg.web_host, web_port).parse()?;
    let cleanup_upload_dir = cfg.upload_dir.clone();
    let cleanup_audit_days = cfg.audit_log_retention_days;
    let app_state = Arc::new(AppState::new(cfg, db_pool.clone(), engine, player.clone()));
    app_state.set_runtime_settings(rt_settings.clone());
    app_state
        .rate_limiter
        .set_max_requests(rt_settings.max_requests_per_minute);
    let icecast_cfg = audio::icecast::load_icecast_config(&db_pool).await;
    if icecast_cfg.enabled {
        app_state.icecast.apply_config(icecast_cfg);
    }
    let icecast_for_shutdown = Arc::clone(&app_state.icecast);
    let station_handle = audio::station::spawn_station_task(
        db_pool.clone(),
        player.clone(),
        Arc::clone(&app_state.advance_lock),
        app_state.events.clone(),
    );
    let cleanup_handle = database::cleanup::spawn_cleanup_task(
        db_pool.clone(),
        cleanup_upload_dir,
        cleanup_audit_days,
    );
    let app = create_application(app_state);

    info!("🌐 Starting KlangDeck Web Dashboard on http://{bind_addr}...");
    let listener = tokio::net::TcpListener::bind(bind_addr).await?;

    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await?;

    cleanup_handle.abort();
    station_handle.abort();
    icecast_for_shutdown.stop();
    player.stop();
    tunnel::stop_tunnel();
    db_pool.close().await;
    info!("🛑 Server shutting down.");
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut stream) => {
                stream.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {
            info!("Received Ctrl+C / SIGINT; initiating graceful shutdown...");
        }
        _ = terminate => {
            info!("Received SIGTERM; initiating graceful shutdown...");
        }
    }
}
