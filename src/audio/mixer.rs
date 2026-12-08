//! Real-time audio mixer with smooth DJ voice auto-ducking and talk-over/overlay mixing.
//!
//! Shared between `AudioPlayer` (music playback thread) and `routes_dj` (DJ mic WebSocket):
//! - Tracks DJ microphone RMS level in dBFS and smoothly attenuates music playback
//!   (attack / hold / release envelope with per-sample gain interpolation to avoid clicks).
//! - Optionally sums incoming DJ mic PCM directly into the music bus with soft limiting
//!   (`dj_mix_into_music`), enabling single-stream talk-over setups.

use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::audio::loudness::soft_limit_to_i16;

/// 48 kHz * 2 channels * 0.20 s = 19,200 i16 samples max latency buffer for DJ talk-over.
const MAX_DJ_RING_SAMPLES: usize = 48_000 * 2 / 5;
const MAX_CONCURRENT_OVERLAYS: usize = 4;
const MAX_OVERLAY_SAMPLES: usize = 48_000 * 2 * 30;
const ATTACK_MS: f32 = 60.0;
const RELEASE_MS: f32 = 600.0;
const HOLD_DURATION: Duration = Duration::from_millis(350);

pub const MIN_DUCK_DB: f32 = -30.0;
pub const MAX_DUCK_DB: f32 = 0.0;
pub const MIN_THRESHOLD_DB: f32 = -60.0;
pub const MAX_THRESHOLD_DB: f32 = -6.0;
pub const MIN_EQ_DB: f32 = -12.0;
pub const MAX_EQ_DB: f32 = 12.0;
pub const MIN_LIMITER_CEILING_DB: f32 = -6.0;
pub const MAX_LIMITER_CEILING_DB: f32 = -0.1;

const SAMPLE_RATE_F64: f64 = 48_000.0;
const EQ_LOW_FREQ_HZ: f64 = 120.0;
const EQ_MID_FREQ_HZ: f64 = 1000.0;
const EQ_HIGH_FREQ_HZ: f64 = 8000.0;
const LIMITER_RELEASE_SECS: f32 = 0.120;
const METER_STALE_MS: u64 = 350;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MixerConfig {
    pub auto_duck_enabled: bool,
    pub auto_duck_db: f32,
    pub auto_duck_threshold_db: f32,
    pub dj_mix_into_music: bool,
    #[serde(default)]
    pub eq_enabled: bool,
    #[serde(default)]
    pub eq_low_db: f32,
    #[serde(default)]
    pub eq_mid_db: f32,
    #[serde(default)]
    pub eq_high_db: f32,
    #[serde(default = "default_limiter_enabled")]
    pub limiter_enabled: bool,
    #[serde(default = "default_limiter_ceiling_db")]
    pub limiter_ceiling_db: f32,
}

fn default_limiter_enabled() -> bool {
    true
}

fn default_limiter_ceiling_db() -> f32 {
    -0.5
}

impl Default for MixerConfig {
    fn default() -> Self {
        Self {
            auto_duck_enabled: true,
            auto_duck_db: -12.0,
            auto_duck_threshold_db: -36.0,
            dj_mix_into_music: false,
            eq_enabled: false,
            eq_low_db: 0.0,
            eq_mid_db: 0.0,
            eq_high_db: 0.0,
            limiter_enabled: true,
            limiter_ceiling_db: -0.5,
        }
    }
}

impl MixerConfig {
    pub fn clamped(mut self) -> Self {
        self.auto_duck_db = if self.auto_duck_db.is_finite() {
            self.auto_duck_db.clamp(MIN_DUCK_DB, MAX_DUCK_DB)
        } else {
            -12.0
        };
        self.auto_duck_threshold_db = if self.auto_duck_threshold_db.is_finite() {
            self.auto_duck_threshold_db
                .clamp(MIN_THRESHOLD_DB, MAX_THRESHOLD_DB)
        } else {
            -36.0
        };
        self.eq_low_db = if self.eq_low_db.is_finite() {
            self.eq_low_db.clamp(MIN_EQ_DB, MAX_EQ_DB)
        } else {
            0.0
        };
        self.eq_mid_db = if self.eq_mid_db.is_finite() {
            self.eq_mid_db.clamp(MIN_EQ_DB, MAX_EQ_DB)
        } else {
            0.0
        };
        self.eq_high_db = if self.eq_high_db.is_finite() {
            self.eq_high_db.clamp(MIN_EQ_DB, MAX_EQ_DB)
        } else {
            0.0
        };
        self.limiter_ceiling_db = if self.limiter_ceiling_db.is_finite() {
            self.limiter_ceiling_db
                .clamp(MIN_LIMITER_CEILING_DB, MAX_LIMITER_CEILING_DB)
        } else {
            -0.5
        };
        self
    }

