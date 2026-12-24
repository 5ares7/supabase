//! `net` and `supabase_functions`: requests leave only after commit, what
//! comes back is stored, and forbidden addresses are never reached.

mod common;

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Router,
    extract::{Request, State},
    http::{StatusCode, header},
    response::{IntoResponse, Redirect},
    routing::any,
};
use olimpobase::automation::net::Worker;
use serde_json::{Value, json};
use tokio_postgres::Client;

const DB: &str = "ob_test_net";
const FIXTURES: &str = include_str!("automation_fixtures.sql");

/// What the test server received: method, path with query, headers, body.
type Seen = Arc<Mutex<Vec<(String, String, String, String)>>>;

async fn handler(State(seen): State<Seen>, request: Request) -> axum::response::Response {
    let (parts, body) = request.into_parts();
    let body = axum::body::to_bytes(body, 1 << 20).await.unwrap();
    let path = parts.uri.to_string();
    let header = |name: &str| parts.headers.get(name).and_then(|v| v.to_str().ok()).unwrap_or_default().to_owned();
    seen.lock().unwrap().push((
        parts.method.to_string(),
        path.clone(),
        format!("{}|{}", header("x-key"), header("content-type")),
        String::from_utf8(body.to_vec()).unwrap(),
    ));
    match parts.uri.path() {
        "/redirect" => Redirect::temporary("/landed").into_response(),
        "/to-file" => (StatusCode::FOUND, [(header::LOCATION, "file:///etc/passwd")]).into_response(),
        "/to-metadata" => Redirect::temporary("http://169.254.169.254/latest").into_response(),
        "/loop" => Redirect::temporary("/loop").into_response(),
        "/slow" => {
            tokio::time::sleep(Duration::from_secs(30)).await;
            "late".into_response()
        }
        "/huge" => vec![b'a'; 6 * 1024 * 1024].into_response(),
        "/binary" => vec![b'a', 0, 0xff].into_response(),
        _ => ([("x-reply", "yes")], "hello").into_response(),
    }
}

struct Target {
    base: String,
    seen: Seen,
}

async fn target() -> Target {
    let seen = Seen::default();
    let app = Router::new().fallback(any(handler)).with_state(Arc::clone(&seen));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Target { base, seen }
}

async fn database() -> Client {
    common::prepare(DB, FIXTURES);
    common::admin_client(&common::admin_url_for(DB)).await
}

