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
    Svc, begin, body, caller,
    email_flows::{RedirectQuery, deliver},
    error::AuthError,
    links::{self, Challenge, Kind},
    session, users, validate,
};
use crate::{AppState, auth::AuthContext};

/// A verified token's user and session ids. A token without them (an API key)
/// does not identify a signed in user.
fn identity(auth: &AuthContext) -> Result<(Uuid, Uuid), AuthError> {
    let claim = |name| auth.claim(name).and_then(|v| Uuid::parse_str(v).ok());
    claim("sub").zip(claim("session_id")).ok_or_else(AuthError::bad_jwt)
}

/// Access tokens outlive logout, so the session row is what counts.
async fn require_session(tx: &Transaction<'_>, user: Uuid, session: Uuid) -> Result<users::User, AuthError> {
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
    if input.phone.is_some_and(|p| !p.is_empty()) {
        return Err(AuthError::phone_provider_disabled());
    }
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
    let user = require_session(&tx, user_id, session_id).await?;
    let new_email = email.filter(|e| user.email.as_deref() != Some(e));
    // Claim the send slot before the first write: the user's row must not be
    // held while waiting for it.
    if new_email.is_some() && !auth.autoconfirm && links::cooling_down(&tx, user_id, Kind::EmailChange).await? {
        return Err(AuthError::rate_limited());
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
    let mut mail = None;
    if let Some(new_email) = new_email {
        if users::by_email(&tx, &new_email).await?.is_some() {
            return Err(AuthError::email_exists());
        }
        if auth.autoconfirm {
            tx.execute(
                "update auth.users set email = $2, email_confirmed_at = now(), is_anonymous = false, \
                 updated_at = now() where id = $1",
                &[&user_id, &new_email],
            )
            .await?;
            users::set_identity(&tx, user_id, &new_email).await?;
        } else {
            let mailer = service.mailer.as_ref().ok_or_else(AuthError::email_provider_disabled)?;
            tx.execute("update auth.users set email_change = $2 where id = $1", &[&user_id, &new_email]).await?;
            let issued = links::issue(&state, &tx, user_id, Kind::EmailChange, &new_email, challenge.as_ref()).await?;
            mail = Some((mailer, new_email, issued));
        }
    }
    let reply = users::to_json(&tx, user_id).await?;
    tx.commit().await?;
    if let Some((mailer, to, issued)) = mail {
        deliver(&state, mailer, &to, &issued, query.redirect_to.as_deref());
        if let Some(old) = &user.email {
            mailer.send_email_change_notice(old);
        }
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
