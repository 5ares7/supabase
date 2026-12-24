//! Sign in with external providers: the redirect flow (implicit and PKCE),
//! native ID tokens and identity linking. SAML is not offered.
//!
//! The redirect flow is bound to the browser that started it by a cookie whose
//! hash is stored with the single use `state`, so a callback URL obtained by an
//! attacker is useless in a victim's browser.

mod http;
mod linking;
mod provider;

use std::collections::HashMap;

use axum::{
    Json,
    body::Bytes,
    extract::{Path, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use self::{
    http::Http,
    provider::{Nonce, Provider, ProviderError, Tokens},
};
use super::{
    Svc,
    account::{identity, require_session},
    begin, caller,
    error::AuthError,
    links::{self, Challenge},
    mfa, redirect, session, users,
};
use crate::{AppState, crypto};

const STATE_TTL_SECS: f64 = 600.0;
const COOKIE_PREFIX: &str = "ob_oauth_";
/// Extra parameters an application may pass on to the provider. Anything that
/// shapes the protocol (state, redirect, client, PKCE) is never taken from it.
const FORWARDED_PARAMS: [&str; 6] = ["access_type", "display", "hd", "include_granted_scopes", "login_hint", "prompt"];
const TOKENS_LABEL: &[u8] = b"olimpo oauth provider tokens v1";

/// The providers an operator configured.
pub struct Providers {
    http: Http,
    all: Vec<Provider>,
}

impl Providers {
    /// `None` when there is nothing to offer, or the setup is broken.
    pub fn new(state: &AppState) -> Option<Self> {
        let auth = &state.config.auth;
        if auth.oauth.is_empty() {
            return None;
        }
        match Http::new(auth.oauth_ca_file.as_deref()) {
            Ok(http) => Some(Self { http, all: auth.oauth.iter().cloned().map(Provider::new).collect() }),
            Err(err) => {
                tracing::error!(%err, "external sign in is disabled");
                None
            }
        }
    }

    fn get(&self, name: &str) -> Option<&Provider> {
        self.all.iter().find(|p| p.config.name == name)
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.all.iter().map(|p| p.config.name.as_str())
    }
}

fn providers(service: &Svc) -> Result<&Providers, AuthError> {
    service.oauth.as_ref().ok_or_else(AuthError::provider_disabled)
}

fn provider<'a>(providers: &'a Providers, name: &str) -> Result<&'a Provider, AuthError> {
    providers.get(name).ok_or_else(AuthError::provider_disabled)
}

/// Provider failures are logged in full and reported without detail.
fn failed(err: ProviderError) -> AuthError {
    tracing::warn!(%err, "identity provider rejected the sign in");
    AuthError::bad_oauth_callback()
}

fn redirect_uri(state: &AppState) -> String {
    format!("{}/auth/v1/callback", state.config.external_url)
}

#[derive(Deserialize)]
pub struct AuthorizeQuery {
    provider: Option<String>,
    redirect_to: Option<String>,
    scopes: Option<String>,
    code_challenge: Option<String>,
    code_challenge_method: Option<String>,
    link_ticket: Option<String>,
    #[serde(flatten)]
    other: HashMap<String, String>,
}

/// Values of a new row in `auth.oauth_state`.
struct Request<'a> {
    provider: &'a str,
    redirect_to: String,
    scopes: String,
    params: Value,
    challenge: Option<Challenge<'a>>,
}

impl<'a> Request<'a> {
    fn new(state: &AppState, provider: &'a str, query: &'a AuthorizeQuery) -> Result<Self, AuthError> {
        Ok(Self {
            provider,
            redirect_to: redirect::resolve(&state.config.auth, query.redirect_to.as_deref()),
            scopes: query.scopes.clone().unwrap_or_default(),
            params: query
                .other
                .iter()
                .filter(|(key, value)| FORWARDED_PARAMS.contains(&key.as_str()) && value.len() <= 256)
                .map(|(key, value)| (key.clone(), Value::from(value.as_str())))
                .collect::<serde_json::Map<_, _>>()
                .into(),
            challenge: Challenge::parse(query.code_challenge.as_deref(), query.code_challenge_method.as_deref())?,
        })
    }
}

