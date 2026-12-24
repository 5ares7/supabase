//! Sessions, access tokens and refresh token rotation.
//!
//! A refresh token is single use. Presenting a rotated one again means two
//! parties hold the chain, so the whole session is revoked, except for a short
//! grace period on the immediate parent: browser tabs refresh concurrently.

use std::time::{SystemTime, UNIX_EPOCH};

use axum::http::{HeaderMap, header::USER_AGENT};
use deadpool_postgres::Transaction;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::{error::AuthError, users};
use crate::{AppState, auth, crypto};

/// How long a just rotated token is still honoured.
const REUSE_GRACE_SECS: f64 = 10.0;

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Start a session for a user who just proved control of the account and
/// return the session object. `method` is recorded in the `amr` claim.
pub async fn create(
    state: &AppState,
    tx: &Transaction<'_>,
    user: Uuid,
    method: &str,
    headers: &HeaderMap,
) -> Result<Value, AuthError> {
    let id = Uuid::new_v4();
    let amr = json!([{ "method": method, "timestamp": unix_now() }]);
    let agent: Option<String> =
        headers.get(USER_AGENT).and_then(|v| v.to_str().ok()).map(|v| v.chars().take(256).collect());
    tx.execute(
        "insert into auth.sessions (id, user_id, amr, user_agent) values ($1, $2, $3, $4)",
        &[&id, &user, &amr, &agent],
    )
    .await?;
    tx.execute("update auth.users set last_sign_in_at = now() where id = $1", &[&user]).await?;
    tx.execute("update auth.identities set last_sign_in_at = now() where user_id = $1", &[&user]).await?;
    users::audit(tx, "login", user).await?;
    let refresh = issue_refresh_token(tx, user, id, None).await?;
    response(state, tx, user, id, refresh, method).await
}

async fn issue_refresh_token(
    tx: &Transaction<'_>,
    user: Uuid,
    session: Uuid,
    parent: Option<i64>,
) -> Result<String, AuthError> {
    let token = crypto::random_token();
    tx.execute(
        "insert into auth.refresh_tokens (token_hash, user_id, session_id, parent) values ($1, $2, $3, $4)",
        &[&crypto::sha256_hex(&token), &user, &session, &parent],
    )
    .await?;
    Ok(token)
}

/// Claims the platform itself relies on: the hook may change them, not drop them.
const REQUIRED_CLAIMS: [&str; 9] = ["iss", "aud", "exp", "iat", "sub", "role", "aal", "session_id", "is_anonymous"];

/// Let the project's Postgres function rewrite the claims, with the contract of
/// the upstream `custom_access_token` hook. Any failure refuses the token: one
/// without the expected claims could grant more than intended.
async fn customize(
    tx: &Transaction<'_>,
    function: &str,
    user: Uuid,
    method: &str,
    claims: Map<String, Value>,
) -> Result<Map<String, Value>, AuthError> {
    let event = json!({ "user_id": user, "claims": claims, "authentication_method": method });
    let answer = tx.query_one(&format!("select {function}($1::jsonb)::jsonb"), &[&event]).await.map_err(|err| {
        tracing::error!(?err, function, "the access token hook failed");
        AuthError::hook_failed()
    })?;
    let answer: Option<Value> = answer.get(0);
    let problem = match answer {
        Some(Value::Object(mut answer)) => match (answer.remove("error"), answer.remove("claims")) {
            (Some(error), _) if !error.is_null() => format!("it answered {error}"),
            (_, Some(Value::Object(claims))) => {
                match REQUIRED_CLAIMS.iter().find(|name| claims.get(**name).is_none_or(Value::is_null)) {
                    None => return Ok(claims),
                    Some(name) => format!("it removed the claim {name}"),
                }
            }
            _ => "it returned no claims".into(),
        },
        _ => "it did not return an object".into(),
    };
    tracing::error!(function, problem, "the access token hook was not usable");
    Err(AuthError::hook_failed())
}

/// Sign an access token for a live session and wrap it with the refresh token.
async fn response(
    state: &AppState,
    tx: &Transaction<'_>,
    user_id: Uuid,
    session: Uuid,
    refresh_token: String,
    method: &str,
) -> Result<Value, AuthError> {
    let user = users::to_json(tx, user_id).await?;
    let row = tx.query_one("select aal, amr from auth.sessions where id = $1", &[&session]).await?;
    let (aal, amr): (String, Value) = (row.get(0), row.get(1));
    let now = unix_now();
    let ttl = state.config.auth.access_token_ttl.as_secs();
    let expires_at = now + ttl;

    let mut claims = Map::new();
    for name in ["aud", "role", "email", "phone", "app_metadata", "user_metadata", "is_anonymous"] {
        claims.insert(name.into(), user[name].clone());
    }
    claims.insert("sub".into(), user_id.to_string().into());
    claims.insert("session_id".into(), session.to_string().into());
    claims.insert("aal".into(), aal.into());
    claims.insert("amr".into(), amr);
    claims.insert("iat".into(), now.into());
    claims.insert("exp".into(), expires_at.into());
    claims.insert("iss".into(), format!("{}/auth/v1", state.config.external_url).into());
    if let Some(function) = &state.config.auth.access_token_hook {
        claims = customize(tx, function, user_id, method, claims).await?;
    }
    let access_token = auth::sign_claims(&state.config.jwt_secret, &claims).map_err(|err| {
        tracing::error!(%err, "could not sign access token");
        AuthError::internal()
    })?;

    Ok(json!({
        "access_token": access_token,
        "token_type": "bearer",
        "expires_in": ttl,
        "expires_at": expires_at,
        "refresh_token": refresh_token,
        "user": user,
    }))
}

