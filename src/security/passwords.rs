//! Password hashing, verification, and random password generation.
//!
//! Mirrors `security/passwords.py`.

#[cfg(test)]
use rand::seq::SliceRandom;
#[cfg(test)]
use rand::Rng;

/// Valid cost-12 bcrypt hash used for dummy verification when a user does not exist
/// or has no password hash, mitigating username-enumeration timing side channels.
const DUMMY_BCRYPT_HASH: &str =
    "$2b$12$.....................................................";

/// Hash a plaintext password using bcrypt (`DEFAULT_COST = 12`).
pub fn hash_password(plain: &str) -> Result<String, bcrypt::BcryptError> {
    bcrypt::hash(plain, bcrypt::DEFAULT_COST)
}

/// Offload bcrypt password hashing onto Tokio's blocking thread pool.
pub async fn hash_password_async(plain: String) -> Result<String, String> {
    tokio::task::spawn_blocking(move || hash_password(&plain))
        .await
        .map_err(|e| format!("Password hashing task failed: {e}"))?
        .map_err(|e| format!("Password hashing failed: {e}"))
}

/// Verify a plaintext password against a stored bcrypt hash.
pub fn verify_password(plain: &str, hashed: &str) -> bool {
    bcrypt::verify(plain, hashed).unwrap_or(false)
}

/// Verify a password on Tokio's blocking thread pool, performing a full cost-12 dummy
/// bcrypt check when `stored_hash` is absent/empty to avoid timing leaks.
pub async fn verify_password_constant_time(plain: String, stored_hash: Option<String>) -> bool {
    tokio::task::spawn_blocking(move || {
        match stored_hash.as_deref().filter(|h| !h.is_empty()) {
            Some(real_hash) => verify_password(&plain, real_hash),
            None => {
                let _ = bcrypt::verify(&plain, DUMMY_BCRYPT_HASH);
                false
            }
        }
    })
    .await
    .unwrap_or(false)
}

/// Generate a cryptographically random password containing upper, lower, digit, and special chars.
#[cfg(test)]
pub fn generate_random_password(length: usize) -> String {
    const UPPER: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ";
    const LOWER: &[u8] = b"abcdefghijklmnopqrstuvwxyz";
    const DIGITS: &[u8] = b"0123456789";
    const SPECIAL: &[u8] = b"!@#$%&*";
    const ALPHABET: &[u8] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789!@#$%&*";

    let target_len = length.max(4);
    let mut rng = rand::thread_rng();
    let mut chars = Vec::with_capacity(target_len);

    chars.push(UPPER[rng.gen_range(0..UPPER.len())] as char);
    chars.push(LOWER[rng.gen_range(0..LOWER.len())] as char);
    chars.push(DIGITS[rng.gen_range(0..DIGITS.len())] as char);
    chars.push(SPECIAL[rng.gen_range(0..SPECIAL.len())] as char);

    for _ in 4..target_len {
        chars.push(ALPHABET[rng.gen_range(0..ALPHABET.len())] as char);
    }

    chars.shuffle(&mut rng);
    chars.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_and_verify_roundtrip() {
        // Use cost 4 in test for speed; hash_password uses DEFAULT_COST in production.
        let hashed = bcrypt::hash("super-secret-password", 4).unwrap();
        assert!(verify_password("super-secret-password", &hashed));
        assert!(!verify_password("wrong-password", &hashed));
        assert!(!verify_password("anything", "not-a-valid-hash"));
    }

    #[test]
    fn generated_password_meets_complexity() {
        let pw = generate_random_password(16);
        assert_eq!(pw.len(), 16);
        assert!(pw.chars().any(|c| c.is_ascii_uppercase()));
        assert!(pw.chars().any(|c| c.is_ascii_lowercase()));
        assert!(pw.chars().any(|c| c.is_ascii_digit()));
        assert!(pw.chars().any(|c| "!@#$%&*".contains(c)));
    }

    #[tokio::test]
    async fn dummy_hash_is_valid_bcrypt_and_async_verify_works() {
        // Ensure the dummy hash parses cleanly and runs full bcrypt verification (Ok(false), not Err)
        assert_eq!(bcrypt::verify("probe-password", DUMMY_BCRYPT_HASH).unwrap(), false);

        let hashed = bcrypt::hash("correct-horse-battery", 4).unwrap();
        assert!(
            verify_password_constant_time(
                "correct-horse-battery".to_string(),
                Some(hashed.clone()),
            )
            .await
        );
        assert!(!verify_password_constant_time("wrong-password".to_string(), Some(hashed)).await);
        assert!(!verify_password_constant_time("any-password".to_string(), None).await);
        assert!(!verify_password_constant_time("any-password".to_string(), Some(String::new())).await);

        let async_hashed = hash_password_async("async-secret-123".to_string())
            .await
            .unwrap();
        assert!(verify_password_constant_time("async-secret-123".to_string(), Some(async_hashed)).await);
    }
}
