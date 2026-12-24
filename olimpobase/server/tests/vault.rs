//! `vault`: secrets are unreadable in the table and in dumps, altering them is
//! detected, and only trusted roles read them.

mod common;
mod support;

use axum::http::{Method, StatusCode};
use olimpobase::{config::Config, migrate};
use serde_json::{Value, json};
use tokio_postgres::Client;

const DB: &str = "ob_test_vault";

async fn database(db: &str) -> Client {
    common::admin_client(&common::admin_url_for(db)).await
}

async fn shared() -> Client {
    common::prepare(DB, "");
    database(DB).await
}

async fn create(client: &Client, value: &str, name: &str) -> String {
    client.query_one("select vault.create_secret($1, $2)::text", &[&value, &name]).await.unwrap().get(0)
}

async fn read(client: &Client, name: &str) -> Result<String, String> {
    client
        .query_one("select decrypted_secret from vault.decrypted_secrets where name = $1", &[&name])
        .await
        .map(|r| r.get(0))
        .map_err(|e| e.as_db_error().unwrap().message().to_owned())
}

async fn key_file(client: &Client) -> (String, i64) {
    let row = client
        .query_one("select pg_read_file('olimpo_vault.key'), (pg_stat_file('olimpo_vault.key')).size", &[])
        .await
        .unwrap();
    (row.get(0), row.get(1))
}

