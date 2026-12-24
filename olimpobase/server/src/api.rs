//! HTTP handlers for the auto-generated REST API (`/rest/v1/{relation}`).

use std::{collections::BTreeSet, sync::Arc};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, RawQuery, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde_json::{Value, json};
use tokio_postgres::types::ToSql;

use crate::{
    AppState, db,
    error::ApiError,
    query::{Param, QuerySpec},
    schema::Relation,
    sql::{qualified, quote_ident},
};

/// Options from the `Prefer` request header.
#[derive(Debug, Default)]
struct Prefer {
    minimal: bool,
    count_exact: bool,
}

impl Prefer {
    fn from_headers(headers: &HeaderMap) -> Self {
        let mut prefer = Self::default();
        for value in headers.get_all("prefer").iter().filter_map(|v| v.to_str().ok()) {
            for token in value.split(',').map(str::trim) {
                match token {
                    "return=minimal" => prefer.minimal = true,
                    "return=representation" => prefer.minimal = false,
                    "count=exact" => prefer.count_exact = true,
                    _ => {}
                }
            }
        }
        prefer
    }
}

fn json_response(status: StatusCode, body: String) -> Response {
    let mut res = (status, body).into_response();
    res.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
    res
}

fn bind(params: &[Param]) -> Vec<&(dyn ToSql + Sync)> {
    params.iter().map(Param::as_sql).collect()
}

fn content_range(offset: i64, returned: i64, total: Option<i64>) -> String {
    let range = if returned == 0 { "*".to_owned() } else { format!("{}-{}", offset, offset + returned - 1) };
    format!("{range}/{}", total.map_or_else(|| "*".to_owned(), |t| t.to_string()))
}

pub fn router(_state: &AppState) -> Router<AppState> {
    Router::new()
        .route("/rest/v1/{relation}", get(read).post(insert).patch(update).delete(delete))
        .route("/admin/schema/reload", post(reload_schema))
}

pub async fn read(
    State(state): State<AppState>,
    Path(relation): Path<String>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let auth = state.verifier.authenticate(&headers)?;
    let prefer = Prefer::from_headers(&headers);
    let schema = state.schema();
    let rel = schema.relation(&relation)?;
    let spec = QuerySpec::parse(rel, query.as_deref())?;

    let mut params = Vec::new();
    let filter = spec.where_clause(1, &mut params)?;
    let limit = spec.limit.map_or(state.config.max_rows, |l| l.min(state.config.max_rows));
    let from = qualified(&schema.schema, &rel.name);
    let sql = format!(
        "select coalesce(json_agg(t), '[]'::json)::text, count(*) from \
         (select {} from {from}{filter}{} limit {limit} offset {}) t",
        spec.select,
        spec.order_clause(),
        spec.offset
    );

    let mut client = state.pool.get().await?;
    let tx = db::begin(&mut client, &auth, true, state.config.statement_timeout).await?;
    let row = tx.query_one(&sql, &bind(&params)).await?;
    let body: String = row.get(0);
    let returned: i64 = row.get(1);
    let total = if prefer.count_exact {
        let count_sql = format!("select count(*) from {from}{filter}");
        Some(tx.query_one(&count_sql, &bind(&params)).await?.get::<_, i64>(0))
    } else {
        None
    };
    tx.commit().await?;

    let mut res = json_response(StatusCode::OK, body);
    if let Ok(value) = HeaderValue::from_str(&content_range(spec.offset, returned, total)) {
        res.headers_mut().insert(header::CONTENT_RANGE, value);
    }
    Ok(res)
}

/// Parse a JSON body into a list of objects and the validated set of columns.
fn parse_rows(rel: &Relation, body: &Bytes, allow_array: bool) -> Result<(String, Vec<String>), ApiError> {
    let value: Value =
        serde_json::from_slice(body).map_err(|e| ApiError::BadRequest(format!("invalid JSON body: {e}")))?;
    let rows: Vec<&serde_json::Map<String, Value>> = match &value {
        Value::Object(obj) => vec![obj],
        Value::Array(items) if allow_array => items
            .iter()
            .map(|v| v.as_object().ok_or_else(|| ApiError::BadRequest("array items must be JSON objects".into())))
            .collect::<Result<_, _>>()?,
        _ if allow_array => return Err(ApiError::BadRequest("body must be a JSON object or array of objects".into())),
        _ => return Err(ApiError::BadRequest("body must be a JSON object".into())),
    };
    let mut keys = BTreeSet::new();
    for row in &rows {
        keys.extend(row.keys().map(String::as_str));
    }
    if keys.is_empty() {
        return Err(ApiError::BadRequest("body must set at least one column".into()));
    }
    let columns = keys
        .into_iter()
        .map(|k| {
            rel.column(k)
                .map(|c| quote_ident(&c.name))
                .ok_or_else(|| ApiError::BadRequest(format!("column \"{k}\" does not exist on \"{}\"", rel.name)))
        })
        .collect::<Result<_, _>>()?;
    let json = if let Value::Object(_) = value { Value::Array(vec![value]) } else { value };
    Ok((json.to_string(), columns))
}

