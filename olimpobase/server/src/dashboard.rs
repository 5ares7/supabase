//! Reverse proxy for the web dashboard, behind HTTP Basic authentication.
//!
//! The dashboard ships without a login and can run SQL as a superuser, so it
//! must listen on a private address and be reachable only through here. It is
//! the router's fallback: API routes always win.

use std::net::SocketAddr;

use axum::{
    Router,
    body::Body,
    extract::{ConnectInfo, DefaultBodyLimit, Request, State},
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode, Uri, header},
    response::{IntoResponse, Response},
};
use base64::{Engine, prelude::BASE64_STANDARD};
use hyper_util::{
    client::legacy::{Client, connect::HttpConnector},
    rt::TokioExecutor,
};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tower_http::limit::RequestBodyLimitLayer;

use crate::{
    AppState, api,
    config::DashboardConfig,
    ratelimit::{self, IpRateLimiter},
};

/// The dashboard uploads files through its own server.
const MAX_BODY_BYTES: usize = 100 * 1024 * 1024;

/// Hop-by-hop headers (RFC 9110, 7.6.1) describe one connection only.
const HOP_BY_HOP: [HeaderName; 7] = [
    header::CONNECTION,
    header::PROXY_AUTHENTICATE,
    header::PROXY_AUTHORIZATION,
    header::TE,
    header::TRAILER,
    header::TRANSFER_ENCODING,
    header::UPGRADE,
];

#[derive(Clone)]
struct Proxy {
    client: Client<HttpConnector, Body>,
    config: DashboardConfig,
    limiter: IpRateLimiter,
}

pub fn router(state: &AppState) -> Router<AppState> {
    let Some(config) = state.config.dashboard.clone() else {
        return Router::new().fallback(api::not_found);
    };
    let proxy =
        Proxy { client: Client::builder(TokioExecutor::new()).build_http(), config, limiter: state.limiter.clone() };
    Router::new().fallback_service(
        Router::new()
            .fallback(forward)
            .layer(DefaultBodyLimit::disable())
            .layer(RequestBodyLimitLayer::new(MAX_BODY_BYTES))
            .with_state(proxy),
    )
}

/// Compare digests so neither content nor length leaks through timing.
fn same(a: &str, b: &str) -> bool {
    Sha256::digest(a.as_bytes()).ct_eq(&Sha256::digest(b.as_bytes())).into()
}

fn authorized(config: &DashboardConfig, headers: &HeaderMap) -> bool {
    let credentials = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Basic "))
        .and_then(|v| BASE64_STANDARD.decode(v.trim()).ok())
        .and_then(|v| String::from_utf8(v).ok());
    let Some((user, password)) = credentials.as_deref().and_then(|c| c.split_once(':')) else { return false };
    // `&` on purpose: always evaluate both sides.
    same(user, &config.username) & same(password, &config.password)
}

/// Browsers attach Basic credentials to cross-site requests, so state changing
/// calls must come from the dashboard's own pages.
fn cross_site(req: &Request) -> bool {
    if req.method().is_safe() {
        return false;
    }
    match req.headers().get("sec-fetch-site").and_then(|v| v.to_str().ok()) {
        Some(site) => !matches!(site, "same-origin" | "none"),
        None => {
            let origin = req.headers().get(header::ORIGIN).and_then(|v| v.to_str().ok());
            let host = req.headers().get(header::HOST).and_then(|v| v.to_str().ok());
            origin.is_some_and(|o| o.split_once("://").map(|(_, authority)| authority) != host)
        }
    }
}

fn strip_hop_by_hop(headers: &mut HeaderMap) {
    for name in &HOP_BY_HOP {
        headers.remove(name);
    }
}

async fn forward(State(proxy): State<Proxy>, mut req: Request) -> Response {
    // One page loads more than a hundred files, so only failures count towards
    // the limit. Guessing is stopped by the minimum password length.
    if !authorized(&proxy.config, req.headers()) {
        if let Err(err) = ratelimit::check(&proxy.limiter, &req) {
            return err.into_response();
        }
        let challenge = [(header::WWW_AUTHENTICATE, "Basic realm=\"Olimpobase\", charset=\"UTF-8\"")];
        return (StatusCode::UNAUTHORIZED, challenge).into_response();
    }
    if cross_site(&req) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let path = req.uri().path_and_query().map_or("/", |p| p.as_str());
    let Ok(uri) = format!("{}{path}", proxy.config.upstream).parse::<Uri>() else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    *req.uri_mut() = uri;
    let peer = req.extensions().get::<ConnectInfo<SocketAddr>>().map(|c| c.0.ip().to_string());
    let headers = req.headers_mut();
    strip_hop_by_hop(headers);
    headers.remove(header::AUTHORIZATION);
    if let Some(ip) = peer.and_then(|ip| HeaderValue::from_str(&ip).ok()) {
        headers.append("x-forwarded-for", ip);
    }
    match proxy.client.request(req).await {
        Ok(mut res) => {
            strip_hop_by_hop(res.headers_mut());
            let headers = res.headers_mut();
            headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("SAMEORIGIN"));
            headers.insert(header::REFERRER_POLICY, HeaderValue::from_static("same-origin"));
            res.map(Body::new)
        }
        Err(err) => {
            tracing::error!(%err, "dashboard unreachable");
            (StatusCode::BAD_GATEWAY, "dashboard unavailable").into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> DashboardConfig {
        DashboardConfig { upstream: "http://127.0.0.1:1".into(), username: "admin".into(), password: "p:w".into() }
    }

    fn basic(raw: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(header::AUTHORIZATION, format!("Basic {}", BASE64_STANDARD.encode(raw)).parse().unwrap());
        h
    }

    #[test]
    fn checks_credentials() {
        assert!(authorized(&config(), &basic("admin:p:w")));
        assert!(!authorized(&config(), &basic("admin:p")));
        assert!(!authorized(&config(), &basic("root:p:w")));
        assert!(!authorized(&config(), &HeaderMap::new()));
    }

    #[test]
    fn blocks_cross_site_writes() {
        let req = |method: &str, headers: &[(&str, &str)]| {
            let mut b = Request::builder().method(method).uri("/api/x").header("host", "db.example.com");
            for (k, v) in headers {
                b = b.header(*k, *v);
            }
            b.body(Body::empty()).unwrap()
        };
        assert!(!cross_site(&req("GET", &[("sec-fetch-site", "cross-site")])));
        assert!(!cross_site(&req("POST", &[("sec-fetch-site", "same-origin")])));
        assert!(cross_site(&req("POST", &[("sec-fetch-site", "cross-site")])));
        assert!(!cross_site(&req("POST", &[("origin", "https://db.example.com")])));
        assert!(cross_site(&req("POST", &[("origin", "https://evil.example")])));
        assert!(cross_site(&req("POST", &[("origin", "null")])));
    }
}
