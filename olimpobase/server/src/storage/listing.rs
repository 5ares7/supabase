//! Listing keys as folders, under the caller's select policy.

use axum::{
    Json,
    body::Bytes,
    extract::{Path, State},
    http::HeaderMap,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{
    body,
    db::{self, Actor},
    error::StorageError,
    objects::{MAX_BATCH, caller},
};
use crate::AppState;

#[derive(Deserialize)]
struct SortBy {
    column: Option<String>,
    order: Option<String>,
}

impl SortBy {
    fn parts(sort: Option<&Self>) -> Result<(&'static str, bool), StorageError> {
        let column = match sort.and_then(|s| s.column.as_deref()).unwrap_or("name") {
            "name" => "name",
            "updated_at" => "updated_at",
            "created_at" => "created_at",
            "last_accessed_at" => "last_accessed_at",
            _ => return Err(StorageError::invalid("Unsupported sort column")),
        };
        let descending = match sort.and_then(|s| s.order.as_deref()).unwrap_or("asc") {
            "asc" => false,
            "desc" => true,
            _ => return Err(StorageError::invalid("Unsupported sort order")),
        };
        Ok((column, descending))
    }
}

/// Escape `LIKE` metacharacters so client text matches literally.
fn literal(text: &str) -> String {
    text.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_")
}

#[derive(Default, Deserialize)]
struct List {
    prefix: Option<String>,
    limit: Option<i64>,
    offset: Option<i64>,
    #[serde(rename = "sortBy")]
    sort_by: Option<SortBy>,
    search: Option<String>,
}

/// Folders come first, as in the upstream storage service.
pub async fn list(
    State(state): State<AppState>,
    Path(bucket): Path<String>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Json<Value>, StorageError> {
    let auth = caller(&state, &headers)?;
    let input: List = body(&bytes)?;
    let mut folder = input.prefix.unwrap_or_default().trim_start_matches('/').to_owned();
    if !folder.is_empty() && !folder.ends_with('/') {
        folder.push('/');
    }
    let (column, descending) = SortBy::parts(input.sort_by.as_ref())?;
    let direction = if descending { "desc" } else { "asc" };
    let limit = input.limit.unwrap_or(100).clamp(1, MAX_BATCH as i64);
    let offset = input.offset.unwrap_or(0).max(0);
    let pattern = format!("{}%", literal(&folder));
    let search = input.search.filter(|s| !s.is_empty()).map(|s| format!("%{}%", literal(&s)));

    let sql = format!(
        "with matched as ( \
           select id, updated_at, created_at, last_accessed_at, metadata, \
                  substr(name, char_length($2) + 1) as rest \
           from storage.objects where bucket_id = $1 and name like $3), \
         entries as ( \
           select split_part(rest, '/', 1) as name, null::uuid as id, null::timestamptz as updated_at, \
                  null::timestamptz as created_at, null::timestamptz as last_accessed_at, null::jsonb as metadata \
           from matched where position('/' in rest) > 0 group by 1 \
           union all \
           select rest, id, updated_at, created_at, last_accessed_at, metadata \
           from matched where position('/' in rest) = 0) \
         select coalesce(jsonb_agg(to_jsonb(page)), '[]') from ( \
           select * from entries where $4::text is null or name ilike $4 \
           order by id is not null, {column} {direction}, name limit $5 offset $6) page"
    );
    let mut client = state.pool.get().await?;
    let tx = db::begin(&state, &mut client, Actor::Caller(&auth)).await?;
    let row = tx.query_one(&sql, &[&bucket, &folder, &pattern, &search, &limit, &offset]).await?;
    tx.commit().await?;
    Ok(Json(row.get(0)))
}

#[derive(Default, Deserialize)]
struct ListV2 {
    prefix: Option<String>,
    limit: Option<i64>,
    cursor: Option<String>,
    with_delimiter: Option<bool>,
    #[serde(rename = "sortBy")]
    sort_by: Option<SortBy>,
}

/// Keyset pagination over keys; only ordering by name is supported.
pub async fn list_v2(
    State(state): State<AppState>,
    Path(bucket): Path<String>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Json<Value>, StorageError> {
    let auth = caller(&state, &headers)?;
    let input: ListV2 = body(&bytes)?;
    let prefix = input.prefix.unwrap_or_default();
    let (column, descending) = SortBy::parts(input.sort_by.as_ref())?;
    if column != "name" {
        return Err(StorageError::invalid("list-v2 only sorts by name"));
    }
    let (direction, after) = if descending { ("desc", "<") } else { ("asc", ">") };
    let limit = input.limit.unwrap_or(1000).clamp(1, MAX_BATCH as i64);
    let cursor = input
        .cursor
        .filter(|c| !c.is_empty())
        .map(|c| {
            URL_SAFE_NO_PAD
                .decode(c)
                .ok()
                .and_then(|b| String::from_utf8(b).ok())
                .ok_or_else(|| StorageError::invalid("Invalid cursor"))
        })
        .transpose()?;
    let pattern = format!("{}%", literal(&prefix));
    let folders = input.with_delimiter.unwrap_or(false);

    let sql = format!(
        "with matched as ( \
           select *, case when $4 and position('/' in substr(name, char_length($2) + 1)) > 0 \
             then $2 || split_part(substr(name, char_length($2) + 1), '/', 1) || '/' end as folder \
           from storage.objects where bucket_id = $1 and name like $3), \
         keyed as ( \
           select distinct on (coalesce(folder, name) collate \"C\") \
             coalesce(folder, name) collate \"C\" as key, folder is not null as is_folder, \
             case when folder is not null then jsonb_build_object('name', folder, 'key', folder) \
             else jsonb_build_object('name', name, 'key', name, 'id', id, 'updated_at', updated_at, \
               'created_at', created_at, 'last_accessed_at', last_accessed_at, 'metadata', metadata) end as entry \
           from matched) \
         select key, is_folder, entry from keyed where $5::text is null or key {after} $5 \
         order by key {direction} limit $6"
    );
    let mut client = state.pool.get().await?;
    let tx = db::begin(&state, &mut client, Actor::Caller(&auth)).await?;
    // One extra row tells whether there is another page.
    let fetch = limit + 1;
    let mut rows = tx.query(&sql, &[&bucket, &prefix, &pattern, &folders, &cursor, &fetch]).await?;
    tx.commit().await?;

    let has_next = rows.len() as i64 > limit;
    rows.truncate(usize::try_from(limit).unwrap_or(MAX_BATCH));
    let next = rows.last().filter(|_| has_next).map(|r| URL_SAFE_NO_PAD.encode(r.get::<_, String>(0)));
    let (folders, objects): (Vec<_>, Vec<_>) = rows.iter().partition(|r| r.get::<_, bool>(1));
    let entries = |rows: Vec<&tokio_postgres::Row>| rows.iter().map(|r| r.get::<_, Value>(2)).collect::<Vec<_>>();
    let mut reply = json!({ "hasNext": has_next, "folders": entries(folders), "objects": entries(objects) });
    if let Some(next) = next {
        reply["nextCursor"] = next.into();
    }
    Ok(Json(reply))
}
