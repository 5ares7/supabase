//! Management of functions and their secrets. Mounted behind the panel login.

use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::{get, put},
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_postgres::error::SqlState;

use super::secrets;
use crate::{AppState, error::ApiError};

/// Names set by the server or that change how Deno itself behaves.
const RESERVED_PREFIXES: [&str; 5] = ["SUPABASE_", "DENO_", "NODE_", "LD_", "V8_"];
const RESERVED: [&str; 7] = ["PATH", "HOME", "NO_COLOR", "HTTP_PROXY", "HTTPS_PROXY", "NO_PROXY", "TMPDIR"];

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/panel/api/functions", get(list))
        .route("/panel/api/functions/{slug}", get(read).put(publish).delete(remove))
        .route("/panel/api/functions/{slug}/logs", get(logs))
        .route("/panel/api/function-secrets", get(list_secrets))
        .route("/panel/api/function-secrets/{name}", put(save_secret).delete(remove_secret))
}

async fn client(state: &AppState) -> Result<deadpool_postgres::Object, ApiError> {
    Ok(state.admin_pool.as_ref().ok_or(ApiError::Unavailable)?.get().await?)
}

fn not_found() -> ApiError {
    ApiError::NotFound("function not found".into())
}

async fn list(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    let rows = client(&state)
        .await?
        .query(
            "select to_jsonb(f) as f, slug from (select slug, verify_jwt, version, updated_at from olimpo.functions) f \
             order by slug",
            &[],
        )
        .await?;
    let mut functions = Vec::with_capacity(rows.len());
    for row in rows {
        let mut function: Value = row.get(0);
        function["running"] = state.functions.slot(row.get(1)).is_running().await.into();
        functions.push(function);
    }
    Ok(Json(json!({ "available": state.config.functions.deno.is_some(), "functions": functions })))
}

async fn read(State(state): State<AppState>, Path(slug): Path<String>) -> Result<Json<Value>, ApiError> {
    let row = client(&state)
        .await?
        .query_opt("select to_jsonb(f) from olimpo.functions f where slug = $1", &[&slug])
        .await?
        .ok_or_else(not_found)?;
    Ok(Json(row.get(0)))
}

#[derive(Deserialize)]
struct Publish {
    source: String,
    verify_jwt: bool,
    /// Fail when the function already exists.
    #[serde(default)]
    create: bool,
}

async fn publish(
    State(state): State<AppState>,
    Path(slug): Path<String>,
    Json(body): Json<Publish>,
) -> Result<Json<Value>, ApiError> {
    let on_conflict = if body.create {
        ""
    } else {
        "on conflict (slug) do update set source = excluded.source, verify_jwt = excluded.verify_jwt, \
         version = f.version + 1, updated_at = now()"
    };
    let sql = format!(
        "insert into olimpo.functions as f (slug, source, verify_jwt) values ($1, $2, $3) {on_conflict} \
         returning to_jsonb(f) - 'source'"
    );
    match client(&state).await?.query_one(&sql, &[&slug, &body.source, &body.verify_jwt]).await {
        Ok(row) => Ok(Json(row.get(0))),
        Err(err) if err.code() == Some(&SqlState::UNIQUE_VIOLATION) => {
            Err(ApiError::Conflict(format!("function {slug} already exists")))
        }
        Err(err) if err.code() == Some(&SqlState::CHECK_VIOLATION) => {
            Err(ApiError::BadRequest("use lowercase letters, digits, hyphens and underscores for the name".into()))
        }
        Err(err) => Err(err.into()),
    }
}

async fn remove(State(state): State<AppState>, Path(slug): Path<String>) -> Result<StatusCode, ApiError> {
    if client(&state).await?.execute("delete from olimpo.functions where slug = $1", &[&slug]).await? == 0 {
        return Err(not_found());
    }
    state.functions.remove(&slug).await;
    Ok(StatusCode::NO_CONTENT)
}

async fn logs(State(state): State<AppState>, Path(slug): Path<String>) -> Result<Json<Value>, ApiError> {
    let row = client(&state)
        .await?
        .query_one(
            "select coalesce(jsonb_agg(to_jsonb(l) order by l.id desc), '[]') from \
             (select id, at, level, message from olimpo.function_logs where slug = $1 order by id desc limit 200) l",
            &[&slug],
        )
        .await?;
    Ok(Json(row.get(0)))
}

async fn list_secrets(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    let sql = "select coalesce(jsonb_agg(jsonb_build_object('name', name, 'updated_at', updated_at) order by name), '[]') \
               from olimpo.function_secrets";
    Ok(Json(client(&state).await?.query_one(sql, &[]).await?.get(0)))
}

#[derive(Deserialize)]
struct SecretValue {
    value: String,
}

async fn save_secret(
    State(state): State<AppState>,
    Path(name): Path<String>,
    Json(body): Json<SecretValue>,
) -> Result<StatusCode, ApiError> {
    if RESERVED.contains(&name.as_str()) || RESERVED_PREFIXES.iter().any(|p| name.starts_with(p)) {
        return Err(ApiError::BadRequest(format!("{name} is reserved by the server")));
    }
    if body.value.contains('\0') {
        return Err(ApiError::BadRequest("the value cannot contain NUL".into()));
    }
    let sealed = secrets::seal(&state.config.jwt_secret, &name, &body.value)?;
    let sql = "insert into olimpo.function_secrets (name, sealed) values ($1, $2) \
               on conflict (name) do update set sealed = excluded.sealed, updated_at = now()";
    match client(&state).await?.execute(sql, &[&name, &sealed]).await {
        Ok(_) => {}
        Err(err) if err.code() == Some(&SqlState::CHECK_VIOLATION) => {
            return Err(ApiError::BadRequest("use uppercase letters, digits and underscores for the name".into()));
        }
        Err(err) => return Err(err.into()),
    }
    state.functions.restart_all().await;
    Ok(StatusCode::NO_CONTENT)
}

async fn remove_secret(State(state): State<AppState>, Path(name): Path<String>) -> Result<StatusCode, ApiError> {
    client(&state).await?.execute("delete from olimpo.function_secrets where name = $1", &[&name]).await?;
    state.functions.restart_all().await;
    Ok(StatusCode::NO_CONTENT)
}
