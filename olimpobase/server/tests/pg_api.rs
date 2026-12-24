//! SQL API used by the dashboard, against a real Postgres.

mod common;

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use common::SECRET;
use http_body_util::BodyExt;
use olimpobase::{auth::mint_token, config::Config};
use serde_json::{Value, json};
use tower::ServiceExt;

const DB: &str = "ob_test_pg_api";
const FIXTURES: &str = "create table public.items (id bigint primary key, tags text[], doc jsonb);
    insert into public.items values (1, '{a,b}', '{\"k\": 1}');";

async fn app(enabled: bool) -> Router {
    let config =
        Config { admin_database_url: Some(common::admin_url_for(DB)), sql_api_enabled: enabled, ..common::config(DB) };
    common::router(DB, FIXTURES, config).await
}

async fn call(app: &Router, method: &str, uri: &str, role: Option<&str>, body: Option<Value>) -> (StatusCode, Value) {
    let mut req = Request::builder().method(method).uri(uri).header("content-type", "application/json");
    if let Some(role) = role {
        req = req.header("apikey", mint_token(SECRET, role, None, 60).unwrap());
    }
    let body = body.map_or_else(Body::empty, |b| Body::from(b.to_string()));
    let res = app.clone().oneshot(req.body(body).unwrap()).await.unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

async fn sql(app: &Router, query: &str) -> (StatusCode, Value) {
    call(app, "POST", "/pg/query", Some("service_role"), Some(json!({ "query": query }))).await
}

#[tokio::test]
async fn is_absent_unless_enabled_and_needs_service_role() {
    let off = app(false).await;
    assert_eq!(sql(&off, "select 1").await.0, StatusCode::NOT_FOUND);
    let on = app(true).await;
    let body = Some(json!({ "query": "select 1" }));
    assert_eq!(call(&on, "POST", "/pg/query", None, body.clone()).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(call(&on, "POST", "/pg/query", Some("anon"), body.clone()).await.0, StatusCode::FORBIDDEN);
    assert_eq!(call(&on, "GET", "/pg/tables", Some("authenticated"), None).await.0, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn returns_typed_rows_in_column_order() {
    let app = app(true).await;
    let (status, body) = sql(&app, "select id, tags, doc, null::int as z, 1.5::numeric as a from items").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.to_string(), r#"[{"id":1,"tags":["a","b"],"doc":{"k":1},"z":null,"a":"1.5"}]"#);
    let params = json!({ "query": "select $1::int + 1 as n, $2 as s", "parameters": [41, "it's"] });
    let (_, body) = call(&app, "POST", "/pg/query", Some("service_role"), Some(params)).await;
    assert_eq!(body, json!([{ "n": 42, "s": "it's" }]));
}

#[tokio::test]
async fn scripts_are_atomic_and_sessions_are_reset() {
    let app = app(true).await;
    let (status, body) = sql(&app, "create table t_atomic (id int); select 1/0").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["code"], "22012");
    assert!(body["formattedError"].as_str().unwrap().contains("division by zero"));
    assert_eq!(sql(&app, "select to_regclass('t_atomic') as t").await.1, json!([{ "t": null }]));

    // A role change or an abandoned transaction must not reach the next caller.
    for _ in 0..6 {
        assert_eq!(sql(&app, "begin; set role anon").await.0, StatusCode::OK);
        assert_eq!(sql(&app, "select current_user::text = session_user::text as ok").await.1, json!([{ "ok": true }]));
    }
}

#[tokio::test]
async fn lists_tables_by_schema() {
    let app = app(true).await;
    let (status, body) =
        call(&app, "GET", "/pg/tables?included_schemas=public&include_columns=true", Some("service_role"), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body.as_array().unwrap().len(), 1);
    assert_eq!(body[0]["name"], "items");
    assert_eq!(body[0]["columns"].as_array().unwrap().len(), 3);
    for path in [
        "views",
        "materialized-views",
        "foreign-tables",
        "types",
        "extensions",
        "policies",
        "publications",
        "triggers",
        "column-privileges",
    ] {
        let (status, body) = call(&app, "GET", &format!("/pg/{path}"), Some("service_role"), None).await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
        assert!(body.is_array(), "{path}");
    }
}
