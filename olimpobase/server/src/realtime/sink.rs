//! The sending half of a connection, shared by everything that pushes to it.

use axum::extract::ws::Message;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::protocol::{self, Vsn};

#[derive(Clone, Debug)]
pub struct Sink {
    queue: mpsc::Sender<Message>,
    kill: CancellationToken,
    pub vsn: Vsn,
}

impl Sink {
    pub fn new(queue: mpsc::Sender<Message>, kill: CancellationToken, vsn: Vsn) -> Self {
        Self { queue, kill, vsn }
    }

    /// Never blocks: a consumer that cannot keep up is disconnected rather
    /// than allowed to hold memory or delay everyone else.
    pub fn send(&self, message: Message) {
        if self.queue.try_send(message).is_err() {
            self.kill.cancel();
        }
    }

    pub fn push(&self, join_ref: Option<&str>, topic: &str, event: &str, payload: &Value) {
        self.send(protocol::encode(self.vsn, join_ref, None, topic, event, payload));
    }

    pub fn reply(&self, join_ref: Option<&str>, reference: Option<&str>, topic: &str, status: &str, response: &Value) {
        let payload = json!({ "status": status, "response": response });
        self.send(protocol::encode(self.vsn, join_ref, reference, topic, "phx_reply", &payload));
    }
}
