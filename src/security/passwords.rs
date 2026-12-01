//! Password hashing, verification, and random password generation.
//!
//! Mirrors `security/passwords.py`.

#[cfg(test)]
use rand::seq::SliceRandom;
#[cfg(test)]
use rand::Rng;

/// Hash a plaintext password using bcrypt (`DEFAULT_COST = 12`).
pub fn hash_password(plain: &str) -> Result<String, bcrypt::BcryptError> {
    bcrypt::hash(plain, bcrypt::DEFAULT_COST)
}

/// Verify a plaintext password against a stored bcrypt hash.
pub fn verify_password(plain: &str, hashed: &str) -> bool {
    bcrypt::verify(plain, hashed).unwrap_or(false)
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
}
