//! `POST /token`: the password, refresh token and PKCE grants.

use axum::{
    Json,
    body::Bytes,
    extract::{Query, State},
    http::HeaderMap,
};
use serde::Deserialize;
use serde_json::Value;

use super::{Svc, begin, body, error::AuthError, links, oauth, password, session, users, validate};
use crate::AppState;

#[derive(Deserialize)]
pub struct GrantQuery {
    grant_type: Option<String>,
}

#[derive(Default, Deserialize)]
pub struct Grant {
    email: Option<String>,
    phone: Option<String>,
    password: Option<String>,
    refresh_token: Option<String>,
    provider: Option<String>,
    id_token: Option<String>,
    nonce: Option<String>,
    auth_code: Option<String>,
    code_verifier: Option<String>,
}

pub async fn token(
    State(state): State<AppState>,
    service: Svc,
    Query(query): Query<GrantQuery>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Json<Value>, AuthError> {
    let input: Grant = body(&bytes)?;
    match query.grant_type.as_deref() {
        Some("password") => with_password(&state, &service, &headers, input).await,
        Some("refresh_token") => refresh(&state, input).await,
        Some("pkce") => pkce(&state, &headers, input).await,
        Some("id_token") if service.oauth.is_some() => {
            let (Some(provider), Some(token)) = (input.provider, input.id_token) else {
                return Err(AuthError::validation("provider and id_token are required"));
            };
            oauth::id_token_grant(&state, &service, &headers, &provider, &token, input.nonce.as_deref()).await
        }
        Some("id_token" | "web3") => Err(AuthError::provider_disabled()),
        _ => Err(AuthError::validation("Unsupported grant_type")),
    }
}

async fn with_password(
    state: &AppState,
    service: &Svc,
    headers: &HeaderMap,
    input: Grant,
) -> Result<Json<Value>, AuthError> {
    let number = input.phone.filter(|p| !p.is_empty());
    if number.is_some() && service.sms.is_none() {
        return Err(AuthError::phone_provider_disabled());
    }
    let (Some(login), Some(password)) = (number.clone().or(input.email), input.password) else {
        return Err(AuthError::validation("email or phone, and password are required"));
    };
    if password.len() > validate::MAX_PASSWORD_BYTES {
        return Err(AuthError::invalid_credentials());
    }
    let user = {
        let mut client = state.pool.get().await?;
        let tx = begin(state, &mut client).await?;
        let user = match &number {
            Some(_) => match validate::phone(&login) {
                Ok(phone) => users::by_phone(&tx, &phone).await?,
                Err(_) => None,
            },
            None => match validate::email(&login) {
                Ok(email) => users::by_email(&tx, &email).await?,
                Err(_) => None,
            },
        };
        tx.commit().await?;
        user
    };
    // Verified with no connection held, and with a dummy hash for unknown users.
    let valid = service.hasher.verify(&password, user.as_ref().and_then(|u| u.password_hash.clone())).await?;
    let Some(user) = user.filter(|_| valid) else {
        return Err(AuthError::invalid_credentials());
    };
    // Reported only to someone who knows the password.
    if user.banned {
        return Err(AuthError::user_banned());
    }
    if number.is_some() && !user.phone_confirmed {
        return Err(AuthError::phone_not_confirmed());
    }
    if number.is_none() && !user.confirmed {
        return Err(AuthError::email_not_confirmed());
    }
    // Upgrade an imported hash now, the only time the password is known.
    let upgrade = match user.password_hash.as_deref() {
        Some(old) if password::needs_rehash(old) => Some((old.to_owned(), service.hasher.hash(&password).await?)),
        _ => None,
    };
    let mut client = state.pool.get().await?;
    let tx = begin(state, &mut client).await?;
    if let Some((old, new)) = upgrade {
        // Only over the hash that was verified, never over a newer password.
        tx.execute(
            "update auth.users set encrypted_password = $3 where id = $1 and encrypted_password = $2",
            &[&user.id, &old, &new],
        )
        .await?;
    }
    let session = session::create(state, &tx, user.id, "password", headers).await?;
    tx.commit().await?;
    Ok(Json(session))
}

async fn refresh(state: &AppState, input: Grant) -> Result<Json<Value>, AuthError> {
    let token = input.refresh_token.filter(|t| !t.is_empty()).ok_or_else(AuthError::refresh_token_not_found)?;
    let mut client = state.pool.get().await?;
    let tx = begin(state, &mut client).await?;
    let outcome = session::refresh(state, &tx, &token).await?;
    // Committed for refusals too: they may have revoked the session.
    tx.commit().await?;
    outcome.map(Json)
}

async fn pkce(state: &AppState, headers: &HeaderMap, input: Grant) -> Result<Json<Value>, AuthError> {
    let (Some(code), Some(verifier)) = (input.auth_code, input.code_verifier) else {
        return Err(AuthError::validation("auth_code and code_verifier are required"));
    };
    let mut client = state.pool.get().await?;
    let tx = begin(state, &mut client).await?;
    let redeemed = links::redeem_auth_code(&tx, &code, &verifier).await?;
    let user_id = redeemed.user;
    let user = users::by_id(&tx, user_id).await?.ok_or_else(AuthError::flow_state_not_found)?;
    if user.banned {
        return Err(AuthError::user_banned());
    }
    let mut session = session::create(state, &tx, user_id, &redeemed.method, headers).await?;
    if let Some(sealed) = &redeemed.provider_tokens {
        oauth::attach_tokens(state, redeemed.flow, sealed, &mut session)?;
    }
    tx.commit().await?;
    Ok(Json(session))
}
