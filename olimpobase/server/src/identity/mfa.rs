//! Second factors. Only TOTP: phone and WebAuthn factors are not offered.
//!
//! A verified factor raises the session to `aal2`; row level security policies
//! and the credential changes of [`super::account`] decide what that unlocks.

use std::time::{SystemTime, UNIX_EPOCH};

use axum::{
    Json,
    body::Bytes,
    extract::{Path, State},
    http::HeaderMap,
};
use deadpool_postgres::Transaction;
use qrcode::{QrCode, render::svg};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{
    account::{identity, require_session},
    begin, body, caller,
    error::AuthError,
    require_admin, session, totp,
    users::{self, User},
};
use crate::{AppState, crypto};

const SECRET_LABEL: &[u8] = b"olimpo mfa totp secrets v1";
const MAX_FACTORS: i64 = 10;
const CHALLENGE_TTL_SECS: f64 = 300.0;
/// Wrong codes tolerated before a factor stops answering for a while: six
/// digits fall quickly to unlimited guessing.
const MAX_ATTEMPTS: i32 = 5;
const LOCKOUT_SECS: f64 = 300.0;

#[derive(Deserialize)]
pub struct Enroll {
    factor_type: String,
    #[serde(default)]
    friendly_name: Option<String>,
    issuer: Option<String>,
}

/// The signed in user with their row and session locked.
async fn signed_in(state: &AppState, tx: &Transaction<'_>, headers: &HeaderMap) -> Result<(User, Uuid), AuthError> {
    let (user_id, session_id) = identity(&caller(state, headers)?)?;
    users::lock(tx, user_id).await?;
    let user = require_session(tx, user_id, session_id).await?;
    Ok((user, session_id))
}

/// Whether the account has a verified factor that this session has not used.
pub async fn needs_second_factor(tx: &Transaction<'_>, user: Uuid, session: Uuid) -> Result<bool, AuthError> {
    let row = tx
        .query_one(
            "select exists (select 1 from auth.mfa_factors where user_id = $1 and status = 'verified') \
             and not exists (select 1 from auth.sessions where id = $2 and aal = 'aal2')",
            &[&user, &session],
        )
        .await?;
    Ok(row.get(0))
}

fn issuer(state: &AppState, requested: Option<String>) -> String {
    requested
        .filter(|i| !i.is_empty())
        .or_else(|| url::Url::parse(&state.config.auth.site_url).ok()?.host_str().map(str::to_owned))
        .unwrap_or_else(|| "olimpobase".to_owned())
}

fn otpauth_uri(issuer: &str, account: &str, secret: &str) -> Result<String, AuthError> {
    let mut url = url::Url::parse("otpauth://totp/").map_err(|_| AuthError::internal())?;
    url.set_path(&format!("{issuer}:{account}"));
    url.query_pairs_mut()
        .append_pair("secret", secret)
        .append_pair("issuer", issuer)
        .append_pair("algorithm", "SHA1")
        .append_pair("digits", "6")
        .append_pair("period", "30");
    Ok(url.into())
}

