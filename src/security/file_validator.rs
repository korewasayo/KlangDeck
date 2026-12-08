//! Multi-layer audio upload validator, sanitizer, FFmpeg transcoder, and quarantine.
//!
//! Supported formats: `.mp3`, `.flac`, `.wav`, `.ogg`, `.opus`, `.m4a`, `.aac`.
//! Validation layers:
//! 1. Extension check (allow-listed audio extensions only)
//! 2. File size check (1 byte ..= MAX_UPLOAD_SIZE_BYTES)
//! 3. Format-matched container / frame magic bytes check
//! 4. MIME type cross-check (`infer` crate)
//! 5. Embedded executable / archive scan after byte 128 (streaming-capable)
//! 6. Metadata sanitization & FFmpeg transcode (`-vn -ar 48000 -ac 2 -b:a 192k -map_metadata -1`)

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioFormat {
    Mp3,
    Flac,
    Wav,
    Ogg,
    Opus,
    M4a,
    Aac,
}

impl AudioFormat {
    pub fn from_filename(filename: &str) -> Option<Self> {
        let ext = Path::new(filename)
            .extension()
            .and_then(|e| e.to_str())?
            .to_ascii_lowercase();
        match ext.as_str() {
            "mp3" => Some(Self::Mp3),
            "flac" => Some(Self::Flac),
            "wav" => Some(Self::Wav),
            "ogg" => Some(Self::Ogg),
            "opus" => Some(Self::Opus),
            "m4a" => Some(Self::M4a),
            "aac" => Some(Self::Aac),
            _ => None,
        }
    }

    pub fn temp_suffix(self) -> &'static str {
        match self {
            Self::Mp3 => ".mp3",
            Self::Flac => ".flac",
            Self::Wav => ".wav",
            Self::Ogg => ".ogg",
            Self::Opus => ".opus",
            Self::M4a => ".m4a",
            Self::Aac => ".aac",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Mp3 => "MP3",
            Self::Flac => "FLAC",
            Self::Wav => "WAV",
            Self::Ogg => "OGG",
            Self::Opus => "Opus",
            Self::M4a => "M4A",
            Self::Aac => "AAC",
        }
    }
}

/// Return a safe, allow-listed temp file extension suffix for FFmpeg format sniffing.
pub fn safe_audio_temp_suffix(filename: &str) -> &'static str {
    AudioFormat::from_filename(filename)
        .map(AudioFormat::temp_suffix)
        .unwrap_or(".audio")
}

/// Multi-byte structural executable, archive, and script polyglot headers scanned
/// after byte 128. Intentionally avoids short 2–4 byte sequences (such as bare
/// `MZ` or `#!`) that appear by pure chance in every real compressed/PCM audio file.
const DANGEROUS_SIGNATURES: &[&[u8]] = &[
    b"MZ\x90\x00\x03\x00\x00\x00",
    b"This program cannot be run in DOS mode",
    b"\x7fELF\x02\x01\x01\x00",
    b"\x7fELF\x01\x01\x01\x00",
    b"\x7fELF\x02\x02\x01\x00",
    b"#!/bin/sh",
    b"#!/bin/bash",
    b"#!/usr/bin/env ",
    b"PK\x03\x04\x14\x00",
    b"PK\x03\x04\x0a\x00",
    b"\xca\xfe\xba\xbe\x00\x00\x00",
];

const fn max_threat_sig_len() -> usize {
    let mut max_len = 0;
    let mut i = 0;
    while i < DANGEROUS_SIGNATURES.len() {
        if DANGEROUS_SIGNATURES[i].len() > max_len {
            max_len = DANGEROUS_SIGNATURES[i].len();
        }
        i += 1;
    }
    max_len
}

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

pub fn validate_extension(filename: &str) -> Result<AudioFormat, String> {
    if let Some(fmt) = AudioFormat::from_filename(filename) {
        return Ok(fmt);
    }
    let ext = Path::new(filename)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| format!(".{}", e.to_lowercase()))
        .unwrap_or_default();
    Err(format!(
        "Invalid file extension '{ext}'. Supported audio formats: .mp3, .flac, .wav, .ogg, .opus, .m4a, .aac."
    ))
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

