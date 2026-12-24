//! Input rules for identifiers, passwords and metadata.

use serde_json::{Map, Value};

use super::error::AuthError;
use crate::auth::{ROLE_ANON, ROLE_AUTHENTICATED};

/// Upper bound on password bytes: keeps hashing cost independent of the client.
pub const MAX_PASSWORD_BYTES: usize = 1024;

/// Trim, lowercase and syntax check an email address.
pub fn email(raw: &str) -> Result<String, AuthError> {
    let email = raw.trim().to_lowercase();
    let invalid = || AuthError::validation("Unable to validate email address: invalid format");
    let (local, domain) = email.split_once('@').ok_or_else(invalid)?;
    let forbidden = |c: char| c.is_whitespace() || c.is_control() || "<>()[],;:\\\"".contains(c);
    if email.len() > 254
        || local.is_empty()
        || local.len() > 64
        || domain.contains('@')
        || domain.split('.').any(str::is_empty)
        || email.contains(forbidden)
    {
        return Err(invalid());
    }
    Ok(email)
}

pub fn password(password: &str, min_length: usize) -> Result<(), AuthError> {
    if password.chars().count() < min_length {
        return Err(AuthError::weak_password(format!("Password should be at least {min_length} characters.")));
    }
    if password.len() > MAX_PASSWORD_BYTES {
        return Err(AuthError::validation(format!("Password cannot be longer than {MAX_PASSWORD_BYTES} bytes")));
    }
    Ok(())
}

/// User supplied `data`: absent means "no change", anything else must be an object.
pub fn metadata(value: Option<Value>) -> Result<Map<String, Value>, AuthError> {
    match value {
        None | Some(Value::Null) => Ok(Map::new()),
        Some(Value::Object(map)) => Ok(map),
        Some(_) => Err(AuthError::validation("Metadata must be a JSON object")),
    }
}

/// E.164 digits without the plus sign, as upstream stores them.
pub fn phone(raw: &str) -> Result<String, AuthError> {
    let digits = raw.trim().strip_prefix('+').unwrap_or(raw.trim());
    let digits: String = digits.chars().filter(|c| !matches!(c, ' ' | '-')).collect();
    let valid = (7..=15).contains(&digits.len())
        && digits.starts_with(|c: char| ('1'..='9').contains(&c))
        && digits.chars().all(|c| c.is_ascii_digit());
    if valid { Ok(digits) } else { Err(AuthError::validation("Invalid phone number format (E.164 required)")) }
}

/// Database roles an administrator may give a user. `service_role` is never one.
pub fn user_role(role: &str) -> Result<&'static str, AuthError> {
    [ROLE_AUTHENTICATED, ROLE_ANON]
        .into_iter()
        .find(|r| *r == role)
        .ok_or_else(|| AuthError::validation("Role is not allowed for users"))
}

/// Parse a Go style duration (`24h`, `1h30m`, `90s`) into seconds; `none` lifts a ban.
pub fn ban_duration(raw: &str) -> Result<Option<i64>, AuthError> {
    if raw == "none" {
        return Ok(None);
    }
    let invalid = || AuthError::validation("Invalid ban_duration");
    let (mut total, mut digits) = (0i64, String::new());
    for c in raw.chars() {
        if c.is_ascii_digit() {
            digits.push(c);
            continue;
        }
        let unit = match c {
            'h' => 3600,
            'm' => 60,
            's' => 1,
            _ => return Err(invalid()),
        };
        let amount: i64 = digits.parse().map_err(|_| invalid())?;
        total = amount.checked_mul(unit).and_then(|v| v.checked_add(total)).ok_or_else(invalid)?;
        digits.clear();
    }
    // A century is effectively forever and cannot overflow a timestamp.
    if !digits.is_empty() || total <= 0 || total > 100 * 366 * 86_400 {
        return Err(invalid());
    }
    Ok(Some(total))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_and_rejects_emails() {
        assert_eq!(email("  Ana@Example.COM ").unwrap(), "ana@example.com");
        for bad in ["", "a", "@b.com", "a@", "a@@b.com", "a b@c.com", "a@b..com", "a@b.com\r\nBcc: x@y.z", "<a>@b.com"]
        {
            assert!(email(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn enforces_password_bounds() {
        assert_eq!(password("short", 8).unwrap_err().code(), "weak_password");
        assert!(password("long enough", 8).is_ok());
        assert!(password(&"x".repeat(MAX_PASSWORD_BYTES + 1), 8).is_err());
    }

    #[test]
    fn roles_never_include_service_role() {
        assert!(user_role("authenticated").is_ok());
        assert!(user_role("service_role").is_err());
        assert!(user_role("postgres").is_err());
    }

    #[test]
    fn parses_ban_durations() {
        assert_eq!(ban_duration("none").unwrap(), None);
        assert_eq!(ban_duration("1h30m").unwrap(), Some(5400));
        for bad in ["", "h", "10", "1d", "-1h", "99999999999999999999h", "0s"] {
            assert!(ban_duration(bad).is_err(), "{bad}");
        }
    }
}