/// Send what is queued and wait for the answer to `id`, which another test's
/// worker may have taken.
async fn response(client: &Client, id: i64) -> Value {
    let worker = Worker::new(&common::admin_url_for(DB)).unwrap();
    for task in worker.drain().await.unwrap() {
        task.await.unwrap();
    }
    for _ in 0..500 {
        let row = client.query_opt("select to_jsonb(r) from net._http_response r where id = $1", &[&id]).await.unwrap();
        if let Some(row) = row {
            return row.get(0);
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("no response for request {id}");
}

async fn call(client: &Client, sql: &str) -> i64 {
    client.query_one(sql, &[]).await.unwrap().get(0)
}

#[tokio::test]
async fn sends_method_parameters_headers_and_body() {
    let (client, target) = (database().await, target().await);
    let base = &target.base;
    let get = call(
        &client,
        &format!("select net.http_get('{base}/a?x=1', '{{\"q\": \"a b&c\", \"n\": 2}}', '{{\"x-key\": \"k1\"}}')"),
    )
    .await;
    let post = call(&client, &format!("select net.http_post('{base}/b', '{{\"total\": 5}}')")).await;
    let delete = call(&client, &format!("select net.http_delete('{base}/c')")).await;

    let answer = response(&client, get).await;
    assert_eq!(answer["status_code"], 200);
    assert_eq!(answer["content"], "hello");
    assert_eq!(answer["headers"]["x-reply"], "yes");
    assert!(answer["content_type"].as_str().unwrap().starts_with("text/plain"));
    assert_eq!(answer["timed_out"], false);
    assert_eq!(answer["error_msg"], Value::Null);
    response(&client, post).await;
    response(&client, delete).await;

    let seen = target.seen.lock().unwrap().clone();
    let of = |method: &str| seen.iter().find(|s| s.0 == method).unwrap().clone();
    assert_eq!(of("GET").1, "/a?x=1&n=2&q=a+b%26c");
    assert_eq!(of("GET").2, "k1|");
    assert_eq!(of("POST").2, "|application/json");
    assert_eq!(serde_json::from_str::<Value>(&of("POST").3).unwrap(), json!({"total": 5}));
    assert_eq!(of("DELETE").1, "/c");
}

#[tokio::test]
async fn nothing_is_sent_for_a_rolled_back_transaction() {
    let (mut client, target) = (database().await, target().await);
    let tx = client.transaction().await.unwrap();
    let lost: i64 = tx.query_one(&format!("select net.http_get('{}/lost')", target.base), &[]).await.unwrap().get(0);
    // Not visible to the worker before the commit, gone after the rollback.
    let worker = Worker::new(&common::admin_url_for(DB)).unwrap();
    for task in worker.drain().await.unwrap() {
        task.await.unwrap();
    }
    tx.rollback().await.unwrap();
    let kept = call(&client, &format!("select net.http_get('{}/kept')", target.base)).await;
    response(&client, kept).await;
    let seen = target.seen.lock().unwrap();
    assert!(seen.iter().all(|s| s.1 != "/lost"), "request {lost} was sent");
}

#[tokio::test]
async fn follows_redirects_but_only_to_allowed_places() {
    let (client, target) = (database().await, target().await);
    let base = &target.base;
    let get = |path: &str| format!("select net.http_get('{base}{path}')");
    let ok = response(&client, call(&client, &get("/redirect")).await).await;
    assert_eq!(ok["status_code"], 200);
    assert!(target.seen.lock().unwrap().iter().any(|s| s.1 == "/landed"));
    for (path, reason) in [("/to-file", "only http and https"), ("/to-metadata", "not allowed"), ("/loop", "redirects")]
    {
        let failed = response(&client, call(&client, &get(path)).await).await;
        assert_eq!(failed["status_code"], Value::Null, "{path}");
        assert!(failed["error_msg"].as_str().unwrap().contains(reason), "{path}: {failed}");
    }
}

#[tokio::test]
async fn link_local_and_metadata_addresses_are_refused() {
    let client = database().await;
    for url in ["http://169.254.169.254/", "http://[fe80::1]/", "http://2852039166/", "http://[::ffff:a9fe:a9fe]/"] {
        let id = call(&client, &format!("select net.http_get('{url}')")).await;
        let failed = response(&client, id).await;
        assert!(failed["error_msg"].as_str().unwrap().contains("not allowed"), "{url}: {failed}");
    }
    for sql in ["select net.http_get('file:///etc/passwd')", "select net.http_get('gopher://x')"] {
        assert!(client.batch_execute(sql).await.is_err(), "{sql}");
    }
}

#[tokio::test]
async fn timeouts_and_large_or_binary_bodies() {
    let (client, target) = (database().await, target().await);
    let base = &target.base;
    let slow = call(&client, &format!("select net.http_get('{base}/slow', timeout_milliseconds := 300)")).await;
    let slow = response(&client, slow).await;
    assert_eq!(slow["timed_out"], true);
    assert!(slow["error_msg"].as_str().unwrap().contains("300 ms"));
    let huge = call(&client, &format!("select net.http_get('{base}/huge')")).await;
    let huge = response(&client, huge).await;
    assert_eq!(huge["status_code"], Value::Null);
    assert!(huge["error_msg"].as_str().unwrap().contains("limit"), "{huge}");
    let binary = call(&client, &format!("select net.http_get('{base}/binary')")).await;
    assert_eq!(response(&client, binary).await["content"], "a\u{fffd}\u{fffd}");
}

#[tokio::test]
async fn only_trusted_roles_reach_net() {
    let client = database().await;
    for role in ["anon", "authenticated"] {
        client.batch_execute(&format!("set role {role}")).await.unwrap();
        for sql in ["select net.http_get('http://example.com')", "select * from net._http_response"] {
            let err = client.batch_execute(sql).await.unwrap_err();
            assert_eq!(err.code().unwrap().code(), "42501", "{role}: {sql}");
        }
        client.batch_execute("reset role").await.unwrap();
    }
}

#[tokio::test]
async fn old_responses_are_pruned() {
    let client = database().await;
    client
        .batch_execute(
            "insert into net._http_response (id, created) values (-1, now() - interval '7 hours'), (-2, now())",
        )
        .await
        .unwrap();
    Worker::new(&common::admin_url_for(DB)).unwrap().prune().await.unwrap();
    let left: Vec<i64> = client
        .query("select id from net._http_response where id < 0", &[])
        .await
        .unwrap()
        .iter()
        .map(|r| r.get(0))
        .collect();
    assert_eq!(left, [-2]);
}

#[tokio::test]
async fn database_webhooks_post_the_change() {
    let (client, target) = (database().await, target().await);
    client
        .batch_execute(&format!(
            "create trigger notify_orders after insert or update or delete on public.orders for each row \
             execute function supabase_functions.http_request('{}/hook', 'POST', \
             '{{\"Content-Type\": \"application/json\", \"x-key\": \"k2\"}}', '{{}}', '5000')",
            target.base
        ))
        .await
        .unwrap();
    // The writer has no rights on `net`; the trigger function does.
    client
        .batch_execute(
            "set role authenticated; insert into orders values (1, 10); update orders set total = 20; \
             delete from orders; reset role",
        )
        .await
        .unwrap();
    let requests: Vec<i64> = client
        .query("select request_id from supabase_functions.hooks where hook_name = 'notify_orders' order by id", &[])
        .await
        .unwrap()
        .iter()
        .map(|r| r.get(0))
        .collect();
    assert_eq!(requests.len(), 3);
    for id in requests {
        assert_eq!(response(&client, id).await["status_code"], 200);
    }
    let mut payloads: Vec<Value> =
        target.seen.lock().unwrap().iter().map(|s| serde_json::from_str(&s.3).unwrap()).collect();
    payloads.sort_by_key(|p| p["type"].as_str().unwrap().to_owned());
    let base = json!({"table": "orders", "schema": "public"});
    let change = |kind: &str, record: Value, old: Value| {
        let mut payload = base.clone();
        payload["type"] = kind.into();
        payload["record"] = record;
        payload["old_record"] = old;
        payload
    };
    let (ten, twenty) = (json!({"id": 1, "total": 10}), json!({"id": 1, "total": 20}));
    assert_eq!(
        payloads,
        [
            change("DELETE", Value::Null, twenty.clone()),
            change("INSERT", ten.clone(), Value::Null),
            change("UPDATE", twenty, ten),
        ]
    );
    // The query the panel uses to list webhooks.
    let listed = client
        .query_one("select tgfoid = to_regproc('supabase_functions.http_request') from pg_trigger where tgname = 'notify_orders'", &[])
        .await
        .unwrap();
    assert!(listed.get::<_, bool>(0));
}
