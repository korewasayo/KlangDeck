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
use tracing::{error, info};

use crate::audio::downloader::extract_media_url;
use crate::security::file_validator::extract_mp3_metadata;
use crate::vban_engine::{build_vban_header, VbanEngine};

const PCM_FRAME_BYTES: usize = 1024;

#[derive(Debug, Clone, Serialize)]
pub struct PlayerStatus {
    pub is_playing: bool,
    pub is_paused: bool,
    pub is_live: bool,
    pub volume: f32,
    pub duration: f64,
    pub elapsed: f64,
    pub current_file: Option<String>,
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
        Self {
            inner: Arc::new(Mutex::new(PlayerInner::default())),
            vban_engine,
            ffmpeg_path,
            ffprobe_path,
            ytdlp_path,
            udp_port,
            downloader_proxies,
        }
    }

    pub fn play(&self, file_path: &str, start_time: f64) -> bool {
        let path = Path::new(file_path);
        if !path.exists() {
            error!("Audio file not found: {file_path}");
            return false;
        }

        self.stop();

        let duration = if start_time == 0.0 {
            extract_mp3_metadata(&self.ffprobe_path, path).duration
        } else {
            self.inner.lock().expect("player lock poisoned").duration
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
        if let Some(mut child) = guard.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    pub fn seek(&self, target_time: f64) -> bool {
        let (current_file, duration) = {
            let guard = self.inner.lock().expect("player lock poisoned");
            (guard.current_file.clone(), guard.duration)
        };
        let Some(file_path) = current_file else {
            return false;
        };
        if target_time < 0.0 || target_time > duration {
            return false;
        }
        self.play(&file_path, target_time)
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
        let guard = self.inner.lock().expect("player lock poisoned");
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
            cmd.args(["-re", "-i", &source]);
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

        loop {
            let (should_continue, is_paused, volume) = {
                let guard = self.inner.lock().expect("player lock poisoned");
                (
                    guard.generation == generation && guard.is_playing,
                    guard.is_paused,
                    guard.volume,
                )
            };

            if !should_continue {
                break;
            }
            if is_paused {
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }

            let bytes_read = match read_up_to(&mut stdout, &mut pcm_buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(_) => break,
            };

            if bytes_read < PCM_FRAME_BYTES {
                pcm_buf[bytes_read..].fill(0);
            }

            if (volume - 1.0).abs() > f32::EPSILON {
                scale_pcm_s16le(&mut pcm_buf, volume);
            }

            let destinations = self.collect_active_destinations();
            for (dest_ip, stream_name) in destinations {
                let Ok(ip) = dest_ip.parse::<IpAddr>() else {
                    continue;
                };
                let header = build_vban_header(3, 255, 1, 1, &stream_name, frame_counter);
                packet[..28].copy_from_slice(&header);
                packet[28..].copy_from_slice(&pcm_buf);
                let _ = sock.send_to(&packet, SocketAddr::new(ip, self.udp_port));
            }

            frame_counter = frame_counter.wrapping_add(1);
        }

        self.cleanup_child_if_current(generation);
    }

    fn collect_active_destinations(&self) -> HashSet<(String, String)> {
        let routes = self.vban_engine.get_routes();
        let mut active = HashSet::new();
        for (route_key, dest_list) in routes {
            let Some((_, stream_name)) = route_key.split_once("::") else {
                continue;
            };
            for dest in dest_list {
                if dest.active {
                    active.insert((dest.dest_ip, stream_name.to_string()));
                }
            }
        }
        if active.is_empty() {
            active.insert(("127.0.0.1".to_string(), "CableAS1".to_string()));
        }
        active
    }

    fn mark_finished_if_current(&self, generation: u64) {
        let mut guard = self.inner.lock().expect("player lock poisoned");
        if guard.generation == generation {
            guard.is_playing = false;
            guard.current_file = None;
        }
    }

    fn cleanup_child_if_current(&self, generation: u64) {
        let mut guard = self.inner.lock().expect("player lock poisoned");
        if guard.generation == generation {
            if let Some(mut child) = guard.child.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
            guard.is_playing = false;
            guard.current_file = None;
            info!("Playback finished.");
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
    }
}
