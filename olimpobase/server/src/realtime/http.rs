//! Broadcasting over plain HTTP: `POST /realtime/v1/api/broadcast`.

use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode},
};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{authz, protocol::Broadcast, registry::TopicKey};
use crate::{AppState, error::ApiError};

const MAX_MESSAGES: usize = 100;

#[derive(Deserialize)]
pub struct Request {
    messages: Vec<Outgoing>,
}

#[derive(Deserialize)]
struct Outgoing {
    topic: String,
    event: String,
    #[serde(default)]
    payload: Value,
    #[serde(default)]
    private: bool,
}

/// Every message is authorized before any is delivered.
pub async fn broadcast(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<Request>,
) -> Result<StatusCode, ApiError> {
    let auth = state.verifier.authenticate(&headers)?;
    if request.messages.len() > MAX_MESSAGES {
        return Err(ApiError::BadRequest(format!("at most {MAX_MESSAGES} messages per request")));
    }
    for message in request.messages.iter().filter(|m| m.private) {
        if !authz::permissions(&state, &auth, &message.topic).await?.broadcast.write {
            return Err(ApiError::Forbidden);
        }
    }
    for message in request.messages {
        let key = TopicKey { name: message.topic, private: message.private };
        let body = json!({ "type": "broadcast", "event": message.event, "payload": message.payload });
        state.realtime.registry.publish(&key, &Broadcast::Json(body), None);
    }
    Ok(StatusCode::ACCEPTED)
}
