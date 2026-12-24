//! Request log shown in the panel.
//!
//! Requests go through a bounded queue and are written in batches. When the
//! database cannot keep up, entries are dropped: logging never slows requests.

use std::{
    net::IpAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

use axum::{
    extract::{Request, State},
    middleware::Next,
    response::Response,
};
use deadpool_postgres::Pool;
use tokio::sync::mpsc;

use crate::ratelimit::client_ip;

const QUEUE: usize = 4096;
const BATCH: usize = 500;
const RETENTION: &str = "7 days";

struct Entry {
    at: SystemTime,
    service: &'static str,
    method: String,
    path: String,
    status: i16,
    duration_ms: i32,
    ip: IpAddr,
    request_id: Option<String>,
}

#[derive(Clone)]
pub struct Recorder(Arc<Inner>);

struct Inner {
    pool: Option<Pool>,
    trust_proxy_headers: bool,
    sender: mpsc::Sender<Entry>,
    /// Taken by `spawn`.
    receiver: Mutex<Option<mpsc::Receiver<Entry>>>,
    dropped: AtomicU64,
}

impl Recorder {
    /// Without an administrative pool nothing is recorded.
    pub fn new(pool: Option<Pool>, trust_proxy_headers: bool) -> Self {
        let (sender, receiver) = mpsc::channel(QUEUE);
        let receiver = Mutex::new(Some(receiver));
        Self(Arc::new(Inner { pool, trust_proxy_headers, sender, receiver, dropped: AtomicU64::new(0) }))
    }

    /// Start the background writer. Later calls do nothing.
    pub fn spawn(&self) {
        let receiver = self.0.receiver.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
        if let (Some(pool), Some(receiver)) = (self.0.pool.clone(), receiver) {
            tokio::spawn(write_loop(pool.clone(), receiver));
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(Duration::from_secs(3600));
                loop {
                    tick.tick().await;
                    let sql = format!("delete from olimpo.request_logs where at < now() - interval '{RETENTION}'");
                    if let Ok(client) = pool.get().await
                        && let Err(err) = client.batch_execute(&sql).await
                    {
                        tracing::warn!(%err, "could not prune request logs");
                    }
                }
            });
        }
    }
}

fn service_of(path: &str) -> Option<&'static str> {
    Some(match path.split('/').nth(1)? {
        "rest" => "rest",
        "graphql" => "graphql",
        "auth" => "auth",
        "storage" => "storage",
        "realtime" => "realtime",
        "functions" => "functions",
        "pg" | "admin" => "admin",
        // Panel traffic and health probes would drown everything else.
        _ => return None,
    })
}

pub async fn middleware(State(recorder): State<Recorder>, req: Request, next: Next) -> Response {
    let Some(service) = service_of(req.uri().path()).filter(|_| recorder.0.pool.is_some()) else {
        return next.run(req).await;
    };
    let started = Instant::now();
    let mut path = req.uri().path().to_owned();
    if let Some((cut, _)) = path.char_indices().nth(500) {
        path.truncate(cut);
    }
    let mut entry = Entry {
        at: SystemTime::now(),
        service,
        method: req.method().to_string(),
        path,
        status: 0,
        duration_ms: 0,
        ip: client_ip(&req, recorder.0.trust_proxy_headers),
        request_id: req
            .headers()
            .get("x-request-id")
            .and_then(|v| v.to_str().ok())
            .map(|v| v.chars().take(100).collect()),
    };
    let response = next.run(req).await;
    entry.status = response.status().as_u16().try_into().unwrap_or_default();
    entry.duration_ms = started.elapsed().as_millis().try_into().unwrap_or(i32::MAX);
    if recorder.0.sender.try_send(entry).is_err()
        && recorder.0.dropped.fetch_add(1, Ordering::Relaxed).is_power_of_two()
    {
        tracing::warn!("request log queue is full, dropping entries");
    }
    response
}

async fn write_loop(pool: Pool, mut receiver: mpsc::Receiver<Entry>) {
    let mut batch = Vec::with_capacity(BATCH);
    while receiver.recv_many(&mut batch, BATCH).await > 0 {
        if let Err(err) = write(&pool, &batch).await {
            tracing::warn!(%err, entries = batch.len(), "could not write request logs");
        }
        batch.clear();
        // Let entries accumulate instead of writing one row at a time.
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

async fn write(pool: &Pool, batch: &[Entry]) -> Result<(), crate::error::ApiError> {
    let client = pool.get().await?;
    let column = |f: fn(&Entry) -> String| batch.iter().map(f).collect::<Vec<_>>();
    client
        .execute(
            "insert into olimpo.request_logs (at, service, method, path, status, duration_ms, ip, request_id) \
             select * from unnest($1::timestamptz[], $2::text[], $3::text[], $4::text[], $5::int2[], $6::int4[], \
                                  $7::inet[], $8::text[])",
            &[
                &batch.iter().map(|e| e.at).collect::<Vec<_>>(),
                &column(|e| e.service.to_owned()),
                &column(|e| e.method.clone()),
                &column(|e| e.path.clone()),
                &batch.iter().map(|e| e.status).collect::<Vec<_>>(),
                &batch.iter().map(|e| e.duration_ms).collect::<Vec<_>>(),
                &batch.iter().map(|e| e.ip).collect::<Vec<_>>(),
                &batch.iter().map(|e| e.request_id.clone()).collect::<Vec<_>>(),
            ],
        )
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_each_service_by_its_path() {
        assert_eq!(service_of("/graphql/v1"), Some("graphql"));
        assert_eq!(service_of("/rest/v1/todos"), Some("rest"));
        assert_eq!(service_of("/health"), None);
    }
}
