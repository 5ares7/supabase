//! Turning rendered rows into HTTP responses.

use axum::{
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};

use super::headers::{Format, Media};
use crate::error::ApiError;

/// What a row-returning statement produced.
#[derive(Debug)]
pub struct Page {
    pub body: String,
    pub returned: i64,
    pub total: Option<i64>,
}

/// Columns of the final `select` over the `_page` common table expression:
/// body and row count.
pub fn aggregate(media: Media) -> String {
    let wrap = |json: &str| {
        // Parenthesized so that a following cast applies to the whole value.
        if media.strip_nulls { format!("json_strip_nulls({json})") } else { format!("({json})") }
    };
    let body = match media.format {
        Format::Array => format!("(select {}::text from _page as _r)", wrap("coalesce(json_agg(_r), '[]'::json)")),
        Format::Object => {
            format!("(select coalesce({}::text, 'null') from _page as _r)", wrap("json_agg(_r)->0"))
        }
        // The record output format already quotes like CSV does.
        Format::Csv => "(select coalesce(string_agg(_k, ','), '') from \
             (select json_object_keys(row_to_json(_h)) as _k from (select * from _page limit 1) as _h) as _keys) \
             || (select coalesce(string_agg(E'\\n' || substring(_r::text, 2, length(_r::text) - 2), ''), '') \
             from _page as _r)"
            .to_owned(),
    };
    format!("{body}, (select count(*) from _page)")
}

/// `406 PGRST116` unless an object request matched exactly one row.
pub fn require_single(media: Media, returned: i64) -> Result<(), ApiError> {
    if media.format != Format::Object || returned == 1 {
        return Ok(());
    }
    Err(ApiError::Api {
        status: StatusCode::NOT_ACCEPTABLE,
        code: "PGRST116",
        message: "JSON object requested, multiple (or no) rows returned".into(),
        details: Some(format!("The result contains {returned} rows")),
        hint: None,
    })
}

pub fn content_range(offset: i64, returned: i64, total: Option<i64>) -> String {
    let range = if returned == 0 { "*".to_owned() } else { format!("{}-{}", offset, offset + returned - 1) };
    format!("{range}/{}", total.map_or_else(|| "*".to_owned(), |t| t.to_string()))
}

pub fn with_range(mut response: Response, content_range: &str) -> Response {
    if let Ok(value) = HeaderValue::from_str(content_range) {
        response.headers_mut().insert(header::CONTENT_RANGE, value);
    }
    response
}

pub fn body(status: StatusCode, media: Media, body: String) -> Response {
    let mut response = (status, body).into_response();
    response.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static(media.content_type()));
    response
}

/// The response of a read: `206` when the page is only part of a counted
/// result and `416` when it starts past its end.
pub fn page(media: Media, page: Page, offset: i64) -> Result<Response, ApiError> {
    require_single(media, page.returned)?;
    let status = match page.total {
        Some(total) if offset > total => {
            return Err(ApiError::Api {
                status: StatusCode::RANGE_NOT_SATISFIABLE,
                code: "PGRST103",
                message: "Requested range not satisfiable".into(),
                details: Some(format!("An offset of {offset} was requested, but there are only {total} rows")),
                hint: None,
            });
        }
        Some(total) if page.returned < total => StatusCode::PARTIAL_CONTENT,
        _ => StatusCode::OK,
    };
    let range = content_range(offset, page.returned, page.total);
    Ok(with_range(body(status, media, page.body), &range))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_range_format() {
        assert_eq!(content_range(0, 0, None), "*/*");
        assert_eq!(content_range(10, 5, Some(42)), "10-14/42");
    }
}
