use std::{net::SocketAddr, process::ExitCode};

use rustbase::{AppState, auth, config::Config, router};
use tracing_subscriber::{EnvFilter, fmt};

const USAGE: &str = "\
usage:
  rustbase [serve]                                   start the API server
  rustbase token --role <anon|authenticated|service_role> [--sub <id>] [--days <n>]
                                                     mint a signed JWT (reads RB_JWT_SECRET)";

#[tokio::main]
async fn main() -> ExitCode {
    // A missing .env file is fine: production reads the real environment.
    let _ = dotenvy::dotenv();
    fmt().with_env_filter(EnvFilter::try_from_env("RB_LOG").unwrap_or_else(|_| EnvFilter::new("info"))).init();

    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        None | Some("serve") => serve().await,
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
    let listener = match tokio::net::TcpListener::bind(addr).await {
        Ok(l) => l,
        Err(err) => {
            tracing::error!(%err, %addr, "could not bind");
            return ExitCode::FAILURE;
        }
    };
    tracing::info!(%addr, "rustbase listening");
    let app = router(state).into_make_service_with_connect_info::<SocketAddr>();
    if let Err(err) = axum::serve(listener, app).with_graceful_shutdown(shutdown()).await {
        tracing::error!(%err, "server error");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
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
    let secret = match std::env::var("RB_JWT_SECRET") {
        Ok(s) if s.len() >= rustbase::config::MIN_JWT_SECRET_LEN => s,
        _ => {
            eprintln!("RB_JWT_SECRET must be set and at least {} bytes", rustbase::config::MIN_JWT_SECRET_LEN);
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
