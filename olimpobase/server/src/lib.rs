//! Olimpobase: a self-hosted backend platform over Postgres, in one binary.
//!
//! Each public service lives in its own module and exposes
//! `router(&AppState) -> Router<AppState>`; this file only composes them and
//! applies the shared middleware. The database enforces authorization: every
//! user request runs under a Postgres role with Row Level Security.

pub mod auth;
pub mod automation;
pub mod config;
pub mod crypto;
pub mod db;
pub mod error;
pub mod functions;
pub mod graphql;
pub mod identity;
pub mod listen;
pub mod logs;
pub mod migrate;
pub mod panel;
pub mod pgapi;
pub mod ratelimit;
pub mod realtime;
pub mod rest;
pub mod schema;
pub mod sql;
pub mod storage;

use std::{
    ops::Deref,
    sync::{Arc, RwLock},
};

use axum::{
    Router,
    extract::{DefaultBodyLimit, Request},
    http::{HeaderName, HeaderValue, Method, StatusCode, header},
    middleware,
    routing::get,
};
use deadpool_postgres::{ManagerConfig, Pool, RecyclingMethod, Runtime};
use tower_http::{
    catch_panic::CatchPanicLayer,
    cors::{AllowHeaders, AllowOrigin, CorsLayer},
    limit::RequestBodyLimitLayer,
    request_id::{MakeRequestUuid, PropagateRequestIdLayer, SetRequestIdLayer},
    sensitive_headers::SetSensitiveRequestHeadersLayer,
    set_header::SetResponseHeaderLayer,
    timeout::TimeoutLayer,
    trace::TraceLayer,
};

use crate::{auth::JwtVerifier, config::Config, error::ApiError, ratelimit::IpRateLimiter, schema::SchemaCache};

/// Shared application state. Cheap to clone.
#[derive(Clone)]
pub struct AppState(Arc<Inner>);

pub struct Inner {
    pub config: Config,
    pub pool: Pool,
    pub verifier: JwtVerifier,
    pub limiter: IpRateLimiter,
    /// Superuser pool, present only when the SQL API is enabled.
    pub admin_pool: Option<Pool>,
    pub realtime: realtime::Hub,
    pub logs: logs::Recorder,
    pub functions: functions::Runtime,
    pub graphql: graphql::Cache,
    schema: RwLock<Arc<SchemaCache>>,
}

impl Deref for AppState {
    type Target = Inner;
    fn deref(&self) -> &Inner {
        &self.0
    }
}

impl AppState {
    /// Connect to Postgres, load the schema cache and build the state.
    pub async fn connect(config: Config) -> Result<Self, ApiError> {
        let pool = build_pool(&config.database_url, config.db_pool_size)?;
        let admin_pool = match &config.admin_database_url {
            Some(url) if config.sql_api_enabled => Some(build_pool(url, 4)?),
            _ => None,
        };
        let schema = SchemaCache::load(&pool, &schema::schema_list(&config.db_schema)).await?;
        let verifier = JwtVerifier::new(&config.jwt_secret, config.jwt_audience.as_deref()).map_err(|err| {
            tracing::error!(error = %err, "invalid JWT secret");
            ApiError::Internal
        })?;
        let limiter =
            IpRateLimiter::new(config.rate_limit_per_second, config.rate_limit_burst, config.trust_proxy_headers);
        Ok(Self(Arc::new(Inner {
            logs: logs::Recorder::new(admin_pool.clone(), config.trust_proxy_headers),
            functions: functions::Runtime::default(),
            graphql: graphql::Cache::default(),
            realtime: realtime::Hub::new(&config.realtime),
            config,
            pool,
            verifier,
            limiter,
            admin_pool,
            schema: RwLock::new(Arc::new(schema)),
        })))
    }

    /// Snapshot of the current schema cache.
    pub fn schema(&self) -> Arc<SchemaCache> {
        Arc::clone(&self.schema.read().unwrap_or_else(std::sync::PoisonError::into_inner))
    }

    pub fn replace_schema(&self, cache: Arc<SchemaCache>) {
        *self.schema.write().unwrap_or_else(std::sync::PoisonError::into_inner) = cache;
    }
}