fn qr_svg(uri: &str) -> Result<String, AuthError> {
    let code = QrCode::new(uri).map_err(|_| AuthError::validation("Factor names are too long"))?;
    Ok(code.render::<svg::Color<'_>>().min_dimensions(200, 200).build())
}

pub async fn enroll(State(state): State<AppState>, headers: HeaderMap, raw: Bytes) -> Result<Json<Value>, AuthError> {
    let input: Enroll = body(&raw)?;
    if input.factor_type != "totp" {
        return Err(AuthError::validation("Only the totp factor type is supported"));
    }
    let name = input.friendly_name.unwrap_or_default();
    if name.chars().count() > 100 || input.issuer.as_ref().is_some_and(|i| i.chars().count() > 100) {
        return Err(AuthError::validation("Factor names are too long"));
    }
    let mut client = state.pool.get().await?;
    let tx = begin(&state, &mut client).await?;
    let (user, session_id) = signed_in(&state, &tx, &headers).await?;
    // Otherwise a stolen password would be enough to add the thief's factor.
    if needs_second_factor(&tx, user.id, session_id).await? {
        return Err(AuthError::insufficient_aal());
    }
    let counts = tx
        .query_one(
            "select count(*), count(*) filter (where friendly_name = $2 and $2 <> '') \
             from auth.mfa_factors where user_id = $1",
            &[&user.id, &name],
        )
        .await?;
    if counts.get::<_, i64>(1) > 0 {
        return Err(AuthError::mfa_factor_name_conflict());
    }
    if counts.get::<_, i64>(0) >= MAX_FACTORS {
        return Err(AuthError::mfa_too_many_factors());
    }

    let id = Uuid::new_v4();
    let secret = totp::generate_secret();
    let sealed = crypto::seal(&state.config.jwt_secret, SECRET_LABEL, &id.to_string(), &secret)
        .map_err(|_| AuthError::internal())?;
    let encoded = totp::base32(&secret);
    let account = user.email.unwrap_or_else(|| user.id.to_string());
    let uri = otpauth_uri(&issuer(&state, input.issuer), &account, &encoded)?;
    let qr_code = qr_svg(&uri)?;
    tx.execute(
        "insert into auth.mfa_factors (id, user_id, friendly_name, factor_type, secret) \
         values ($1, $2, $3, 'totp', $4)",
        &[&id, &user.id, &name, &sealed],
    )
    .await?;
    users::audit(&tx, "factor_enrolled", user.id).await?;
    tx.commit().await?;
    Ok(Json(json!({
        "id": id, "type": "totp", "friendly_name": name,
        "totp": { "qr_code": qr_code, "secret": encoded, "uri": uri },
    })))
}

pub async fn challenge(
    State(state): State<AppState>,
    Path(factor): Path<Uuid>,
    headers: HeaderMap,
) -> Result<Json<Value>, AuthError> {
    let mut client = state.pool.get().await?;
    let tx = begin(&state, &mut client).await?;
    let (user, _) = signed_in(&state, &tx, &headers).await?;
    tx.query_opt("select 1 from auth.mfa_factors where id = $1 and user_id = $2", &[&factor, &user.id])
        .await?
        .ok_or_else(AuthError::mfa_factor_not_found)?;
    tx.execute("delete from auth.mfa_challenges where factor_id = $1 and expires_at <= now()", &[&factor]).await?;
    let row = tx
        .query_one(
            "insert into auth.mfa_challenges (factor_id, expires_at) values ($1, now() + make_interval(secs => $2)) \
             returning id, extract(epoch from expires_at)::bigint",
            &[&factor, &CHALLENGE_TTL_SECS],
        )
        .await?;
    let reply = json!({ "id": row.get::<_, Uuid>(0), "type": "totp", "expires_at": row.get::<_, i64>(1) });
    tx.commit().await?;
    Ok(Json(reply))
}

#[derive(Deserialize)]
pub struct Verify {
    challenge_id: Uuid,
    code: String,
}

pub async fn verify(
    State(state): State<AppState>,
    Path(factor): Path<Uuid>,
    headers: HeaderMap,
    raw: Bytes,
) -> Result<Json<Value>, AuthError> {
    let input: Verify = body(&raw)?;
    let mut client = state.pool.get().await?;
    let tx = begin(&state, &mut client).await?;
    let (user, session_id) = signed_in(&state, &tx, &headers).await?;
    let row = tx
        .query_opt(
            "select secret, status, last_used_step, coalesce(locked_until > now(), false) \
             from auth.mfa_factors where id = $1 and user_id = $2 for update",
            &[&factor, &user.id],
        )
        .await?
        .ok_or_else(AuthError::mfa_factor_not_found)?;
    let (sealed, status, last_step): (Vec<u8>, String, i64) = (row.get(0), row.get(1), row.get(2));
    if row.get::<_, bool>(3) {
        return Err(AuthError::rate_limited());
    }
    if status != "verified" && needs_second_factor(&tx, user.id, session_id).await? {
        return Err(AuthError::insufficient_aal());
    }
    tx.query_opt(
        "select 1 from auth.mfa_challenges where id = $1 and factor_id = $2 and expires_at > now()",
        &[&input.challenge_id, &factor],
    )
    .await?
    .ok_or_else(AuthError::mfa_challenge_expired)?;
    let secret =
        crypto::open(&state.config.jwt_secret, SECRET_LABEL, &factor.to_string(), &sealed).ok_or_else(|| {
            tracing::error!(%factor, "cannot open a factor secret; was the JWT secret changed?");
            AuthError::internal()
        })?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_err(|_| AuthError::internal())?.as_secs();

    let Some(step) = totp::matching_step(&secret, input.code.trim(), now, last_step)? else {
        tx.execute(
            "update auth.mfa_factors set \
               failed_attempts = case when failed_attempts + 1 >= $2 then 0 else failed_attempts + 1 end, \
               locked_until = case when failed_attempts + 1 >= $2 then now() + make_interval(secs => $3) end \
             where id = $1",
            &[&factor, &MAX_ATTEMPTS, &LOCKOUT_SECS],
        )
        .await?;
        // The failure has to persist, or guessing would be unlimited.
        tx.commit().await?;
        return Err(AuthError::mfa_verification_failed());
    };
    tx.execute(
        "update auth.mfa_factors set status = 'verified', last_used_step = $2, failed_attempts = 0, \
         locked_until = null, updated_at = now() where id = $1",
        &[&factor, &step],
    )
    .await?;
    tx.execute("delete from auth.mfa_challenges where id = $1", &[&input.challenge_id]).await?;
    if status != "verified" {
        // Abandoned enrollments go, and so do sessions that never proved the
        // factor the account now requires.
        tx.execute("delete from auth.mfa_factors where user_id = $1 and status = 'unverified'", &[&user.id]).await?;
        tx.execute(
            "delete from auth.sessions where user_id = $1 and id <> $2 and aal <> 'aal2'",
            &[&user.id, &session_id],
        )
        .await?;
    }
    let reply = session::elevate(&state, &tx, user.id, session_id, factor).await?;
    users::audit(&tx, "mfa_verified", user.id).await?;
    tx.commit().await?;
    Ok(Json(reply))
}

async fn remove(tx: &Transaction<'_>, user: Uuid, factor: Uuid) -> Result<(), AuthError> {
    session::downgrade(tx, factor).await?;
    tx.execute("delete from auth.mfa_factors where id = $1", &[&factor]).await?;
    users::audit(tx, "factor_unenrolled", user).await
}

async fn status_of(tx: &Transaction<'_>, user: Uuid, factor: Uuid) -> Result<String, AuthError> {
    tx.query_opt("select status from auth.mfa_factors where id = $1 and user_id = $2 for update", &[&factor, &user])
        .await?
        .map(|row| row.get(0))
        .ok_or_else(AuthError::mfa_factor_not_found)
}

pub async fn unenroll(
    State(state): State<AppState>,
    Path(factor): Path<Uuid>,
    headers: HeaderMap,
) -> Result<Json<Value>, AuthError> {
    let mut client = state.pool.get().await?;
    let tx = begin(&state, &mut client).await?;
    let (user, session_id) = signed_in(&state, &tx, &headers).await?;
    if status_of(&tx, user.id, factor).await? == "verified" && needs_second_factor(&tx, user.id, session_id).await? {
        return Err(AuthError::insufficient_aal());
    }
    remove(&tx, user.id, factor).await?;
    tx.commit().await?;
    Ok(Json(json!({ "id": factor })))
}

pub async fn admin_list(
    State(state): State<AppState>,
    Path(user): Path<Uuid>,
    headers: HeaderMap,
) -> Result<Json<Value>, AuthError> {
    require_admin(&state, &headers)?;
    let mut client = state.pool.get().await?;
    let tx = begin(&state, &mut client).await?;
    let found = users::to_json(&tx, user).await?;
    Ok(Json(found.get("factors").cloned().unwrap_or_else(|| json!([]))))
}

pub async fn admin_delete(
    State(state): State<AppState>,
    Path((user, factor)): Path<(Uuid, Uuid)>,
    headers: HeaderMap,
) -> Result<Json<Value>, AuthError> {
    require_admin(&state, &headers)?;
    let mut client = state.pool.get().await?;
    let tx = begin(&state, &mut client).await?;
    users::lock(&tx, user).await?;
    status_of(&tx, user, factor).await?;
    remove(&tx, user, factor).await?;
    tx.commit().await?;
    Ok(Json(json!({ "id": factor })))
}
