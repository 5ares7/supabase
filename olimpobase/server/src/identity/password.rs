//! Argon2id hashing, kept off the async workers and bounded in parallel.
//!
//! The crate defaults are the OWASP baseline (19 MiB, 2 passes, 1 lane).
//! bcrypt hashes imported from another system are accepted and replaced with
//! Argon2id the first time their password is used.

use argon2::{Argon2, Params, PasswordHash, PasswordHasher, PasswordVerifier};
use tokio::sync::{OnceCell, Semaphore};

use super::error::AuthError;

/// Imported hashes choose their own cost, and verifying them costs the server
/// that much: these bounds keep one sign in from pinning a core for minutes.
const BCRYPT_COSTS: std::ops::RangeInclusive<u32> = 4..=14;
const MAX_ARGON2_MEMORY_KIB: u32 = 64 * 1024;
const MAX_ARGON2_PASSES: u32 = 10;
const MAX_ARGON2_LANES: u32 = 4;

fn is_bcrypt(hash: &str) -> bool {
    ["$2a$", "$2b$", "$2x$", "$2y$"].iter().any(|prefix| hash.starts_with(prefix))
}

/// Whether a password that just matched `hash` should be hashed again.
pub fn needs_rehash(hash: &str) -> bool {
    !hash.starts_with("$argon2id$")
}

/// Accept a hash made elsewhere only if it is one we can verify affordably.
pub fn check_imported(hash: &str) -> Result<(), AuthError> {
    let acceptable = if is_bcrypt(hash) {
        hash.parse::<bcrypt::HashParts>().is_ok_and(|parts| BCRYPT_COSTS.contains(&parts.get_cost()))
    } else {
        PasswordHash::new(hash).is_ok_and(|parsed| {
            matches!(parsed.algorithm.as_str(), "argon2i" | "argon2id")
                && parsed.hash.is_some()
                && Params::try_from(&parsed).is_ok_and(|p| {
                    p.m_cost() <= MAX_ARGON2_MEMORY_KIB
                        && p.t_cost() <= MAX_ARGON2_PASSES
                        && p.p_cost() <= MAX_ARGON2_LANES
                })
        })
    };
    if acceptable { Ok(()) } else { Err(AuthError::validation("Unsupported password_hash")) }
}

fn matches(password: &str, hash: &str) -> bool {
    if is_bcrypt(hash) {
        return bcrypt::verify(password, hash).unwrap_or_else(|err| {
            tracing::warn!(%err, "stored bcrypt hash is unreadable");
            false
        });
    }
    PasswordHash::new(hash).is_ok_and(|parsed| Argon2::default().verify_password(password.as_bytes(), &parsed).is_ok())
}

pub struct Hasher {
    /// Each hash pins 19 MiB and a core; an unbounded burst would exhaust both.
    permits: Semaphore,
    /// Verified against when there is no real hash, so timing does not reveal
    /// whether an account exists.
    dummy: OnceCell<String>,
}

impl Hasher {
    pub fn new() -> Self {
        let parallelism = std::thread::available_parallelism().map_or(2, std::num::NonZero::get);
        Self { permits: Semaphore::new(parallelism), dummy: OnceCell::new() }
    }

    async fn blocking<T: Send + 'static>(&self, work: impl FnOnce() -> T + Send + 'static) -> Result<T, AuthError> {
        let _permit = self.permits.acquire().await.map_err(|_| AuthError::internal())?;
        tokio::task::spawn_blocking(work).await.map_err(|_| AuthError::internal())
    }

    pub async fn hash(&self, password: &str) -> Result<String, AuthError> {
        let password = password.to_owned();
        self.blocking(move || Argon2::default().hash_password(password.as_bytes()).map(|h| h.to_string()))
            .await?
            .map_err(|err| {
                tracing::error!(%err, "password hashing failed");
                AuthError::internal()
            })
    }

    /// Whether `password` matches `hash`. Costs the same when `hash` is `None`.
    pub async fn verify(&self, password: &str, hash: Option<String>) -> Result<bool, AuthError> {
        let exists = hash.is_some();
        let hash = match hash {
            Some(hash) => hash,
            None => self.dummy.get_or_try_init(|| self.hash("no account uses this password")).await?.clone(),
        };
        let password = password.to_owned();
        let matched = self.blocking(move || matches(&password, &hash)).await?;
        Ok(exists && matched)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn verifies_argon2id_and_never_the_dummy() {
        let hasher = Hasher::new();
        let hash = hasher.hash("correct horse").await.unwrap();
        assert!(hash.starts_with("$argon2id$v=19$m=19456,t=2,p=1$"), "{hash}");
        assert!(hasher.verify("correct horse", Some(hash.clone())).await.unwrap());
        assert!(!hasher.verify("wrong", Some(hash)).await.unwrap());
        assert!(!hasher.verify("no account uses this password", None).await.unwrap());
        assert!(!hasher.verify("x", Some("$2a$10$bcrypt".into())).await.unwrap());
    }

    #[tokio::test]
    async fn verifies_imported_bcrypt_within_bounds() {
        let hasher = Hasher::new();
        let hash = bcrypt::hash("imported secret", 4).unwrap();
        check_imported(&hash).unwrap();
        assert!(needs_rehash(&hash));
        assert!(hasher.verify("imported secret", Some(hash.clone())).await.unwrap());
        assert!(!hasher.verify("imported secreT", Some(hash)).await.unwrap());

        let own = hasher.hash("x").await.unwrap();
        check_imported(&own).unwrap();
        assert!(!needs_rehash(&own));
        let slow = format!("$2b$31${}", "a".repeat(53));
        let hungry = own.replace("m=19456", "m=4000000");
        for bad in [slow.as_str(), hungry.as_str(), "plaintext", "$2b$", "$1$salt$hash", "$argon2id$v=19$m=8,t=1,p=1"] {
            assert!(check_imported(bad).is_err(), "{bad}");
        }
    }
}
