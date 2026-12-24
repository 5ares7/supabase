//! Phone numbers: password sign up, one time codes and number changes.
//!
//! Sign up codes and sign in codes are stored as different kinds: only the
//! former may keep a password chosen before the number was proven.

use axum::{Json, http::HeaderMap};
use deadpool_postgres::Transaction;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::{
    Service, begin,
    error::AuthError,
    links::{self, Issued, Kind},
    session, users, validate,
};
use crate::AppState;

const MAX_CHANGE_CANDIDATES: i64 = 5;

/// A code waiting for the transaction that created it to commit.
pub struct Outgoing {
    user: Value,
    id: Uuid,
    issued: Issued,
}

fn sender(service: &Service) -> Result<&super::sms::Sms, AuthError> {
    service.sms.as_ref().ok_or_else(AuthError::phone_provider_disabled)
}

/// Create a code of `kind` for the number `to`.
async fn prepare(
    state: &AppState,
    tx: &Transaction<'_>,
    user: Uuid,
    kind: Kind,
    to: &str,
) -> Result<Outgoing, AuthError> {
    let issued = links::issue(state, tx, user, kind, to, None).await?;
    let mut object = users::to_json(tx, user).await?;
    object["phone"] = to.into();
    Ok(Outgoing { user: object, id: user, issued })
}

/// Hand a committed code to the hook. A failed delivery withdraws the code so
/// that the user can ask again at once.
pub async fn deliver(state: &AppState, service: &Service, message: Outgoing) -> Result<(), AuthError> {
    let sent = sender(service)?.send(&message.user, &message.issued.code).await;
    if sent.is_err() {
        let mut client = state.pool.get().await?;
        let tx = begin(state, &mut client).await?;
        tx.execute(
            "delete from auth.one_time_tokens where user_id = $1 and token_type = $2",
            &[&message.id, &message.issued.kind.name()],
        )
        .await?;
        tx.commit().await?;
    }
    sent
}

pub async fn set_identity(tx: &Transaction<'_>, user: Uuid, phone: &str) -> Result<(), AuthError> {
    let data = json!({ "sub": user.to_string(), "phone": phone });
    tx.execute(
        "insert into auth.identities (id, provider_id, user_id, identity_data, provider) \
         values ($1, $2, $3, $4, 'phone') \
         on conflict (provider_id, provider) do update set identity_data = $4, updated_at = now()",
        &[&Uuid::new_v4(), &user.to_string(), &user, &data],
    )
    .await?;
    users::refresh_providers(tx, user).await
}

/// Make `phone` the account's proven number.
pub async fn apply(tx: &Transaction<'_>, user: Uuid, phone: &str) -> Result<(), AuthError> {
    tx.execute(
        "update auth.users set phone = $2, phone_change = '', phone_confirmed_at = now(), is_anonymous = false, \
         updated_at = now() where id = $1",
        &[&user, &phone],
    )
    .await?;
    tx.execute("delete from auth.one_time_tokens where user_id = $1 and token_type = 'phone_change'", &[&user]).await?;
    set_identity(tx, user, phone).await
}

/// An account known only by its number. `None` if a concurrent request won.
async fn create(
    tx: &Transaction<'_>,
    phone: &str,
    hash: Option<&str>,
    data: &Map<String, Value>,
) -> Result<Option<Uuid>, AuthError> {
    let id = Uuid::new_v4();
    let inserted = tx
        .execute(
            "insert into auth.users (id, phone, encrypted_password, raw_user_meta_data) values ($1, $2, $3, $4) \
             on conflict (phone) where deleted_at is null and phone is not null do nothing",
            &[&id, &phone, &hash, &Value::Object(data.clone())],
        )
        .await?;
    if inserted == 0 {
        return Ok(None);
    }
    set_identity(tx, id, phone).await?;
    users::audit(tx, "user_signedup", id).await?;
    Ok(Some(id))
}

/// The answer for a number that is already taken.
fn obfuscated(phone: &str, data: &Map<String, Value>) -> Value {
    let now = chrono::Utc::now().to_rfc3339();
    json!({
        "id": Uuid::new_v4(), "aud": "authenticated", "role": "authenticated", "email": "", "phone": phone,
        "confirmation_sent_at": now, "created_at": now, "updated_at": now, "is_anonymous": false,
        "app_metadata": { "provider": "phone", "providers": ["phone"] },
        "user_metadata": data, "identities": [],
    })
}

/// `POST /signup` with a phone number.
pub async fn signup(
    state: &AppState,
    service: &Service,
    headers: &HeaderMap,
    raw_phone: &str,
    password: &str,
    data: Map<String, Value>,
) -> Result<Json<Value>, AuthError> {
    sender(service)?;
    let phone = validate::phone(raw_phone)?;
    validate::password(password, state.config.auth.password_min_length)?;
    let hash = service.hasher.hash(password).await?;
    let autoconfirm = state.config.auth.sms_autoconfirm;

    let mut client = state.pool.get().await?;
    let tx = begin(state, &mut client).await?;
    let existing = users::by_phone(&tx, &phone).await?;
    if autoconfirm {
        let Some(id) = (match existing {
            Some(_) => None,
            None => create(&tx, &phone, Some(&hash), &data).await?,
        }) else {
            return Err(AuthError::user_already_exists());
        };
        apply(&tx, id, &phone).await?;
        let session = session::create(state, &tx, id, "password", headers).await?;
        tx.commit().await?;
        return Ok(Json(session));
    }
    let id = match existing {
        Some(user) if user.established() || links::cooling_down(&tx, user.id, Kind::Confirmation).await? => {
            return Ok(Json(obfuscated(&phone, &data)));
        }
        Some(user) => {
            tx.execute(
                "update auth.users set encrypted_password = $2, raw_user_meta_data = $3, updated_at = now() \
                 where id = $1",
                &[&user.id, &hash, &Value::Object(data.clone())],
            )
            .await?;
            user.id
        }
        None => match create(&tx, &phone, Some(&hash), &data).await? {
            Some(id) => id,
            None => return Ok(Json(obfuscated(&phone, &data))),
        },
    };
    let message = prepare(state, &tx, id, Kind::Confirmation, &phone).await?;
    let reply = message.user.clone();
    tx.commit().await?;
    deliver(state, service, message).await?;
    Ok(Json(reply))
}

