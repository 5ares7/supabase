//! Embedded database migrations.
//!
//! Migrations are append-only: once released, a file must not change. The
//! runner stores a checksum and refuses to continue when it finds a mismatch.

use sha2::{Digest, Sha256};
use tokio_postgres::NoTls;

struct Migration {
    name: &'static str,
    sql: &'static str,
}

macro_rules! migration {
    ($name:literal) => {
        Migration { name: $name, sql: include_str!(concat!("../../db/migrations/", $name, ".sql")) }
    };
}

const MIGRATIONS: &[Migration] = &[
    migration!("0001_core"),
    migration!("0002_identity"),
    migration!("0003_storage"),
    migration!("0004_realtime"),
    migration!("0005_panel"),
    migration!("0006_functions"),
    migration!("0009_identity_extra"),
];

/// Arbitrary but fixed key: serializes concurrent runners.
const LOCK_KEY: i64 = 0x6f6c_696d_706f;

#[derive(Debug, thiserror::Error)]
pub enum MigrateError {
    #[error("{context}: {source}")]
    Database { context: String, source: tokio_postgres::Error },
    #[error("migration {0} was modified after being applied")]
    Modified(&'static str),
}

fn database(context: impl Into<String>) -> impl FnOnce(tokio_postgres::Error) -> MigrateError {
    let context = context.into();
    move |source| MigrateError::Database { context, source }
}

/// Apply pending migrations with a superuser connection. Returns their names.
pub async fn run(admin_url: &str) -> Result<Vec<&'static str>, MigrateError> {
    let (mut client, connection) = tokio_postgres::connect(admin_url, NoTls).await.map_err(database("connect"))?;
    let driver = tokio::spawn(connection);
    let result = apply(&mut client).await;
    drop(client);
    let _ = driver.await;
    result
}

async fn apply(client: &mut tokio_postgres::Client) -> Result<Vec<&'static str>, MigrateError> {
    client.execute("select pg_advisory_lock($1)", &[&LOCK_KEY]).await.map_err(database("lock"))?;
    client
        .batch_execute(
            "create schema if not exists olimpo; \
             revoke all on schema olimpo from public; \
             create table if not exists olimpo.migrations ( \
               name text primary key, checksum text not null, applied_at timestamptz not null default now())",
        )
        .await
        .map_err(database("create migrations table"))?;

    let mut applied = Vec::new();
    for migration in MIGRATIONS {
        let checksum = hex::encode(Sha256::digest(migration.sql.as_bytes()));
        let known = client
            .query_opt("select checksum from olimpo.migrations where name = $1", &[&migration.name])
            .await
            .map_err(database("read migrations"))?;
        if let Some(row) = known {
            if row.get::<_, String>(0) != checksum {
                return Err(MigrateError::Modified(migration.name));
            }
            continue;
        }
        let tx = client.transaction().await.map_err(database("begin"))?;
        tx.batch_execute(migration.sql).await.map_err(database(migration.name))?;
        tx.execute("insert into olimpo.migrations (name, checksum) values ($1, $2)", &[&migration.name, &checksum])
            .await
            .map_err(database("record migration"))?;
        tx.commit().await.map_err(database(format!("commit {}", migration.name)))?;
        applied.push(migration.name);
    }
    Ok(applied)
}
