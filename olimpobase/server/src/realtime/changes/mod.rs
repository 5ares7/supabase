//! `postgres_changes`: one temporary logical replication slot for the whole
//! server, polled only while somebody is subscribed, so that no WAL is
//! retained when nobody listens.

mod deliver;
mod pgoutput;
mod record;
mod spec;

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use chrono::{DateTime, SecondsFormat};
use serde_json::json;
use tokio::sync::{Notify, watch};
use uuid::Uuid;

pub use self::spec::{Binding, Spec};
use self::{
    deliver::{Change, Table},
    pgoutput::Message,
    spec::Kind,
};
use super::{registry::TopicKey, sink::Sink};
use crate::{AppState, auth::AuthContext};

/// Changes read per poll; a full batch is followed by another immediately.
const BATCH: i32 = 500;
const MAX_BACKOFF: Duration = Duration::from_secs(30);
/// Microseconds from the Unix epoch to the Postgres epoch.
const PG_EPOCH_MICROS: i64 = 946_684_800_000_000;

#[derive(Clone)]
pub struct Subscriber {
    pub sink: Sink,
    pub topic: String,
    pub join_ref: Option<String>,
    pub auth: AuthContext,
    pub bindings: Arc<[Binding]>,
}

impl Subscriber {
    fn announce(&self, status: &str, message: &str) {
        let channel = self.topic.strip_prefix("realtime:").unwrap_or(&self.topic);
        let payload =
            json!({ "status": status, "extension": "postgres_changes", "message": message, "channel": channel });
        self.sink.push(self.join_ref.as_deref(), &self.topic, "system", &payload);
    }
}

#[derive(Default)]
pub struct Feed {
    subscribers: Mutex<HashMap<u64, Subscriber>>,
    arrived: Notify,
    /// Whether the slot exists, so that changes from now on are captured.
    ready: watch::Sender<bool>,
    started: AtomicBool,
}

