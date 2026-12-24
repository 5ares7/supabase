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
    Database { status: StatusCode, code: String, message: String, details: Option<String>, hint: Option<String> },
    /// A protocol error with the code PostgREST clients expect.
    #[error("{message}")]
    Api { status: StatusCode, code: &'static str, message: String, details: Option<String>, hint: Option<String> },
}

impl ApiError {
    /// A protocol error without details or hint.
    pub fn api(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self::Api { status, code, message: message.into(), details: None, hint: None }
    }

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
            Self::Database { status, .. } | Self::Api { status, .. } => *status,
        }
    }

    fn code(&self) -> String {
        match self {
            Self::BadRequest(_) => "OB400".into(),
            Self::Unauthorized(_) => "PGRST301".into(),
            Self::Forbidden => "OB403".into(),
            Self::NotFound(_) => "OB404".into(),
            Self::Conflict(_) => "OB409".into(),
            Self::RateLimited => "OB429".into(),
            Self::Timeout => "OB504".into(),
            Self::Unavailable => "OB503".into(),
            Self::Internal => "OB500".into(),
            Self::Database { code, .. } => code.clone(),
            Self::Api { code, .. } => (*code).to_owned(),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status = self.status();
        let (details, hint) = match &self {
            Self::Database { details, hint, .. } | Self::Api { details, hint, .. } => (details, hint),
            _ => (&None, &None),
        };
        let body = json!({ "code": self.code(), "message": self.to_string(), "details": details, "hint": hint });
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
        let code = state.code();
        tracing::debug!(code, message = db.message(), detail = ?db.detail(), "database error");
        // `RAISE ... USING errcode = 'PTxyz'` chooses the HTTP status.
        let raised_status =
            code.strip_prefix("PT").and_then(|n| n.parse::<u16>().ok()).and_then(|n| StatusCode::from_u16(n).ok());
        // DETAIL of engine errors can quote row data; only what a function
        // author wrote with RAISE is passed through.
        let authored = raised_status.is_some() || code == "P0001";
        let status = if let Some(status) = raised_status {
            status
        } else if *state == SqlState::INSUFFICIENT_PRIVILEGE {
            StatusCode::FORBIDDEN
        } else if *state == SqlState::UNIQUE_VIOLATION || *state == SqlState::FOREIGN_KEY_VIOLATION {
            StatusCode::CONFLICT
        } else if *state == SqlState::QUERY_CANCELED {
            return Self::Timeout;
        } else if *state == SqlState::READ_ONLY_SQL_TRANSACTION {
            StatusCode::METHOD_NOT_ALLOWED
        } else if *state == SqlState::UNDEFINED_FUNCTION || *state == SqlState::UNDEFINED_TABLE {
            StatusCode::NOT_FOUND
        } else if ["22", "23", "42", "P0", "0A"].iter().any(|class| code.starts_with(class)) {
            // data exceptions, integrity violations, syntax/semantic errors,
            // PL/pgSQL raises and unsupported operations
            StatusCode::BAD_REQUEST
        } else {
            tracing::error!(code, message = db.message(), "unexpected database error");
            return Self::Internal;
        };
        Self::Database {
            status,
            code: code.to_owned(),
            message: db.message().to_owned(),
            details: db.detail().filter(|_| authored).map(str::to_owned),
            hint: db.hint().map(str::to_owned),
        }
    }
}
