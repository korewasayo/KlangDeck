//! Shared HTTP Listen-Along MP3 stream hub fed from `AudioPlayer`'s real-time PCM tap.
//!
//! Runs at most ONE shared `ffmpeg` MP3 encoder lazily while at least one HTTP listener
//! is connected, emitting silence frames between tracks so clients stay continuously
//! connected across track transitions, crossfades, DJ talk-over, and soundboard SFX.

use serde::Serialize;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::broadcast;
use tracing::{info, warn};

use crate::audio::player::AudioPlayer;

pub const MAX_LISTEN_ALONG_LISTENERS: usize = 64;
const SILENCE_FRAME: [u8; 1024] = [0u8; 1024];
const FRAME_INTERVAL: Duration = Duration::from_micros(5333);
const IDLE_GRACE_PERIOD: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Serialize)]
pub struct LiveStreamStatus {
    pub listeners: usize,
    pub max_listeners: usize,
    pub encoder_active: bool,
    pub stream_url: &'static str,
}

/// RAII subscription holding a listener slot and receiving live encoded MP3 chunks.
pub struct LiveStreamSubscription {
    pub rx: broadcast::Receiver<Vec<u8>>,
    listeners: Arc<AtomicUsize>,
}

impl Drop for LiveStreamSubscription {
    fn drop(&mut self) {
        self.listeners.fetch_sub(1, Ordering::AcqRel);
    }
}

pub struct LiveStreamHub {
    ffmpeg_path: String,
    player: AudioPlayer,
    mp3_tx: broadcast::Sender<Vec<u8>>,
    listeners: Arc<AtomicUsize>,
    encoder_running: Arc<AtomicBool>,
    max_listeners: usize,
}

impl LiveStreamHub {
    pub fn new(ffmpeg_path: String, player: AudioPlayer) -> Self {
        let (mp3_tx, _) = broadcast::channel(64);
        Self {
            ffmpeg_path,
            player,
            mp3_tx,
            listeners: Arc::new(AtomicUsize::new(0)),
            encoder_running: Arc::new(AtomicBool::new(false)),
            max_listeners: MAX_LISTEN_ALONG_LISTENERS,
        }
    }

    pub fn listener_count(&self) -> usize {
        self.listeners.load(Ordering::Acquire)
    }

    pub fn status(&self) -> LiveStreamStatus {
        LiveStreamStatus {
            listeners: self.listener_count(),
            max_listeners: self.max_listeners,
            encoder_active: self.encoder_running.load(Ordering::Acquire),
            stream_url: "/api/stream/live.mp3",
        }
    }

    /// Subscribe a new HTTP listener, lazily starting the shared MP3 encoder task if idle.
    pub fn subscribe(self: &Arc<Self>) -> Result<LiveStreamSubscription, String> {
        loop {
            let cur = self.listeners.load(Ordering::Acquire);
            if cur >= self.max_listeners {
                return Err("Listen-Along stream listener limit reached.".to_string());
            }
            if self
                .listeners
                .compare_exchange(cur, cur + 1, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                break;
            }
        }

        let rx = self.mp3_tx.subscribe();
        self.ensure_encoder_started();

        Ok(LiveStreamSubscription {
            rx,
            listeners: Arc::clone(&self.listeners),
        })
    }

    fn ensure_encoder_started(self: &Arc<Self>) {
        if self
            .encoder_running
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }

