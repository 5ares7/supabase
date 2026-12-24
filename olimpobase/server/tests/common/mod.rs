//! Shared harness: one migrated database per test binary.
#![allow(dead_code, reason = "each test binary uses a different subset")]

use std::{sync::OnceLock, time::Duration};

use axum::Router;
use olimpobase::{AppState, config::Config, migrate};

pub const SECRET: &str = "test-secret-test-secret-test-secret-0123";
const AUTHENTICATOR_PASSWORD: &str = "test-only-authenticator-password";

pub fn admin_url() -> String {
    std::env::var("OB_TEST_ADMIN_URL")
        .expect("OB_TEST_ADMIN_URL must point at a Postgres superuser connection (see scripts/dev-db.sh)")
}

/// Superuser connection string for a test database.
pub fn admin_url_for(db: &str) -> String {
    format!("{} dbname={db}", admin_url())
}

pub async fn admin_client(url: &str) -> tokio_postgres::Client {
    let (client, conn) = tokio_postgres::connect(url, tokio_postgres::NoTls).await.expect("admin connection");
    tokio::spawn(conn);
    client
}

/// Drop, create, migrate and seed `db` once per test binary.
pub fn prepare(db: &'static str, fixtures: &'static str) {
    static READY: OnceLock<&str> = OnceLock::new();
    let ready = READY.get_or_init(|| {
        // A dedicated runtime: the per-test runtimes die with their test.
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            rt.block_on(async {
                let admin = admin_client(&admin_url()).await;
                // Roles are cluster-wide, so test binaries must not race here.
                admin.batch_execute("select pg_advisory_lock(727272)").await.unwrap();
                admin.batch_execute(&format!("drop database if exists {db} with (force)")).await.unwrap();
                admin.batch_execute(&format!("create database {db}")).await.unwrap();
                migrate::run(&admin_url_for(db)).await.expect("migrations");
                let client = admin_client(&admin_url_for(db)).await;
                client
                    .batch_execute(&format!("alter role authenticator password '{AUTHENTICATOR_PASSWORD}'"))
                    .await
                    .unwrap();
                client.batch_execute(fixtures).await.expect("fixtures");
            });
        })
        .join()
        .expect("database setup failed");
        db
    });
    assert_eq!(*ready, db, "a test binary has a single database");
}

/// Permissive limits so tests only hit the ones they set up.
pub fn config(db: &str) -> Config {
    let url = format!("{} user=authenticator password={AUTHENTICATOR_PASSWORD}", admin_url_for(db));
    let mut config = Config::with_defaults(url, SECRET.into());
    config.db_pool_size = 4;
    config.statement_timeout = Duration::from_secs(5);
    config.rate_limit_per_second = 10_000;
    config.rate_limit_burst = 10_000;
    config.auth.rate_limit_per_minute = 10_000;
    config
}

pub async fn state(db: &'static str, fixtures: &'static str, config: Config) -> AppState {
    prepare(db, fixtures);
    AppState::connect(config).await.expect("app state")
}

pub async fn router(db: &'static str, fixtures: &'static str, config: Config) -> Router {
    olimpobase::router(state(db, fixtures, config).await)
}
