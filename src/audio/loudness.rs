//! EBU R128 loudness measurement and playback gain calculation.
//!
//! Uses `ffmpeg`'s `loudnorm` filter in analysis mode (`print_format=json`) to measure
//! integrated loudness (`input_i` in LUFS) once when a track is uploaded or downloaded,
//! then applies a smooth, soft-limited linear gain during VBAN playback so tracks play
//! at a consistent perceived volume.

use serde_json::Value;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;
use tracing::{debug, warn};

pub const DEFAULT_TARGET_LUFS: f64 = -14.0;
pub const MIN_TARGET_LUFS: f64 = -30.0;
pub const MAX_TARGET_LUFS: f64 = -5.0;

/// Safety clamp on linear gain: -20 dB (0.1x) to +12 dB (4.0x).
pub const MIN_LOUDNESS_GAIN: f32 = 0.1;
pub const MAX_LOUDNESS_GAIN: f32 = 4.0;

const LOUDNESS_ANALYSIS_TIMEOUT: Duration = Duration::from_secs(60);

/// Extract integrated loudness (`input_i` in LUFS) from `ffmpeg -af loudnorm=...:print_format=json` stderr output.
pub fn parse_loudnorm_input_i(stderr: &str) -> Option<f64> {
    // `ffmpeg` prints banner/progress lines followed by a JSON object at the end of stderr.
    let end = stderr.rfind('}')?;
    let mut search_slice = &stderr[..=end];

    while let Some(start) = search_slice.rfind('{') {
        let candidate = &stderr[start..=end];
        if let Ok(parsed) = serde_json::from_str::<Value>(candidate) {
            if let Some(raw_i) = parsed.get("input_i") {
                let lufs = match raw_i {
                    Value::Number(n) => n.as_f64(),
                    Value::String(s) => s.trim().parse::<f64>().ok(),
                    _ => None,
                }?;
                if lufs.is_finite() && (-70.0..=0.0).contains(&lufs) {
                    return Some(lufs);
                }
                return None;
            }
        }
        if start == 0 {
            break;
        }
        search_slice = &search_slice[..start];
    }

    None
}

/// Convert a measured integrated loudness (LUFS) and target LUFS into a clamped linear gain factor.
///
/// Returns `1.0` when `measured_lufs` is `None` or out of valid range (`-70.0..=0.0`).
pub fn loudness_gain_linear(measured_lufs: Option<f64>, target_lufs: f64) -> f32 {
    let Some(measured) = measured_lufs else {
        return 1.0;
    };
    if !measured.is_finite() || !(-70.0..=0.0).contains(&measured) {
        return 1.0;
    }
    let target = if target_lufs.is_finite() {
        target_lufs.clamp(MIN_TARGET_LUFS, MAX_TARGET_LUFS)
    } else {
        DEFAULT_TARGET_LUFS
    };
    let diff_db = target - measured;
    let linear = 10f64.powf(diff_db / 20.0) as f32;
    linear.clamp(MIN_LOUDNESS_GAIN, MAX_LOUDNESS_GAIN)
}

/// Asynchronously analyze an audio file's integrated loudness (LUFS) via `ffmpeg loudnorm`.
pub async fn measure_loudness_lufs_async(ffmpeg_path: &str, file_path: &Path) -> Option<f64> {
    if !file_path.is_file() {
        return None;
    }

    let bin = if ffmpeg_path.trim().is_empty() {
        "ffmpeg"
    } else {
        ffmpeg_path
    };

    let mut cmd = Command::new(bin);
    cmd.args([
        "-nostdin",
        "-hide_banner",
        "-i",
    ])
    .arg(file_path)
    .args([
        "-af",
        "loudnorm=I=-14:TP=-1.5:LRA=11:print_format=json",
        "-f",
        "null",
        "-",
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::piped())
    .kill_on_drop(true);

    let child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) => {
            debug!("Could not spawn ffmpeg for loudness analysis: {err}");
            return None;
        }
    };

    match tokio::time::timeout(LOUDNESS_ANALYSIS_TIMEOUT, child.wait_with_output()).await {
        Ok(Ok(output)) => {
            if !output.status.success() {
                debug!(
                    "ffmpeg loudnorm exited with {} for {}",
                    output.status,
                    file_path.display()
                );
                return None;
            }
            let stderr = String::from_utf8_lossy(&output.stderr);
            parse_loudnorm_input_i(&stderr)
        }
        Ok(Err(err)) => {
            warn!("ffmpeg loudnorm I/O error for {}: {err}", file_path.display());
            None
        }
        Err(_) => {
            warn!(
                "ffmpeg loudnorm timed out after {}s for {}",
                LOUDNESS_ANALYSIS_TIMEOUT.as_secs(),
                file_path.display()
            );
            None
        }
    }
}

/// Soft-clipping ceiling threshold (~ -0.45 dBFS) above which samples smoothly saturate
/// instead of hard-clipping when boost gain exceeds unity.
const SOFT_LIMIT_THRESHOLD: f32 = 0.95;

