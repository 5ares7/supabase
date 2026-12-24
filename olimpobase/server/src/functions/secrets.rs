//! Encryption of the secrets that functions read from their environment.

use aes_gcm::{
    Aes256Gcm, Nonce,
    aead::{Aead, KeyInit, Payload},
};
use hkdf::Hkdf;
use sha2::Sha256;

use crate::error::ApiError;

const NONCE_LEN: usize = 12;

fn cipher(master: &str) -> Result<Aes256Gcm, ApiError> {
    let mut key = [0_u8; 32];
    Hkdf::<Sha256>::new(None, master.as_bytes())
        .expand(b"olimpo function secrets v1", &mut key)
        .map_err(|_| ApiError::Internal)?;
    Aes256Gcm::new_from_slice(&key).map_err(|_| ApiError::Internal)
}

/// The name is authenticated, so rows cannot be swapped inside the database.
pub fn seal(master: &str, name: &str, value: &str) -> Result<Vec<u8>, ApiError> {
    let mut nonce = [0_u8; NONCE_LEN];
    rand::fill(&mut nonce);
    let payload = Payload { msg: value.as_bytes(), aad: name.as_bytes() };
    let sealed = cipher(master)?.encrypt(&Nonce::from(nonce), payload).map_err(|_| ApiError::Internal)?;
    Ok([nonce.as_slice(), &sealed].concat())
}

pub fn open(master: &str, name: &str, sealed: &[u8]) -> Option<String> {
    let (nonce, ciphertext) = sealed.split_first_chunk::<NONCE_LEN>()?;
    let payload = Payload { msg: ciphertext, aad: name.as_bytes() };
    let plain = cipher(master).ok()?.decrypt(&Nonce::from(*nonce), payload).ok()?;
    String::from_utf8(plain).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_is_bound_to_key_and_name() {
        let sealed = seal("master", "API_KEY", "valor ñ").unwrap();
        assert!(!sealed.windows(5).any(|w| w == b"valor"));
        assert_eq!(open("master", "API_KEY", &sealed).as_deref(), Some("valor ñ"));
        assert_eq!(open("other", "API_KEY", &sealed), None);
        assert_eq!(open("master", "OTHER", &sealed), None);
        assert_eq!(open("master", "API_KEY", &sealed[..8]), None);
        assert_ne!(seal("master", "API_KEY", "valor ñ").unwrap(), sealed);
    }
}
