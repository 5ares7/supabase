//! Calling functions through `/rest/v1/rpc`.

mod common;
mod support;

use axum::{
    Router,
    http::{Method, StatusCode},
};
use serde_json::{Value, json};
use support::{Reply, USER_A, USER_B, get, rows, send, token, user};

const DB: &str = "ob_test_rpc";

async fn app() -> Router {
    common::router(DB, include_str!("rpc_fixtures.sql"), common::config(DB)).await
}

fn anon() -> String {
    token("anon", None)
}

async fn call(app: &Router, function: &str, token: &str, body: Value) -> Reply {
    send(app, Method::POST, &format!("/rest/v1/rpc/{function}"), token, &[], Some(body)).await
}

#[tokio::test]
async fn resolves_arguments_defaults_and_overloads() {
    let app = app().await;
    let token = anon();
    assert_eq!(call(&app, "add", &token, json!({ "a": 1 })).await.body, json!(11));
    assert_eq!(call(&app, "add", &token, json!({ "a": 1, "b": 2 })).await.body, json!(3));
    assert_eq!(rows(&app, "/rest/v1/rpc/add?a=2&b=3", &token).await, json!(5));
    assert_eq!(call(&app, "greet", &token, json!({ "name": "ana" })).await.body, json!("hola ana"));
    let reply = call(&app, "greet", &token, json!({ "name": "ana", "excited": true })).await;
    assert_eq!(reply.body, json!("hola ana!"));
    assert_eq!(call(&app, "total", &token, json!({ "nums": [1, 2, 3] })).await.body, json!(6));
    assert_eq!(call(&app, "total", &token, json!({})).await.body, json!(0));
    assert_eq!(rows(&app, "/rest/v1/rpc/total?nums=4&nums=5", &token).await, json!(9));
    let doc = json!({ "a": [1, null], "b": "x'); drop table items; --" });
    assert_eq!(call(&app, "echo", &token, json!({ "doc": doc })).await.body, doc);
    assert_eq!(call(&app, "whole", &token, doc.clone()).await.body, doc);
    assert_eq!(call(&app, "whole", &token, json!([1, 2])).await.body, json!([1, 2]));
}

