//! Small cryptographic helpers shared by identity, storage and functions.

use aes_gcm::{
    Aes256Gcm, Nonce,
    aead::{Aead, Payload},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use hkdf::Hkdf;
use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::error::ApiError;

/// A URL safe secret with 256 bits of entropy from the thread local CSPRNG.
pub fn random_token() -> String {
    let mut bytes = [0u8; 32];
    rand::fill(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

/// Hex SHA-256, the form in which high entropy tokens are stored.
pub fn sha256_hex(value: &str) -> String {
    hex::encode(Sha256::digest(value.as_bytes()))
}

/// HMAC-SHA-256 of `data` under `key`.
pub fn hmac_sha256(key: &[u8], data: &[u8]) -> Result<Vec<u8>, ApiError> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).map_err(|_| ApiError::Internal)?;
    mac.update(data);
    Ok(mac.finalize().into_bytes().to_vec())
}

/// Comparison whose duration does not depend on where the inputs differ.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.ct_eq(b).into()
}

const NONCE_LEN: usize = 12;

fn cipher(master: &str, label: &[u8]) -> Result<Aes256Gcm, ApiError> {
    let mut key = [0_u8; 32];
    Hkdf::<Sha256>::new(None, master.as_bytes()).expand(label, &mut key).map_err(|_| ApiError::Internal)?;
    Aes256Gcm::new_from_slice(&key).map_err(|_| ApiError::Internal)
}

/// Encrypt a secret that has to be recovered later. `label` separates the keys
/// of each use; `context` (the owning row) is authenticated, so a sealed value
/// cannot be moved to another row inside the database.
pub fn seal(master: &str, label: &[u8], context: &str, value: &[u8]) -> Result<Vec<u8>, ApiError> {
    let mut nonce = [0_u8; NONCE_LEN];
    rand::fill(&mut nonce);
    let payload = Payload { msg: value, aad: context.as_bytes() };
    let sealed = cipher(master, label)?.encrypt(&Nonce::from(nonce), payload).map_err(|_| ApiError::Internal)?;
    Ok([nonce.as_slice(), &sealed].concat())
}

/// The inverse of [`seal`]; `None` for anything it did not produce.
pub fn open(master: &str, label: &[u8], context: &str, sealed: &[u8]) -> Option<Vec<u8>> {
    let (nonce, ciphertext) = sealed.split_first_chunk::<NONCE_LEN>()?;
    let payload = Payload { msg: ciphertext, aad: context.as_bytes() };
    cipher(master, label).ok()?.decrypt(&Nonce::from(*nonce), payload).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sealing_is_bound_to_key_label_and_context() {
        let sealed = seal("master", b"one", "row", b"secret value").unwrap();
        assert!(!sealed.windows(6).any(|w| w == b"secret"));
        assert_eq!(open("master", b"one", "row", &sealed).as_deref(), Some(&b"secret value"[..]));
        assert_eq!(open("other", b"one", "row", &sealed), None);
        assert_eq!(open("master", b"two", "row", &sealed), None);
        assert_eq!(open("master", b"one", "other", &sealed), None);
        assert_eq!(open("master", b"one", "row", &sealed[..8]), None);
        assert_ne!(seal("master", b"one", "row", b"secret value").unwrap(), sealed);
    }
}
