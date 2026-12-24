//! Encryption of the secrets that functions read from their environment.

use crate::{crypto, error::ApiError};

const LABEL: &[u8] = b"olimpo function secrets v1";

/// The name is authenticated, so rows cannot be swapped inside the database.
pub fn seal(master: &str, name: &str, value: &str) -> Result<Vec<u8>, ApiError> {
    crypto::seal(master, LABEL, name, value.as_bytes())
}

pub fn open(master: &str, name: &str, sealed: &[u8]) -> Option<String> {
    String::from_utf8(crypto::open(master, LABEL, name, sealed)?).ok()
}