#[derive(Debug, thiserror::Error)]
enum FeedError {
    #[error(transparent)]
    Database(#[from] tokio_postgres::Error),
    #[error(transparent)]
    Api(#[from] crate::error::ApiError),
    #[error(transparent)]
    Decode(#[from] pgoutput::DecodeError),
}

impl Feed {
    fn subscribers(&self) -> MutexGuard<'_, HashMap<u64, Subscriber>> {
        self.subscribers.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Register a subscriber and return a signal that turns true once
    /// changes are being captured.
    pub fn subscribe(&self, state: &AppState, id: u64, subscriber: Subscriber) -> watch::Receiver<bool> {
        let ready = {
            let mut subscribers = self.subscribers();
            subscribers.insert(id, subscriber);
            self.ready.subscribe()
        };
        self.arrived.notify_one();
        if !self.started.swap(true, Ordering::SeqCst) {
            tokio::spawn(run(state.clone()));
        }
        ready
    }

    pub fn set_auth(&self, id: u64, auth: AuthContext) {
        if let Some(subscriber) = self.subscribers().get_mut(&id) {
            subscriber.auth = auth;
        }
    }

    pub fn unsubscribe(&self, id: u64) {
        self.subscribers().remove(&id);
    }

    /// Send a `system` message to every subscribed channel.
    fn announce(&self, status: &str, message: &str) {
        for subscriber in self.subscribers().values() {
            subscriber.announce(status, message);
        }
    }

    /// Mark the slot as going away, unless somebody still needs it.
    fn retire(&self) -> bool {
        let subscribers = self.subscribers();
        let idle = subscribers.is_empty();
        if idle {
            self.ready.send_replace(false);
        }
        idle
    }
}

async fn run(state: AppState) {
    let feed = &state.realtime.changes;
    let mut backoff = Duration::from_millis(500);
    // Set after a failure: subscribers were told and must hear of recovery.
    let mut interrupted = false;
    loop {
        if feed.subscribers().is_empty() {
            feed.arrived.notified().await;
            continue;
        }
        match stream(&state, &mut interrupted).await {
            Ok(()) => backoff = Duration::from_millis(500),
            Err(err) => {
                tracing::error!(error = %err, "change stream failed; retrying");
                // Only a stream that was delivering can lose changes.
                if feed.ready.send_replace(false) {
                    feed.announce("error", "Change stream interrupted; changes may have been missed");
                    interrupted = true;
                }
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(MAX_BACKOFF);
            }
        }
    }
}

/// Own a slot on a dedicated connection until the last subscriber leaves. The
/// slot is temporary: losing the connection drops it.
async fn stream(state: &AppState, interrupted: &mut bool) -> Result<(), FeedError> {
    let feed = &state.realtime.changes;
    let (client, connection) = tokio_postgres::connect(&state.config.database_url, tokio_postgres::NoTls).await?;
    tokio::spawn(async move {
        if let Err(err) = connection.await {
            tracing::warn!(error = %err, "change stream connection closed");
        }
    });
    client.batch_execute("set role supabase_realtime_admin").await?;
    let slot = format!("olimpo_rt_{}", Uuid::new_v4().simple());
    client.execute("select realtime.create_slot($1)", &[&slot]).await?;
    feed.ready.send_replace(true);
    if std::mem::take(interrupted) {
        feed.announce("ok", "Subscribed to PostgreSQL");
    }

    let mut tables: HashMap<u32, Table> = HashMap::new();
    let mut committed_at = String::new();
    while !feed.retire() {
        let rows = client.query("select data from realtime.read_changes($1, $2)", &[&slot, &BATCH]).await?;
        for row in &rows {
            match pgoutput::decode(row.get(0))? {
                Message::Begin { committed_at: micros } => {
                    committed_at = DateTime::from_timestamp_micros(micros.saturating_add(PG_EPOCH_MICROS))
                        .ok_or(pgoutput::DecodeError::TIMESTAMP)?
                        .to_rfc3339_opts(SecondsFormat::Micros, true);
                }
                Message::Relation(relation) => {
                    tables.insert(relation.id, Table::load(state, relation).await?);
                }
                message => publish(state, &tables, &committed_at, message).await,
            }
        }
        // The limit is only checked between transactions, so a batch can
        // exceed it.
        if rows.len() < usize::try_from(BATCH).unwrap_or(usize::MAX) {
            tokio::time::sleep(state.config.realtime.poll_interval).await;
        }
    }
    client.execute("select realtime.drop_slot($1)", &[&slot]).await?;
    Ok(())
}

async fn publish(state: &AppState, tables: &HashMap<u32, Table>, committed_at: &str, message: Message) {
    let (relation, kind, new, old) = match message {
        Message::Insert { relation, new } => (relation, Kind::Insert, Some(new), None),
        Message::Update { relation, old, new } => (relation, Kind::Update, Some(new), old),
        Message::Delete { relation, old } => (relation, Kind::Delete, None, Some(old)),
        _ => return,
    };
    let Some(table) = tables.get(&relation) else {
        tracing::warn!(relation, "change for an undescribed relation");
        return;
    };
    // A snapshot, so that slow permission checks do not block joins.
    let subscribers: Vec<Subscriber> = state.realtime.changes.subscribers().values().cloned().collect();
    Change { table, kind, committed_at, new, old }.deliver(state, &subscribers).await;
}

/// Send the `system` message that tells the client changes will now arrive.
pub async fn report_ready(
    mut ready: watch::Receiver<bool>,
    limit: Duration,
    sink: Sink,
    join_ref: Option<String>,
    topic: TopicKey,
) {
    let ok = tokio::time::timeout(limit, ready.wait_for(|r| *r)).await.is_ok_and(|r| r.is_ok());
    let (status, message) =
        if ok { ("ok", "Subscribed to PostgreSQL") } else { ("error", "Unable to subscribe to PostgreSQL changes") };
    let payload =
        json!({ "status": status, "extension": "postgres_changes", "message": message, "channel": topic.name });
    sink.push(join_ref.as_deref(), &topic.wire(), "system", &payload);
}
