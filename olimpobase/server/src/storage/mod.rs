//! Object storage (`/storage/v1`).
//!
//! Metadata lives in Postgres and Row Level Security decides who may touch it:
//! user operations run under the caller's role. Contents live on disk under
//! identifiers the server generates, never under client supplied paths.

mod buckets;
mod db;
mod error;
mod files;
mod listing;
mod objects;
mod serve;
mod signed;
mod sweep;
mod transfer;
mod upload;
mod validate;

use axum::{
    Router,
    body::Bytes,
    extract::DefaultBodyLimit,
    http::StatusCode,
    routing::{any, delete, get, post, put},
};
use serde::de::DeserializeOwned;
use tower_http::timeout::TimeoutLayer;

use self::error::StorageError;
use crate::AppState;

pub use sweep::{SweepError, collect_orphans, spawn};

pub fn router(state: &AppState) -> Router<AppState> {
    // Uploads enforce their own size and idle limits while streaming.
    let uploads = Router::new()
        .route("/object/upload/sign/{bucket}/{*path}", put(signed::upload).post(signed::create_upload))
        .route(
            "/object/{bucket}/{*path}",
            get(objects::download).post(upload::create).put(upload::replace).delete(objects::remove_one),
        )
        .layer(DefaultBodyLimit::disable());

    let timeout = TimeoutLayer::with_status_code(StatusCode::GATEWAY_TIMEOUT, state.config.request_timeout);
    let json = Router::new()
        .route("/bucket", get(buckets::list).post(buckets::create))
        .route("/bucket/{id}", get(buckets::get).put(buckets::update).delete(buckets::remove))
        .route("/bucket/{id}/empty", post(buckets::empty))
        .route("/object/{bucket}", delete(objects::remove_many))
        .route("/object/list/{bucket}", post(listing::list))
        .route("/object/list-v2/{bucket}", post(listing::list_v2))
        .route("/object/move", post(transfer::relocate))
        .route("/object/copy", post(transfer::copy))
        .route("/object/public/{bucket}/{*path}", get(objects::download_public))
        .route("/object/authenticated/{bucket}/{*path}", get(objects::download))
        .route("/object/info/{bucket}/{*path}", get(objects::info))
        .route("/object/info/authenticated/{bucket}/{*path}", get(objects::info))
        .route("/object/info/public/{bucket}/{*path}", get(objects::info_public))
        .route("/object/sign/{bucket}", post(signed::create_many))
        .route("/object/sign/{bucket}/{*path}", get(signed::download).post(signed::create))
        .route("/render/image/{*rest}", any(unsupported))
        .route("/upload/resumable", any(unsupported))
        .route("/upload/resumable/{*rest}", any(unsupported))
        .route("/s3/{*rest}", any(unsupported))
        .layer(timeout);

    Router::new().nest("/storage/v1", uploads.merge(json))
}

async fn unsupported() -> StorageError {
    StorageError::not_implemented("Image transformation, resumable uploads and S3 are not supported")
}

fn body<T: DeserializeOwned>(bytes: &Bytes) -> Result<T, StorageError> {
    serde_json::from_slice(bytes).map_err(|_| StorageError::invalid("Invalid JSON body"))
}
