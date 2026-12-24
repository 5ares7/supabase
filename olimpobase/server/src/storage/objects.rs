//! Downloading, describing and deleting objects.

use axum::{
    Json,
    body::Bytes,
    extract::{Path, Query, State},
    http::{HeaderMap, Method},
    response::Response,
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{
    body,
    db::{self, Actor, ObjectRow, ROW_COLUMNS},
    error::StorageError,
    files::Store,
    serve, validate,
};
use crate::{AppState, auth::AuthContext};

pub const MAX_BATCH: usize = 1000;

pub fn caller(state: &AppState, headers: &HeaderMap) -> Result<AuthContext, StorageError> {
    state.verifier.authenticate(headers).map_err(|_| StorageError::unauthorized())
}

#[derive(Deserialize)]
pub struct DownloadQuery {
    download: Option<String>,
}

pub async fn download(
    State(state): State<AppState>,
    Path((bucket, name)): Path<(String, String)>,
    Query(query): Query<DownloadQuery>,
    method: Method,
    headers: HeaderMap,
) -> Result<Response, StorageError> {
    let auth = caller(&state, &headers)?;
    let (row, file) = db::open(&state, Actor::Caller(&auth), &bucket, &name).await?;
    let request =
        serve::Request { method: &method, headers: &headers, download: query.download.as_deref(), public: false };
    serve::object(&row, file, request).await
}

/// Private and missing are indistinguishable.
async fn require_public(state: &AppState, bucket: &str) -> Result<(), StorageError> {
    if db::bucket(state, bucket).await?.public { Ok(()) } else { Err(StorageError::not_found("Object")) }
}

pub async fn download_public(
    State(state): State<AppState>,
    Path((bucket, name)): Path<(String, String)>,
    Query(query): Query<DownloadQuery>,
    method: Method,
    headers: HeaderMap,
) -> Result<Response, StorageError> {
    require_public(&state, &bucket).await?;
    let (row, file) = db::open(&state, Actor::Server, &bucket, &name).await?;
    let request =
        serve::Request { method: &method, headers: &headers, download: query.download.as_deref(), public: true };
    serve::object(&row, file, request).await
}

fn describe(row: &ObjectRow) -> Value {
    json!({
        "id": row.id,
        "name": row.name,
        "version": row.version,
        "bucket_id": row.bucket,
        "size": row.metadata["size"],
        "content_type": row.metadata["mimetype"],
        "cache_control": row.metadata["cacheControl"],
        "etag": row.metadata["eTag"],
        "metadata": row.user_metadata,
        "created_at": row.created_at.to_rfc3339(),
        "updated_at": row.updated_at.to_rfc3339(),
        "last_modified": row.updated_at.to_rfc3339(),
        "last_accessed_at": row.last_accessed_at.to_rfc3339(),
    })
}

pub async fn info(
    State(state): State<AppState>,
    Path((bucket, name)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Json<Value>, StorageError> {
    let auth = caller(&state, &headers)?;
    Ok(Json(describe(&db::find(&state, Actor::Caller(&auth), &bucket, &name).await?)))
}

pub async fn info_public(
    State(state): State<AppState>,
    Path((bucket, name)): Path<(String, String)>,
) -> Result<Json<Value>, StorageError> {
    require_public(&state, &bucket).await?;
    Ok(Json(describe(&db::find(&state, Actor::Server, &bucket, &name).await?)))
}

/// Delete the rows the caller's policies allow, then their files.
pub async fn delete(
    state: &AppState,
    auth: &AuthContext,
    bucket: &str,
    names: Option<&[String]>,
) -> Result<Vec<ObjectRow>, StorageError> {
    let mut client = state.pool.get().await?;
    let tx = db::begin(state, &mut client, Actor::Caller(auth)).await?;
    let sql = format!(
        "delete from storage.objects where bucket_id = $1 and ($2::text[] is null or name = any($2)) \
         returning {ROW_COLUMNS}"
    );
    let rows = tx.query(&sql, &[&bucket, &names]).await?;
    let deleted: Vec<ObjectRow> = rows.iter().map(ObjectRow::from_row).collect::<Result<_, _>>()?;
    tx.commit().await?;
    let store = Store::new(&state.config.storage.root);
    for row in &deleted {
        store.remove(row.id, row.version).await;
    }
    Ok(deleted)
}

pub async fn remove_one(
    State(state): State<AppState>,
    Path((bucket, name)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Json<Value>, StorageError> {
    let auth = caller(&state, &headers)?;
    validate::object_name(&name)?;
    if delete(&state, &auth, &bucket, Some(&[name])).await?.is_empty() {
        return Err(StorageError::not_found("Object"));
    }
    Ok(Json(json!({ "message": "Successfully deleted" })))
}

#[derive(Deserialize)]
struct Removal {
    prefixes: Vec<String>,
}

pub async fn remove_many(
    State(state): State<AppState>,
    Path(bucket): Path<String>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Json<Vec<Value>>, StorageError> {
    let auth = caller(&state, &headers)?;
    let removal: Removal = body(&bytes)?;
    if removal.prefixes.len() > MAX_BATCH {
        return Err(StorageError::invalid("Too many keys in one request"));
    }
    let deleted = delete(&state, &auth, &bucket, Some(&removal.prefixes)).await?;
    Ok(Json(deleted.iter().map(describe).collect()))
}
