//! Moving and copying objects without moving bytes.

use axum::{Json, body::Bytes, extract::State, http::HeaderMap};
use deadpool_postgres::Transaction;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{
    body,
    db::{self, Actor, Bucket, NewObject, ObjectRow},
    error::StorageError,
    files::Store,
    objects::caller,
    upload, validate,
};
use crate::AppState;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Transfer {
    bucket_id: String,
    source_key: String,
    destination_key: String,
    destination_bucket: Option<String>,
}

impl Transfer {
    fn destination_bucket(&self) -> &str {
        self.destination_bucket.as_deref().filter(|b| !b.is_empty()).unwrap_or(&self.bucket_id)
    }
}

/// The destination bucket's rules apply to what arrives in it.
fn check_rules(rules: &Bucket, source: &ObjectRow) -> Result<(), StorageError> {
    // A row without recorded contents (not written by this server) has nothing
    // to transfer and must not slip past the limits.
    let (Some(size), Some(mime)) = (source.metadata["size"].as_i64(), source.meta("mimetype")) else {
        return Err(StorageError::not_found("Object"));
    };
    if rules.file_size_limit.is_some_and(|limit| size > limit) {
        return Err(StorageError::too_large());
    }
    if !validate::mime_allowed(rules.allowed_mime_types.as_deref(), mime) {
        return Err(StorageError::mime_not_allowed(mime));
    }
    Ok(())
}

/// Lock the source and destination, then read the source, so that it cannot be
/// replaced between the rule check and the transfer. Keys are locked in order,
/// so that two opposite transfers cannot deadlock.
async fn lock_and_find(
    tx: &Transaction<'_>,
    input: &Transfer,
    source_is_modified: bool,
) -> Result<ObjectRow, StorageError> {
    let source = (input.bucket_id.as_str(), input.source_key.as_str());
    let target = (input.destination_bucket(), input.destination_key.as_str());
    let mut keys = [source, target];
    keys.sort_unstable();
    let same = source == target;
    for (bucket, name) in keys.into_iter().take(if same { 1 } else { 2 }) {
        if (bucket, name) == target || source_is_modified {
            db::lock_key(tx, bucket, name).await?;
        } else {
            db::lock_key_shared(tx, bucket, name).await?;
        }
    }
    db::find_in(tx, source.0, source.1).await?.ok_or_else(|| StorageError::not_found("Object"))
}

pub async fn relocate(
    State(state): State<AppState>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Json<Value>, StorageError> {
    let auth = caller(&state, &headers)?;
    let input: Transfer = body(&bytes)?;
    validate::object_name(&input.destination_key)?;
    let target = input.destination_bucket();
    // Read before the transaction: never wait for the pool while holding it.
    let rules = db::bucket(&state, target).await?;

    let mut client = state.pool.get().await?;
    let tx = db::begin(&state, &mut client, Actor::Caller(&auth)).await?;
    let source = lock_and_find(&tx, &input, true).await?;
    check_rules(&rules, &source)?;
    let moved = tx
        .execute(
            "update storage.objects set bucket_id = $3, name = $4, updated_at = now() \
             where bucket_id = $1 and name = $2",
            &[&input.bucket_id, &input.source_key, &target, &input.destination_key],
        )
        .await?;
    if moved == 0 {
        return Err(StorageError::not_found("Object"));
    }
    tx.commit().await?;
    Ok(Json(json!({ "message": "Successfully moved" })))
}

/// Needs read access to the source and write access to the destination.
pub async fn copy(
    State(state): State<AppState>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Json<Value>, StorageError> {
    let auth = caller(&state, &headers)?;
    let input: Transfer = body(&bytes)?;
    validate::object_name(&input.destination_key)?;
    let (target, name) = (input.destination_bucket(), input.destination_key.as_str());
    let rules = db::bucket(&state, target).await?;
    let mode = upload::create_mode(&headers);
    let actor = Actor::Caller(&auth);

    let store = Store::new(&state.config.storage.root);
    let mut client = state.pool.get().await?;
    let tx = db::begin(&state, &mut client, actor).await?;
    db::lock_files(&tx).await?;
    let source = lock_and_find(&tx, &input, false).await?;
    check_rules(&rules, &source)?;
    let previous = db::occupant(&tx, actor, target, name).await?;
    let id = upload::target_id(previous.as_ref(), mode);
    let version = Uuid::new_v4();
    let object = NewObject {
        bucket: target,
        name,
        owner: auth.claim("sub"),
        metadata: &source.metadata,
        user_metadata: &source.user_metadata,
    };
    // The row first: an unauthorized request must not create files.
    db::write(&tx, mode, &object, id, version).await?;
    store.link((source.id, source.version), (id, version)).await?;
    db::commit(tx, &store, id, version).await?;
    if let Some(previous) = previous {
        store.remove(previous.id, previous.version).await;
    }
    Ok(Json(json!({ "Id": id, "Key": format!("{target}/{name}") })))
}
