//! HTTP semantics for object contents: validators, ranges and safe headers.

use std::io::SeekFrom;

use axum::{
    body::Body,
    http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header},
    response::{IntoResponse, Response},
};
use tokio::{
    fs::File,
    io::{AsyncReadExt, AsyncSeekExt},
};
use tokio_util::io::ReaderStream;

use super::{db::ObjectRow, error::StorageError};

/// Uploaded HTML or SVG must not run as script on the platform's origin.
const CONTENT_SECURITY_POLICY: &str = "default-src 'none'; sandbox";

#[derive(Debug, PartialEq, Eq)]
enum Range {
    Whole,
    /// Inclusive byte positions.
    Part(u64, u64),
    Unsatisfiable,
}

/// A single `bytes=` range; anything else is ignored, as the RFC allows.
fn parse_range(value: Option<&str>, size: u64) -> Range {
    let Some(spec) = value.and_then(|v| v.strip_prefix("bytes=")) else {
        return Range::Whole;
    };
    let Some((start, end)) = spec.split_once('-') else {
        return Range::Whole;
    };
    let last = size.saturating_sub(1);
    let (start, end) = match (start.parse::<u64>(), end.parse::<u64>()) {
        (Ok(start), Ok(end)) if start <= end => (start, end.min(last)),
        (Ok(start), Err(_)) if end.is_empty() => (start, last),
        (Err(_), Ok(suffix)) if start.is_empty() => {
            if suffix == 0 {
                return Range::Unsatisfiable;
            }
            (size.saturating_sub(suffix), last)
        }
        _ => return Range::Whole,
    };
    if start >= size { Range::Unsatisfiable } else { Range::Part(start, end) }
}

fn disposition(filename: &str) -> String {
    use std::fmt::Write;

    let ascii: String = filename
        .chars()
        .map(|c| if c.is_ascii_graphic() && c != '"' && c != '\\' || c == ' ' { c } else { '_' })
        .collect();
    let mut encoded = String::new();
    for byte in filename.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._".contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            // Writing to a String cannot fail.
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    format!("attachment; filename=\"{ascii}\"; filename*=UTF-8''{encoded}")
}

fn set(headers: &mut HeaderMap, name: HeaderName, value: &str) {
    if let Ok(value) = HeaderValue::from_str(value) {
        headers.insert(name, value);
    }
}

pub struct Request<'a> {
    pub method: &'a Method,
    pub headers: &'a HeaderMap,
    /// `?download` value: empty means "use the object's name".
    pub download: Option<&'a str>,
    /// Whether shared caches may keep the response.
    pub public: bool,
}

pub async fn object(row: &ObjectRow, mut file: File, request: Request<'_>) -> Result<Response, StorageError> {
    let size = file.metadata().await?.len();

    let mut headers = HeaderMap::new();
    set(&mut headers, header::CONTENT_TYPE, row.meta("mimetype").unwrap_or("application/octet-stream"));
    let etag = row.meta("eTag");
    if let Some(etag) = etag {
        set(&mut headers, header::ETAG, etag);
    }
    set(&mut headers, header::LAST_MODIFIED, &row.updated_at.format("%a, %d %b %Y %H:%M:%S GMT").to_string());
    let visibility = if request.public { "public" } else { "private" };
    set(
        &mut headers,
        header::CACHE_CONTROL,
        &format!("{visibility}, {}", row.meta("cacheControl").unwrap_or("no-cache")),
    );
    set(&mut headers, header::ACCEPT_RANGES, "bytes");
    set(&mut headers, header::X_CONTENT_TYPE_OPTIONS, "nosniff");
    set(&mut headers, header::CONTENT_SECURITY_POLICY, CONTENT_SECURITY_POLICY);
    if let Some(download) = request.download {
        let name = if download.is_empty() { row.name.rsplit('/').next().unwrap_or_default() } else { download };
        set(&mut headers, header::CONTENT_DISPOSITION, &disposition(name));
    }

    let seen = request.headers.get(header::IF_NONE_MATCH).and_then(|v| v.to_str().ok());
    let matches = |tag: &str| tag == "*" || Some(tag.trim_start_matches("W/")) == etag;
    if seen.is_some_and(|v| v.split(',').any(|t| matches(t.trim()))) {
        return Ok((StatusCode::NOT_MODIFIED, headers).into_response());
    }

    let range = request.headers.get(header::RANGE).and_then(|v| v.to_str().ok());
    let (status, start, length) = match parse_range(range, size) {
        Range::Whole => (StatusCode::OK, 0, size),
        Range::Part(start, end) => {
            set(&mut headers, header::CONTENT_RANGE, &format!("bytes {start}-{end}/{size}"));
            (StatusCode::PARTIAL_CONTENT, start, end - start + 1)
        }
        Range::Unsatisfiable => {
            set(&mut headers, header::CONTENT_RANGE, &format!("bytes */{size}"));
            return Ok((StatusCode::RANGE_NOT_SATISFIABLE, headers).into_response());
        }
    };
    headers.insert(header::CONTENT_LENGTH, HeaderValue::from(length));
    if request.method == Method::HEAD {
        return Ok((status, headers).into_response());
    }
    file.seek(SeekFrom::Start(start)).await?;
    let body = Body::from_stream(ReaderStream::new(file.take(length)));
    Ok((status, headers, body).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ranges() {
        assert_eq!(parse_range(None, 10), Range::Whole);
        assert_eq!(parse_range(Some("bytes=2-4"), 10), Range::Part(2, 4));
        assert_eq!(parse_range(Some("bytes=2-"), 10), Range::Part(2, 9));
        assert_eq!(parse_range(Some("bytes=-3"), 10), Range::Part(7, 9));
        assert_eq!(parse_range(Some("bytes=0-99"), 10), Range::Part(0, 9));
        assert_eq!(parse_range(Some("bytes=10-"), 10), Range::Unsatisfiable);
        assert_eq!(parse_range(Some("bytes=0-"), 0), Range::Unsatisfiable);
        for ignored in ["bytes=4-2", "bytes=1-2,3-4", "items=1-2", "bytes=a-b"] {
            assert_eq!(parse_range(Some(ignored), 10), Range::Whole, "{ignored}");
        }
    }

    #[test]
    fn download_names_cannot_break_out_of_the_header() {
        let value = disposition("a\"; x=y\r\n ñ.txt");
        assert!(!value.contains(['\r', '\n']));
        assert!(value.starts_with("attachment; filename=\"a_; x=y__ _.txt\""), "{value}");
    }
}