/// Record a round trip and return its `state` value.
async fn remember(
    tx: &deadpool_postgres::Transaction<'_>,
    request: &Request<'_>,
    cookie: Option<&str>,
    link: Option<(Uuid, &str)>,
) -> Result<String, AuthError> {
    let token = crypto::random_token();
    tx.execute("delete from auth.oauth_state where expires_at <= now()", &[]).await?;
    tx.execute(
        "insert into auth.oauth_state (state_hash, provider, cookie_hash, ticket_hash, link_user_id, redirect_to, \
         scopes, code_challenge, code_challenge_method, nonce, pkce_verifier, expires_at, query_params) \
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, now() + make_interval(secs => $12), $13)",
        &[
            &crypto::sha256_hex(&token),
            &request.provider,
            &cookie.map(crypto::sha256_hex),
            &link.map(|(_, ticket)| crypto::sha256_hex(ticket)),
            &link.map(|(user, _)| user),
            &request.redirect_to,
            &request.scopes,
            &request.challenge.as_ref().map(|c| c.challenge),
            &request.challenge.as_ref().map(|c| c.method),
            &crypto::random_token(),
            &crypto::random_token(),
            &STATE_TTL_SECS,
            &request.params,
        ],
    )
    .await?;
    Ok(token)
}

fn cookie_name(state_token: &str) -> String {
    let hash = crypto::sha256_hex(state_token);
    format!("{COOKIE_PREFIX}{}", &hash[..16])
}

fn set_cookie(state: &AppState, name: &str, value: &str, max_age: u32) -> Result<HeaderValue, AuthError> {
    let secure = if state.config.external_url.starts_with("https://") { "; Secure" } else { "" };
    let cookie = format!("{name}={value}; Path=/auth/v1/callback; Max-Age={max_age}; HttpOnly; SameSite=Lax{secure}");
    HeaderValue::from_str(&cookie).map_err(|_| AuthError::internal())
}

fn cookie_of<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find_map(|(key, value)| (key == name).then_some(value))
}