/// Execute a data-modifying statement, returning rows unless `return=minimal`.
async fn execute_write(
    state: &AppState,
    headers: &HeaderMap,
    statement: String,
    returning: &str,
    params: Vec<Param>,
    success: StatusCode,
) -> Result<Response, ApiError> {
    let auth = state.verifier.authenticate(headers)?;
    let prefer = Prefer::from_headers(headers);
    let mut client = state.pool.get().await?;
    let tx = db::begin(&mut client, &auth, false, state.config.statement_timeout).await?;
    let res = if prefer.minimal {
        let affected = tx.execute(&statement, &bind(&params)).await?;
        let mut res = StatusCode::NO_CONTENT.into_response();
        if success == StatusCode::CREATED {
            *res.status_mut() = StatusCode::CREATED;
        }
        if let Ok(v) = HeaderValue::from_str(&content_range(0, i64::try_from(affected).unwrap_or(i64::MAX), None)) {
            res.headers_mut().insert(header::CONTENT_RANGE, v);
        }
        res
    } else {
        let sql = format!(
            "with r as ({statement} returning {returning}) \
             select coalesce(json_agg(r), '[]'::json)::text, count(*) from r"
        );
        let row = tx.query_one(&sql, &bind(&params)).await?;
        let mut res = json_response(success, row.get(0));
        if let Ok(v) = HeaderValue::from_str(&content_range(0, row.get(1), None)) {
            res.headers_mut().insert(header::CONTENT_RANGE, v);
        }
        res
    };
    tx.commit().await?;
    Ok(res)
}

pub async fn insert(
    State(state): State<AppState>,
    Path(relation): Path<String>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    // Authenticate before doing any work on the body.
    state.verifier.authenticate(&headers)?;
    let schema = state.schema();
    let rel = schema.relation(&relation)?;
    let spec = QuerySpec::parse(rel, query.as_deref())?;
    if !spec.filters.is_empty() {
        return Err(ApiError::BadRequest("filters are not allowed on insert".into()));
    }
    let (json, columns) = parse_rows(rel, &body, true)?;
    let from = qualified(&schema.schema, &rel.name);
    let cols = columns.join(", ");
    let statement =
        format!("insert into {from} ({cols}) select {cols} from json_populate_recordset(null::{from}, $1::text::json)");
    execute_write(&state, &headers, statement, &spec.select, vec![Param::Text(json)], StatusCode::CREATED).await
}

pub async fn update(
    State(state): State<AppState>,
    Path(relation): Path<String>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    state.verifier.authenticate(&headers)?;
    let schema = state.schema();
    let rel = schema.relation(&relation)?;
    let spec = QuerySpec::parse(rel, query.as_deref())?;
    if spec.filters.is_empty() {
        return Err(ApiError::BadRequest("update requires at least one filter".into()));
    }
    let (json, columns) = parse_rows(rel, &body, false)?;
    let from = qualified(&schema.schema, &rel.name);
    let cols = columns.join(", ");
    let mut params = vec![Param::Text(json)];
    let filter = spec.where_clause(2, &mut params)?;
    let statement = format!(
        "update {from} set ({cols}) = (select {cols} from json_populate_record(null::{from}, ($1::text::json)->0)){filter}"
    );
    execute_write(&state, &headers, statement, &spec.select, params, StatusCode::OK).await
}

pub async fn delete(
    State(state): State<AppState>,
    Path(relation): Path<String>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    state.verifier.authenticate(&headers)?;
    let schema = state.schema();
    let rel = schema.relation(&relation)?;
    let spec = QuerySpec::parse(rel, query.as_deref())?;
    if spec.filters.is_empty() {
        return Err(ApiError::BadRequest("delete requires at least one filter".into()));
    }
    let mut params = Vec::new();
    let filter = spec.where_clause(1, &mut params)?;
    let statement = format!("delete from {}{filter}", qualified(&schema.schema, &rel.name));
    execute_write(&state, &headers, statement, &spec.select, params, StatusCode::OK).await
}

pub async fn health() -> Json<Value> {
    Json(json!({ "status": "ok" }))
}

pub async fn ready(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    let client = state.pool.get().await?;
    client.query_one("select 1", &[]).await?;
    Ok(Json(json!({ "status": "ready" })))
}

/// Reload the schema cache after migrations. Requires the `service_role`.
pub async fn reload_schema(State(state): State<AppState>, headers: HeaderMap) -> Result<Json<Value>, ApiError> {
    let auth = state.verifier.authenticate(&headers)?;
    if !auth.is_service() {
        return Err(ApiError::Forbidden);
    }
    let cache = crate::schema::SchemaCache::load(&state.pool, &state.config.db_schema).await?;
    let relations = cache.relations.len();
    state.replace_schema(Arc::new(cache));
    Ok(Json(json!({ "status": "reloaded", "relations": relations })))
}

pub async fn not_found() -> ApiError {
    ApiError::NotFound("route".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_range_format() {
        assert_eq!(content_range(0, 0, None), "*/*");
        assert_eq!(content_range(10, 5, Some(42)), "10-14/42");
    }

    #[test]
    fn prefer_header() {
        let mut h = HeaderMap::new();
        h.insert("prefer", "return=minimal, count=exact".parse().unwrap());
        let p = Prefer::from_headers(&h);
        assert!(p.minimal && p.count_exact);
    }
}
