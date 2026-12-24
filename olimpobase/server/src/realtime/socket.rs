//! The life of one WebSocket connection.

use std::{collections::HashMap, num::NonZeroU32, time::Duration};

use axum::extract::ws::{Message, WebSocket};
use futures_util::{SinkExt, StreamExt};
use governor::{DefaultDirectRateLimiter, Quota, RateLimiter};
use serde_json::{Value, json};
use tokio::{
    sync::mpsc,
    time::{Instant, sleep_until, timeout},
};
use tokio_util::sync::CancellationToken;

use super::{
    Limits,
    channel::{self, Channel, Connection},
    protocol::{self, Body, Incoming, Vsn},
    sink::Sink,
};
use crate::{AppState, auth::AuthContext};

const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(1);
/// Used when no channel token is due to expire.
const NO_EXPIRY: Duration = Duration::from_secs(86_400);

struct Session {
    state: AppState,
    auth: AuthContext,
    sink: Sink,
    /// Keyed by wire topic.
    channels: HashMap<String, Channel>,
}

fn quota(limits: &Limits) -> DefaultDirectRateLimiter {
    let rate = NonZeroU32::new(limits.messages_per_second).unwrap_or(NonZeroU32::MIN);
    let burst = NonZeroU32::new(limits.message_burst).unwrap_or(NonZeroU32::MIN);
    RateLimiter::direct(Quota::per_second(rate).allow_burst(burst))
}

impl Session {
    /// When the next channel token expires.
    fn next_expiry(&self) -> Instant {
        let now = chrono::Utc::now().timestamp();
        self.channels
            .values()
            .filter_map(|c| channel::expiry(&c.auth))
            .min()
            .map_or(Instant::now() + NO_EXPIRY, |exp| {
                Instant::now() + Duration::from_secs(u64::try_from(exp - now).unwrap_or(0))
            })
    }

    fn expire(&mut self) {
        let now = chrono::Utc::now().timestamp();
        let expired: Vec<String> = self
            .channels
            .iter()
            .filter(|(_, c)| channel::expiry(&c.auth).is_some_and(|exp| exp <= now))
            .map(|(topic, _)| topic.clone())
            .collect();
        for topic in expired {
            if let Some(channel) = self.channels.remove(&topic) {
                channel.evict(&self.state, &self.sink, Some("Token has expired"));
            }
        }
    }

    fn error(&self, frame: &Incoming, reason: &str) {
        let response = json!({ "reason": reason });
        self.sink.reply(frame.join_ref.as_deref(), frame.reference.as_deref(), &frame.topic, "error", &response);
    }

    async fn join(&mut self, frame: Incoming, payload: Value) {
        // A second join of a topic replaces the first.
        if let Some(previous) = self.channels.remove(&frame.topic) {
            previous.evict(&self.state, &self.sink, None);
        }
        if self.channels.len() >= self.state.config.realtime.max_channels_per_connection {
            return self.error(&frame, "too many channels");
        }
        let connection = Connection { state: &self.state, sink: &self.sink, auth: &self.auth };
        let join_ref = frame.join_ref.clone().or_else(|| frame.reference.clone());
        match Channel::join(&connection, &frame.topic, join_ref, frame.reference.as_deref(), payload).await {
            Ok(channel) => {
                self.channels.insert(frame.topic, channel);
            }
            Err(reason) => self.error(&frame, &reason),
        }
    }

