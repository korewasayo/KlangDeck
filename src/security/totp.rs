//! Pure-Rust RFC 6238 TOTP (HMAC-SHA1, 6 digits, 30-second step) and RFC 4648 Base32
//! implementation for administrator two-factor authentication.

use rand::RngCore;
use std::time::{SystemTime, UNIX_EPOCH};

pub const TOTP_PERIOD_SECS: u64 = 30;
pub const TOTP_DIGITS: u32 = 6;
const ALLOWED_STEP_SKEW: i64 = 1;
const BASE32_ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";

/// Generate a fresh 160-bit CSPRNG secret encoded as an unpadded RFC 4648 Base32 string.
pub fn generate_totp_secret() -> String {
    let mut raw = [0u8; 20];
    rand::thread_rng().fill_bytes(&mut raw);
    base32_encode(&raw)
}

/// Encode bytes to unpadded uppercase RFC 4648 Base32.
pub fn base32_encode(input: &[u8]) -> String {
    let mut out = String::with_capacity((input.len() * 8).div_ceil(5));
    let mut buffer: u32 = 0;
    let mut bits_left: u32 = 0;
    for &byte in input {
        buffer = (buffer << 8) | (byte as u32);
        bits_left += 8;
        while bits_left >= 5 {
            bits_left -= 5;
            let idx = ((buffer >> bits_left) & 0x1F) as usize;
            out.push(BASE32_ALPHABET[idx] as char);
        }
    }
    if bits_left > 0 {
        let idx = ((buffer << (5 - bits_left)) & 0x1F) as usize;
        out.push(BASE32_ALPHABET[idx] as char);
    }
    out
}