        let hub = Arc::clone(self);
        tokio::spawn(async move {
            hub.run_encoder_loop().await;
            hub.encoder_running.store(false, Ordering::Release);
            // Re-check in case a listener arrived during teardown
            if hub.listeners.load(Ordering::Acquire) > 0 {
                hub.ensure_encoder_started();
            }
        });
    }

    async fn run_encoder_loop(&self) {
        let mut cmd = build_mp3_encoder_cmd(&self.ffmpeg_path);
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(err) => {
                warn!("Listen-Along MP3 encoder failed to start ({}): {err}", self.ffmpeg_path);
                return;
            }
        };

        let (Some(mut stdin), Some(mut stdout)) = (child.stdin.take(), child.stdout.take()) else {
            let _ = child.kill().await;
            return;
        };

        info!("📻 Started shared HTTP Listen-Along MP3 encoder.");

        let mp3_tx = self.mp3_tx.clone();
        let reader_handle = tokio::spawn(async move {
            let mut buf = [0u8; 4096];
            loop {
                match stdout.read(&mut buf).await {
                    Ok(0) => break,
                    Ok(n) => {
                        let _ = mp3_tx.send(buf[..n].to_vec());
                    }
                    Err(_) => break,
                }
            }
        });

        let mut pcm_rx = self.player.subscribe_pcm_tap();
        let mut idle_since: Option<tokio::time::Instant> = None;

        loop {
            if self.listeners.load(Ordering::Acquire) == 0 {
                let started_idle = *idle_since.get_or_insert_with(tokio::time::Instant::now);
                if started_idle.elapsed() >= IDLE_GRACE_PERIOD {
                    break;
                }
            } else {
                idle_since = None;
            }

            let frame_res = tokio::time::timeout(FRAME_INTERVAL, pcm_rx.recv()).await;
            let write_res = match frame_res {
                Ok(Ok(pcm)) if !pcm.is_empty() => stdin.write_all(&pcm).await,
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
                Ok(Err(broadcast::error::RecvError::Closed)) => break,
                Ok(Ok(_)) | Err(_) => stdin.write_all(&SILENCE_FRAME).await,
            };
            if write_res.is_err() {
                break;
            }
        }

        drop(stdin);
        reader_handle.abort();
        let _ = child.kill().await;
        info!("📻 Stopped shared HTTP Listen-Along MP3 encoder (no active listeners).");
    }
}

pub fn build_mp3_encoder_cmd(ffmpeg_path: &str) -> Command {
    let mut cmd = Command::new(ffmpeg_path);
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-f",
        "s16le",
        "-ar",
        "48000",
        "-ac",
        "2",
        "-i",
        "pipe:0",
        "-f",
        "mp3",
        "-codec:a",
        "libmp3lame",
        "-b:a",
        "192k",
        "-flush_packets",
        "1",
        "pipe:1",
    ])
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::null())
    .kill_on_drop(true);
    cmd
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vban_engine::VbanEngine;

    #[test]
    fn mp3_encoder_command_uses_expected_flags_and_pipes() {
        let cmd = build_mp3_encoder_cmd("ffmpeg");
        let args: Vec<String> = cmd
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(args.contains(&"s16le".to_string()));
        assert!(args.contains(&"48000".to_string()));
        assert!(args.contains(&"mp3".to_string()));
        assert!(args.contains(&"192k".to_string()));
        assert!(args.contains(&"pipe:0".to_string()));
        assert!(args.contains(&"pipe:1".to_string()));
    }

    #[tokio::test]
    async fn live_stream_hub_tracks_and_enforces_listener_capacity() {
        let dir = tempfile::tempdir().unwrap();
        let vban = Arc::new(VbanEngine::new(dir.path().join("vban_config.json")));
        let player = AudioPlayer::new(
            vban,
            "nonexistent-ffmpeg-bin".to_string(),
            "ffprobe".to_string(),
            "yt-dlp".to_string(),
            6980,
            vec![],
        );
        let mut hub_raw = LiveStreamHub::new("nonexistent-ffmpeg-bin".to_string(), player);
        hub_raw.max_listeners = 2;
        let hub = Arc::new(hub_raw);

        assert_eq!(hub.listener_count(), 0);
        let sub1 = hub.subscribe().unwrap();
        let sub2 = hub.subscribe().unwrap();
        assert_eq!(hub.listener_count(), 2);
        assert!(hub.subscribe().is_err(), "third listener should exceed cap");

        drop(sub1);
        assert_eq!(hub.listener_count(), 1);
        drop(sub2);
        assert_eq!(hub.listener_count(), 0);
    }
}
