//! Transactions and row operations. User operations run as the caller so Row
//! Level Security applies; the storage role is used only for bookkeeping and
//! for requests authorized by a signature or a public bucket.

use deadpool_postgres::{Object, Transaction};
use serde_json::Value;
use uuid::Uuid;

use super::{error::StorageError, files::Store};
use crate::{
    AppState,
    auth::AuthContext,
    db::{self, ServiceRole},
};

/// Under whose authority an operation runs.
#[derive(Clone, Copy)]
pub enum Actor<'a> {
    Caller(&'a AuthContext),
    /// Already authorized by the server (signature or public bucket).
    Server,
}

pub async fn begin<'a>(
    state: &AppState,
    client: &'a mut Object,
    actor: Actor<'_>,
) -> Result<Transaction<'a>, StorageError> {
    let timeout = state.config.statement_timeout;
    Ok(match actor {
        Actor::Caller(auth) => db::begin(client, auth, false, timeout).await?,
        Actor::Server => db::begin_service(client, ServiceRole::Storage, timeout).await?,
    })
}

async fn set_role(tx: &Transaction<'_>, role: &str) -> Result<(), StorageError> {
    tx.execute("select set_config('role', $1, true)", &[&role]).await?;
    Ok(())
}

pub struct Bucket {
    pub public: bool,
    pub file_size_limit: Option<i64>,
    pub allowed_mime_types: Option<Vec<String>>,
}

/// Bucket settings, read regardless of the caller's policies.
pub async fn bucket(state: &AppState, id: &str) -> Result<Bucket, StorageError> {
    let mut client = state.pool.get().await?;
    let tx = begin(state, &mut client, Actor::Server).await?;
    let row = tx
        .query_opt("select public, file_size_limit, allowed_mime_types from storage.buckets where id = $1", &[&id])
        .await?
        .ok_or_else(|| StorageError::not_found("Bucket"))?;
    tx.commit().await?;
    Ok(Bucket { public: row.get(0), file_size_limit: row.get(1), allowed_mime_types: row.get(2) })
}

/// The part of an object row needed to serve or replace its contents.
pub struct ObjectRow {
    pub id: Uuid,
    pub version: Uuid,
    pub name: String,
    pub bucket: String,
    pub metadata: Value,
    pub user_metadata: Value,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
    pub last_accessed_at: chrono::DateTime<chrono::Utc>,
}

pub const ROW_COLUMNS: &str = "id, version, name, bucket_id, coalesce(metadata, '{}'), \
                               coalesce(user_metadata, '{}'), created_at, updated_at, last_accessed_at";

impl ObjectRow {
    pub fn from_row(row: &tokio_postgres::Row) -> Result<Self, StorageError> {
        // A version that is not a UUID was not written by this server and has
        // no file; refusing it also keeps it out of file paths.
        let version = Uuid::parse_str(row.get(1)).map_err(|_| StorageError::not_found("Object"))?;
        Ok(Self {
            id: row.get(0),
            version,
            name: row.get(2),
            bucket: row.get(3),
            metadata: row.get(4),
            user_metadata: row.get(5),
            created_at: row.get(6),
            updated_at: row.get(7),
            last_accessed_at: row.get(8),
        })
    }

    pub fn meta(&self, key: &str) -> Option<&str> {
        self.metadata.get(key).and_then(Value::as_str)
    }
}

pub async fn find_in(tx: &Transaction<'_>, bucket: &str, name: &str) -> Result<Option<ObjectRow>, StorageError> {
    let sql = format!("select {ROW_COLUMNS} from storage.objects where bucket_id = $1 and name = $2");
    tx.query_opt(&sql, &[&bucket, &name]).await?.map(|row| ObjectRow::from_row(&row)).transpose()
}

/// The object as `actor` sees it.
pub async fn find(state: &AppState, actor: Actor<'_>, bucket: &str, name: &str) -> Result<ObjectRow, StorageError> {
    let mut client = state.pool.get().await?;
    let tx = begin(state, &mut client, actor).await?;
    let row = find_in(&tx, bucket, name).await?;
    tx.commit().await?;
    row.ok_or_else(|| StorageError::not_found("Object"))
}

/// Every transaction that puts a file in place holds this, shared, until its
/// row is committed or rolled back. The orphan collector takes it exclusively,
/// so it never sees a file whose row is still on its way. Take it before any
/// key lock: the collector holds no key lock, which rules out deadlocks.
pub async fn lock_files(tx: &Transaction<'_>) -> Result<(), StorageError> {
    tx.execute("select pg_advisory_xact_lock_shared(hashtextextended($1, 0))", &[&FILES_LOCK]).await?;
    Ok(())
}

