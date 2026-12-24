//! Rules for bucket names, object keys, MIME types and limits.

use serde_json::Value;

use super::error::StorageError;

pub const MAX_NAME_BYTES: usize = 1024;

/// Names that are also route segments under `/object`.
const RESERVED_BUCKETS: [&str; 10] =
    ["public", "authenticated", "sign", "upload", "list", "list-v2", "move", "copy", "info", "render"];

pub fn bucket_name(name: &str) -> Result<(), StorageError> {
    let valid = (1..=100).contains(&name.len())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
        && name != "."
        && name != ".."
        && !RESERVED_BUCKETS.contains(&name);
    if valid { Ok(()) } else { Err(StorageError::invalid("Invalid bucket name")) }
}

/// Keys never reach the file system, but they do reach URLs and other clients'
/// downloads, where traversal segments and control characters are dangerous.
pub fn object_name(name: &str) -> Result<(), StorageError> {
    let valid = !name.is_empty()
        && name.len() <= MAX_NAME_BYTES
        && !name.chars().any(|c| c.is_control() || c == '\\')
        && name.split('/').all(|segment| !matches!(segment, "" | "." | ".."));
    if valid { Ok(()) } else { Err(StorageError::invalid("Invalid key")) }
}

/// Whether `content_type` matches the bucket's allow list (`image/*` style wildcards).
pub fn mime_allowed(allowed: Option<&[String]>, content_type: &str) -> bool {
    let Some(allowed) = allowed else {
        return true;
    };
    let essence = content_type.split(';').next().unwrap_or_default().trim().to_ascii_lowercase();
    let Some((kind, subtype)) = essence.split_once('/') else {
        return false;
    };
    // A wildcard sent by the uploader must not match a specific pattern.
    if kind.contains('*') || subtype.contains('*') {
        return false;
    }
    allowed.iter().any(|pattern| {
        let pattern = pattern.to_ascii_lowercase();
        pattern == "*/*" || pattern == essence || pattern.strip_suffix("/*") == Some(kind)
    })
}

pub fn mime_patterns(value: &Value) -> Result<Option<Vec<String>>, StorageError> {
    let invalid = || StorageError::invalid("allowed_mime_types must be a list of MIME types");
    match value {
        Value::Null => Ok(None),
        Value::Array(items) if items.is_empty() => Ok(None),
        Value::Array(items) => items
            .iter()
            .map(|v| v.as_str().filter(|s| s.contains('/') && s.len() <= 255).map(str::to_owned))
            .collect::<Option<Vec<_>>>()
            .map(Some)
            .ok_or_else(invalid),
        _ => Err(invalid()),
    }
}

/// A byte count given as a number or as `"10KB"`, `"5MB"`, `"1GB"`.
pub fn size_limit(value: &Value) -> Result<Option<i64>, StorageError> {
    let parsed = match value {
        Value::Null => return Ok(None),
        Value::Number(n) => n.as_i64(),
        Value::String(s) => {
            let s = s.trim().to_ascii_uppercase();
            let digits = s.trim_end_matches(|c: char| c.is_ascii_alphabetic());
            let unit: Option<i64> = match s[digits.len()..].trim() {
                "" | "B" => Some(1),
                "KB" => Some(1 << 10),
                "MB" => Some(1 << 20),
                "GB" => Some(1 << 30),
                _ => None,
            };
            digits.trim().parse::<i64>().ok().zip(unit).and_then(|(n, u)| n.checked_mul(u))
        }
        _ => None,
    };
    parsed.filter(|n| *n > 0).map(Some).ok_or_else(|| StorageError::invalid("Invalid file_size_limit"))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn rejects_traversal_and_control_characters() {
        for good in ["a", "a/b/c.txt", "con espacios/ñandú.png", "...", "a..b"] {
            assert!(object_name(good).is_ok(), "{good}");
        }
        for bad in ["", "/a", "a/", "a//b", "..", "a/../b", "./a", "a\\b", "a\0b", "a\nb"] {
            assert!(object_name(bad).is_err(), "{bad:?}");
        }
        assert!(object_name(&"x".repeat(MAX_NAME_BYTES + 1)).is_err());
    }

    #[test]
    fn rejects_reserved_and_odd_bucket_names() {
        assert!(bucket_name("avatars_2.v1").is_ok());
        for bad in ["", "public", "move", "a/b", "..", "a b"] {
            assert!(bucket_name(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn matches_mime_patterns() {
        let allowed = vec!["image/*".to_owned(), "application/pdf".to_owned()];
        let allowed = Some(allowed.as_slice());
        assert!(mime_allowed(allowed, "IMAGE/PNG; charset=x"));
        assert!(mime_allowed(allowed, "application/pdf"));
        for bad in ["text/html", "image", "image/*", "imagex/png", ""] {
            assert!(!mime_allowed(allowed, bad), "{bad}");
        }
        assert!(mime_allowed(None, "anything/at-all"));
    }

    #[test]
    fn parses_size_limits() {
        assert_eq!(size_limit(&json!("2MB")).unwrap(), Some(2 << 20));
        assert_eq!(size_limit(&json!(10)).unwrap(), Some(10));
        assert_eq!(size_limit(&json!(null)).unwrap(), None);
        for bad in [json!(0), json!(-1), json!("x"), json!("1TB"), json!("99999999999GB"), json!(true)] {
            assert!(size_limit(&bad).is_err(), "{bad}");
        }
    }
}
