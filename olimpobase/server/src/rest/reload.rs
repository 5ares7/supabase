//! Keeping the schema cache current: on request and on DDL notifications.

use std::{sync::Arc, time::Duration};

use axum::{Json, extract::State, http::HeaderMap};
use serde_json::{Value, json};

use crate::{
    AppState,
    error::ApiError,
    listen::{self, Event},
    schema::SchemaCache,
};

/// `olimpo` is ours; `pgrst` is what existing migrations already send.
const CHANNELS: &[&str] = &["olimpo", "pgrst"];
/// A migration fires one notification per statement; reload once for all.
const SETTLE: Duration = Duration::from_millis(100);

async fn reload(state: &AppState) -> Result<usize, ApiError> {
    let schemas = crate::schema::schema_list(&state.config.db_schema);
    let cache = SchemaCache::load(&state.pool, &schemas).await?;
    let relations = cache.relations.len();
    state.replace_schema(Arc::new(cache));
    Ok(relations)
}

fn requests_reload(event: &Event) -> bool {
    match event {
        // Changes may have happened while not listening.
        Event::Listening => true,
        Event::Notification { payload } => payload.is_empty() || payload == "reload schema",
    }
}

/// Reload the cache whenever the database reports DDL.
pub fn spawn_schema_listener(state: &AppState) {
    let state = state.clone();
    let mut events = listen::listen(state.config.database_url.clone(), CHANNELS);
    tokio::spawn(async move {
        while let Some(event) = events.recv().await {
            if !requests_reload(&event) {
                continue;
            }
            tokio::time::sleep(SETTLE).await;
            while events.try_recv().is_ok() {}
            if let Err(err) = reload(&state).await {
                tracing::error!(error = %err, "schema reload failed; keeping the previous cache");
            }
        }
    });
}

/// Manual reload. Requires the `service_role`.
pub async fn handler(State(state): State<AppState>, headers: HeaderMap) -> Result<Json<Value>, ApiError> {
    if !state.verifier.authenticate(&headers)?.is_service() {
        return Err(ApiError::Forbidden);
    }
    let relations = reload(&state).await?;
    Ok(Json(json!({ "status": "reloaded", "relations": relations })))
}
