//! Life cycle of the Deno process behind a function.

use std::{
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use axum::{body::Body, extract::Request};
use hyper::{Response, body::Incoming, client::conn::http1};
use hyper_util::rt::TokioIo;
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, BufReader},
    net::UnixStream,
    process::{Child, Command},
    sync::Notify,
};

use super::{FunctionsConfig, secrets};
use crate::{AppState, auth::mint_token, error::ApiError};

/// The first start may download the function's dependencies.
const BOOT_TIMEOUT: Duration = Duration::from_secs(60);
/// After a failed start, answer from memory instead of trying on each request.
const BOOT_RETRY: Duration = Duration::from_secs(5);
const MAX_LOG_CHARS: usize = 4000;
/// Lines kept per process. A runaway loop must not fill the disk.
const MAX_LOG_LINES: usize = 10_000;
const KEY_TTL: Duration = Duration::from_secs(24 * 3600);

pub struct Spec {
    pub slug: String,
    pub version: i32,
    pub source: String,
}

pub enum StartError {
    /// No Deno on this server.
    Unsupported,
    Boot,
    Api(ApiError),
}

impl<E: Into<ApiError>> From<E> for StartError {
    fn from(err: E) -> Self {
        Self::Api(err.into())
    }
}

pub struct Worker {
    version: i32,
    socket: PathBuf,
    started: Instant,
    last_used: Mutex<Instant>,
    dead: AtomicBool,
    kill: Notify,
}

impl Worker {
    pub fn kill(&self) {
        self.dead.store(true, Ordering::Release);
        // `notify_one` keeps the signal if nobody is waiting yet.
        self.kill.notify_one();
    }

    fn is_alive(&self) -> bool {
        !self.dead.load(Ordering::Acquire)
    }

    fn touch(&self) {
        *self.last_used.lock().unwrap_or_else(PoisonError::into_inner) = Instant::now();
    }

    pub async fn send(
        self: &Arc<Self>,
        request: Request,
    ) -> Result<Response<Incoming>, Box<dyn std::error::Error + Send + Sync>> {
        self.touch();
        let stream = UnixStream::connect(&self.socket).await?;
        let (mut sender, connection) = http1::handshake::<_, Body>(TokioIo::new(stream)).await?;
        // Holding the worker marks it as busy until the response body ends.
        let worker = Arc::clone(self);
        tokio::spawn(async move {
            if let Err(err) = connection.await {
                tracing::debug!(%err, "function connection ended early");
            }
            worker.touch();
        });
        Ok(sender.send_request(request).await?)
    }
}

#[derive(Default)]
pub struct Slot {
    current: tokio::sync::Mutex<Option<Arc<Worker>>>,
    failed: Mutex<Option<(i32, Instant)>>,
}

impl Slot {
    /// The running process for this version, started if needed. The lock makes
    /// simultaneous first requests share one start.
    pub async fn worker(&self, state: &AppState, spec: Spec) -> Result<Arc<Worker>, StartError> {
        let mut current = self.current.lock().await;
        if let Some(worker) = current.as_ref() {
            // Keys expire, so a process does not live longer than they do.
            if worker.is_alive() && worker.version == spec.version && worker.started.elapsed() < KEY_TTL / 2 {
                return Ok(Arc::clone(worker));
            }
            // Requests in progress finish on the old process.
            retire(current.take());
        }
        let version = spec.version;
        let recent_failure = *self.failed.lock().unwrap_or_else(PoisonError::into_inner);
        if recent_failure.is_some_and(|(failed, at)| failed == version && at.elapsed() < BOOT_RETRY) {
            return Err(StartError::Boot);
        }
        let result = start(state, spec).await;
        *self.failed.lock().unwrap_or_else(PoisonError::into_inner) =
            matches!(result, Err(StartError::Boot)).then(|| (version, Instant::now()));
        let worker = result?;
        *current = Some(Arc::clone(&worker));
        Ok(worker)
    }

    pub async fn is_running(&self) -> bool {
        self.current.lock().await.as_ref().is_some_and(|w| w.is_alive())
    }

