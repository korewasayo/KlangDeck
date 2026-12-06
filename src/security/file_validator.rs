//! Multi-layer MP3 upload validator, sanitizer, re-encoder, and quarantine.
//!
//! Mirrors `security/file_validator.py`:
//! 1. Extension check (`.mp3` only)
//! 2. File size check (1 byte ..= MAX_UPLOAD_SIZE_BYTES)
//! 3. MP3 / ID3 magic bytes check
//! 4. MIME type check (`infer` crate)
//! 5. Embedded executable / archive scan after byte 128
//! 6. Metadata sanitization & FFmpeg re-encoding (`-map_metadata -1`)

use rand::RngCore;
use serde::Serialize;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const MP3_MAGIC_BYTES: &[&[u8]] = &[
    b"\xff\xfb",
    b"\xff\xf3",
    b"\xff\xf2",
    b"\xff\xfa",
    b"\xff\xe3",
    b"\xff\xe2",
    b"ID3",
];

const DANGEROUS_SIGNATURES: &[&[u8]] = &[
    b"MZ",
    b"\x7fELF",
    b"#!",
    b"PK\x03\x04",
    b"\xca\xfe\xba\xbe",
];

#[derive(Debug, Clone, Serialize, Default)]
pub struct Mp3Metadata {
    pub title: String,
    pub artist: String,
    pub duration: f64,
    pub has_cover_art: bool,
}

/// Normalize metadata text for clean DB storage (strips control characters, collapses
/// whitespace, and truncates to `max_length` without HTML-encoding, so escaping happens
/// only at render time).
pub fn sanitize_metadata_value(value: Option<&str>, max_length: usize) -> String {
    let Some(raw) = value else {
        return String::new();
    };
    let normalized: String = raw
        .chars()
        .map(|c| match c {
            '\r' | '\n' | '\t' => ' ',
            c if c.is_control() => ' ',
            other => other,
        })
        .collect();
    let collapsed: String = normalized.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed
        .chars()
        .take(max_length)
        .collect::<String>()
        .trim()
        .to_string()
}

/// Safely extract MP3 tags and duration via `ffprobe`.
pub fn extract_mp3_metadata(ffprobe_path: &str, file_path: &Path) -> Mp3Metadata {
    if !file_path.exists() {
        return Mp3Metadata::default();
    }

    let bin = if ffprobe_path.is_empty() {
        "ffprobe"
    } else {
        ffprobe_path
    };

    let output = Command::new(bin)
        .args([
            "-v",
            "error",
            "-show_entries",
            "format_tags=title,artist,album_artist:stream_tags=title,artist,album_artist:format=duration:stream=codec_type:stream_disposition=attached_pic",
            "-of",
            "json",
        ])
        .arg(file_path)
        .output();

    let Ok(output) = output else {
        return Mp3Metadata::default();
    };
    if !output.status.success() || output.stdout.is_empty() {
        return Mp3Metadata::default();
    }

    parse_ffprobe_metadata(&output.stdout)
}

fn parse_ffprobe_metadata(raw: &[u8]) -> Mp3Metadata {
    let Ok(info) = serde_json::from_slice::<serde_json::Value>(raw) else {
        return Mp3Metadata::default();
    };

    let format_tags = info.get("format").and_then(|f| f.get("tags"));
    let stream_tags = info
        .get("streams")
        .and_then(|s| s.as_array())
        .and_then(|arr| arr.iter().find_map(|st| st.get("tags")));

    let get_tag = |key: &str| -> Option<&str> {
        format_tags
            .and_then(|t| t.get(key))
            .and_then(|v| v.as_str())
            .or_else(|| stream_tags.and_then(|t| t.get(key)).and_then(|v| v.as_str()))
    };

    let title = get_tag("title");
    let artist = get_tag("artist").or_else(|| get_tag("album_artist"));

    let duration_val = info
        .get("format")
        .and_then(|f| f.get("duration"))
        .or_else(|| {
            info.get("streams")
                .and_then(|s| s.as_array())
                .and_then(|arr| arr.first())
                .and_then(|st| st.get("duration"))
        });

    let duration = match duration_val {
        Some(v) if v.is_string() => v.as_str().unwrap_or("0").parse::<f64>().unwrap_or(0.0),
        Some(v) => v.as_f64().unwrap_or(0.0),
        None => 0.0,
    };

    let has_cover_art = info
        .get("streams")
        .and_then(|s| s.as_array())
        .is_some_and(|arr| {
            arr.iter().any(|st| {
                st.get("disposition")
                    .and_then(|d| d.get("attached_pic"))
                    .and_then(|v| v.as_i64())
                    == Some(1)
            })
        });

    let clean_artist = sanitize_metadata_value(artist, 200);
    Mp3Metadata {
        title: sanitize_metadata_value(title, 200),
        artist: if clean_artist.is_empty() {
            "Unknown Artist".to_string()
        } else {
            clean_artist
        },
        duration: if duration.is_finite() && duration > 0.0 {
            duration
        } else {
            0.0
        },
        has_cover_art,
    }
}

