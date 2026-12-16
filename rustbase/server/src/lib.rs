//! Rustbase: a Postgres backend platform written in Rust.
//!
//! This crate currently provides the core HTTP server and the auto-generated
//! REST API over a Postgres schema, with JWT authentication mapped onto
//! Postgres roles so that Row Level Security is enforced by the database.

pub mod api;
pub mod auth;
pub mod config;
pub mod db;
pub mod error;
pub mod query;
pub mod ratelimit;
pub mod schema;
pub mod sql;

use std::{
    ops::Deref,
    sync::{Arc, RwLock},
};

use axum::{
    Router,
    http::{HeaderName, HeaderValue, Method, StatusCode, header},
    middleware,
    routing::{get, post},
};
use deadpool_postgres::{ManagerConfig, Pool, RecyclingMethod, Runtime};
use tower_http::{
    catch_panic::CatchPanicLayer,
    cors::{AllowOrigin, CorsLayer},
    limit::RequestBodyLimitLayer,
    request_id::{MakeRequestUuid, PropagateRequestIdLayer, SetRequestIdLayer},
    sensitive_headers::SetSensitiveRequestHeadersLayer,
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
        let pg_config: tokio_postgres::Config = config.database_url.parse().map_err(|err| {
            tracing::error!(error = %err, "invalid RB_DATABASE_URL");
            ApiError::Internal
        })?;
        let manager = deadpool_postgres::Manager::from_config(
            pg_config,
            tokio_postgres::NoTls,
            ManagerConfig { recycling_method: RecyclingMethod::Fast },
        );
        let pool =
            Pool::builder(manager).max_size(config.db_pool_size).runtime(Runtime::Tokio1).build().map_err(|err| {
                tracing::error!(error = %err, "could not build database pool");
                ApiError::Internal
            })?;
        let schema = SchemaCache::load(&pool, &config.db_schema).await?;
        let verifier = JwtVerifier::new(&config.jwt_secret, config.jwt_audience.as_deref()).map_err(|err| {
            tracing::error!(error = %err, "invalid JWT secret");
            ApiError::Internal
        })?;
        let limiter =
            IpRateLimiter::new(config.rate_limit_per_second, config.rate_limit_burst, config.trust_proxy_headers);
        Ok(Self(Arc::new(Inner { config, pool, verifier, limiter, schema: RwLock::new(Arc::new(schema)) })))
    }

    /// Snapshot of the current schema cache.
    pub fn schema(&self) -> Arc<SchemaCache> {
        Arc::clone(&self.schema.read().unwrap_or_else(std::sync::PoisonError::into_inner))
    }

    pub fn replace_schema(&self, cache: Arc<SchemaCache>) {
        *self.schema.write().unwrap_or_else(std::sync::PoisonError::into_inner) = cache;
    }
}

fn cors(config: &Config) -> CorsLayer {
    let origins: Vec<HeaderValue> = config.cors_origins.iter().filter_map(|o| o.parse().ok()).collect();
    CorsLayer::new()
        .allow_origin(AllowOrigin::list(origins))
        .allow_methods([Method::GET, Method::POST, Method::PATCH, Method::DELETE, Method::OPTIONS])
        .allow_headers([
            header::AUTHORIZATION,
            header::CONTENT_TYPE,
            HeaderName::from_static("apikey"),
            HeaderName::from_static("prefer"),
        ])
        .expose_headers([header::CONTENT_RANGE, HeaderName::from_static("x-request-id")])
}

/// Build the full HTTP router with all security middleware applied.
pub fn router(state: AppState) -> Router {
    let request_id = HeaderName::from_static("x-request-id");
    let rest = Router::new()
        .route("/rest/v1/{relation}", get(api::read).post(api::insert).patch(api::update).delete(api::delete))
        .route("/admin/schema/reload", post(api::reload_schema))
        .route_layer(middleware::from_fn_with_state(state.limiter.clone(), ratelimit::middleware));

    Router::new()
        .route("/health", get(api::health))
        .route("/ready", get(api::ready))
        .merge(rest)
        .fallback(api::not_found)
        .layer(RequestBodyLimitLayer::new(state.config.body_limit_bytes))
        .layer(TimeoutLayer::with_status_code(StatusCode::GATEWAY_TIMEOUT, state.config.request_timeout))
        .layer(cors(&state.config))
        .layer(CatchPanicLayer::new())
        .layer(TraceLayer::new_for_http())
        .layer(SetSensitiveRequestHeadersLayer::new([header::AUTHORIZATION, HeaderName::from_static("apikey")]))
        .layer(PropagateRequestIdLayer::new(request_id.clone()))
        .layer(SetRequestIdLayer::new(request_id, MakeRequestUuid))
        .with_state(state)
}