pub fn validate_magic_bytes_for_format(format: AudioFormat, file_data: &[u8]) -> Result<(), String> {
    let valid = match format {
        AudioFormat::Mp3 => MP3_MAGIC_BYTES.iter().any(|magic| file_data.starts_with(magic)),
        AudioFormat::Flac => file_data.starts_with(b"fLaC"),
        AudioFormat::Wav => {
            file_data.len() >= 12 && &file_data[0..4] == b"RIFF" && &file_data[8..12] == b"WAVE"
        }
        AudioFormat::Ogg | AudioFormat::Opus => file_data.starts_with(b"OggS"),
        AudioFormat::M4a => file_data.len() >= 12 && &file_data[4..8] == b"ftyp",
        AudioFormat::Aac => {
            file_data.starts_with(b"ID3")
                || file_data.starts_with(b"ADIF")
                || (file_data.len() >= 2 && file_data[0] == 0xFF && (file_data[1] & 0xF6) == 0xF0)
        }
    };
    if valid {
        Ok(())
    } else {
        Err(format!(
            "File does not appear to be a valid {} audio file (invalid header bytes).",
            format.display_name()
        ))
    }
}

pub fn validate_mime_type_for_format(format: AudioFormat, file_data: &[u8]) -> Result<(), String> {
    let slice = &file_data[..file_data.len().min(8192)];
    if let Some(kind) = infer::get(slice) {
        let mime = kind.mime_type();
        let allowed = match format {
            AudioFormat::Mp3 => matches!(
                mime,
                "audio/mpeg" | "audio/mp3" | "audio/x-mp3" | "audio/x-mpeg"
            ),
            AudioFormat::Flac => matches!(mime, "audio/flac" | "audio/x-flac"),
            AudioFormat::Wav => matches!(mime, "audio/x-wav" | "audio/wav" | "audio/vnd.wave"),
            AudioFormat::Ogg | AudioFormat::Opus => {
                matches!(mime, "audio/ogg" | "audio/opus" | "application/ogg")
            }
            AudioFormat::M4a => matches!(
                mime,
                "audio/m4a" | "audio/x-m4a" | "audio/mp4" | "video/mp4" | "video/quicktime"
            ),
            AudioFormat::Aac => matches!(
                mime,
                "audio/aac" | "audio/aacp" | "audio/x-aac" | "audio/mpeg"
            ),
        };
        if !allowed {
            return Err(format!(
                "Invalid file type detected: '{mime}' does not match {} format.",
                format.display_name()
            ));
        }
    }
    Ok(())
}

const THREAT_SCAN_START_OFFSET: usize = 128;
const MAX_THREAT_SIG_LEN: usize = max_threat_sig_len();

/// Incremental scanner detecting embedded executable/archive headers after byte 128
/// across arbitrarily chunked multipart uploads using O(1) memory.
#[derive(Debug, Default)]
pub struct StreamingThreatScanner {
    offset: usize,
    tail: Vec<u8>,
    found_threat: bool,
}

impl StreamingThreatScanner {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn feed(&mut self, chunk: &[u8]) {
        if chunk.is_empty() {
            return;
        }
        if self.found_threat {
            self.offset = self.offset.saturating_add(chunk.len());
            return;
        }

        let start = THREAT_SCAN_START_OFFSET.saturating_sub(self.offset);
        self.offset = self.offset.saturating_add(chunk.len());
        if start >= chunk.len() {
            return;
        }

        let region = &chunk[start..];
        let keep_tail = MAX_THREAT_SIG_LEN - 1;

        if !self.tail.is_empty() {
            let mut bridge = Vec::with_capacity(self.tail.len() + keep_tail.min(region.len()));
            bridge.extend_from_slice(&self.tail);
            bridge.extend_from_slice(&region[..keep_tail.min(region.len())]);
            if contains_dangerous_signature(&bridge) {
                self.found_threat = true;
                return;
            }
        }

        if contains_dangerous_signature(region) {
            self.found_threat = true;
            return;
        }

        let mut combined_tail = Vec::with_capacity(self.tail.len() + region.len().min(keep_tail));
        if region.len() >= keep_tail {
            combined_tail.extend_from_slice(&region[region.len() - keep_tail..]);
        } else {
            combined_tail.extend_from_slice(&self.tail);
            combined_tail.extend_from_slice(region);
            if combined_tail.len() > keep_tail {
                let drop_n = combined_tail.len() - keep_tail;
                combined_tail.drain(..drop_n);
            }
        }
        self.tail = combined_tail;
    }

