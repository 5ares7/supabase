//! SQL API for the dashboard (`/pg`), equivalent to upstream's `postgres-meta`.
//!
//! It executes arbitrary SQL as a superuser. It only exists when
//! `OB_SQL_API_ENABLED` is set and only accepts the `service_role` key.

mod script;
mod value;

use axum::{
    Json, Router,
    extract::{RawQuery, Request, State},
    http::StatusCode,
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use deadpool_postgres::Pool;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio_postgres::{SimpleQueryMessage, types::Type};

use crate::{AppState, error::ApiError};

/// Catalog listings used by the dashboard.
struct Listing {
    sql: &'static str,
    /// Column compared with `included_schemas` / `excluded_schemas`.
    schema_column: Option<&'static str>,
}

/// Hidden unless `include_system_schemas=true`.
const SYSTEM_SCHEMAS: [&str; 4] = ["information_schema", "pg_catalog", "pg_toast", "olimpo"];

macro_rules! listing {
    ($file:literal, $column:expr) => {
        Listing { sql: include_str!(concat!("../../../db/pgmeta/", $file, ".sql")), schema_column: $column }
    };
}

pub fn router(state: &AppState) -> Router<AppState> {
    if state.admin_pool.is_none() {
        return Router::new();
    }
    let list = |listing: &'static Listing| {
        get(move |State(state): State<AppState>, RawQuery(q): RawQuery| async move {
            list(&state, listing, q.as_deref()).await
        })
    };
    static TABLES: Listing = listing!("tables_columns", Some("schema"));
    static VIEWS: Listing = listing!("views", Some("schema"));
    static MATERIALIZED_VIEWS: Listing = listing!("materialized_views", Some("schema"));
    static FOREIGN_TABLES: Listing = listing!("foreign_tables", Some("schema"));
    static TYPES: Listing = listing!("types", Some("schema"));
    static EXTENSIONS: Listing = listing!("extensions", None);
    static POLICIES: Listing = listing!("policies", Some("schema"));
    static PUBLICATIONS: Listing = listing!("publications", None);
    static TRIGGERS: Listing = listing!("triggers", Some("schema"));
    static COLUMN_PRIVILEGES: Listing = listing!("column_privileges", Some("relation_schema"));
    Router::new()
        .route("/pg/query", post(query))
        .route("/pg/tables", list(&TABLES))
        .route("/pg/views", list(&VIEWS))
        .route("/pg/materialized-views", list(&MATERIALIZED_VIEWS))
        .route("/pg/foreign-tables", list(&FOREIGN_TABLES))
        .route("/pg/types", list(&TYPES))
        .route("/pg/extensions", list(&EXTENSIONS))
        .route("/pg/policies", list(&POLICIES))
        .route("/pg/publications", list(&PUBLICATIONS))
        .route("/pg/triggers", list(&TRIGGERS))
        .route("/pg/column-privileges", list(&COLUMN_PRIVILEGES))
        .route_layer(middleware::from_fn_with_state(state.clone(), require_service_role))
}

async fn require_service_role(State(state): State<AppState>, req: Request, next: Next) -> Result<Response, ApiError> {
    if !state.verifier.authenticate(req.headers())?.is_service() {
        return Err(ApiError::Forbidden);
    }
    Ok(next.run(req).await)
}

fn pool(state: &AppState) -> Result<&Pool, ApiError> {
    state.admin_pool.as_ref().ok_or(ApiError::Unavailable)
}

/// Unlike the public API, the caller is an administrator: return everything
/// Postgres says about the failure.
struct SqlError(tokio_postgres::Error);

impl IntoResponse for SqlError {
    fn into_response(self) -> Response {
        let Some(db) = self.0.as_db_error() else {
            tracing::error!(error = %self.0, "admin connection error");
            return ApiError::Unavailable.into_response();
        };
        let mut formatted = format!("{}:  {}: {}", db.severity(), db.code().code(), db.message());
        for (label, text) in [("DETAIL", db.detail()), ("HINT", db.hint()), ("CONTEXT", db.where_())] {
            if let Some(text) = text {
                formatted.push_str(&format!("\n{label}:  {text}"));
            }
        }
        let body = json!({
            "message": db.message(), "code": db.code().code(), "detail": db.detail(), "hint": db.hint(),
            "error": db.message(), "formattedError": formatted,
        });
        (StatusCode::BAD_REQUEST, Json(body)).into_response()
    }
}

