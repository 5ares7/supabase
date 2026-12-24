//! SQL API for administration (`/pg/query`), what the panel is built on.
//!
//! It executes arbitrary SQL as a superuser. It only exists when
//! `OB_SQL_API_ENABLED` is set and only accepts the `service_role` key.

mod script;
mod value;

use axum::{
    Json, Router,
    extract::{Request, State},
    http::StatusCode,
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::post,
};
use deadpool_postgres::Pool;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio_postgres::{SimpleQueryMessage, types::Type};

use crate::{AppState, error::ApiError};

pub fn router(state: &AppState) -> Router<AppState> {
    if state.admin_pool.is_none() {
        return Router::new();
    }
    Router::new()
        .route("/pg/query", post(query))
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