    pub fn finish(&self) -> Result<(), String> {
        if self.found_threat {
            return Err(
                "Suspicious content detected in file (possible embedded payload). Upload rejected."
                    .to_string(),
            );
        }
        Ok(())
    }
}

fn contains_dangerous_signature(bytes: &[u8]) -> bool {
    DANGEROUS_SIGNATURES
        .iter()
        .any(|sig| bytes.windows(sig.len()).any(|w| w == *sig))
}

/// Run all 5 static validation layers on a streamed audio upload (MP3/FLAC/WAV/OGG/Opus/M4A/AAC).
pub fn validate_streamed_mp3(
    filename: &str,
    total_size: usize,
    max_upload_size_bytes: usize,
    header_bytes: &[u8],
    scanner: &StreamingThreatScanner,
) -> Result<(), String> {
    let format = validate_extension(filename)?;
    validate_file_size(total_size, max_upload_size_bytes)?;
    validate_magic_bytes_for_format(format, header_bytes)?;
    validate_mime_type_for_format(format, header_bytes)?;
    scanner.finish()?;
    Ok(())
}

#[cfg(test)]
pub fn validate_mp3(
    filename: &str,
    file_data: &[u8],
    max_upload_size_bytes: usize,
) -> Result<(), String> {
    let mut scanner = StreamingThreatScanner::new();
    scanner.feed(file_data);
    validate_streamed_mp3(
        filename,
        file_data.len(),
        max_upload_size_bytes,
        &file_data[..file_data.len().min(8192)],
        &scanner,
    )
}

fn random_hex(num_bytes: usize) -> String {
    let mut bytes = vec![0u8; num_bytes];
    rand::thread_rng().fill_bytes(&mut bytes);
    hex::encode(bytes)
}

