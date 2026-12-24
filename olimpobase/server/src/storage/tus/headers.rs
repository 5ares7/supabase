//! TUS 1.0.0 request headers.

use axum::http::{HeaderMap, StatusCode, header};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};

use super::super::{error::StorageError, upload};

pub const VERSION: &str = "1.0.0";
pub const EXTENSIONS: &str = "creation,creation-with-upload,termination,expiration";
const CHUNK_TYPE: &str = "application/offset+octet-stream";
/// Bounds what a row keeps and `HEAD` echoes.
const MAX_METADATA_BYTES: usize = 24 * 1024;

fn text<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

pub fn require_version(headers: &HeaderMap) -> Result<(), StorageError> {
    if text(headers, "tus-resumable") == Some(VERSION) {
        Ok(())
    } else {
        Err(StorageError::protocol(
            StatusCode::PRECONDITION_FAILED,
            "unsupported_version",
            "Tus-Resumable must be 1.0.0",
        ))
    }
}

/// A non negative integer header such as `Upload-Offset`.
pub fn number(headers: &HeaderMap, name: &'static str) -> Result<u64, StorageError> {
    text(headers, name)
        .and_then(|v| v.parse().ok())
        .filter(|n| i64::try_from(*n).is_ok())
        .ok_or_else(|| StorageError::invalid(format!("Missing or invalid {name} header")))
}

pub fn is_chunk(headers: &HeaderMap) -> bool {
    headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()) == Some(CHUNK_TYPE)
}

/// The object described by `Upload-Metadata`.
pub struct Metadata {
    pub bucket: String,
    pub name: String,
    pub content_type: String,
    pub cache_control: String,
    pub user: Value,
    pub raw: String,
}

/// `key base64(value),key2 base64(value2)`.
pub fn metadata(headers: &HeaderMap) -> Result<Metadata, StorageError> {
    let invalid = || StorageError::invalid("Invalid Upload-Metadata header");
    let raw = text(headers, "upload-metadata").ok_or_else(invalid)?;
    if raw.len() > MAX_METADATA_BYTES {
        return Err(StorageError::invalid("Upload-Metadata is too large"));
    }
    let (mut bucket, mut name, mut content_type, mut cache_control, mut user) = (None, None, None, None, None);
    for pair in raw.split(',') {
        let mut parts = pair.trim().splitn(2, ' ');
        let key = parts.next().filter(|k| !k.is_empty()).ok_or_else(invalid)?;
        let value = STANDARD.decode(parts.next().unwrap_or_default()).map_err(|_| invalid())?;
        let slot = match key {
            "bucketName" => &mut bucket,
            "objectName" => &mut name,
            "contentType" => &mut content_type,
            "cacheControl" => &mut cache_control,
            "metadata" => &mut user,
            _ => continue,
        };
        if slot.replace(value).is_some() {
            return Err(invalid());
        }
    }
    let utf8 = |bytes: Vec<u8>| String::from_utf8(bytes).map_err(|_| invalid());
    let required = |value: Option<Vec<u8>>| utf8(value.filter(|v| !v.is_empty()).ok_or_else(invalid)?);
    Ok(Metadata {
        bucket: required(bucket)?,
        name: required(name)?,
        content_type: match content_type.filter(|v| !v.is_empty()) {
            Some(value) => utf8(value)?,
            None => "application/octet-stream".to_owned(),
        },
        cache_control: match cache_control.filter(|v| !v.is_empty()) {
            Some(value) => upload::max_age(&value)?,
            None => "no-cache".to_owned(),
        },
        user: match user {
            Some(value) => upload::user_metadata(&value)?,
            None => json!({}),
        },
        raw: raw.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with(value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert("upload-metadata", value.parse().unwrap());
        headers
    }

    fn pair(key: &str, value: &str) -> String {
        format!("{key} {}", STANDARD.encode(value))
    }

    #[test]
    fn reads_the_object_description() {
        let header =
            [pair("bucketName", "b"), pair("objectName", "a/ñ.txt"), pair("cacheControl", "60"), "other".into()]
                .join(",");
        let parsed = metadata(&with(&header)).unwrap();
        assert_eq!((parsed.bucket.as_str(), parsed.name.as_str()), ("b", "a/ñ.txt"));
        assert_eq!(parsed.content_type, "application/octet-stream");
        assert_eq!(parsed.cache_control, "max-age=60");
    }

    #[test]
    fn refuses_missing_repeated_or_malformed_values() {
        let (bucket, name) = (pair("bucketName", "b"), pair("objectName", "n"));
        for bad in [
            bucket.clone(),
            format!("{bucket},{name},{name}"),
            format!("{bucket},objectName ???"),
            format!("{bucket},{name},{}", pair("metadata", "[1]")),
            format!("{bucket},{name},{}", pair("cacheControl", "soon")),
        ] {
            assert!(metadata(&with(&bad)).is_err(), "{bad}");
        }
    }
}