/// Convert a normalized `[-∞, +∞]` float sample into `s16le` with transparent linear pass-through
/// up to 95% full-scale and smooth `tanh` soft-limiting above 95% full-scale.
#[inline]
pub fn soft_limit_to_i16(normalized: f32) -> i16 {
    let limited = if normalized.abs() <= SOFT_LIMIT_THRESHOLD {
        normalized
    } else {
        let sign = normalized.signum();
        let excess = normalized.abs() - SOFT_LIMIT_THRESHOLD;
        let headroom = 1.0 - SOFT_LIMIT_THRESHOLD;
        sign * (SOFT_LIMIT_THRESHOLD + headroom * (excess / headroom).tanh())
    };
    (limited * i16::MAX as f32)
        .round()
        .clamp(i16::MIN as f32, i16::MAX as f32) as i16
}

/// Apply an arbitrary linear gain factor to stereo/mono `s16le` PCM samples in-place,
/// engaging smooth soft-limiting only when boosted peaks exceed 95% full scale.
pub fn apply_linear_gain_s16le(pcm: &mut [u8], gain: f32) {
    let gain = gain.max(0.0);
    if (gain - 1.0).abs() <= f32::EPSILON {
        return;
    }
    if gain == 0.0 {
        pcm.fill(0);
        return;
    }

    if gain <= 1.0 {
        for chunk in pcm.chunks_exact_mut(2) {
            let sample = i16::from_le_bytes([chunk[0], chunk[1]]);
            let scaled = (sample as f32 * gain).round();
            let clamped = scaled.clamp(i16::MIN as f32, i16::MAX as f32) as i16;
            chunk.copy_from_slice(&clamped.to_le_bytes());
        }
    } else {
        let inv_max = 1.0 / (i16::MAX as f32);
        for chunk in pcm.chunks_exact_mut(2) {
            let sample = i16::from_le_bytes([chunk[0], chunk[1]]);
            let normalized = (sample as f32 * inv_max) * gain;
            let out = soft_limit_to_i16(normalized);
            chunk.copy_from_slice(&out.to_le_bytes());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_and_invalid_loudnorm_stderr_blocks() {
        let sample_stderr = r#"
Input #0, mp3, from 'song.mp3':
  Duration: 00:03:21.40, start: 0.025057, bitrate: 192 kb/s
[Parsed_loudnorm_0 @ 000001e2a3b4c5d0]
{
	"input_i" : "-8.35",
	"input_tp" : "0.12",
	"input_lra" : "5.40",
	"input_thresh" : "-18.90",
	"output_i" : "-14.00",
	"normalization_type" : "dynamic"
}
"#;
        assert_eq!(parse_loudnorm_input_i(sample_stderr), Some(-8.35));

        let numeric_stderr = r#"prefix {"input_i": -20.5, "input_tp": -2.1}"#;
        assert_eq!(parse_loudnorm_input_i(numeric_stderr), Some(-20.5));

        let silent_stderr = r#"{ "input_i" : "-inf", "input_tp" : "-inf" }"#;
        assert_eq!(parse_loudnorm_input_i(silent_stderr), None);

        let too_quiet = r#"{ "input_i" : "-85.0" }"#;
        assert_eq!(parse_loudnorm_input_i(too_quiet), None);

        assert_eq!(parse_loudnorm_input_i("no json here"), None);
    }

    #[test]
    fn computes_clamped_linear_gain_from_lufs() {
        // Exact match -> unity gain
        assert!((loudness_gain_linear(Some(-14.0), -14.0) - 1.0).abs() < 1e-5);

        // Loud track (-8 LUFS) -> -6 dB attenuation (~0.5012x)
        let atten = loudness_gain_linear(Some(-8.0), -14.0);
        assert!((atten - 0.5011872).abs() < 1e-4);

        // Quiet track (-20 LUFS) -> +6 dB boost (~1.9953x)
        let boost = loudness_gain_linear(Some(-20.0), -14.0);
        assert!((boost - 1.9952623).abs() < 1e-4);

        // Very quiet track (-50 LUFS) clamps to MAX_LOUDNESS_GAIN (4.0x / +12 dB)
        assert_eq!(loudness_gain_linear(Some(-50.0), -14.0), MAX_LOUDNESS_GAIN);

        // Missing or out-of-range LUFS returns unity gain
        assert_eq!(loudness_gain_linear(None, -14.0), 1.0);
        assert_eq!(loudness_gain_linear(Some(f64::NAN), -14.0), 1.0);
    }

    #[test]
    fn apply_linear_gain_preserves_low_levels_and_soft_limits_boosted_peaks() {
        let mut pcm = Vec::new();
        pcm.extend_from_slice(&2000i16.to_le_bytes());
        pcm.extend_from_slice(&28000i16.to_le_bytes());
        pcm.extend_from_slice(&(-28000i16).to_le_bytes());

        // +6 dB (2.0x): 2000 stays linear (~4000), while ±28000 soft-limits smoothly below ±32767
        apply_linear_gain_s16le(&mut pcm, 2.0);
        let s0 = i16::from_le_bytes([pcm[0], pcm[1]]);
        let s1 = i16::from_le_bytes([pcm[2], pcm[3]]);
        let s2 = i16::from_le_bytes([pcm[4], pcm[5]]);

        assert!((s0 - 4000).abs() <= 1, "expected ~4000, got {s0}");
        assert!(s1 > 31000 && s1 <= i16::MAX, "expected soft-limited peak, got {s1}");
        assert!(s2 < -31000 && s2 >= i16::MIN, "expected negative soft-limited peak, got {s2}");
        assert_eq!(s1, -s2);
    }
}
