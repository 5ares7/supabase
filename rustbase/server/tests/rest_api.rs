//! End-to-end tests of the REST API against a real Postgres.
//!
//! Requires `RB_TEST_ADMIN_URL`: a superuser connection string to a
//! maintenance database, e.g.
//! `host=/tmp port=54329 user=postgres dbname=postgres`
//! (see `scripts/dev-db.sh`). The tests create and own `rustbase_test`.

use std::{sync::OnceLock, time::Duration};

use axum::{
    Router,
    body::Body,
    http::{HeaderMap, Method, Request, StatusCode},
};
use http_body_util::BodyExt;
use rustbase::{AppState, auth::mint_token, config::Config, router};
use serde_json::{Value, json};
use tower::ServiceExt;

const SECRET: &str = "test-secret-test-secret-test-secret-0123";
const TEST_DB: &str = "rustbase_test";
const AUTHENTICATOR_PASSWORD: &str = "test-only-authenticator-password";
const USER_A: &str = "00000000-0000-4000-8000-00000000000a";
const USER_B: &str = "00000000-0000-4000-8000-00000000000b";

fn admin_url() -> String {
    std::env::var("RB_TEST_ADMIN_URL")
        .expect("RB_TEST_ADMIN_URL must point at a Postgres superuser connection (see scripts/dev-db.sh)")
}

fn test_db_admin_url() -> String {
    format!("{} dbname={TEST_DB}", admin_url())
}

async fn admin_client(url: &str) -> tokio_postgres::Client {
    let (client, conn) = tokio_postgres::connect(url, tokio_postgres::NoTls).await.expect("admin connection");
    tokio::spawn(conn);
    client
}

/// Create the test database once per test binary, on a dedicated runtime.
fn prepare_database() {
    static READY: OnceLock<()> = OnceLock::new();
    READY.get_or_init(|| {
        std::thread::spawn(|| {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            rt.block_on(async {
                let admin = admin_client(&admin_url()).await;
                admin.batch_execute(&format!("drop database if exists {TEST_DB} with (force)")).await.unwrap();
                admin.batch_execute(&format!("create database {TEST_DB}")).await.unwrap();
                let db = admin_client(&test_db_admin_url()).await;
                db.batch_execute(include_str!("../../db/bootstrap.sql")).await.expect("bootstrap.sql");
                db.batch_execute(include_str!("fixtures.sql")).await.expect("fixtures.sql");
                db.batch_execute(&format!("alter role authenticator password '{AUTHENTICATOR_PASSWORD}'"))
                    .await
                    .unwrap();
            });
        })
        .join()
        .expect("database setup failed");
    });
}

fn config() -> Config {
    Config {
        bind_addr: "127.0.0.1:0".parse().unwrap(),
        database_url: format!("{} user=authenticator password={AUTHENTICATOR_PASSWORD}", test_db_admin_url()),
        db_pool_size: 4,
        db_schema: "public".into(),
        jwt_secret: SECRET.into(),
        jwt_audience: None,
        max_rows: 50,
        statement_timeout: Duration::from_secs(5),
        request_timeout: Duration::from_secs(10),
        body_limit_bytes: 64 * 1024,
        rate_limit_per_second: 10_000,
        rate_limit_burst: 10_000,
        trust_proxy_headers: false,
        cors_origins: vec![],
    }
}

async fn app_with(config: Config) -> Router {
    prepare_database();
    router(AppState::connect(config).await.expect("app state"))
}

async fn app() -> Router {
    app_with(config()).await
}

fn token(role: &str, sub: Option<&str>) -> String {
    mint_token(SECRET, role, sub, 3600).unwrap()
}

struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    body: Value,
}

async fn call(app: &Router, method: Method, uri: &str, token: Option<&str>, body: Option<Value>) -> Reply {
    call_with(app, method, uri, token, body, &[]).await
}

async fn call_with(
    app: &Router,
    method: Method,
    uri: &str,
    token: Option<&str>,
    body: Option<Value>,
    extra: &[(&str, &str)],
) -> Reply {
    let mut req = Request::builder().method(method).uri(uri);
    if let Some(t) = token {
        req = req.header("authorization", format!("Bearer {t}"));
    }
    for (k, v) in extra {
        req = req.header(*k, *v);
    }
    let req = match body {
        Some(b) => req.header("content-type", "application/json").body(Body::from(b.to_string())),
        None => req.body(Body::empty()),
    }
    .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let headers = res.headers().clone();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    let body = if bytes.is_empty() { Value::Null } else { serde_json::from_slice(&bytes).unwrap_or(Value::Null) };
    Reply { status, headers, body }
}

