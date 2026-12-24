//! Who is joined to which topic, and fan-out to them.

use std::{
    collections::{BTreeMap, HashMap},
    sync::{
        Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
};

use serde_json::{Map, Value};

use super::{
    presence::{Diff, Presence},
    protocol::{self, Broadcast, Vsn},
    sink::Sink,
};

/// Public and private channels of the same name are different topics, so a
/// public subscriber can never receive private messages.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct TopicKey {
    /// Without the `realtime:` prefix.
    pub name: String,
    pub private: bool,
}

impl TopicKey {
    pub fn wire(&self) -> String {
        format!("realtime:{}", self.name)
    }
}

/// One joined channel of one connection.
#[derive(Debug)]
pub struct Member {
    pub sink: Sink,
    pub join_ref: Option<String>,
    pub self_broadcast: bool,
    pub receives_broadcast: bool,
    /// Wants `presence_state` and `presence_diff`.
    pub receives_presence: bool,
}

#[derive(Default)]
struct Topic {
    members: BTreeMap<u64, Member>,
    presence: Presence,
}

impl Topic {
    fn announce(&self, wire: &str, diff: Diff) {
        if diff.is_empty() {
            return;
        }
        let payload = diff.into_payload();
        for member in self.members.values().filter(|m| m.receives_presence) {
            member.sink.push(member.join_ref.as_deref(), wire, "presence_diff", &payload);
        }
    }
}

#[derive(Default)]
pub struct Registry {
    topics: Mutex<HashMap<TopicKey, Topic>>,
    ids: AtomicU64,
}

impl Registry {
    pub fn next_id(&self) -> u64 {
        self.ids.fetch_add(1, Ordering::Relaxed) + 1
    }

    fn topics(&self) -> MutexGuard<'_, HashMap<TopicKey, Topic>> {
        self.topics.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Add a member. The presence state is queued under the same lock, so no
    /// diff can overtake it.
    pub fn join(&self, key: &TopicKey, id: u64, member: Member) {
        let mut topics = self.topics();
        let topic = topics.entry(key.clone()).or_default();
        if member.receives_presence {
            member.sink.push(member.join_ref.as_deref(), &key.wire(), "presence_state", &topic.presence.state());
        }
        topic.members.insert(id, member);
    }

    pub fn leave(&self, key: &TopicKey, id: u64) {
        let mut topics = self.topics();
        let Some(topic) = topics.get_mut(key) else { return };
        topic.members.remove(&id);
        let diff = topic.presence.untrack(id);
        topic.announce(&key.wire(), diff);
        if topic.members.is_empty() {
            topics.remove(key);
        }
    }

    /// Change what a member may receive after its token was refreshed.
    pub fn set_permissions(&self, key: &TopicKey, id: u64, broadcast: bool, presence: bool) {
        let mut topics = self.topics();
        let Some(topic) = topics.get_mut(key) else { return };
        let Some(member) = topic.members.get_mut(&id) else { return };
        member.receives_broadcast = broadcast;
        // A member that starts receiving presence missed every earlier diff.
        if presence && !member.receives_presence {
            member.sink.push(member.join_ref.as_deref(), &key.wire(), "presence_state", &topic.presence.state());
        }
        member.receives_presence = presence;
    }

    pub fn track(&self, key: &TopicKey, id: u64, presence_key: &str, meta: Map<String, Value>) {
        let phx_ref = self.next_id();
        if let Some(topic) = self.topics().get_mut(key) {
            let diff = topic.presence.track(id, presence_key, meta, phx_ref);
            topic.announce(&key.wire(), diff);
        }
    }

    pub fn untrack(&self, key: &TopicKey, id: u64) {
        if let Some(topic) = self.topics().get_mut(key) {
            let diff = topic.presence.untrack(id);
            topic.announce(&key.wire(), diff);
        }
    }

    /// Deliver to every member; `sender` is skipped unless it asked for its
    /// own messages. Each serialization is built at most once.
    pub fn publish(&self, key: &TopicKey, broadcast: &Broadcast, sender: Option<u64>) {
        let topics = self.topics();
        let Some(topic) = topics.get(key) else { return };
        let wire = key.wire();
        let (mut v1, mut v2, mut binary) = (None, None, None);
        for (id, member) in &topic.members {
            if !member.receives_broadcast || (sender == Some(*id) && !member.self_broadcast) {
                continue;
            }
            let message = match (broadcast, member.sink.vsn) {
                (Broadcast::Json(body), Vsn::V1) => {
                    Some(v1.get_or_insert_with(|| protocol::encode(Vsn::V1, None, None, &wire, "broadcast", body)))
                }
                (Broadcast::Json(body), Vsn::V2) => {
                    Some(v2.get_or_insert_with(|| protocol::encode(Vsn::V2, None, None, &wire, "broadcast", body)))
                }
                // Serializer 1.0.0 has no binary frames.
                (Broadcast::Binary { .. }, Vsn::V1) => None,
                (Broadcast::Binary { event, metadata, data }, Vsn::V2) => {
                    binary.get_or_insert_with(|| protocol::encode_binary(&wire, event, metadata, data)).as_mut()
                }
            };
            if let Some(message) = message {
                member.sink.send(message.clone());
            }
        }
    }
}
