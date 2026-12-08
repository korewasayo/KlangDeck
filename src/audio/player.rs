//! Audio player using `ffmpeg` for file and live-stream playback over VBAN UDP.
//!
//! Features:
//! - Monotonic clock-paced 48 kHz stereo `s16le` VBAN streaming (256 samples / 5.333 ms).
//! - Per-track EBU R128 loudness normalization with soft limiting.
//! - Real-time DJ voice auto-ducking & optional talk-over mixing via `AudioMixer`.
//! - Equal-power dual-deck crossfading (`0..=10 s`) and next-track pre-decoding for
//!   zero-gap transitions without resetting VBAN sequence counters.

use serde::Serialize;
use std::collections::{BTreeMap, HashSet};
use std::io::Read;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::path::Path;
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::broadcast;
use tracing::{error, info, warn};

use crate::audio::downloader::extract_media_url;
use crate::audio::loudness::{
    apply_linear_gain_s16le, loudness_gain_linear, DEFAULT_TARGET_LUFS, MAX_TARGET_LUFS,
    MIN_TARGET_LUFS,
};
use crate::audio::mixer::{
    blend_crossfade_s16le, compute_pcm_rms_db, AudioMixer, MixerConfig,
};
use crate::security::file_validator::extract_mp3_metadata;
use crate::vban_engine::{build_vban_header, build_vban_text_packet, VbanEngine};

pub const MAX_CROSSFADE_SECS: f32 = 10.0;
pub const MIN_SILENCE_THRESHOLD_DB: f32 = -70.0;
pub const MAX_SILENCE_THRESHOLD_DB: f32 = -30.0;
pub const MIN_SILENCE_TIMEOUT_SECS: u32 = 5;
pub const MAX_SILENCE_TIMEOUT_SECS: u32 = 120;
const SILENCE_STARTUP_GRACE_MS: f32 = 3000.0;
const PCM_FRAME_BYTES: usize = 1024;
const FRAME_DURATION_MS: f32 = (256.0 * 1000.0) / 48_000.0;
const FRAMES_PER_SECOND: f32 = 48_000.0 / 256.0;
const MAX_PACING_LAG: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SilenceDetectConfig {
    pub enabled: bool,
    pub threshold_db: f32,
    pub timeout_secs: u32,
}

impl Default for SilenceDetectConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            threshold_db: -55.0,
            timeout_secs: 15,
        }
    }
}

impl SilenceDetectConfig {
    pub fn clamped(mut self) -> Self {
        self.threshold_db = if self.threshold_db.is_finite() {
            self.threshold_db
                .clamp(MIN_SILENCE_THRESHOLD_DB, MAX_SILENCE_THRESHOLD_DB)
        } else {
            -55.0
        };
        self.timeout_secs = self
            .timeout_secs
            .clamp(MIN_SILENCE_TIMEOUT_SECS, MAX_SILENCE_TIMEOUT_SECS);
        self
    }
}

/// Tracks consecutive digital silence on pre-volume PCM frames so stalled streams
/// or silent/corrupt files trigger auto-failover without false-firing on mute or intros.
struct SilenceTracker {
    last_generation: Option<u64>,
    elapsed_ms: f32,
    silent_ms: f32,
    triggered_generation: Option<u64>,
}

impl SilenceTracker {
    fn new() -> Self {
        Self {
            last_generation: None,
            elapsed_ms: 0.0,
            silent_ms: 0.0,
            triggered_generation: None,
        }
    }

    fn on_pause(&mut self) {
        self.silent_ms = 0.0;
    }