    /// Also forgets a failed start: whatever caused it may have changed.
    pub async fn stop(&self) {
        retire(self.current.lock().await.take());
        *self.failed.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    pub async fn stop_if_idle(&self, idle: Duration) {
        // A start in progress holds the lock; it is not idle.
        let Ok(mut current) = self.current.try_lock() else { return };
        let stop = current.as_ref().is_some_and(|w| {
            let unused = w.last_used.lock().unwrap_or_else(PoisonError::into_inner).elapsed();
            !w.is_alive() || (unused >= idle && in_flight(w) == 0)
        });
        if stop {
            retire(current.take());
        }
    }
}

/// Requests being served: every holder except the slot and the supervisor.
fn in_flight(worker: &Arc<Worker>) -> usize {
    Arc::strong_count(worker).saturating_sub(2)
}

/// Kill the process once its last request ends.
fn retire(worker: Option<Arc<Worker>>) {
    let Some(worker) = worker else { return };
    tokio::spawn(async move {
        // This task and the supervisor are the only holders left when idle.
        while worker.is_alive() && in_flight(&worker) > 0 {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        worker.kill();
    });
}

async fn environment(state: &AppState) -> Result<Vec<(String, String)>, StartError> {
    let config = &state.config;
    let key = |role: &str| {
        mint_token(&config.jwt_secret, role, None, KEY_TTL.as_secs()).map_err(|err| {
            tracing::error!(%err, "could not sign a function key");
            StartError::Api(ApiError::Internal)
        })
    };
    let host =
        if config.bind_addr.ip().is_unspecified() { "127.0.0.1".into() } else { config.bind_addr.ip().to_string() };
    let mut env = vec![
        ("SUPABASE_URL".to_owned(), format!("http://{host}:{}", config.bind_addr.port())),
        ("SUPABASE_ANON_KEY".to_owned(), key("anon")?),
        ("SUPABASE_SERVICE_ROLE_KEY".to_owned(), key("service_role")?),
    ];
    let client = state.admin_pool.as_ref().ok_or(ApiError::Unavailable)?.get().await?;
    for row in client.query("select name, sealed from olimpo.function_secrets", &[]).await? {
        let name: String = row.get(0);
        match secrets::open(&config.jwt_secret, &name, row.get(1)) {
            Some(value) => env.push((name, value)),
            None => tracing::error!(name, "a function secret cannot be decrypted; save it again"),
        }
    }
    Ok(env)
}

fn command(config: &FunctionsConfig, deno: &Path, dir: &Path, socket: &Path) -> Command {
    let mut command = Command::new(deno);
    let mut address = std::ffi::OsString::from("unix:");
    address.push(socket);
    let grant = |flag: &str| {
        let mut arg = std::ffi::OsString::from(flag);
        arg.push(socket);
        arg
    };
    command
        .args(["run", "--no-prompt", "--quiet", "--no-lock", "--no-config", "--allow-net", "--allow-env"])
        // The socket is the only file it can touch.
        .args([grant("--allow-read="), grant("--allow-write=")])
        .arg(format!("--v8-flags=--max-old-space-size={}", config.memory_mb))
        .arg(dir.join("index.ts"))
        .current_dir(dir)
        .env_clear()
        .env("DENO_SERVE_ADDRESS", address)
        .env("DENO_DIR", config.root.join("cache"))
        .env("HOME", config.root.join("cache"))
        .env("DENO_NO_UPDATE_CHECK", "1")
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    // Needed to download modules when the server is behind a proxy.
    for name in ["HTTPS_PROXY", "HTTP_PROXY", "NO_PROXY", "DENO_CERT"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    command
}

async fn start(state: &AppState, spec: Spec) -> Result<Arc<Worker>, StartError> {
    let config = &state.config.functions;
    let deno = config.deno.as_deref().ok_or(StartError::Unsupported)?;
    let io_error = |err: std::io::Error| {
        tracing::error!(%err, slug = spec.slug, "could not prepare a function");
        StartError::Api(ApiError::Internal)
    };
    let root = std::path::absolute(&config.root).map_err(io_error)?;
    let config = FunctionsConfig { root, ..config.clone() };
    let dir = config.root.join("code").join(&spec.slug);
    let sockets = config.root.join("run");
    for path in [&dir, &sockets, &config.root.join("cache")] {
        tokio::fs::create_dir_all(path).await.map_err(io_error)?;
    }
    tokio::fs::write(dir.join("index.ts"), &spec.source).await.map_err(io_error)?;
    // Short and unique: socket paths are limited to about a hundred bytes.
    let socket = sockets.join(format!("{:08x}.sock", rand::random::<u32>()));

    let mut child = command(&config, deno, &dir, &socket).envs(environment(state).await?).spawn().map_err(io_error)?;
    let lines = Arc::new(LogSink::new(state, &spec.slug));
    if let Some(out) = child.stdout.take() {
        tokio::spawn(copy_lines(out, "info", Arc::clone(&lines)));
    }
    if let Some(err) = child.stderr.take() {
        tokio::spawn(copy_lines(err, "error", Arc::clone(&lines)));
    }
    let deadline = Instant::now() + BOOT_TIMEOUT;
    while UnixStream::connect(&socket).await.is_err() {
        let exited = child.try_wait().map_err(io_error)?.is_some();
        if exited || Instant::now() > deadline {
            if !exited {
                lines.write("error", "The function did not start in time. Does it call Deno.serve?").await;
            }
            return Err(StartError::Boot);
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let now = Instant::now();
    let worker = Arc::new(Worker {
        version: spec.version,
        socket,
        started: now,
        last_used: Mutex::new(now),
        dead: AtomicBool::new(false),
        kill: Notify::new(),
    });
    tokio::spawn(supervise(child, Arc::clone(&worker)));
    Ok(worker)
}

async fn supervise(mut child: Child, worker: Arc<Worker>) {
    tokio::select! {
        _ = child.wait() => {}
        () = worker.kill.notified() => {
            if let Err(err) = child.kill().await {
                tracing::warn!(%err, "could not stop a function");
            }
        }
    }
    worker.dead.store(true, Ordering::Release);
    if let Err(err) = tokio::fs::remove_file(&worker.socket).await
        && err.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(%err, "could not remove a function socket");
    }
}

/// Writes the output of a process to the function's log.
struct LogSink {
    pool: Option<deadpool_postgres::Pool>,
    slug: String,
}

impl LogSink {
    fn new(state: &AppState, slug: &str) -> Self {
        Self { pool: state.admin_pool.clone(), slug: slug.to_owned() }
    }

    async fn write(&self, level: &str, message: &str) {
        let Some(pool) = &self.pool else { return };
        // NUL is the one character Postgres text cannot hold.
        let message: String = message.chars().filter(|c| *c != '\0').take(MAX_LOG_CHARS).collect();
        // The function may have been deleted while it was finishing.
        let sql = "insert into olimpo.function_logs (slug, level, message) \
                   select slug, $2, $3 from olimpo.functions where slug = $1";
        let result = match pool.get().await {
            Ok(client) => {
                client.execute(sql, &[&self.slug, &level, &message]).await.map(drop).map_err(|e| e.to_string())
            }
            Err(err) => Err(err.to_string()),
        };
        if let Err(err) = result {
            tracing::warn!(err, slug = self.slug, "could not store function output");
        }
    }
}

/// Reading never stops, even past the limit: a full pipe would block the
/// function.
async fn copy_lines(stream: impl AsyncRead + Unpin, level: &'static str, sink: Arc<LogSink>) {
    let mut reader = BufReader::new(stream);
    let mut stored = 0;
    let mut line = Vec::new();
    loop {
        line.clear();
        // Bounded so a line without end cannot exhaust memory.
        let mut limited = tokio::io::AsyncReadExt::take(&mut reader, 64 * 1024);
        match limited.read_until(b'\n', &mut line).await {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        let text = String::from_utf8_lossy(&line);
        let text = text.trim_end();
        if text.is_empty() || stored > MAX_LOG_LINES {
            continue;
        }
        stored += 1;
        let text = if stored > MAX_LOG_LINES { "Too much output: the rest is not stored" } else { text };
        sink.write(level, text).await;
    }
}
