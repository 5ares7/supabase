//! Error shape of `/storage/v1`: `{statusCode, error, message}`.

use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde_json::json;
use tokio_postgres::error::SqlState;

use crate::error::ApiError;

#[derive(Debug)]
pub struct StorageError {
    status: StatusCode,
    error: &'static str,
    message: String,
}

impl StorageError {
    fn new(status: StatusCode, error: &'static str, message: impl Into<String>) -> Self {
        Self { status, error, message: message.into() }
    }

    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "invalid_request", message)
    }

    pub fn not_found(what: &str) -> Self {
        Self::new(StatusCode::NOT_FOUND, "not_found", format!("{what} not found"))
    }

    pub fn duplicate() -> Self {
        Self::new(StatusCode::CONFLICT, "Duplicate", "The resource already exists")
    }

    pub fn unauthorized() -> Self {
        Self::new(StatusCode::UNAUTHORIZED, "Unauthorized", "Missing or invalid authorization token")
    }

    pub fn bad_signature() -> Self {
        Self::new(StatusCode::BAD_REQUEST, "InvalidSignature", "The signed URL is invalid or has expired")
    }

    pub fn too_large() -> Self {
        Self::new(StatusCode::PAYLOAD_TOO_LARGE, "Payload too large", "The object exceeded the maximum allowed size")
    }

    pub fn mime_not_allowed(mime: &str) -> Self {
        Self::new(StatusCode::UNSUPPORTED_MEDIA_TYPE, "invalid_mime_type", format!("mime type {mime} is not supported"))
    }

    pub fn timeout() -> Self {
        Self::new(StatusCode::REQUEST_TIMEOUT, "request_timeout", "The upload stalled")
    }

    /// A refusal defined by an upload protocol (TUS).
    pub fn protocol(status: StatusCode, error: &'static str, message: &str) -> Self {
        Self::new(status, error, message)
    }

    pub fn not_implemented(message: &str) -> Self {
        Self::new(StatusCode::NOT_IMPLEMENTED, "not_implemented", message)
    }

    pub fn internal() -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", "Internal server error")
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl IntoResponse for StorageError {
    fn into_response(self) -> Response {
        let body = json!({
            "statusCode": self.status.as_u16().to_string(),
            "error": self.error,
            "message": self.message,
        });
        (self.status, Json(body)).into_response()
    }
}

impl From<ApiError> for StorageError {
    fn from(err: ApiError) -> Self {
        tracing::error!(%err, "storage request failed");
        Self::internal()
    }
}

impl From<deadpool_postgres::PoolError> for StorageError {
    fn from(err: deadpool_postgres::PoolError) -> Self {
        ApiError::from(err).into()
    }
}

impl From<tokio_postgres::Error> for StorageError {
    fn from(err: tokio_postgres::Error) -> Self {
        match err.code() {
            Some(code) if *code == SqlState::UNIQUE_VIOLATION => Self::duplicate(),
            Some(code) if *code == SqlState::FOREIGN_KEY_VIOLATION => {
                Self::new(StatusCode::CONFLICT, "InvalidRequest", "The bucket is not empty or does not exist")
            }
            Some(code) if *code == SqlState::INSUFFICIENT_PRIVILEGE => {
                Self::new(StatusCode::FORBIDDEN, "Unauthorized", "new row violates row-level security policy")
            }
            _ => {
                let api = ApiError::from(err);
                tracing::warn!(error = %api, "storage database error");
                Self::internal()
            }
        }
    }
}

impl From<std::io::Error> for StorageError {
    fn from(err: std::io::Error) -> Self {
        tracing::error!(%err, "storage file system error");
        Self::internal()
    }
}