#[tokio::test]
async fn scalar_set_table_out_and_void_returns() {
    let app = app().await;
    let token = anon();
    assert_eq!(call(&app, "numbers", &token, json!({ "upto": 3 })).await.body, json!([1, 2, 3]));
    assert_eq!(rows(&app, "/rest/v1/rpc/numbers?upto=5&limit=2&offset=1", &token).await, json!([2, 3]));
    assert_eq!(rows(&app, "/rest/v1/rpc/pairs?v=gt.1&select=k", &token).await, json!([{ "k": "b" }]));
    assert_eq!(rows(&app, "/rest/v1/rpc/pairs?order=v.desc", &token).await[0], json!({ "k": "b", "v": 2 }));
    assert_eq!(call(&app, "split", &token, json!({ "input": "abc" })).await.body, json!({ "head": "a", "tail": "bc" }));
    let reply = call(&app, "noop", &token, json!({})).await;
    assert_eq!((reply.status, reply.text.as_str()), (StatusCode::NO_CONTENT, ""));
    let reply = send(&app, Method::POST, "/rest/v1/rpc/noop", &token, &[], None).await;
    assert_eq!(reply.status, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn row_results_take_filters_embeds_and_counts() {
    let app = app().await;
    let a = user(USER_A);
    let body = rows(&app, "/rest/v1/rpc/my_items?select=name,tags(label)&order=id", &a).await;
    assert_eq!(body, json!([{ "name": "a-one", "tags": [{ "label": "red" }] }, { "name": "a-two", "tags": [] }]));
    // Row Level Security applies inside the function.
    let body = rows(&app, "/rest/v1/rpc/my_items?select=name", &user(USER_B)).await;
    assert_eq!(body, json!([{ "name": "b-one" }]));
    assert_eq!(rows(&app, "/rest/v1/rpc/my_items", &anon()).await, json!([]));

    let reply = send(&app, Method::GET, "/rest/v1/rpc/my_items?limit=1", &a, &[("prefer", "count=exact")], None).await;
    assert_eq!(
        (reply.status, reply.headers["content-range"].to_str().unwrap()),
        (StatusCode::PARTIAL_CONTENT, "0-0/2")
    );
    let reply = send(&app, Method::HEAD, "/rest/v1/rpc/my_items", &a, &[("prefer", "count=planned")], None).await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.text);

    let body = call(&app, "one_item", &a, json!({ "item_id": 1 })).await.body;
    assert_eq!(body["name"], "a-one");
    // Postgres yields one all-null row when a composite function matches
    // nothing, and it is passed through.
    assert_eq!(
        call(&app, "one_item", &a, json!({ "item_id": 2 })).await.body,
        json!({ "id": null, "owner": null, "name": null })
    );
    let object = [("accept", "application/vnd.pgrst.object+json")];
    let reply = send(&app, Method::GET, "/rest/v1/rpc/my_items?id=eq.3", &a, &object, None).await;
    assert_eq!(reply.body["name"], "a-two");
    let reply = send(&app, Method::GET, "/rest/v1/rpc/my_items", &a, &object, None).await;
    assert_eq!(reply.body["code"], "PGRST116");
}

#[tokio::test]
async fn get_is_read_only_and_errors_are_structured() {
    let app = app().await;
    let token = anon();
    let reply = get(&app, "/rest/v1/rpc/hit", &token).await;
    assert_eq!(reply.status, StatusCode::METHOD_NOT_ALLOWED, "{}", reply.text);
    assert!(call(&app, "hit", &token, json!({})).await.body.is_number());

    let reply = call(&app, "missing", &token, json!({})).await;
    assert_eq!((reply.status, &reply.body["code"]), (StatusCode::NOT_FOUND, &json!("PGRST202")));
    let reply = call(&app, "add", &token, json!({ "a": 1, "zzz": 2 })).await;
    assert_eq!(reply.body["code"], "PGRST202");
    let reply = call(&app, "ambiguous", &token, json!({ "x": 1 })).await;
    assert_eq!((reply.status, &reply.body["code"]), (StatusCode::MULTIPLE_CHOICES, &json!("PGRST203")));
    let reply = call(&app, "add", &token, json!({ "a": "many" })).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    let reply = call(&app, "add", &token, json!([1])).await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);

    let reply = call(&app, "teapot", &token, json!({})).await;
    assert_eq!(reply.status, StatusCode::IM_A_TEAPOT);
    assert_eq!(
        reply.body,
        json!({ "code": "PT418", "message": "short and stout", "details": "pot", "hint": "try coffee" })
    );
}

#[tokio::test]
async fn the_database_enforces_execute_privileges_and_schemas() {
    let app = app().await;
    let reply = call(&app, "restricted", &anon(), json!({})).await;
    assert_eq!((reply.status, &reply.body["code"]), (StatusCode::FORBIDDEN, &json!("42501")));
    assert_eq!(call(&app, "restricted", &user(USER_A), json!({})).await.body, json!(1));
    // Functions of other schemas are not reachable.
    assert_eq!(call(&app, "uid", &anon(), json!({})).await.body["code"], "PGRST202");
    let reply =
        send(&app, Method::POST, "/rest/v1/rpc/uid", &anon(), &[("content-profile", "auth")], Some(json!({}))).await;
    assert_eq!(reply.body["code"], "PGRST106");
    let reply = get(&app, "/rest/v1/rpc/numbers?upto=1%3Bdrop%20table%20items", &anon()).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn ddl_reloads_the_schema_cache() {
    let state = common::state(DB, include_str!("rpc_fixtures.sql"), common::config(DB)).await;
    olimpobase::rest::spawn_schema_listener(&state);
    let app = olimpobase::router(state);
    let admin = common::admin_client(&common::admin_url_for(DB)).await;
    admin
        .batch_execute(
            "create table public.added_later (id int primary key); grant select on public.added_later to anon",
        )
        .await
        .unwrap();
    let appears = async || {
        for _ in 0..100 {
            if get(&app, "/rest/v1/added_later", &anon()).await.status == StatusCode::OK {
                return true;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        false
    };
    assert!(appears().await, "created table was not picked up");
    admin.batch_execute("drop table public.added_later").await.unwrap();
    for _ in 0..100 {
        if get(&app, "/rest/v1/added_later", &anon()).await.body["code"] == "PGRST205" {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("dropped table is still served");
}
