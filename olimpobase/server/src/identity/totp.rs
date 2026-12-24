//! Time based one time passwords (RFC 6238) with the parameters every
//! authenticator app assumes: SHA-1, six digits, thirty second steps.

use hmac::{Hmac, KeyInit, Mac};
use sha1::Sha1;

use super::error::AuthError;
use crate::crypto;

pub const PERIOD_SECS: u64 = 30;
const SECRET_LEN: usize = 20;
const DIGITS_MODULUS: u32 = 1_000_000;

pub fn generate_secret() -> [u8; SECRET_LEN] {
    let mut secret = [0_u8; SECRET_LEN];
    rand::fill(&mut secret);
    secret
}

/// Unpadded RFC 4648 base32, how secrets are typed into authenticator apps.
pub fn base32(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    let mut out = String::with_capacity(bytes.len().div_ceil(5) * 8);
    let (mut buffer, mut bits) = (0_u32, 0_u32);
    for &byte in bytes {
        buffer = (buffer << 8 | u32::from(byte)) & 0xFFFF;
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(char::from(ALPHABET[(buffer >> bits) as usize & 31]));
        }
    }
    if bits > 0 {
        out.push(char::from(ALPHABET[(buffer << (5 - bits)) as usize & 31]));
    }
    out
}

fn code(secret: &[u8], step: u64) -> Result<String, AuthError> {
    let mut mac = Hmac::<Sha1>::new_from_slice(secret).map_err(|_| AuthError::internal())?;
    mac.update(&step.to_be_bytes());
    let digest = mac.finalize().into_bytes();
    let offset = usize::from(digest[19] & 0x0F);
    let word = u32::from_be_bytes([digest[offset], digest[offset + 1], digest[offset + 2], digest[offset + 3]]);
    Ok(format!("{:06}", (word & 0x7FFF_FFFF) % DIGITS_MODULUS))
}

/// The time step `candidate` belongs to, allowing one step of clock drift on
/// either side. Steps up to `after` are spent and never match again.
pub fn matching_step(secret: &[u8], candidate: &str, unix_now: u64, after: i64) -> Result<Option<i64>, AuthError> {
    let current = unix_now / PERIOD_SECS;
    for step in current.saturating_sub(1)..=current + 1 {
        let spent = i64::try_from(step).map_err(|_| AuthError::internal())?;
        if spent > after && crypto::constant_time_eq(code(secret, step)?.as_bytes(), candidate.as_bytes()) {
            return Ok(Some(spent));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    const RFC_SECRET: &[u8] = b"12345678901234567890";

    #[test]
    fn matches_the_rfc_vectors() {
        // RFC 6238 appendix B, truncated to six digits.
        for (time, expected) in [(59, "287082"), (1_111_111_109, "081804"), (2_000_000_000, "279037")] {
            assert_eq!(code(RFC_SECRET, time / PERIOD_SECS).unwrap(), expected);
        }
        assert_eq!(base32(b"foobar"), "MZXW6YTBOI");
        assert_eq!(base32(RFC_SECRET), "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ");
    }

    #[test]
    fn accepts_drift_but_never_a_spent_step() {
        let now = 1_111_111_109;
        let step = i64::try_from(now / PERIOD_SECS).unwrap();
        for drift in [-30_i64, 0, 30] {
            let at = now.checked_add_signed(drift).unwrap();
            assert_eq!(matching_step(RFC_SECRET, "081804", at, 0).unwrap(), Some(step));
        }
        assert_eq!(matching_step(RFC_SECRET, "081804", now + 90, 0).unwrap(), None);
        assert_eq!(matching_step(RFC_SECRET, "081804", now, step).unwrap(), None);
        assert_eq!(matching_step(RFC_SECRET, "81804", now, 0).unwrap(), None);
    }
}
