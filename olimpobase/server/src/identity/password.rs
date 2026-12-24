//! Argon2id hashing, kept off the async workers and bounded in parallel.
//!
//! The crate defaults are the OWASP baseline (19 MiB, 2 passes, 1 lane).
//! bcrypt hashes imported from another system are not supported.

use argon2::{Argon2, PasswordHash, PasswordHasher, PasswordVerifier};
use tokio::sync::{OnceCell, Semaphore};

use super::error::AuthError;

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
        let matches = self
            .blocking(move || {
                PasswordHash::new(&hash)
                    .is_ok_and(|parsed| Argon2::default().verify_password(password.as_bytes(), &parsed).is_ok())
            })
            .await?;
        Ok(exists && matches)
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
}
