//! One joined channel: join, its client events and its end.

use std::time::Duration;

use serde::Deserialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::{
    authz::{self, Permissions},
    changes::{self, Binding, Spec, Subscriber},
    protocol::Broadcast,
    registry::{Member, TopicKey},
    sink::Sink,
};
use crate::{AppState, auth::AuthContext};

/// How long a join waits for the change stream before reporting failure.
const STREAM_TIMEOUT: Duration = Duration::from_secs(10);
/// A topic must fit in the one byte length of a binary frame.
const MAX_TOPIC_BYTES: usize = 255;
const MAX_BINDINGS: usize = 50;

#[derive(Default, Deserialize)]
#[serde(default)]
struct JoinPayload {
    config: ChannelConfig,
    access_token: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ChannelConfig {
    broadcast: BroadcastConfig,
    presence: PresenceConfig,
    postgres_changes: Vec<Spec>,
    private: bool,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct BroadcastConfig {
    ack: bool,
    #[serde(rename = "self")]
    own: bool,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct PresenceConfig {
    key: String,
    enabled: bool,
}

/// Token expiry as seconds since the epoch.
pub fn expiry(auth: &AuthContext) -> Option<i64> {
    auth.claims.get("exp").and_then(Value::as_i64)
}

pub struct Channel {
    id: u64,
    join_ref: Option<String>,
    topic: TopicKey,
    pub auth: AuthContext,
    permissions: Permissions,
    ack: bool,
    presence_key: String,
    wants_presence: bool,
    streams_changes: bool,
}

/// What a join needs from its connection.
pub struct Connection<'a> {
    pub state: &'a AppState,
    pub sink: &'a Sink,
    pub auth: &'a AuthContext,
}

impl Channel {
    /// Join `topic` (`realtime:<name>`). The reply is sent here; the error is
    /// the reason reported to the client.
    pub async fn join(
        connection: &Connection<'_>,
        topic: &str,
        join_ref: Option<String>,
        reference: Option<&str>,
        payload: Value,
    ) -> Result<Self, String> {
        let Connection { state, sink, auth } = connection;
        let name = topic
            .strip_prefix("realtime:")
            .filter(|n| !n.is_empty() && topic.len() <= MAX_TOPIC_BYTES)
            .ok_or("invalid topic")?;
        let payload: JoinPayload = serde_json::from_value(payload).map_err(|e| format!("invalid join payload: {e}"))?;
        let config = payload.config;
        let auth = match &payload.access_token {
            Some(token) => state.verifier.verify(token).map_err(|e| e.to_string())?,
            None => (*auth).clone(),
        };
        if expiry(&auth).is_some_and(|exp| exp <= chrono::Utc::now().timestamp()) {
            return Err("invalid or expired token".into());
        }
        let key = TopicKey { name: name.to_owned(), private: config.private };
        let permissions = if key.private {
            authz::permissions(state, &auth, name).await.map_err(|err| {
                tracing::error!(error = %err, "channel authorization failed");
                "could not authorize the channel".to_owned()
            })?
        } else {
            Permissions::PUBLIC
        };
        if !permissions.may_join() {
            return Err("you do not have permissions to read from this channel".into());
        }
        if config.postgres_changes.len() > MAX_BINDINGS {
            return Err("too many postgres_changes bindings".into());
        }
        let mut bindings = Vec::with_capacity(config.postgres_changes.len());
        for spec in config.postgres_changes {
            if !state.config.realtime.postgres_changes {
                return Err("postgres_changes is disabled".into());
            }
            let id = state.realtime.registry.next_id();
            bindings.push(Binding::prepare(state, id, spec).await?);
        }

        let id = state.realtime.registry.next_id();
        let echoed: Vec<Value> = bindings.iter().map(Binding::echo).collect();
        sink.reply(join_ref.as_deref(), reference, topic, "ok", &json!({ "postgres_changes": echoed }));
        state.realtime.registry.join(
            &key,
            id,
            Member {
                sink: (*sink).clone(),
                join_ref: join_ref.clone(),
                self_broadcast: config.broadcast.own,
                receives_broadcast: permissions.broadcast.read,
                receives_presence: config.presence.enabled && permissions.presence.read,
            },
        );
        let streams_changes = !bindings.is_empty();
        if streams_changes {
            let subscriber = Subscriber {
                sink: (*sink).clone(),
                topic: key.wire(),
                join_ref: join_ref.clone(),
                auth: auth.clone(),
                bindings: bindings.into(),
            };
            let ready = state.realtime.changes.subscribe(state, id, subscriber);
            tokio::spawn(changes::report_ready(ready, STREAM_TIMEOUT, (*sink).clone(), join_ref.clone(), key.clone()));
        }
        let presence_key = match config.presence.key {
            k if k.is_empty() => Uuid::new_v4().to_string(),
            k => k,
        };
        Ok(Self {
            id,
            join_ref,
            topic: key,
            auth,
            permissions,
            ack: config.broadcast.ack,
            presence_key,
            wants_presence: config.presence.enabled,
            streams_changes,
        })
    }

    pub fn broadcast(&self, state: &AppState, sink: &Sink, reference: Option<&str>, broadcast: &Broadcast) {
        let allowed = self.permissions.broadcast.write;
        if allowed {
            state.realtime.registry.publish(&self.topic, broadcast, Some(self.id));
        }
        if self.ack {
            let (status, response) = if allowed {
                ("ok", json!({}))
            } else {
                ("error", json!({ "reason": "you do not have permissions to send on this channel" }))
            };
            sink.reply(self.join_ref.as_deref(), reference, &self.topic.wire(), status, &response);
        }
    }

    /// A `presence` event: `track` or `untrack`.
    pub fn presence(&self, state: &AppState, sink: &Sink, reference: Option<&str>, payload: &Value) {
        let registry = &state.realtime.registry;
        let outcome = match payload.get("event").and_then(Value::as_str) {
            _ if !self.permissions.presence.write => Err("you do not have permissions to track presence"),
            Some("track") => match payload.get("payload") {
                Some(Value::Object(meta)) => {
                    registry.track(&self.topic, self.id, &self.presence_key, meta.clone());
                    Ok(())
                }
                None => {
                    registry.track(&self.topic, self.id, &self.presence_key, Map::new());
                    Ok(())
                }
                Some(_) => Err("presence payload must be an object"),
            },
            Some("untrack") => {
                registry.untrack(&self.topic, self.id);
                Ok(())
            }
            _ => Err("unknown presence event"),
        };
        let (status, response) = match outcome {
            Ok(()) => ("ok", json!({})),
            Err(reason) => ("error", json!({ "reason": reason })),
        };
        sink.reply(self.join_ref.as_deref(), reference, &self.topic.wire(), status, &response);
    }

    /// Replace the channel's token. On error the channel must be closed.
    pub async fn refresh(&mut self, state: &AppState, token: &str) -> Result<(), String> {
        let auth = state.verifier.verify(token).map_err(|e| e.to_string())?;
        if self.topic.private {
            self.permissions = authz::permissions(state, &auth, &self.topic.name).await.map_err(|err| {
                tracing::error!(error = %err, "channel authorization failed");
                "could not authorize the channel".to_owned()
            })?;
            if !self.permissions.may_join() {
                return Err("you do not have permissions to read from this channel".into());
            }
            state.realtime.registry.set_permissions(
                &self.topic,
                self.id,
                self.permissions.broadcast.read,
                self.wants_presence && self.permissions.presence.read,
            );
        }
        if self.streams_changes {
            state.realtime.changes.set_auth(self.id, auth.clone());
        }
        self.auth = auth;
        Ok(())
    }

    /// Stop every delivery to this channel.
    pub fn close(&self, state: &AppState) {
        state.realtime.registry.leave(&self.topic, self.id);
        if self.streams_changes {
            state.realtime.changes.unsubscribe(self.id);
        }
    }

    /// Tell the client the server ended the channel, and why.
    pub fn evict(&self, state: &AppState, sink: &Sink, reason: Option<&str>) {
        self.close(state);
        let (join_ref, topic) = (self.join_ref.as_deref(), self.topic.wire());
        if let Some(reason) = reason {
            let payload =
                json!({ "status": "error", "extension": "system", "message": reason, "channel": self.topic.name });
            sink.push(join_ref, &topic, "system", &payload);
        }
        sink.send(super::protocol::encode(sink.vsn, join_ref, join_ref, &topic, "phx_close", &json!({})));
    }
}
