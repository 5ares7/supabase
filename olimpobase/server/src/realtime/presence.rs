//! Presence metadata of one topic, in the shape `phoenix.js` merges.

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

#[derive(Debug)]
struct Entry {
    key: String,
    /// Includes `phx_ref`.
    meta: Map<String, Value>,
}

/// What changed, as the `presence_diff` payload.
#[derive(Debug, Default)]
pub struct Diff {
    joins: Map<String, Value>,
    leaves: Map<String, Value>,
}

impl Diff {
    pub fn is_empty(&self) -> bool {
        self.joins.is_empty() && self.leaves.is_empty()
    }

    pub fn into_payload(self) -> Value {
        json!({ "joins": self.joins, "leaves": self.leaves })
    }
}

fn add(target: &mut Map<String, Value>, entry: &Entry) {
    let group = target.entry(entry.key.clone()).or_insert_with(|| json!({ "metas": [] }));
    if let Some(metas) = group["metas"].as_array_mut() {
        metas.push(Value::Object(entry.meta.clone()));
    }
}

#[derive(Debug, Default)]
pub struct Presence {
    /// At most one entry per channel, ordered by channel id.
    entries: BTreeMap<u64, Entry>,
}

impl Presence {
    pub fn track(&mut self, owner: u64, key: &str, mut meta: Map<String, Value>, phx_ref: u64) -> Diff {
        let mut diff = Diff::default();
        meta.insert("phx_ref".into(), phx_ref.to_string().into());
        if let Some(previous) = self.entries.get(&owner) {
            add(&mut diff.leaves, previous);
            meta.insert("phx_ref_prev".into(), previous.meta["phx_ref"].clone());
        }
        let entry = Entry { key: key.to_owned(), meta };
        add(&mut diff.joins, &entry);
        self.entries.insert(owner, entry);
        diff
    }

    pub fn untrack(&mut self, owner: u64) -> Diff {
        let mut diff = Diff::default();
        if let Some(entry) = self.entries.remove(&owner) {
            add(&mut diff.leaves, &entry);
        }
        diff
    }

    /// The `presence_state` payload.
    pub fn state(&self) -> Value {
        let mut state = Map::new();
        for entry in self.entries.values() {
            add(&mut state, entry);
        }
        Value::Object(state)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(name: &str) -> Map<String, Value> {
        Map::from_iter([("name".to_owned(), json!(name))])
    }

    #[test]
    fn tracks_retracks_and_untracks() {
        let mut presence = Presence::default();
        presence.track(1, "u", meta("a"), 10);
        presence.track(2, "u", meta("b"), 11);
        assert_eq!(presence.state()["u"]["metas"].as_array().map(Vec::len), Some(2));
        let diff = presence.track(1, "u", meta("c"), 12).into_payload();
        assert_eq!(diff["leaves"]["u"]["metas"][0]["phx_ref"], "10");
        assert_eq!(diff["joins"]["u"]["metas"][0], json!({ "name": "c", "phx_ref": "12", "phx_ref_prev": "10" }));
        assert!(!presence.untrack(2).is_empty());
        assert!(presence.untrack(2).is_empty());
    }
}
