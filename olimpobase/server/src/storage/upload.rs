//! Receiving object contents.
//!
//! The order matters: permission is probed with a rolled back write before any
//! byte is accepted, and the row is committed only after the file is durable.

use std::time::Duration;

use axum::{
    Json,
    body::Body,
    extract::{FromRequest, Multipart, Path, Request, State},
    http::{HeaderMap, header},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::{Stream, StreamExt};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::{
    db::{self, Actor, Bucket, Mode, NewObject, ObjectRow},
    error::StorageError,
    files::{Incoming, Received, Store},
    validate,
};
use crate::AppState;

/// A client that stops sending must not hold a file open forever.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
/// Cap for the multipart fields that are not the file.
const MAX_FIELD_BYTES: usize = 16 * 1024;
const MAX_FIELDS: usize = 8;

/// Where an upload goes and on whose authority.
pub struct Destination<'a> {
    pub actor: Actor<'a>,
    pub owner: Option<&'a str>,
    pub bucket: &'a str,
    pub name: &'a str,
    pub mode: Mode,
}

/// A fully received object waiting for its row.
pub struct Upload {
    pub file: Received,
    pub content_type: String,
    pub cache_control: String,
    pub user_metadata: Value,
}

fn upsert(headers: &HeaderMap) -> bool {
    headers.get("x-upsert").and_then(|v| v.to_str().ok()).is_some_and(|v| v.eq_ignore_ascii_case("true"))
}

/// Replacing a key keeps the object's id; creating one never reuses it.
pub fn target_id(occupant: Option<&ObjectRow>, mode: Mode) -> Uuid {
    occupant.filter(|_| mode != Mode::Create).map_or_else(Uuid::new_v4, |o| o.id)
}

/// Mode requested by a `POST`.
pub fn create_mode(headers: &HeaderMap) -> Mode {
    if upsert(headers) { Mode::Upsert } else { Mode::Create }
}

pub async fn create(
    State(state): State<AppState>,
    Path((bucket, name)): Path<(String, String)>,
    request: Request,
) -> Result<Json<Value>, StorageError> {
    let mode = create_mode(request.headers());
    from_caller(state, bucket, name, mode, request).await
}

pub async fn replace(
    State(state): State<AppState>,
    Path((bucket, name)): Path<(String, String)>,
    request: Request,
) -> Result<Json<Value>, StorageError> {
    from_caller(state, bucket, name, Mode::Replace, request).await
}

async fn from_caller(
    state: AppState,
    bucket: String,
    name: String,
    mode: Mode,
    request: Request,
) -> Result<Json<Value>, StorageError> {
    let auth = state.verifier.authenticate(request.headers()).map_err(|_| StorageError::unauthorized())?;
    let destination =
        Destination { actor: Actor::Caller(&auth), owner: auth.claim("sub"), bucket: &bucket, name: &name, mode };
    store(&state, destination, request).await
}

/// Run the whole upload and answer `{Id, Key}`.
pub async fn store(state: &AppState, to: Destination<'_>, request: Request) -> Result<Json<Value>, StorageError> {
    validate::object_name(to.name)?;
    let bucket = db::bucket(state, to.bucket).await?;
    probe(state, &to).await?;
    let upload = receive(state, &bucket, request).await?;
    let id = commit(state, &to, upload).await?;
    Ok(Json(json!({ "Id": id, "Key": format!("{}/{}", to.bucket, to.name) })))
}

/// Ask the database whether this write would be allowed, without doing it.
pub async fn probe(state: &AppState, to: &Destination<'_>) -> Result<(), StorageError> {
    let mut client = state.pool.get().await?;
    let tx = db::begin(state, &mut client, to.actor).await?;
    let existing = db::occupant(&tx, to.actor, to.bucket, to.name).await?;
    let id = target_id(existing.as_ref(), to.mode);
    let object = NewObject {
        bucket: to.bucket,
        name: to.name,
        owner: to.owner,
        metadata: &Value::Null,
        user_metadata: &Value::Null,
    };
    db::write(&tx, to.mode, &object, id, Uuid::new_v4()).await?;
    tx.rollback().await?;
    Ok(())
}

/// Put a received file in place and write its row, on `to`'s authority.
pub async fn commit(state: &AppState, to: &Destination<'_>, upload: Upload) -> Result<Uuid, StorageError> {
    let store = Store::new(&state.config.storage.root);
    let metadata = json!({
        "eTag": upload.file.etag,
        "size": upload.file.size,
        "contentLength": upload.file.size,
        "mimetype": upload.content_type,
        "cacheControl": upload.cache_control,
        "lastModified": chrono::Utc::now().to_rfc3339(),
        "httpStatusCode": 200,
    });
    let mut client = state.pool.get().await?;
    let tx = db::begin(state, &mut client, to.actor).await?;
    db::lock_files(&tx).await?;
    db::lock_key(&tx, to.bucket, to.name).await?;
    let previous = db::occupant(&tx, to.actor, to.bucket, to.name).await?;
    let id = target_id(previous.as_ref(), to.mode);
    let version = Uuid::new_v4();
    store.persist(&upload.file, id, version).await?;

    let object = NewObject {
        bucket: to.bucket,
        name: to.name,
        owner: to.owner,
        metadata: &metadata,
        user_metadata: &upload.user_metadata,
    };
    if let Err(err) = db::write(&tx, to.mode, &object, id, version).await {
        store.remove(id, version).await;
        return Err(err);
    }
    db::commit(tx, &store, id, version).await?;
    if let Some(previous) = previous {
        store.remove(previous.id, previous.version).await;
    }
    Ok(id)
}

