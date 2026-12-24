//! `LISTEN` on a dedicated connection that reconnects on its own.

use std::{future::poll_fn, time::Duration};

use tokio::sync::mpsc;
use tokio_postgres::{AsyncMessage, NoTls};

/// What a listener reports to its consumer.
#[derive(Debug)]
pub enum Event {
    /// (Re)subscribed. Notifications may have been missed before this.
    Listening,
    Notification {
        payload: String,
    },
}

const MAX_BACKOFF: Duration = Duration::from_secs(30);

/// Listen on `channels` until the receiver is dropped.
pub fn listen(url: String, channels: &'static [&'static str]) -> mpsc::UnboundedReceiver<Event> {
    let (events, receiver) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut backoff = Duration::from_millis(100);
        while !events.is_closed() {
            match session(&url, channels, &events).await {
                Ok(()) => backoff = Duration::from_millis(100),
                Err(err) => {
                    tracing::warn!(error = %err, "notification listener failed; reconnecting");
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                }
            }
            tokio::select! {
                () = events.closed() => {}
                () = tokio::time::sleep(backoff) => {}
            }
        }
    });
    receiver
}

/// One connection lifetime. `Ok` means it was established and later closed.
async fn session(
    url: &str,
    channels: &[&str],
    events: &mpsc::UnboundedSender<Event>,
) -> Result<(), tokio_postgres::Error> {
    let (client, mut connection) = tokio_postgres::connect(url, NoTls).await?;
    let forward = events.clone();
    let mut driver = tokio::spawn(async move {
        while let Some(message) = poll_fn(|cx| connection.poll_message(cx)).await {
            match message {
                Ok(AsyncMessage::Notification(n)) => {
                    if forward.send(Event::Notification { payload: n.payload().to_owned() }).is_err() {
                        break;
                    }
                }
                Ok(_) => {}
                Err(err) => {
                    tracing::warn!(error = %err, "notification connection lost");
                    break;
                }
            }
        }
    });
    let statement: String = channels.iter().map(|c| format!("listen {};", crate::sql::quote_ident(c))).collect();
    client.batch_execute(&statement).await?;
    if events.send(Event::Listening).is_ok() {
        tokio::select! {
            _ = &mut driver => {}
            () = events.closed() => {}
        }
    }
    driver.abort();
    Ok(())
}
