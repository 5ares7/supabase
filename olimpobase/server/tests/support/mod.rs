//! HTTP helpers shared by the REST tests.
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

pub const USER_A: &str = "00000000-0000-4000-8000-00000000000a";
pub const USER_B: &str = "00000000-0000-4000-8000-00000000000b";

pub fn token(role: &str, sub: Option<&str>) -> String {
    mint_token(SECRET, role, sub, 3600).unwrap()
}

pub fn user(sub: &str) -> String {
    token("authenticated", Some(sub))
}

pub fn service() -> String {
    token("service_role", None)
}

pub struct Reply {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Value,
    pub text: String,
}

pub async fn send(
    app: &Router,
    method: Method,
    uri: &str,
    token: &str,
    headers: &[(&str, &str)],
    body: Option<Value>,
) -> Reply {
    // Clients percent-encode these; `http::Uri` rejects them raw.
    let uri: String = uri
        .chars()
        .map(|c| if " \"<>\\^`{|}".contains(c) { format!("%{:02X}", u32::from(c)) } else { c.to_string() })
        .collect();
    let mut request = Request::builder().method(method).uri(uri).header("authorization", format!("Bearer {token}"));
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let request = match body {
        Some(b) => request.header("content-type", "application/json").body(Body::from(b.to_string())),
        None => request.body(Body::empty()),
    }
    .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let body = serde_json::from_str(&text).unwrap_or(Value::Null);
    Reply { status, headers, body, text }
}

pub async fn get(app: &Router, uri: &str, token: &str) -> Reply {
    send(app, Method::GET, uri, token, &[], None).await
}

/// `GET` that must succeed, returning the JSON body.
pub async fn rows(app: &Router, uri: &str, token: &str) -> Value {
    let reply = get(app, uri, token).await;
    assert!(reply.status.is_success(), "{uri}: {} {}", reply.status, reply.text);
    reply.body
}
