//! Delivery of messages written with `realtime.send`, and their retention.
//!
//! The function stores the message and sends its id with `NOTIFY`, which is
//! transactional and keeps the payload clear of the 8000 byte limit. Messages
//! sent while the listener is reconnecting are not delivered.

use std::time::Duration;

use serde_json::{Value, json};

use super::{protocol::Broadcast, registry::TopicKey};
use crate::{
    AppState, db,
    db::ServiceRole,
    error::ApiError,
    listen::{self, Event},
};

const CHANNELS: &[&str] = &["olimpo_realtime"];
const CLEANUP_EVERY: Duration = Duration::from_secs(3600);

async fn deliver(state: &AppState, id: &str) -> Result<(), ApiError> {
    let mut client = state.pool.get().await?;
    let tx = db::begin_service(&mut client, ServiceRole::Realtime, state.config.statement_timeout).await?;
    let row = tx
        .query_opt(
            "select topic, event, payload, private from realtime.messages \
             where id = $1::text::uuid and extension = 'broadcast'",
            &[&id],
        )
        .await?;
    tx.commit().await?;
    let Some(row) = row else { return Ok(()) };
    let key = TopicKey { name: row.get(0), private: row.get(3) };
    let event: Option<String> = row.get(1);
    let payload: Option<Value> = row.get(2);
    let body = json!({ "type": "broadcast", "event": event, "payload": payload });
    state.realtime.registry.publish(&key, &Broadcast::Json(body), None);
    Ok(())
}

async fn cleanup(state: &AppState) -> Result<(), ApiError> {
    let mut client = state.pool.get().await?;
    let tx = db::begin_service(&mut client, ServiceRole::Realtime, state.config.statement_timeout).await?;
    tx.execute("delete from realtime.messages where inserted_at < now() - interval '3 days'", &[]).await?;
    tx.commit().await?;
    Ok(())
}

pub fn spawn(state: &AppState) {
    let mut events = listen::listen(state.config.database_url.clone(), CHANNELS);
    let relay = state.clone();
    tokio::spawn(async move {
        while let Some(event) = events.recv().await {
            if let Event::Notification { payload } = event
                && let Err(err) = deliver(&relay, &payload).await
            {
                tracing::error!(error = %err, "could not deliver a realtime message");
            }
        }
    });
    let state = state.clone();
    tokio::spawn(async move {
        let mut timer = tokio::time::interval(CLEANUP_EVERY);
        loop {
            timer.tick().await;
            if let Err(err) = cleanup(&state).await {
                tracing::warn!(error = %err, "could not remove old realtime messages");
            }
        }
    });
}
