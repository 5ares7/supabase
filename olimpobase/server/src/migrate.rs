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
    migration!("0007_automation"),
    migration!("0008_vault"),
    migration!("0009_identity_extra"),
    migration!("0010_storage_extra"),
    migration!("0011_identity_external"),
];

/// Arbitrary but fixed key: serializes concurrent runners.
const LOCK_KEY: i64 = 0x6f6c_696d_706f;

#[derive(Debug, thiserror::Error)]
pub enum MigrateError {
    #[error("{context}: {source}")]
    Database { context: String, source: tokio_postgres::Error },
    #[error("migration {0} was modified after being applied")]
    Modified(&'static str),
    #[error(
        "the vault key file {0} is missing from the Postgres data directory but secrets exist; restore it from backup"
    )]
    VaultKeyMissing(String),
    #[error("could not create the vault key file {0} in the Postgres data directory")]
    VaultKey(String),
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
    ensure_vault_key(client).await?;
    Ok(applied)
}

/// Create the key of `vault` in the data directory when it does not exist. An
/// existing file is never replaced, and none is created while there are secrets
/// that a new key could not read.
async fn ensure_vault_key(client: &tokio_postgres::Client) -> Result<(), MigrateError> {
    let row = client
        .query_one(
            "select f, pg_stat_file(f, true) is distinct from null, exists (select from vault.secrets) \
             from olimpo_vault.key_file() f",
            &[],
        )
        .await
        .map_err(database("look for the vault key"))?;
    let (file, exists, has_secrets): (String, bool, bool) = (row.get(0), row.get(1), row.get(2));
    if exists {
        return Ok(());
    }
    if has_secrets {
        return Err(MigrateError::VaultKeyMissing(file));
    }
    // The name goes into a shell command run by Postgres.
    if !file.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.') {
        return Err(MigrateError::VaultKey(file));
    }
    // Written aside and linked into place: `ln` never replaces an existing
    // file, and no reader sees a partial key. `COPY TO` alone cannot set 0600.
    client
        .batch_execute(&format!(
            "copy (select encode(extensions.gen_random_bytes(32), 'hex')) to program \
             'umask 077; cat > {file}.tmp.$$ && sync {file}.tmp.$$ && ln {file}.tmp.$$ {file}; rm -f {file}.tmp.$$'"
        ))
        .await
        .map_err(database("create the vault key"))?;
    let created: bool = client
        .query_one("select pg_stat_file($1, true) is distinct from null", &[&file])
        .await
        .map_err(database("check the vault key"))?
        .get(0);
    if created { Ok(()) } else { Err(MigrateError::VaultKey(file)) }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Servers in operation recorded these checksums: a changed file would
    /// stop them from starting after an update.
    #[test]
    fn published_migrations_never_change() {
        let published = include_str!("../../db/migrations/publicadas.sha256");
        for line in published.lines() {
            let (checksum, file) = line.split_once("  ").unwrap();
            let name = file.strip_suffix(".sql").unwrap();
            let migration = MIGRATIONS.iter().find(|m| m.name == name).expect("a published migration was removed");
            assert_eq!(hex::encode(Sha256::digest(migration.sql.as_bytes())), checksum, "{name} was edited");
        }
        assert!(published.lines().count() >= 9);
    }
}
