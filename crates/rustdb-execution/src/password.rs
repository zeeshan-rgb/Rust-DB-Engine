//! Password hashes: Argon2id with a random salt each (docs/phase10/SECURITY_DESIGN.md D4).
//! One hash or check takes about 19 MB of memory for some tens of milliseconds, so call
//! these outside the database's turn.

use std::sync::OnceLock;

use argon2::password_hash::phc::PasswordHash;
use argon2::password_hash::{PasswordHasher, PasswordVerifier};
use argon2::Argon2;
use rustdb_common::{Error, Result};

pub const MIN_PASSWORD: usize = 8;
pub const MAX_PASSWORD: usize = 1024;

/// The hash of a new password.
pub(crate) fn hash(password: &str) -> Result<String> {
    if !(MIN_PASSWORD..=MAX_PASSWORD).contains(&password.len()) {
        return Err(Error::InvalidInput(format!(
            "a password has {MIN_PASSWORD} to {MAX_PASSWORD} bytes, not {}",
            password.len()
        )));
    }
    // The defaults are OWASP's recommendation: Argon2id, 19 MiB, 2 passes.
    Argon2::default()
        .hash_password(password.as_bytes())
        .map(|hash| hash.to_string())
        .map_err(|e| Error::Io(std::io::Error::other(format!("cannot hash: {e}"))))
}

/// Whether `password` belongs to `hash`. Without a hash (no such user) the answer is no,
/// after the same work.
pub(crate) fn matches(password: &str, hash: Option<&str>) -> bool {
    static NOBODY: OnceLock<String> = OnceLock::new();
    let nobody = NOBODY.get_or_init(|| self::hash("the password of nobody").unwrap_or_default());
    if password.len() > MAX_PASSWORD {
        return false;
    }
    let Ok(parsed) = PasswordHash::new(hash.unwrap_or(nobody)) else {
        return false;
    };
    let same = Argon2::default().verify_password(password.as_bytes(), &parsed);
    same.is_ok() && hash.is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes() {
        let a = hash("correct horse").unwrap();
        assert!(a.starts_with("$argon2id$v=19$m=19456,t=2,p=1$"), "{a}");
        assert!(!a.contains("horse"));
        assert_ne!(a, hash("correct horse").unwrap(), "the salt is random");
        assert!(matches("correct horse", Some(&a)));
        for wrong in ["", "correct hors", "Correct horse", "correct horse "] {
            assert!(!matches(wrong, Some(&a)), "{wrong}");
        }
        assert!(!matches("correct horse", Some("not a hash")));
        assert!(!matches("the password of nobody", None));
        // An unknown name takes as long as a wrong password.
        let time = |hash| {
            let start = std::time::Instant::now();
            assert!(!matches("wrong password", hash));
            start.elapsed()
        };
        let (known, unknown) = (time(Some(&a)), time(None));
        assert!(unknown > known / 4, "{unknown:?}, {known:?}");
        for bad in ["", "seven77", &"x".repeat(1025)] {
            assert!(hash(bad).is_err());
        }
    }
}
