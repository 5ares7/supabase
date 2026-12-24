//! SQL endpoint for the dashboard (`/pg`). Disabled unless configured.

use axum::Router;

use crate::AppState;

pub fn router(_state: &AppState) -> Router<AppState> {
    Router::new()
}
