//! `POST /signup`: email and password registration, and anonymous users.

use axum::{
    Json,
    body::Bytes,
    extract::{Query, State},
    http::HeaderMap,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::{
    Svc, begin, body,
    email_flows::{RedirectQuery, deliver},
    error::AuthError,
    links::{self, Challenge, Kind},
    phone, session, users, validate,
};
use crate::{AppState, auth::ROLE_AUTHENTICATED};

#[derive(Deserialize)]
pub struct SignUp {
    email: Option<String>,
    phone: Option<String>,
    password: Option<String>,
    data: Option<Value>,
    code_challenge: Option<String>,
    code_challenge_method: Option<String>,
}

pub async fn signup(
    State(state): State<AppState>,
    service: Svc,
    Query(query): Query<RedirectQuery>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Json<Value>, AuthError> {
    let input: SignUp = body(&bytes)?;
    let auth = &state.config.auth;
    if auth.disable_signup {
        return Err(AuthError::signup_disabled());
    }
    let data = validate::metadata(input.data)?;
    if let Some(number) = input.phone.as_deref().filter(|p| !p.is_empty()) {
        let password = input.password.unwrap_or_default();
        return phone::signup(&state, &service, &headers, number, &password, data).await;
    }
    let Some(raw_email) = input.email.filter(|e| !e.is_empty()) else {
        return anonymous(&state, &data, &headers).await;
    };
    let email = validate::email(&raw_email)?;
    let password = input.password.unwrap_or_default();
    validate::password(&password, auth.password_min_length)?;
    let challenge = Challenge::parse(input.code_challenge.as_deref(), input.code_challenge_method.as_deref())?;
    let mailer = if auth.autoconfirm {
        None
    } else {
        Some(service.mailer.as_ref().ok_or_else(AuthError::email_provider_disabled)?)
    };
    // Hashed before looking the address up: both outcomes cost the same.
    let hash = service.hasher.hash(&password).await?;

    let mut client = state.pool.get().await?;
    let tx = begin(&state, &mut client).await?;
    let existing = users::by_email(&tx, &email).await?;
    let new = users::NewUser {
        email: Some(&email),
        password_hash: Some(&hash),
        confirmed: auth.autoconfirm,
        user_metadata: &data,
        app_metadata: Map::new(),
        role: ROLE_AUTHENTICATED,
    };

    let Some(mailer) = mailer else {
        if existing.is_some() {
            return Err(AuthError::user_already_exists());
        }
        let id = users::create(&tx, new).await.map_err(|e| {
            // Two concurrent signups for one address.
            if e.code() == "email_exists" { AuthError::user_already_exists() } else { e }
        })?;
        users::audit(&tx, "user_signedup", id).await?;
        let session = session::create(&state, &tx, id, "password", &headers).await?;
        tx.commit().await?;
        return Ok(Json(session));
    };

    let (id, reply) = match existing {
        Some(user) if user.established() || links::cooling_down(&tx, user.id, Kind::Confirmation).await? => {
            return Ok(Json(obfuscated(&email, &data)));
        }
        // Never confirmed: the latest registrant's credentials win, because
        // only the link about to be sent stays valid.
        Some(user) => {
            tx.execute(
                "update auth.users set encrypted_password = $2, raw_user_meta_data = $3, updated_at = now() \
                 where id = $1",
                &[&user.id, &hash, &Value::Object(data.clone())],
            )
            .await?;
            (user.id, obfuscated(&email, &data))
        }
        None => {
            let id = match users::create(&tx, new).await {
                Ok(id) => id,
                // Lost a race for the address: answer as for any taken one.
                Err(e) if e.code() == "email_exists" => return Ok(Json(obfuscated(&email, &data))),
                Err(e) => return Err(e),
            };
            users::audit(&tx, "user_confirmation_requested", id).await?;
            (id, Value::Null)
        }
    };
    let issued = links::issue(&state, &tx, id, Kind::Confirmation, &email, challenge.as_ref()).await?;
    let reply = if reply.is_null() { users::to_json(&tx, id).await? } else { reply };
    tx.commit().await?;
    deliver(&state, mailer, &email, &issued, query.redirect_to.as_deref());
    Ok(Json(reply))
}

/// The answer for an address that is already taken: shaped like a new account,
/// so the response does not reveal that it exists.
fn obfuscated(email: &str, data: &Map<String, Value>) -> Value {
    let now = chrono::Utc::now().to_rfc3339();
    json!({
        "id": Uuid::new_v4(), "aud": ROLE_AUTHENTICATED, "role": ROLE_AUTHENTICATED, "email": email, "phone": "",
        "confirmation_sent_at": now, "created_at": now, "updated_at": now, "is_anonymous": false,
        "app_metadata": { "provider": "email", "providers": ["email"] },
        "user_metadata": data, "identities": [],
    })
}

async fn anonymous(state: &AppState, data: &Map<String, Value>, headers: &HeaderMap) -> Result<Json<Value>, AuthError> {
    if !state.config.auth.anonymous_users {
        return Err(AuthError::anonymous_disabled());
    }
    let mut client = state.pool.get().await?;
    let tx = begin(state, &mut client).await?;
    let new = users::NewUser {
        email: None,
        password_hash: None,
        confirmed: false,
        user_metadata: data,
        app_metadata: Map::new(),
        role: ROLE_AUTHENTICATED,
    };
    let id = users::create(&tx, new).await?;
    let session = session::create(state, &tx, id, "anonymous", headers).await?;
    tx.commit().await?;
    Ok(Json(session))
}