/// Object keys always contain a slash, so this cannot collide with one.
pub const FILES_LOCK: &str = "storage:files";

/// Serialize writers of one key until the transaction ends, so a replaced
/// version is always known and can be removed.
pub async fn lock_key(tx: &Transaction<'_>, bucket: &str, name: &str) -> Result<(), StorageError> {
    tx.execute("select pg_advisory_xact_lock(hashtextextended($1 || '/' || $2, 0))", &[&bucket, &name]).await?;
    Ok(())
}

/// Keep a key's current version on disk until the transaction ends: writers
/// remove a replaced file only after holding the exclusive lock.
pub async fn lock_key_shared(tx: &Transaction<'_>, bucket: &str, name: &str) -> Result<(), StorageError> {
    tx.execute("select pg_advisory_xact_lock_shared(hashtextextended($1 || '/' || $2, 0))", &[&bucket, &name]).await?;
    Ok(())
}

/// The object as `actor` sees it, with its contents already open, so that a
/// concurrent replacement cannot remove the file in between.
pub async fn open(
    state: &AppState,
    actor: Actor<'_>,
    bucket: &str,
    name: &str,
) -> Result<(ObjectRow, tokio::fs::File), StorageError> {
    let mut client = state.pool.get().await?;
    let tx = begin(state, &mut client, actor).await?;
    lock_key_shared(&tx, bucket, name).await?;
    let row = find_in(&tx, bucket, name).await?.ok_or_else(|| StorageError::not_found("Object"))?;
    let file = Store::new(&state.config.storage.root).open(row.id, row.version).await?;
    tx.commit().await?;
    Ok((row, file))
}

/// What currently occupies a key, even if the caller may not see it.
pub async fn occupant(
    tx: &Transaction<'_>,
    actor: Actor<'_>,
    bucket: &str,
    name: &str,
) -> Result<Option<ObjectRow>, StorageError> {
    let Actor::Caller(auth) = actor else {
        return find_in(tx, bucket, name).await;
    };
    set_role(tx, "supabase_storage_admin").await?;
    let row = find_in(tx, bucket, name).await;
    set_role(tx, auth.role).await?;
    row
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Fail if the key is taken.
    Create,
    Upsert,
    /// Fail if the key is free.
    Replace,
}

pub struct NewObject<'a> {
    pub bucket: &'a str,
    pub name: &'a str,
    /// Subject of the token that authorized the write.
    pub owner: Option<&'a str>,
    pub metadata: &'a Value,
    pub user_metadata: &'a Value,
}

/// Insert or update the row under the current role. No `returning`, so that a
/// plain upload needs only an insert policy.
pub async fn write(
    tx: &Transaction<'_>,
    mode: Mode,
    object: &NewObject<'_>,
    id: Uuid,
    version: Uuid,
) -> Result<(), StorageError> {
    let owner = object.owner.and_then(|o| Uuid::parse_str(o).ok());
    let insert = "insert into storage.objects (id, bucket_id, name, owner, owner_id, metadata, user_metadata, version) \
                  values ($1, $2, $3, $4, $5, $6, $7, $8)";
    let sql = match mode {
        Mode::Create => insert.to_owned(),
        Mode::Upsert => format!(
            "{insert} on conflict (bucket_id, name) do update set owner = excluded.owner, \
             owner_id = excluded.owner_id, metadata = excluded.metadata, user_metadata = excluded.user_metadata, \
             version = excluded.version, updated_at = now()"
        ),
        Mode::Replace => "update storage.objects set owner = $4, owner_id = $5, metadata = $6, \
                          user_metadata = $7, version = $8, updated_at = now() \
                          where id = $1 and bucket_id = $2 and name = $3"
            .to_owned(),
    };
    let version = version.to_string();
    let rows = tx
        .execute(
            &sql,
            &[
                &id,
                &object.bucket,
                &object.name,
                &owner,
                &object.owner,
                object.metadata,
                object.user_metadata,
                &version,
            ],
        )
        .await?;
    if rows == 0 { Err(StorageError::not_found("Object")) } else { Ok(()) }
}

/// Commit a row whose file is already in place, discarding the file if the
/// database refused. When the connection breaks instead, the commit may have
/// happened, and an orphan file is harmless where a missing one is data loss.
pub async fn commit(tx: Transaction<'_>, store: &Store, id: Uuid, version: Uuid) -> Result<(), StorageError> {
    let Err(err) = tx.commit().await else {
        return Ok(());
    };
    if err.as_db_error().is_some() {
        store.remove(id, version).await;
    }
    Err(err.into())
}