/// Decode RFC 4648 Base32 (case-insensitive, ignoring optional padding `=` and spaces/hyphens).
pub fn base32_decode(encoded: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity((encoded.len() * 5) / 8);
    let mut buffer: u32 = 0;
    let mut bits_left: u32 = 0;

    for b in encoded.bytes() {
        if b == b'=' || b == b' ' || b == b'-' {
            continue;
        }
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a',
            b'2'..=b'7' => (b - b'2') + 26,
            _ => return None,
        };
        buffer = (buffer << 5) | (val as u32);
        bits_left += 5;
        if bits_left >= 8 {
            bits_left -= 8;
            out.push(((buffer >> bits_left) & 0xFF) as u8);
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

/// Compute standard FIPS 180-4 SHA-1 digest (20 bytes).
fn sha1_digest(data: &[u8]) -> [u8; 20] {
    let mut h0: u32 = 0x6745_2301;
    let mut h1: u32 = 0xEFCD_AB89;
    let mut h2: u32 = 0x98BA_DCFE;
    let mut h3: u32 = 0x1032_5476;
    let mut h4: u32 = 0xC3D2_E1F0;

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = Vec::with_capacity(data.len() + 72);
    msg.extend_from_slice(data);
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for block in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 80];
        for (i, slot) in w.iter_mut().enumerate().take(16) {
            let off = i * 4;
            *slot = u32::from_be_bytes([block[off], block[off + 1], block[off + 2], block[off + 3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }

        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }

        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    let mut out = [0u8; 20];
    out[0..4].copy_from_slice(&h0.to_be_bytes());
    out[4..8].copy_from_slice(&h1.to_be_bytes());
    out[8..12].copy_from_slice(&h2.to_be_bytes());
    out[12..16].copy_from_slice(&h3.to_be_bytes());
    out[16..20].copy_from_slice(&h4.to_be_bytes());
    out
}

/// Compute RFC 2104 HMAC-SHA1.
fn hmac_sha1(key: &[u8], msg: &[u8]) -> [u8; 20] {
    let mut key_block = [0u8; 64];
    if key.len() > 64 {
        let hashed = sha1_digest(key);
        key_block[..20].copy_from_slice(&hashed);
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }

    let mut ipad = Vec::with_capacity(64 + msg.len());
    let mut opad = Vec::with_capacity(64 + 20);
    for kb in key_block {
        ipad.push(kb ^ 0x36);
        opad.push(kb ^ 0x5C);
    }
    ipad.extend_from_slice(msg);
    let inner = sha1_digest(&ipad);
    opad.extend_from_slice(&inner);
    sha1_digest(&opad)
}

/// Compute a 6-digit HOTP value for a raw secret key and 64-bit counter (RFC 4226).
pub fn hotp_code_raw(secret: &[u8], counter: u64, digits: u32) -> u32 {
    let hash = hmac_sha1(secret, &counter.to_be_bytes());
    let offset = (hash[19] & 0x0F) as usize;
    let bin_code = ((hash[offset] as u32 & 0x7F) << 24)
        | ((hash[offset + 1] as u32) << 16)
        | ((hash[offset + 2] as u32) << 8)
        | (hash[offset + 3] as u32);
    let modulo = 10u32.pow(digits);
    bin_code % modulo
}

/// Compute the 6-digit RFC 6238 TOTP code string for `unix_secs`.
#[cfg(test)]
pub fn totp_code_at(secret_b32: &str, unix_secs: u64) -> Option<String> {
    let raw = base32_decode(secret_b32)?;
    let step = unix_secs / TOTP_PERIOD_SECS;
    let code = hotp_code_raw(&raw, step, TOTP_DIGITS);
    Some(format!("{code:06}"))
}

fn constant_time_eq_bytes(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Verify a user-supplied 6-digit TOTP code against `secret_b32` at `unix_secs`
/// (with ±1 step clock skew tolerance and strict replay prevention against `last_accepted_step`).
///
/// Returns `Some(matched_step)` on success.
pub fn verify_totp_code_at(
    secret_b32: &str,
    user_code: &str,
    unix_secs: u64,
    last_accepted_step: Option<i64>,
) -> Option<i64> {
    let digits: String = user_code
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .collect();
    if digits.len() != TOTP_DIGITS as usize || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let raw = base32_decode(secret_b32)?;
    let current_step = (unix_secs / TOTP_PERIOD_SECS) as i64;

    let mut matched: Option<i64> = None;
    for delta in -ALLOWED_STEP_SKEW..=ALLOWED_STEP_SKEW {
        let candidate_step = current_step + delta;
        if candidate_step < 0 {
            continue;
        }
        if let Some(last) = last_accepted_step {
            if candidate_step <= last {
                continue;
            }
        }
        let expected = format!(
            "{:06}",
            hotp_code_raw(&raw, candidate_step as u64, TOTP_DIGITS)
        );
        if constant_time_eq_bytes(digits.as_bytes(), expected.as_bytes()) {
            matched = Some(candidate_step);
        }
    }
    matched
}

/// Verify a 6-digit TOTP code against the current system UTC clock.
pub fn verify_totp_code(
    secret_b32: &str,
    user_code: &str,
    last_accepted_step: Option<i64>,
) -> Option<i64> {
    let now_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    verify_totp_code_at(secret_b32, user_code, now_unix, last_accepted_step)
}

fn percent_encode_label(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Build an authenticator-compatible `otpauth://totp/...` provisioning URI.
pub fn build_otpauth_uri(issuer: &str, username: &str, secret_b32: &str) -> String {
    let enc_issuer = percent_encode_label(issuer);
    let enc_user = percent_encode_label(username);
    format!(
        "otpauth://totp/{enc_issuer}:{enc_user}?secret={secret_b32}&issuer={enc_issuer}&algorithm=SHA1&digits={TOTP_DIGITS}&period={TOTP_PERIOD_SECS}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_official_rfc6238_sha1_test_vectors() {
        // RFC 6238 Appendix B test secret: ASCII "12345678901234567890"
        let secret = b"12345678901234567890";
        let secret_b32 = base32_encode(secret);
        assert_eq!(base32_decode(&secret_b32).unwrap(), secret);

        // RFC 6238 Table 1 (8-digit SHA-1 vectors -> last 6 digits match 6-digit TOTP)
        let vectors: &[(u64, &str)] = &[
            (59, "287082"),
            (1_111_111_109, "081804"),
            (1_111_111_111, "050471"),
            (1_234_567_890, "005924"),
            (2_000_000_000, "279037"),
        ];
        for &(ts, expected_6) in vectors {
            assert_eq!(
                totp_code_at(&secret_b32, ts).as_deref(),
                Some(expected_6),
                "RFC 6238 mismatch at timestamp {ts}"
            );
        }
    }

    #[test]
    fn enforces_skew_window_and_blocks_replay_of_used_step() {
        let secret = generate_totp_secret();
        assert_eq!(secret.len(), 32);

        let t0: u64 = 1_700_000_000;
        let code_now = totp_code_at(&secret, t0).unwrap();
        let code_prev = totp_code_at(&secret, t0 - 30).unwrap();
        let code_old = totp_code_at(&secret, t0 - 90).unwrap();

        // Current step & ±1 step accepted
        let step_now = verify_totp_code_at(&secret, &code_now, t0, None).unwrap();
        assert_eq!(step_now, (t0 / 30) as i64);
        assert!(verify_totp_code_at(&secret, &code_prev, t0, None).is_some());

        // Replay of the exact same step or an earlier step is rejected
        assert!(verify_totp_code_at(&secret, &code_now, t0, Some(step_now)).is_none());
        assert!(verify_totp_code_at(&secret, &code_prev, t0, Some(step_now)).is_none());

        // Code from 3 steps ago is outside skew window
        assert!(verify_totp_code_at(&secret, &code_old, t0, None).is_none());

        // Provisioning URI encodes issuer and username safely
        let uri = build_otpauth_uri("KlangDeck", "admin user", &secret);
        assert!(uri.starts_with("otpauth://totp/KlangDeck:admin%20user?secret="));
        assert!(uri.contains("&issuer=KlangDeck&algorithm=SHA1&digits=6&period=30"));
    }
}
