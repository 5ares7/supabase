//! Sends the requests queued by `net.http_get`, `http_post` and `http_delete`
//! and stores what came back in `net._http_response`.
//!
//! A request is taken from the queue by one server and sent at most once.

mod address;
mod http;

use std::{sync::Arc, time::Duration};

use axum::http::{Method, header};
use deadpool_postgres::Pool;
use serde_json::{Map, Value};
use tokio::{sync::Semaphore, task::JoinHandle, time::MissedTickBehavior};
use tokio_postgres::Row;
use url::Url;

use self::http::{Client, HttpError, Incoming, Outgoing};
use crate::{error::ApiError, listen};

const PARALLEL_REQUESTS: usize = 16;
const RETENTION: &str = "6 hours";
/// Fallback for notifications lost while reconnecting.
const POLL: Duration = Duration::from_secs(5);

pub struct Worker {
    pool: Pool,
    client: Client,
    permits: Arc<Semaphore>,
}

struct Queued {
    id: i64,
    method: String,
    url: String,
    params: Value,
    headers: Value,
    body: Option<Vec<u8>>,
    timeout: Duration,
}

impl From<&Row> for Queued {
    fn from(row: &Row) -> Self {
        let timeout: i32 = row.get(6);
        Self {
            id: row.get(0),
            method: row.get(1),
            url: row.get(2),
            params: row.get(3),
            headers: row.get(4),
            body: row.get(5),
            timeout: Duration::from_millis(u64::from(timeout.unsigned_abs())),
        }
    }
}

impl Worker {
    pub fn new(admin_url: &str) -> Result<Self, ApiError> {
        let client = Client::new().map_err(|err| {
            tracing::error!(%err, "could not set up the HTTP client");
            ApiError::Internal
        })?;
        Ok(Self {
            pool: crate::build_pool(admin_url, 4)?,
            client,
            permits: Arc::new(Semaphore::new(PARALLEL_REQUESTS)),
        })
    }

    pub async fn run(self, admin_url: String) {
        let mut wake = listen::listen(admin_url, &["olimpo_net"]);
        let mut poll = tokio::time::interval(POLL);
        poll.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut prune = tokio::time::interval(Duration::from_secs(600));
        loop {
            tokio::select! {
                Some(_) = wake.recv() => {}
                _ = poll.tick() => {}
                _ = prune.tick() => {
                    if let Err(err) = self.prune().await {
                        tracing::warn!(%err, "could not prune HTTP responses");
                    }
                }
            }
            if let Err(err) = self.drain().await {
                tracing::warn!(%err, "could not read the request queue");
            }
        }
    }

    /// Start every queued request, waiting for a free slot when all are busy.
    /// The handles finish when their response is stored.
    pub async fn drain(&self) -> Result<Vec<JoinHandle<()>>, ApiError> {
        let mut started = Vec::new();
        loop {
            // The semaphore is never closed.
            let Ok(permit) = Arc::clone(&self.permits).acquire_owned().await else { return Ok(started) };
            let row = self
                .pool
                .get()
                .await?
                .query_opt(
                    "delete from net.http_request_queue where id = (select id from net.http_request_queue \
                     order by id for update skip locked limit 1) \
                     returning id, method, url, params, headers, body, timeout_milliseconds",
                    &[],
                )
                .await?;
            let Some(row) = row else { return Ok(started) };
            let request = Queued::from(&row);
            let (client, pool) = (self.client.clone(), self.pool.clone());
            started.push(tokio::spawn(async move {
                let id = request.id;
                let outcome = perform(&client, request).await;
                if let Err(err) = store(&pool, id, outcome).await {
                    tracing::warn!(id, %err, "could not store an HTTP response");
                }
                drop(permit);
            }));
        }
    }

    pub async fn prune(&self) -> Result<(), ApiError> {
        let sql = format!("delete from net._http_response where created < now() - interval '{RETENTION}'");
        self.pool.get().await?.batch_execute(&sql).await?;
        Ok(())
    }
}

/// Why there is no response.
struct Failure {
    timed_out: bool,
    message: String,
}

async fn perform(client: &Client, request: Queued) -> Result<Incoming, Failure> {
    let timeout = request.timeout;
    let failed = |err: HttpError| Failure { timed_out: false, message: err.to_string() };
    let outgoing = outgoing(request).map_err(failed)?;
    match tokio::time::timeout(timeout, client.send(outgoing)).await {
        Ok(result) => result.map_err(failed),
        Err(_) => Err(Failure { timed_out: true, message: format!("timeout of {} ms reached", timeout.as_millis()) }),
    }
}

fn outgoing(request: Queued) -> Result<Outgoing, HttpError> {
    let mut url = Url::parse(&request.url)?;
    if let Value::Object(params) = &request.params
        && !params.is_empty()
    {
        url.query_pairs_mut().extend_pairs(texts(params));
    }
    let empty = Map::new();
    let headers = request.headers.as_object().unwrap_or(&empty);
    let owned: Vec<(&String, String)> = texts(headers).collect();
    let mut headers = http::header_map(owned.iter().map(|(name, value)| (name.as_str(), value.as_str())))?;
    let method = Method::from_bytes(request.method.as_bytes()).map_err(|_| HttpError::Scheme)?;
    let body = request.body.unwrap_or_default();
    if method == Method::POST && !headers.contains_key(header::CONTENT_TYPE) {
        headers.insert(header::CONTENT_TYPE, axum::http::HeaderValue::from_static("application/json"));
    }
    Ok(Outgoing { method, url, headers, body })
}

/// JSON strings are used as they are, other values as their JSON text.
fn texts(object: &Map<String, Value>) -> impl Iterator<Item = (&String, String)> {
    object.iter().map(|(key, value)| (key, value.as_str().map_or_else(|| value.to_string(), str::to_owned)))
}

async fn store(pool: &Pool, id: i64, outcome: Result<Incoming, Failure>) -> Result<(), ApiError> {
    let (status, content_type, headers, content, timed_out, error) = match outcome {
        Ok(response) => {
            let mut headers = Map::new();
            for name in response.headers.keys() {
                let values: Vec<_> =
                    response.headers.get_all(name).iter().map(|v| String::from_utf8_lossy(v.as_bytes())).collect();
                headers.insert(name.as_str().to_owned(), Value::String(values.join(", ")));
            }
            let content_type =
                response.headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).map(str::to_owned);
            // `content` is text, which cannot hold invalid UTF-8 or NUL.
            let content = String::from_utf8_lossy(&response.body).replace('\0', "\u{fffd}");
            (
                Some(i32::from(response.status.as_u16())),
                content_type,
                Some(Value::Object(headers)),
                Some(content),
                false,
                None,
            )
        }
        Err(failure) => (None, None, None, None, failure.timed_out, Some(failure.message)),
    };
    pool.get()
        .await?
        .execute(
            "insert into net._http_response (id, status_code, content_type, headers, content, timed_out, error_msg) \
             values ($1, $2, $3, $4, $5, $6, $7) on conflict (id) do nothing",
            &[&id, &status, &content_type, &headers, &content, &timed_out, &error],
        )
        .await?;
    Ok(())
}