fn found(location: &str) -> Result<Response, AuthError> {
    let location = HeaderValue::from_str(location).map_err(|_| AuthError::validation("Invalid redirect"))?;
    let mut response = StatusCode::FOUND.into_response();
    response.headers_mut().insert(header::LOCATION, location);
    response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

/// `GET /authorize`: send the browser to the provider.
pub async fn authorize(
    State(state): State<AppState>,
    service: Svc,
    Query(query): Query<AuthorizeQuery>,
) -> Result<Response, AuthError> {
    let providers = providers(&service)?;
    let mut client = state.pool.get().await?;
    let tx = begin(&state, &mut client).await?;
    let cookie = crypto::random_token();

    // Either a fresh sign in, or the second leg of linking, which is where the
    // cookie can finally be given to the browser.
    let (state_token, name) = if let Some(ticket) = &query.link_ticket {
        let token = crypto::random_token();
        let row = tx
            .query_opt(
                "update auth.oauth_state set ticket_hash = null, cookie_hash = $2, state_hash = $3 \
                 where ticket_hash = $1 and expires_at > now() returning provider",
                &[&crypto::sha256_hex(ticket), &crypto::sha256_hex(&cookie), &crypto::sha256_hex(&token)],
            )
            .await?
            .ok_or_else(AuthError::flow_state_not_found)?;
        (token, row.get::<_, String>(0))
    } else {
        let name = query.provider.clone().unwrap_or_default();
        provider(providers, &name)?;
        let request = Request::new(&state, &name, &query)?;
        (remember(&tx, &request, Some(&cookie), None).await?, name)
    };
    let provider = provider(providers, &name)?;
    let row = tx
        .query_one(
            "select nonce, pkce_verifier, scopes, query_params from auth.oauth_state where state_hash = $1",
            &[&crypto::sha256_hex(&state_token)],
        )
        .await?;
    let (nonce, verifier, extra): (String, String, String) = (row.get(0), row.get(1), row.get(2));
    let params: Value = row.get(3);
    tx.commit().await?;

    let endpoint = provider.authorize_endpoint(&providers.http).await.map_err(failed)?;
    let mut url = url::Url::parse(&endpoint).map_err(|_| AuthError::internal())?;
    let mut scopes: Vec<&str> = provider.default_scopes().to_vec();
    let requested = provider.config.scopes.iter().map(String::as_str).chain(extra.split([' ', ',']));
    for scope in requested.filter(|s| !s.is_empty()) {
        if !scopes.contains(&scope) {
            scopes.push(scope);
        }
    }
    url.query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", provider.client_id())
        .append_pair("redirect_uri", &redirect_uri(&state))
        .append_pair("scope", &scopes.join(" "))
        .append_pair("state", &state_token)
        .append_pair("code_challenge", &pkce_challenge(&verifier))
        .append_pair("code_challenge_method", "S256");
    if provider.config.issuer.is_some() {
        url.query_pairs_mut().append_pair("nonce", &nonce);
    }
    for (key, value) in params.as_object().into_iter().flatten() {
        url.query_pairs_mut().extend_pairs(value.as_str().map(|v| (key, v)));
    }
    let mut response = found(url.as_str())?;
    let cookie = set_cookie(&state, &cookie_name(&state_token), &cookie, 600)?;
    response.headers_mut().append(header::SET_COOKIE, cookie);
    Ok(response)
}

fn pkce_challenge(verifier: &str) -> String {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use sha2::{Digest, Sha256};
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

/// `GET /user/identities/authorize`: start linking a provider to this account.
pub async fn link_authorize(
    State(state): State<AppState>,
    service: Svc,
    Query(query): Query<AuthorizeQuery>,
    headers: HeaderMap,
) -> Result<Json<Value>, AuthError> {
    let providers = providers(&service)?;
    let (user_id, session_id) = identity(&caller(&state, &headers)?)?;
    let name = query.provider.clone().unwrap_or_default();
    provider(providers, &name)?;
    let request = Request::new(&state, &name, &query)?;
    let mut client = state.pool.get().await?;
    let tx = begin(&state, &mut client).await?;
    users::lock(&tx, user_id).await?;
    require_session(&tx, user_id, session_id).await?;
    if mfa::needs_second_factor(&tx, user_id, session_id).await? {
        return Err(AuthError::insufficient_aal());
    }
    let ticket = crypto::random_token();
    remember(&tx, &request, None, Some((user_id, &ticket))).await?;
    tx.commit().await?;
    let url = format!("{}/auth/v1/authorize?link_ticket={ticket}", state.config.external_url);
    Ok(Json(json!({ "url": url })))
}

#[derive(Deserialize)]
pub struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

/// The stored side of a round trip.
struct Pending {
    provider: String,
    redirect_to: String,
    link_user: Option<Uuid>,
    challenge: Option<(String, String)>,
    nonce: String,
    verifier: String,
}

/// Take the state: it is spent by this call whatever happens next.
async fn take(state: &AppState, headers: &HeaderMap, token: &str) -> Result<Pending, AuthError> {
    let cookie = cookie_of(headers, &cookie_name(token)).ok_or_else(AuthError::bad_oauth_state)?;
    let mut client = state.pool.get().await?;
    let tx = begin(state, &mut client).await?;
    let row = tx
        .query_opt(
            "delete from auth.oauth_state where state_hash = $1 and cookie_hash = $2 and expires_at > now() \
             returning provider, redirect_to, link_user_id, code_challenge, code_challenge_method, nonce, \
             pkce_verifier",
            &[&crypto::sha256_hex(token), &crypto::sha256_hex(cookie)],
        )
        .await?
        .ok_or_else(AuthError::bad_oauth_state)?;
    let challenge: Option<String> = row.get(3);
    let pending = Pending {
        provider: row.get(0),
        redirect_to: row.get(1),
        link_user: row.get(2),
        challenge: challenge.zip(row.get(4)),
        nonce: row.get(5),
        verifier: row.get(6),
    };
    tx.commit().await?;
    Ok(pending)
}

/// `GET /callback`: the provider sends the browser back. Failures after the
/// state is accepted are reported to the application, not shown here.
pub async fn callback(
    State(state): State<AppState>,
    service: Svc,
    Query(query): Query<CallbackQuery>,
    headers: HeaderMap,
) -> Result<Response, AuthError> {
    let providers = providers(&service)?;
    let token = query.state.as_deref().ok_or_else(AuthError::bad_oauth_state)?;
    let pending = take(&state, &headers, token).await?;
    let location = match finish(&state, providers, &pending, &query, &headers).await {
        Ok(location) => location,
        Err(err) => with_error(&pending, &err),
    };
    let mut response = found(&location)?;
    response.headers_mut().append(header::SET_COOKIE, set_cookie(&state, &cookie_name(token), "", 0)?);
    Ok(response)
}

fn with_error(pending: &Pending, err: &AuthError) -> String {
    let params = form_urlencoded::Serializer::new(String::new())
        .append_pair("error", "access_denied")
        .append_pair("error_code", err.code())
        .append_pair("error_description", err.message())
        .finish();
    let base = pending.redirect_to.split('#').next().unwrap_or_default();
    // PKCE clients read the query, implicit ones the fragment.
    if pending.challenge.is_some() {
        let separator = if base.contains('?') { '&' } else { '?' };
        format!("{base}{separator}{params}#{params}")
    } else {
        format!("{base}#{params}")
    }
}

async fn finish(
    state: &AppState,
    providers: &Providers,
    pending: &Pending,
    query: &CallbackQuery,
    headers: &HeaderMap,
) -> Result<String, AuthError> {
    if query.error.is_some() {
        return Err(AuthError::bad_oauth_callback());
    }
    let code = query.code.as_deref().ok_or_else(AuthError::bad_oauth_callback)?;
    let provider = provider(providers, &pending.provider)?;
    // No transaction is open while talking to the provider.
    let (profile, tokens) = provider
        .exchange(&providers.http, code, &redirect_uri(state), &pending.verifier, &pending.nonce)
        .await
        .map_err(failed)?;

    let mut client = state.pool.get().await?;
    let tx = begin(state, &mut client).await?;
    let user = match pending.link_user {
        Some(user) => {
            linking::link(state, &tx, user, &pending.provider, &profile).await?;
            user
        }
        None => linking::sign_in(state, &tx, &pending.provider, &profile).await?,
    };
    let base = pending.redirect_to.split('#').next().unwrap_or_default();
    let location = if let Some((challenge, method)) = &pending.challenge {
        let flow = Uuid::new_v4();
        let sealed = seal_tokens(state, flow, &tokens)?;
        tx.execute(
            "insert into auth.flow_state (id, user_id, code_challenge, code_challenge_method, \
             authentication_method, provider_tokens) values ($1, $2, $3, $4, 'oauth', $5)",
            &[&flow, &user, challenge, method, &sealed],
        )
        .await?;
        let auth_code = links::issue_auth_code(&tx, flow).await?;
        let separator = if base.contains('?') { '&' } else { '?' };
        format!("{base}{separator}code={auth_code}")
    } else {
        let session = session::create(state, &tx, user, "oauth", headers).await?;
        let mut params = form_urlencoded::Serializer::new(String::new());
        for key in ["access_token", "token_type", "expires_in", "expires_at", "refresh_token"] {
            match &session[key] {
                Value::String(text) => params.append_pair(key, text),
                other => params.append_pair(key, &other.to_string()),
            };
        }
        params.append_pair("provider_token", &tokens.access_token);
        if let Some(refresh) = &tokens.refresh_token {
            params.append_pair("provider_refresh_token", refresh);
        }
        format!("{base}#{}", params.finish())
    };
    tx.commit().await?;
    Ok(location)
}

fn seal_tokens(state: &AppState, flow: Uuid, tokens: &Tokens) -> Result<Vec<u8>, AuthError> {
    let plain = serde_json::to_vec(tokens).map_err(|_| AuthError::internal())?;
    crypto::seal(&state.config.jwt_secret, TOKENS_LABEL, &flow.to_string(), &plain).map_err(|_| AuthError::internal())
}

/// Add the provider's tokens to a session obtained by exchanging a PKCE code.
pub fn attach_tokens(state: &AppState, flow: Uuid, sealed: &[u8], session: &mut Value) -> Result<(), AuthError> {
    let tokens = crypto::open(&state.config.jwt_secret, TOKENS_LABEL, &flow.to_string(), sealed)
        .and_then(|plain| serde_json::from_slice::<Tokens>(&plain).ok())
        .ok_or_else(AuthError::internal)?;
    session["provider_token"] = tokens.access_token.into();
    if let Some(refresh) = tokens.refresh_token {
        session["provider_refresh_token"] = refresh.into();
    }
    Ok(())
}

/// `grant_type=id_token`: sign in with a token a native SDK obtained.
pub async fn id_token_grant(
    state: &AppState,
    service: &Svc,
    headers: &HeaderMap,
    name: &str,
    id_token: &str,
    nonce: Option<&str>,
) -> Result<Json<Value>, AuthError> {
    let providers = providers(service)?;
    let provider = provider(providers, name)?;
    let profile = provider
        .verify_id_token(&providers.http, id_token, Nonce::HashOf(nonce.filter(|n| !n.is_empty())))
        .await
        .map_err(|err| {
            tracing::warn!(%err, "ID token refused");
            AuthError::bad_id_token()
        })?;
    let mut client = state.pool.get().await?;
    let tx = begin(state, &mut client).await?;
    let user = linking::sign_in(state, &tx, name, &profile).await?;
    let session = session::create(state, &tx, user, "oauth", headers).await?;
    tx.commit().await?;
    Ok(Json(session))
}

/// `DELETE /user/identities/{id}`.
pub async fn unlink(
    State(state): State<AppState>,
    Path(identity_id): Path<Uuid>,
    headers: HeaderMap,
    _body: Bytes,
) -> Result<Json<Value>, AuthError> {
    let (user_id, session_id) = identity(&caller(&state, &headers)?)?;
    let mut client = state.pool.get().await?;
    let tx = begin(&state, &mut client).await?;
    users::lock(&tx, user_id).await?;
    require_session(&tx, user_id, session_id).await?;
    if mfa::needs_second_factor(&tx, user_id, session_id).await? {
        return Err(AuthError::insufficient_aal());
    }
    linking::unlink(&tx, user_id, identity_id).await?;
    tx.commit().await?;
    Ok(Json(json!({})))
}
