//! Runtime configuration, loaded from environment variables.
//!
//! Secrets (database password, JWT secret) are only ever read from the
//! environment or a local `.env` file that is excluded from version control.

use std::{net::SocketAddr, time::Duration};

use crate::error::ConfigError;

/// Minimum accepted length, in bytes, for the HS256 signing secret.
pub const MIN_JWT_SECRET_LEN: usize = 32;

#[derive(Clone, Debug)]
pub struct Config {
    pub bind_addr: SocketAddr,
    pub database_url: String,
    pub db_pool_size: usize,
    /// Postgres schema exposed through the REST API.
    pub db_schema: String,
    pub jwt_secret: String,
    /// Expected `aud` claim. When `None`, the audience is not checked.
    pub jwt_audience: Option<String>,
    /// Hard upper bound on rows returned by a single read.
    pub max_rows: i64,
    pub statement_timeout: Duration,
    pub request_timeout: Duration,
    pub body_limit_bytes: usize,
    pub rate_limit_per_second: u32,
    pub rate_limit_burst: u32,
    /// Read the client IP from the last `X-Forwarded-For` entry, which is the one
    /// appended by the trusted reverse proxy. Only enable behind such a proxy.
    pub trust_proxy_headers: bool,
    /// Allowed CORS origins. Empty means no cross-origin access.
    pub cors_origins: Vec<String>,
}

fn var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

fn required(name: &'static str) -> Result<String, ConfigError> {
    var(name).ok_or(ConfigError::Missing(name))
}

fn parsed<T: std::str::FromStr>(name: &'static str, default: T) -> Result<T, ConfigError> {
    match var(name) {
        None => Ok(default),
        Some(raw) => raw.parse().map_err(|_| ConfigError::Invalid(name)),
    }
}

impl Config {
    pub fn from_env() -> Result<Self, ConfigError> {
        let config = Self {
            bind_addr: parsed("RB_BIND_ADDR", SocketAddr::from(([127, 0, 0, 1], 8080)))?,
            database_url: required("RB_DATABASE_URL")?,
            db_pool_size: parsed("RB_DB_POOL_SIZE", 16)?,
            db_schema: var("RB_DB_SCHEMA").unwrap_or_else(|| "public".into()),
            jwt_secret: required("RB_JWT_SECRET")?,
            jwt_audience: var("RB_JWT_AUDIENCE"),
            max_rows: parsed("RB_MAX_ROWS", 1000)?,
            statement_timeout: Duration::from_millis(parsed("RB_STATEMENT_TIMEOUT_MS", 8000)?),
            request_timeout: Duration::from_millis(parsed("RB_REQUEST_TIMEOUT_MS", 15000)?),
            body_limit_bytes: parsed("RB_BODY_LIMIT_BYTES", 1024 * 1024)?,
            rate_limit_per_second: parsed("RB_RATE_LIMIT_PER_SECOND", 50)?,
            rate_limit_burst: parsed("RB_RATE_LIMIT_BURST", 100)?,
            trust_proxy_headers: parsed("RB_TRUST_PROXY_HEADERS", false)?,
            cors_origins: var("RB_CORS_ORIGINS")
                .map(|v| v.split(',').map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()).collect())
                .unwrap_or_default(),
        };
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.jwt_secret.len() < MIN_JWT_SECRET_LEN {
            return Err(ConfigError::WeakSecret);
        }
        if self.max_rows < 1 {
            return Err(ConfigError::Invalid("RB_MAX_ROWS"));
        }
        if self.rate_limit_per_second == 0 || self.rate_limit_burst == 0 {
            return Err(ConfigError::Invalid("RB_RATE_LIMIT_PER_SECOND"));
        }
        if !crate::sql::is_plain_identifier(&self.db_schema) {
            return Err(ConfigError::Invalid("RB_DB_SCHEMA"));
        }
        Ok(())
    }
}