#[tokio::test]
async fn secrets_are_stored_encrypted_and_read_back() {
    let client = shared().await;
    let value = "sk_live_1234 ñ 'quoted'";
    create(&client, value, "payments").await;
    create(&client, value, "payments_copy").await;
    assert_eq!(read(&client, "payments").await.unwrap(), value);
    let rows = client
        .query("select secret, encode(nonce, 'hex') from vault.secrets where name like 'payments%'", &[])
        .await
        .unwrap();
    assert_ne!(rows[0].get::<_, String>(0), rows[1].get::<_, String>(0), "a fresh nonce for every secret");
    assert_ne!(rows[0].get::<_, String>(1), rows[1].get::<_, String>(1));
    let stored: i64 = client
        .query_one(
            "select count(*) from vault.secrets s where position('sk_live' in s.secret) > 0 \
             or position(convert_to('sk_live', 'UTF8') in decode(s.secret, 'base64')) > 0",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(stored, 0);
}

#[tokio::test]
async fn update_keeps_what_is_null() {
    let client = shared().await;
    let id = create(&client, "one", "rotating").await;
    let update = |secret: Option<&'static str>, description: Option<&'static str>| {
        let (client, id) = (&client, id.clone());
        async move {
            client
                .execute("select vault.update_secret($1::text::uuid, $2, null, $3)", &[&id, &secret, &description])
                .await
                .unwrap();
        }
    };
    update(None, Some("the key")).await;
    assert_eq!(read(&client, "rotating").await.unwrap(), "one");
    update(Some("two"), None).await;
    assert_eq!(read(&client, "rotating").await.unwrap(), "two");
    let row = client.query_one("select description from vault.secrets where name = 'rotating'", &[]).await.unwrap();
    assert_eq!(row.get::<_, String>(0), "the key");
    let missing = "select vault.update_secret('00000000-0000-4000-8000-000000000000', 'x')";
    assert!(client.batch_execute(missing).await.is_err());
    assert!(client.batch_execute("select vault.create_secret(null, 'empty')").await.is_err());
}

#[tokio::test]
async fn altered_and_moved_ciphertexts_are_rejected() {
    let client = shared().await;
    create(&client, "first", "moved_a").await;
    create(&client, "second", "moved_b").await;
    client
        .batch_execute(
            "update vault.secrets a set secret = b.secret, nonce = b.nonce from vault.secrets b \
             where a.name = 'moved_a' and b.name = 'moved_b'",
        )
        .await
        .unwrap();
    assert!(read(&client, "moved_a").await.unwrap_err().contains("altered"));
    assert_eq!(read(&client, "moved_b").await.unwrap(), "second");

    create(&client, "third", "flipped").await;
    client
        .batch_execute(
            "update vault.secrets set nonce = set_byte(nonce, 0, get_byte(nonce, 0) # 1) where name = 'flipped'",
        )
        .await
        .unwrap();
    assert!(read(&client, "flipped").await.unwrap_err().contains("altered"));
    client.batch_execute("update vault.secrets set secret = 'AA==' where name = 'flipped'").await.unwrap();
    assert!(read(&client, "flipped").await.unwrap_err().contains("altered"));
    client.batch_execute("update vault.secrets set key_id = gen_random_uuid() where name = 'flipped'").await.unwrap();
    assert!(read(&client, "flipped").await.unwrap_err().contains("another key"));
    client.batch_execute("delete from vault.secrets where name in ('moved_a', 'flipped')").await.unwrap();
}

#[tokio::test]
async fn only_trusted_roles_and_never_the_key() {
    let client = shared().await;
    create(&client, "private", "guarded").await;
    let refused = |role: &'static str, sql: &'static str| {
        let client = &client;
        async move {
            let script = format!("begin; set local role {role}; {sql}; commit");
            let err = client.batch_execute(&script).await.unwrap_err();
            client.batch_execute("rollback").await.unwrap();
            assert_eq!(err.code().unwrap().code(), "42501", "{role}: {sql}");
        }
    };
    // One connection, so the calls are made one after another.
    for role in ["anon", "authenticated"] {
        refused(role, "select * from vault.secrets").await;
        refused(role, "select * from vault.decrypted_secrets").await;
        refused(role, "select vault.create_secret('x')").await;
    }
    for role in ["anon", "authenticated", "service_role"] {
        refused(role, "select olimpo_vault.key()").await;
        refused(role, "select pg_read_file('olimpo_vault.key')").await;
    }
    refused("service_role", "update vault.secrets set name = 'x'").await;
}

#[tokio::test]
async fn the_key_file_is_private_and_never_replaced() {
    let client = shared().await;
    let (before, size) = key_file(&client).await;
    assert_eq!(before.trim().len(), 64);
    assert_eq!(size, 65);
    migrate::run(&common::admin_url_for(DB)).await.unwrap();
    assert_eq!(key_file(&client).await.0, before);
    let directory: String = client.query_one("show data_directory", &[]).await.unwrap().get(0);
    // Only meaningful when the test server runs on this machine.
    if let Ok(metadata) = std::fs::metadata(std::path::Path::new(&directory).join("olimpo_vault.key")) {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
    }
}

/// Uses its own database, where the key can be made to look lost.
#[tokio::test]
async fn a_lost_key_is_reported_and_not_recreated() {
    const LOST: &str = "ob_test_vault_lost";
    common::prepare(DB, "");
    let server = common::admin_client(&common::admin_url()).await;
    // Migrations touch cluster-wide roles: take the harness lock, as it does.
    server.batch_execute("select pg_advisory_lock(727272)").await.unwrap();
    server.batch_execute(&format!("drop database if exists {LOST} with (force)")).await.unwrap();
    server.batch_execute(&format!("create database {LOST}")).await.unwrap();
    migrate::run(&common::admin_url_for(LOST)).await.unwrap();
    server.batch_execute("select pg_advisory_unlock(727272)").await.unwrap();
    let client = database(LOST).await;
    create(&client, "kept", "survivor").await;
    client
        .batch_execute(
            "create or replace function olimpo_vault.key_file() returns text language sql immutable \
             as $$ select 'olimpo_vault.lost'::text $$",
        )
        .await
        .unwrap();
    assert!(read(&client, "survivor").await.unwrap_err().contains("is missing"));
    let err = migrate::run(&common::admin_url_for(LOST)).await.unwrap_err();
    assert!(err.to_string().contains("restore it from backup"), "{err}");
    let row = client.query_one("select pg_stat_file('olimpo_vault.lost', true) is null", &[]).await.unwrap();
    assert!(row.get::<_, bool>(0));
}

/// The statements of `panel/src/pages/Vault.tsx`, through the SQL API.
#[tokio::test]
async fn the_panel_page_works() {
    let config =
        Config { admin_database_url: Some(common::admin_url_for(DB)), sql_api_enabled: true, ..common::config(DB) };
    let app = common::router(DB, "", config).await;
    let service = support::token("service_role", None);
    let sql = |query: &'static str, parameters: Value| {
        let (app, service) = (app.clone(), service.clone());
        async move {
            let body = Some(json!({"query": query, "parameters": parameters}));
            let reply = support::send(&app, Method::POST, "/pg/query", &service, &[], body).await;
            assert_eq!(reply.status, StatusCode::OK, "{query}: {}", reply.text);
            reply.body
        }
    };
    let create = "select vault.create_secret($1::text, $2::text, $3::text)";
    sql(create, json!(["v1", "panel_key", "from the panel"])).await;
    let listed = sql("select id, name, description, updated_at from vault.secrets order by name", json!([])).await;
    let secret = listed.as_array().unwrap().iter().find(|s| s["name"] == "panel_key").unwrap().clone();
    let update = "select vault.update_secret($1::uuid, $2::text, $3::text, $4::text)";
    sql(update, json!([secret["id"], null, "panel_key", "changed"])).await;
    let value = "select decrypted_secret as v from vault.decrypted_secrets where id = $1";
    assert_eq!(sql(value, json!([secret["id"]])).await[0]["v"], "v1");
    sql("delete from vault.secrets where id = $1", json!([secret["id"]])).await;
}