pub(crate) fn build_pool(url: &str, size: usize) -> Result<Pool, ApiError> {
    let pg_config: tokio_postgres::Config = url.parse().map_err(|err| {
        tracing::error!(error = %err, "invalid database connection string");
        ApiError::Internal
    })?;
    let manager = deadpool_postgres::Manager::from_config(
        pg_config,
        tokio_postgres::NoTls,
        ManagerConfig { recycling_method: RecyclingMethod::Fast },
    );
    Pool::builder(manager).max_size(size).runtime(Runtime::Tokio1).build().map_err(|err| {
        tracing::error!(error = %err, "could not build database pool");
        ApiError::Internal
    })
}

fn cors(config: &Config) -> CorsLayer {
    // Tokens travel in headers, never in cookies, so a wildcard origin does not
    // expose ambient credentials.
    let origins = if config.cors_origins.iter().any(|o| o == "*") {
        AllowOrigin::any()
    } else {
        AllowOrigin::list(config.cors_origins.iter().filter_map(|o| o.parse::<HeaderValue>().ok()))
    };
    CorsLayer::new()
        .allow_origin(origins)
        .allow_methods([
            Method::GET,
            Method::HEAD,
            Method::POST,
            Method::PUT,
            Method::PATCH,
            Method::DELETE,
            Method::OPTIONS,
        ])
        .allow_headers(AllowHeaders::mirror_request())
        .expose_headers([
            header::CONTENT_RANGE,
            header::ETAG,
            // Resumable uploads are driven by these from the browser.
            header::LOCATION,
            HeaderName::from_static("tus-resumable"),
            HeaderName::from_static("tus-version"),
            HeaderName::from_static("tus-extension"),
            HeaderName::from_static("tus-max-size"),
            HeaderName::from_static("upload-offset"),
            HeaderName::from_static("upload-length"),
            HeaderName::from_static("upload-metadata"),
            HeaderName::from_static("upload-expires"),
            header::LINK,
            HeaderName::from_static("x-request-id"),
            HeaderName::from_static("x-total-count"),
            HeaderName::from_static("x-supabase-api-version"),
        ])
}

/// Build the full HTTP router with all security middleware applied.
pub fn router(state: AppState) -> Router {
    let request_id = HeaderName::from_static("x-request-id");
    let timeout = TimeoutLayer::with_status_code(StatusCode::GATEWAY_TIMEOUT, state.config.request_timeout);
    let body_limit = || {
        tower::ServiceBuilder::new()
            .layer(DefaultBodyLimit::disable())
            .layer(RequestBodyLimitLayer::new(state.config.body_limit_bytes))
    };

    // Bounded services: small bodies, short requests.
    let bounded = Router::new()
        .merge(rest::router(&state))
        .merge(identity::router(&state))
        .merge(pgapi::router(&state))
        .merge(graphql::router(&state))
        .layer(body_limit())
        .layer(timeout);
    // Storage streams large bodies and realtime holds connections open, so
    // they enforce their own limits.
    let services =
        bounded.merge(storage::router(&state)).merge(realtime::router(&state)).merge(functions::router(&state));
    // The panel calls the same services in-process, after its own login.
    let panel = panel::router(&state, services.clone());
    let services = services.route_layer(middleware::from_fn_with_state(state.limiter.clone(), ratelimit::middleware));

    Router::new()
        .route("/health", get(rest::health))
        .route("/ready", get(rest::ready))
        .merge(services)
        .merge(panel)
        .fallback(rest::not_found)
        .layer(middleware::from_fn_with_state(state.logs.clone(), logs::middleware))
        .layer(cors(&state.config))
        .layer(middleware::from_fn_with_state(state.clone(), storage::tus_discovery))
        .layer(SetResponseHeaderLayer::if_not_present(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        ))
        .layer(CatchPanicLayer::new())
        // Only the path is recorded: query strings carry one-time and signed
        // URL tokens.
        .layer(TraceLayer::new_for_http().make_span_with(
            |req: &Request| tracing::debug_span!("request", method = %req.method(), path = req.uri().path()),
        ))
        .layer(SetSensitiveRequestHeadersLayer::new([header::AUTHORIZATION, HeaderName::from_static("apikey")]))
        .layer(PropagateRequestIdLayer::new(request_id.clone()))
        .layer(SetRequestIdLayer::new(request_id, MakeRequestUuid))
        .with_state(state)
}
