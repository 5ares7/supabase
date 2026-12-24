//! Dashboard reverse proxy, against a stand-in upstream.

mod common;

use axum::{
    Router,
    body::Body,
    http::{HeaderMap, Request, StatusCode},
    routing::{get, post},
};
use base64::{Engine, prelude::BASE64_STANDARD};
use http_body_util::BodyExt;
use olimpobase::config::{Config, DashboardConfig};
use tower::ServiceExt;

const DB: &str = "ob_test_dashboard";
const PASSWORD: &str = "a-long-enough-password";

async fn app() -> Router {
    let upstream = Router::new()
        .route(
            "/page",
            get(|headers: HeaderMap| async move {
                format!(
                    "auth={} xff={}",
                    headers.contains_key("authorization"),
                    headers.contains_key("x-forwarded-for")
                )
            }),
        )
        .route("/save", post(|body: String| async move { body }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let dashboard =
        DashboardConfig { upstream: format!("http://{addr}"), username: "admin".into(), password: PASSWORD.into() };
    let config =
        Config { dashboard: Some(dashboard), rate_limit_per_second: 1, rate_limit_burst: 3, ..common::config(DB) };
    common::router(DB, "", config).await
}

async fn call(app: &Router, method: &str, uri: &str, password: Option<&str>, site: &str) -> (StatusCode, String) {
    let mut req = Request::builder().method(method).uri(uri).header("sec-fetch-site", site);
    if let Some(password) = password {
        req = req.header("authorization", format!("Basic {}", BASE64_STANDARD.encode(format!("admin:{password}"))));
    }
    let res = app.clone().oneshot(req.body(Body::from("payload")).unwrap()).await.unwrap();
    let status = res.status();
    (status, String::from_utf8(res.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap())
}

#[tokio::test]
async fn proxies_only_authenticated_same_site_requests() {
    let app = app().await;
    // Well past the burst: a page load must not be throttled.
    for _ in 0..10 {
        let (status, body) = call(&app, "GET", "/page", Some(PASSWORD), "none").await;
        assert_eq!((status, body.as_str()), (StatusCode::OK, "auth=false xff=false"));
    }
    assert_eq!(call(&app, "POST", "/save", Some(PASSWORD), "same-origin").await, (StatusCode::OK, "payload".into()));
    assert_eq!(call(&app, "POST", "/save", Some(PASSWORD), "cross-site").await.0, StatusCode::FORBIDDEN);

    assert_eq!(call(&app, "GET", "/page", None, "none").await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(call(&app, "GET", "/page", Some("wrong"), "none").await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(call(&app, "GET", "/page", None, "none").await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(call(&app, "GET", "/page", None, "none").await.0, StatusCode::TOO_MANY_REQUESTS);
    // The API keeps precedence over the dashboard.
    assert_eq!(call(&app, "GET", "/health", None, "none").await.0, StatusCode::OK);
}