/// What a `/otp` or `/resend` request asks for.
pub enum Send {
    SignIn { create: bool },
    Signup,
    Change,
}

pub async fn send(
    state: &AppState,
    service: &Service,
    raw_phone: &str,
    data: Map<String, Value>,
    wanted: Send,
) -> Result<Json<Value>, AuthError> {
    sender(service)?;
    let phone = validate::phone(raw_phone)?;
    let mut client = state.pool.get().await?;
    let tx = begin(state, &mut client).await?;
    let target = match wanted {
        Send::SignIn { create: may_create } => match users::by_phone(&tx, &phone).await? {
            Some(user) => Some((user.id, Kind::Sms, phone.clone())),
            None if may_create && !state.config.auth.disable_signup => {
                create(&tx, &phone, None, &data).await?.map(|id| (id, Kind::Sms, phone.clone()))
            }
            None => None,
        },
        Send::Signup => users::by_phone(&tx, &phone)
            .await?
            .filter(|u| !u.phone_confirmed)
            .map(|u| (u.id, Kind::Confirmation, phone.clone())),
        // The client may name the current number or the new one.
        Send::Change => tx
            .query_opt(
                "select id, phone_change from auth.users where (phone = $1 or phone_change = $1) \
                 and phone_change <> '' and deleted_at is null order by phone_change_sent_at desc limit 1",
                &[&phone],
            )
            .await?
            .map(|row| (row.get(0), Kind::PhoneChange, row.get(1))),
    };
    let message = match target {
        Some((user, kind, to)) if !links::cooling_down(&tx, user, kind).await? => {
            Some(prepare(state, &tx, user, kind, &to).await?)
        }
        _ => None,
    };
    tx.commit().await?;
    if let Some(message) = message {
        deliver(state, service, message).await?;
    }
    Ok(Json(json!({})))
}

/// `POST /verify` with a phone number.
pub async fn verify(
    state: &AppState,
    headers: &HeaderMap,
    kind: &str,
    raw_phone: &str,
    code: &str,
) -> Result<Json<Value>, AuthError> {
    let phone = validate::phone(raw_phone)?;
    let mut client = state.pool.get().await?;
    let tx = begin(state, &mut client).await?;
    let (candidates, kinds): (Vec<Uuid>, &[Kind]) = match kind {
        "sms" => {
            (users::by_phone(&tx, &phone).await?.map(|u| u.id).into_iter().collect(), &[Kind::Sms, Kind::Confirmation])
        }
        "phone_change" => {
            let rows = tx
                .query(
                    "select user_id from auth.one_time_tokens where token_type = 'phone_change' and relates_to = $1 \
                     order by created_at desc limit $2",
                    &[&phone, &MAX_CHANGE_CANDIDATES],
                )
                .await?;
            (rows.iter().map(|r| r.get(0)).collect(), &[Kind::PhoneChange])
        }
        _ => return Err(AuthError::validation("Unsupported verification type")),
    };
    let mut consumed = None;
    'search: for user in candidates {
        for &stored in kinds {
            if let Some(found) = links::consume_user_code(state, &tx, user, stored, code.trim()).await? {
                consumed = Some(found);
                break 'search;
            }
        }
    }
    // Only a code sent to this very number counts.
    let Some(consumed) = consumed.filter(|c| c.email == phone) else {
        // Keeps the failed attempt on record.
        tx.commit().await?;
        return Err(AuthError::otp_expired());
    };
    let user = users::by_id(&tx, consumed.user).await?.ok_or_else(AuthError::otp_expired)?;
    if user.banned {
        return Err(AuthError::user_banned());
    }
    if consumed.kind == Kind::PhoneChange {
        if users::by_phone(&tx, &phone).await?.is_some_and(|other| other.id != user.id) {
            return Err(AuthError::phone_exists());
        }
        apply(&tx, user.id, &phone).await?;
    } else if !user.phone_confirmed {
        // A password set before the number was proven may belong to someone
        // else, unless the code answers that very sign up.
        if consumed.kind == Kind::Sms && user.email.is_none() {
            tx.execute("update auth.users set encrypted_password = null where id = $1", &[&user.id]).await?;
        }
        apply(&tx, user.id, &phone).await?;
    }
    users::audit(&tx, "user_verified", user.id).await?;
    let session = session::create(state, &tx, user.id, "otp", headers).await?;
    tx.commit().await?;
    Ok(Json(session))
}

/// Start (or, with autoconfirm, finish) a number change inside `update_user`.
pub async fn change(
    state: &AppState,
    service: &Service,
    tx: &Transaction<'_>,
    user: Uuid,
    phone: &str,
) -> Result<Option<Outgoing>, AuthError> {
    if users::by_phone(tx, phone).await?.is_some() {
        return Err(AuthError::phone_exists());
    }
    if state.config.auth.sms_autoconfirm {
        apply(tx, user, phone).await?;
        return Ok(None);
    }
    sender(service)?;
    tx.execute("update auth.users set phone_change = $2, updated_at = now() where id = $1", &[&user, &phone]).await?;
    Ok(Some(prepare(state, tx, user, Kind::PhoneChange, phone).await?))
}
