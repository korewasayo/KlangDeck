//! VBAN UDP packet routing engine, telemetry, discovery, and protocol helpers.
//!
//! Provides the 28-byte VBAN audio, text, and service-ping packet builders used
//! across `audio::player` and `web::routes_dj`.

use serde::{Deserialize, Serialize};
use socket2::{Domain, Protocol, Socket, Type};
use sqlx::{FromRow, SqlitePool};
use std::collections::HashMap;
use std::fs;
use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use thiserror::Error;
use tracing::{error, info};

use crate::audio::loudness::apply_linear_gain_s16le;
use crate::audio::mixer::compute_pcm_rms_db;

pub const VBAN_HEADER_LEN: usize = 28;
pub const VBAN_MAGIC: &[u8; 4] = b"VBAN";
pub const VBAN_PROTOCOL_MASK: u8 = 0xE0;
pub const VBAN_PROTOCOL_AUDIO: u8 = 0x00;
pub const VBAN_PROTOCOL_TXT: u8 = 0x40;
pub const VBAN_PROTOCOL_SERVICE: u8 = 0x60;
pub const VBAN_TXT_UTF8: u8 = 0x10;
pub const VBAN_SERVICE_IDENTIFICATION: u8 = 0x00;
pub const VBAN_SERVICE_FNCT_PING0: u8 = 0x00;
pub const VBAN_SERVICE_FNCT_REPLY: u8 = 0x80;
pub const VBAN_MAX_TEXT_PAYLOAD: usize = 1436;
const VBAN_PING0_PAYLOAD_LEN: usize = 688;
const VBAN_SR_MASK: u8 = 0x1F;
const VBAN_DATATYPE_MASK: u8 = 0x07;
const VBAN_DATATYPE_INT16: u8 = 0x01;
const SOCKET_BUF_BYTES: usize = 1024 * 1024;
const ROUTE_ONLINE_WINDOW: Duration = Duration::from_secs(3);
const DISCOVERY_STALE_WINDOW: Duration = Duration::from_secs(60);
const MAX_TRACKED_STREAMS: usize = 64;
pub const MAX_ROUTE_GAIN: f32 = 2.0;

/// Official VBAN protocol sample-rate table (`VBAN_SRList`, indices 0..=20).
pub const VBAN_SR_LIST: [u32; 21] = [
    6000, 12000, 24000, 48000, 96000, 192000, 384000, 8000, 16000, 32000, 64000, 128000, 256000,
    512000, 11025, 22050, 44100, 88200, 176400, 352800, 705600,
];

/// Map a sample rate in Hz to its VBAN header `format_SR` index (audio protocol, 0..=20).
pub fn sample_rate_to_vban_sr(sample_rate: u32) -> Option<u8> {
    VBAN_SR_LIST
        .iter()
        .position(|&sr| sr == sample_rate)
        .map(|idx| idx as u8)
}