/// Copy a body into `incoming`, giving up when the client stalls.
async fn drain<S, B, E>(mut chunks: S, incoming: &mut Incoming) -> Result<(), StorageError>
where
    S: Stream<Item = Result<B, E>> + Unpin,
    B: AsRef<[u8]>,
{
    loop {
        let next = tokio::time::timeout(IDLE_TIMEOUT, chunks.next()).await.map_err(|_| StorageError::timeout())?;
        match next {
            None => return Ok(()),
            Some(Ok(chunk)) => incoming.push(chunk.as_ref()).await?,
            Some(Err(_)) => return Err(StorageError::invalid("The upload was interrupted")),
        }
    }
}

fn header_text(headers: &HeaderMap, name: header::HeaderName) -> Option<String> {
    headers.get(name).and_then(|v| v.to_str().ok()).filter(|v| v.len() <= 256).map(str::to_owned)
}

pub fn user_metadata(raw: &[u8]) -> Result<Value, StorageError> {
    if raw.len() > MAX_FIELD_BYTES {
        return Err(StorageError::invalid("Metadata is too large"));
    }
    serde_json::from_slice::<Map<String, Value>>(raw)
        .map(Value::Object)
        .map_err(|_| StorageError::invalid("Metadata must be a JSON object"))
}

pub fn check_type(bucket: &Bucket, content_type: &str) -> Result<(), StorageError> {
    if validate::mime_allowed(bucket.allowed_mime_types.as_deref(), content_type) {
        Ok(())
    } else {
        Err(StorageError::mime_not_allowed(content_type))
    }
}

/// `Cache-Control` from the number of seconds `storage-js` sends.
pub fn max_age(seconds: &[u8]) -> Result<String, StorageError> {
    std::str::from_utf8(seconds)
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .map(|seconds| format!("max-age={seconds}"))
        .ok_or_else(|| StorageError::invalid("cacheControl must be a number of seconds"))
}

/// Accept either a raw body or the multipart form `storage-js` builds.
async fn receive(state: &AppState, bucket: &Bucket, request: Request) -> Result<Upload, StorageError> {
    let config = &state.config.storage;
    let bucket_limit = bucket.file_size_limit.and_then(|l| u64::try_from(l).ok());
    let limit = bucket_limit.map_or(config.max_object_bytes, |l| l.min(config.max_object_bytes));
    let store = Store::new(&config.root);
    let multipart = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("multipart/form-data"));
    if multipart {
        receive_multipart(&store, bucket, limit, request).await
    } else {
        receive_raw(&store, bucket, limit, request.headers().clone(), request.into_body()).await
    }
}

async fn receive_raw(
    store: &Store,
    bucket: &Bucket,
    limit: u64,
    headers: HeaderMap,
    body: Body,
) -> Result<Upload, StorageError> {
    let content_type = header_text(&headers, header::CONTENT_TYPE).unwrap_or_else(|| "application/octet-stream".into());
    check_type(bucket, &content_type)?;
    let declared = headers.get(header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()?.parse::<u64>().ok());
    if declared.is_some_and(|length| length > limit) {
        return Err(StorageError::too_large());
    }
    let user_metadata = match headers.get("x-metadata") {
        Some(value) => {
            let decoded =
                STANDARD.decode(value.as_bytes()).map_err(|_| StorageError::invalid("Invalid x-metadata header"))?;
            user_metadata(&decoded)?
        }
        None => json!({}),
    };
    let cache_control = header_text(&headers, header::CACHE_CONTROL).unwrap_or_else(|| "no-cache".into());
    let mut incoming = store.receive(limit).await?;
    drain(body.into_data_stream(), &mut incoming).await?;
    Ok(Upload { file: incoming.finish().await?, content_type, cache_control, user_metadata })
}

async fn receive_multipart(
    store: &Store,
    bucket: &Bucket,
    limit: u64,
    request: Request,
) -> Result<Upload, StorageError> {
    let malformed = |_| StorageError::invalid("Malformed multipart body");
    let mut form =
        Multipart::from_request(request, &()).await.map_err(|_| StorageError::invalid("Malformed multipart body"))?;
    let mut file = None;
    let mut cache_control = "no-cache".to_owned();
    let mut metadata = json!({});
    for _ in 0..MAX_FIELDS {
        let next = tokio::time::timeout(IDLE_TIMEOUT, form.next_field()).await.map_err(|_| StorageError::timeout())?;
        let Some(mut field) = next.map_err(malformed)? else {
            let Some((file, content_type)) = file else {
                return Err(StorageError::invalid("No file in the request"));
            };
            return Ok(Upload { file, content_type, cache_control, user_metadata: metadata });
        };
        let name = field.name().unwrap_or_default().to_owned();
        if name.is_empty() {
            if file.is_some() {
                return Err(StorageError::invalid("Only one file per request"));
            }
            let content_type = field.content_type().unwrap_or("application/octet-stream").to_owned();
            check_type(bucket, &content_type)?;
            let mut incoming = store.receive(limit).await?;
            drain(field, &mut incoming).await?;
            file = Some((incoming.finish().await?, content_type));
            continue;
        }
        let mut value = Vec::new();
        while let Some(chunk) = field.chunk().await.map_err(malformed)? {
            if value.len() + chunk.len() > MAX_FIELD_BYTES {
                return Err(StorageError::invalid("Form field is too large"));
            }
            value.extend_from_slice(&chunk);
        }
        match name.as_str() {
            "cacheControl" => cache_control = max_age(&value)?,
            "metadata" => metadata = user_metadata(&value)?,
            _ => {}
        }
    }
    Err(StorageError::invalid("Too many form fields"))
}
