//! Web administration panel: login, embedded pages and in-process access to
//! the services with administrative rights.
//!
//! The `service_role` key is never stored in the browser. The session is an
//! `HttpOnly` cookie, and `/panel/api/service/*` adds the key on the server.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::{
    Json, Router,
    body::Body,
    extract::{Path, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, Uri, header},
    middleware::{self, Next},
    response::{IntoResponse, Redirect, Response},
    routing::{any, get, post},
};
use hmac::{Hmac, KeyInit, Mac};
use rust_embed::RustEmbed;
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tower::ServiceExt;

use crate::{AppState, auth::mint_token, config::PanelConfig, error::ApiError, functions, ratelimit};

const COOKIE: &str = "olimpo_session";
const SESSION: Duration = Duration::from_secs(12 * 3600);
/// Scripts and styles come only from this server. Inline styles are needed by
/// the code editor.
const CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; \
                   img-src 'self' data: blob:; media-src 'self' blob:; font-src 'self'; connect-src 'self'; \
                   object-src 'none'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'";

#[derive(RustEmbed)]
#[folder = "../panel/dist"]
struct Assets;

#[derive(Clone)]
struct Panel {
    state: AppState,
    config: PanelConfig,
    services: Router,
}

pub fn router(state: &AppState, services: Router<AppState>) -> Router<AppState> {
    let Some(config) = state.config.panel.clone() else { return Router::new() };
    let panel = Panel { state: state.clone(), config, services: services.with_state(state.clone()) };
    let private = Router::new()
        .route("/panel/api/session", get(session).delete(logout))
        .route("/panel/api/keys", get(keys))
        .route("/panel/api/settings", get(settings))
        .route("/panel/api/service/{*path}", any(service))
        .merge(functions::admin_router().with_state(state.clone()))
        .route_layer(middleware::from_fn_with_state(panel.clone(), require_session));
    Router::new()
        .route("/", get(|| async { Redirect::temporary("/panel/") }))
        .route("/panel", get(|| async { Redirect::temporary("/panel/") }))
        .route("/panel/", get(|| page("")))
        .route("/panel/{*path}", get(|Path(path): Path<String>| async move { page(&path).await }))
        .route("/panel/api/login", post(login))
        .route("/panel/api/{*path}", any(crate::rest::not_found))
        .merge(private)
        .with_state(panel)
}

// Sessions ------------------------------------------------------------------

