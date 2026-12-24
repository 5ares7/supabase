//! Realtime service (`/realtime/v1`): broadcast, presence and table changes.

use axum::Router;

use crate::{AppState, config::RealtimeConfig};

/// Shared state of the realtime service.
pub struct Hub {}

impl Hub {
    pub fn new(_config: &RealtimeConfig) -> Self {
        Self {}
    }
}

/// Start background work (the change stream). Called once by `serve`.
pub fn spawn(state: &AppState) {
    crate::rest::spawn_schema_listener(state);
}

pub fn router(_state: &AppState) -> Router<AppState> {
    Router::new()
}