    async fn handle(&mut self, mut frame: Incoming) {
        let body = std::mem::replace(&mut frame.body, Body::Json(Value::Null));
        let reference = frame.reference.as_deref();
        match body {
            Body::Broadcast(broadcast) => {
                if let Some(channel) = self.channels.get(&frame.topic) {
                    channel.broadcast(&self.state, &self.sink, reference, &broadcast);
                }
            }
            Body::Json(payload) => match frame.event.as_str() {
                "heartbeat" if frame.topic == "phoenix" => {
                    self.sink.reply(None, reference, "phoenix", "ok", &json!({}));
                }
                "phx_join" => self.join(frame, payload).await,
                "phx_leave" => {
                    let join_ref = frame.join_ref.as_deref();
                    self.sink.reply(join_ref, reference, &frame.topic, "ok", &json!({}));
                    if let Some(channel) = self.channels.remove(&frame.topic) {
                        channel.evict(&self.state, &self.sink, None);
                    }
                }
                "access_token" => {
                    let Some(token) = payload.get("access_token").and_then(Value::as_str) else { return };
                    let Some(mut channel) = self.channels.remove(&frame.topic) else { return };
                    match channel.refresh(&self.state, token).await {
                        Ok(()) => {
                            self.channels.insert(frame.topic, channel);
                        }
                        Err(reason) => channel.evict(&self.state, &self.sink, Some(&reason)),
                    }
                }
                event => match self.channels.get(&frame.topic) {
                    Some(channel) if event == "broadcast" => {
                        let broadcast = protocol::Broadcast::Json(payload);
                        channel.broadcast(&self.state, &self.sink, reference, &broadcast);
                    }
                    Some(channel) if event == "presence" => {
                        channel.presence(&self.state, &self.sink, reference, &payload);
                    }
                    Some(_) => self.error(&frame, "unknown event"),
                    None => self.error(&frame, "channel is not joined"),
                },
            },
        }
    }
}

/// Serve `socket` until it closes, misbehaves or stops sending heartbeats.
pub async fn run(state: AppState, auth: AuthContext, vsn: Vsn, limits: Limits, socket: WebSocket) {
    let (mut writer, mut reader) = socket.split();
    let (queue, mut outbound) = mpsc::channel::<Message>(limits.outbound_queue);
    let kill = CancellationToken::new();
    let writer_kill = kill.clone();
    let writing = tokio::spawn(async move {
        loop {
            let message = tokio::select! {
                () = writer_kill.cancelled() => break,
                message = outbound.recv() => message,
            };
            let Some(message) = message else { break };
            if !matches!(timeout(WRITE_TIMEOUT, writer.send(message)).await, Ok(Ok(()))) {
                writer_kill.cancel();
                break;
            }
        }
        // Best effort: the peer may already be gone.
        match timeout(CLOSE_TIMEOUT, writer.close()).await {
            Ok(Ok(())) => {}
            outcome => tracing::debug!(?outcome, "websocket was not closed cleanly"),
        }
    });

    let sink = Sink::new(queue, kill.clone(), vsn);
    let mut session = Session { state, auth, sink, channels: HashMap::new() };
    let limiter = quota(&limits);
    let mut idle_deadline = Instant::now() + limits.idle_timeout;
    loop {
        let message = tokio::select! {
            () = kill.cancelled() => break,
            () = sleep_until(idle_deadline) => break,
            () = sleep_until(session.next_expiry()) => {
                session.expire();
                continue;
            }
            message = reader.next() => message,
        };
        let Some(Ok(message)) = message else { break };
        idle_deadline = Instant::now() + limits.idle_timeout;
        let frame = match message {
            Message::Text(text) => protocol::decode_text(vsn, &text),
            Message::Binary(bytes) if vsn == Vsn::V2 => protocol::decode_binary(bytes),
            Message::Close(_) => break,
            Message::Ping(_) | Message::Pong(_) => continue,
            Message::Binary(_) => break,
        };
        if limiter.check().is_err() {
            tracing::debug!("closing a connection that exceeds the message rate");
            break;
        }
        match frame {
            Ok(frame) => session.handle(frame).await,
            Err(err) => {
                tracing::debug!(error = %err, "closing a connection that sent a bad frame");
                break;
            }
        }
    }

    for channel in session.channels.values() {
        channel.close(&session.state);
    }
    // Dropping the last sender lets the writer flush and close.
    drop(session);
    match timeout(WRITE_TIMEOUT, writing).await {
        Ok(Ok(())) => {}
        outcome => tracing::debug!(?outcome, "websocket writer did not finish"),
    }
}
