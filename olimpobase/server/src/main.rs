use std::{net::SocketAddr, process::ExitCode};

use olimpobase::{AppState, auth, automation, config::Config, functions, migrate, realtime, router, storage};
use tracing_subscriber::{EnvFilter, fmt};

const USAGE: &str = "\
usage:
  olimpobase [serve]       start the server
  olimpobase migrate       apply pending database migrations (reads OB_ADMIN_DATABASE_URL)
  olimpobase healthcheck   exit 0 when the local server is ready
  olimpobase token --role <anon|authenticated|service_role> [--sub <id>] [--days <n>]
                           mint a signed JWT (reads OB_JWT_SECRET)";

#[tokio::main]
async fn main() -> ExitCode {
    // A missing .env file is fine: production reads the real environment. A
    // malformed one is not, because its variables would be silently ignored.
    if let Err(err) = dotenvy::dotenv()
        && !err.not_found()
    {
        eprintln!("could not parse .env file: {err}");
        return ExitCode::FAILURE;
    }
    fmt()
        .with_env_filter(
            EnvFilter::try_from_env("OB_LOG").unwrap_or_else(|_| EnvFilter::new("info,tokio_postgres=warn")),
        )
        .init();

    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        None | Some("serve") => serve().await,
        Some("migrate") => run_migrations().await,
        Some("healthcheck") => healthcheck().await,
        Some("token") => token(&args[1..]),
        _ => {
            eprintln!("{USAGE}");
            ExitCode::from(2)
        }
    }
}

async fn serve() -> ExitCode {
    let config = match Config::from_env() {
        Ok(c) => c,
        Err(err) => {
            tracing::error!(%err, "invalid configuration");
            return ExitCode::FAILURE;
        }
    };
    let addr = config.bind_addr;
    let state = match AppState::connect(config).await {
        Ok(s) => s,
        Err(err) => {
            tracing::error!(%err, "startup failed");
            return ExitCode::FAILURE;
        }
    };
    state.limiter.spawn_cleanup();
    realtime::spawn(&state);
    state.logs.spawn();
    functions::spawn(&state);
    storage::spawn(&state);
    automation::spawn(&state);
    let listener = match tokio::net::TcpListener::bind(addr).await {
        Ok(l) => l,
        Err(err) => {
            tracing::error!(%err, %addr, "could not bind");
            return ExitCode::FAILURE;
        }
    };
    tracing::info!(%addr, "olimpobase listening");
    let app = router(state).into_make_service_with_connect_info::<SocketAddr>();
    if let Err(err) = axum::serve(listener, app).with_graceful_shutdown(shutdown()).await {
        tracing::error!(%err, "server error");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

async fn run_migrations() -> ExitCode {
    let Ok(url) = std::env::var("OB_ADMIN_DATABASE_URL") else {
        eprintln!("OB_ADMIN_DATABASE_URL must be set to a superuser connection string");
        return ExitCode::FAILURE;
    };
    match migrate::run(&url).await {
        Ok(applied) if applied.is_empty() => println!("database is up to date"),
        Ok(applied) => applied.iter().for_each(|name| println!("applied {name}")),
        Err(err) => {
            tracing::error!(%err, detail = ?std::error::Error::source(&err), "migration failed");
            return ExitCode::FAILURE;
        }
    }
    ExitCode::SUCCESS
}

/// Minimal HTTP probe so containers and systemd need no extra tools.
async fn healthcheck() -> ExitCode {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let port = std::env::var("OB_BIND_ADDR").ok().and_then(|a| a.parse::<SocketAddr>().ok()).map_or(8080, |a| a.port());
    let probe = async {
        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port)).await?;
        stream.write_all(b"GET /ready HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").await?;
        let mut reply = String::new();
        stream.read_to_string(&mut reply).await?;
        std::io::Result::Ok(reply.starts_with("HTTP/1.1 200"))
    };
    match tokio::time::timeout(std::time::Duration::from_secs(5), probe).await {
        Ok(Ok(true)) => ExitCode::SUCCESS,
        _ => ExitCode::FAILURE,
    }
}

async fn shutdown() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        if let Ok(mut s) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            s.recv().await;
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! { () = ctrl_c => {}, () = term => {} }
    tracing::info!("shutting down");
}

fn token(args: &[String]) -> ExitCode {
    let mut role = None;
    let mut sub = None;
    let mut days: u64 = 365;
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let value = it.next();
        match (flag.as_str(), value) {
            ("--role", Some(v)) => role = Some(v.clone()),
            ("--sub", Some(v)) => sub = Some(v.clone()),
            ("--days", Some(v)) => match v.parse() {
                Ok(d) => days = d,
                Err(_) => return usage_error(),
            },
            _ => return usage_error(),
        }
    }
    let Some(role) = role else { return usage_error() };
    let secret = match std::env::var("OB_JWT_SECRET") {
        Ok(s) if s.len() >= olimpobase::config::MIN_JWT_SECRET_LEN => s,
        _ => {
            eprintln!("OB_JWT_SECRET must be set and at least {} bytes", olimpobase::config::MIN_JWT_SECRET_LEN);
            return ExitCode::FAILURE;
        }
    };
    match auth::mint_token(&secret, &role, sub.as_deref(), days * 86_400) {
        Ok(t) => {
            println!("{t}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

fn usage_error() -> ExitCode {
    eprintln!("{USAGE}");
    ExitCode::from(2)
}