/// `<expiry>.<hmac>`. The key depends on the password, so changing it closes
/// every session.
fn session_mac(state: &AppState, config: &PanelConfig, expires: u64) -> Hmac<Sha256> {
    let key = Sha256::digest(format!("panel-session\0{}\0{}", state.config.jwt_secret, config.password));
    let mut mac = Hmac::<Sha256>::new_from_slice(&key).expect("HMAC accepts keys of any size");
    mac.update(config.username.as_bytes());
    mac.update(&expires.to_be_bytes());
    mac
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

fn has_session(panel: &Panel, headers: &HeaderMap) -> bool {
    let cookie = headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .find_map(|pair| pair.trim().strip_prefix(COOKIE)?.strip_prefix('='));
    let Some((expires, signature)) = cookie.and_then(|c| c.split_once('.')) else { return false };
    let (Ok(expires), Ok(signature)) = (expires.parse::<u64>(), hex::decode(signature)) else { return false };
    expires > now() && session_mac(&panel.state, &panel.config, expires).verify_slice(&signature).is_ok()
}

/// `SameSite=Strict` already keeps the cookie out of cross-site requests; this
/// also covers sibling subdomains, which count as the same site.
fn cross_origin(req: &Request) -> bool {
    if req.method().is_safe() && !req.headers().contains_key(header::UPGRADE) {
        return false;
    }
    match req.headers().get("sec-fetch-site").and_then(|v| v.to_str().ok()) {
        Some(site) => !matches!(site, "same-origin" | "none"),
        None => {
            let origin = req.headers().get(header::ORIGIN).and_then(|v| v.to_str().ok());
            let host = req.headers().get(header::HOST).and_then(|v| v.to_str().ok());
            origin.is_some_and(|o| o.split_once("://").map(|(_, authority)| authority) != host)
        }
    }
}

const SESSION_ENDED: &str = "x-panel-session-ended";

async fn require_session(State(panel): State<Panel>, req: Request, next: Next) -> Result<Response, ApiError> {
    if !has_session(&panel, req.headers()) {
        // The header tells an ended session from a 401 sent by a service.
        return Ok(([(SESSION_ENDED, "1")], ApiError::Unauthorized("sign in to the panel")).into_response());
    }
    if cross_origin(&req) {
        return Err(ApiError::Forbidden);
    }
    let mut response = next.run(req).await;
    response.headers_mut().entry(header::CACHE_CONTROL).or_insert(HeaderValue::from_static("no-store"));
    Ok(response)
}

fn cookie(panel: &Panel, value: &str, max_age: u64) -> HeaderValue {
    let secure = if panel.state.config.external_url.starts_with("https://") { "; Secure" } else { "" };
    let text = format!("{COOKIE}={value}; Path=/panel; HttpOnly; SameSite=Strict; Max-Age={max_age}{secure}");
    HeaderValue::from_str(&text).expect("cookie is ASCII")
}

/// Compare digests so neither content nor length leaks through timing.
fn same(a: &str, b: &str) -> bool {
    Sha256::digest(a.as_bytes()).ct_eq(&Sha256::digest(b.as_bytes())).into()
}

#[derive(Deserialize)]
struct Credentials {
    username: String,
    password: String,
}

async fn login(State(panel): State<Panel>, req: Request) -> Result<Response, ApiError> {
    ratelimit::check(&panel.state.limiter, &req)?;
    if cross_origin(&req) {
        return Err(ApiError::Forbidden);
    }
    let body =
        axum::body::to_bytes(req.into_body(), 4096).await.map_err(|_| ApiError::BadRequest("body too large".into()))?;
    let given: Credentials =
        serde_json::from_slice(&body).map_err(|_| ApiError::BadRequest("username and password are required".into()))?;
    // `&` on purpose: always evaluate both sides.
    if !(same(&given.username, &panel.config.username) & same(&given.password, &panel.config.password)) {
        tracing::warn!("failed panel login");
        tokio::time::sleep(Duration::from_millis(500)).await;
        return Err(ApiError::Unauthorized("wrong username or password"));
    }
    let expires = now() + SESSION.as_secs();
    let signature = hex::encode(session_mac(&panel.state, &panel.config, expires).finalize().into_bytes());
    let value = cookie(&panel, &format!("{expires}.{signature}"), SESSION.as_secs());
    Ok(([(header::SET_COOKIE, value)], Json(json!({ "username": panel.config.username }))).into_response())
}

async fn session(State(panel): State<Panel>) -> Response {
    Json(json!({ "username": panel.config.username })).into_response()
}

async fn logout(State(panel): State<Panel>) -> Response {
    ([(header::SET_COOKIE, cookie(&panel, "", 0))], StatusCode::NO_CONTENT).into_response()
}

// Administrative access -----------------------------------------------------

fn key(panel: &Panel, role: &str, lifetime: Duration) -> Result<String, ApiError> {
    mint_token(&panel.state.config.jwt_secret, role, None, lifetime.as_secs()).map_err(|err| {
        tracing::error!(%err, "could not sign a key");
        ApiError::Internal
    })
}

/// Project keys for client applications, valid for ten years.
async fn keys(State(panel): State<Panel>) -> Result<Response, ApiError> {
    let lifetime = Duration::from_secs(3650 * 86_400);
    let body = json!({
        "url": panel.state.config.external_url,
        "anon": key(&panel, "anon", lifetime)?,
        "service_role": key(&panel, "service_role", lifetime)?,
    });
    Ok(Json(body).into_response())
}

/// Effective configuration, without secrets.
async fn settings(State(panel): State<Panel>) -> Response {
    let c = &panel.state.config;
    Json(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "general": {
            "OB_EXTERNAL_URL": c.external_url,
            "OB_DB_SCHEMA": c.db_schema,
            "OB_MAX_ROWS": c.max_rows,
            "OB_STATEMENT_TIMEOUT_MS": c.statement_timeout.as_millis() as u64,
            "OB_BODY_LIMIT_BYTES": c.body_limit_bytes,
            "OB_RATE_LIMIT_PER_SECOND": c.rate_limit_per_second,
            "OB_CORS_ORIGINS": c.cors_origins.join(","),
        },
        "auth": {
            "OB_SITE_URL": c.auth.site_url,
            "OB_REDIRECT_URLS": c.auth.redirect_allow_list.join(","),
            "OB_DISABLE_SIGNUP": c.auth.disable_signup,
            "OB_AUTOCONFIRM": c.auth.autoconfirm,
            "OB_PASSWORD_MIN_LENGTH": c.auth.password_min_length,
            "OB_ACCESS_TOKEN_TTL_SECS": c.auth.access_token_ttl.as_secs(),
            "OB_SECURE_EMAIL_CHANGE": c.auth.secure_email_change,
            "OB_REQUIRE_REAUTHENTICATION": c.auth.require_reauthentication,
            "OB_ANONYMOUS_USERS": c.auth.anonymous_users,
            "OB_OAUTH": c.auth.oauth.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
            // Its path may carry a key: the host is enough to recognize it.
            "OB_SMS_HOOK_URL": c.auth.sms_hook.as_ref().map(|h| h.url.parse::<Uri>().ok()?.host().map(str::to_owned)),
            "OB_ACCESS_TOKEN_HOOK": c.auth.access_token_hook,
            "OB_SMTP_HOST": c.auth.smtp.as_ref().map(|s| s.host.clone()),
        },
        "storage": { "OB_STORAGE_MAX_OBJECT_BYTES": c.storage.max_object_bytes },
        "realtime": {
            "OB_REALTIME_POSTGRES_CHANGES": c.realtime.postgres_changes,
            "OB_REALTIME_MAX_CONNECTIONS": c.realtime.max_connections,
        },
        "functions": {
            "OB_DENO": c.functions.deno,
            "OB_FUNCTIONS_TIMEOUT_SECS": c.functions.request_timeout.as_secs(),
            "OB_FUNCTIONS_MEMORY_MB": c.functions.memory_mb,
        },
    }))
    .into_response()
}