pub fn validate_extension(filename: &str) -> Result<(), String> {
    let ext = Path::new(filename)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| format!(".{}", e.to_lowercase()))
        .unwrap_or_default();

    if ext != ".mp3" {
        return Err(format!(
            "Invalid file extension '{ext}'. Only .mp3 files are allowed."
        ));
    }
    Ok(())
}

pub fn validate_file_size(file_size: usize, max_upload_size_bytes: usize) -> Result<(), String> {
    if file_size > max_upload_size_bytes {
        let max_mb = max_upload_size_bytes / (1024 * 1024);
        return Err(format!("File too large. Maximum size is {max_mb}MB."));
    }
    if file_size == 0 {
        return Err("File is empty.".to_string());
    }
    Ok(())
}

pub fn validate_magic_bytes(file_data: &[u8]) -> Result<(), String> {
    for magic in MP3_MAGIC_BYTES {
        if file_data.starts_with(magic) {
            return Ok(());
        }
    }
    Err("File does not appear to be a valid MP3 (invalid header bytes).".to_string())
}

pub fn validate_mime_type(file_data: &[u8]) -> Result<(), String> {
    let slice = &file_data[..file_data.len().min(8192)];
    if let Some(kind) = infer::get(slice) {
        let mime = kind.mime_type();
        if !matches!(
            mime,
            "audio/mpeg" | "audio/mp3" | "audio/x-mp3" | "audio/x-mpeg"
        ) {
            return Err(format!(
                "Invalid file type detected: '{mime}'. Only MP3 audio files are allowed."
            ));
        }
    }
    Ok(())
}

pub fn scan_for_embedded_threats(file_data: &[u8]) -> Result<(), String> {
    if file_data.len() <= 128 {
        return Ok(());
    }
    let scan_region = &file_data[128..];
    for sig in DANGEROUS_SIGNATURES {
        if scan_region.windows(sig.len()).any(|w| w == *sig) {
            return Err(
                "Suspicious content detected in file (possible embedded payload). Upload rejected."
                    .to_string(),
            );
        }
    }
    Ok(())
}

/// Run all 5 static validation layers on an uploaded MP3 payload.
pub fn validate_mp3(
    filename: &str,
    file_data: &[u8],
    max_upload_size_bytes: usize,
) -> Result<(), String> {
    validate_extension(filename)?;
    validate_file_size(file_data.len(), max_upload_size_bytes)?;
    validate_magic_bytes(file_data)?;
    validate_mime_type(file_data)?;
    scan_for_embedded_threats(file_data)?;
    Ok(())
}

fn random_hex(num_bytes: usize) -> String {
    let mut bytes = vec![0u8; num_bytes];
    rand::thread_rng().fill_bytes(&mut bytes);
    hex::encode(bytes)
}

/// Re-encode a validated MP3 via `ffmpeg` (stripping all metadata) and save under a random name.
pub fn save_mp3(
    file_data: &[u8],
    upload_dir: &Path,
    ffmpeg_path: &str,
) -> Result<PathBuf, String> {
    fs::create_dir_all(upload_dir).map_err(|e| format!("Failed to create upload dir: {e}"))?;

    let safe_filename = format!("{}.mp3", random_hex(16));
    let save_path = upload_dir.join(safe_filename);

    let mut temp_input = tempfile::Builder::new()
        .suffix(".mp3")
        .tempfile()
        .map_err(|e| format!("Failed to create temp file: {e}"))?;
    use std::io::Write;
    temp_input
        .write_all(file_data)
        .map_err(|e| format!("Failed to write temp file: {e}"))?;
    temp_input
        .flush()
        .map_err(|e| format!("Failed to flush temp file: {e}"))?;

    let bin = if ffmpeg_path.is_empty() {
        "ffmpeg"
    } else {
        ffmpeg_path
    };
    let output = Command::new(bin)
        .args(["-y", "-i"])
        .arg(temp_input.path())
        .args([
            "-vn",
            "-ar",
            "44100",
            "-ac",
            "2",
            "-b:a",
            "192k",
            "-map_metadata",
            "-1",
        ])
        .arg(&save_path)
        .output()
        .map_err(|e| format!("Failed to invoke ffmpeg: {e}"))?;

    if !output.status.success() {
        return Err("Re-encoding failed. The file may be corrupt or malicious.".to_string());
    }

    Ok(save_path)
}