#[derive(Deserialize)]
struct QueryBody {
    query: String,
    #[serde(default)]
    parameters: Vec<Value>,
}

async fn query(State(state): State<AppState>, Json(body): Json<QueryBody>) -> Result<Response, ApiError> {
    let statements = script::split(&body.query, &body.parameters)?;
    // The session may be left in any state by the script (SET, open
    // transactions, temporary tables), so it is reset or thrown away.
    let client = pool(&state)?.get().await?;
    let result = run_script(&client, &statements).await;
    if client.batch_execute("rollback; discard all").await.is_err() {
        drop(deadpool_postgres::Object::take(client));
    }
    Ok(match result {
        Ok(rows) => Json(Value::Array(rows)).into_response(),
        Err(err) => SqlError(err).into_response(),
    })
}

/// Run statements in order and return the rows of the last one that has any.
///
/// Like the simple query protocol, a script without its own transaction
/// control is atomic.
async fn run_script(
    client: &deadpool_postgres::Object,
    statements: &[script::Statement],
) -> Result<Vec<Value>, tokio_postgres::Error> {
    let wrap = statements.len() > 1 && !statements.iter().any(|s| s.controls_transaction);
    if wrap {
        client.batch_execute("begin").await?;
    }
    let mut rows = Vec::new();
    for statement in statements {
        // Preparing is what reveals the column types; the text values come
        // from the simple protocol.
        let prepared = client.prepare(&statement.sql).await?;
        let types: Vec<Type> = prepared.columns().iter().map(|c| c.type_().clone()).collect();
        let messages = client.simple_query(&statement.sql).await?;
        if !types.is_empty() {
            rows = messages
                .iter()
                .filter_map(|m| match m {
                    SimpleQueryMessage::Row(row) => Some(row),
                    _ => None,
                })
                .map(|row| {
                    let mut object = Map::with_capacity(types.len());
                    for (i, (column, ty)) in row.columns().iter().zip(&types).enumerate() {
                        object.insert(column.name().to_owned(), value::from_text(ty, row.get(i)));
                    }
                    Value::Object(object)
                })
                .collect();
        }
    }
    if wrap {
        client.batch_execute("commit").await?;
    }
    Ok(rows)
}

async fn list(state: &AppState, listing: &Listing, raw_query: Option<&str>) -> Result<Response, ApiError> {
    let mut included = None;
    let mut excluded: Vec<String> = Vec::new();
    let mut system = false;
    let mut include_columns = true;
    let (mut limit, mut offset) = (i64::MAX, 0_i64);
    let names = |v: &str| v.split(',').filter(|s| !s.is_empty()).map(str::to_owned).collect::<Vec<_>>();
    let number = |name: &str, v: &str| {
        v.parse::<i64>()
            .ok()
            .filter(|n| *n >= 0)
            .ok_or_else(|| ApiError::BadRequest(format!("{name} must be a non-negative integer")))
    };
    for (key, v) in form_urlencoded::parse(raw_query.unwrap_or_default().as_bytes()) {
        match key.as_ref() {
            "included_schemas" if !v.is_empty() => included = Some(names(&v)),
            "excluded_schemas" => excluded = names(&v),
            "include_system_schemas" => system = v == "true",
            "include_columns" => include_columns = v != "false",
            "limit" => limit = number("limit", &v)?,
            "offset" => offset = number("offset", &v)?,
            _ => {}
        }
    }
    if !system {
        excluded.extend(SYSTEM_SCHEMAS.map(str::to_owned));
    }
    let projection = if include_columns { "to_jsonb(t)" } else { "to_jsonb(t) - 'columns'" };
    // The schema column is a constant from this file, never input.
    let filter = listing.schema_column.map_or_else(
        || "$1::text[] is null or $2::text[] is not null".to_owned(),
        |c| format!("($1::text[] is null or t.{c} = any($1)) and t.{c} <> all($2::text[])"),
    );
    let sql = format!(
        "select coalesce(jsonb_agg({projection}), '[]') from \
         (select * from ({}) t where {filter} limit $3 offset $4) t",
        listing.sql
    );
    let client = pool(state)?.get().await?;
    match client.query_one(&sql, &[&included, &excluded, &limit, &offset]).await {
        Ok(row) => Ok(Json(row.get::<_, Value>(0)).into_response()),
        Err(err) => Ok(SqlError(err).into_response()),
    }
}