/// Run a request against the platform's own services as `service_role`.
async fn service(State(panel): State<Panel>, mut req: Request) -> Result<Response, ApiError> {
    let target = req.uri().path_and_query().map_or("", |p| p.as_str());
    let target = target.strip_prefix("/panel/api/service").unwrap_or_default();
    let uri = target.parse::<Uri>().map_err(|_| ApiError::BadRequest("invalid path".into()))?;
    *req.uri_mut() = uri;
    let token = key(&panel, "service_role", Duration::from_secs(60))?;
    let mut bearer = HeaderValue::try_from(format!("Bearer {token}")).map_err(|_| ApiError::Internal)?;
    let mut apikey = HeaderValue::try_from(token).map_err(|_| ApiError::Internal)?;
    bearer.set_sensitive(true);
    apikey.set_sensitive(true);
    req.headers_mut().insert("apikey", apikey);
    req.headers_mut().remove(header::COOKIE);
    req.headers_mut().insert(header::AUTHORIZATION, bearer);
    // Matched-path data of the outer router would confuse the inner one.
    let (parts, body) = req.into_parts();
    let mut inner = Request::new(body);
    *inner.method_mut() = parts.method;
    *inner.uri_mut() = parts.uri;
    *inner.headers_mut() = parts.headers;
    if let Some(peer) = parts.extensions.get::<axum::extract::ConnectInfo<std::net::SocketAddr>>() {
        inner.extensions_mut().insert(*peer);
    }
    match panel.services.clone().oneshot(inner).await {
        Ok(response) => Ok(response),
        Err(never) => match never {},
    }
}

// Pages ---------------------------------------------------------------------

async fn page(path: &str) -> Response {
    // Unknown paths are client-side routes; missing files are real 404s.
    let (file, name) = match Assets::get(path) {
        Some(file) => (file, path),
        None if path.starts_with("assets/") => return StatusCode::NOT_FOUND.into_response(),
        None => match Assets::get("index.html") {
            Some(file) => (file, "index.html"),
            None => return (StatusCode::NOT_FOUND, "the panel was not included in this build").into_response(),
        },
    };
    let cache = if name.starts_with("assets/") { "public, max-age=31536000, immutable" } else { "no-cache" };
    let headers = [
        (header::CONTENT_TYPE, file.metadata.mimetype().to_owned()),
        (header::CACHE_CONTROL, cache.to_owned()),
        (header::CONTENT_SECURITY_POLICY, CSP.to_owned()),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_owned()),
        (header::REFERRER_POLICY, "no-referrer".to_owned()),
    ];
    (headers, Body::from(file.data)).into_response()
}
