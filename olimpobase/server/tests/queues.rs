//! `pgmq` and the `pgmq_public` wrappers that supabase-js calls.

mod common;
mod support;

use axum::http::{Method, StatusCode};
use serde_json::{Value, json};
use tokio_postgres::Client;

const DB: &str = "ob_test_queues";
const FIXTURES: &str = include_str!("automation_fixtures.sql");

async fn database() -> Client {
    common::prepare(DB, FIXTURES);
    common::admin_client(&common::admin_url_for(DB)).await
}

/// A fresh queue per test.
async fn queue(name: &str) -> Client {
    let client = database().await;
    client.execute("select pgmq.create($1)", &[&name]).await.unwrap();
    client
}

async fn ids(client: &Client, sql: &str) -> Vec<i64> {
    client.query(sql, &[]).await.unwrap().iter().map(|r| r.get(0)).collect()
}

#[tokio::test]
async fn messages_are_hidden_while_read_and_leave_when_done() {
    let client = queue("work").await;
    assert_eq!(ids(&client, "select pgmq.send('work', '{\"n\": 1}')").await, [1]);
    assert_eq!(
        ids(&client, "select pgmq.send_batch('work', array['{\"n\": 2}', '{\"n\": 3}']::jsonb[])").await,
        [2, 3]
    );
    assert_eq!(ids(&client, "select pgmq.send('work', '{\"n\": 4}', 60)").await, [4]);

    assert_eq!(ids(&client, "select msg_id from pgmq.read('work', 30, 2) order by 1").await, [1, 2]);
    assert_eq!(ids(&client, "select msg_id from pgmq.read('work', 30, 10)").await, [3]);
    assert!(ids(&client, "select msg_id from pgmq.read('work', 30, 10)").await.is_empty());
    assert_eq!(ids(&client, "select msg_id from pgmq.set_vt('work', 1, 0)").await, [1]);
    let again = client.query_one("select read_ct, message->>'n' from pgmq.read('work', 30, 1)", &[]).await.unwrap();
    assert_eq!((again.get::<_, i32>(0), again.get::<_, String>(1)), (2, "1".into()));

    assert_eq!(ids(&client, "select pgmq.archive('work', array[1, 99]::bigint[])").await, [1]);
    let gone: bool = client.query_one("select pgmq.delete('work', 2::bigint)", &[]).await.unwrap().get(0);
    assert!(gone);
    let missing: bool = client.query_one("select pgmq.delete('work', 2::bigint)", &[]).await.unwrap().get(0);
    assert!(!missing);
    assert_eq!(ids(&client, "select msg_id from pgmq.a_work").await, [1]);

    let metrics = client
        .query_one("select queue_length, total_messages from pgmq.metrics_all() where queue_name = 'work'", &[])
        .await
        .unwrap();
    assert_eq!((metrics.get::<_, i64>(0), metrics.get::<_, i64>(1)), (2, 4));
    assert_eq!(ids(&client, "select pgmq.purge_queue('work')").await, [2]);
    let dropped: bool = client.query_one("select pgmq.drop_queue('work')", &[]).await.unwrap().get(0);
    assert!(dropped);
    let again: bool = client.query_one("select pgmq.drop_queue('work')", &[]).await.unwrap().get(0);
    assert!(!again);
}

#[tokio::test]
async fn two_readers_never_get_the_same_message() {
    let client = queue("shared").await;
    client.batch_execute("select pgmq.send('shared', '{}'), pgmq.send('shared', '{}')").await.unwrap();
    let mut other = common::admin_client(&common::admin_url_for(DB)).await;
    let tx = other.transaction().await.unwrap();
    let first: i64 = tx.query_one("select msg_id from pgmq.pop('shared')", &[]).await.unwrap().get(0);
    // The row is locked, so it is skipped instead of waited for.
    assert_eq!(ids(&client, "select msg_id from pgmq.read('shared', 30, 10)").await, [3 - first]);
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn read_with_poll_waits_for_a_message() {
    let client = queue("patient").await;
    let other = common::admin_client(&common::admin_url_for(DB)).await;
    let waiting =
        tokio::spawn(async move { ids(&other, "select msg_id from pgmq.read_with_poll('patient', 30, 1, 4)").await });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    client.batch_execute("select pgmq.send('patient', '{}')").await.unwrap();
    assert_eq!(waiting.await.unwrap(), [1]);
}

#[tokio::test]
async fn names_are_restricted_and_roles_are_checked() {
    let client = queue("guarded").await;
    for name in ["x; drop table public.orders", "1abc", "a b", ""] {
        assert!(client.execute("select pgmq.create($1)", &[&name]).await.is_err(), "{name}");
    }
    assert!(client.batch_execute("select pgmq.send(repeat('a', 48), '{}')").await.is_err());
    for role in ["anon", "authenticated"] {
        client.batch_execute(&format!("set role {role}")).await.unwrap();
        for sql in ["select pgmq.send('guarded', '{}')", "select pgmq_public.send('guarded', '{}')"] {
            let err = client.batch_execute(sql).await.unwrap_err();
            assert_eq!(err.code().unwrap().code(), "42501", "{role}: {sql}");
        }
        client.batch_execute("reset role").await.unwrap();
    }
    client
        .batch_execute(
            "set role service_role; select pgmq.send('guarded', '{}'); select pgmq.create_unlogged('mine'); \
             select pgmq.send('mine', '{}'); select * from pgmq.metrics('mine'); select pgmq.drop_queue('mine'); reset role",
        )
        .await
        .unwrap();
    // Without rights on the sequence this would silently report 0.
    client.batch_execute("set role service_role").await.unwrap();
    let total = client.query_one("select total_messages from pgmq.metrics('guarded')", &[]).await.unwrap();
    assert_eq!(total.get::<_, i64>(0), 1);
}

#[tokio::test]
async fn supabase_js_calls_go_through_rest() {
    queue("api").await;
    let mut config = common::config(DB);
    config.db_schema = "public,pgmq_public".into();
    let app = common::router(DB, FIXTURES, config).await;
    let service = support::token("service_role", None);
    let rpc = |function: &'static str, body: Value| {
        let (app, service) = (app.clone(), service.clone());
        async move {
            let headers = [("content-profile", "pgmq_public")];
            let path = format!("/rest/v1/rpc/{function}");
            let reply = support::send(&app, Method::POST, &path, &service, &headers, Some(body)).await;
            assert_eq!(reply.status, StatusCode::OK, "{function}: {}", reply.text);
            reply.body
        }
    };
    assert_eq!(rpc("send", json!({"queue_name": "api", "message": {"a": 1}})).await, json!([1]));
    let batch = json!({"queue_name": "api", "messages": [{"a": 2}, {"a": 3}], "sleep_seconds": 0});
    assert_eq!(rpc("send_batch", batch).await, json!([2, 3]));
    let read = rpc("read", json!({"queue_name": "api", "sleep_seconds": 30, "n": 1})).await;
    assert_eq!(read[0]["message"], json!({"a": 1}));
    assert_eq!(rpc("pop", json!({"queue_name": "api"})).await[0]["msg_id"], 2);
    assert_eq!(rpc("archive", json!({"queue_name": "api", "message_id": 1})).await, json!(true));
    assert_eq!(rpc("delete", json!({"queue_name": "api", "message_id": 3})).await, json!(true));
}
