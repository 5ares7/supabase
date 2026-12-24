//! Object storage (`/storage/v1`).

use axum::Router;

use crate::AppState;

pub fn router(_state: &AppState) -> Router<AppState> {
    Router::new()
}
