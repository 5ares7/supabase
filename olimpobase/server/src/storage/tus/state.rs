//! Rows and partial files of resumable uploads.

use std::{fs::File as StdFile, path::Path, time::Duration};

use axum::{body::Body, http::StatusCode};
use chrono::{DateTime, Utc};
use futures_util::StreamExt;
use rustix::fs::{FlockOperation, flock};
use serde_json::Value;
use tokio::{fs, io::AsyncWriteExt};
use uuid::Uuid;

use super::super::{
    db::{self, Actor},
    error::StorageError,
    files::Store,
    upload::IDLE_TIMEOUT,
};
use crate::AppState;

/// How long an unfinished upload may be resumed.
pub const LIFETIME: Duration = Duration::from_secs(24 * 3600);
/// A partial file this old has no row any more: the row expired a day ago.
const ABANDONED_AGE: Duration = Duration::from_secs(2 * 24 * 3600);

pub struct Upload {
    pub id: Uuid,
    pub bucket: String,
    pub name: String,
    pub role: String,
    pub owner_id: Option<String>,
    pub signed: bool,
    pub upsert: bool,
    pub length: u64,
    pub content_type: String,
    pub cache_control: String,
    pub user_metadata: Value,
    pub upload_metadata: String,
    pub completed: bool,
    pub expires_at: DateTime<Utc>,
}

pub async fn insert(state: &AppState, upload: &Upload) -> Result<(), StorageError> {
    let length = i64::try_from(upload.length).map_err(|_| StorageError::too_large())?;
    let mut client = state.pool.get().await?;
    let tx = db::begin(state, &mut client, Actor::Server).await?;
    tx.execute(
        "insert into storage.resumable_uploads (id, bucket_id, name, role, owner_id, signed, upsert, length, \
         content_type, cache_control, user_metadata, upload_metadata, expires_at) \
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)",
        &[
            &upload.id,
            &upload.bucket,
            &upload.name,
            &upload.role,
            &upload.owner_id,
            &upload.signed,
            &upload.upsert,
            &length,
            &upload.content_type,
            &upload.cache_control,
            &upload.user_metadata,
            &upload.upload_metadata,
            &upload.expires_at,
        ],
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

pub async fn find(state: &AppState, id: Uuid) -> Result<Option<Upload>, StorageError> {
    let mut client = state.pool.get().await?;
    let tx = db::begin(state, &mut client, Actor::Server).await?;
    let row = tx
        .query_opt(
            "select bucket_id, name, role, owner_id, signed, upsert, length, content_type, cache_control, \
             user_metadata, upload_metadata, completed_at is not null, expires_at \
             from storage.resumable_uploads where id = $1",
            &[&id],
        )
        .await?;
    tx.commit().await?;
    row.map(|row| {
        let length = u64::try_from(row.get::<_, i64>(6)).map_err(|_| StorageError::internal())?;
        Ok(Upload {
            id,
            bucket: row.get(0),
            name: row.get(1),
            role: row.get(2),
            owner_id: row.get(3),
            signed: row.get(4),
            upsert: row.get(5),
            length,
            content_type: row.get(7),
            cache_control: row.get(8),
            user_metadata: row.get(9),
            upload_metadata: row.get(10),
            completed: row.get(11),
            expires_at: row.get(12),
        })
    })
    .transpose()
}

async fn execute(state: &AppState, sql: &str, id: Uuid) -> Result<(), StorageError> {
    let mut client = state.pool.get().await?;
    let tx = db::begin(state, &mut client, Actor::Server).await?;
    tx.execute(sql, &[&id]).await?;
    tx.commit().await?;
    Ok(())
}

pub async fn complete(state: &AppState, id: Uuid) -> Result<(), StorageError> {
    execute(state, "update storage.resumable_uploads set completed_at = now() where id = $1", id).await
}

pub async fn delete(state: &AppState, id: Uuid) -> Result<(), StorageError> {
    execute(state, "delete from storage.resumable_uploads where id = $1", id).await
}

/// Forget expired uploads and the bytes they hold.
pub async fn expire(state: &AppState, store: &Store) -> Result<(), StorageError> {
    let mut client = state.pool.get().await?;
    let tx = db::begin(state, &mut client, Actor::Server).await?;
    let rows = tx.query("delete from storage.resumable_uploads where expires_at < now() returning id", &[]).await?;
    tx.commit().await?;
    for row in rows {
        store.remove_partial(row.get(0)).await;
    }
    store.sweep_partials(ABANDONED_AGE).await?;
    Ok(())
}

/// Exclusive hold on a partial file, released when the handle drops. A file
/// lock also holds between server processes sharing the storage directory.
pub async fn lock(path: &Path) -> Result<StdFile, StorageError> {
    let file = fs::File::open(path).await?.into_std().await;
    match flock(&file, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => Ok(file),
        Err(err) if err == rustix::io::Errno::WOULDBLOCK => {
            Err(StorageError::protocol(StatusCode::LOCKED, "locked", "Another request is writing this upload"))
        }
        Err(err) => Err(std::io::Error::from(err).into()),
    }
}

/// Append a chunk that starts at `offset` and return the new offset. What was
/// received before an interruption is kept, which is what resuming is for; a
/// chunk that overruns the declared length is discarded entirely.
pub async fn append(path: &Path, offset: u64, length: u64, body: Body) -> Result<u64, StorageError> {
    let mut file = fs::OpenOptions::new().append(true).open(path).await?;
    let mut chunks = body.into_data_stream();
    let mut end = offset;
    let outcome = loop {
        match tokio::time::timeout(IDLE_TIMEOUT, chunks.next()).await {
            Err(_) => break Err(StorageError::timeout()),
            Ok(None) => break Ok(()),
            Ok(Some(Err(_))) => break Err(StorageError::invalid("The upload was interrupted")),
            Ok(Some(Ok(chunk))) => {
                if chunk.len() as u64 > length - end {
                    file.flush().await?;
                    file.set_len(offset).await?;
                    break Err(StorageError::too_large());
                }
                file.write_all(&chunk).await?;
                end += chunk.len() as u64;
            }
        }
    };
    file.flush().await?;
    file.sync_data().await?;
    outcome.map(|()| end)
}
