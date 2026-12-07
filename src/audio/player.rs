//! Audio player using `ffmpeg` for file and live-stream playback over VBAN UDP.
//!
//! Mirrors `audio/player.py`: manages one active `ffmpeg` decoding subprocess,
//! scales `s16le` PCM audio with a quadratic volume taper, and broadcasts 28-byte
//! VBAN packets to all active route destinations.

use serde::Serialize;
use std::collections::HashSet;
use std::io::Read;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::broadcast;
use tracing::{error, info, warn};

use crate::audio::downloader::extract_media_url;
use crate::audio::loudness::{
    apply_linear_gain_s16le, loudness_gain_linear, DEFAULT_TARGET_LUFS, MAX_TARGET_LUFS,
    MIN_TARGET_LUFS,
};
use crate::audio::mixer::{AudioMixer, MixerConfig};
use crate::security::file_validator::extract_mp3_metadata;
use crate::vban_engine::{build_vban_header, VbanEngine};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlaybackFinished {
    pub generation: u64,
}

const PCM_FRAME_BYTES: usize = 1024;
const FRAME_DURATION_MS: f32 = (256.0 * 1000.0) / 48_000.0;
const MAX_PACING_LAG: Duration = Duration::from_millis(100);

/// Exact cumulative duration for `packet_index` 256-sample packets at 48 kHz:
/// `packet_index * 256 / 48_000` s = `packet_index * 16_000_000 / 3` ns.
fn vban_packet_offset(packet_index: u64) -> Duration {
    let nanos: u128 = (packet_index as u128) * 16_000_000 / 3;
    Duration::from_nanos(nanos as u64)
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
}

struct PlayerInner {
    generation: u64,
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
    child: Option<Child>,
}

