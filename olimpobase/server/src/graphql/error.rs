//! Errors reported in the `errors` array of a response.

use crate::error::ApiError;

#[derive(Debug)]
pub enum GraphQlError {
    /// Shown to the client with HTTP 200, as `pg_graphql` does.
    Request(String),
    /// Not the client's doing; answered like any other API failure.
    Server(ApiError),
}

pub fn fail<T>(message: impl Into<String>) -> Result<T, GraphQlError> {
    Err(GraphQlError::Request(message.into()))
}

impl From<ApiError> for GraphQlError {
    fn from(err: ApiError) -> Self {
        match err {
            ApiError::Database { .. } | ApiError::Timeout | ApiError::Forbidden => Self::Request(err.to_string()),
            other => Self::Server(other),
        }
    }
}

impl From<tokio_postgres::Error> for GraphQlError {
    fn from(err: tokio_postgres::Error) -> Self {
        ApiError::from(err).into()
    }
}