/// Store a rejected/suspicious upload in quarantine with an adjacent `.reason.txt`.
pub fn quarantine_file(
    file_data: &[u8],
    original_filename: &str,
    reason: &str,
    quarantine_dir: &Path,
) -> Result<PathBuf, String> {
    fs::create_dir_all(quarantine_dir)
        .map_err(|e| format!("Failed to create quarantine dir: {e}"))?;

    let normalized_path = original_filename.replace('\\', "/");
    let base_name = Path::new(&normalized_path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("upload");
    let sanitized_name: String = base_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();

    let safe_filename = format!("{}_QUARANTINED_{sanitized_name}", random_hex(16));
    let quarantine_path = quarantine_dir.join(&safe_filename);
    fs::write(&quarantine_path, file_data)
        .map_err(|e| format!("Failed to write quarantined file: {e}"))?;

    let reason_path = quarantine_dir.join(format!("{safe_filename}.reason.txt"));
    let reason_body = format!("Original filename: {original_filename}\nReason: {reason}\n");
    let _ = fs::write(reason_path, reason_body);

    Ok(quarantine_path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_extensions_sizes_magic_and_threats() {
        assert!(validate_extension("track.MP3").is_ok());
        assert!(validate_extension("malware.exe").is_err());

        assert!(validate_file_size(0, 1024).is_err());
        assert!(validate_file_size(2048, 1024).is_err());
        assert!(validate_file_size(512, 1024).is_ok());

        let mut fake_mp3 = b"ID3\x03\x00\x00\x00\x00\x00\x00".to_vec();
        fake_mp3.resize(256, 0);
        assert!(validate_mp3("song.mp3", &fake_mp3, 1024 * 1024).is_ok());

        // Embedded PE header after byte 128 must be rejected
        let mut polyglot = fake_mp3.clone();
        polyglot[140..142].copy_from_slice(b"MZ");
        assert!(validate_mp3("song.mp3", &polyglot, 1024 * 1024).is_err());

        // Non-MP3 header must be rejected
        assert!(validate_magic_bytes(b"RIFF\x00\x00\x00\x00WAVE").is_err());
    }

    #[test]
    fn sanitizes_metadata_and_quarantines_safely() {
        let clean = sanitize_metadata_value(
            Some("  <script>Alert</script>\x00\n\tTitle & More  "),
            100,
        );
        assert_eq!(clean, "<script>Alert</script> Title & More");
        assert_eq!(sanitize_metadata_value(Some("Rock & Roll"), 6), "Rock &");

        let dir = tempfile::tempdir().unwrap();
        let qpath = quarantine_file(
            b"badbytes",
            "../../evil\\payload.exe",
            "invalid ext",
            dir.path(),
        )
        .unwrap();
        assert!(qpath.exists());
        assert!(qpath
            .file_name()
            .unwrap()
            .to_string_lossy()
            .ends_with("_QUARANTINED_payload.exe"));
    }

    #[test]
    fn parses_ffprobe_tags_duration_and_attached_cover_art() {
        let json = br#"{
            "format": {
                "duration": "214.5",
                "tags": { "title": "Sandstorm", "artist": "Darude" }
            },
            "streams": [
                { "codec_type": "audio", "disposition": { "attached_pic": 0 } },
                { "codec_type": "video", "disposition": { "attached_pic": 1 } }
            ]
        }"#;
        let meta = parse_ffprobe_metadata(json);
        assert_eq!(meta.title, "Sandstorm");
        assert_eq!(meta.artist, "Darude");
        assert!((meta.duration - 214.5).abs() < 0.01);
        assert!(meta.has_cover_art);
    }
}
