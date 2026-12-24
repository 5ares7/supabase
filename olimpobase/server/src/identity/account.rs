//! The signed in user's own account: `/user` and `/logout`.

use axum::{
    Json,
    body::Bytes,
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
};
use deadpool_postgres::Transaction;
use serde::Deserialize;
use serde_json::{Map, Value};
use uuid::Uuid;

use super::{
    Svc, begin, body, caller, email_change,
    email_flows::{RedirectQuery, deliver},
    error::AuthError,
    links::{self, Challenge, Kind},
    mfa, phone, session, users, validate,
};
use crate::{AppState, auth::AuthContext};

/// A verified token's user and session ids. A token without them (an API key)
/// does not identify a signed in user.
pub(super) fn identity(auth: &AuthContext) -> Result<(Uuid, Uuid), AuthError> {
    let claim = |name| auth.claim(name).and_then(|v| Uuid::parse_str(v).ok());
    claim("sub").zip(claim("session_id")).ok_or_else(AuthError::bad_jwt)
}

/// Upstream asks for a fresh proof only when the session is older than this.
const RECENT_SIGN_IN_SECS: f64 = 24.0 * 3600.0;

/// Prove, with the emailed code, that the password change comes from the owner
/// of the mailbox and not just from whoever holds the session.
async fn reauthenticated(
    state: &AppState,
    tx: &Transaction<'_>,
    user: Uuid,
    session: Uuid,
    nonce: Option<&str>,
) -> Result<bool, AuthError> {
    if let Some(nonce) = nonce.filter(|n| !n.is_empty()) {
        return Ok(links::consume_user_code(state, tx, user, Kind::Reauthentication, nonce.trim()).await?.is_some());
    }
    if state.config.auth.require_reauthentication {
        let recent = tx
            .query_opt(
                "select 1 from auth.sessions where id = $1 and created_at > now() - make_interval(secs => $2)",
                &[&session, &RECENT_SIGN_IN_SECS],
            )
            .await?;
        if recent.is_none() {
            return Err(AuthError::reauthentication_needed());
        }
    }
    Ok(true)
}

/// `GET /reauthenticate`: email a code for the next password change.
pub async fn reauthenticate(
    State(state): State<AppState>,
    service: Svc,
    headers: HeaderMap,
) -> Result<Json<Value>, AuthError> {
    let (user_id, session_id) = identity(&caller(&state, &headers)?)?;
    let mailer = service.mailer.as_ref().ok_or_else(AuthError::email_provider_disabled)?;
    let mut client = state.pool.get().await?;
    let tx = begin(&state, &mut client).await?;
    if links::cooling_down(&tx, user_id, Kind::Reauthentication).await? {
        return Err(AuthError::rate_limited());
    }
    users::lock(&tx, user_id).await?;
    let user = require_session(&tx, user_id, session_id).await?;
    let email = user
        .email
        .filter(|_| user.confirmed)
        .ok_or_else(|| AuthError::validation("Reauthentication requires a confirmed email"))?;
    let issued = links::issue(&state, &tx, user_id, Kind::Reauthentication, &email, None).await?;
    tx.commit().await?;
    mailer.send_code(&email, &issued);
    Ok(Json(serde_json::json!({})))
}

pub(super) async fn require_session(tx: &Transaction<'_>, user: Uuid, session: Uuid) -> Result<users::User, AuthError> {
    let live = tx
        .query_opt("select 1 from auth.sessions where id = $1 and user_id = $2 for update", &[&session, &user])
        .await?;
    if live.is_none() {
        return Err(AuthError::session_not_found());
    }
    let user = users::by_id(tx, user).await?.ok_or_else(AuthError::user_not_found)?;
    if user.banned {
        return Err(AuthError::user_banned());
    }
    Ok(user)
}

pub async fn get_user(State(state): State<AppState>, headers: HeaderMap) -> Result<Json<Value>, AuthError> {
    let (user, session) = identity(&caller(&state, &headers)?)?;
    let mut client = state.pool.get().await?;
    let tx = begin(&state, &mut client).await?;
    require_session(&tx, user, session).await?;
    let user = users::to_json(&tx, user).await?;
    tx.commit().await?;
    Ok(Json(user))
}

#[derive(Deserialize)]
pub struct UpdateUser {
    email: Option<String>,
    phone: Option<String>,
    password: Option<String>,
    data: Option<Value>,
    nonce: Option<String>,
    code_challenge: Option<String>,
    code_challenge_method: Option<String>,
}

