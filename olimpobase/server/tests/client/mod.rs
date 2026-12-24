//! In-process HTTP calls shared by the identity and storage tests.
#![allow(dead_code, reason = "each test binary uses a different subset")]

use axum::{
    Router,
    body::Body,
    http::{HeaderMap, Method, Request, StatusCode},
};
use http_body_util::BodyExt;
use olimpobase::auth::mint_token;
use serde_json::Value;
use tower::ServiceExt;

use crate::common::SECRET;

pub struct Reply {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub bytes: Vec<u8>,
    pub body: Value,
}

impl Reply {
    pub fn text(&self, field: &str) -> &str {
        self.body[field].as_str().unwrap_or_else(|| panic!("no string {field} in {}", self.body))
    }
}

pub fn key(role: &str) -> String {
    mint_token(SECRET, role, None, 3600).unwrap()
}

pub fn user_token(sub: &str) -> String {
    mint_token(SECRET, "authenticated", Some(sub), 3600).unwrap()
}

pub async fn send(app: &Router, request: Request<Body>) -> Reply {
    let res = app.clone().oneshot(request).await.unwrap();
    let status = res.status();
    let headers = res.headers().clone();
    let bytes = res.into_body().collect().await.unwrap().to_bytes().to_vec();
    let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    Reply { status, headers, bytes, body }
}

/// A request builder carrying the anon `apikey` and, optionally, a bearer token.
pub fn request(method: Method, uri: &str, token: Option<&str>) -> axum::http::request::Builder {
    let builder = Request::builder().method(method).uri(uri).header("apikey", key("anon"));
    match token {
        Some(token) => builder.header("authorization", format!("Bearer {token}")),
        None => builder,
    }
}

pub async fn json(app: &Router, method: Method, uri: &str, token: Option<&str>, body: Value) -> Reply {
    let body = if body.is_null() { Body::empty() } else { Body::from(body.to_string()) };
    let req = request(method, uri, token).header("content-type", "application/json").body(body).unwrap();
    send(app, req).await
}

/// Wait until `count` backends of `db` are queued on a lock, which proves that
/// the requests under test really overlap.
pub async fn wait_for_blocked(observer: &tokio_postgres::Client, db: &str, count: i64) {
    for _ in 0..200 {
        let row = observer
            .query_one("select count(*) from pg_stat_activity where datname = $1 and wait_event_type = 'Lock'", &[&db])
            .await
            .unwrap();
        if row.get::<_, i64>(0) >= count {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("the requests never overlapped");
}
