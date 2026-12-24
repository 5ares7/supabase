//! Realtime service (`/realtime/v1`): broadcast, presence and table changes.

mod authz;
mod changes;
mod channel;
mod http;
mod presence;
mod protocol;
mod registry;
mod relay;
mod sink;
mod socket;

use std::{
    sync::{
        Arc, PoisonError, RwLock,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{
    Router,
    extract::{DefaultBodyLimit, Query, State, WebSocketUpgrade},
    http::StatusCode,
    response::Response,
    routing::{get, post},
};
use serde::Deserialize;

use crate::{AppState, config::RealtimeConfig, error::ApiError};

/// Largest WebSocket message or HTTP broadcast body accepted.
pub const MAX_MESSAGE_BYTES: usize = 256 * 1024;

/// Per-connection protections.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// A connection that sends nothing for this long is closed. Clients send
    /// a heartbeat every 25 seconds.
    pub idle_timeout: Duration,
    /// Messages waiting to be written before the consumer is dropped.
    pub outbound_queue: usize,
    pub messages_per_second: u32,
    pub message_burst: u32,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            idle_timeout: Duration::from_secs(60),
            outbound_queue: 256,
            messages_per_second: 100,
            message_burst: 200,
        }
    }
}

/// Shared state of the realtime service.
pub struct Hub {
    registry: registry::Registry,
    changes: changes::Feed,
    limits: RwLock<Limits>,
    connections: Arc<AtomicUsize>,
}

impl Hub {
    pub fn new(_config: &RealtimeConfig) -> Self {
        Self {
            registry: registry::Registry::default(),
            changes: changes::Feed::default(),
            limits: RwLock::default(),
            connections: Arc::default(),
        }
    }

    pub fn limits(&self) -> Limits {
        *self.limits.read().unwrap_or_else(PoisonError::into_inner)
    }

    /// Applies to connections opened from now on.
    pub fn set_limits(&self, limits: Limits) {
        *self.limits.write().unwrap_or_else(PoisonError::into_inner) = limits;
    }
}

/// Counts an open connection until dropped.
struct Slot(Arc<AtomicUsize>);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

#[derive(Deserialize)]
struct Params {
    apikey: Option<String>,
    vsn: Option<String>,
}

async fn upgrade(
    State(state): State<AppState>,
    Query(params): Query<Params>,
    ws: WebSocketUpgrade,
) -> Result<Response, ApiError> {
    let token = params.apikey.ok_or(ApiError::Unauthorized("missing API key"))?;
    let auth = state.verifier.verify(&token)?;
    let vsn = protocol::Vsn::parse(params.vsn.as_deref())
        .ok_or_else(|| ApiError::BadRequest("unsupported serializer version".into()))?;
    let slot = Slot(Arc::clone(&state.realtime.connections));
    if slot.0.fetch_add(1, Ordering::Relaxed) >= state.config.realtime.max_connections {
        return Err(ApiError::api(StatusCode::SERVICE_UNAVAILABLE, "too_many_connections", "too many connections"));
    }
    let limits = state.realtime.limits();
    Ok(ws.max_message_size(MAX_MESSAGE_BYTES).max_frame_size(MAX_MESSAGE_BYTES).on_upgrade(move |socket| async move {
        let _slot = slot;
        socket::run(state, auth, vsn, limits, socket).await;
    }))
}

/// Start background work (notifications). Called once by `serve`.
pub fn spawn(state: &AppState) {
    crate::rest::spawn_schema_listener(state);
    relay::spawn(state);
}

pub fn router(_state: &AppState) -> Router<AppState> {
    Router::new()
        .route("/realtime/v1/websocket", get(upgrade))
        .route("/realtime/v1/api/broadcast", post(http::broadcast))
        .layer(DefaultBodyLimit::max(MAX_MESSAGE_BYTES))
}
