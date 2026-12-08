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

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MixerConfig {
    pub auto_duck_enabled: bool,
    pub auto_duck_db: f32,
    pub auto_duck_threshold_db: f32,
    pub dj_mix_into_music: bool,
}

impl Default for MixerConfig {
    fn default() -> Self {
        Self {
            auto_duck_enabled: true,
            auto_duck_db: -12.0,
            auto_duck_threshold_db: -36.0,
            dj_mix_into_music: false,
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
        self
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct MixerStatus {
    pub auto_duck_enabled: bool,
    pub auto_duck_db: f32,
    pub auto_duck_threshold_db: f32,
    pub dj_mix_into_music: bool,
    pub ducking_active: bool,
    pub duck_gain: f32,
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
    last_voice_active: Option<Instant>,
    last_dj_rms_db: f32,
    dj_ring: VecDeque<i16>,
    overlays: Vec<ActiveOverlay>,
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
        Self {
            inner: Arc::new(Mutex::new(MixerInner {
                config: config.clamped(),
                current_duck_gain: 1.0,
                last_voice_active: None,
                last_dj_rms_db: -120.0,
                dj_ring: VecDeque::new(),
                overlays: Vec::new(),
            })),
        }
    }

    pub fn config(&self) -> MixerConfig {
        self.inner.lock().expect("mixer lock poisoned").config.clone()
    }

    pub fn set_config(&self, config: MixerConfig) -> MixerConfig {
        let clamped = config.clamped();
        let mut guard = self.inner.lock().expect("mixer lock poisoned");
        if !clamped.dj_mix_into_music {
            guard.dj_ring.clear();
        }
        guard.config = clamped.clone();
        clamped
    }

    pub fn status(&self) -> MixerStatus {
        let guard = self.inner.lock().expect("mixer lock poisoned");
        let overlay_ducking = guard.overlays.iter().any(|ov| ov.duck_music);
        let ducking_active =
            (guard.config.auto_duck_enabled || overlay_ducking) && guard.current_duck_gain < 0.99;
        MixerStatus {
            auto_duck_enabled: guard.config.auto_duck_enabled,
            auto_duck_db: guard.config.auto_duck_db,
            auto_duck_threshold_db: guard.config.auto_duck_threshold_db,
            dj_mix_into_music: guard.config.dj_mix_into_music,
            ducking_active,
            duck_gain: guard.current_duck_gain,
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

    /// Reset buffered DJ audio on disconnect while allowing ducking to release smoothly.
    pub fn on_dj_disconnect(&self) {
        let mut guard = self.inner.lock().expect("mixer lock poisoned");
        guard.dj_ring.clear();
        guard.last_dj_rms_db = -120.0;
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

        let (prev_gain, next_gain, dj_samples, overlay_sum) = {
            let mut guard = self.inner.lock().expect("mixer lock poisoned");
            let prev = guard.current_duck_gain;

            let overlay_ducking = guard.overlays.iter().any(|ov| ov.duck_music);
            let voice_active = (guard.config.auto_duck_enabled
                && guard
                    .last_voice_active
                    .is_some_and(|ts| now.saturating_duration_since(ts) <= HOLD_DURATION))
                || overlay_ducking;

            let duck_floor = 10f32
                .powf(guard.config.auto_duck_db / 20.0)
                .clamp(0.03, 1.0);
            let target = if voice_active { duck_floor } else { 1.0 };

            let next = if (target - prev).abs() <= 1e-4 {
                target
            } else if target < prev {
                let step = ((1.0 - duck_floor).max(0.05)) * (frame_duration_ms / ATTACK_MS);
                (prev - step).max(target)
            } else {
                let step = ((1.0 - duck_floor).max(0.05)) * (frame_duration_ms / RELEASE_MS);
                (prev + step).min(target)
            };

            guard.current_duck_gain = next;

            let dj_samples = if guard.config.dj_mix_into_music && !guard.dj_ring.is_empty() {
                let take = sample_count.min(guard.dj_ring.len());
                // Keep stereo L/R alignment
                let aligned_take = take - (take % 2);
                guard.dj_ring.drain(..aligned_take).collect::<Vec<i16>>()
            } else {
                Vec::new()
            };

            let mut overlay_sum: Vec<f32> = Vec::new();
            if !guard.overlays.is_empty() {
                overlay_sum.resize(sample_count, 0.0);
                let inv_max = 1.0 / (i16::MAX as f32);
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

            (prev, next, dj_samples, overlay_sum)
        };

        let needs_duck = (prev_gain - 1.0).abs() > 1e-4 || (next_gain - 1.0).abs() > 1e-4;
        if !needs_duck && dj_samples.is_empty() && overlay_sum.is_empty() {
            return next_gain;
        }

        let inv_max = 1.0 / (i16::MAX as f32);

        for frame_idx in 0..stereo_frames {
            let frac = if stereo_frames <= 1 {
                1.0
            } else {
                frame_idx as f32 / (stereo_frames - 1) as f32
            };
            let gain = prev_gain + (next_gain - prev_gain) * frac;

            for ch in 0..2 {
                let s_idx = frame_idx * 2 + ch;
                let byte_idx = s_idx * 2;
                let music_sample = i16::from_le_bytes([music_pcm[byte_idx], music_pcm[byte_idx + 1]]);
                let mut mixed = (music_sample as f32 * inv_max) * gain;
                if let Some(&dj_sample) = dj_samples.get(s_idx) {
                    mixed += dj_sample as f32 * inv_max;
                }
                if let Some(&ov_sample) = overlay_sum.get(s_idx) {
                    mixed += ov_sample;
                }
                let out = soft_limit_to_i16(mixed);
                music_pcm[byte_idx..byte_idx + 2].copy_from_slice(&out.to_le_bytes());
            }
        }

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
}
