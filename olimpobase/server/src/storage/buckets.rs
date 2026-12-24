//! Bucket management. Every operation runs as the caller: without policies on
//! `storage.buckets` only `service_role` can do anything.

use axum::{
    Json,
    body::Bytes,
    extract::{Path, Query, State},
    http::HeaderMap,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::{
    body,
    db::{self, Actor},
    error::StorageError,
    objects::{self, caller},
    validate,
};
use crate::AppState;

#[derive(Deserialize)]
pub struct ListQuery {
    limit: Option<i64>,
    offset: Option<i64>,
    search: Option<String>,
    #[serde(rename = "sortColumn")]
    sort_column: Option<String>,
    #[serde(rename = "sortOrder")]
    sort_order: Option<String>,
}

pub async fn list(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<ListQuery>,
) -> Result<Json<Value>, StorageError> {
    let auth = caller(&state, &headers)?;
    let column = match query.sort_column.as_deref() {
        None => "created_at",
        Some("id") => "id",
        Some("name") => "name",
        Some("created_at") => "created_at",
        Some("updated_at") => "updated_at",
        Some(_) => return Err(StorageError::invalid("Unsupported sort column")),
    };
    let direction = match query.sort_order.as_deref() {
        None | Some("asc") => "asc",
        Some("desc") => "desc",
        Some(_) => return Err(StorageError::invalid("Unsupported sort order")),
    };
    let search = query.search.filter(|s| !s.is_empty());
    let limit = query.limit.map(|l| l.clamp(0, 1000));
    let offset = query.offset.unwrap_or(0).max(0);
    let sql = format!(
        "select coalesce(jsonb_agg(to_jsonb(page)), '[]') from ( \
           select * from storage.buckets where $1::text is null or strpos(lower(name), lower($1)) > 0 \
           order by {column} {direction}, id limit $2 offset $3) page"
    );
    let mut client = state.pool.get().await?;
    let tx = db::begin(&state, &mut client, Actor::Caller(&auth)).await?;
    let row = tx.query_one(&sql, &[&search, &limit, &offset]).await?;
    tx.commit().await?;
    Ok(Json(row.get(0)))
}

async fn visible(state: &AppState, headers: &HeaderMap, id: &str) -> Result<Value, StorageError> {
    let auth = caller(state, headers)?;
    let mut client = state.pool.get().await?;
    let tx = db::begin(state, &mut client, Actor::Caller(&auth)).await?;
    let row = tx.query_opt("select to_jsonb(b) from storage.buckets b where id = $1", &[&id]).await?;
    tx.commit().await?;
    row.map(|r| r.get(0)).ok_or_else(|| StorageError::not_found("Bucket"))
}

pub async fn get(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, StorageError> {
    Ok(Json(visible(&state, &headers, &id).await?))
}

pub async fn create(
    State(state): State<AppState>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Json<Value>, StorageError> {
    let auth = caller(&state, &headers)?;
    let input: Map<String, Value> = body(&bytes)?;
    let text = |key: &str| input.get(key).and_then(Value::as_str).filter(|v| !v.is_empty());
    let id = text("id").or_else(|| text("name")).ok_or_else(|| StorageError::invalid("A bucket id is required"))?;
    let name = text("name").unwrap_or(id);
    validate::bucket_name(id)?;
    validate::bucket_name(name)?;
    let public = input.get("public").and_then(Value::as_bool).unwrap_or(false);
    let limit = validate::size_limit(input.get("file_size_limit").unwrap_or(&Value::Null))?;
    let types = validate::mime_patterns(input.get("allowed_mime_types").unwrap_or(&Value::Null))?;
    let owner_id = auth.claim("sub");
    let owner = owner_id.and_then(|o| Uuid::parse_str(o).ok());

    let mut client = state.pool.get().await?;
    let tx = db::begin(&state, &mut client, Actor::Caller(&auth)).await?;
    tx.execute(
        "insert into storage.buckets (id, name, owner, owner_id, public, file_size_limit, allowed_mime_types) \
         values ($1, $2, $3, $4, $5, $6, $7)",
        &[&id, &name, &owner, &owner_id, &public, &limit, &types],
    )
    .await?;
    tx.commit().await?;
    Ok(Json(json!({ "name": name })))
}

/// Only the settings present in the body change; an explicit null clears one.
pub async fn update(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Json<Value>, StorageError> {
    let auth = caller(&state, &headers)?;
    let input: Map<String, Value> = body(&bytes)?;
    let public = input.get("public").and_then(Value::as_bool);
    let limit = input.get("file_size_limit").map(validate::size_limit).transpose()?;
    let types = input.get("allowed_mime_types").map(validate::mime_patterns).transpose()?;

    let mut client = state.pool.get().await?;
    let tx = db::begin(&state, &mut client, Actor::Caller(&auth)).await?;
    let updated = tx
        .execute(
            "update storage.buckets set public = coalesce($2, public), \
             file_size_limit = case when $3 then $4 else file_size_limit end, \
             allowed_mime_types = case when $5 then $6 else allowed_mime_types end, updated_at = now() \
             where id = $1",
            &[&id, &public, &limit.is_some(), &limit.flatten(), &types.is_some(), &types.flatten()],
        )
        .await?;
    if updated == 0 {
        return Err(StorageError::not_found("Bucket"));
    }
    tx.commit().await?;
    Ok(Json(json!({ "message": "Successfully updated" })))
}

pub async fn empty(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, StorageError> {
    visible(&state, &headers, &id).await?;
    let auth = caller(&state, &headers)?;
    objects::delete(&state, &auth, &id, None).await?;
    Ok(Json(json!({ "message": "Successfully emptied" })))
}

/// The foreign key from objects makes deleting a non-empty bucket fail.
pub async fn remove(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, StorageError> {
    let auth = caller(&state, &headers)?;
    let mut client = state.pool.get().await?;
    let tx = db::begin(&state, &mut client, Actor::Caller(&auth)).await?;
    if tx.execute("delete from storage.buckets where id = $1", &[&id]).await? == 0 {
        return Err(StorageError::not_found("Bucket"));
    }
    tx.commit().await?;
    Ok(Json(json!({ "message": "Successfully deleted" })))
}