#[tokio::test]
async fn health_and_readiness() {
    let app = app().await;
    assert_eq!(call(&app, Method::GET, "/health", None, None).await.status, StatusCode::OK);
    let r = call(&app, Method::GET, "/ready", None, None).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["status"], "ready");
    assert!(r.headers.contains_key("x-request-id"));
}

#[tokio::test]
async fn requests_without_valid_token_are_rejected() {
    let app = app().await;
    let r = call(&app, Method::GET, "/rest/v1/notes", None, None).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    assert_eq!(r.body["code"], "RB401");
    let forged = mint_token("another-secret-another-secret-0123456", "service_role", None, 60).unwrap();
    let r = call(&app, Method::GET, "/rest/v1/notes", Some(&forged), None).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn anon_reads_public_table_but_not_private_one() {
    let app = app().await;
    let anon = token("anon", None);
    let r = call(&app, Method::GET, "/rest/v1/notes?select=slug&order=id", Some(&anon), None).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body, json!([{ "slug": "welcome" }, { "slug": "second" }]));

    let r = call(&app, Method::GET, "/rest/v1/todos", Some(&anon), None).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert_eq!(r.body["code"], "42501");

    let r = call(&app, Method::POST, "/rest/v1/notes", Some(&anon), Some(json!({ "slug": "x" }))).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn row_level_security_isolates_users() {
    let app = app().await;
    let a = token("authenticated", Some(USER_A));
    let b = token("authenticated", Some(USER_B));

    let r = call(
        &app,
        Method::POST,
        "/rest/v1/todos?select=title,owner,done",
        Some(&a),
        Some(json!([{ "title": "a-rls-1" }, { "title": "a-rls-2" }])),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.body);
    assert_eq!(r.body.as_array().unwrap().len(), 2);
    assert_eq!(r.body[0]["owner"], USER_A);
    assert_eq!(r.body[0]["done"], false);

    // B cannot see, update or delete A's rows.
    let r = call(&app, Method::GET, "/rest/v1/todos?title=like.a-rls-*", Some(&b), None).await;
    assert_eq!(r.body, json!([]));
    let r = call(&app, Method::PATCH, "/rest/v1/todos?title=eq.a-rls-1", Some(&b), Some(json!({ "done": true }))).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body, json!([]));
    let r = call(&app, Method::DELETE, "/rest/v1/todos?title=eq.a-rls-1", Some(&b), None).await;
    assert_eq!(r.body, json!([]));

    // B cannot insert rows owned by A.
    let r =
        call(&app, Method::POST, "/rest/v1/todos", Some(&b), Some(json!({ "title": "spoof", "owner": USER_A }))).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{:?}", r.body);

    // A sees and modifies its own rows.
    let r = call(&app, Method::GET, "/rest/v1/todos?title=like.a-rls-*&order=title", Some(&a), None).await;
    assert_eq!(r.body.as_array().unwrap().len(), 2);
    let r = call(
        &app,
        Method::PATCH,
        "/rest/v1/todos?title=eq.a-rls-1&select=title,done",
        Some(&a),
        Some(json!({ "done": true })),
    )
    .await;
    assert_eq!(r.body, json!([{ "title": "a-rls-1", "done": true }]));
    let r = call(&app, Method::DELETE, "/rest/v1/todos?title=eq.a-rls-2&select=title", Some(&a), None).await;
    assert_eq!(r.body, json!([{ "title": "a-rls-2" }]));

    // service_role bypasses RLS.
    let service = token("service_role", None);
    let r = call(&app, Method::GET, "/rest/v1/todos?title=eq.a-rls-1&select=owner", Some(&service), None).await;
    assert_eq!(r.body, json!([{ "owner": USER_A }]));
}

#[tokio::test]
async fn filters_ordering_pagination_and_count() {
    let app = app().await;
    let user = "00000000-0000-4000-8000-0000000000c1";
    let t = token("authenticated", Some(user));
    let rows: Vec<Value> = (1..=7).map(|i| json!({ "title": format!("page-{i}"), "priority": i })).collect();
    let r = call(&app, Method::POST, "/rest/v1/todos", Some(&t), Some(Value::Array(rows))).await;
    assert_eq!(r.status, StatusCode::CREATED);

    let r = call_with(
        &app,
        Method::GET,
        "/rest/v1/todos?select=priority&priority=gte.3&priority=not.eq.5&order=priority.desc&limit=2&offset=1",
        Some(&t),
        None,
        &[("prefer", "count=exact")],
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body, json!([{ "priority": 6 }, { "priority": 4 }]));
    assert_eq!(r.headers["content-range"], "1-2/4");

    let r = call(&app, Method::GET, "/rest/v1/todos?select=priority&priority=in.(1,7)&order=priority", Some(&t), None)
        .await;
    assert_eq!(r.body, json!([{ "priority": 1 }, { "priority": 7 }]));

    let r = call(&app, Method::GET, "/rest/v1/todos?select=title&title=ilike.PAGE-3", Some(&t), None).await;
    assert_eq!(r.body, json!([{ "title": "page-3" }]));
}