    fn feed(
        &mut self,
        generation: u64,
        pcm_s16le: &[u8],
        frame_ms: f32,
        cfg: SilenceDetectConfig,
    ) -> Option<u32> {
        if self.last_generation != Some(generation) {
            self.last_generation = Some(generation);
            self.elapsed_ms = 0.0;
            self.silent_ms = 0.0;
            self.triggered_generation = None;
        }
        if !cfg.enabled {
            self.silent_ms = 0.0;
            return None;
        }
        if self.triggered_generation == Some(generation) {
            return None;
        }
        self.elapsed_ms += frame_ms;
        if self.elapsed_ms <= SILENCE_STARTUP_GRACE_MS {
            self.silent_ms = 0.0;
            return None;
        }

        let rms_db = compute_pcm_rms_db(pcm_s16le);
        if rms_db < cfg.threshold_db {
            self.silent_ms += frame_ms;
            if self.silent_ms >= (cfg.timeout_secs as f32) * 1000.0 {
                self.triggered_generation = Some(generation);
                return Some((self.silent_ms / 1000.0).round().max(1.0) as u32);
            }
        } else {
            self.silent_ms = 0.0;
        }
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaybackEvent {
    Finished {
        generation: u64,
    },
    AutoTransitioned {
        from_generation: u64,
        to_request_id: i64,
        new_generation: u64,
    },
    SilenceTimeout {
        generation: u64,
        silent_secs: u32,
    },
}

/// Exact cumulative duration for `packet_index` 256-sample packets at 48 kHz:
/// `packet_index * 256 / 48_000` s = `packet_index * 16_000_000 / 3` ns.
fn vban_packet_offset(packet_index: u64) -> Duration {
    let nanos: u128 = (packet_index as u128) * 16_000_000 / 3;
    Duration::from_nanos(nanos as u64)
}

fn secs_to_frames(secs: f32) -> u32 {
    if !secs.is_finite() || secs <= 0.0 {
        return 0;
    }
    (secs * FRAMES_PER_SECOND).round() as u32
}

/// Monotonic clock pacer emitting one 256-sample stereo 48 kHz VBAN packet every 5.333... ms.
///
/// Resets cleanly on pause/resume or excessive stall lag (> 100 ms) so receivers never suffer
/// jitter-buffer bursts from buffered `ffmpeg` pipe output or stalled live streams.
struct VbanPacer {
    origin: Option<Instant>,
    packets_sent: u64,
}

impl VbanPacer {
    fn new() -> Self {
        Self {
            origin: None,
            packets_sent: 0,
        }
    }

    fn reset(&mut self) {
        self.origin = None;
        self.packets_sent = 0;
    }

    fn next_wait(&mut self, now: Instant) -> Duration {
        let origin = *self.origin.get_or_insert(now);
        let target = origin + vban_packet_offset(self.packets_sent);

        if target > now {
            self.packets_sent += 1;
            target - now
        } else if now.saturating_duration_since(target) > MAX_PACING_LAG {
            // Re-anchor after a network stall so buffered audio plays at 1x instead of bursting.
            self.origin = Some(now);
            self.packets_sent = 1;
            Duration::ZERO
        } else {
            self.packets_sent += 1;
            Duration::ZERO
        }
    }
}

#[derive(Clone)]
struct ManagedChild(Arc<Mutex<Option<Child>>>);

impl ManagedChild {
    fn new(child: Child) -> Self {
        Self(Arc::new(Mutex::new(Some(child))))
    }

    fn kill_and_wait(&self) {
        if let Ok(mut guard) = self.0.lock() {
            if let Some(mut child) = guard.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }
}

struct AudioDeck {
    request_id: Option<i64>,
    file_path: String,
    loudness_lufs: Option<f64>,
    duration: f64,
    child: ManagedChild,
    stdout: ChildStdout,
}

impl Drop for AudioDeck {
    fn drop(&mut self) {
        self.child.kill_and_wait();
    }
}

struct PendingTransition {
    generation: u64,
    deck: AudioDeck,
    crossfade_secs: f32,
}

struct OutgoingFade {
    deck: AudioDeck,
    frames_done: u32,
    frames_total: u32,
}

#[derive(Debug, Clone, Serialize)]
pub struct PlayerStatus {
    pub is_playing: bool,
    pub is_paused: bool,
    pub is_live: bool,
    pub volume: f32,
    pub duration: f64,
    pub elapsed: f64,
    pub current_file: Option<String>,
    pub loudness_lufs: Option<f64>,
    pub loudness_gain: f32,
    pub loudness_normalize: bool,
    pub ducking_active: bool,
    pub duck_gain: f32,
    pub crossfade_secs: f32,
}

struct PlayerInner {
    generation: u64,
    next_emitter_id: u64,
    active_emitter_id: Option<u64>,
    is_playing: bool,
    is_paused: bool,
    is_live: bool,
    volume: f32,
    duration: f64,
    start_instant: Option<Instant>,
    seek_offset_secs: f64,
    pause_started: Option<Instant>,
    total_paused: Duration,
    current_file: Option<String>,
    current_loudness_lufs: Option<f64>,
    loudness_normalize: bool,
    loudness_target_lufs: f64,
    crossfade_secs: f32,
    silence_detect: SilenceDetectConfig,
    active_children: Vec<ManagedChild>,
    pending_transition: Option<PendingTransition>,
    preloaded: Option<AudioDeck>,
}

impl Default for PlayerInner {
    fn default() -> Self {
        Self {
            generation: 0,
            next_emitter_id: 0,
            active_emitter_id: None,
            is_playing: false,
            is_paused: false,
            is_live: false,
            volume: 0.8,
            duration: 0.0,
            start_instant: None,
            seek_offset_secs: 0.0,
            pause_started: None,
            total_paused: Duration::ZERO,
            current_file: None,
            current_loudness_lufs: None,
            loudness_normalize: true,
            loudness_target_lufs: DEFAULT_TARGET_LUFS,
            crossfade_secs: 2.0,
            silence_detect: SilenceDetectConfig::default(),
            active_children: Vec::new(),
            pending_transition: None,
            preloaded: None,
        }
    }
}

impl PlayerInner {
    fn elapsed_secs(&self) -> f64 {
        if !self.is_playing {
            return 0.0;
        }
        let Some(started) = self.start_instant else {
            return 0.0;
        };
        let mut paused = self.total_paused;
        if self.is_paused {
            if let Some(pause_start) = self.pause_started {
                paused += pause_start.elapsed();
            }
        }
        let active = started.elapsed().saturating_sub(paused);
        (active.as_secs_f64() + self.seek_offset_secs).max(0.0)
    }
}

#[derive(Debug, Clone, PartialEq)]
struct MusicDestination {
    dest_ip: IpAddr,
    stream_name: String,
    gain: f32,
    telemetry_route: Option<(IpAddr, String)>,
}

#[derive(Clone)]
pub struct AudioPlayer {
    inner: Arc<Mutex<PlayerInner>>,
    vban_engine: Arc<VbanEngine>,
    ffmpeg_path: String,
    ffprobe_path: String,
    ytdlp_path: String,
    udp_port: u16,
    downloader_proxies: Vec<String>,
    music_stream_name: Arc<RwLock<String>>,
    dj_stream_name: Arc<RwLock<String>>,
    output_version: Arc<AtomicU64>,
    music_dest_ips: Vec<IpAddr>,
    vban_text_enabled: bool,
    vban_text_stream_name: String,
    vban_text_counter: Arc<AtomicU32>,
    mixer: AudioMixer,
    events_tx: broadcast::Sender<PlaybackEvent>,
    pcm_tap_tx: broadcast::Sender<Vec<u8>>,
    soundboard_emitter_active: Arc<AtomicBool>,
}

impl AudioPlayer {
    pub fn new(
        vban_engine: Arc<VbanEngine>,
        ffmpeg_path: String,
        ffprobe_path: String,
        ytdlp_path: String,
        udp_port: u16,
        downloader_proxies: Vec<String>,
    ) -> Self {
        let (events_tx, _) = broadcast::channel(32);
        let (pcm_tap_tx, _) = broadcast::channel(128);
        Self {
            inner: Arc::new(Mutex::new(PlayerInner::default())),
            vban_engine,
            ffmpeg_path,
            ffprobe_path,
            ytdlp_path,
            udp_port,
            downloader_proxies,
            music_stream_name: Arc::new(RwLock::new("CableAS1".to_string())),
            dj_stream_name: Arc::new(RwLock::new("DJLive".to_string())),
            output_version: Arc::new(AtomicU64::new(1)),
            music_dest_ips: Vec::new(),
            vban_text_enabled: true,
            vban_text_stream_name: "NowPlaying".to_string(),
            vban_text_counter: Arc::new(AtomicU32::new(0)),
            mixer: AudioMixer::default(),
            events_tx,
            pcm_tap_tx,
            soundboard_emitter_active: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn is_music_actively_streaming(&self) -> bool {
        let guard = self.inner.lock().expect("player lock poisoned");
        guard.is_playing && !guard.is_paused
    }

    /// Subscribe to real-time post-mixer stereo 48 kHz `s16le` PCM frames (for Listen-Along streaming).
    pub fn subscribe_pcm_tap(&self) -> broadcast::Receiver<Vec<u8>> {
        self.pcm_tap_tx.subscribe()
    }

    /// Publish a post-mixer stereo 48 kHz `s16le` PCM frame to active Listen-Along subscribers.
    /// No-ops without allocation when no listener encoder is subscribed.
    pub fn publish_pcm_tap(&self, pcm: &[u8]) {
        if !pcm.is_empty() && self.pcm_tap_tx.receiver_count() > 0 {
            let _ = self.pcm_tap_tx.send(pcm.to_vec());
        }
    }

    /// Configure the dedicated music VBAN output stream name and optional explicit destination IPs.
    pub fn with_music_output(mut self, stream_name: String, dest_ips: Vec<String>) -> Self {
        self.set_music_stream_name(&stream_name);
        let mut parsed = Vec::new();
        let mut seen = HashSet::new();
        for raw in dest_ips {
            match raw.trim().parse::<IpAddr>() {
                Ok(ip) if !ip.is_unspecified() && !ip.is_multicast() => {
                    if seen.insert(ip) {
                        parsed.push(ip);
                    }
                }
                _ => {
                    warn!("Ignoring invalid MUSIC_DEST_IPS entry: '{raw}'");
                }
            }
        }
        self.music_dest_ips = parsed;
        self
    }

    /// Hot-update the outbound music VBAN stream name and invalidate active emitter route caches.
    pub fn set_music_stream_name(&self, stream_name: &str) {
        let trimmed: String = stream_name.trim().chars().take(16).collect();
        if trimmed.is_empty() {
            return;
        }
        let mut guard = self
            .music_stream_name
            .write()
            .expect("music_stream_name lock poisoned");
        if *guard != trimmed {
            *guard = trimmed;
            self.output_version.fetch_add(1, Ordering::Release);
        }
    }

    /// Return the current outbound music VBAN stream name.
    pub fn music_stream_name(&self) -> String {
        self.music_stream_name
            .read()
            .expect("music_stream_name lock poisoned")
            .clone()
    }

    /// Configure the DJ live mic VBAN stream name so local music fallback routes never collide with it.
    pub fn with_dj_stream_name(self, stream_name: String) -> Self {
        self.set_dj_stream_name(&stream_name);
        self
    }

    /// Hot-update the DJ live mic VBAN stream name and invalidate active emitter route caches.
    pub fn set_dj_stream_name(&self, stream_name: &str) {
        let trimmed: String = stream_name.trim().chars().take(16).collect();
        if trimmed.is_empty() {
            return;
        }
        let mut guard = self
            .dj_stream_name
            .write()
            .expect("dj_stream_name lock poisoned");
        if *guard != trimmed {
            *guard = trimmed;
            self.output_version.fetch_add(1, Ordering::Release);
        }
    }

    /// Return the configured DJ live mic VBAN stream name.
    pub fn dj_stream_name(&self) -> String {
        self.dj_stream_name
            .read()
            .expect("dj_stream_name lock poisoned")
            .clone()
    }

    /// Configure EBU R128 loudness normalization defaults on startup.
    pub fn with_loudness_normalization(self, enabled: bool, target_lufs: f64) -> Self {
        self.set_loudness_normalization(enabled, target_lufs);
        self
    }

    /// Configure the shared audio mixer and auto-ducker defaults on startup.
    pub fn with_mixer_config(self, config: MixerConfig) -> Self {
        self.mixer.set_config(config);
        self
    }

    /// Configure default track crossfade duration in seconds (`0.0..=10.0`).
    pub fn with_crossfade_secs(self, secs: f32) -> Self {
        self.set_crossfade_secs(secs);
        self
    }

    /// Configure silence watchdog defaults on startup.
    pub fn with_silence_detection(self, cfg: SilenceDetectConfig) -> Self {
        self.set_silence_detection(cfg);
        self
    }

    pub fn set_silence_detection(&self, cfg: SilenceDetectConfig) {
        let mut guard = self.inner.lock().expect("player lock poisoned");
        guard.silence_detect = cfg.clamped();
    }

    pub fn silence_detection_config(&self) -> SilenceDetectConfig {
        self.inner
            .lock()
            .expect("player lock poisoned")
            .silence_detect
    }

    /// Configure VBAN-Text "Now Playing" metadata emission.
    pub fn with_vban_text(mut self, enabled: bool, stream_name: String) -> Self {
        self.vban_text_enabled = enabled;
        let trimmed: String = stream_name.trim().chars().take(16).collect();
        if !trimmed.is_empty() {
            self.vban_text_stream_name = trimmed;
        }
        self
    }

    /// Broadcast a VBAN-Text `NowPlaying="..."` metadata packet to active music destinations.
    pub fn send_now_playing_text(&self, title: &str, artist: &str) {
        if !self.vban_text_enabled {
            return;
        }
        let clean_title = sanitize_vban_text_value(title);
        let clean_artist = sanitize_vban_text_value(artist);
        let body = if clean_title.is_empty() {
            "NowPlaying=\"\"".to_string()
        } else if clean_artist.is_empty() {
            format!("NowPlaying=\"{clean_title}\"")
        } else {
            format!("NowPlaying=\"{clean_artist} - {clean_title}\"")
        };

        let frame = self.vban_text_counter.fetch_add(1, Ordering::Relaxed);
        let packet = build_vban_text_packet(&self.vban_text_stream_name, &body, frame);
        let Ok(sock) = UdpSocket::bind("0.0.0.0:0") else {
            return;
        };

        let mut sent_ips = HashSet::new();
        for dest in self.collect_active_destinations() {
            if sent_ips.insert(dest.dest_ip) {
                let _ = sock.send_to(&packet, SocketAddr::new(dest.dest_ip, self.udp_port));
            }
        }
    }

    pub fn mixer(&self) -> &AudioMixer {
        &self.mixer
    }

    pub fn set_loudness_normalization(&self, enabled: bool, target_lufs: f64) {
        let mut guard = self.inner.lock().expect("player lock poisoned");
        guard.loudness_normalize = enabled;
        if target_lufs.is_finite() {
            guard.loudness_target_lufs = target_lufs.clamp(MIN_TARGET_LUFS, MAX_TARGET_LUFS);
        }
    }

    pub fn loudness_config(&self) -> (bool, f64) {
        let guard = self.inner.lock().expect("player lock poisoned");
        (guard.loudness_normalize, guard.loudness_target_lufs)
    }

    pub fn set_crossfade_secs(&self, secs: f32) {
        let mut guard = self.inner.lock().expect("player lock poisoned");
        if secs.is_finite() {
            guard.crossfade_secs = secs.clamp(0.0, MAX_CROSSFADE_SECS);
        }
    }

    pub fn crossfade_secs(&self) -> f32 {
        self.inner.lock().expect("player lock poisoned").crossfade_secs
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<PlaybackEvent> {
        self.events_tx.subscribe()
    }

    pub fn current_generation(&self) -> u64 {
        self.inner.lock().expect("player lock poisoned").generation
    }

    #[cfg(test)]
    pub fn trigger_finished_for_test(&self) -> u64 {
        let generation = {
            let mut guard = self.inner.lock().expect("player lock poisoned");
            guard.is_playing = false;
            guard.current_file = None;
            guard.generation
        };
        let _ = self.events_tx.send(PlaybackEvent::Finished { generation });
        generation
    }

    #[cfg(test)]
    pub fn trigger_auto_transition_for_test(&self, to_request_id: i64) -> (u64, u64) {
        let (from_generation, new_generation) = {
            let mut guard = self.inner.lock().expect("player lock poisoned");
            let from_gen = guard.generation;
            guard.generation += 1;
            guard.is_playing = true;
            (from_gen, guard.generation)
        };
        let _ = self.events_tx.send(PlaybackEvent::AutoTransitioned {
            from_generation,
            to_request_id,
            new_generation,
        });
        (from_generation, new_generation)
    }

    /// Pre-spawn `ffmpeg` for the next queued local track so switching or crossfading
    /// happens with zero startup gap.
    pub fn preload_next(
        &self,
        request_id: i64,
        file_path: &str,
        loudness_lufs: Option<f64>,
    ) -> bool {
        {
            let guard = self.inner.lock().expect("player lock poisoned");
            if let Some(ref existing) = guard.preloaded {
                if existing.request_id == Some(request_id) && existing.file_path == file_path {
                    return true;
                }
            }
        }

        if !Path::new(file_path).is_file() {
            self.clear_preload();
            return false;
        }

        let Some(deck) = self.spawn_file_deck(file_path, 0.0, Some(request_id), loudness_lufs, None)
        else {
            return false;
        };

        let replaced = {
            let mut guard = self.inner.lock().expect("player lock poisoned");
            guard.preloaded.replace(deck)
        };
        drop(replaced);
        true
    }

    pub fn clear_preload(&self) {
        let old = {
            let mut guard = self.inner.lock().expect("player lock poisoned");
            guard.preloaded.take()
        };
        drop(old);
    }

    #[cfg(test)]
    pub fn play(&self, file_path: &str, start_time: f64) -> bool {
        self.play_with_loudness(file_path, start_time, None)
    }

    pub fn play_with_loudness(
        &self,
        file_path: &str,
        start_time: f64,
        loudness_lufs: Option<f64>,
    ) -> bool {
        self.play_internal(file_path, start_time, loudness_lufs, true)
    }

    fn play_internal(
        &self,
        file_path: &str,
        start_time: f64,
        loudness_lufs: Option<f64>,
        allow_crossfade: bool,
    ) -> bool {
        let path = Path::new(file_path);
        if !path.exists() {
            error!("Audio file not found: {file_path}");
            return false;
        }

        let (prev_duration, can_hot_crossfade, crossfade_secs, matching_preload) = {
            let mut guard = self.inner.lock().expect("player lock poisoned");
            let can_xfade = allow_crossfade
                && start_time == 0.0
                && guard.active_emitter_id.is_some()
                && guard.is_playing
                && !guard.is_paused
                && !guard.is_live
                && guard.crossfade_secs > 0.0;
            let preloaded = if allow_crossfade
                && start_time == 0.0
                && guard
                    .preloaded
                    .as_ref()
                    .is_some_and(|p| p.file_path == file_path)
            {
                guard.preloaded.take()
            } else {
                None
            };
            (guard.duration, can_xfade, guard.crossfade_secs, preloaded)
        };

        let known_duration = if start_time > 0.0 {
            Some(prev_duration)
        } else {
            None
        };

        let deck = match matching_preload {
            Some(mut d) => {
                if loudness_lufs.is_some() {
                    d.loudness_lufs = loudness_lufs;
                }
                d
            }
            None => match self.spawn_file_deck(file_path, start_time, None, loudness_lufs, known_duration) {
                Some(d) => d,
                None => return false,
            },
        };

        if can_hot_crossfade {
            let (handed_off, replaced_pending) = {
                let mut guard = self.inner.lock().expect("player lock poisoned");
                if guard.active_emitter_id.is_some()
                    && guard.is_playing
                    && !guard.is_paused
                    && !guard.is_live
                {
                    guard.generation += 1;
                    let new_gen = guard.generation;
                    guard.duration = deck.duration;
                    guard.start_instant = Some(Instant::now());
                    guard.seek_offset_secs = 0.0;
                    guard.pause_started = None;
                    guard.total_paused = Duration::ZERO;
                    guard.current_file = Some(file_path.to_string());
                    guard.current_loudness_lufs = deck.loudness_lufs;
                    guard.active_children.push(deck.child.clone());
                    let old_pending = guard.pending_transition.replace(PendingTransition {
                        generation: new_gen,
                        deck,
                        crossfade_secs,
                    });
                    (true, old_pending)
                } else {
                    (false, None)
                }
            };
            drop(replaced_pending);
            if handed_off {
                info!("Crossfading ({crossfade_secs:.1}s) into (VBAN): {file_path}");
                return true;
            }
            // Fall through to cold start if emitter exited right before handoff.
            let Some(cold_deck) =
                self.spawn_file_deck(file_path, start_time, None, loudness_lufs, known_duration)
            else {
                return false;
            };
            return self.start_cold_file_emitter(file_path, start_time, cold_deck);
        }

        self.start_cold_file_emitter(file_path, start_time, deck)
    }

    fn start_cold_file_emitter(&self, file_path: &str, start_time: f64, deck: AudioDeck) -> bool {
        // Standard cold start or seek: stop any previous playback cleanly first.
        self.stop_active_only();

        let (generation, emitter_id, duration) = {
            let mut guard = self.inner.lock().expect("player lock poisoned");
            guard.generation += 1;
            guard.next_emitter_id += 1;
            let emitter_id = guard.next_emitter_id;
            let duration = deck.duration;
            guard.active_emitter_id = Some(emitter_id);
            guard.is_live = false;
            guard.is_paused = false;
            guard.duration = duration;
            guard.start_instant = Some(Instant::now());
            guard.seek_offset_secs = start_time.max(0.0);
            guard.pause_started = None;
            guard.total_paused = Duration::ZERO;
            guard.current_file = Some(file_path.to_string());
            guard.current_loudness_lufs = deck.loudness_lufs;
            guard.is_playing = true;
            guard.active_children = vec![deck.child.clone()];
            (guard.generation, emitter_id, duration)
        };

        if start_time == 0.0 {
            info!("Now playing (VBAN): {file_path}, duration: {duration:.2}s");
        } else {
            info!("Seeking to {start_time:.2}s in: {file_path}");
        }

        let player = self.clone();
        std::thread::Builder::new()
            .name("vban-audio-emitter".to_string())
            .spawn(move || player.run_file_emitter(emitter_id, generation, deck))
            .is_ok()
    }

    pub fn play_live(&self, source_url: &str) -> bool {
        if !source_url.starts_with("https://") && !source_url.starts_with("http://") {
            error!("Live source must be an HTTP(S) webpage URL.");
            return false;
        }

        self.stop();

        let (generation, emitter_id) = {
            let mut guard = self.inner.lock().expect("player lock poisoned");
            guard.generation += 1;
            guard.next_emitter_id += 1;
            let emitter_id = guard.next_emitter_id;
            guard.active_emitter_id = Some(emitter_id);
            guard.duration = 0.0;
            guard.start_instant = Some(Instant::now());
            guard.seek_offset_secs = 0.0;
            guard.pause_started = None;
            guard.total_paused = Duration::ZERO;
            guard.current_file = Some(source_url.to_string());
            guard.current_loudness_lufs = None;
            guard.is_live = true;
            guard.is_paused = false;
            guard.is_playing = true;
            (guard.generation, emitter_id)
        };

        info!("Starting live audio stream over VBAN.");
        let player = self.clone();
        let url = source_url.to_string();
        std::thread::Builder::new()
            .name("vban-live-emitter".to_string())
            .spawn(move || player.run_live_emitter(emitter_id, generation, url))
            .is_ok()
    }

    /// Stop active playback AND clear any preloaded next track.
    pub fn stop(&self) {
        let (pending, preloaded, children) = {
            let mut guard = self.inner.lock().expect("player lock poisoned");
            guard.generation += 1;
            guard.active_emitter_id = None;
            guard.is_playing = false;
            guard.is_live = false;
            guard.is_paused = false;
            guard.start_instant = None;
            guard.seek_offset_secs = 0.0;
            guard.pause_started = None;
            guard.total_paused = Duration::ZERO;
            guard.current_file = None;
            guard.current_loudness_lufs = None;
            (
                guard.pending_transition.take(),
                guard.preloaded.take(),
                std::mem::take(&mut guard.active_children),
            )
        };
        drop(pending);
        drop(preloaded);
        for child in children {
            child.kill_and_wait();
        }
    }

    /// Stop active playback while keeping `preloaded` intact (used during cold start / seek).
    fn stop_active_only(&self) {
        let (pending, children) = {
            let mut guard = self.inner.lock().expect("player lock poisoned");
            guard.generation += 1;
            guard.active_emitter_id = None;
            guard.is_playing = false;
            guard.is_live = false;
            guard.is_paused = false;
            guard.start_instant = None;
            guard.seek_offset_secs = 0.0;
            guard.pause_started = None;
            guard.total_paused = Duration::ZERO;
            guard.current_file = None;
            guard.current_loudness_lufs = None;
            (
                guard.pending_transition.take(),
                std::mem::take(&mut guard.active_children),
            )
        };
        drop(pending);
        for child in children {
            child.kill_and_wait();
        }
    }

    pub fn seek(&self, target_time: f64) -> bool {
        let (current_file, duration, current_loudness) = {
            let guard = self.inner.lock().expect("player lock poisoned");
            (
                guard.current_file.clone(),
                guard.duration,
                guard.current_loudness_lufs,
            )
        };
        let Some(file_path) = current_file else {
            return false;
        };
        if target_time < 0.0 || target_time > duration {
            return false;
        }
        // Seeking must never hot-crossfade a track over itself or consume a preloaded next track.
        self.play_internal(&file_path, target_time, current_loudness, false)
    }

    pub fn toggle_pause(&self) -> bool {
        let mut guard = self.inner.lock().expect("player lock poisoned");
        if !guard.is_playing {
            guard.is_paused = false;
            guard.pause_started = None;
            return false;
        }
        guard.is_paused = !guard.is_paused;
        if guard.is_paused {
            guard.pause_started = Some(Instant::now());
        } else if let Some(started) = guard.pause_started.take() {
            guard.total_paused += started.elapsed();
        }
        guard.is_paused
    }

    pub fn set_volume(&self, volume: f32) {
        let mut guard = self.inner.lock().expect("player lock poisoned");
        guard.volume = volume.clamp(0.0, 1.0);
    }

    pub fn get_status(&self) -> PlayerStatus {
        let mixer_status = self.mixer.status();
        let guard = self.inner.lock().expect("player lock poisoned");
        let elapsed = guard.elapsed_secs();
        let loudness_lufs = if guard.is_playing {
            guard.current_loudness_lufs
        } else {
            None
        };
        let loudness_gain = if guard.is_playing && guard.loudness_normalize {
            loudness_gain_linear(guard.current_loudness_lufs, guard.loudness_target_lufs)
        } else {
            1.0
        };
        PlayerStatus {
            is_playing: guard.is_playing,
            is_paused: guard.is_paused,
            is_live: guard.is_live,
            volume: guard.volume,
            duration: guard.duration,
            elapsed,
            current_file: if guard.is_playing {
                guard.current_file.clone()
            } else {
                None
            },
            loudness_lufs,
            loudness_gain,
            loudness_normalize: guard.loudness_normalize,
            ducking_active: mixer_status.ducking_active,
            duck_gain: mixer_status.duck_gain,
            crossfade_secs: guard.crossfade_secs,
        }
    }

    fn spawn_file_deck(
        &self,
        file_path: &str,
        start_time: f64,
        request_id: Option<i64>,
        loudness_lufs: Option<f64>,
        known_duration: Option<f64>,
    ) -> Option<AudioDeck> {
        let path = Path::new(file_path);
        if !path.is_file() {
            return None;
        }
        let duration = known_duration
            .unwrap_or_else(|| extract_mp3_metadata(&self.ffprobe_path, path).duration);

        let ffmpeg_bin = if self.ffmpeg_path.is_empty() {
            "ffmpeg"
        } else {
            &self.ffmpeg_path
        };

        let mut cmd = Command::new(ffmpeg_bin);
        if start_time > 0.0 {
            cmd.args([
                "-fflags",
                "+fastseek",
                "-noaccurate_seek",
                "-ss",
                &start_time.to_string(),
            ]);
        }
        cmd.args([
            "-i",
            file_path,
            "-f",
            "s16le",
            "-ar",
            "48000",
            "-ac",
            "2",
            "-loglevel",
            "quiet",
            "-",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(err) => {
                error!("Failed to start ffmpeg for {file_path}: {err}");
                return None;
            }
        };

        let Some(stdout) = child.stdout.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        };

        Some(AudioDeck {
            request_id,
            file_path: file_path.to_string(),
            loudness_lufs,
            duration,
            child: ManagedChild::new(child),
            stdout,
        })
    }

    fn run_file_emitter(&self, emitter_id: u64, initial_generation: u64, mut active_deck: AudioDeck) {
        let Ok(sock) = UdpSocket::bind("0.0.0.0:0") else {
            self.finish_emitter(emitter_id, initial_generation);
            return;
        };

        let mut active_generation = initial_generation;
        let mut outgoing: Option<OutgoingFade> = None;
        let mut frame_counter: u32 = 0;
        let mut in_pcm = vec![0u8; PCM_FRAME_BYTES];
        let mut out_pcm = vec![0u8; PCM_FRAME_BYTES];
        let mut mix_pcm = vec![0u8; PCM_FRAME_BYTES];
        let mut packet = vec![0u8; 28 + PCM_FRAME_BYTES];
        let mut pacer = VbanPacer::new();
        let mut silence_tracker = SilenceTracker::new();
        let mut cached_route_version: (u64, u64) = (0, 0);
        let mut cached_destinations: Vec<MusicDestination> = Vec::new();

        'emitter: loop {
            let mut auto_transition_event: Option<PlaybackEvent> = None;
            let mut deferred_drop_outgoing: Option<OutgoingFade> = None;
            let mut deferred_drop_deck: Option<AudioDeck> = None;

            let (should_continue, is_paused) = {
                let mut guard = self.inner.lock().expect("player lock poisoned");

                // 1. Apply any manual hot crossfade handoff from play_with_loudness()
                if let Some(pending) = guard.pending_transition.take() {
                    if pending.generation == guard.generation && guard.is_playing {
                        let fade_frames = secs_to_frames(pending.crossfade_secs);
                        active_generation = pending.generation;
                        if fade_frames > 0 {
                            let prev = std::mem::replace(&mut active_deck, pending.deck);
                            deferred_drop_outgoing = outgoing.replace(OutgoingFade {
                                deck: prev,
                                frames_done: 0,
                                frames_total: fade_frames,
                            });
                        } else {
                            deferred_drop_deck = Some(std::mem::replace(&mut active_deck, pending.deck));
                            deferred_drop_outgoing = outgoing.take();
                        }
                        guard.active_children.clear();
                        guard.active_children.push(active_deck.child.clone());
                        if let Some(ref out) = outgoing {
                            guard.active_children.push(out.deck.child.clone());
                        }
                    } else {
                        deferred_drop_deck = Some(pending.deck);
                    }
                }

                let still_current = guard.active_emitter_id == Some(emitter_id)
                    && guard.generation == active_generation
                    && guard.is_playing;
                if !still_current {
                    (false, false)
                } else if guard.is_paused {
                    (true, true)
                } else {
                    // 2. Automatic early crossfade into a preloaded next track near track end
                    if outgoing.is_none()
                        && guard.preloaded.is_some()
                        && active_deck.duration >= 2.0
                        && guard.crossfade_secs > 0.0
                    {
                        let trigger_secs =
                            (guard.crossfade_secs as f64).min(active_deck.duration * 0.4);
                        let remaining = active_deck.duration - guard.elapsed_secs();
                        if remaining <= trigger_secs {
                            if let Some(next_deck) = guard.preloaded.take() {
                                let from_gen = active_generation;
                                guard.generation += 1;
                                let new_gen = guard.generation;
                                let to_req_id = next_deck.request_id;
                                guard.duration = next_deck.duration;
                                guard.start_instant = Some(Instant::now());
                                guard.seek_offset_secs = 0.0;
                                guard.pause_started = None;
                                guard.total_paused = Duration::ZERO;
                                guard.current_file = Some(next_deck.file_path.clone());
                                guard.current_loudness_lufs = next_deck.loudness_lufs;

                                let fade_frames = secs_to_frames(trigger_secs as f32).max(1);
                                let prev = std::mem::replace(&mut active_deck, next_deck);
                                deferred_drop_outgoing = outgoing.replace(OutgoingFade {
                                    deck: prev,
                                    frames_done: 0,
                                    frames_total: fade_frames,
                                });
                                active_generation = new_gen;
                                guard.active_children.clear();
                                guard.active_children.push(active_deck.child.clone());
                                if let Some(ref out) = outgoing {
                                    guard.active_children.push(out.deck.child.clone());
                                }
                                if let Some(req_id) = to_req_id {
                                    auto_transition_event = Some(PlaybackEvent::AutoTransitioned {
                                        from_generation: from_gen,
                                        to_request_id: req_id,
                                        new_generation: new_gen,
                                    });
                                }
                            }
                        }
                    }
                    (true, false)
                }
            };
            drop(deferred_drop_outgoing);
            drop(deferred_drop_deck);

            if let Some(ev) = auto_transition_event {
                let _ = self.events_tx.send(ev);
            }

            if !should_continue {
                break;
            }
            if is_paused {
                pacer.reset();
                silence_tracker.on_pause();
                std::thread::sleep(Duration::from_millis(20));
                continue;
            }

            let mut bytes_read = read_up_to(&mut active_deck.stdout, &mut in_pcm).unwrap_or_default();

            // 3. Handle EOF: pick up any hot crossfade pending_transition or promote preloaded track
            if bytes_read == 0 {
                let mut eof_drop_outgoing: Option<OutgoingFade> = None;
                let mut eof_drop_deck: Option<AudioDeck> = None;
                let (has_pending_handoff, promoted_event) = {
                    let mut guard = self.inner.lock().expect("player lock poisoned");
                    let pending_ready = guard.active_emitter_id == Some(emitter_id)
                        && guard.is_playing
                        && guard
                            .pending_transition
                            .as_ref()
                            .is_some_and(|p| p.generation == guard.generation);
                    if pending_ready {
                        (true, None)
                    } else {
                        let still_current = guard.active_emitter_id == Some(emitter_id)
                            && guard.generation == active_generation
                            && guard.is_playing
                            && !guard.is_paused;
                        if still_current {
                            if let Some(next_deck) = guard.preloaded.take() {
                                let from_gen = active_generation;
                                guard.generation += 1;
                                let new_gen = guard.generation;
                                let to_req_id = next_deck.request_id;
                                guard.duration = next_deck.duration;
                                guard.start_instant = Some(Instant::now());
                                guard.seek_offset_secs = 0.0;
                                guard.pause_started = None;
                                guard.total_paused = Duration::ZERO;
                                guard.current_file = Some(next_deck.file_path.clone());
                                guard.current_loudness_lufs = next_deck.loudness_lufs;
                                eof_drop_outgoing = outgoing.take();
                                eof_drop_deck = Some(std::mem::replace(&mut active_deck, next_deck));
                                active_generation = new_gen;
                                guard.active_children = vec![active_deck.child.clone()];
                                (
                                    false,
                                    to_req_id.map(|req_id| PlaybackEvent::AutoTransitioned {
                                        from_generation: from_gen,
                                        to_request_id: req_id,
                                        new_generation: new_gen,
                                    }),
                                )
                            } else {
                                (false, None)
                            }
                        } else {
                            (false, None)
                        }
                    }
                };
                drop(eof_drop_outgoing);
                drop(eof_drop_deck);

                if has_pending_handoff {
                    continue 'emitter;
                }

                if let Some(ev) = promoted_event {
                    let _ = self.events_tx.send(ev);
                    bytes_read = read_up_to(&mut active_deck.stdout, &mut in_pcm).unwrap_or_default();
                }

                if bytes_read == 0 {
                    break;
                }
            }

            // Re-check playback state in case stop/pause or a manual hot crossfade occurred during read.
            let (vol_now, norm_enabled, target_lufs, silence_cfg) = loop {
                let (still_playing, has_pending_handoff, paused_now, vol, norm, lufs, s_cfg) = {
                    let guard = self.inner.lock().expect("player lock poisoned");
                    let pending_ready = guard.active_emitter_id == Some(emitter_id)
                        && guard.is_playing
                        && guard
                            .pending_transition
                            .as_ref()
                            .is_some_and(|p| p.generation == guard.generation);
                    (
                        guard.active_emitter_id == Some(emitter_id)
                            && guard.generation == active_generation
                            && guard.is_playing,
                        pending_ready,
                        guard.is_paused,
                        guard.volume,
                        guard.loudness_normalize,
                        guard.loudness_target_lufs,
                        guard.silence_detect,
                    )
                };
                if has_pending_handoff {
                    continue 'emitter;
                }
                if !still_playing {
                    drop(outgoing);
                    drop(active_deck);
                    self.finish_emitter(emitter_id, active_generation);
                    return;
                }
                if !paused_now {
                    break (vol, norm, lufs, s_cfg);
                }
                pacer.reset();
                silence_tracker.on_pause();
                std::thread::sleep(Duration::from_millis(20));
            };

            if bytes_read < PCM_FRAME_BYTES {
                in_pcm[bytes_read..].fill(0);
            }

            if norm_enabled {
                let gain_in = loudness_gain_linear(active_deck.loudness_lufs, target_lufs);
                apply_linear_gain_s16le(&mut in_pcm, gain_in);
            }

            // 4. Blend outgoing deck during active crossfade
            let mut drop_outgoing = false;
            if let Some(ref mut fade) = outgoing {
                match read_up_to(&mut fade.deck.stdout, &mut out_pcm) {
                    Ok(0) | Err(_) => {
                        mix_pcm.copy_from_slice(&in_pcm);
                        drop_outgoing = true;
                    }
                    Ok(out_read) => {
                        if out_read < PCM_FRAME_BYTES {
                            out_pcm[out_read..].fill(0);
                        }
                        if norm_enabled {
                            let gain_out =
                                loudness_gain_linear(fade.deck.loudness_lufs, target_lufs);
                            apply_linear_gain_s16le(&mut out_pcm, gain_out);
                        }
                        let total = fade.frames_total.max(1) as f32;
                        let p_start = (fade.frames_done as f32 / total).clamp(0.0, 1.0);
                        let p_end = ((fade.frames_done + 1) as f32 / total).clamp(0.0, 1.0);
                        blend_crossfade_s16le(&out_pcm, &in_pcm, p_start, p_end, &mut mix_pcm);
                        fade.frames_done += 1;
                        if fade.frames_done >= fade.frames_total {
                            drop_outgoing = true;
                        }
                    }
                }
            } else {
                mix_pcm.copy_from_slice(&in_pcm);
            }
            if drop_outgoing {
                outgoing = None;
                let mut guard = self.inner.lock().expect("player lock poisoned");
                if guard.active_emitter_id == Some(emitter_id) {
                    guard.active_children = vec![active_deck.child.clone()];
                }
            }

            // Evaluate sustained silence BEFORE applying master volume so turning down
            // the player volume knob never false-triggers dead-air failover.
            if let Some(silent_secs) =
                silence_tracker.feed(active_generation, &mix_pcm, FRAME_DURATION_MS, silence_cfg)
            {
                let _ = self.events_tx.send(PlaybackEvent::SilenceTimeout {
                    generation: active_generation,
                    silent_secs,
                });
            }

            // 5. Apply master volume taper + DJ voice auto-ducking / talk-over mix
            let master_gain = vol_now.clamp(0.0, 1.0).powi(2);
            if (master_gain - 1.0).abs() > f32::EPSILON {
                apply_linear_gain_s16le(&mut mix_pcm, master_gain);
            }
            self.mixer.process_music_frame(&mut mix_pcm, FRAME_DURATION_MS);
            self.publish_pcm_tap(&mix_pcm);

            // 6. Pace & send VBAN packets
            let wait = pacer.next_wait(Instant::now());
            if !wait.is_zero() {
                std::thread::sleep(wait);
            }

            let current_version = (
                self.vban_engine.routes_version(),
                self.output_version.load(Ordering::Acquire),
            );
            if current_version != cached_route_version {
                cached_destinations = self.collect_active_destinations();
                cached_route_version = current_version;
                self.log_active_destinations(&cached_destinations);
            }

            self.emit_vban_pcm_frame(
                &sock,
                &cached_destinations,
                &mix_pcm,
                frame_counter,
                &mut packet,
            );

            frame_counter = frame_counter.wrapping_add(1);
        }

        drop(outgoing);
        drop(active_deck);
        self.finish_emitter(emitter_id, active_generation);
    }

    fn run_live_emitter(&self, emitter_id: u64, generation: u64, source: String) {
        let ffmpeg_bin = if self.ffmpeg_path.is_empty() {
            "ffmpeg"
        } else {
            &self.ffmpeg_path
        };

        let mut cmd = Command::new(ffmpeg_bin);
        match extract_media_url(&source, &self.ytdlp_path, &self.downloader_proxies) {
            Ok(media) => {
                if !media.http_headers.is_empty() {
                    let headers: String = media
                        .http_headers
                        .iter()
                        .map(|(k, v)| format!("{k}: {v}\r\n"))
                        .collect();
                    cmd.args(["-headers", &headers]);
                }
                if let Some(proxy) = media.proxy {
                    cmd.args(["-http_proxy", &proxy]);
                }
                cmd.args(["-i", &media.url]);
            }
            Err(err) => {
                error!("Could not resolve live audio source: {err}");
                self.finish_emitter(emitter_id, generation);
                return;
            }
        }

        cmd.args([
            "-f",
            "s16le",
            "-ar",
            "48000",
            "-ac",
            "2",
            "-loglevel",
            "quiet",
            "-",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(err) => {
                error!("Failed to start ffmpeg for live stream: {err}");
                self.finish_emitter(emitter_id, generation);
                return;
            }
        };

        let Some(mut stdout) = child.stdout.take() else {
            let _ = child.kill();
            let _ = child.wait();
            self.finish_emitter(emitter_id, generation);
            return;
        };

        let managed = ManagedChild::new(child);
        {
            let mut guard = self.inner.lock().expect("player lock poisoned");
            if guard.active_emitter_id != Some(emitter_id)
                || guard.generation != generation
                || !guard.is_playing
            {
                managed.kill_and_wait();
                return;
            }
            guard.active_children = vec![managed.clone()];
        }

        let Ok(sock) = UdpSocket::bind("0.0.0.0:0") else {
            managed.kill_and_wait();
            self.finish_emitter(emitter_id, generation);
            return;
        };

        let mut frame_counter: u32 = 0;
        let mut pcm_buf = vec![0u8; PCM_FRAME_BYTES];
        let mut packet = vec![0u8; 28 + PCM_FRAME_BYTES];
        let mut pacer = VbanPacer::new();
        let mut silence_tracker = SilenceTracker::new();
        let mut cached_route_version: (u64, u64) = (0, 0);
        let mut cached_destinations: Vec<MusicDestination> = Vec::new();

        loop {
            let (should_continue, is_paused) = {
                let guard = self.inner.lock().expect("player lock poisoned");
                (
                    guard.active_emitter_id == Some(emitter_id)
                        && guard.generation == generation
                        && guard.is_playing,
                    guard.is_paused,
                )
            };

            if !should_continue {
                break;
            }
            if is_paused {
                pacer.reset();
                silence_tracker.on_pause();
                std::thread::sleep(Duration::from_millis(20));
                continue;
            }

            let bytes_read = match read_up_to(&mut stdout, &mut pcm_buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(_) => break,
            };

            let (active_volume, silence_cfg) = loop {
                let (still_playing, paused_now, vol_now, s_cfg) = {
                    let guard = self.inner.lock().expect("player lock poisoned");
                    (
                        guard.active_emitter_id == Some(emitter_id)
                            && guard.generation == generation
                            && guard.is_playing,
                        guard.is_paused,
                        guard.volume,
                        guard.silence_detect,
                    )
                };
                if !still_playing {
                    managed.kill_and_wait();
                    self.finish_emitter(emitter_id, generation);
                    return;
                }
                if !paused_now {
                    break (vol_now, s_cfg);
                }
                pacer.reset();
                silence_tracker.on_pause();
                std::thread::sleep(Duration::from_millis(20));
            };

            if bytes_read < PCM_FRAME_BYTES {
                pcm_buf[bytes_read..].fill(0);
            }

            if let Some(silent_secs) =
                silence_tracker.feed(generation, &pcm_buf, FRAME_DURATION_MS, silence_cfg)
            {
                let _ = self.events_tx.send(PlaybackEvent::SilenceTimeout {
                    generation,
                    silent_secs,
                });
            }

            let master_gain = active_volume.clamp(0.0, 1.0).powi(2);
            if (master_gain - 1.0).abs() > f32::EPSILON {
                apply_linear_gain_s16le(&mut pcm_buf, master_gain);
            }
            self.mixer.process_music_frame(&mut pcm_buf, FRAME_DURATION_MS);
            self.publish_pcm_tap(&pcm_buf);

            let wait = pacer.next_wait(Instant::now());
            if !wait.is_zero() {
                std::thread::sleep(wait);
            }

            let current_version = (
                self.vban_engine.routes_version(),
                self.output_version.load(Ordering::Acquire),
            );
            if current_version != cached_route_version {
                cached_destinations = self.collect_active_destinations();
                cached_route_version = current_version;
                self.log_active_destinations(&cached_destinations);
            }

            self.emit_vban_pcm_frame(
                &sock,
                &cached_destinations,
                &pcm_buf,
                frame_counter,
                &mut packet,
            );

            frame_counter = frame_counter.wrapping_add(1);
        }

        managed.kill_and_wait();
        self.finish_emitter(emitter_id, generation);
    }

    fn log_active_destinations(&self, destinations: &[MusicDestination]) {
        if destinations.is_empty() {
            info!(
                "📡 Music VBAN output targets (UDP :{}): none (all matching routes disabled or muted)",
                self.udp_port
            );
            return;
        }
        let summary = destinations
            .iter()
            .map(|d| format!("{}/{} ({:.0}%)", d.dest_ip, d.stream_name, d.gain * 100.0))
            .collect::<Vec<_>>()
            .join(", ");
        info!(
            "📡 Music VBAN output targets (UDP :{}): {summary}",
            self.udp_port
        );
    }

    fn emit_vban_pcm_frame(
        &self,
        sock: &UdpSocket,
        destinations: &[MusicDestination],
        pcm: &[u8],
        frame_counter: u32,
        packet_buf: &mut Vec<u8>,
    ) {
        if destinations.is_empty() {
            return;
        }
        let total_len = 28 + pcm.len();
        if packet_buf.len() != total_len {
            packet_buf.resize(total_len, 0);
        }
        let mut last_telemetry_route: Option<(IpAddr, &str)> = None;
        for dest in destinations {
            let header = build_vban_header(3, 255, 1, 1, &dest.stream_name, frame_counter);
            packet_buf[..28].copy_from_slice(&header);
            packet_buf[28..].copy_from_slice(pcm);
            if (dest.gain - 1.0).abs() > f32::EPSILON {
                apply_linear_gain_s16le(&mut packet_buf[28..], dest.gain);
            }
            let _ = sock.send_to(packet_buf, SocketAddr::new(dest.dest_ip, self.udp_port));
            if let Some((src_ip, ref src_stream)) = dest.telemetry_route {
                let route_ref = (src_ip, src_stream.as_str());
                if last_telemetry_route != Some(route_ref) {
                    self.vban_engine
                        .record_audio_telemetry(src_ip, src_stream, packet_buf);
                    last_telemetry_route = Some(route_ref);
                }
            }
        }
    }

    fn collect_active_destinations(&self) -> Vec<MusicDestination> {
        let music_stream = self.music_stream_name();
        if !self.music_dest_ips.is_empty() {
            return self
                .music_dest_ips
                .iter()
                .map(|ip| MusicDestination {
                    dest_ip: *ip,
                    stream_name: music_stream.clone(),
                    gain: 1.0,
                    telemetry_route: None,
                })
                .collect();
        }

        let dj_stream = self.dj_stream_name();
        let mut routes: Vec<(String, Vec<crate::vban_engine::RouteDestination>)> =
            self.vban_engine.get_routes().into_iter().collect();
        routes.sort_by(|(a, _), (b, _)| a.cmp(b));

        let mut matched_any = false;
        let mut matched_active: BTreeMap<(IpAddr, String), MusicDestination> = BTreeMap::new();
        let mut loopback_any = false;
        let mut loopback_active: BTreeMap<(IpAddr, String), MusicDestination> = BTreeMap::new();

        for (route_key, dest_list) in routes {
            let Some((source_ip_str, source_stream)) = route_key.rsplit_once("::") else {
                continue;
            };
            let source_ip = source_ip_str.parse::<IpAddr>().ok();
            let is_loopback_source = source_ip.is_some_and(|ip| ip.is_loopback());

            for dest in dest_list {
                let Ok(ip) = dest.dest_ip.parse::<IpAddr>() else {
                    continue;
                };
                let target_stream = if dest.new_name.trim().is_empty() {
                    source_stream.to_string()
                } else {
                    dest.new_name.trim().to_string()
                };
                let gain = if dest.gain.is_finite() {
                    dest.gain.clamp(0.0, 2.0)
                } else {
                    1.0
                };
                let matches_music_bus =
                    source_stream == music_stream || target_stream == music_stream;

                if matches_music_bus {
                    matched_any = true;
                    if dest.active && !dest.muted {
                        matched_active
                            .entry((ip, target_stream.clone()))
                            .or_insert_with(|| MusicDestination {
                                dest_ip: ip,
                                stream_name: target_stream.clone(),
                                gain,
                                telemetry_route: source_ip
                                    .map(|sip| (sip, source_stream.to_string())),
                            });
                    }
                    continue;
                }

                // Loopback-sourced routes (e.g. `127.0.0.1::CableAS3 -> 127.0.0.1`) represent
                // local KlangDeck audio outputs configured in the Audio Channels UI. Exclude
                // dedicated DJ mic and VBAN-Text streams so music never bleeds into them.
                let is_non_music_local_stream = source_stream == dj_stream
                    || target_stream == dj_stream
                    || source_stream == self.vban_text_stream_name
                    || target_stream == self.vban_text_stream_name;

                if is_loopback_source && !is_non_music_local_stream {
                    loopback_any = true;
                    if dest.active && !dest.muted {
                        loopback_active
                            .entry((ip, target_stream.clone()))
                            .or_insert_with(|| MusicDestination {
                                dest_ip: ip,
                                stream_name: target_stream.clone(),
                                gain,
                                telemetry_route: source_ip
                                    .map(|sip| (sip, source_stream.to_string())),
                            });
                    }
                }
            }
        }

        let mut selected: Vec<MusicDestination> = if matched_any {
            matched_active.into_values().collect()
        } else if loopback_any {
            loopback_active.into_values().collect()
        } else {
            vec![MusicDestination {
                dest_ip: IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
                stream_name: music_stream,
                gain: 1.0,
                telemetry_route: None,
            }]
        };

        selected.sort_by(|a, b| {
            a.telemetry_route
                .cmp(&b.telemetry_route)
                .then_with(|| a.dest_ip.cmp(&b.dest_ip))
                .then_with(|| a.stream_name.cmp(&b.stream_name))
        });
        selected
    }

    fn finish_emitter(&self, emitter_id: u64, generation: u64) {
        let should_notify = {
            let mut guard = self.inner.lock().expect("player lock poisoned");
            if guard.active_emitter_id == Some(emitter_id) {
                guard.active_emitter_id = None;
                guard.active_children.clear();
            }
            if guard.generation == generation && guard.is_playing {
                guard.is_playing = false;
                guard.current_file = None;
                guard.current_loudness_lufs = None;
                info!("Playback finished.");
                true
            } else {
                false
            }
        };
        if should_notify {
            let _ = self.events_tx.send(PlaybackEvent::Finished { generation });
        }
    }

    /// Decode a local audio file (capped at 30 seconds) into stereo 48 kHz `s16le` samples
    /// and trigger it on the Soundboard/Jingles overlay bus.
    ///
    /// - If music is actively playing (and not paused), mixes smoothly into the live `AudioMixer`.
    /// - If the music player is idle, streams the jingle directly to active music VBAN targets
    ///   using a monotonic `VbanPacer`.
    pub fn trigger_soundboard_file(&self, file_path: &Path, gain: f32) -> Result<usize, String> {
        self.trigger_soundboard_file_with_duck(file_path, gain, false)
    }

    /// Trigger a scheduled jingle / Station ID clip with automatic music ducking.
    pub fn trigger_jingle_file(&self, file_path: &Path, gain: f32) -> Result<usize, String> {
        self.trigger_soundboard_file_with_duck(file_path, gain, true)
    }

    fn trigger_soundboard_file_with_duck(
        &self,
        file_path: &Path,
        gain: f32,
        duck_music: bool,
    ) -> Result<usize, String> {
        if !file_path.is_file() {
            return Err("Soundboard clip file not found".to_string());
        }

        let output = Command::new(&self.ffmpeg_path)
            .args(["-hide_banner", "-loglevel", "error", "-i"])
            .arg(file_path)
            .args([
                "-t",
                "30",
                "-f",
                "s16le",
                "-acodec",
                "pcm_s16le",
                "-ar",
                "48000",
                "-ac",
                "2",
                "pipe:1",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()
            .map_err(|e| format!("Failed to decode soundboard clip: {e}"))?;

        if !output.status.success() || output.stdout.len() < 4 {
            return Err("Soundboard clip produced no decodable audio".to_string());
        }

        let samples: Vec<i16> = output
            .stdout
            .as_chunks::<2>()
            .0
            .iter()
            .map(|chunk| i16::from_le_bytes(*chunk))
            .collect();
        let sample_count = samples.len();

        let safe_gain = if gain.is_finite() {
            gain.clamp(0.0, 2.0)
        } else {
            1.0
        };
        self.mixer
            .trigger_overlay_pcm_with_duck(samples, safe_gain, duck_music);

        // If music is actively streaming, its emitter already drains `self.mixer` overlays.
        if self.is_music_actively_streaming() {
            return Ok(sample_count);
        }

        // Coordinate at most ONE idle soundboard emitter thread so concurrent triggers mix cleanly
        // without racing on `self.mixer` or emitting colliding VBAN sequence numbers.
        if self
            .soundboard_emitter_active
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Ok(sample_count);
        }

        struct SoundboardEmitterGuard(Arc<AtomicBool>);
        impl Drop for SoundboardEmitterGuard {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }

        let player_ref = self.clone();
        let active_flag = Arc::clone(&self.soundboard_emitter_active);
        if let Err(err) = std::thread::Builder::new()
            .name("soundboard-oneshot".to_string())
            .spawn(move || {
                let _guard = SoundboardEmitterGuard(active_flag);
                let Ok(sock) = UdpSocket::bind("0.0.0.0:0") else {
                    return;
                };
                let mut pacer = VbanPacer::new();
                let mut frame_counter: u32 = 0;
                let mut buf = [0u8; PCM_FRAME_BYTES];
                let mut packet = Vec::with_capacity(28 + PCM_FRAME_BYTES);
                let mut cached_version: (u64, u64) = (0, 0);
                let mut destinations: Vec<MusicDestination> = Vec::new();
                while player_ref.mixer.active_overlay_count() > 0 {
                    // Yield immediately if music playback starts or resumes.
                    if player_ref.is_music_actively_streaming() {
                        break;
                    }
                    buf.fill(0);
                    player_ref
                        .mixer
                        .process_music_frame(&mut buf, FRAME_DURATION_MS);
                    player_ref.publish_pcm_tap(&buf);
                    let wait = pacer.next_wait(Instant::now());
                    if !wait.is_zero() {
                        std::thread::sleep(wait);
                    }
                    let cur_ver = (
                        player_ref.vban_engine.routes_version(),
                        player_ref.output_version.load(Ordering::Acquire),
                    );
                    if cur_ver != cached_version {
                        destinations = player_ref.collect_active_destinations();
                        cached_version = cur_ver;
                    }
                    player_ref.emit_vban_pcm_frame(
                        &sock,
                        &destinations,
                        &buf,
                        frame_counter,
                        &mut packet,
                    );
                    frame_counter = frame_counter.wrapping_add(1);
                }
            })
        {
            self.soundboard_emitter_active.store(false, Ordering::Release);
            return Err(format!("Failed spawning soundboard emitter: {err}"));
        }

        Ok(sample_count)
    }

    /// Immediately silence all active Soundboard / Jingle overlays.
    pub fn stop_soundboard(&self) {
        self.mixer.stop_all_overlays();
    }
}

fn sanitize_vban_text_value(raw: &str) -> String {
    raw.chars()
        .filter(|c| !c.is_control() && *c != '"')
        .take(240)
        .collect::<String>()
        .trim()
        .to_string()
}

fn read_up_to<R: Read>(reader: &mut R, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut total = 0;
    while total < buf.len() {
        match reader.read(&mut buf[total..]) {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(total)
}

/// Apply quadratic volume taper (`volume^2`) to little-endian 16-bit signed PCM samples.
#[allow(dead_code)]
pub fn scale_pcm_s16le(pcm: &mut [u8], volume: f32) {
    let factor = volume.clamp(0.0, 1.0).powi(2);
    for chunk in pcm.as_chunks_mut::<2>().0 {
        let sample = i16::from_le_bytes(*chunk);
        let scaled = (sample as f32 * factor).round();
        let clamped = scaled.clamp(i16::MIN as f32, i16::MAX as f32) as i16;
        *chunk = clamped.to_le_bytes();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn scale_pcm_applies_quadratic_taper_and_clamps() {
        let mut pcm = Vec::new();
        pcm.extend_from_slice(&1000i16.to_le_bytes());
        pcm.extend_from_slice(&(-2000i16).to_le_bytes());

        // volume = 0.5 -> factor = 0.25 -> 250 and -500
        scale_pcm_s16le(&mut pcm, 0.5);
        assert_eq!(i16::from_le_bytes([pcm[0], pcm[1]]), 250);
        assert_eq!(i16::from_le_bytes([pcm[2], pcm[3]]), -500);

        scale_pcm_s16le(&mut pcm, 0.0);
        assert_eq!(i16::from_le_bytes([pcm[0], pcm[1]]), 0);
        assert_eq!(i16::from_le_bytes([pcm[2], pcm[3]]), 0);
    }

    #[test]
    fn player_guards_missing_files_and_invalid_live_urls() {
        let dir = tempdir().unwrap();
        let engine = Arc::new(VbanEngine::new(dir.path().join("vban_config.json")));
        let player = AudioPlayer::new(
            engine,
            "ffmpeg".to_string(),
            "ffprobe".to_string(),
            "yt-dlp".to_string(),
            6980,
            vec![],
        );

        assert!(!player.play("nonexistent_track.mp3", 0.0));
        assert!(!player.play_live("ftp://invalid.example.com/stream"));
        assert!(!player.preload_next(1, "nonexistent_next.mp3", None));
        // Toggling pause while stopped must be a no-op so stopped decks never display "Paused"
        assert!(!player.toggle_pause());
        assert!(!player.get_status().is_paused);

        player.set_volume(1.5);
        assert_eq!(player.get_status().volume, 1.0);
        player.set_volume(-0.2);
        assert_eq!(player.get_status().volume, 0.0);

        player.set_loudness_normalization(false, -16.0);
        assert!(!player.get_status().loudness_normalize);
        player.set_loudness_normalization(true, -14.0);
        assert!(player.get_status().loudness_normalize);

        player.set_crossfade_secs(25.0);
        assert_eq!(player.crossfade_secs(), MAX_CROSSFADE_SECS);
        player.set_crossfade_secs(-3.0);
        assert_eq!(player.crossfade_secs(), 0.0);
        assert_eq!(secs_to_frames(2.0), 375);
    }

    #[test]
    fn vban_pacer_maintains_exact_cadence_and_resets_after_pause_or_stall() {
        // Exact integer arithmetic with zero cumulative drift over long durations
        assert_eq!(vban_packet_offset(0), Duration::ZERO);
        assert_eq!(vban_packet_offset(3), Duration::from_millis(16));
        assert_eq!(vban_packet_offset(1875), Duration::from_secs(10));
        assert_eq!(vban_packet_offset(675_000), Duration::from_secs(3600));

        let mut pacer = VbanPacer::new();
        let t0 = Instant::now();

        // Packet 0 sends immediately; packet 1 waits 5.333... ms
        assert_eq!(pacer.next_wait(t0), Duration::ZERO);
        assert_eq!(pacer.next_wait(t0), vban_packet_offset(1));
        assert_eq!(
            pacer.next_wait(t0 + Duration::from_millis(5)),
            vban_packet_offset(2) - Duration::from_millis(5)
        );

        // Pausing resets the clock so resuming 10 seconds later never bursts packets
        pacer.reset();
        let after_pause = t0 + Duration::from_secs(10);
        assert_eq!(pacer.next_wait(after_pause), Duration::ZERO);
        assert_eq!(pacer.next_wait(after_pause), vban_packet_offset(1));

        // Live-stream stall > MAX_PACING_LAG re-anchors the clock instead of bursting
        let after_stall = after_pause + Duration::from_secs(2);
        assert_eq!(pacer.next_wait(after_stall), Duration::ZERO);
        assert_eq!(pacer.next_wait(after_stall), vban_packet_offset(1));
    }

    #[test]
    fn music_output_targets_explicit_ips_or_matching_routes_only() {
        let dir = tempdir().unwrap();
        let engine = Arc::new(VbanEngine::new(dir.path().join("vban_config.json")));
        // Add an unrelated external mic route and a matching music route
        engine
            .add_route("192.168.1.20", "StudioMic", "192.168.1.30", "MicOut")
            .unwrap();
        engine
            .add_route("127.0.0.1", "MusicBus", "192.168.1.50", "VRMusic")
            .unwrap();

        // 1. Route-matching mode sends ONLY to matching music route, never StudioMic
        let player = AudioPlayer::new(
            Arc::clone(&engine),
            "ffmpeg".to_string(),
            "ffprobe".to_string(),
            "yt-dlp".to_string(),
            6980,
            vec![],
        )
        .with_music_output("MusicBus".to_string(), vec![]);
        let dests = player.collect_active_destinations();
        assert_eq!(
            dests,
            vec![MusicDestination {
                dest_ip: "192.168.1.50".parse::<IpAddr>().unwrap(),
                stream_name: "VRMusic".to_string(),
                gain: 1.0,
                telemetry_route: Some((
                    "127.0.0.1".parse::<IpAddr>().unwrap(),
                    "MusicBus".to_string()
                )),
            }]
        );

        // 2. Explicit MUSIC_DEST_IPS overrides route matching completely
        let explicit_player = AudioPlayer::new(
            Arc::clone(&engine),
            "ffmpeg".to_string(),
            "ffprobe".to_string(),
            "yt-dlp".to_string(),
            6980,
            vec![],
        )
        .with_music_output(
            "MusicBus".to_string(),
            vec!["192.168.1.60".to_string(), "invalid-ip".to_string()],
        );
        assert_eq!(
            explicit_player.collect_active_destinations(),
            vec![MusicDestination {
                dest_ip: "192.168.1.60".parse::<IpAddr>().unwrap(),
                stream_name: "MusicBus".to_string(),
                gain: 1.0,
                telemetry_route: None,
            }]
        );

        // 3. External-only routes never receive music; falls back to localhost + configured stream
        let ext_only_dir = tempdir().unwrap();
        let ext_only_engine = Arc::new(VbanEngine::new(ext_only_dir.path().join("vban_config.json")));
        ext_only_engine
            .add_route("192.168.1.20", "StudioMic", "192.168.1.30", "MicOut")
            .unwrap();
        let fallback_player = AudioPlayer::new(
            ext_only_engine,
            "ffmpeg".to_string(),
            "ffprobe".to_string(),
            "yt-dlp".to_string(),
            6980,
            vec![],
        )
        .with_music_output("OtherBus".to_string(), vec![]);
        assert_eq!(
            fallback_player.collect_active_destinations(),
            vec![MusicDestination {
                dest_ip: "127.0.0.1".parse::<IpAddr>().unwrap(),
                stream_name: "OtherBus".to_string(),
                gain: 1.0,
                telemetry_route: None,
            }]
        );
    }

    #[test]
    fn music_output_falls_back_to_loopback_routes_excluding_dj_and_external() {
        let dir = tempdir().unwrap();
        let engine = Arc::new(VbanEngine::new(dir.path().join("vban_config.json")));
        engine
            .add_route("127.0.0.1", "CableAS3", "127.0.0.1", "CableAS3")
            .unwrap();
        engine
            .add_route("127.0.0.1", "CableBS3", "127.0.0.1", "CableBS3")
            .unwrap();
        engine
            .add_route("127.0.0.1", "DJLive", "127.0.0.1", "DJLive")
            .unwrap();
        engine
            .add_route("192.168.1.20", "StudioMic", "192.168.1.30", "MicOut")
            .unwrap();

        // Default music stream name ("CableAS1") matches no route -> uses active loopback non-DJ routes
        let player = AudioPlayer::new(
            Arc::clone(&engine),
            "ffmpeg".to_string(),
            "ffprobe".to_string(),
            "yt-dlp".to_string(),
            6980,
            vec![],
        )
        .with_music_output("CableAS1".to_string(), vec![])
        .with_dj_stream_name("DJLive".to_string());

        let dests = player.collect_active_destinations();
        let pairs: Vec<(String, String)> = dests
            .iter()
            .map(|d| (d.dest_ip.to_string(), d.stream_name.clone()))
            .collect();
        assert_eq!(
            pairs,
            vec![
                ("127.0.0.1".to_string(), "CableAS3".to_string()),
                ("127.0.0.1".to_string(), "CableBS3".to_string()),
            ]
        );

        // Hot-updating music_stream_name to an exact route narrows delivery to that bus
        player.set_music_stream_name("CableAS3");
        let narrowed = player.collect_active_destinations();
        assert_eq!(narrowed.len(), 1);
        assert_eq!(narrowed[0].stream_name, "CableAS3");

        // Switching back to unmatched stream and disabling/muting all loopback routes yields empty (no leak)
        player.set_music_stream_name("CableAS1");
        engine
            .toggle_route("127.0.0.1", "CableAS3", "127.0.0.1")
            .unwrap();
        engine
            .set_route_gain("127.0.0.1", "CableBS3", "127.0.0.1", None, Some(true))
            .unwrap();
        assert!(player.collect_active_destinations().is_empty());
    }

    #[test]
    fn send_now_playing_text_delivers_sanitized_vban_text_packet() {
        let dir = tempdir().unwrap();
        let engine = Arc::new(VbanEngine::new(dir.path().join("vban_config.json")));
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        receiver
            .set_read_timeout(Some(Duration::from_millis(300)))
            .unwrap();
        let port = receiver.local_addr().unwrap().port();

        let player = AudioPlayer::new(
            engine,
            "ffmpeg".to_string(),
            "ffprobe".to_string(),
            "yt-dlp".to_string(),
            port,
            vec![],
        )
        .with_music_output("CableAS1".to_string(), vec!["127.0.0.1".to_string()])
        .with_vban_text(true, "NowPlaying".to_string());

        player.send_now_playing_text("Song \"Live\"\nTest", "DJ Klang");
        let mut buf = [0u8; 512];
        let (n, _) = receiver.recv_from(&mut buf).unwrap();
        assert_eq!(&buf[0..4], b"VBAN");
        assert_eq!(buf[4], crate::vban_engine::VBAN_PROTOCOL_TXT);
        let text = std::str::from_utf8(&buf[28..n]).unwrap();
        assert_eq!(text, "NowPlaying=\"DJ Klang - Song LiveTest\"");
    }

    #[test]
    fn collect_active_destinations_excludes_muted_routes() {
        let dir = tempdir().unwrap();
        let engine = Arc::new(VbanEngine::new(dir.path().join("vban_config.json")));
        engine
            .add_route("127.0.0.1", "CableAS1", "192.168.1.10", "CableAS1")
            .unwrap();
        engine
            .add_route("127.0.0.1", "CableAS1", "192.168.1.11", "CableAS1")
            .unwrap();
        engine
            .set_route_gain("127.0.0.1", "CableAS1", "192.168.1.10", None, Some(true))
            .unwrap();

        let player = AudioPlayer::new(
            Arc::clone(&engine),
            "ffmpeg".to_string(),
            "ffprobe".to_string(),
            "yt-dlp".to_string(),
            6980,
            vec![],
        )
        .with_music_output("CableAS1".to_string(), vec![]);

        let dests = player.collect_active_destinations();
        assert_eq!(
            dests,
            vec![MusicDestination {
                dest_ip: "192.168.1.11".parse::<IpAddr>().unwrap(),
                stream_name: "CableAS1".to_string(),
                gain: 1.0,
                telemetry_route: Some((
                    "127.0.0.1".parse::<IpAddr>().unwrap(),
                    "CableAS1".to_string()
                )),
            }]
        );

        // Muting the remaining matching route suppresses output instead of falling back to localhost
        engine
            .set_route_gain("127.0.0.1", "CableAS1", "192.168.1.11", None, Some(true))
            .unwrap();
        assert!(player.collect_active_destinations().is_empty());
    }

    #[test]
    fn emit_vban_pcm_frame_applies_per_route_gain_and_records_telemetry() {
        let dir = tempdir().unwrap();
        let engine = Arc::new(VbanEngine::new(dir.path().join("vban_config.json")));
        engine
            .add_route("127.0.0.1", "CableAS3", "127.0.0.1", "CableAS3")
            .unwrap();
        engine
            .add_route("127.0.0.1", "CableBS3", "127.0.0.1", "CableBS3")
            .unwrap();
        engine
            .set_route_gain("127.0.0.1", "CableBS3", "127.0.0.1", Some(0.5), None)
            .unwrap();

        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        receiver
            .set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        let port = receiver.local_addr().unwrap().port();

        let player = AudioPlayer::new(
            Arc::clone(&engine),
            "ffmpeg".to_string(),
            "ffprobe".to_string(),
            "yt-dlp".to_string(),
            port,
            vec![],
        )
        .with_music_output("CableAS1".to_string(), vec![]);

        let dests = player.collect_active_destinations();
        assert_eq!(dests.len(), 2);

        let sender = UdpSocket::bind("0.0.0.0:0").unwrap();
        let mut pcm = vec![0u8; PCM_FRAME_BYTES];
        for chunk in pcm.as_chunks_mut::<2>().0 {
            *chunk = 10_000i16.to_le_bytes();
        }
        let mut packet_buf = Vec::new();
        player.emit_vban_pcm_frame(&sender, &dests, &pcm, 7, &mut packet_buf);

        let mut received = std::collections::HashMap::new();
        let mut recv_buf = [0u8; 2048];
        for _ in 0..2 {
            let (n, _) = receiver.recv_from(&mut recv_buf).unwrap();
            assert_eq!(n, 28 + PCM_FRAME_BYTES);
            assert_eq!(&recv_buf[0..4], b"VBAN");
            let stream = crate::vban_engine::extract_stream_name(&recv_buf[8..24]);
            let sample0 = i16::from_le_bytes([recv_buf[28], recv_buf[29]]);
            received.insert(stream, sample0);
        }
        assert_eq!(received.get("CableAS3"), Some(&10_000));
        assert_eq!(received.get("CableBS3"), Some(&5_000));

        // Live telemetry should report both routes ONLINE at 48 kHz stereo
        let stats = engine.get_route_stats();
        for key in ["127.0.0.1::CableAS3", "127.0.0.1::CableBS3"] {
            let s = stats.get(key).expect("expected telemetry for local route");
            assert!(s.online, "{key} should be online");
            assert_eq!(s.sample_rate, 48_000);
            assert_eq!(s.channels, 2);
            assert!(s.rms_db > -30.0, "{key} should report non-silent RMS dB");
        }
    }

    #[test]
    fn silence_tracker_respects_startup_grace_audible_reset_pause_and_fires_once_per_generation() {
        let mut tracker = SilenceTracker::new();
        let cfg = SilenceDetectConfig {
            enabled: true,
            threshold_db: -55.0,
            timeout_secs: 5,
        };
        let silent = vec![0u8; PCM_FRAME_BYTES];
        let mut loud = vec![0u8; PCM_FRAME_BYTES];
        for chunk in loud.as_chunks_mut::<2>().0 {
            *chunk = 8_000i16.to_le_bytes();
        }

        // During 3s startup grace period, silence does not accumulate toward timeout
        for _ in 0..30 {
            assert_eq!(tracker.feed(1, &silent, 100.0, cfg), None);
        }

        // 4s of silence -> audible frame resets timer -> another 4s -> still None
        for _ in 0..40 {
            assert_eq!(tracker.feed(1, &silent, 100.0, cfg), None);
        }
        assert_eq!(tracker.feed(1, &loud, 100.0, cfg), None);
        for _ in 0..40 {
            assert_eq!(tracker.feed(1, &silent, 100.0, cfg), None);
        }

        // Pause resets silent timer
        tracker.on_pause();
        for _ in 0..49 {
            assert_eq!(tracker.feed(1, &silent, 100.0, cfg), None);
        }

        // 50th silent 100ms frame (5.0s) triggers SilenceTimeout ONCE for generation 1
        assert_eq!(tracker.feed(1, &silent, 100.0, cfg), Some(5));
        assert_eq!(tracker.feed(1, &silent, 100.0, cfg), None);

        // New generation resets cleanly (and startup grace applies again)
        for _ in 0..30 {
            assert_eq!(tracker.feed(2, &silent, 100.0, cfg), None);
        }
        for _ in 0..49 {
            assert_eq!(tracker.feed(2, &silent, 100.0, cfg), None);
        }
        assert_eq!(tracker.feed(2, &silent, 100.0, cfg), Some(5));
    }
}
