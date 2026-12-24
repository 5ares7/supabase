//! Identity service (`/auth/v1`): users, sessions and email flows.
//!
//! Wire compatible with the parts of GoTrue that `auth-js` uses. All state is
//! owned by `supabase_auth_admin`; no other database role can read it.

mod account;
mod admin;
mod email_change;
mod email_flows;
mod error;
mod grants;
mod links;
mod mail;
mod mfa;
mod oauth;
mod password;
mod phone;
mod redirect;
mod session;
mod signup;
mod sms;
mod totp;
mod users;
mod validate;

use std::sync::Arc;

use axum::{
    Extension, Json, Router,
    body::Bytes,
    extract::{Request, State},
    http::{HeaderMap, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
};
use deadpool_postgres::{Object, Transaction};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use self::{error::AuthError, mail::Mailer, password::Hasher};
use crate::{
    AppState,
    auth::AuthContext,
    db::{self, ServiceRole},
    ratelimit::IpRateLimiter,
};

/// State private to the identity routes.
struct Service {
    hasher: Hasher,
    mailer: Option<Mailer>,
    credentials: IpRateLimiter,
    oauth: Option<oauth::Providers>,
    sms: Option<sms::Sms>,
}

type Svc = Extension<Arc<Service>>;

pub fn router(state: &AppState) -> Router<AppState> {
    let config = &state.config;
    let credentials = IpRateLimiter::per_minute(config.auth.rate_limit_per_minute, config.trust_proxy_headers);
    credentials.spawn_cleanup();
    let service = Arc::new(Service {
        hasher: Hasher::new(),
        mailer: config.auth.smtp.as_ref().and_then(Mailer::new),
        credentials,
        oauth: oauth::Providers::new(state),
        sms: config.auth.sms_hook.as_ref().and_then(sms::Sms::new),
    });

    // Endpoints that test or mint credentials get the stricter limiter.
    let limited = Router::new()
        .route("/signup", post(signup::signup))
        .route("/token", post(grants::token))
        .route("/otp", post(email_flows::otp))
        .route("/recover", post(email_flows::recover))
        .route("/resend", post(email_flows::resend))
        .route("/verify", post(email_flows::verify))
        .route("/factors/{id}/verify", post(mfa::verify))
        .route_layer(middleware::from_fn_with_state(state.clone(), require_apikey));
    // Reached from an email client, so it cannot carry an apikey.
    let links = Router::new()
        .route("/verify", get(email_flows::verify_link))
        .route("/authorize", get(oauth::authorize))
        .route("/callback", get(oauth::callback));
    let limited = limited.merge(links).route_layer(middleware::from_fn_with_state(Arc::clone(&service), limit));

    let keyed = Router::new()
        .route("/user", get(account::get_user).put(account::update_user))
        .route("/logout", post(account::logout))
        .route("/reauthenticate", get(account::reauthenticate))
        .route("/settings", get(settings))
        .route("/factors", post(mfa::enroll))
        .route("/factors/{id}", delete(mfa::unenroll))
        .route("/factors/{id}/challenge", post(mfa::challenge))
        .route("/admin/users/{id}/factors", get(mfa::admin_list))
        .route("/admin/users/{id}/factors/{factor_id}", delete(mfa::admin_delete))
        .route("/invite", post(admin::invite))
        .route("/admin/generate_link", post(admin::generate_link))
        .route("/admin/users", get(admin::list_users).post(admin::create_user))
        .route("/admin/users/{id}", get(admin::get_user).put(admin::update_user).delete(admin::delete_user))
        .route("/user/identities/authorize", get(oauth::link_authorize))
        .route("/user/identities/{id}", delete(oauth::unlink))
        .route("/sso", post(provider_disabled))
        .route_layer(middleware::from_fn_with_state(state.clone(), require_apikey));

    let open = Router::new().route("/health", get(health)).route("/.well-known/jwks.json", get(jwks));

    Router::new().nest("/auth/v1", limited.merge(keyed).merge(open).layer(Extension(service)))
}

async fn limit(State(service): State<Arc<Service>>, req: Request, next: Next) -> Response {
    if service.credentials.allows(&req) {
        return next.run(req).await;
    }
    let mut res = AuthError::rate_limited().into_response();
    res.headers_mut().insert(header::RETRY_AFTER, axum::http::HeaderValue::from_static("60"));
    res
}

async fn require_apikey(State(state): State<AppState>, req: Request, next: Next) -> Response {
    let key = req.headers().get("apikey").and_then(|v| v.to_str().ok());
    match key.map(|k| state.verifier.verify(k)) {
        Some(Ok(_)) => next.run(req).await,
        Some(Err(_)) => AuthError::bad_jwt().into_response(),
        None => AuthError::no_authorization().into_response(),
    }
}

/// Claims of the bearer token (falling back to the apikey).
fn caller(state: &AppState, headers: &HeaderMap) -> Result<AuthContext, AuthError> {
    state.verifier.authenticate(headers).map_err(|_| AuthError::bad_jwt())
}

/// Reject anything but a `service_role` token.
fn require_admin(state: &AppState, headers: &HeaderMap) -> Result<(), AuthError> {
    if caller(state, headers)?.is_service() { Ok(()) } else { Err(AuthError::not_admin()) }
}

async fn begin<'a>(state: &AppState, client: &'a mut Object) -> Result<Transaction<'a>, AuthError> {
    Ok(db::begin_service(client, ServiceRole::Auth, state.config.statement_timeout).await?)
}

/// Parse a JSON body, reporting problems in the auth error shape.
fn body<T: DeserializeOwned>(bytes: &Bytes) -> Result<T, AuthError> {
    let raw: &[u8] = if bytes.is_empty() { b"{}" } else { bytes };
    serde_json::from_slice(raw).map_err(|_| AuthError::validation("Invalid JSON body"))
}

async fn settings(State(state): State<AppState>, service: Svc) -> Json<Value> {
    let auth = &state.config.auth;
    let phone = service.sms.is_some();
    let mut external = json!({
        "email": true, "phone": phone, "anonymous_users": auth.anonymous_users,
        "apple": false, "azure": false, "github": false, "google": false,
    });
    for name in service.oauth.iter().flat_map(oauth::Providers::names) {
        external[name] = true.into();
    }
    Json(json!({
        "external": external,
        "disable_signup": auth.disable_signup,
        "mailer_autoconfirm": auth.autoconfirm,
        "phone_autoconfirm": auth.sms_autoconfirm,
        "sms_provider": if phone { "hook" } else { "" },
        "saml_enabled": false,
    }))
}

async fn health() -> Json<Value> {
    Json(json!({ "name": "olimpobase-auth", "version": env!("CARGO_PKG_VERSION") }))
}

/// HS256 has no public keys to publish; clients fall back to `GET /user`.
async fn jwks() -> Json<Value> {
    Json(json!({ "keys": [] }))
}

async fn provider_disabled() -> AuthError {
    AuthError::provider_disabled()
}