#[tokio::test]
async fn max_rows_caps_every_read() {
    let mut cfg = config();
    cfg.max_rows = 1;
    let app = app_with(cfg).await;
    let anon = token("anon", None);
    let r = call(&app, Method::GET, "/rest/v1/notes?limit=100", Some(&anon), None).await;
    assert_eq!(r.body.as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn invalid_input_is_rejected_safely() {
    let app = app().await;
    let t = token("authenticated", Some(USER_A));
    let r = call(&app, Method::GET, "/rest/v1/missing", Some(&t), None).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    let r = call(&app, Method::GET, "/rest/v1/todos?nope=eq.1", Some(&t), None).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let r = call(&app, Method::GET, "/rest/v1/todos?priority=eq.notanumber", Some(&t), None).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert_eq!(r.body["code"], "22P02");

    // Injection payloads are bound as values and simply match nothing.
    let r = call(&app, Method::GET, "/rest/v1/todos?title=eq.x%27%3Bdrop%20table%20todos%3B--", Some(&t), None).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body, json!([]));

    // Mass update and delete without filters are refused.
    let r = call(&app, Method::PATCH, "/rest/v1/todos", Some(&t), Some(json!({ "done": true }))).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let r = call(&app, Method::DELETE, "/rest/v1/todos", Some(&t), None).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);

    // Constraint violations map to client errors without leaking row data.
    let r = call(&app, Method::POST, "/rest/v1/todos", Some(&t), Some(json!({ "done": true }))).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert_eq!(r.body["code"], "23502");
    let service = token("service_role", None);
    let r = call(&app, Method::POST, "/rest/v1/notes", Some(&service), Some(json!({ "slug": "welcome" }))).await;
    assert_eq!(r.status, StatusCode::CONFLICT);
    assert_eq!(r.body["code"], "23505");
    assert!(!r.body.to_string().contains("Key (slug)"));

    let r = call(&app, Method::POST, "/rest/v1/todos", Some(&t), Some(json!("text"))).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let r = call(&app, Method::POST, "/rest/v1/todos", Some(&t), Some(json!({ "unknown": 1 }))).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn return_minimal_skips_body() {
    let app = app().await;
    let t = token("authenticated", Some(USER_B));
    let r = call_with(
        &app,
        Method::POST,
        "/rest/v1/todos",
        Some(&t),
        Some(json!({ "title": "minimal" })),
        &[("prefer", "return=minimal")],
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED);
    assert_eq!(r.body, Value::Null);
    assert_eq!(r.headers["content-range"], "0-0/*");
}

#[tokio::test]
async fn oversized_bodies_are_rejected() {
    let mut cfg = config();
    cfg.body_limit_bytes = 128;
    let app = app_with(cfg).await;
    let t = token("authenticated", Some(USER_A));
    let r = call(&app, Method::POST, "/rest/v1/todos", Some(&t), Some(json!({ "title": "x".repeat(500) }))).await;
    assert_eq!(r.status, StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test]
async fn rate_limit_returns_429() {
    let mut cfg = config();
    cfg.rate_limit_per_second = 1;
    cfg.rate_limit_burst = 2;
    let app = app_with(cfg).await;
    let anon = token("anon", None);
    let mut statuses = Vec::new();
    for _ in 0..4 {
        statuses.push(call(&app, Method::GET, "/rest/v1/notes", Some(&anon), None).await.status);
    }
    assert_eq!(statuses[0], StatusCode::OK);
    let limited = statuses.iter().find(|s| **s == StatusCode::TOO_MANY_REQUESTS);
    assert!(limited.is_some(), "{statuses:?}");
}

#[tokio::test]
async fn schema_reload_requires_service_role() {
    let app = app().await;
    let admin = admin_client(&test_db_admin_url()).await;
    admin
        .batch_execute(
            "create table if not exists public.late_table (id int primary key); \
             grant select on public.late_table to anon;",
        )
        .await
        .unwrap();
    let anon = token("anon", None);
    let r = call(&app, Method::POST, "/admin/schema/reload", Some(&anon), None).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    let service = token("service_role", None);
    let r = call(&app, Method::POST, "/admin/schema/reload", Some(&service), None).await;
    assert_eq!(r.status, StatusCode::OK);
    let r = call(&app, Method::GET, "/rest/v1/late_table", Some(&anon), None).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body, json!([]));
}