impl Default for PlayerInner {
    fn default() -> Self {
        Self {
            generation: 0,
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
            child: None,
        }
    }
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
    music_stream_name: String,
    music_dest_ips: Vec<IpAddr>,
    mixer: AudioMixer,
    finished_tx: broadcast::Sender<PlaybackFinished>,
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
        let (finished_tx, _) = broadcast::channel(32);
        Self {
            inner: Arc::new(Mutex::new(PlayerInner::default())),
            vban_engine,
            ffmpeg_path,
            ffprobe_path,
            ytdlp_path,
            udp_port,
            downloader_proxies,
            music_stream_name: "CableAS1".to_string(),
            music_dest_ips: Vec::new(),
            mixer: AudioMixer::default(),
            finished_tx,
        }
    }

    /// Configure the dedicated music VBAN output stream name and optional explicit destination IPs.
    pub fn with_music_output(mut self, stream_name: String, dest_ips: Vec<String>) -> Self {
        let trimmed: String = stream_name.trim().chars().take(16).collect();
        if !trimmed.is_empty() {
            self.music_stream_name = trimmed;
        }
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

    pub fn subscribe_finished(&self) -> broadcast::Receiver<PlaybackFinished> {
        self.finished_tx.subscribe()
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
        let _ = self.finished_tx.send(PlaybackFinished { generation });
        generation
    }

    pub fn play(&self, file_path: &str, start_time: f64) -> bool {
        self.play_with_loudness(file_path, start_time, None)
    }

    pub fn play_with_loudness(
        &self,
        file_path: &str,
        start_time: f64,
        loudness_lufs: Option<f64>,
    ) -> bool {
        let path = Path::new(file_path);
        if !path.exists() {
            error!("Audio file not found: {file_path}");
            return false;
        }

        let prev_duration = self.inner.lock().expect("player lock poisoned").duration;
        self.stop();

        let duration = if start_time == 0.0 {
            extract_mp3_metadata(&self.ffprobe_path, path).duration
        } else {
            prev_duration
        };

        let generation = {
            let mut guard = self.inner.lock().expect("player lock poisoned");
            guard.generation += 1;
            guard.is_live = false;
            guard.is_paused = false;
            guard.duration = duration;
            guard.start_instant = Some(Instant::now());
            guard.seek_offset_secs = start_time.max(0.0);
            guard.pause_started = None;
            guard.total_paused = Duration::ZERO;
            guard.current_file = Some(file_path.to_string());
            guard.current_loudness_lufs = loudness_lufs;
            guard.is_playing = true;
            guard.generation
        };

        if start_time == 0.0 {
            info!("Now playing (VBAN): {file_path}, duration: {duration:.2}s");
        } else {
            info!("Seeking to {start_time:.2}s in: {file_path}");
        }

        let player = self.clone();
        let source = file_path.to_string();
        std::thread::Builder::new()
            .name("vban-audio-emitter".to_string())
            .spawn(move || player.vban_emitter(generation, source, start_time, false))
            .is_ok()
    }

    pub fn play_live(&self, source_url: &str) -> bool {
        if !source_url.starts_with("https://") && !source_url.starts_with("http://") {
            error!("Live source must be an HTTP(S) webpage URL.");
            return false;
        }

        self.stop();

        let generation = {
            let mut guard = self.inner.lock().expect("player lock poisoned");
            guard.generation += 1;
            guard.duration = 0.0;
            guard.start_instant = Some(Instant::now());
            guard.seek_offset_secs = 0.0;
            guard.pause_started = None;
            guard.total_paused = Duration::ZERO;
            guard.current_file = Some(source_url.to_string());
            guard.is_live = true;
            guard.is_paused = false;
            guard.is_playing = true;
            guard.generation
        };

        info!("Starting live audio stream over VBAN.");
        let player = self.clone();
        let url = source_url.to_string();
        std::thread::Builder::new()
            .name("vban-live-emitter".to_string())
            .spawn(move || player.vban_emitter(generation, url, 0.0, true))
            .is_ok()
    }

    pub fn stop(&self) {
        let mut guard = self.inner.lock().expect("player lock poisoned");
        guard.generation += 1;
        guard.is_playing = false;
        guard.is_live = false;
        guard.is_paused = false;
        guard.start_instant = None;
        guard.seek_offset_secs = 0.0;
        guard.pause_started = None;
        guard.total_paused = Duration::ZERO;
        guard.current_file = None;
        guard.current_loudness_lufs = None;
        if let Some(mut child) = guard.child.take() {
            let _ = child.kill();
            let _ = child.wait();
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
        self.play_with_loudness(&file_path, target_time, current_loudness)
    }

    pub fn toggle_pause(&self) -> bool {
        let mut guard = self.inner.lock().expect("player lock poisoned");
        guard.is_paused = !guard.is_paused;
        if guard.is_paused {
            guard.pause_started = Some(Instant::now());
        } else if let Some(started) = guard.pause_started.take() {
            guard.total_paused += started.elapsed();
        }
        guard.is_paused
    }

    pub fn get_elapsed(&self) -> f64 {
        let guard = self.inner.lock().expect("player lock poisoned");
        if !guard.is_playing {
            return 0.0;
        }
        let Some(started) = guard.start_instant else {
            return 0.0;
        };
        let mut paused = guard.total_paused;
        if guard.is_paused {
            if let Some(pause_start) = guard.pause_started {
                paused += pause_start.elapsed();
            }
        }
        let active = started.elapsed().saturating_sub(paused);
        (active.as_secs_f64() + guard.seek_offset_secs).max(0.0)
    }

    pub fn set_volume(&self, volume: f32) {
        let mut guard = self.inner.lock().expect("player lock poisoned");
        guard.volume = volume.clamp(0.0, 1.0);
    }

    pub fn get_status(&self) -> PlayerStatus {
        let elapsed = self.get_elapsed();
        let mixer_status = self.mixer.status();
        let guard = self.inner.lock().expect("player lock poisoned");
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
        }
    }

    fn vban_emitter(&self, generation: u64, source: String, start_time: f64, is_live: bool) {
        let ffmpeg_bin = if self.ffmpeg_path.is_empty() {
            "ffmpeg"
        } else {
            &self.ffmpeg_path
        };

        let mut cmd = Command::new(ffmpeg_bin);
        if is_live {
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
                    self.mark_finished_if_current(generation);
                    return;
                }
            }
        } else {
            if start_time > 0.0 {
                cmd.args([
                    "-fflags",
                    "+fastseek",
                    "-noaccurate_seek",
                    "-ss",
                    &start_time.to_string(),
                ]);
            }
            // Decode at pipe-backpressure speed; `VbanPacer` handles real-time pacing
            // cleanly across pause/resume without `ffmpeg -re` clock backlog bursts.
            cmd.args(["-i", &source]);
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
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(err) => {
                error!("Failed to start ffmpeg: {err}");
                self.mark_finished_if_current(generation);
                return;
            }
        };

        let Some(mut stdout) = child.stdout.take() else {
            let _ = child.kill();
            self.mark_finished_if_current(generation);
            return;
        };

        {
            let mut guard = self.inner.lock().expect("player lock poisoned");
            if guard.generation != generation || !guard.is_playing {
                let _ = child.kill();
                let _ = child.wait();
                return;
            }
            guard.child = Some(child);
        }

        let Ok(sock) = UdpSocket::bind("0.0.0.0:0") else {
            self.cleanup_child_if_current(generation);
            return;
        };

        let mut frame_counter: u32 = 0;
        let mut pcm_buf = vec![0u8; PCM_FRAME_BYTES];
        let mut packet = vec![0u8; 28 + PCM_FRAME_BYTES];
        let mut pacer = VbanPacer::new();
        let mut cached_route_version: u64 = 0;
        let mut cached_destinations: Vec<(IpAddr, String)> = Vec::new();

        loop {
            let (should_continue, is_paused) = {
                let guard = self.inner.lock().expect("player lock poisoned");
                (
                    guard.generation == generation && guard.is_playing,
                    guard.is_paused,
                )
            };

            if !should_continue {
                break;
            }
            if is_paused {
                pacer.reset();
                std::thread::sleep(Duration::from_millis(20));
                continue;
            }

            let bytes_read = match read_up_to(&mut stdout, &mut pcm_buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(_) => break,
            };

            // Re-check playback state in case stop/pause occurred while reading from ffmpeg.
            let total_linear_gain = loop {
                let (still_playing, paused_now, vol_now, norm_gain) = {
                    let guard = self.inner.lock().expect("player lock poisoned");
                    let norm = if guard.loudness_normalize {
                        loudness_gain_linear(guard.current_loudness_lufs, guard.loudness_target_lufs)
                    } else {
                        1.0
                    };
                    (
                        guard.generation == generation && guard.is_playing,
                        guard.is_paused,
                        guard.volume,
                        norm,
                    )
                };
                if !still_playing {
                    self.cleanup_child_if_current(generation);
                    return;
                }
                if !paused_now {
                    break vol_now.clamp(0.0, 1.0).powi(2) * norm_gain;
                }
                pacer.reset();
                std::thread::sleep(Duration::from_millis(20));
            };

            if bytes_read < PCM_FRAME_BYTES {
                pcm_buf[bytes_read..].fill(0);
            }

            if (total_linear_gain - 1.0).abs() > f32::EPSILON {
                apply_linear_gain_s16le(&mut pcm_buf, total_linear_gain);
            }

            // Apply smooth DJ voice auto-ducking and optional DJ talk-over mixing
            self.mixer.process_music_frame(&mut pcm_buf, FRAME_DURATION_MS);

            let wait = pacer.next_wait(Instant::now());
            if !wait.is_zero() {
                std::thread::sleep(wait);
            }

            let current_version = self.vban_engine.routes_version();
            if current_version != cached_route_version {
                cached_destinations = self.collect_active_destinations();
                cached_route_version = current_version;
            }

            for (ip, stream_name) in &cached_destinations {
                let header = build_vban_header(3, 255, 1, 1, stream_name, frame_counter);
                packet[..28].copy_from_slice(&header);
                packet[28..].copy_from_slice(&pcm_buf);
                let _ = sock.send_to(&packet, SocketAddr::new(*ip, self.udp_port));
            }

            frame_counter = frame_counter.wrapping_add(1);
        }

        self.cleanup_child_if_current(generation);
    }

    fn collect_active_destinations(&self) -> Vec<(IpAddr, String)> {
        if !self.music_dest_ips.is_empty() {
            return self
                .music_dest_ips
                .iter()
                .map(|ip| (*ip, self.music_stream_name.clone()))
                .collect();
        }

        let routes = self.vban_engine.get_routes();
        let mut active = HashSet::new();
        for (route_key, dest_list) in routes {
            let Some((_, source_stream)) = route_key.rsplit_once("::") else {
                continue;
            };
            for dest in dest_list {
                if !dest.active {
                    continue;
                }
                let matches_music_bus = source_stream == self.music_stream_name
                    || dest.new_name == self.music_stream_name;
                if !matches_music_bus {
                    continue;
                }
                if let Ok(ip) = dest.dest_ip.parse::<IpAddr>() {
                    let target_stream = if dest.new_name.trim().is_empty() {
                        self.music_stream_name.clone()
                    } else {
                        dest.new_name
                    };
                    active.insert((ip, target_stream));
                }
            }
        }
        if active.is_empty() {
            active.insert((
                IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
                self.music_stream_name.clone(),
            ));
        }
        active.into_iter().collect()
    }

    fn mark_finished_if_current(&self, generation: u64) {
        let should_notify = {
            let mut guard = self.inner.lock().expect("player lock poisoned");
            if guard.generation == generation && guard.is_playing {
                guard.is_playing = false;
                guard.current_file = None;
                true
            } else {
                false
            }
        };
        if should_notify {
            let _ = self.finished_tx.send(PlaybackFinished { generation });
        }
    }

    fn cleanup_child_if_current(&self, generation: u64) {
        let should_notify = {
            let mut guard = self.inner.lock().expect("player lock poisoned");
            if guard.generation == generation && guard.is_playing {
                if let Some(mut child) = guard.child.take() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
                guard.is_playing = false;
                guard.current_file = None;
                info!("Playback finished.");
                true
            } else {
                false
            }
        };
        if should_notify {
            let _ = self.finished_tx.send(PlaybackFinished { generation });
        }
    }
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
pub fn scale_pcm_s16le(pcm: &mut [u8], volume: f32) {
    let factor = volume.clamp(0.0, 1.0).powi(2);
    for chunk in pcm.chunks_exact_mut(2) {
        let sample = i16::from_le_bytes([chunk[0], chunk[1]]);
        let scaled = (sample as f32 * factor).round();
        let clamped = scaled.clamp(i16::MIN as f32, i16::MAX as f32) as i16;
        chunk.copy_from_slice(&clamped.to_le_bytes());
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

        player.set_volume(1.5);
        assert_eq!(player.get_status().volume, 1.0);
        player.set_volume(-0.2);
        assert_eq!(player.get_status().volume, 0.0);

        player.set_loudness_normalization(false, -16.0);
        assert!(!player.get_status().loudness_normalize);
        player.set_loudness_normalization(true, -14.0);
        assert!(player.get_status().loudness_normalize);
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
        // Add an unrelated mic route and a matching music route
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
            vec![("192.168.1.50".parse::<IpAddr>().unwrap(), "VRMusic".to_string())]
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
            vec![("192.168.1.60".parse::<IpAddr>().unwrap(), "MusicBus".to_string())]
        );

        // 3. No matching route falls back to localhost with configured stream name
        let fallback_player = AudioPlayer::new(
            engine,
            "ffmpeg".to_string(),
            "ffprobe".to_string(),
            "yt-dlp".to_string(),
            6980,
            vec![],
        )
        .with_music_output("OtherBus".to_string(), vec![]);
        assert_eq!(
            fallback_player.collect_active_destinations(),
            vec![("127.0.0.1".parse::<IpAddr>().unwrap(), "OtherBus".to_string())]
        );
    }
}