fn default_route_gain() -> f32 {
    1.0
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RouteDestination {
    pub dest_ip: String,
    pub new_name: String,
    pub active: bool,
    #[serde(default = "default_route_gain")]
    pub gain: f32,
    #[serde(default)]
    pub muted: bool,
}

#[derive(Debug, Clone)]
struct StreamTelemetry {
    source_ip: String,
    stream_name: String,
    packets_total: u64,
    bytes_total: u64,
    window_start: Instant,
    window_packets: u64,
    packets_per_sec: f64,
    sample_rate: u32,
    channels: u8,
    rms_db: f32,
    last_seen: Instant,
}

#[derive(Debug, Clone, Serialize)]
pub struct StreamStatsSnapshot {
    pub online: bool,
    pub packets_total: u64,
    pub bytes_total: u64,
    pub packets_per_sec: f64,
    pub sample_rate: u32,
    pub channels: u8,
    pub rms_db: f32,
    pub last_seen_secs_ago: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct DiscoveredStream {
    pub source_ip: String,
    pub stream_name: String,
    pub sample_rate: u32,
    pub channels: u8,
    pub packets_per_sec: f64,
    pub rms_db: f32,
    pub last_seen_secs_ago: f64,
}

pub type RouteMap = HashMap<String, Vec<RouteDestination>>;

#[derive(Debug, Error)]
pub enum RouteError {
    #[error("Route not found")]
    NotFound,
    #[error("Destination IP already exists for this stream")]
    DuplicateDestination,
    #[error("Database error: {0}")]
    Database(#[from] sqlx::Error),
}

#[derive(Debug, FromRow)]
struct AudioChannelRow {
    name: String,
    source_ip: String,
    stream_name: String,
    dest_ip: String,
    is_active: i64,
    gain: f64,
    muted: i64,
}

#[derive(Debug, Clone)]
pub struct VbanEngine {
    routes: Arc<RwLock<RouteMap>>,
    telemetry: Arc<RwLock<HashMap<String, StreamTelemetry>>>,
    version: Arc<AtomicU64>,
    config_file: PathBuf,
    db: Option<SqlitePool>,
    db_write_lock: Arc<tokio::sync::Mutex<()>>,
}

impl VbanEngine {
    /// Create a new VBAN engine backed by a JSON file (legacy / standalone test mode).
    #[cfg(test)]
    pub fn new(config_file: impl Into<PathBuf>) -> Self {
        let engine = Self {
            routes: Arc::new(RwLock::new(HashMap::new())),
            telemetry: Arc::new(RwLock::new(HashMap::new())),
            version: Arc::new(AtomicU64::new(1)),
            config_file: config_file.into(),
            db: None,
            db_write_lock: Arc::new(tokio::sync::Mutex::new(())),
        };
        engine.load_config();
        engine
    }

    /// Create a new VBAN engine backed by SQLite `audio_channels`, with an optional
    /// legacy `vban_config.json` path used for one-time automatic migration.
    pub fn with_db(db: SqlitePool, legacy_json_path: Option<PathBuf>) -> Self {
        Self {
            routes: Arc::new(RwLock::new(HashMap::new())),
            telemetry: Arc::new(RwLock::new(HashMap::new())),
            version: Arc::new(AtomicU64::new(1)),
            config_file: legacy_json_path.unwrap_or_default(),
            db: Some(db),
            db_write_lock: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    /// Load VBAN routes from SQLite `audio_channels`, performing a one-time import
    /// from legacy `vban_config.json` if present and not yet migrated.
    pub async fn init_from_db(&self) -> Result<(), sqlx::Error> {
        let Some(pool) = &self.db else {
            self.load_config();
            return Ok(());
        };
        let _write_guard = self.db_write_lock.lock().await;

        let existing_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM audio_channels")
            .fetch_one(pool)
            .await?;

        let migrated_flag: Option<String> = sqlx::query_scalar(
            "SELECT value FROM station_settings WHERE key = 'vban_routes_migrated_from_json'",
        )
        .fetch_optional(pool)
        .await?;

        if existing_count == 0
            && migrated_flag.as_deref() != Some("1")
            && !self.config_file.as_os_str().is_empty()
            && self.config_file.is_file()
        {
            if let Ok(raw) = fs::read_to_string(&self.config_file) {
                if let Ok(legacy_map) = serde_json::from_str::<RouteMap>(&raw) {
                    let mut tx = pool.begin().await?;
                    let mut imported: usize = 0;
                    for (route_key, dests) in legacy_map {
                        if let Some((source_ip, stream_name)) = route_key.rsplit_once("::") {
                            for dest in dests {
                                let clamped_gain = if dest.gain.is_finite() {
                                    dest.gain.clamp(0.0, MAX_ROUTE_GAIN) as f64
                                } else {
                                    1.0
                                };
                                let res = sqlx::query(
                                    "INSERT OR IGNORE INTO audio_channels \
                                     (name, source_ip, stream_name, dest_ip, is_active, gain, muted, updated_at) \
                                     VALUES (?, ?, ?, ?, ?, ?, ?, datetime('now'))",
                                )
                                .bind(&dest.new_name)
                                .bind(source_ip)
                                .bind(stream_name)
                                .bind(&dest.dest_ip)
                                .bind(if dest.active { 1i64 } else { 0i64 })
                                .bind(clamped_gain)
                                .bind(if dest.muted { 1i64 } else { 0i64 })
                                .execute(&mut *tx)
                                .await?;
                                imported += res.rows_affected() as usize;
                            }
                        }
                    }
                    sqlx::query(
                        "INSERT INTO station_settings (key, value, updated_at) \
                         VALUES ('vban_routes_migrated_from_json', '1', datetime('now')) \
                         ON CONFLICT(key) DO UPDATE SET value = '1', updated_at = datetime('now')",
                    )
                    .execute(&mut *tx)
                    .await?;
                    tx.commit().await?;
                    if imported > 0 {
                        info!(
                            "Migrated {imported} VBAN route(s) from legacy {} into SQLite audio_channels.",
                            self.config_file.display()
                        );
                    }
                }
            }
        } else if existing_count > 0 && migrated_flag.as_deref() != Some("1") {
            sqlx::query(
                "INSERT INTO station_settings (key, value, updated_at) \
                 VALUES ('vban_routes_migrated_from_json', '1', datetime('now')) \
                 ON CONFLICT(key) DO UPDATE SET value = '1', updated_at = datetime('now')",
            )
            .execute(pool)
            .await?;
        }

        self.reload_from_db_pool(pool).await
    }

    async fn reload_from_db_pool(&self, pool: &SqlitePool) -> Result<(), sqlx::Error> {
        let rows: Vec<AudioChannelRow> = sqlx::query_as(
            "SELECT name, source_ip, stream_name, dest_ip, is_active, gain, muted \
             FROM audio_channels ORDER BY id ASC",
        )
        .fetch_all(pool)
        .await?;

        let mut map: RouteMap = HashMap::new();
        for row in rows {
            let key = make_route_key(&row.source_ip, &row.stream_name);
            let gain = if row.gain.is_finite() {
                (row.gain as f32).clamp(0.0, MAX_ROUTE_GAIN)
            } else {
                1.0
            };
            map.entry(key).or_default().push(RouteDestination {
                dest_ip: row.dest_ip,
                new_name: row.name,
                active: row.is_active != 0,
                gain,
                muted: row.muted != 0,
            });
        }

        {
            let mut guard = self.routes.write().expect("route lock poisoned");
            *guard = map;
        }
        self.version.fetch_add(1, Ordering::Release);
        Ok(())
    }

    /// Persist a new VBAN route (SQLite when DB-backed, JSON otherwise).
    pub async fn add_route_persisted(
        &self,
        source_ip: &str,
        stream_name: &str,
        dest_ip: &str,
        new_name: &str,
        created_by: Option<i64>,
    ) -> Result<(), RouteError> {
        let Some(pool) = &self.db else {
            return self.add_route(source_ip, stream_name, dest_ip, new_name);
        };
        let _write_guard = self.db_write_lock.lock().await;

        let insert_res = sqlx::query(
            "INSERT INTO audio_channels \
             (name, source_ip, stream_name, dest_ip, is_active, gain, muted, created_by, updated_at) \
             VALUES (?, ?, ?, ?, 1, 1.0, 0, ?, datetime('now'))",
        )
        .bind(new_name)
        .bind(source_ip)
        .bind(stream_name)
        .bind(dest_ip)
        .bind(created_by)
        .execute(pool)
        .await;

        match insert_res {
            Ok(_) => {
                self.reload_from_db_pool(pool).await?;
                Ok(())
            }
            Err(sqlx::Error::Database(db_err)) if db_err.is_unique_violation() => {
                Err(RouteError::DuplicateDestination)
            }
            Err(err) => Err(RouteError::Database(err)),
        }
    }

    /// Toggle a VBAN route's active flag (SQLite when DB-backed, JSON otherwise).
    pub async fn toggle_route_persisted(
        &self,
        source_ip: &str,
        stream_name: &str,
        dest_ip: &str,
    ) -> Result<bool, RouteError> {
        let Some(pool) = &self.db else {
            return self.toggle_route(source_ip, stream_name, dest_ip);
        };
        let _write_guard = self.db_write_lock.lock().await;

        let new_active: Option<i64> = sqlx::query_scalar(
            "UPDATE audio_channels \
             SET is_active = CASE WHEN is_active = 0 THEN 1 ELSE 0 END, updated_at = datetime('now') \
             WHERE source_ip = ? AND stream_name = ? AND dest_ip = ? \
             RETURNING is_active",
        )
        .bind(source_ip)
        .bind(stream_name)
        .bind(dest_ip)
        .fetch_optional(pool)
        .await?;

        match new_active {
            Some(flag) => {
                self.reload_from_db_pool(pool).await?;
                Ok(flag != 0)
            }
            None => Err(RouteError::NotFound),
        }
    }

    /// Delete a VBAN route (SQLite when DB-backed, JSON otherwise).
    pub async fn delete_route_persisted(
        &self,
        source_ip: &str,
        stream_name: &str,
        dest_ip: &str,
    ) -> Result<(), RouteError> {
        let Some(pool) = &self.db else {
            return self.delete_route(source_ip, stream_name, dest_ip);
        };
        let _write_guard = self.db_write_lock.lock().await;

        let res = sqlx::query(
            "DELETE FROM audio_channels WHERE source_ip = ? AND stream_name = ? AND dest_ip = ?",
        )
        .bind(source_ip)
        .bind(stream_name)
        .bind(dest_ip)
        .execute(pool)
        .await?;

        if res.rows_affected() == 0 {
            return Err(RouteError::NotFound);
        }

        self.reload_from_db_pool(pool).await?;
        Ok(())
    }

    /// Atomically update a VBAN route's gain and/or mute state (SQLite when DB-backed, JSON otherwise).
    pub async fn set_route_gain_persisted(
        &self,
        source_ip: &str,
        stream_name: &str,
        dest_ip: &str,
        gain: Option<f32>,
        muted: Option<bool>,
    ) -> Result<(f32, bool), RouteError> {
        let Some(pool) = &self.db else {
            return self.set_route_gain(source_ip, stream_name, dest_ip, gain, muted);
        };
        let _write_guard = self.db_write_lock.lock().await;

        let gain_param: Option<f64> = gain
            .filter(|g| g.is_finite())
            .map(|g| g.clamp(0.0, MAX_ROUTE_GAIN) as f64);
        let muted_param: Option<i64> = muted.map(|m| if m { 1 } else { 0 });

        let updated: Option<(f64, i64)> = sqlx::query_as(
            "UPDATE audio_channels \
             SET gain = COALESCE(?, gain), muted = COALESCE(?, muted), updated_at = datetime('now') \
             WHERE source_ip = ? AND stream_name = ? AND dest_ip = ? \
             RETURNING gain, muted",
        )
        .bind(gain_param)
        .bind(muted_param)
        .bind(source_ip)
        .bind(stream_name)
        .bind(dest_ip)
        .fetch_optional(pool)
        .await?;

        let Some((final_gain, final_muted)) = updated else {
            return Err(RouteError::NotFound);
        };

        self.reload_from_db_pool(pool).await?;
        Ok((
            (final_gain as f32).clamp(0.0, MAX_ROUTE_GAIN),
            final_muted != 0,
        ))
    }

    /// Replace all `audio_channels` rows inside a caller-owned SQLite transaction.
    pub async fn replace_all_routes_in_tx(
        tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        routes: &RouteMap,
        created_by: Option<i64>,
    ) -> Result<(), sqlx::Error> {
        sqlx::query("DELETE FROM audio_channels")
            .execute(&mut **tx)
            .await?;
        for (route_key, dests) in routes {
            if let Some((source_ip, stream_name)) = route_key.rsplit_once("::") {
                for dest in dests {
                    let clamped_gain = if dest.gain.is_finite() {
                        dest.gain.clamp(0.0, MAX_ROUTE_GAIN) as f64
                    } else {
                        1.0
                    };
                    sqlx::query(
                        "INSERT OR REPLACE INTO audio_channels \
                         (name, source_ip, stream_name, dest_ip, is_active, gain, muted, created_by, updated_at) \
                         VALUES (?, ?, ?, ?, ?, ?, ?, ?, datetime('now'))",
                    )
                    .bind(&dest.new_name)
                    .bind(source_ip)
                    .bind(stream_name)
                    .bind(&dest.dest_ip)
                    .bind(if dest.active { 1i64 } else { 0i64 })
                    .bind(clamped_gain)
                    .bind(if dest.muted { 1i64 } else { 0i64 })
                    .bind(created_by)
                    .execute(&mut **tx)
                    .await?;
                }
            }
        }
        Ok(())
    }

    /// Refresh in-memory routes from SQLite (or replace JSON-mode routes when DB-unbacked).
    pub async fn sync_after_external_tx(&self, fallback_routes: RouteMap) -> Result<(), sqlx::Error> {
        let _write_guard = self.db_write_lock.lock().await;
        if let Some(pool) = &self.db {
            self.reload_from_db_pool(pool).await?;
        } else {
            let mut guard = self.routes.write().expect("route lock poisoned");
            *guard = fallback_routes;
            save_config_nolock(&self.config_file, &guard);
            self.version.fetch_add(1, Ordering::Release);
        }
        Ok(())
    }

    /// Atomically replace all VBAN routes in SQLite and refresh the in-memory table.
    #[allow(dead_code)]
    pub async fn replace_all_routes_persisted(
        &self,
        routes: RouteMap,
        created_by: Option<i64>,
    ) -> Result<(), sqlx::Error> {
        let _write_guard = self.db_write_lock.lock().await;
        if let Some(pool) = &self.db {
            let mut tx = pool.begin().await?;
            Self::replace_all_routes_in_tx(&mut tx, &routes, created_by).await?;
            tx.commit().await?;
            self.reload_from_db_pool(pool).await?;
        } else {
            let mut guard = self.routes.write().expect("route lock poisoned");
            *guard = routes;
            save_config_nolock(&self.config_file, &guard);
            self.version.fetch_add(1, Ordering::Release);
        }
        Ok(())
    }

    /// Monotonically increasing version counter bumped whenever the route table changes.
    pub fn routes_version(&self) -> u64 {
        self.version.load(Ordering::Acquire)
    }

    pub fn load_config(&self) {
        if self.db.is_some() {
            return;
        }
        let mut guard = self.routes.write().expect("route lock poisoned");
        if self.config_file.exists() {
            match fs::read_to_string(&self.config_file)
                .map_err(anyhow::Error::from)
                .and_then(|s| serde_json::from_str::<RouteMap>(&s).map_err(anyhow::Error::from))
            {
                Ok(parsed) => {
                    *guard = parsed;
                }
                Err(err) => {
                    error!("Failed to load VBAN config: {err}. Using default.");
                    *guard = HashMap::new();
                }
            }
        } else {
            *guard = HashMap::new();
            save_config_nolock(&self.config_file, &guard);
        }
        self.version.fetch_add(1, Ordering::Release);
    }

    pub fn get_routes(&self) -> RouteMap {
        self.routes.read().expect("route lock poisoned").clone()
    }

    pub fn toggle_route(
        &self,
        source_ip: &str,
        stream_name: &str,
        dest_ip: &str,
    ) -> Result<bool, RouteError> {
        let route_key = make_route_key(source_ip, stream_name);
        let mut guard = self.routes.write().expect("route lock poisoned");
        if let Some(destinations) = guard.get_mut(&route_key) {
            for dest in destinations.iter_mut() {
                if dest.dest_ip == dest_ip {
                    dest.active = !dest.active;
                    let new_state = dest.active;
                    save_config_nolock(&self.config_file, &guard);
                    self.version.fetch_add(1, Ordering::Release);
                    return Ok(new_state);
                }
            }
        }
        Err(RouteError::NotFound)
    }

    pub fn delete_route(
        &self,
        source_ip: &str,
        stream_name: &str,
        dest_ip: &str,
    ) -> Result<(), RouteError> {
        let route_key = make_route_key(source_ip, stream_name);
        let mut guard = self.routes.write().expect("route lock poisoned");
        if let Some(destinations) = guard.get_mut(&route_key) {
            let orig_len = destinations.len();
            destinations.retain(|d| d.dest_ip != dest_ip);
            if destinations.len() < orig_len {
                if destinations.is_empty() {
                    guard.remove(&route_key);
                }
                save_config_nolock(&self.config_file, &guard);
                self.version.fetch_add(1, Ordering::Release);
                return Ok(());
            }
        }
        Err(RouteError::NotFound)
    }

    pub fn add_route(
        &self,
        source_ip: &str,
        stream_name: &str,
        dest_ip: &str,
        new_name: &str,
    ) -> Result<(), RouteError> {
        let route_key = make_route_key(source_ip, stream_name);
        let mut guard = self.routes.write().expect("route lock poisoned");
        let list = guard.entry(route_key).or_default();
        if list.iter().any(|d| d.dest_ip == dest_ip) {
            return Err(RouteError::DuplicateDestination);
        }
        list.push(RouteDestination {
            dest_ip: dest_ip.to_string(),
            new_name: new_name.to_string(),
            active: true,
            gain: 1.0,
            muted: false,
        });
        save_config_nolock(&self.config_file, &guard);
        self.version.fetch_add(1, Ordering::Release);
        Ok(())
    }

    pub fn set_route_gain(
        &self,
        source_ip: &str,
        stream_name: &str,
        dest_ip: &str,
        gain: Option<f32>,
        muted: Option<bool>,
    ) -> Result<(f32, bool), RouteError> {
        let route_key = make_route_key(source_ip, stream_name);
        let mut guard = self.routes.write().expect("route lock poisoned");
        if let Some(destinations) = guard.get_mut(&route_key) {
            for dest in destinations.iter_mut() {
                if dest.dest_ip == dest_ip {
                    if let Some(g) = gain {
                        if g.is_finite() {
                            dest.gain = g.clamp(0.0, MAX_ROUTE_GAIN);
                        }
                    }
                    if let Some(m) = muted {
                        dest.muted = m;
                    }
                    let result = (dest.gain, dest.muted);
                    save_config_nolock(&self.config_file, &guard);
                    self.version.fetch_add(1, Ordering::Release);
                    return Ok(result);
                }
            }
        }
        Err(RouteError::NotFound)
    }

    /// Snapshot live telemetry for all observed source streams (keyed by `source_ip::stream_name`).
    pub fn get_route_stats(&self) -> HashMap<String, StreamStatsSnapshot> {
        let now = Instant::now();
        let guard = self.telemetry.read().expect("telemetry lock poisoned");
        guard
            .iter()
            .map(|(key, entry)| {
                let age = now.saturating_duration_since(entry.last_seen);
                let online = age <= ROUTE_ONLINE_WINDOW;
                let pps = if online {
                    let win_secs = now
                        .saturating_duration_since(entry.window_start)
                        .as_secs_f64();
                    if entry.packets_per_sec > 0.0 {
                        entry.packets_per_sec
                    } else if win_secs > 0.05 {
                        entry.window_packets as f64 / win_secs
                    } else {
                        entry.window_packets as f64
                    }
                } else {
                    0.0
                };
                (
                    key.clone(),
                    StreamStatsSnapshot {
                        online,
                        packets_total: entry.packets_total,
                        bytes_total: entry.bytes_total,
                        packets_per_sec: (pps * 10.0).round() / 10.0,
                        sample_rate: entry.sample_rate,
                        channels: entry.channels,
                        rms_db: if online { entry.rms_db } else { -120.0 },
                        last_seen_secs_ago: (age.as_secs_f64() * 10.0).round() / 10.0,
                    },
                )
            })
            .collect()
    }

    /// Return recently received VBAN audio streams that do not yet have a configured route.
    pub fn get_discovered_streams(&self) -> Vec<DiscoveredStream> {
        let now = Instant::now();
        let configured_keys: std::collections::HashSet<String> = self
            .routes
            .read()
            .expect("route lock poisoned")
            .keys()
            .cloned()
            .collect();
        let guard = self.telemetry.read().expect("telemetry lock poisoned");

        let mut list: Vec<DiscoveredStream> = guard
            .iter()
            .filter(|(key, entry)| {
                !configured_keys.contains(*key)
                    && now.saturating_duration_since(entry.last_seen) <= DISCOVERY_STALE_WINDOW
            })
            .map(|(_, entry)| {
                let age = now.saturating_duration_since(entry.last_seen);
                let online = age <= ROUTE_ONLINE_WINDOW;
                let pps = if online {
                    if entry.packets_per_sec > 0.0 {
                        entry.packets_per_sec
                    } else {
                        entry.window_packets as f64
                    }
                } else {
                    0.0
                };
                DiscoveredStream {
                    source_ip: entry.source_ip.clone(),
                    stream_name: entry.stream_name.clone(),
                    sample_rate: entry.sample_rate,
                    channels: entry.channels,
                    packets_per_sec: (pps * 10.0).round() / 10.0,
                    rms_db: if online { entry.rms_db } else { -120.0 },
                    last_seen_secs_ago: (age.as_secs_f64() * 10.0).round() / 10.0,
                }
            })
            .collect();

        list.sort_by(|a, b| {
            a.source_ip
                .cmp(&b.source_ip)
                .then_with(|| a.stream_name.cmp(&b.stream_name))
        });
        list
    }

    /// Record live telemetry for an observed or locally emitted VBAN audio stream
    /// (keyed by `source_ip::stream_name`).
    pub fn record_audio_telemetry(&self, source_ip: IpAddr, stream_name: &str, raw_packet: &[u8]) {
        if raw_packet.len() < VBAN_HEADER_LEN {
            return;
        }
        if (raw_packet[4] & VBAN_PROTOCOL_MASK) != VBAN_PROTOCOL_AUDIO {
            return;
        }

        let sr_idx = (raw_packet[4] & VBAN_SR_MASK) as usize;
        let sample_rate = VBAN_SR_LIST.get(sr_idx).copied().unwrap_or(0);
        let channels = raw_packet[6].saturating_add(1);
        let is_s16le = (raw_packet[7] & VBAN_DATATYPE_MASK) == VBAN_DATATYPE_INT16;
        let rms_db = if is_s16le && raw_packet.len() > VBAN_HEADER_LEN {
            compute_pcm_rms_db(&raw_packet[VBAN_HEADER_LEN..])
        } else {
            -120.0
        };

        let src_str = source_ip.to_string();
        let route_key = make_route_key(&src_str, stream_name);
        let now = Instant::now();
        let mut guard = self.telemetry.write().expect("telemetry lock poisoned");

        if !guard.contains_key(&route_key) && guard.len() >= MAX_TRACKED_STREAMS {
            guard.retain(|_, v| now.saturating_duration_since(v.last_seen) <= DISCOVERY_STALE_WINDOW);
            if guard.len() >= MAX_TRACKED_STREAMS {
                return;
            }
        }

        let entry = guard.entry(route_key).or_insert_with(|| StreamTelemetry {
            source_ip: src_str,
            stream_name: stream_name.to_string(),
            packets_total: 0,
            bytes_total: 0,
            window_start: now,
            window_packets: 0,
            packets_per_sec: 0.0,
            sample_rate,
            channels,
            rms_db,
            last_seen: now,
        });

        entry.packets_total = entry.packets_total.saturating_add(1);
        entry.bytes_total = entry.bytes_total.saturating_add(raw_packet.len() as u64);
        entry.sample_rate = sample_rate;
        entry.channels = channels;
        entry.rms_db = entry.rms_db * 0.6 + rms_db * 0.4;
        entry.last_seen = now;

        let win_elapsed = now.saturating_duration_since(entry.window_start);
        if win_elapsed >= Duration::from_secs(1) {
            entry.packets_per_sec = entry.window_packets as f64 / win_elapsed.as_secs_f64();
            entry.window_start = now;
            entry.window_packets = 1;
        } else {
            entry.window_packets += 1;
        }
    }

    /// Blocking UDP forwarding loop. Intended to run on a dedicated OS/blocking thread.
    pub fn run_router_loop(&self, udp_ip: &str, listen_port: u16, dest_port: u16) {
        if self.db.is_none() {
            self.load_config();
        }

        let bind_ip: IpAddr = udp_ip.parse().unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
        let sock = match bind_vban_udp_socket(udp_ip, listen_port) {
            Ok(s) => s,
            Err(err) => {
                if err.kind() == ErrorKind::AddrInUse {
                    error!(
                        "Failed to bind VBAN socket on port {listen_port}: Address already in use ({err}). \
                         Another application (e.g. Voicemeeter or another instance) is already using UDP port {listen_port}."
                    );
                } else {
                    error!("Failed to bind VBAN socket on port {listen_port}: {err}");
                }
                return;
            }
        };

        info!(
            "🎧 VBAN Audio Engine listening on {bind_ip}:{listen_port} → forwarding to UDP port {dest_port}..."
        );

        let mut buf = [0u8; 2048];
        let mut local_ip_cache: HashMap<IpAddr, bool> = HashMap::new();
        loop {
            let Ok((len, src_addr)) = sock.recv_from(&mut buf) else {
                continue;
            };

            self.forward_datagram(
                &sock,
                &buf[..len],
                src_addr,
                bind_ip,
                listen_port,
                dest_port,
                &mut local_ip_cache,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn forward_datagram(
        &self,
        sock: &UdpSocket,
        raw_packet: &[u8],
        src_addr: SocketAddr,
        bind_ip: IpAddr,
        listen_port: u16,
        dest_port: u16,
        local_ip_cache: &mut HashMap<IpAddr, bool>,
    ) {
        let source_ip = src_addr.ip();
        // Prevent routing loops from our own socket across loopback and any local LAN/VPN interface
        if src_addr.port() == listen_port && is_local_ip_cached(source_ip, local_ip_cache) {
            return;
        }

        if raw_packet.len() < VBAN_HEADER_LEN || &raw_packet[..4] != VBAN_MAGIC {
            return;
        }

        // Answer VBAN Service PING0 discovery requests directly without routing them as audio
        if is_vban_ping_request(raw_packet) {
            let req_frame = u32::from_le_bytes([
                raw_packet[24],
                raw_packet[25],
                raw_packet[26],
                raw_packet[27],
            ]);
            let reply = build_vban_ping_reply(req_frame, "KlangDeck");
            let _ = sock.send_to(&reply, src_addr);
            return;
        }

        let original_name = extract_stream_name(&raw_packet[8..24]);
        self.record_audio_telemetry(source_ip, &original_name, raw_packet);
        let route_key = make_route_key(&source_ip.to_string(), &original_name);

        let destinations = {
            let guard = self.routes.read().expect("route lock poisoned");
            guard.get(&route_key).cloned()
        };

        if let Some(dests) = destinations {
            let is_audio_s16le = (raw_packet[4] & VBAN_PROTOCOL_MASK) == VBAN_PROTOCOL_AUDIO
                && (raw_packet[7] & VBAN_DATATYPE_MASK) == VBAN_DATATYPE_INT16
                && raw_packet.len() > VBAN_HEADER_LEN;
            let mut packet = raw_packet.to_vec();
            let mut payload_modified = false;
            for dest in dests {
                if !dest.active || dest.muted {
                    continue;
                }
                let Ok(dest_ip) = dest.dest_ip.parse::<IpAddr>() else {
                    continue;
                };
                if would_hit_own_socket(bind_ip, listen_port, dest_ip, dest_port, local_ip_cache) {
                    continue;
                }
                if payload_modified {
                    packet[VBAN_HEADER_LEN..].copy_from_slice(&raw_packet[VBAN_HEADER_LEN..]);
                    payload_modified = false;
                }
                if is_audio_s16le && (dest.gain - 1.0).abs() > f32::EPSILON {
                    apply_linear_gain_s16le(&mut packet[VBAN_HEADER_LEN..], dest.gain);
                    payload_modified = true;
                }
                rewrite_stream_name(&mut packet, &dest.new_name);
                let _ = sock.send_to(&packet, SocketAddr::new(dest_ip, dest_port));
            }
        }
    }
}

/// Check whether `ip` belongs to a local interface on this host, caching probe results.
fn is_local_ip_cached(ip: IpAddr, cache: &mut HashMap<IpAddr, bool>) -> bool {
    if ip.is_loopback() {
        return true;
    }
    *cache
        .entry(ip)
        .or_insert_with(|| UdpSocket::bind(SocketAddr::new(ip, 0)).is_ok())
}

/// Return true if sending to `(dest_ip, dest_port)` would loop back into our own listening socket.
fn would_hit_own_socket(
    bind_ip: IpAddr,
    listen_port: u16,
    dest_ip: IpAddr,
    dest_port: u16,
    local_ip_cache: &mut HashMap<IpAddr, bool>,
) -> bool {
    if dest_port != listen_port {
        return false;
    }
    if bind_ip.is_unspecified() {
        is_local_ip_cached(dest_ip, local_ip_cache)
    } else {
        dest_ip == bind_ip
    }
}

pub fn make_route_key(source_ip: &str, stream_name: &str) -> String {
    format!("{source_ip}::{stream_name}")
}

/// Extract the ASCII stream name from VBAN header bytes `[8..24]`.
pub fn extract_stream_name(raw_name: &[u8]) -> String {
    let lossy = String::from_utf8_lossy(raw_name);
    lossy.trim_matches(|c| c == '\0' || c == ' ').to_string()
}

/// Encode a stream name into the 16-byte zero-padded VBAN header field.
pub fn encode_stream_name(name: &str) -> [u8; 16] {
    let mut out = [0u8; 16];
    let ascii_bytes: Vec<u8> = name
        .bytes()
        .filter(|b| b.is_ascii())
        .take(16)
        .collect();
    let copy_len = ascii_bytes.len().min(16);
    out[..copy_len].copy_from_slice(&ascii_bytes[..copy_len]);
    out
}

/// Overwrite bytes `[8..24]` of a VBAN packet with `new_name`.
pub fn rewrite_stream_name(packet: &mut [u8], new_name: &str) {
    if packet.len() >= VBAN_HEADER_LEN {
        packet[8..24].copy_from_slice(&encode_stream_name(new_name));
    }
}

/// Build a 28-byte VBAN audio header (`<4sBBBB16sI` little-endian layout).
pub fn build_vban_header(
    sr_byte: u8,
    num_samples_minus_one: u8,
    channels_minus_one: u8,
    data_format: u8,
    stream_name: &str,
    frame_counter: u32,
) -> [u8; VBAN_HEADER_LEN] {
    let mut header = [0u8; VBAN_HEADER_LEN];
    header[0..4].copy_from_slice(VBAN_MAGIC);
    header[4] = sr_byte;
    header[5] = num_samples_minus_one;
    header[6] = channels_minus_one;
    header[7] = data_format;
    header[8..24].copy_from_slice(&encode_stream_name(stream_name));
    header[24..28].copy_from_slice(&frame_counter.to_le_bytes());
    header
}

/// Build a complete VBAN-Text (UTF-8) UDP packet (`VBAN_PROTOCOL_TXT`, `VBAN_TXT_UTF8`).
///
/// Payload is safely truncated on a UTF-8 character boundary to at most `VBAN_MAX_TEXT_PAYLOAD` bytes.
pub fn build_vban_text_packet(stream_name: &str, text: &str, frame_counter: u32) -> Vec<u8> {
    let mut end = text.len().min(VBAN_MAX_TEXT_PAYLOAD);
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let payload = &text.as_bytes()[..end];

    let header = build_vban_header(
        VBAN_PROTOCOL_TXT,
        0,
        0,
        VBAN_TXT_UTF8,
        stream_name,
        frame_counter,
    );
    let mut packet = Vec::with_capacity(VBAN_HEADER_LEN + payload.len());
    packet.extend_from_slice(&header);
    packet.extend_from_slice(payload);
    packet
}

/// Return `true` when `raw_packet` is a VBAN Service Identification PING0 request (not a reply).
pub fn is_vban_ping_request(raw_packet: &[u8]) -> bool {
    raw_packet.len() >= VBAN_HEADER_LEN
        && &raw_packet[..4] == VBAN_MAGIC
        && (raw_packet[4] & VBAN_PROTOCOL_MASK) == VBAN_PROTOCOL_SERVICE
        && raw_packet[5] == VBAN_SERVICE_IDENTIFICATION
        && (raw_packet[6] & VBAN_SERVICE_FNCT_REPLY) == 0
        && (raw_packet[6] & 0x7F) == VBAN_SERVICE_FNCT_PING0
}

fn write_ascii_field(dst: &mut [u8], value: &str) {
    let bytes: Vec<u8> = value
        .bytes()
        .filter(|b| b.is_ascii() && *b != 0)
        .take(dst.len().saturating_sub(1))
        .collect();
    dst[..bytes.len()].copy_from_slice(&bytes);
}

/// Build a spec-compliant VBAN Service PING0 reply packet identifying this KlangDeck node.
pub fn build_vban_ping_reply(frame_counter: u32, device_name: &str) -> Vec<u8> {
    let header = build_vban_header(
        VBAN_PROTOCOL_SERVICE,
        VBAN_SERVICE_IDENTIFICATION,
        VBAN_SERVICE_FNCT_REPLY | VBAN_SERVICE_FNCT_PING0,
        0,
        "VBAN Service",
        frame_counter,
    );

    let mut payload = [0u8; VBAN_PING0_PAYLOAD_LEN];
    // bitType: Receptor (1) | Transmitter (2) = 3
    payload[0..4].copy_from_slice(&3u32.to_le_bytes());
    // bitfeature: Audio (1) | Text (8) = 9
    payload[4..8].copy_from_slice(&9u32.to_le_bytes());
    // PreferedRate = 48000, MinRate = 6000, MaxRate = 192000
    payload[12..16].copy_from_slice(&48_000u32.to_le_bytes());
    payload[16..20].copy_from_slice(&6_000u32.to_le_bytes());
    payload[20..24].copy_from_slice(&192_000u32.to_le_bytes());
    // Accent color RGB (#1DB954)
    payload[24..28].copy_from_slice(&0x001D_B954u32.to_le_bytes());
    // Version bytes (0.1.0.0)
    payload[28..32].copy_from_slice(&[0, 1, 0, 0]);
    write_ascii_field(&mut payload[88..96], "en");
    write_ascii_field(&mut payload[164..228], device_name);
    write_ascii_field(&mut payload[228..292], "KlangDeck");
    write_ascii_field(&mut payload[292..356], "KlangDeck VBAN Bridge");
    write_ascii_field(
        &mut payload[548..676],
        "KlangDeck Music Request & VBAN Router",
    );

    let mut packet = Vec::with_capacity(VBAN_HEADER_LEN + VBAN_PING0_PAYLOAD_LEN);
    packet.extend_from_slice(&header);
    packet.extend_from_slice(&payload);
    packet
}

fn save_config_nolock(path: &Path, routes: &RouteMap) {
    let json = match serde_json::to_string_pretty(routes) {
        Ok(j) => j,
        Err(err) => {
            error!("Failed to serialize VBAN config: {err}");
            return;
        }
    };

    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if let Err(err) = fs::create_dir_all(parent) {
        error!("Failed to create VBAN config directory: {err}");
        return;
    }

    // Write to a sibling temp file and atomically rename into place.
    let write_result = (|| -> std::io::Result<()> {
        use std::io::Write;
        let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
        tmp.write_all(json.as_bytes())?;
        tmp.flush()?;
        tmp.persist(path).map_err(|e| e.error)?;
        Ok(())
    })();

    if let Err(err) = write_result {
        error!("Failed to atomically save VBAN config: {err}");
    }
}

fn bind_vban_udp_socket(udp_ip: &str, udp_port: u16) -> std::io::Result<UdpSocket> {
    let ip: IpAddr = udp_ip.parse().unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
    let addr = SocketAddr::new(ip, udp_port);
    let domain = if addr.is_ipv4() {
        Domain::IPV4
    } else {
        Domain::IPV6
    };
    let socket = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))?;
    let _ = socket.set_recv_buffer_size(SOCKET_BUF_BYTES);
    let _ = socket.set_send_buffer_size(SOCKET_BUF_BYTES);
    socket.bind(&addr.into())?;
    Ok(socket.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn route_crud_persists_to_json() {
        let dir = tempdir().unwrap();
        let cfg_path = dir.path().join("vban_config.json");
        let engine = VbanEngine::new(&cfg_path);

        assert!(engine.get_routes().is_empty());

        engine
            .add_route("127.0.0.1", "CableAS3", "192.168.1.50", "VRLeft")
            .unwrap();
        assert!(matches!(
            engine.add_route("127.0.0.1", "CableAS3", "192.168.1.50", "VRLeft"),
            Err(RouteError::DuplicateDestination)
        ));

        let active = engine
            .toggle_route("127.0.0.1", "CableAS3", "192.168.1.50")
            .unwrap();
        assert!(!active);

        // Reload from disk to verify persistence
        let reloaded = VbanEngine::new(&cfg_path);
        let routes = reloaded.get_routes();
        let list = routes.get("127.0.0.1::CableAS3").unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].new_name, "VRLeft");
        assert!(!list[0].active);

        reloaded
            .delete_route("127.0.0.1", "CableAS3", "192.168.1.50")
            .unwrap();
        assert!(reloaded.get_routes().is_empty());

        // Atomic writes must leave only vban_config.json with no leftover temp files
        let entries: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["vban_config.json"]);
    }

    #[test]
    fn vban_header_and_rewrite_match_protocol_layout() {
        let mut header = build_vban_header(3, 255, 1, 1, "CableAS1", 42);
        assert_eq!(&header[0..4], b"VBAN");
        assert_eq!(header[4], 3);
        assert_eq!(header[5], 255);
        assert_eq!(header[6], 1);
        assert_eq!(header[7], 1);
        assert_eq!(extract_stream_name(&header[8..24]), "CableAS1");
        assert_eq!(u32::from_le_bytes(header[24..28].try_into().unwrap()), 42);

        rewrite_stream_name(&mut header, "DJLive");
        assert_eq!(extract_stream_name(&header[8..24]), "DJLive");
    }

    #[test]
    fn maps_standard_sample_rates_to_vban_spec_indices() {
        assert_eq!(sample_rate_to_vban_sr(48000), Some(3));
        assert_eq!(sample_rate_to_vban_sr(44100), Some(16));
        assert_eq!(sample_rate_to_vban_sr(96000), Some(4));
        assert_eq!(sample_rate_to_vban_sr(8000), Some(7));
        assert_eq!(sample_rate_to_vban_sr(11025), Some(14));
        assert_eq!(sample_rate_to_vban_sr(705600), Some(20));
        assert_eq!(sample_rate_to_vban_sr(12345), None);
    }

    #[test]
    fn forwards_to_dest_port_and_blocks_self_loops() {
        let dir = tempdir().unwrap();
        let engine = VbanEngine::new(dir.path().join("vban_config.json"));
        engine
            .add_route("127.0.0.1", "InStream", "127.0.0.1", "OutStream")
            .unwrap();

        let router_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let listen_port = router_sock.local_addr().unwrap().port();
        let dest_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        dest_sock
            .set_read_timeout(Some(std::time::Duration::from_millis(500)))
            .unwrap();
        let dest_port = dest_sock.local_addr().unwrap().port();
        assert_ne!(listen_port, dest_port);

        let mut pkt = build_vban_header(3, 255, 1, 1, "InStream", 7).to_vec();
        pkt.extend_from_slice(&[0u8; 16]);

        let mut cache = HashMap::new();
        // Separate dest_port forwards and rewrites stream name to dest_port (B3)
        let external_src = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), listen_port.wrapping_add(1));
        engine.forward_datagram(
            &router_sock,
            &pkt,
            external_src,
            IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            listen_port,
            dest_port,
            &mut cache,
        );

        let mut recv_buf = [0u8; 128];
        let (n, _) = dest_sock.recv_from(&mut recv_buf).unwrap();
        assert_eq!(n, pkt.len());
        assert_eq!(extract_stream_name(&recv_buf[8..24]), "OutStream");

        // Self-loop guard blocks same-port local destinations across wildcard binds (B7)
        assert!(would_hit_own_socket(
            IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            6980,
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            6980,
            &mut cache,
        ));
        assert!(!would_hit_own_socket(
            IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            6981,
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            6980,
            &mut cache,
        ));
        assert!(!would_hit_own_socket(
            IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            6980,
            IpAddr::V4(Ipv4Addr::new(203, 0, 113, 10)),
            6980,
            &mut cache,
        ));
    }

    #[test]
    fn tracks_route_stats_discovers_unrouted_streams_and_applies_gain_and_mute() {
        let dir = tempdir().unwrap();
        let cfg_path = dir.path().join("vban_config.json");
        // Verify legacy JSON without `gain`/`muted` fields loads with defaults (1.0 / false)
        fs::write(
            &cfg_path,
            r#"{"127.0.0.1::MusicIn":[{"dest_ip":"127.0.0.1","new_name":"OutA","active":true}]}"#,
        )
        .unwrap();

        let engine = VbanEngine::new(&cfg_path);
        let routes = engine.get_routes();
        let dest = &routes["127.0.0.1::MusicIn"][0];
        assert_eq!(dest.gain, 1.0);
        assert!(!dest.muted);

        // Set gain = 0.5x on MusicIn -> OutA
        let (gain, muted) = engine
            .set_route_gain("127.0.0.1", "MusicIn", "127.0.0.1", Some(0.5), Some(false))
            .unwrap();
        assert_eq!(gain, 0.5);
        assert!(!muted);

        let router_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let listen_port = router_sock.local_addr().unwrap().port();
        let dest_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        dest_sock
            .set_read_timeout(Some(Duration::from_millis(300)))
            .unwrap();
        let dest_port = dest_sock.local_addr().unwrap().port();

        // Build stereo s16le audio packet with constant sample 10000
        let mut pkt = build_vban_header(3, 3, 1, 1, "MusicIn", 1).to_vec();
        for _ in 0..8 {
            pkt.extend_from_slice(&10_000i16.to_le_bytes());
        }

        let mut cache = HashMap::new();
        let src = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), listen_port.wrapping_add(1));
        engine.forward_datagram(
            &router_sock,
            &pkt,
            src,
            IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            listen_port,
            dest_port,
            &mut cache,
        );

        let mut recv_buf = [0u8; 128];
        let (n, _) = dest_sock.recv_from(&mut recv_buf).unwrap();
        assert_eq!(n, pkt.len());
        let sample = i16::from_le_bytes([recv_buf[VBAN_HEADER_LEN], recv_buf[VBAN_HEADER_LEN + 1]]);
        assert_eq!(sample, 5_000, "expected 0.5x gain scaling from 10000 to 5000");

        // Route stats reflect online status, 48 kHz, 2 ch, and non-silent RMS
        let stats = engine.get_route_stats();
        let s = stats.get("127.0.0.1::MusicIn").expect("stats recorded");
        assert!(s.online);
        assert_eq!(s.packets_total, 1);
        assert_eq!(s.sample_rate, 48_000);
        assert_eq!(s.channels, 2);
        assert!(s.rms_db > -20.0);

        // Muting suppresses forwarding completely
        engine
            .set_route_gain("127.0.0.1", "MusicIn", "127.0.0.1", None, Some(true))
            .unwrap();
        engine.forward_datagram(
            &router_sock,
            &pkt,
            src,
            IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            listen_port,
            dest_port,
            &mut cache,
        );
        assert!(dest_sock.recv_from(&mut recv_buf).is_err());

        // An unrouted VBAN audio stream appears in get_discovered_streams()
        let mut unrouted = build_vban_header(16, 3, 1, 1, "GuestMic", 1).to_vec();
        unrouted.extend_from_slice(&[0u8; 16]);
        engine.forward_datagram(
            &router_sock,
            &unrouted,
            src,
            IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            listen_port,
            dest_port,
            &mut cache,
        );
        let discovered = engine.get_discovered_streams();
        assert_eq!(discovered.len(), 1);
        assert_eq!(discovered[0].stream_name, "GuestMic");
        assert_eq!(discovered[0].sample_rate, 44_100);
    }

    #[test]
    fn builds_vban_text_packets_and_replies_to_service_ping_without_looping() {
        // 1. VBAN-Text UTF-8 wire format
        let txt_pkt = build_vban_text_packet("NowPlaying", "NowPlaying=\"Artist - Café\"", 99);
        assert_eq!(&txt_pkt[0..4], b"VBAN");
        assert_eq!(txt_pkt[4], VBAN_PROTOCOL_TXT);
        assert_eq!(txt_pkt[7], VBAN_TXT_UTF8);
        assert_eq!(extract_stream_name(&txt_pkt[8..24]), "NowPlaying");
        assert_eq!(u32::from_le_bytes(txt_pkt[24..28].try_into().unwrap()), 99);
        assert_eq!(
            std::str::from_utf8(&txt_pkt[VBAN_HEADER_LEN..]).unwrap(),
            "NowPlaying=\"Artist - Café\""
        );

        // 2. VBAN Service PING0 detection and round-trip reply
        let ping_req = build_vban_header(
            VBAN_PROTOCOL_SERVICE,
            VBAN_SERVICE_IDENTIFICATION,
            VBAN_SERVICE_FNCT_PING0,
            0,
            "VBAN Service",
            1234,
        );
        assert!(is_vban_ping_request(&ping_req));

        let ping_reply = build_vban_ping_reply(1234, "KlangDeck");
        // Replies MUST NOT match is_vban_ping_request (prevents reply storms)
        assert!(!is_vban_ping_request(&ping_reply));
        assert_eq!(ping_reply.len(), VBAN_HEADER_LEN + VBAN_PING0_PAYLOAD_LEN);
        assert_eq!(ping_reply[4], VBAN_PROTOCOL_SERVICE);
        assert_eq!(
            ping_reply[6],
            VBAN_SERVICE_FNCT_REPLY | VBAN_SERVICE_FNCT_PING0
        );
        assert_eq!(
            u32::from_le_bytes(ping_reply[24..28].try_into().unwrap()),
            1234
        );

        // 3. Router answers PING0 directly back to sender socket
        let dir = tempdir().unwrap();
        let engine = VbanEngine::new(dir.path().join("vban_config.json"));
        let router_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let listen_port = router_sock.local_addr().unwrap().port();
        let client_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        client_sock
            .set_read_timeout(Some(Duration::from_millis(300)))
            .unwrap();
        let client_addr = client_sock.local_addr().unwrap();

        let mut cache = HashMap::new();
        engine.forward_datagram(
            &router_sock,
            &ping_req,
            client_addr,
            IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            listen_port,
            6980,
            &mut cache,
        );

        let mut recv_buf = [0u8; 1024];
        let (n, _) = client_sock.recv_from(&mut recv_buf).unwrap();
        assert_eq!(n, VBAN_HEADER_LEN + VBAN_PING0_PAYLOAD_LEN);
        assert_eq!(
            u32::from_le_bytes(recv_buf[24..28].try_into().unwrap()),
            1234
        );
        assert!(recv_buf[VBAN_HEADER_LEN + 164..VBAN_HEADER_LEN + 173] == *b"KlangDeck");
        // Ping packets are never logged as audio streams
        assert!(engine.get_discovered_streams().is_empty());
    }

    #[tokio::test]
    async fn sqlite_route_persistence_and_one_time_json_migration() {
        use crate::database::db::connect_in_memory;
        use crate::database::models::init_db;

        let dir = tempdir().unwrap();
        let legacy_json = dir.path().join("vban_config.json");
        fs::write(
            &legacy_json,
            r#"{"127.0.0.1::CableAS3":[{"dest_ip":"192.168.1.20","new_name":"MainOut","active":true,"gain":0.75,"muted":false}]}"#,
        )
        .unwrap();

        let pool = connect_in_memory().await.unwrap();
        init_db(&pool).await.unwrap();

        let engine = VbanEngine::with_db(pool.clone(), Some(legacy_json.clone()));
        engine.init_from_db().await.unwrap();

        // Legacy JSON route was imported into SQLite and loaded in memory
        let routes = engine.get_routes();
        let dests = routes.get("127.0.0.1::CableAS3").expect("imported route");
        assert_eq!(dests.len(), 1);
        assert_eq!(dests[0].new_name, "MainOut");
        assert!((dests[0].gain - 0.75).abs() < 0.001);

        // Mutations persist in SQLite across fresh engine reloads
        engine
            .add_route_persisted("127.0.0.1", "CableBS3", "192.168.1.30", "SubOut", None)
            .await
            .unwrap();
        assert!(matches!(
            engine
                .add_route_persisted("127.0.0.1", "CableBS3", "192.168.1.30", "SubOut", None)
                .await,
            Err(RouteError::DuplicateDestination)
        ));
        let active = engine
            .toggle_route_persisted("127.0.0.1", "CableBS3", "192.168.1.30")
            .await
            .unwrap();
        assert!(!active);
        let (gain, muted) = engine
            .set_route_gain_persisted(
                "127.0.0.1",
                "CableBS3",
                "192.168.1.30",
                Some(1.5),
                Some(true),
            )
            .await
            .unwrap();
        assert_eq!(gain, 1.5);
        assert!(muted);

        let reloaded = VbanEngine::with_db(pool.clone(), Some(legacy_json.clone()));
        reloaded.init_from_db().await.unwrap();
        let reloaded_routes = reloaded.get_routes();
        let sub = &reloaded_routes["127.0.0.1::CableBS3"][0];
        assert!(!sub.active);
        assert_eq!(sub.gain, 1.5);
        assert!(sub.muted);

        // Deleting all routes does NOT re-import legacy JSON on next startup
        reloaded
            .delete_route_persisted("127.0.0.1", "CableAS3", "192.168.1.20")
            .await
            .unwrap();
        reloaded
            .delete_route_persisted("127.0.0.1", "CableBS3", "192.168.1.30")
            .await
            .unwrap();

        let third = VbanEngine::with_db(pool.clone(), Some(legacy_json));
        third.init_from_db().await.unwrap();
        assert!(third.get_routes().is_empty());
    }
}
