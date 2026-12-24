//! Server-side functions at `/functions/v1/{slug}`.
//!
//! Each function runs in its own Deno process, started on the first request
//! and stopped when idle. The process has no access to files, other programs
//! or the server's environment, and listens on a private Unix socket.

mod admin;
mod secrets;
mod worker;

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use axum::{
    Json, Router,
    body::Body,
    extract::{DefaultBodyLimit, Path, Request, State},
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode, Uri, header},
    response::{IntoResponse, Response},
    routing::any,
};
use serde_json::json;
use tower_http::limit::RequestBodyLimitLayer;

pub use admin::router as admin_router;
use worker::{Slot, Spec, StartError};

use crate::{AppState, error::ApiError};

const LOG_RETENTION: &str = "7 days";

#[derive(Clone, Debug)]
pub struct FunctionsConfig {
    /// Deno executable. `None` turns functions off.
    pub deno: Option<PathBuf>,
    /// Working directory: sources, sockets and downloaded modules.
    pub root: PathBuf,
    pub request_timeout: Duration,
    /// A process without requests for this long is stopped.
    pub idle_timeout: Duration,
    pub memory_mb: u32,
    pub body_limit_bytes: usize,
}

/// One slot per function. Slots outlive their processes.
#[derive(Default)]
pub struct Runtime {
    slots: Mutex<HashMap<String, Arc<Slot>>>,
}

impl Runtime {
    fn slot(&self, slug: &str) -> Arc<Slot> {
        let mut slots = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(slots.entry(slug.to_owned()).or_default())
    }

    fn all(&self) -> Vec<Arc<Slot>> {
        self.slots.lock().unwrap_or_else(PoisonError::into_inner).values().cloned().collect()
    }

    /// Stop every process so the next request starts with fresh settings.
    pub async fn restart_all(&self) {
        for slot in self.all() {
            slot.stop().await;
        }
    }

    async fn remove(&self, slug: &str) {
        let slot = self.slots.lock().unwrap_or_else(PoisonError::into_inner).remove(slug);
        if let Some(slot) = slot {
            slot.stop().await;
        }
    }
}

pub fn router(state: &AppState) -> Router<AppState> {
    if state.admin_pool.is_none() {
        return Router::new();
    }
    Router::new()
        .route("/functions/v1/{slug}", any(invoke))
        .route("/functions/v1/{slug}/{*rest}", any(invoke))
        .layer(DefaultBodyLimit::disable())
        .layer(RequestBodyLimitLayer::new(state.config.functions.body_limit_bytes))
}

/// Background work: stop idle processes and prune old log lines.
pub fn spawn(state: &AppState) {
    let Some(pool) = state.admin_pool.clone() else { return };
    let state = state.clone();
    tokio::spawn(async move {
        let idle = state.config.functions.idle_timeout;
        let mut tick = tokio::time::interval((idle / 4).max(Duration::from_secs(1)));
        loop {
            tick.tick().await;
            for slot in state.functions.all() {
                slot.stop_if_idle(idle).await;
            }
        }
    });
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(3600));
        let sql = format!("delete from olimpo.function_logs where at < now() - interval '{LOG_RETENTION}'");
        loop {
            tick.tick().await;
            match pool.get().await {
                Ok(client) => {
                    if let Err(err) = client.batch_execute(&sql).await {
                        tracing::warn!(?err, "could not prune function logs");
                    }
                }
                Err(err) => tracing::warn!(?err, "could not prune function logs"),
            }
        }
    });
}

/// Error format of the upstream runtime.
fn failure(status: StatusCode, code: &str, message: &str) -> Response {
    (status, Json(json!({ "code": code, "message": message }))).into_response()
}

async fn invoke(
    State(state): State<AppState>,
    Path(params): Path<HashMap<String, String>>,
    req: Request,
) -> Result<Response, ApiError> {
    let slug = params.get("slug").ok_or(ApiError::Internal)?;
    let pool = state.admin_pool.as_ref().ok_or(ApiError::Unavailable)?;
    let found = pool
        .get()
        .await?
        .query_opt("select version, verify_jwt, source from olimpo.functions where slug = $1", &[slug])
        .await?;
    let Some(row) = found else {
        return Ok(failure(StatusCode::NOT_FOUND, "NOT_FOUND", "Requested function was not found"));
    };
    // Browsers never send credentials in a preflight request.
    if row.get::<_, bool>("verify_jwt") && req.method() != axum::http::Method::OPTIONS {
        state.verifier.authenticate(req.headers())?;
    }
    let spec = Spec { slug: slug.clone(), version: row.get("version"), source: row.get("source") };
    let slot = state.functions.slot(slug);
    let worker = match slot.worker(&state, spec).await {
        Ok(worker) => worker,
        Err(StartError::Unsupported) => {
            return Ok(failure(StatusCode::NOT_IMPLEMENTED, "UNSUPPORTED", "Functions are not enabled on this server"));
        }
        Err(StartError::Boot) => {
            return Ok(failure(
                StatusCode::SERVICE_UNAVAILABLE,
                "BOOT_ERROR",
                "Worker failed to boot (please check logs)",
            ));
        }
        Err(StartError::Api(err)) => return Err(err),
    };
    let request = forwarded(req)?;
    match tokio::time::timeout(state.config.functions.request_timeout, worker.send(request)).await {
        Ok(Ok(mut response)) => {
            strip_hop_by_hop(response.headers_mut());
            // The panel lives on this origin: a page served by a function, or a
            // value it reflects, must not be able to act with its session.
            response
                .headers_mut()
                .entry(header::CONTENT_SECURITY_POLICY)
                .or_insert(HeaderValue::from_static("sandbox allow-scripts allow-forms allow-popups allow-downloads"));
            Ok(response.map(Body::new).into_response())
        }
        Ok(Err(err)) => {
            tracing::warn!(slug, %err, "function connection failed");
            Ok(failure(StatusCode::BAD_GATEWAY, "WORKER_ERROR", "Function exited due to an error (please check logs)"))
        }
        Err(_) => {
            // It may be stuck in a loop: only a new process recovers from that.
            worker.kill();
            Ok(failure(StatusCode::GATEWAY_TIMEOUT, "WORKER_TIMEOUT", "Function took too long to answer"))
        }
    }
}

/// The function sees `/{slug}/...`, as upstream.
fn forwarded(req: Request) -> Result<Request, ApiError> {
    let path = req.uri().path_and_query().map_or("/", |p| p.as_str());
    let path = path.strip_prefix("/functions/v1").unwrap_or(path);
    let uri = path.parse::<Uri>().map_err(|_| ApiError::BadRequest("invalid path".into()))?;
    let (mut parts, body) = req.into_parts();
    parts.uri = uri;
    parts.version = axum::http::Version::HTTP_11;
    // HTTP/2 requests carry the host in the URI instead.
    parts.headers.entry(header::HOST).or_insert(HeaderValue::from_static("localhost"));
    strip_hop_by_hop(&mut parts.headers);
    Ok(Request::from_parts(parts, body))
}

/// Hop-by-hop headers (RFC 9110, 7.6.1) describe one connection only.
fn strip_hop_by_hop(headers: &mut HeaderMap) {
    const NAMES: [HeaderName; 7] = [
        header::CONNECTION,
        header::PROXY_AUTHENTICATE,
        header::PROXY_AUTHORIZATION,
        header::TE,
        header::TRAILER,
        header::TRANSFER_ENCODING,
        header::UPGRADE,
    ];
    for name in &NAMES {
        headers.remove(name);
    }
}