    pub fn eq_is_active(&self) -> bool {
        self.eq_enabled
            && (self.eq_low_db.abs() >= 0.05
                || self.eq_mid_db.abs() >= 0.05
                || self.eq_high_db.abs() >= 0.05)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct MixerStatus {
    pub auto_duck_enabled: bool,
    pub auto_duck_db: f32,
    pub auto_duck_threshold_db: f32,
    pub dj_mix_into_music: bool,
    pub ducking_active: bool,
    pub manual_talkover: bool,
    pub duck_gain: f32,
    pub eq_enabled: bool,
    pub eq_low_db: f32,
    pub eq_mid_db: f32,
    pub eq_high_db: f32,
    pub limiter_enabled: bool,
    pub limiter_ceiling_db: f32,
}

#[derive(Debug, Clone, Serialize)]
pub struct AudioMetersSnapshot {
    pub active: bool,
    pub left_rms_db: f32,
    pub right_rms_db: f32,
    pub left_peak_db: f32,
    pub right_peak_db: f32,
    pub limiter_gr_db: f32,
    pub duck_gain_db: f32,
    pub ducking_active: bool,
    pub manual_talkover: bool,
}

/// Stereo Direct Form II Transposed biquad filter in `f64` for click-free low-frequency precision.
#[derive(Debug, Clone)]
struct StereoBiquad {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    z1: [f64; 2],
    z2: [f64; 2],
}

impl StereoBiquad {
    fn unity() -> Self {
        Self {
            b0: 1.0,
            b1: 0.0,
            b2: 0.0,
            a1: 0.0,
            a2: 0.0,
            z1: [0.0; 2],
            z2: [0.0; 2],
        }
    }

    fn reset_state(&mut self) {
        self.z1 = [0.0; 2];
        self.z2 = [0.0; 2];
    }

    fn set_normalized(&mut self, b0: f64, b1: f64, b2: f64, a0: f64, a1: f64, a2: f64) {
        if a0.abs() < 1e-12 || !a0.is_finite() {
            self.b0 = 1.0;
            self.b1 = 0.0;
            self.b2 = 0.0;
            self.a1 = 0.0;
            self.a2 = 0.0;
            return;
        }
        self.b0 = b0 / a0;
        self.b1 = b1 / a0;
        self.b2 = b2 / a0;
        self.a1 = a1 / a0;
        self.a2 = a2 / a0;
    }

    fn configure_low_shelf(&mut self, freq_hz: f64, gain_db: f64) {
        if gain_db.abs() < 0.05 {
            self.set_normalized(1.0, 0.0, 0.0, 1.0, 0.0, 0.0);
            return;
        }
        let a = 10f64.powf(gain_db / 40.0);
        let w0 = 2.0 * std::f64::consts::PI * freq_hz / SAMPLE_RATE_F64;
        let cos_w0 = w0.cos();
        let sin_w0 = w0.sin();
        let alpha = sin_w0 * 0.5 * std::f64::consts::SQRT_2;
        let beta = 2.0 * a.sqrt() * alpha;
        let b0 = a * ((a + 1.0) - (a - 1.0) * cos_w0 + beta);
        let b1 = 2.0 * a * ((a - 1.0) - (a + 1.0) * cos_w0);
        let b2 = a * ((a + 1.0) - (a - 1.0) * cos_w0 - beta);
        let a0 = (a + 1.0) + (a - 1.0) * cos_w0 + beta;
        let a1 = -2.0 * ((a - 1.0) + (a + 1.0) * cos_w0);
        let a2 = (a + 1.0) + (a - 1.0) * cos_w0 - beta;
        self.set_normalized(b0, b1, b2, a0, a1, a2);
    }

    fn configure_peaking(&mut self, freq_hz: f64, q: f64, gain_db: f64) {
        if gain_db.abs() < 0.05 {
            self.set_normalized(1.0, 0.0, 0.0, 1.0, 0.0, 0.0);
            return;
        }
        let a = 10f64.powf(gain_db / 40.0);
        let w0 = 2.0 * std::f64::consts::PI * freq_hz / SAMPLE_RATE_F64;
        let cos_w0 = w0.cos();
        let sin_w0 = w0.sin();
        let alpha = sin_w0 / (2.0 * q);
        let b0 = 1.0 + alpha * a;
        let b1 = -2.0 * cos_w0;
        let b2 = 1.0 - alpha * a;
        let a0 = 1.0 + alpha / a;
        let a1 = -2.0 * cos_w0;
        let a2 = 1.0 - alpha / a;
        self.set_normalized(b0, b1, b2, a0, a1, a2);
    }

    fn configure_high_shelf(&mut self, freq_hz: f64, gain_db: f64) {
        if gain_db.abs() < 0.05 {
            self.set_normalized(1.0, 0.0, 0.0, 1.0, 0.0, 0.0);
            return;
        }
        let a = 10f64.powf(gain_db / 40.0);
        let w0 = 2.0 * std::f64::consts::PI * freq_hz / SAMPLE_RATE_F64;
        let cos_w0 = w0.cos();
        let sin_w0 = w0.sin();
        let alpha = sin_w0 * 0.5 * std::f64::consts::SQRT_2;
        let beta = 2.0 * a.sqrt() * alpha;
        let b0 = a * ((a + 1.0) + (a - 1.0) * cos_w0 + beta);
        let b1 = -2.0 * a * ((a - 1.0) + (a + 1.0) * cos_w0);
        let b2 = a * ((a + 1.0) + (a - 1.0) * cos_w0 - beta);
        let a0 = (a + 1.0) - (a - 1.0) * cos_w0 + beta;
        let a1 = 2.0 * ((a - 1.0) - (a + 1.0) * cos_w0);
        let a2 = (a + 1.0) - (a - 1.0) * cos_w0 - beta;
        self.set_normalized(b0, b1, b2, a0, a1, a2);
    }

    #[inline]
    fn process_sample(&mut self, ch: usize, input: f64) -> f64 {
        let y = self.b0 * input + self.z1[ch];
        self.z1[ch] = self.b1 * input - self.a1 * y + self.z2[ch];
        self.z2[ch] = self.b2 * input - self.a2 * y;
        if y.is_finite() {
            y
        } else {
            self.z1[ch] = 0.0;
            self.z2[ch] = 0.0;
            input
        }
    }
}

struct ThreeBandEq {
    low: StereoBiquad,
    mid: StereoBiquad,
    high: StereoBiquad,
}

impl ThreeBandEq {
    fn new(cfg: &MixerConfig) -> Self {
        let mut eq = Self {
            low: StereoBiquad::unity(),
            mid: StereoBiquad::unity(),
            high: StereoBiquad::unity(),
        };
        eq.reconfigure(cfg);
        eq
    }

    fn reconfigure(&mut self, cfg: &MixerConfig) {
        self.low.configure_low_shelf(EQ_LOW_FREQ_HZ, cfg.eq_low_db as f64);
        self.mid.configure_peaking(EQ_MID_FREQ_HZ, 1.0, cfg.eq_mid_db as f64);
        self.high.configure_high_shelf(EQ_HIGH_FREQ_HZ, cfg.eq_high_db as f64);
    }

    fn reset_state(&mut self) {
        self.low.reset_state();
        self.mid.reset_state();
        self.high.reset_state();
    }

    #[inline]
    fn process_sample(&mut self, ch: usize, input: f32) -> f32 {
        let x = input as f64;
        let y1 = self.low.process_sample(ch, x);
        let y2 = self.mid.process_sample(ch, y1);
        let y3 = self.high.process_sample(ch, y2);
        y3 as f32
    }
}

struct MeterState {
    left_rms_db: f32,
    right_rms_db: f32,
    left_peak_db: f32,
    right_peak_db: f32,
    limiter_gr_db: f32,
    last_updated: Option<Instant>,
}

impl Default for MeterState {
    fn default() -> Self {
        Self {
            left_rms_db: -120.0,
            right_rms_db: -120.0,
            left_peak_db: -120.0,
            right_peak_db: -120.0,
            limiter_gr_db: 0.0,
            last_updated: None,
        }
    }
}

#[inline]
fn linear_to_dbfs(val: f32) -> f32 {
    if !val.is_finite() || val <= 1e-6 {
        -120.0
    } else {
        (20.0 * val.log10()).clamp(-120.0, 0.0)
    }
}

#[inline]
fn float_to_i16_clamped(val: f32) -> i16 {
    if !val.is_finite() {
        return 0;
    }
    (val.clamp(-1.0, 1.0) * (i16::MAX as f32)).round() as i16
}

struct ActiveOverlay {
    samples: Vec<i16>,
    cursor: usize,
    gain: f32,
    duck_music: bool,
}

struct MixerInner {
    config: MixerConfig,
    current_duck_gain: f32,
    manual_talkover: bool,
    last_voice_active: Option<Instant>,
    last_dj_rms_db: f32,
    dj_ring: VecDeque<i16>,
    overlays: Vec<ActiveOverlay>,
    eq: ThreeBandEq,
    limiter_gain: f32,
    meters: MeterState,
}

#[derive(Clone)]
pub struct AudioMixer {
    inner: Arc<Mutex<MixerInner>>,
}

impl Default for AudioMixer {
    fn default() -> Self {
        Self::new(MixerConfig::default())
    }
}

impl AudioMixer {
    pub fn new(config: MixerConfig) -> Self {
        let clamped = config.clamped();
        let eq = ThreeBandEq::new(&clamped);
        Self {
            inner: Arc::new(Mutex::new(MixerInner {
                config: clamped,
                current_duck_gain: 1.0,
                manual_talkover: false,
                last_voice_active: None,
                last_dj_rms_db: -120.0,
                dj_ring: VecDeque::new(),
                overlays: Vec::new(),
                eq,
                limiter_gain: 1.0,
                meters: MeterState::default(),
            })),
        }
    }

    pub fn config(&self) -> MixerConfig {
        self.inner.lock().expect("mixer lock poisoned").config.clone()
    }

    pub fn set_config(&self, config: MixerConfig) -> MixerConfig {
        let clamped = config.clamped();
        let mut guard = self.inner.lock().expect("mixer lock poisoned");
        let was_eq_enabled = guard.config.eq_enabled;
        if !clamped.dj_mix_into_music {
            guard.dj_ring.clear();
        }
        if !clamped.limiter_enabled {
            guard.limiter_gain = 1.0;
        }
        guard.eq.reconfigure(&clamped);
        if !was_eq_enabled && clamped.eq_enabled {
            guard.eq.reset_state();
        }
        guard.config = clamped.clone();
        clamped
    }

    /// Latch or release manual DJ Talkover (smoothly ducks background music even before speech).
    #[allow(dead_code)]
    pub fn set_manual_talkover(&self, active: bool) -> bool {
        let mut guard = self.inner.lock().expect("mixer lock poisoned");
        guard.manual_talkover = active;
        guard.manual_talkover
    }

    #[allow(dead_code)]
    pub fn manual_talkover(&self) -> bool {
        self.inner
            .lock()
            .expect("mixer lock poisoned")
            .manual_talkover
    }

    pub fn status(&self) -> MixerStatus {
        let guard = self.inner.lock().expect("mixer lock poisoned");
        let overlay_ducking = guard.overlays.iter().any(|ov| ov.duck_music);
        let ducking_active = (guard.config.auto_duck_enabled
            || overlay_ducking
            || guard.manual_talkover)
            && guard.current_duck_gain < 0.99;
        MixerStatus {
            auto_duck_enabled: guard.config.auto_duck_enabled,
            auto_duck_db: guard.config.auto_duck_db,
            auto_duck_threshold_db: guard.config.auto_duck_threshold_db,
            dj_mix_into_music: guard.config.dj_mix_into_music,
            ducking_active,
            manual_talkover: guard.manual_talkover,
            duck_gain: guard.current_duck_gain,
            eq_enabled: guard.config.eq_enabled,
            eq_low_db: guard.config.eq_low_db,
            eq_mid_db: guard.config.eq_mid_db,
            eq_high_db: guard.config.eq_high_db,
            limiter_enabled: guard.config.limiter_enabled,
            limiter_ceiling_db: guard.config.limiter_ceiling_db,
        }
    }

    /// Snapshot live post-DSP stereo L/R RMS & Peak dBFS meters and Limiter gain reduction.
    /// Automatically decays to silence (`-120 dBFS`, `active: false`) when no frames have
    /// passed through the mixer within the last 350 ms.
    pub fn meters(&self) -> AudioMetersSnapshot {
        let guard = self.inner.lock().expect("mixer lock poisoned");
        let now = Instant::now();
        let active = guard
            .meters
            .last_updated
            .is_some_and(|ts| now.saturating_duration_since(ts) <= Duration::from_millis(METER_STALE_MS));
        let overlay_ducking = guard.overlays.iter().any(|ov| ov.duck_music);
        let ducking_active = (guard.config.auto_duck_enabled
            || overlay_ducking
            || guard.manual_talkover)
            && guard.current_duck_gain < 0.99;
        let duck_gain_db = linear_to_dbfs(guard.current_duck_gain);

        if active {
            AudioMetersSnapshot {
                active: true,
                left_rms_db: guard.meters.left_rms_db,
                right_rms_db: guard.meters.right_rms_db,
                left_peak_db: guard.meters.left_peak_db,
                right_peak_db: guard.meters.right_peak_db,
                limiter_gr_db: guard.meters.limiter_gr_db,
                duck_gain_db,
                ducking_active,
                manual_talkover: guard.manual_talkover,
            }
        } else {
            AudioMetersSnapshot {
                active: false,
                left_rms_db: -120.0,
                right_rms_db: -120.0,
                left_peak_db: -120.0,
                right_peak_db: -120.0,
                limiter_gr_db: 0.0,
                duck_gain_db: 0.0,
                ducking_active: false,
                manual_talkover: guard.manual_talkover,
            }
        }
    }

    /// Feed stereo `s16le` DJ microphone PCM into the voice detector and (when `queue_for_mix`
    /// is true and `dj_mix_into_music` is enabled) into the talk-over mixing ring buffer.
    ///
    /// Returns `true` if the frame was accepted into the music mix bus (so the caller can
    /// skip sending a duplicate separate VBAN stream).
    pub fn feed_dj_pcm(&self, pcm_s16le: &[u8], queue_for_mix: bool) -> bool {
        self.feed_dj_pcm_at(pcm_s16le, queue_for_mix, Instant::now())
    }

    pub fn feed_dj_pcm_at(&self, pcm_s16le: &[u8], queue_for_mix: bool, now: Instant) -> bool {
        let rms_db = compute_pcm_rms_db(pcm_s16le);
        let mut guard = self.inner.lock().expect("mixer lock poisoned");
        guard.last_dj_rms_db = rms_db;

        if rms_db >= guard.config.auto_duck_threshold_db {
            guard.last_voice_active = Some(now);
        }

        if queue_for_mix && guard.config.dj_mix_into_music {
            // Strictly enforce 4-byte stereo frame alignment so L/R channels can never swap.
            let aligned_bytes = pcm_s16le.len() - (pcm_s16le.len() % 4);
            let max_bytes = MAX_DJ_RING_SAMPLES * 2;
            let slice = if aligned_bytes > max_bytes {
                // Keep only the newest stereo-aligned frames within the latency cap.
                &pcm_s16le[aligned_bytes - max_bytes..aligned_bytes]
            } else {
                &pcm_s16le[..aligned_bytes]
            };
            let incoming_samples = slice.len() / 2;
            let total_after = guard.dj_ring.len() + incoming_samples;
            if total_after > MAX_DJ_RING_SAMPLES {
                let to_drop = (total_after - MAX_DJ_RING_SAMPLES).min(guard.dj_ring.len());
                // Maintain L/R stereo alignment by dropping an even number of samples.
                let aligned_drop = to_drop - (to_drop % 2);
                guard.dj_ring.drain(..aligned_drop);
            }
            for chunk in slice.as_chunks::<2>().0 {
                guard.dj_ring.push_back(i16::from_le_bytes(*chunk));
            }
            return true;
        }

        false
    }

    /// Reset buffered DJ audio and manual talkover on disconnect while allowing ducking to release smoothly.
    pub fn on_dj_disconnect(&self) {
        let mut guard = self.inner.lock().expect("mixer lock poisoned");
        guard.dj_ring.clear();
        guard.last_dj_rms_db = -120.0;
        guard.manual_talkover = false;
    }

    /// Queue a decoded stereo 48 kHz `s16le` soundboard/jingle clip (`Vec<i16>`)
    /// to be summed smoothly over the active music bus.
    #[cfg(test)]
    pub fn trigger_overlay_pcm(&self, samples: Vec<i16>, gain: f32) -> usize {
        self.trigger_overlay_pcm_with_duck(samples, gain, false)
    }

    /// Queue a decoded soundboard/jingle clip with optional smooth music auto-ducking
    /// for the exact duration of the overlay (ideal for Station IDs & scheduled jingles).
    pub fn trigger_overlay_pcm_with_duck(
        &self,
        mut samples: Vec<i16>,
        gain: f32,
        duck_music: bool,
    ) -> usize {
        if samples.len() < 2 {
            return 0;
        }
        // Maintain stereo L/R alignment and cap length to 30 seconds.
        let capped_len = samples.len().min(MAX_OVERLAY_SAMPLES) & !1;
        samples.truncate(capped_len);
        let safe_gain = if gain.is_finite() {
            gain.clamp(0.0, 2.0)
        } else {
            1.0
        };
        let mut guard = self.inner.lock().expect("mixer lock poisoned");
        if guard.overlays.len() >= MAX_CONCURRENT_OVERLAYS {
            guard.overlays.remove(0);
        }
        guard.overlays.push(ActiveOverlay {
            samples,
            cursor: 0,
            gain: safe_gain,
            duck_music,
        });
        guard.overlays.len()
    }

    /// Return the number of currently playing soundboard/jingle overlays.
    #[allow(dead_code)]
    pub fn active_overlay_count(&self) -> usize {
        self.inner.lock().expect("mixer lock poisoned").overlays.len()
    }

    /// Immediately silence and clear all active soundboard/jingle overlays.
    pub fn stop_all_overlays(&self) {
        self.inner
            .lock()
            .expect("mixer lock poisoned")
            .overlays
            .clear();
    }

    /// Apply smooth auto-ducking envelope and optional DJ talk-over mix to a stereo `s16le`
    /// music frame in-place.
    pub fn process_music_frame(&self, music_pcm: &mut [u8], frame_duration_ms: f32) -> f32 {
        self.process_music_frame_at(music_pcm, frame_duration_ms, Instant::now())
    }

    pub fn process_music_frame_at(
        &self,
        music_pcm: &mut [u8],
        frame_duration_ms: f32,
        now: Instant,
    ) -> f32 {
        let stereo_frames = music_pcm.len() / 4;
        if stereo_frames == 0 {
            return 1.0;
        }
        let sample_count = stereo_frames * 2;

        let inv_max = 1.0 / (i16::MAX as f32);
        let mut guard = self.inner.lock().expect("mixer lock poisoned");
        let prev_gain = guard.current_duck_gain;

        let overlay_ducking = guard.overlays.iter().any(|ov| ov.duck_music);
        let voice_active = (guard.config.auto_duck_enabled
            && guard
                .last_voice_active
                .is_some_and(|ts| now.saturating_duration_since(ts) <= HOLD_DURATION))
            || overlay_ducking
            || guard.manual_talkover;

        let effective_duck_db = if guard.manual_talkover && guard.config.auto_duck_db >= -1.0 {
            -12.0
        } else {
            guard.config.auto_duck_db
        };
        let duck_floor = 10f32.powf(effective_duck_db / 20.0).clamp(0.03, 1.0);
        let target = if voice_active { duck_floor } else { 1.0 };

        let next_gain = if (target - prev_gain).abs() <= 1e-4 {
            target
        } else if target < prev_gain {
            let step = ((1.0 - duck_floor).max(0.05)) * (frame_duration_ms / ATTACK_MS);
            (prev_gain - step).max(target)
        } else {
            let step = ((1.0 - duck_floor).max(0.05)) * (frame_duration_ms / RELEASE_MS);
            (prev_gain + step).min(target)
        };
        guard.current_duck_gain = next_gain;

        let dj_samples = if guard.config.dj_mix_into_music && !guard.dj_ring.is_empty() {
            let take = sample_count.min(guard.dj_ring.len());
            let aligned_take = take - (take % 2);
            guard.dj_ring.drain(..aligned_take).collect::<Vec<i16>>()
        } else {
            Vec::new()
        };

        let mut overlay_sum: Vec<f32> = Vec::new();
        if !guard.overlays.is_empty() {
            overlay_sum.resize(sample_count, 0.0);
            for ov in &mut guard.overlays {
                let avail = ov.samples.len().saturating_sub(ov.cursor);
                let take = sample_count.min(avail) & !1;
                for i in 0..take {
                    overlay_sum[i] += (ov.samples[ov.cursor + i] as f32 * inv_max) * ov.gain;
                }
                ov.cursor += take;
            }
            guard.overlays.retain(|ov| ov.cursor + 1 < ov.samples.len());
        }

        let eq_active = guard.config.eq_is_active();
        let limiter_enabled = guard.config.limiter_enabled;
        let limiter_ceiling = 10f32
            .powf(guard.config.limiter_ceiling_db / 20.0)
            .clamp(0.45, 0.995);
        let release_coeff = (-1.0 / (LIMITER_RELEASE_SECS * SAMPLE_RATE_F64 as f32)).exp();
        let needs_duck = (prev_gain - 1.0).abs() > 1e-4 || (next_gain - 1.0).abs() > 1e-4;
        let needs_dsp = needs_duck
            || !dj_samples.is_empty()
            || !overlay_sum.is_empty()
            || eq_active
            || limiter_enabled;

        let mut sum_sq_l = 0.0f64;
        let mut sum_sq_r = 0.0f64;
        let mut peak_l = 0.0f32;
        let mut peak_r = 0.0f32;
        let mut min_lim_gain = 1.0f32;

        if !needs_dsp {
            for frame_idx in 0..stereo_frames {
                let b_l = frame_idx * 4;
                let b_r = b_l + 2;
                let l = i16::from_le_bytes([music_pcm[b_l], music_pcm[b_l + 1]]) as f32 * inv_max;
                let r = i16::from_le_bytes([music_pcm[b_r], music_pcm[b_r + 1]]) as f32 * inv_max;
                sum_sq_l += (l as f64) * (l as f64);
                sum_sq_r += (r as f64) * (r as f64);
                peak_l = peak_l.max(l.abs());
                peak_r = peak_r.max(r.abs());
            }
        } else {
            let mut lim_gain = guard.limiter_gain;
            for frame_idx in 0..stereo_frames {
                let frac = if stereo_frames <= 1 {
                    1.0
                } else {
                    frame_idx as f32 / (stereo_frames - 1) as f32
                };
                let duck_gain = prev_gain + (next_gain - prev_gain) * frac;

                let s_idx_l = frame_idx * 2;
                let s_idx_r = s_idx_l + 1;
                let b_l = s_idx_l * 2;
                let b_r = s_idx_r * 2;

                let in_l = i16::from_le_bytes([music_pcm[b_l], music_pcm[b_l + 1]]) as f32 * inv_max;
                let in_r = i16::from_le_bytes([music_pcm[b_r], music_pcm[b_r + 1]]) as f32 * inv_max;

                let mut l = in_l * duck_gain;
                let mut r = in_r * duck_gain;

                if let Some(&dj_l) = dj_samples.get(s_idx_l) {
                    l += dj_l as f32 * inv_max;
                }
                if let Some(&dj_r) = dj_samples.get(s_idx_r) {
                    r += dj_r as f32 * inv_max;
                }
                if let Some(&ov_l) = overlay_sum.get(s_idx_l) {
                    l += ov_l;
                }
                if let Some(&ov_r) = overlay_sum.get(s_idx_r) {
                    r += ov_r;
                }

                if eq_active {
                    l = guard.eq.process_sample(0, l);
                    r = guard.eq.process_sample(1, r);
                }

                let (out_l_i16, out_r_i16) = if limiter_enabled {
                    let peak = l.abs().max(r.abs());
                    let desired = if peak > limiter_ceiling {
                        limiter_ceiling / peak
                    } else {
                        1.0
                    };
                    if desired < lim_gain {
                        lim_gain = desired;
                    } else {
                        lim_gain = desired + (lim_gain - desired) * release_coeff;
                    }
                    min_lim_gain = min_lim_gain.min(lim_gain);
                    l *= lim_gain;
                    r *= lim_gain;
                    (float_to_i16_clamped(l), float_to_i16_clamped(r))
                } else {
                    (soft_limit_to_i16(l), soft_limit_to_i16(r))
                };

                music_pcm[b_l..b_l + 2].copy_from_slice(&out_l_i16.to_le_bytes());
                music_pcm[b_r..b_r + 2].copy_from_slice(&out_r_i16.to_le_bytes());

                let ml = out_l_i16 as f32 * inv_max;
                let mr = out_r_i16 as f32 * inv_max;
                sum_sq_l += (ml as f64) * (ml as f64);
                sum_sq_r += (mr as f64) * (mr as f64);
                peak_l = peak_l.max(ml.abs());
                peak_r = peak_r.max(mr.abs());
            }
            guard.limiter_gain = lim_gain;
        }

        let inv_n = 1.0 / (stereo_frames as f64);
        guard.meters.left_rms_db = linear_to_dbfs((sum_sq_l * inv_n).sqrt() as f32);
        guard.meters.right_rms_db = linear_to_dbfs((sum_sq_r * inv_n).sqrt() as f32);
        guard.meters.left_peak_db = linear_to_dbfs(peak_l);
        guard.meters.right_peak_db = linear_to_dbfs(peak_r);
        guard.meters.limiter_gr_db = if limiter_enabled {
            linear_to_dbfs(min_lim_gain)
        } else {
            0.0
        };
        guard.meters.last_updated = Some(now);

        next_gain
    }
}

/// Compute equal-power crossfade `(outgoing_gain, incoming_gain)` for normalized progress `p` in `0.0..=1.0`.
///
/// Satisfies `outgoing_gain^2 + incoming_gain^2 == 1.0` to maintain constant perceived loudness
/// across the transition without a mid-fade volume dip.
#[inline]
pub fn equal_power_gains(progress: f32) -> (f32, f32) {
    let p = progress.clamp(0.0, 1.0);
    let angle = p * std::f32::consts::FRAC_PI_2;
    (angle.cos(), angle.sin())
}

/// Blend stereo `s16le` `outgoing` and `incoming` PCM frames into `out` using smooth per-frame
/// equal-power crossfade curves from `p_start` to `p_end` (both in `0.0..=1.0`) with soft limiting.
pub fn blend_crossfade_s16le(
    outgoing: &[u8],
    incoming: &[u8],
    p_start: f32,
    p_end: f32,
    out: &mut [u8],
) {
    let len = out.len().min(outgoing.len()).min(incoming.len());
    let sample_count = len / 2;
    let stereo_frames = sample_count / 2;
    if stereo_frames == 0 {
        return;
    }

    let inv_max = 1.0 / (i16::MAX as f32);
    for frame_idx in 0..stereo_frames {
        let frac = if stereo_frames <= 1 {
            1.0
        } else {
            frame_idx as f32 / (stereo_frames - 1) as f32
        };
        let progress = p_start + (p_end - p_start) * frac;
        let (out_gain, in_gain) = equal_power_gains(progress);

        for ch in 0..2 {
            let byte_idx = (frame_idx * 2 + ch) * 2;
            let s_out = i16::from_le_bytes([outgoing[byte_idx], outgoing[byte_idx + 1]]) as f32 * inv_max;
            let s_in = i16::from_le_bytes([incoming[byte_idx], incoming[byte_idx + 1]]) as f32 * inv_max;
            let mixed = s_out * out_gain + s_in * in_gain;
            let sample = soft_limit_to_i16(mixed);
            out[byte_idx..byte_idx + 2].copy_from_slice(&sample.to_le_bytes());
        }
    }
}

/// Compute RMS level in dBFS for `s16le` PCM bytes (`-120.0` dBFS for silence).
pub fn compute_pcm_rms_db(pcm_s16le: &[u8]) -> f32 {
    let mut sum_sq = 0.0f64;
    let mut count = 0usize;
    let inv_max = 1.0 / (i16::MAX as f64);

    for chunk in pcm_s16le.as_chunks::<2>().0 {
        let s = i16::from_le_bytes(*chunk) as f64 * inv_max;
        sum_sq += s * s;
        count += 1;
    }

    if count == 0 {
        return -120.0;
    }
    let rms = (sum_sq / count as f64).sqrt();
    if rms <= 1e-6 {
        -120.0
    } else {
        (20.0 * rms.log10()) as f32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_const_pcm(sample: i16, stereo_frames: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(stereo_frames * 4);
        for _ in 0..(stereo_frames * 2) {
            out.extend_from_slice(&sample.to_le_bytes());
        }
        out
    }

    #[test]
    fn auto_ducker_smoothly_attacks_holds_and_releases() {
        let mixer = AudioMixer::new(MixerConfig {
            auto_duck_enabled: true,
            auto_duck_db: -12.0,
            auto_duck_threshold_db: -36.0,
            dj_mix_into_music: false,
            ..MixerConfig::default()
        });

        let t0 = Instant::now();
        let loud_dj = make_const_pcm(12_000, 256); // ~ -8.7 dBFS > -36 dBFS
        assert!(compute_pcm_rms_db(&loud_dj) > -10.0);

        // Silent music baseline: no ducking before voice arrives
        let mut music = make_const_pcm(16_000, 256);
        let gain_idle = mixer.process_music_frame_at(&mut music, 5.333, t0);
        assert_eq!(gain_idle, 1.0);
        assert_eq!(i16::from_le_bytes([music[0], music[1]]), 16_000);

        // DJ starts speaking -> smooth attack over ~60 ms down to -12 dB (~0.251x)
        assert!(!mixer.feed_dj_pcm_at(&loud_dj, true, t0));
        let mut last_gain = 1.0;
        for step in 0..15 {
            let mut frame = make_const_pcm(16_000, 256);
            let now = t0 + Duration::from_millis(step * 5);
            last_gain = mixer.process_music_frame_at(&mut frame, 5.333, now);
        }
        let target_12db = 10f32.powf(-12.0 / 20.0);
        assert!(
            (last_gain - target_12db).abs() < 0.02,
            "expected duck gain near {target_12db}, got {last_gain}"
        );
        assert!(mixer.status().ducking_active);

        // Verify music amplitude is actually attenuated to ~25%
        let mut ducked_frame = make_const_pcm(16_000, 256);
        mixer.process_music_frame_at(&mut ducked_frame, 5.333, t0 + Duration::from_millis(100));
        let s = i16::from_le_bytes([ducked_frame[0], ducked_frame[1]]);
        assert!(
            (s - 4019).abs() < 80,
            "expected ~4019 (~-12 dB of 16000), got {s}"
        );

        // Within hold window (200 ms after last voice) -> remains ducked
        let mut hold_frame = make_const_pcm(16_000, 256);
        let hold_gain =
            mixer.process_music_frame_at(&mut hold_frame, 5.333, t0 + Duration::from_millis(200));
        assert!((hold_gain - target_12db).abs() < 0.02);

        // Past hold window (500 ms after voice) -> smoothly releases back to 1.0 over ~600 ms
        let mut released_gain = hold_gain;
        for step in 0..140 {
            let mut frame = make_const_pcm(16_000, 256);
            let now = t0 + Duration::from_millis(400 + step * 5);
            released_gain = mixer.process_music_frame_at(&mut frame, 5.333, now);
        }
        assert!(
            (released_gain - 1.0).abs() < 1e-3,
            "expected full release to 1.0, got {released_gain}"
        );
        assert!(!mixer.status().ducking_active);
    }

    #[test]
    fn dj_mix_into_music_sums_and_soft_limits_without_wraparound() {
        let mixer = AudioMixer::new(MixerConfig {
            auto_duck_enabled: false,
            auto_duck_db: -12.0,
            auto_duck_threshold_db: -36.0,
            dj_mix_into_music: true,
            limiter_enabled: false,
            ..MixerConfig::default()
        });

        let t0 = Instant::now();
        let dj = make_const_pcm(10_000, 256);
        assert!(mixer.feed_dj_pcm_at(&dj, true, t0));

        // Linear range: 5000 + 10000 = 15000
        let mut music = make_const_pcm(5_000, 256);
        mixer.process_music_frame_at(&mut music, 5.333, t0);
        let mixed = i16::from_le_bytes([music[0], music[1]]);
        assert!((mixed - 15_000).abs() <= 2, "expected ~15000, got {mixed}");

        // Hot sum: 28000 + 28000 soft-limits cleanly below i16::MAX without overflow wrap
        let hot_dj = make_const_pcm(28_000, 256);
        mixer.feed_dj_pcm_at(&hot_dj, true, t0);
        let mut hot_music = make_const_pcm(28_000, 256);
        mixer.process_music_frame_at(&mut hot_music, 5.333, t0);
        let hot_mixed = i16::from_le_bytes([hot_music[0], hot_music[1]]);
        assert!(hot_mixed > 31_000);

        // Disconnect flushes buffered DJ samples
        mixer.feed_dj_pcm_at(&dj, true, t0);
        mixer.on_dj_disconnect();
        let mut after_disc = make_const_pcm(5_000, 256);
        mixer.process_music_frame_at(&mut after_disc, 5.333, t0);
        assert_eq!(i16::from_le_bytes([after_disc[0], after_disc[1]]), 5_000);
    }

    #[test]
    fn equal_power_crossfade_preserves_constant_power_and_blends_smoothly() {
        for i in 0..=10 {
            let p = i as f32 / 10.0;
            let (out_g, in_g) = equal_power_gains(p);
            assert!(
                ((out_g * out_g + in_g * in_g) - 1.0).abs() < 1e-5,
                "constant power violated at p={p}: {out_g}^2 + {in_g}^2"
            );
        }

        let outgoing = make_const_pcm(10_000, 256);
        let incoming = make_const_pcm(20_000, 256);
        let mut blended = vec![0u8; 256 * 4];

        // At p=0 -> 100% outgoing; at p=1 -> 100% incoming
        blend_crossfade_s16le(&outgoing, &incoming, 0.0, 1.0, &mut blended);
        let first = i16::from_le_bytes([blended[0], blended[1]]);
        let last_idx = blended.len() - 4;
        let last = i16::from_le_bytes([blended[last_idx], blended[last_idx + 1]]);
        assert!((first - 10_000).abs() <= 2, "expected ~10000 at start, got {first}");
        assert!((last - 20_000).abs() <= 2, "expected ~20000 at end, got {last}");

        // Midpoint blend (0.5 -> cos=sin=0.7071): (10000 + 20000) * 0.7071 ≈ 21213
        blend_crossfade_s16le(&outgoing, &incoming, 0.5, 0.5, &mut blended);
        let mid = i16::from_le_bytes([blended[0], blended[1]]);
        assert!((mid - 21_213).abs() <= 5, "expected ~21213 at midpoint, got {mid}");
    }

    #[test]
    fn soundboard_overlays_mix_over_music_and_expire_cleanly() {
        let mixer = AudioMixer::new(MixerConfig {
            auto_duck_enabled: false,
            auto_duck_db: -12.0,
            auto_duck_threshold_db: -36.0,
            dj_mix_into_music: false,
            ..MixerConfig::default()
        });

        let clip = vec![8_000i16; 256 * 2]; // 1 VBAN frame (256 stereo samples)
        assert_eq!(mixer.trigger_overlay_pcm(clip, 0.5), 1);
        assert_eq!(mixer.active_overlay_count(), 1);

        let t0 = Instant::now();
        let mut music = make_const_pcm(6_000, 256);
        mixer.process_music_frame_at(&mut music, 5.333, t0);
        let mixed = i16::from_le_bytes([music[0], music[1]]);
        // 6000 + (8000 * 0.5) = 10000
        assert!((mixed - 10_000).abs() <= 3, "expected ~10000, got {mixed}");
        assert_eq!(mixer.active_overlay_count(), 0, "finished overlay should drop");

        // Cap concurrent overlays and support stop_all_overlays
        for _ in 0..6 {
            mixer.trigger_overlay_pcm(vec![1_000i16; 1024], 1.0);
        }
        assert_eq!(mixer.active_overlay_count(), MAX_CONCURRENT_OVERLAYS);
        mixer.stop_all_overlays();
        assert_eq!(mixer.active_overlay_count(), 0);
    }

    #[test]
    fn mixer_handles_short_buffers_and_preserves_stereo_alignment_and_ring_cap() {
        let mixer = AudioMixer::new(MixerConfig {
            auto_duck_enabled: true,
            auto_duck_db: -12.0,
            auto_duck_threshold_db: -36.0,
            dj_mix_into_music: true,
            ..MixerConfig::default()
        });
        let t0 = Instant::now();

        // 2-byte and 3-byte PCM slices must never panic out of bounds even when overlays/ducking are active
        mixer.trigger_overlay_pcm(vec![4_000i16; 64], 1.0);
        let mut two_bytes = [0u8; 2];
        let mut three_bytes = [0u8; 3];
        mixer.process_music_frame_at(&mut two_bytes, 5.333, t0);
        mixer.process_music_frame_at(&mut three_bytes, 5.333, t0);

        // Odd-sample (6-byte) and oversized (>MAX_DJ_RING_SAMPLES*2) DJ chunks stay stereo-aligned and capped
        let mut six_bytes = Vec::new();
        six_bytes.extend_from_slice(&1_000i16.to_le_bytes());
        six_bytes.extend_from_slice(&2_000i16.to_le_bytes());
        six_bytes.extend_from_slice(&9_999i16.to_le_bytes()); // trailing unpaired sample must be dropped
        assert!(mixer.feed_dj_pcm_at(&six_bytes, true, t0));
        {
            let guard = mixer.inner.lock().unwrap();
            assert_eq!(guard.dj_ring.len(), 2);
            assert_eq!(guard.dj_ring[0], 1_000);
            assert_eq!(guard.dj_ring[1], 2_000);
        }

        let oversized = vec![0u8; (MAX_DJ_RING_SAMPLES + 5_000) * 2];
        assert!(mixer.feed_dj_pcm_at(&oversized, true, t0));
        {
            let guard = mixer.inner.lock().unwrap();
            assert!(guard.dj_ring.len() <= MAX_DJ_RING_SAMPLES);
            assert_eq!(guard.dj_ring.len() % 2, 0);
        }
    }

    #[test]
    fn ducked_jingle_overlay_attenuates_music_and_releases_when_finished() {
        let mixer = AudioMixer::new(MixerConfig {
            auto_duck_enabled: false,
            auto_duck_db: -12.0,
            auto_duck_threshold_db: -36.0,
            dj_mix_into_music: false,
            ..MixerConfig::default()
        });
        let t0 = Instant::now();

        // Trigger a ducked jingle lasting ~20 frames (512 samples/frame * 20 = 10240 samples)
        mixer.trigger_overlay_pcm_with_duck(vec![1_000i16; 10_240], 1.0, true);
        let mut frame = vec![0u8; 1024]; // 256 stereo frames = 512 samples = ~5.333 ms
        let mut min_gain = 1.0f32;
        for i in 0..20 {
            let g = mixer.process_music_frame_at(
                &mut frame,
                5.333,
                t0 + Duration::from_millis((i * 5) as u64),
            );
            min_gain = min_gain.min(g);
        }
        assert!(
            min_gain < 0.35,
            "ducked jingle should smoothly attenuate music toward -12 dB (~0.25), got {min_gain}"
        );
        assert_eq!(mixer.active_overlay_count(), 0);

        // After the jingle finishes, music gain should smoothly release back to 1.0
        let mut released_gain = min_gain;
        for i in 0..140 {
            released_gain = mixer.process_music_frame_at(
                &mut frame,
                5.333,
                t0 + Duration::from_millis(120 + (i * 5) as u64),
            );
        }
        assert!(
            (released_gain - 1.0).abs() < 0.02,
            "music gain should recover to 1.0 after jingle ends, got {released_gain}"
        );
    }

    fn make_sine_pcm(freq_hz: f32, amp: f32, stereo_frames: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(stereo_frames * 4);
        for i in 0..stereo_frames {
            let phase = 2.0 * std::f32::consts::PI * freq_hz * (i as f32) / 48_000.0;
            let sample = (phase.sin() * amp * (i16::MAX as f32)).round() as i16;
            let bytes = sample.to_le_bytes();
            out.extend_from_slice(&bytes);
            out.extend_from_slice(&bytes);
        }
        out
    }

    #[test]
    fn three_band_eq_boosts_target_bands_and_peak_limiter_enforces_ceiling_with_vu_meters() {
        // 1. Low-shelf +9 dB boosts 60 Hz sine significantly while leaving 10 kHz almost unchanged
        let eq_mixer = AudioMixer::new(MixerConfig {
            auto_duck_enabled: false,
            eq_enabled: true,
            eq_low_db: 9.0,
            eq_mid_db: 0.0,
            eq_high_db: 0.0,
            limiter_enabled: false,
            ..MixerConfig::default()
        });
        let t0 = Instant::now();
        let mut bass = make_sine_pcm(60.0, 0.25, 2048);
        let bass_in_db = compute_pcm_rms_db(&bass);
        eq_mixer.process_music_frame_at(&mut bass, 42.667, t0);
        let bass_out_db = compute_pcm_rms_db(&bass[2048..]); // steady-state second half
        assert!(
            bass_out_db > bass_in_db + 5.5,
            "low shelf +9 dB should strongly boost 60 Hz ({bass_in_db:.2} -> {bass_out_db:.2})"
        );

        let mut treble = make_sine_pcm(10_000.0, 0.25, 2048);
        let treble_in_db = compute_pcm_rms_db(&treble);
        eq_mixer.process_music_frame_at(&mut treble, 42.667, t0);
        let treble_out_db = compute_pcm_rms_db(&treble[2048..]);
        assert!(
            (treble_out_db - treble_in_db).abs() < 1.0,
            "low shelf should leave 10 kHz flat ({treble_in_db:.2} -> {treble_out_db:.2})"
        );

        // 2. Peak limiter at -3.0 dBFS caps hot audio strictly at ceiling and reports negative GR + L/R VU meters
        let lim_mixer = AudioMixer::new(MixerConfig {
            auto_duck_enabled: false,
            eq_enabled: false,
            limiter_enabled: true,
            limiter_ceiling_db: -3.0,
            ..MixerConfig::default()
        });
        let ceiling_i16 = (10f32.powf(-3.0 / 20.0) * (i16::MAX as f32)).round() as i16 + 2;
        let mut hot = make_sine_pcm(440.0, 0.98, 512);
        lim_mixer.process_music_frame_at(&mut hot, 10.667, Instant::now());

        let max_abs = hot
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| i16::from_le_bytes(*c).saturating_abs())
            .max()
            .unwrap_or(0);
        assert!(
            max_abs <= ceiling_i16,
            "peak limiter at -3 dBFS must cap peaks <= {ceiling_i16}, got {max_abs}"
        );

        let meters = lim_mixer.meters();
        assert!(meters.active);
        assert!(meters.limiter_gr_db < -1.5, "expected negative GR dB, got {}", meters.limiter_gr_db);
        assert!(meters.left_peak_db <= -2.8 && meters.left_peak_db >= -3.5);
        assert!((meters.left_rms_db - meters.right_rms_db).abs() < 0.1);
    }

    #[test]
    fn manual_talkover_ducks_smoothly_and_resets_on_dj_disconnect() {
        // Even with auto_duck_enabled = false, explicit manual talkover ducks background music.
        let mixer = AudioMixer::new(MixerConfig {
            auto_duck_enabled: false,
            auto_duck_db: -12.0,
            limiter_enabled: false,
            ..MixerConfig::default()
        });
        assert!(!mixer.manual_talkover());
        assert!(mixer.set_manual_talkover(true));

        let t0 = Instant::now();
        let mut gain = 1.0;
        for step in 0..20 {
            let mut frame = make_sine_pcm(440.0, 0.5, 256);
            gain = mixer.process_music_frame_at(&mut frame, 10.0, t0 + Duration::from_millis(step * 10));
        }
        assert!(gain < 0.35, "manual talkover should duck music toward -12 dB (~0.25), got {gain}");
        assert!(mixer.status().ducking_active);
        assert!(mixer.meters().manual_talkover);

        // Disconnecting DJ clears manual_talkover and lets music release smoothly back to 1.0.
        mixer.on_dj_disconnect();
        assert!(!mixer.manual_talkover());
        for step in 0..80 {
            let mut frame = make_sine_pcm(440.0, 0.5, 256);
            gain = mixer.process_music_frame_at(
                &mut frame,
                10.0,
                t0 + Duration::from_millis(300 + step * 10),
            );
        }
        assert!((gain - 1.0).abs() < 0.02, "music should release back to 1.0, got {gain}");
    }
}