/// Exchange a refresh token. The caller must commit the transaction for errors
/// too: revocations have to persist.
pub async fn refresh(
    state: &AppState,
    tx: &Transaction<'_>,
    token: &str,
) -> Result<Result<Value, AuthError>, AuthError> {
    let hash = crypto::sha256_hex(token);
    let Some(found) =
        tx.query_opt("select session_id, user_id from auth.refresh_tokens where token_hash = $1", &[&hash]).await?
    else {
        return Ok(Err(AuthError::refresh_token_not_found()));
    };
    let session: Uuid = found.get(0);
    // User before session, like every writer. A shared key lock is enough to
    // order against deletion without queueing behind unrelated updates.
    tx.execute("select 1 from auth.users where id = $1 for key share", &[&found.get::<_, Uuid>(1)]).await?;
    // Every change to a session's tokens serializes on the session row. The
    // token is read only after the lock, to see what a concurrent call did.
    if tx.query_opt("select 1 from auth.sessions where id = $1 for update", &[&session]).await?.is_none() {
        return Ok(Err(AuthError::refresh_token_not_found()));
    }
    let ttl = state.config.auth.refresh_token_ttl.as_secs_f64();
    let Some(row) = tx
        .query_opt(
            "select t.id, t.user_id, t.revoked, \
               coalesce(t.revoked_at > clock_timestamp() - make_interval(secs => $2), false) \
                 and coalesce((select bool_and(not c.revoked) from auth.refresh_tokens c where c.parent = t.id), \
                              false), \
               t.created_at < now() - make_interval(secs => $3) \
             from auth.refresh_tokens t where t.token_hash = $1",
            &[&hash, &REUSE_GRACE_SECS, &ttl],
        )
        .await?
    else {
        return Ok(Err(AuthError::refresh_token_not_found()));
    };
    let (id, user_id): (i64, Uuid) = (row.get(0), row.get(1));
    let (revoked, in_grace, expired): (bool, bool, bool) = (row.get(2), row.get(3), row.get(4));

    if revoked && !in_grace {
        users::audit(tx, "token_reuse_detected", user_id).await?;
        revoke(tx, session).await?;
        return Ok(Err(AuthError::refresh_token_already_used()));
    }
    if expired {
        revoke(tx, session).await?;
        return Ok(Err(AuthError::session_expired()));
    }
    let Some(user) = users::by_id(tx, user_id).await? else {
        return Ok(Err(AuthError::refresh_token_not_found()));
    };
    if user.banned {
        return Ok(Err(AuthError::user_banned()));
    }
    if !revoked {
        tx.execute(
            "update auth.refresh_tokens set revoked = true, revoked_at = clock_timestamp() where id = $1",
            &[&id],
        )
        .await?;
    }
    tx.execute("update auth.sessions set refreshed_at = now(), updated_at = now() where id = $1", &[&session]).await?;
    let next = issue_refresh_token(tx, user_id, session, Some(id)).await?;
    Ok(Ok(response(state, tx, user_id, session, next, "token_refresh").await?))
}

/// Raise a session to `aal2` after a second factor, rotating its refresh token
/// so that the client's copy carries the new level.
pub async fn elevate(
    state: &AppState,
    tx: &Transaction<'_>,
    user: Uuid,
    session: Uuid,
    factor: Uuid,
) -> Result<Value, AuthError> {
    let method = json!([{ "method": "totp", "timestamp": unix_now() }]);
    tx.execute(
        "update auth.sessions set aal = 'aal2', factor_id = $2, updated_at = now(), \
         amr = $3::jsonb || coalesce((select jsonb_agg(e) from jsonb_array_elements(amr) e \
                                     where e->>'method' <> 'totp'), '[]'::jsonb) \
         where id = $1",
        &[&session, &factor, &method],
    )
    .await?;
    let parent = tx
        .query_opt(
            "update auth.refresh_tokens set revoked = true, revoked_at = clock_timestamp() \
             where id = (select max(id) from auth.refresh_tokens where session_id = $1 and not revoked) \
             returning id",
            &[&session],
        )
        .await?
        .map(|row| row.get(0));
    let refresh = issue_refresh_token(tx, user, session, parent).await?;
    response(state, tx, user, session, refresh, "totp").await
}

/// Lower every session that a removed factor had raised.
pub async fn downgrade(tx: &Transaction<'_>, factor: Uuid) -> Result<(), AuthError> {
    tx.execute(
        "update auth.sessions set aal = 'aal1', factor_id = null, updated_at = now(), \
         amr = coalesce((select jsonb_agg(e) from jsonb_array_elements(amr) e where e->>'method' <> 'totp'), \
                        '[]'::jsonb) \
         where factor_id = $1",
        &[&factor],
    )
    .await?;
    Ok(())
}

pub async fn revoke(tx: &Transaction<'_>, session: Uuid) -> Result<(), AuthError> {
    tx.execute("delete from auth.sessions where id = $1", &[&session]).await?;
    Ok(())
}

/// Revoke every session of a user, optionally sparing one.
pub async fn revoke_all(tx: &Transaction<'_>, user: Uuid, keep: Option<Uuid>) -> Result<(), AuthError> {
    tx.execute("delete from auth.sessions where user_id = $1 and id is distinct from $2", &[&user, &keep]).await?;
    Ok(())
}
