//! Error types and their mapping to HTTP responses.
//!
//! Database errors are translated into stable, client-safe codes. Internal
//! details (connection errors, SQL text, row data in `DETAIL`) are logged but
//! never returned to the caller.

use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde_json::json;
use tokio_postgres::error::SqlState;

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("missing required environment variable {0}")]
    Missing(&'static str),
    #[error("invalid value for environment variable {0}")]
    Invalid(&'static str),
    #[error("OB_JWT_SECRET must be at least {} bytes", crate::config::MIN_JWT_SECRET_LEN)]
    WeakSecret,
}

#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    #[error("{0}")]
    BadRequest(String),
    #[error("{0}")]
    Unauthorized(&'static str),
    #[error("permission denied")]
    Forbidden,
    #[error("relation not found: {0}")]
    NotFound(String),
    #[error("{0}")]
    Conflict(String),
    #[error("too many requests")]
    RateLimited,
    #[error("statement timeout")]
    Timeout,
    #[error("database unavailable")]
    Unavailable,
    #[error("internal error")]
    Internal,
    #[error("{message}")]
    Database { status: StatusCode, code: String, message: String },
}

impl ApiError {
    fn status(&self) -> StatusCode {
        match self {
            Self::BadRequest(_) => StatusCode::BAD_REQUEST,
            Self::Unauthorized(_) => StatusCode::UNAUTHORIZED,
            Self::Forbidden => StatusCode::FORBIDDEN,
            Self::NotFound(_) => StatusCode::NOT_FOUND,
            Self::Conflict(_) => StatusCode::CONFLICT,
            Self::RateLimited => StatusCode::TOO_MANY_REQUESTS,
            Self::Timeout => StatusCode::GATEWAY_TIMEOUT,
            Self::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
            Self::Internal => StatusCode::INTERNAL_SERVER_ERROR,
            Self::Database { status, .. } => *status,
        }
    }

    fn code(&self) -> String {
        match self {
            Self::BadRequest(_) => "OB400".into(),
            Self::Unauthorized(_) => "OB401".into(),
            Self::Forbidden => "OB403".into(),
            Self::NotFound(_) => "OB404".into(),
            Self::Conflict(_) => "OB409".into(),
            Self::RateLimited => "OB429".into(),
            Self::Timeout => "OB504".into(),
            Self::Unavailable => "OB503".into(),
            Self::Internal => "OB500".into(),
            Self::Database { code, .. } => code.clone(),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status = self.status();
        let body = json!({ "code": self.code(), "message": self.to_string() });
        (status, Json(body)).into_response()
    }
}

impl From<deadpool_postgres::PoolError> for ApiError {
    fn from(err: deadpool_postgres::PoolError) -> Self {
        tracing::error!(error = %err, "database pool error");
        Self::Unavailable
    }
}

impl From<tokio_postgres::Error> for ApiError {
    fn from(err: tokio_postgres::Error) -> Self {
        let Some(db) = err.as_db_error() else {
            tracing::error!(error = %err, "database connection error");
            return Self::Unavailable;
        };
        let state = db.code();
        tracing::debug!(code = state.code(), message = db.message(), detail = ?db.detail(), "database error");
        let status = if *state == SqlState::INSUFFICIENT_PRIVILEGE {
            StatusCode::FORBIDDEN
        } else if *state == SqlState::UNIQUE_VIOLATION {
            StatusCode::CONFLICT
        } else if *state == SqlState::QUERY_CANCELED {
            return Self::Timeout;
        } else if *state == SqlState::READ_ONLY_SQL_TRANSACTION {
            StatusCode::METHOD_NOT_ALLOWED
        } else if state.code().starts_with("22") || state.code().starts_with("23") || state.code().starts_with("42") {
            // data exceptions, integrity violations, syntax/semantic errors
            StatusCode::BAD_REQUEST
        } else if state.code().starts_with("P0") {
            // raised from PL/pgSQL
            StatusCode::BAD_REQUEST
        } else {
            tracing::error!(code = state.code(), message = db.message(), "unexpected database error");
            return Self::Internal;
        };
        Self::Database { status, code: state.code().to_owned(), message: db.message().to_owned() }
    }
}