pub async fn update_user(
    State(state): State<AppState>,
    service: Svc,
    Query(query): Query<RedirectQuery>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Json<Value>, AuthError> {
    let (user_id, session_id) = identity(&caller(&state, &headers)?)?;
    let input: UpdateUser = body(&bytes)?;
    let number = input.phone.filter(|p| !p.is_empty()).map(|p| validate::phone(&p)).transpose()?;
    let data = validate::metadata(input.data)?;
    let email = input.email.map(|e| validate::email(&e)).transpose()?;
    let challenge = Challenge::parse(input.code_challenge.as_deref(), input.code_challenge_method.as_deref())?;
    let auth = &state.config.auth;

    let mut client = state.pool.get().await?;
    // Check the session before spending CPU on the new password.
    let tx = begin(&state, &mut client).await?;
    let current = require_session(&tx, user_id, session_id).await?;
    tx.commit().await?;

    let hash = match input.password {
        Some(password) => {
            validate::password(&password, auth.password_min_length)?;
            if current.password_hash.is_some() && service.hasher.verify(&password, current.password_hash).await? {
                return Err(AuthError::same_password());
            }
            Some(service.hasher.hash(&password).await?)
        }
        None => None,
    };

    let tx = begin(&state, &mut client).await?;
    // Claim the send slot before any row lock: the user's row must not be
    // held while waiting for it.
    let changes_email = email.as_deref().is_some_and(|e| current.email.as_deref() != Some(e));
    if changes_email && !auth.autoconfirm && links::cooling_down(&tx, user_id, Kind::EmailChange).await? {
        return Err(AuthError::rate_limited());
    }
    let changes_phone = number.as_deref().is_some_and(|p| current.phone.as_deref() != Some(p));
    if changes_phone && !auth.sms_autoconfirm && links::cooling_down(&tx, user_id, Kind::PhoneChange).await? {
        return Err(AuthError::rate_limited());
    }
    // The user's row before the session's, the order every flow follows.
    users::lock(&tx, user_id).await?;
    let user = require_session(&tx, user_id, session_id).await?;
    let new_email = email.filter(|e| user.email.as_deref() != Some(e));
    // Whoever only holds the first factor must not be able to take over the
    // credentials of an account protected by two.
    let new_phone = number.filter(|p| user.phone.as_deref() != Some(p));
    if (hash.is_some() || new_email.is_some() || new_phone.is_some())
        && mfa::needs_second_factor(&tx, user_id, session_id).await?
    {
        return Err(AuthError::insufficient_aal());
    }
    if hash.is_some() && !reauthenticated(&state, &tx, user_id, session_id, input.nonce.as_deref()).await? {
        // Keeps the failed attempt on record.
        tx.commit().await?;
        return Err(AuthError::reauthentication_not_valid());
    }
    users::merge_metadata(&tx, user_id, &Map::new(), &data).await?;
    if let Some(hash) = hash {
        tx.execute(
            "update auth.users set encrypted_password = $2, updated_at = now() where id = $1",
            &[&user_id, &hash],
        )
        .await?;
        session::revoke_all(&tx, user_id, Some(session_id)).await?;
        users::audit(&tx, "user_updated_password", user_id).await?;
    }
    let mut mail = Vec::new();
    let mut notice = None;
    if let Some(new_email) = new_email {
        if users::by_email(&tx, &new_email).await?.is_some() {
            return Err(AuthError::email_exists());
        }
        if auth.autoconfirm {
            email_change::apply(&tx, user_id, &new_email).await?;
        } else {
            let mailer = service.mailer.as_ref().ok_or_else(AuthError::email_provider_disabled)?;
            email_change::set_target(&tx, user_id, &new_email).await?;
            let pending = email_change::issue(&state, &tx, user_id, challenge.as_ref()).await?;
            mail = pending.into_iter().map(|(to, issued)| (mailer, to, issued)).collect();
            // Without its own approval step, the old address is only told.
            if !auth.secure_email_change {
                notice = user.email.as_deref().map(|old| (mailer, old.to_owned()));
            }
        }
    }
    let message = match new_phone {
        Some(number) => phone::change(&state, &service, &tx, user_id, &number).await?,
        None => None,
    };
    let reply = users::to_json(&tx, user_id).await?;
    tx.commit().await?;
    if let Some(message) = message {
        phone::deliver(&state, &service, message).await?;
    }
    for (mailer, to, issued) in mail {
        deliver(&state, mailer, &to, &issued, query.redirect_to.as_deref());
    }
    if let Some((mailer, old)) = notice {
        mailer.send_email_change_notice(&old);
    }
    Ok(Json(reply))
}

#[derive(Deserialize)]
pub struct LogoutQuery {
    scope: Option<String>,
}

pub async fn logout(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<LogoutQuery>,
) -> Result<StatusCode, AuthError> {
    let (user, session) = identity(&caller(&state, &headers)?)?;
    let mut client = state.pool.get().await?;
    let tx = begin(&state, &mut client).await?;
    require_session(&tx, user, session).await?;
    match query.scope.as_deref() {
        None | Some("" | "global") => session::revoke_all(&tx, user, None).await?,
        Some("local") => session::revoke(&tx, session).await?,
        Some("others") => session::revoke_all(&tx, user, Some(session)).await?,
        Some(_) => return Err(AuthError::validation("Unsupported logout scope")),
    }
    users::audit(&tx, "logout", user).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}
