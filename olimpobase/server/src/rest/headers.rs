//! Request headers that shape the response: `Prefer`, `Accept`, `Range` and
//! the schema profile.

use axum::http::{HeaderMap, Method, header};

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Count {
    #[default]
    None,
    Exact,
    Planned,
    Estimated,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Resolution {
    Merge,
    Ignore,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Prefer {
    pub representation: bool,
    pub count: Count,
    pub resolution: Option<Resolution>,
    pub missing_default: bool,
}

impl Prefer {
    pub fn from_headers(headers: &HeaderMap) -> Self {
        let mut prefer = Self::default();
        let tokens = headers.get_all("prefer").iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(','));
        for token in tokens.map(str::trim) {
            match token {
                "return=representation" => prefer.representation = true,
                "return=minimal" | "return=headers-only" => prefer.representation = false,
                "count=exact" => prefer.count = Count::Exact,
                "count=planned" => prefer.count = Count::Planned,
                "count=estimated" => prefer.count = Count::Estimated,
                "resolution=merge-duplicates" => prefer.resolution = Some(Resolution::Merge),
                "resolution=ignore-duplicates" => prefer.resolution = Some(Resolution::Ignore),
                "missing=default" => prefer.missing_default = true,
                _ => {}
            }
        }
        prefer
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Format {
    Array,
    /// `application/vnd.pgrst.object+json`: exactly one row.
    Object,
    Csv,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Media {
    pub format: Format,
    pub strip_nulls: bool,
}

impl Media {
    pub fn from_headers(headers: &HeaderMap) -> Self {
        let accept = headers.get(header::ACCEPT).and_then(|v| v.to_str().ok()).unwrap_or_default();
        let format = if accept.contains("application/vnd.pgrst.object") {
            Format::Object
        } else if accept.contains("text/csv") {
            Format::Csv
        } else {
            Format::Array
        };
        Self { format, strip_nulls: accept.contains("nulls=stripped") }
    }

    pub fn content_type(self) -> &'static str {
        match self.format {
            Format::Array => "application/json; charset=utf-8",
            Format::Object => "application/vnd.pgrst.object+json; charset=utf-8",
            Format::Csv => "text/csv; charset=utf-8",
        }
    }
}

/// `Range: 0-9` as `(offset, limit)`.
pub fn range(headers: &HeaderMap) -> Option<(i64, Option<i64>)> {
    let value = headers.get(header::RANGE)?.to_str().ok()?;
    let (from, to) = value.trim().split_once('-')?;
    let from = from.parse::<i64>().ok().filter(|n| *n >= 0)?;
    let limit = to.parse::<i64>().ok().filter(|to| *to >= from).map(|to| (to - from).saturating_add(1));
    Some((from, limit))
}

/// The schema named by the profile header that matches the method.
pub fn profile<'a>(method: &Method, headers: &'a HeaderMap) -> Option<&'a str> {
    let name = if *method == Method::GET || *method == Method::HEAD { "accept-profile" } else { "content-profile" };
    headers.get(name).and_then(|v| v.to_str().ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_preferences_across_headers() {
        let mut headers = HeaderMap::new();
        headers.append("prefer", "return=representation, count=exact".parse().unwrap());
        headers.append("prefer", "resolution=merge-duplicates,missing=default".parse().unwrap());
        let prefer = Prefer::from_headers(&headers);
        assert!(prefer.representation && prefer.missing_default);
        assert_eq!((prefer.count, prefer.resolution), (Count::Exact, Some(Resolution::Merge)));
    }

    #[test]
    fn parses_ranges_and_accept() {
        let mut headers = HeaderMap::new();
        headers.insert("range", "5-9".parse().unwrap());
        headers.insert("accept", "application/vnd.pgrst.object+json;nulls=stripped".parse().unwrap());
        assert_eq!(range(&headers), Some((5, Some(5))));
        assert_eq!(Media::from_headers(&headers), Media { format: Format::Object, strip_nulls: true });
    }
}