/// Re-encode a validated MP3 file on disk via `ffmpeg` (stripping all metadata) under a random name.
pub fn save_mp3_from_path(
    input_path: &Path,
    upload_dir: &Path,
    ffmpeg_path: &str,
) -> Result<PathBuf, String> {
    fs::create_dir_all(upload_dir).map_err(|e| format!("Failed to create upload dir: {e}"))?;

    let safe_filename = format!("{}.mp3", random_hex(16));
    let save_path = upload_dir.join(safe_filename);

    let bin = if ffmpeg_path.is_empty() {
        "ffmpeg"
    } else {
        ffmpeg_path
    };
    let output = Command::new(bin)
        .args(["-y", "-i"])
        .arg(input_path)
        .args([
            "-vn",
            "-ar",
            "48000",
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

/// Copy a rejected/suspicious upload from disk into quarantine with an adjacent `.reason.txt`.
pub fn quarantine_file_from_path(
    source_path: &Path,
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
    fs::copy(source_path, &quarantine_path)
        .map_err(|e| format!("Failed to copy quarantined file: {e}"))?;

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
        assert_eq!(validate_extension("track.MP3").unwrap(), AudioFormat::Mp3);
        assert_eq!(validate_extension("lossless.FLAC").unwrap(), AudioFormat::Flac);
        assert_eq!(validate_extension("studio.wav").unwrap(), AudioFormat::Wav);
        assert_eq!(validate_extension("mix.ogg").unwrap(), AudioFormat::Ogg);
        assert_eq!(validate_extension("voice.opus").unwrap(), AudioFormat::Opus);
        assert_eq!(validate_extension("apple.m4a").unwrap(), AudioFormat::M4a);
        assert_eq!(validate_extension("stream.aac").unwrap(), AudioFormat::Aac);
        assert!(validate_extension("malware.exe").is_err());

        assert!(validate_file_size(0, 1024).is_err());
        assert!(validate_file_size(2048, 1024).is_err());
        assert!(validate_file_size(512, 1024).is_ok());

        let mut fake_mp3 = b"ID3\x03\x00\x00\x00\x00\x00\x00".to_vec();
        fake_mp3.resize(256, 0);
        assert!(validate_mp3("song.mp3", &fake_mp3, 1024 * 1024).is_ok());

        // Multi-format headers validate cleanly when extension & header match
        let mut fake_flac = b"fLaC\x00\x00\x00\x22".to_vec();
        fake_flac.resize(256, 0);
        assert!(validate_mp3("song.flac", &fake_flac, 1024 * 1024).is_ok());

        let mut fake_wav = b"RIFF\x24\x00\x00\x00WAVEfmt ".to_vec();
        fake_wav.resize(256, 0);
        assert!(validate_mp3("song.wav", &fake_wav, 1024 * 1024).is_ok());

        let mut fake_ogg = b"OggS\x00\x02\x00\x00".to_vec();
        fake_ogg.resize(256, 0);
        assert!(validate_mp3("song.ogg", &fake_ogg, 1024 * 1024).is_ok());
        assert!(validate_mp3("song.opus", &fake_ogg, 1024 * 1024).is_ok());

        let mut fake_m4a = b"\x00\x00\x00\x18ftypM4A \x00\x00\x00\x00M4A ".to_vec();
        fake_m4a.resize(256, 0);
        assert!(validate_mp3("song.m4a", &fake_m4a, 1024 * 1024).is_ok());

        let mut fake_aac = b"\xff\xf1\x50\x80\x02\x1f\xfc".to_vec();
        fake_aac.resize(256, 0);
        assert!(validate_mp3("song.aac", &fake_aac, 1024 * 1024).is_ok());

        // Mismatched extension vs magic bytes must be rejected (e.g. WAV renamed .mp3, PNG renamed .flac)
        assert!(validate_mp3("disguised.mp3", &fake_wav, 1024 * 1024).is_err());
        assert!(validate_mp3("disguised.flac", b"\x89PNG\r\n\x1a\n\x00\x00", 1024 * 1024).is_err());

        // Embedded Windows PE polyglot header after byte 128 must be rejected
        let mut polyglot = fake_mp3.clone();
        polyglot[140..148].copy_from_slice(b"MZ\x90\x00\x03\x00\x00\x00");
        assert!(validate_mp3("song.mp3", &polyglot, 1024 * 1024).is_err());

        // Random 2-byte `MZ` or `#!` pairs inside legitimate compressed/PCM audio must NOT false-trigger
        let mut real_audio = b"ID3\x03\x00\x00\x00\x00\x00\x00".to_vec();
        real_audio.resize(512 * 1024, 0x55);
        real_audio[140..142].copy_from_slice(b"MZ");
        real_audio[2048..2050].copy_from_slice(b"#!");
        real_audio[65536..65540].copy_from_slice(b"MZ#!");
        assert!(validate_mp3("real_song.mp3", &real_audio, 1024 * 1024).is_ok());

        // Non-MP3 header must be rejected for MP3
        assert!(validate_magic_bytes_for_format(AudioFormat::Mp3, b"RIFF\x00\x00\x00\x00WAVE").is_err());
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
        let src_path = dir.path().join("suspect.bin");
        fs::write(&src_path, b"badbytes").unwrap();
        let qpath = quarantine_file_from_path(
            &src_path,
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
    fn streaming_threat_scanner_detects_split_signatures_after_offset_128() {
        // Signature inside the first 128 bytes is ignored (valid ID3/header bytes)
        let mut benign = [0u8; 200];
        benign[0..3].copy_from_slice(b"ID3");
        benign[10..16].copy_from_slice(b"PK\x03\x04\x14\x00");
        let mut s_ok = StreamingThreatScanner::new();
        for b in benign.chunks(1) {
            s_ok.feed(b);
        }
        assert!(s_ok.finish().is_ok());

        // Multi-byte ZIP & shell polyglot signatures split across 1-byte chunks at offset 129 must be caught
        for sig in [
            &b"PK\x03\x04\x14\x00"[..],
            &b"#!/bin/sh"[..],
            &b"\x7fELF\x02\x01\x01\x00"[..],
        ] {
            let mut malicious = [0u8; 200];
            malicious[0..3].copy_from_slice(b"ID3");
            malicious[129..129 + sig.len()].copy_from_slice(sig);
            let mut s_bad = StreamingThreatScanner::new();
            for b in malicious.chunks(1) {
                s_bad.feed(b);
            }
            assert!(s_bad.finish().is_err(), "expected signature {sig:?} to be rejected");
        }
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
