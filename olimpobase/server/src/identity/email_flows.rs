//! Passwordless sign in, recovery, resend and verification of emailed tokens.
//!
//! `otp`, `recover` and `resend` answer `200 {}` whether or not the account
//! exists, so they cannot be used to discover registered addresses.

use axum::{
    Json,
    body::Bytes,
    extract::{Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::{
    Svc, begin, body,
    email_change::{self, Outcome},
    error::AuthError,
    links::{self, Challenge, Consumed, Issued, Kind},
    mail::Mailer,
    phone, redirect, session, users, validate,
};
use crate::{AppState, auth::ROLE_AUTHENTICATED};

#[derive(Deserialize)]
pub struct RedirectQuery {
    pub redirect_to: Option<String>,
}

/// The verification link for a token, with a validated redirect target.
pub fn action_link(state: &AppState, issued: &Issued, redirect_to: Option<&str>) -> String {
    let query = form_urlencoded::Serializer::new(String::new())
        .append_pair("token", &issued.token)
        .append_pair("type", issued.kind.link_type())
        .append_pair("redirect_to", &redirect::resolve(&state.config.auth, redirect_to))
        .finish();
    format!("{}/auth/v1/verify?{query}", state.config.external_url)
}

/// Email a freshly committed token.
pub fn deliver(state: &AppState, mailer: &Mailer, to: &str, issued: &Issued, redirect_to: Option<&str>) {
    mailer.send_token(to, issued, &action_link(state, issued, redirect_to));
}

#[derive(Deserialize)]
pub struct EmailRequest {
    email: Option<String>,
    phone: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
    data: Option<Value>,
    create_user: Option<bool>,
    code_challenge: Option<String>,
    code_challenge_method: Option<String>,
}

enum Purpose {
    SignIn { create: bool },
    Recovery,
    Resend(Kind),
}

pub async fn otp(
    State(state): State<AppState>,
    service: Svc,
    Query(query): Query<RedirectQuery>,
    bytes: Bytes,
) -> Result<Json<Value>, AuthError> {
    let input: EmailRequest = body(&bytes)?;
    let create = input.create_user.unwrap_or(true);
    send(&state, &service, &query, input, Purpose::SignIn { create }).await
}

pub async fn recover(
    State(state): State<AppState>,
    service: Svc,
    Query(query): Query<RedirectQuery>,
    bytes: Bytes,
) -> Result<Json<Value>, AuthError> {
    send(&state, &service, &query, body(&bytes)?, Purpose::Recovery).await
}

pub async fn resend(
    State(state): State<AppState>,
    service: Svc,
    Query(query): Query<RedirectQuery>,
    bytes: Bytes,
) -> Result<Json<Value>, AuthError> {
    let input: EmailRequest = body(&bytes)?;
    let kind = match input.kind.as_deref() {
        Some("signup") => Kind::Confirmation,
        Some("email_change") => Kind::EmailChange,
        Some(kind @ ("sms" | "phone_change")) => {
            let number = input.phone.as_deref().unwrap_or_default();
            let wanted = if kind == "sms" { phone::Send::Signup } else { phone::Send::Change };
            return phone::send(&state, &service, number, Map::new(), wanted).await;
        }
        _ => return Err(AuthError::validation("Unsupported resend type")),
    };
    send(&state, &service, &query, input, Purpose::Resend(kind)).await
}

async fn send(
    state: &AppState,
    service: &Svc,
    query: &RedirectQuery,
    input: EmailRequest,
    purpose: Purpose,
) -> Result<Json<Value>, AuthError> {
    if let Some(number) = input.phone.as_deref().filter(|p| !p.is_empty()) {
        let Purpose::SignIn { create } = purpose else {
            return Err(AuthError::validation("Unsupported request for a phone number"));
        };
        let data = validate::metadata(input.data)?;
        return phone::send(state, service, number, data, phone::Send::SignIn { create }).await;
    }
    let email = validate::email(input.email.as_deref().unwrap_or_default())?;
    let mailer = service.mailer.as_ref().ok_or_else(AuthError::email_provider_disabled)?;
    let challenge = Challenge::parse(input.code_challenge.as_deref(), input.code_challenge_method.as_deref())?;
    let data = validate::metadata(input.data)?;

    let mut client = state.pool.get().await?;
    let tx = begin(state, &mut client).await?;
    // Whom to write to and at which address, if anyone.
    let target = match purpose {
        Purpose::SignIn { create } => match users::by_email(&tx, &email).await? {
            Some(user) => Some((user.id, Kind::Magiclink, email.clone())),
            None if create && !state.config.auth.disable_signup => {
                let new = users::NewUser {
                    email: Some(&email),
                    password_hash: None,
                    confirmed: false,
                    user_metadata: &data,
                    app_metadata: Map::new(),
                    role: ROLE_AUTHENTICATED,
                };
                match users::create(&tx, new).await {
                    Ok(id) => Some((id, Kind::Magiclink, email.clone())),
                    // A concurrent request created the account and sends the mail.
                    Err(e) if e.code() == "email_exists" => return Ok(Json(json!({}))),
                    Err(e) => return Err(e),
                }
            }
            None => None,
        },
        Purpose::Recovery => users::by_email(&tx, &email).await?.map(|u| (u.id, Kind::Recovery, email.clone())),
        // The client names the current address.
        Purpose::Resend(Kind::EmailChange) => {
            let pending = match users::by_email(&tx, &email).await? {
                Some(user) if !links::cooling_down(&tx, user.id, Kind::EmailChange).await? => {
                    email_change::issue(state, &tx, user.id, challenge.as_ref()).await?
                }
                _ => Vec::new(),
            };
            tx.commit().await?;
            for (to, issued) in &pending {
                deliver(state, mailer, to, issued, query.redirect_to.as_deref());
            }
            return Ok(Json(json!({})));
        }
        Purpose::Resend(kind) => {
            users::by_email(&tx, &email).await?.filter(|u| !u.confirmed).map(|u| (u.id, kind, email.clone()))
        }
    };
    let issued = match target {
        Some((user, kind, to)) if !links::cooling_down(&tx, user, kind).await? => {
            Some((links::issue(state, &tx, user, kind, &to, challenge.as_ref()).await?, to))
        }
        _ => None,
    };
    tx.commit().await?;
    if let Some((issued, to)) = issued {
        deliver(state, mailer, &to, &issued, query.redirect_to.as_deref());
    }
    Ok(Json(json!({})))
}

/// Apply what proving control of the mailbox entitles the user to.
async fn apply(
    state: &AppState,
    tx: &deadpool_postgres::Transaction<'_>,
    token: &Consumed,
) -> Result<Outcome, AuthError> {
    let user = users::by_id(tx, token.user).await?.ok_or_else(AuthError::otp_expired)?;
    if user.banned {
        return Err(AuthError::user_banned());
    }
    let mut outcome = Outcome::Changed;
    if matches!(token.kind, Kind::EmailChange | Kind::EmailChangeCurrent) {
        outcome = email_change::confirm(state, tx, token).await?;
    } else if !user.confirmed {
        // A password chosen before the mailbox was proven by another route
        // may belong to someone who registered this address without owning it.
        let discard_password = token.kind != Kind::Confirmation;
        tx.execute(
            "update auth.users set email_confirmed_at = now(), updated_at = now(), \
             encrypted_password = case when $2 then null else encrypted_password end where id = $1",
            &[&token.user, &discard_password],
        )
        .await?;
    }
    users::audit(tx, "user_verified", token.user).await?;
    Ok(outcome)
}

const AWAITING_OTHER: &str = "Confirmation link accepted. Please proceed to confirm link sent to the other email";

#[derive(Deserialize)]
pub struct Verify {
    #[serde(rename = "type")]
    kind: String,
    token: Option<String>,
    token_hash: Option<String>,
    email: Option<String>,
    phone: Option<String>,
}

pub async fn verify(State(state): State<AppState>, headers: HeaderMap, bytes: Bytes) -> Result<Json<Value>, AuthError> {
    let input: Verify = body(&bytes)?;
    if let Some(number) = input.phone.as_deref().filter(|p| !p.is_empty()) {
        let code = input.token.as_deref().unwrap_or_default();
        return phone::verify(&state, &headers, &input.kind, number, code).await;
    }
    let kinds = Kind::accepted(&input.kind)?;
    let mut client = state.pool.get().await?;
    let tx = begin(&state, &mut client).await?;
    let consumed = match (input.token_hash, input.token, input.email) {
        (Some(hash), _, _) => links::consume_token(&tx, kinds, &hash).await?,
        (None, Some(code), Some(email)) => {
            let email = validate::email(&email)?;
            links::consume_code(&state, &tx, kinds, &email, code.trim()).await?
        }
        _ => return Err(AuthError::validation("Provide token_hash, or token together with email")),
    };
    let Some(consumed) = consumed else {
        // Keeps the failed attempt on record.
        tx.commit().await?;
        return Err(AuthError::otp_expired());
    };
    if apply(&state, &tx, &consumed).await? == Outcome::AwaitingOther {
        tx.commit().await?;
        return Ok(Json(json!({ "msg": AWAITING_OTHER, "code": 200 })));
    }
    let session = session::create(&state, &tx, consumed.user, "otp", &headers).await?;
    tx.commit().await?;
    Ok(Json(session))
}

#[derive(Deserialize)]
pub struct LinkQuery {
    token: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
    redirect_to: Option<String>,
}

/// `GET /verify`: the emailed link. Always answers with a redirect.
pub async fn verify_link(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<LinkQuery>,
) -> Response {
    let target = redirect::resolve(&state.config.auth, query.redirect_to.as_deref());
    match follow(&state, &headers, &query, &target).await {
        Ok(location) => see_other(&location),
        Err(err) => {
            let params = form_urlencoded::Serializer::new(String::new())
                .append_pair("error", "access_denied")
                .append_pair("error_code", err.code())
                .append_pair("error_description", err.message())
                .finish();
            see_other(&with_fragment(&target, &params))
        }
    }
}

async fn follow(state: &AppState, headers: &HeaderMap, query: &LinkQuery, target: &str) -> Result<String, AuthError> {
    let kinds = Kind::accepted(query.kind.as_deref().unwrap_or_default())?;
    let token = query.token.as_deref().ok_or_else(AuthError::otp_expired)?;
    let mut client = state.pool.get().await?;
    let tx = begin(state, &mut client).await?;
    let consumed = links::consume_token(&tx, kinds, token).await?.ok_or_else(AuthError::otp_expired)?;
    if apply(state, &tx, &consumed).await? == Outcome::AwaitingOther {
        tx.commit().await?;
        let message = form_urlencoded::Serializer::new(String::new()).append_pair("message", AWAITING_OTHER).finish();
        return Ok(with_fragment(target, &message));
    }
    let location = if let Some(flow) = consumed.flow {
        let code = links::issue_auth_code(&tx, flow).await?;
        with_query(target, "code", &code)
    } else {
        let session = session::create(state, &tx, consumed.user, "otp", headers).await?;
        let mut params = form_urlencoded::Serializer::new(String::new());
        for name in ["access_token", "expires_at", "expires_in", "refresh_token", "token_type"] {
            let value = &session[name];
            params.append_pair(name, &value.as_str().map_or_else(|| value.to_string(), str::to_owned));
        }
        params.append_pair("type", consumed.kind.link_type());
        with_fragment(target, &params.finish())
    };
    tx.commit().await?;
    Ok(location)
}

fn with_fragment(url: &str, fragment: &str) -> String {
    let base = url.split('#').next().unwrap_or(url);
    format!("{base}#{fragment}")
}

fn with_query(url: &str, name: &str, value: &str) -> String {
    let (base, fragment) = url.split_once('#').map_or((url, None), |(b, f)| (b, Some(f)));
    let separator = if base.contains('?') { '&' } else { '?' };
    let fragment = fragment.map(|f| format!("#{f}")).unwrap_or_default();
    format!("{base}{separator}{name}={value}{fragment}")
}

fn see_other(location: &str) -> Response {
    match HeaderValue::from_str(location) {
        Ok(value) => (StatusCode::SEE_OTHER, [(header::LOCATION, value)]).into_response(),
        Err(_) => AuthError::validation("Invalid redirect URL").into_response(),
    }
}
