//! The auto-generated REST API (`/rest/v1`), compatible with PostgREST as
//! `@supabase/postgrest-js` uses it.

mod field;
mod filter;
mod headers;
mod lex;
mod openapi;
mod query;
mod read;
mod reload;
mod render;
mod respond;
mod rpc;
mod select;
mod write;

use axum::{
    Json, Router,
    extract::State,
    routing::{get, post},
};
use serde_json::{Value, json};

pub use reload::spawn_schema_listener;

use crate::{AppState, error::ApiError};

pub fn router(_state: &AppState) -> Router<AppState> {
    Router::new()
        .route("/rest/v1", get(openapi::root))
        .route("/rest/v1/", get(openapi::root))
        .route("/rest/v1/rpc/{function}", get(rpc::get).post(rpc::post))
        .route("/rest/v1/{relation}", get(read::read).post(write::insert).patch(write::update).delete(write::delete))
        .route("/admin/schema/reload", post(reload::handler))
}

pub async fn health() -> Json<Value> {
    Json(json!({ "status": "ok" }))
}

pub async fn ready(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    let client = state.pool.get().await?;
    client.query_one("select 1", &[]).await?;
    Ok(Json(json!({ "status": "ready" })))
}

pub async fn not_found() -> ApiError {
    ApiError::NotFound("route".into())
}
