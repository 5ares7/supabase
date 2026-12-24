//! Identity service (`/auth/v1`): users, sessions and email flows.

use axum::Router;

use crate::AppState;

pub fn router(_state: &AppState) -> Router<AppState> {
    Router::new()
}
