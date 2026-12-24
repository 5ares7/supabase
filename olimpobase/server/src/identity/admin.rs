//! Administration endpoints. Every handler requires a `service_role` token.

use axum::{
    Json,
    body::Bytes,
    extract::{Path, Query, State},
    http::{HeaderMap, HeaderValue, header},
    response::{IntoResponse, Response},
};
use deadpool_postgres::Transaction;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::{
    Svc, begin, body, email_change,
    email_flows::{RedirectQuery, action_link, deliver},
    error::AuthError,
    links::{self, Issued, Kind},
    password, phone, redirect, require_admin, session, users, validate,
};
use crate::{AppState, auth::ROLE_AUTHENTICATED};

#[derive(Default, Deserialize)]
pub struct Attributes {
    email: Option<String>,
    phone: Option<String>,
    password: Option<String>,
    /// A bcrypt or Argon2 hash from the system the account comes from.
    password_hash: Option<String>,
    email_confirm: Option<bool>,
    phone_confirm: Option<bool>,
    user_metadata: Option<Value>,
    app_metadata: Option<Value>,
    ban_duration: Option<String>,
    role: Option<String>,
}

/// Attributes after validation and password hashing.
struct Changes {
    email: Option<String>,
    phone: Option<String>,
    confirm_phone: bool,
    hash: Option<String>,
    confirm: bool,
    data: Map<String, Value>,
    app: Map<String, Value>,
    ban: Option<Option<i64>>,
    role: Option<&'static str>,
}

async fn prepare(state: &AppState, service: &Svc, input: Attributes) -> Result<Changes, AuthError> {
    let plain = input.password.filter(|p| !p.is_empty());
    let hash = match (plain, input.password_hash.filter(|h| !h.is_empty())) {
        (Some(_), Some(_)) => return Err(AuthError::validation("Only one of password and password_hash")),
        (Some(password), None) => {
            validate::password(&password, state.config.auth.password_min_length)?;
            Some(service.hasher.hash(&password).await?)
        }
        (None, Some(imported)) => {
            password::check_imported(&imported)?;
            Some(imported)
        }
        (None, None) => None,
    };
    Ok(Changes {
        email: input.email.filter(|e| !e.is_empty()).map(|e| validate::email(&e)).transpose()?,
        phone: input.phone.filter(|p| !p.is_empty()).map(|p| validate::phone(&p)).transpose()?,
        confirm_phone: input.phone_confirm.unwrap_or(false),
        hash,
        confirm: input.email_confirm.unwrap_or(false),
        data: validate::metadata(input.user_metadata)?,
        app: validate::metadata(input.app_metadata)?,
        ban: input.ban_duration.map(|d| validate::ban_duration(&d)).transpose()?,
        role: input.role.filter(|r| !r.is_empty()).map(|r| validate::user_role(&r)).transpose()?,
    })
}

/// Give the account a number, or confirm the one it has.
async fn set_phone(tx: &Transaction<'_>, user: Uuid, number: Option<&str>, confirm: bool) -> Result<(), AuthError> {
    if let Some(number) = number {
        if users::by_phone(tx, number).await?.is_some_and(|other| other.id != user) {
            return Err(AuthError::phone_exists());
        }
        tx.execute(
            "update auth.users set phone_confirmed_at = case when phone = $2 then phone_confirmed_at end, \
             phone = $2, phone_change = '', is_anonymous = false, updated_at = now() where id = $1",
            &[&user, &number],
        )
        .await?;
        phone::set_identity(tx, user, number).await?;
        // Codes for the previous number prove nothing about this one.
        tx.execute(
            "delete from auth.one_time_tokens where user_id = $1 and token_type in ('sms', 'phone_change')",
            &[&user],
        )
        .await?;
    }
    if confirm {
        tx.execute(
            "update auth.users set phone_confirmed_at = coalesce(phone_confirmed_at, now()) \
             where id = $1 and phone is not null",
            &[&user],
        )
        .await?;
    }
    Ok(())
}

async fn set_ban(tx: &Transaction<'_>, user: Uuid, ban: Option<i64>) -> Result<(), AuthError> {
    let seconds = ban.map(|s| s as f64);
    tx.execute(
        "update auth.users set banned_until = now() + make_interval(secs => $2), updated_at = now() where id = $1",
        &[&user, &seconds],
    )
    .await?;
    Ok(())
}

pub async fn create_user(
    State(state): State<AppState>,
    service: Svc,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Json<Value>, AuthError> {
    require_admin(&state, &headers)?;
    let changes = prepare(&state, &service, body(&bytes)?).await?;
    if changes.email.is_none() && changes.phone.is_none() {
        return Err(AuthError::validation("An email or a phone is required"));
    }
    let mut client = state.pool.get().await?;
    let tx = begin(&state, &mut client).await?;
    if let Some(email) = &changes.email
        && users::by_email(&tx, email).await?.is_some()
    {
        return Err(AuthError::email_exists());
    }
    let new = users::NewUser {
        email: changes.email.as_deref(),
        password_hash: changes.hash.as_deref(),
        confirmed: changes.confirm && changes.email.is_some(),
        user_metadata: &changes.data,
        app_metadata: changes.app,
        role: changes.role.unwrap_or(ROLE_AUTHENTICATED),
    };
    let id = users::create(&tx, new).await?;
    set_phone(&tx, id, changes.phone.as_deref(), changes.confirm_phone).await?;
    if let Some(ban) = changes.ban {
        set_ban(&tx, id, ban).await?;
    }
    users::audit(&tx, "user_created", id).await?;
    let user = users::to_json(&tx, id).await?;
    tx.commit().await?;
    Ok(Json(user))
}

fn user_id(raw: &str) -> Result<Uuid, AuthError> {
    Uuid::parse_str(raw).map_err(|_| AuthError::validation("user_id must be an UUID"))
}

pub async fn get_user(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, AuthError> {
    require_admin(&state, &headers)?;
    let id = user_id(&id)?;
    let mut client = state.pool.get().await?;
    let tx = begin(&state, &mut client).await?;
    let user = users::to_json(&tx, id).await?;
    tx.commit().await?;
    Ok(Json(user))
}

pub async fn update_user(
    State(state): State<AppState>,
    service: Svc,
    headers: HeaderMap,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Json<Value>, AuthError> {
    require_admin(&state, &headers)?;
    let id = user_id(&id)?;
    let changes = prepare(&state, &service, body(&bytes)?).await?;
    let mut client = state.pool.get().await?;
    let tx = begin(&state, &mut client).await?;
    let current = users::by_id(&tx, id).await?.ok_or_else(AuthError::user_not_found)?;
    users::merge_metadata(&tx, id, &changes.app, &changes.data).await?;
    if let Some(email) = changes.email.filter(|e| current.email.as_deref() != Some(e)) {
        tx.execute(
            "update auth.users set email = $2, email_change = '', email_change_confirm_status = 0, \
             is_anonymous = false, updated_at = now() where id = $1",
            &[&id, &email],
        )
        .await?;
        users::set_identity(&tx, id, &email).await?;
        tx.execute("delete from auth.one_time_tokens where user_id = $1", &[&id]).await?;
    }
    if changes.confirm {
        tx.execute(
            "update auth.users set email_confirmed_at = coalesce(email_confirmed_at, now()) where id = $1",
            &[&id],
        )
        .await?;
    }
    set_phone(&tx, id, changes.phone.as_deref(), changes.confirm_phone).await?;
    if let Some(role) = changes.role {
        tx.execute("update auth.users set role = $2, updated_at = now() where id = $1", &[&id, &role]).await?;
    }
    if let Some(ban) = changes.ban {
        set_ban(&tx, id, ban).await?;
    }
    if let Some(hash) = changes.hash {
        tx.execute("update auth.users set encrypted_password = $2, updated_at = now() where id = $1", &[&id, &hash])
            .await?;
        session::revoke_all(&tx, id, None).await?;
    }
    users::audit(&tx, "user_modified", id).await?;
    let user = users::to_json(&tx, id).await?;
    tx.commit().await?;
    Ok(Json(user))
}

#[derive(Default, Deserialize)]
struct Deletion {
    should_soft_delete: Option<bool>,
}

pub async fn delete_user(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<Json<Value>, AuthError> {
    require_admin(&state, &headers)?;
    let id = user_id(&id)?;
    let soft = body::<Deletion>(&bytes)?.should_soft_delete.unwrap_or(false);
    let mut client = state.pool.get().await?;
    let tx = begin(&state, &mut client).await?;
    users::by_id(&tx, id).await?.ok_or_else(AuthError::user_not_found)?;
    let user = users::to_json(&tx, id).await?;
    users::audit(&tx, "user_deleted", id).await?;
    if soft {
        // Keeps the row for foreign keys while erasing what identifies the person.
        tx.execute(
            "update auth.users set deleted_at = now(), email = null, encrypted_password = null, email_change = '', \
             phone = null, phone_change = '', \
             raw_user_meta_data = '{}', updated_at = now() where id = $1",
            &[&id],
        )
        .await?;
        for table in ["identities", "sessions", "one_time_tokens", "flow_state", "mfa_factors"] {
            tx.execute(&format!("delete from auth.{table} where user_id = $1"), &[&id]).await?;
        }
    } else {
        tx.execute("delete from auth.users where id = $1", &[&id]).await?;
    }
    tx.commit().await?;
    Ok(Json(user))
}

#[derive(Deserialize)]
pub struct Page {
    page: Option<String>,
    per_page: Option<String>,
}

/// `auth-js` sends empty strings for unset values.
fn page_number(value: Option<&str>, default: i64) -> Result<i64, AuthError> {
    match value {
        None | Some("") => Ok(default),
        Some(text) => text
            .parse()
            .ok()
            .filter(|n| *n > 0)
            .ok_or_else(|| AuthError::validation("page and per_page must be positive integers")),
    }
}

pub async fn list_users(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<Page>,
) -> Result<Response, AuthError> {
    require_admin(&state, &headers)?;
    let page = page_number(query.page.as_deref(), 1)?;
    let per_page = page_number(query.per_page.as_deref(), 50)?.min(1000);
    let offset = (page - 1).saturating_mul(per_page);

    let mut client = state.pool.get().await?;
    let tx = begin(&state, &mut client).await?;
    let total: i64 = tx.query_one("select count(*) from auth.users where deleted_at is null", &[]).await?.get(0);
    let rows = tx
        .query(
            "select id from auth.users where deleted_at is null order by created_at, id limit $1 offset $2",
            &[&per_page, &offset],
        )
        .await?;
    let mut list = Vec::with_capacity(rows.len());
    for row in rows {
        list.push(users::to_json(&tx, row.get(0)).await?);
    }
    tx.commit().await?;

    let last = (total + per_page - 1) / per_page;
    let link = |n: i64, rel: &str| format!("</admin/users?page={n}&per_page={per_page}>; rel=\"{rel}\"");
    let mut links = Vec::new();
    if page < last {
        links.push(link(page + 1, "next"));
    }
    links.push(link(last.max(1), "last"));

    let mut res = Json(json!({ "users": list, "aud": ROLE_AUTHENTICATED })).into_response();
    res.headers_mut().insert("x-total-count", HeaderValue::from(total));
    if let Ok(value) = HeaderValue::from_str(&links.join(", ")) {
        res.headers_mut().insert(header::LINK, value);
    }
    Ok(res)
}

#[derive(Deserialize)]
pub struct Invite {
    email: String,
    data: Option<Value>,
}

/// The user for an invitation, created when missing. Confirmed accounts cannot
/// be invited.
async fn invitee(tx: &Transaction<'_>, email: &str, data: &Map<String, Value>) -> Result<Uuid, AuthError> {
    let id = match users::by_email(tx, email).await? {
        Some(user) if user.confirmed => return Err(AuthError::email_exists()),
        Some(user) => user.id,
        None => {
            let new = users::NewUser {
                email: Some(email),
                password_hash: None,
                confirmed: false,
                user_metadata: data,
                app_metadata: Map::new(),
                role: ROLE_AUTHENTICATED,
            };
            users::create(tx, new).await?
        }
    };
    tx.execute("update auth.users set invited_at = now() where id = $1", &[&id]).await?;
    Ok(id)
}

pub async fn invite(
    State(state): State<AppState>,
    service: Svc,
    headers: HeaderMap,
    Query(query): Query<RedirectQuery>,
    bytes: Bytes,
) -> Result<Json<Value>, AuthError> {
    require_admin(&state, &headers)?;
    let input: Invite = body(&bytes)?;
    let email = validate::email(&input.email)?;
    let data = validate::metadata(input.data)?;
    let mailer = service.mailer.as_ref().ok_or_else(AuthError::email_provider_disabled)?;
    let mut client = state.pool.get().await?;
    let tx = begin(&state, &mut client).await?;
    let id = invitee(&tx, &email, &data).await?;
    let issued = links::issue(&state, &tx, id, Kind::Invite, &email, None).await?;
    users::audit(&tx, "user_invited", id).await?;
    let user = users::to_json(&tx, id).await?;
    tx.commit().await?;
    deliver(&state, mailer, &email, &issued, query.redirect_to.as_deref());
    Ok(Json(user))
}

#[derive(Deserialize)]
pub struct GenerateLink {
    #[serde(rename = "type")]
    kind: String,
    email: String,
    password: Option<String>,
    data: Option<Value>,
    new_email: Option<String>,
    redirect_to: Option<String>,
}

/// Same tokens as the email flows, returned to the administrator instead of sent.
pub async fn generate_link(
    State(state): State<AppState>,
    service: Svc,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Json<Value>, AuthError> {
    require_admin(&state, &headers)?;
    let input: GenerateLink = body(&bytes)?;
    let email = validate::email(&input.email)?;
    let data = validate::metadata(input.data)?;
    let hash = match (input.kind.as_str(), input.password) {
        ("signup", Some(password)) => {
            validate::password(&password, state.config.auth.password_min_length)?;
            Some(service.hasher.hash(&password).await?)
        }
        ("signup", None) => return Err(AuthError::validation("A password is required")),
        _ => None,
    };

    let mut client = state.pool.get().await?;
    let tx = begin(&state, &mut client).await?;
    let existing = users::by_email(&tx, &email).await?;
    let (id, kind, to) = match input.kind.as_str() {
        "signup" => {
            if existing.is_some() {
                return Err(AuthError::email_exists());
            }
            let new = users::NewUser {
                email: Some(&email),
                password_hash: hash.as_deref(),
                confirmed: false,
                user_metadata: &data,
                app_metadata: Map::new(),
                role: ROLE_AUTHENTICATED,
            };
            (users::create(&tx, new).await?, Kind::Confirmation, email)
        }
        "invite" => (invitee(&tx, &email, &data).await?, Kind::Invite, email),
        "magiclink" | "recovery" => {
            let user = existing.ok_or_else(AuthError::user_not_found)?;
            let kind = if input.kind == "recovery" { Kind::Recovery } else { Kind::Magiclink };
            (user.id, kind, email)
        }
        "email_change_new" | "email_change_current" => {
            let user = existing.ok_or_else(AuthError::user_not_found)?;
            let new_email = validate::email(input.new_email.as_deref().unwrap_or_default())?;
            if users::by_email(&tx, &new_email).await?.is_some() {
                return Err(AuthError::email_exists());
            }
            email_change::set_target(&tx, user.id, &new_email).await?;
            if input.kind == "email_change_current" {
                (user.id, Kind::EmailChangeCurrent, email)
            } else {
                (user.id, Kind::EmailChange, new_email)
            }
        }
        _ => return Err(AuthError::validation("Unsupported link type")),
    };
    let issued: Issued = links::issue(&state, &tx, id, kind, &to, None).await?;
    let mut reply = users::to_json(&tx, id).await?;
    tx.commit().await?;

    let redirect_to = input.redirect_to.as_deref();
    reply["action_link"] = action_link(&state, &issued, redirect_to).into();
    reply["email_otp"] = issued.code.into();
    reply["hashed_token"] = issued.token.into();
    reply["redirect_to"] = redirect::resolve(&state.config.auth, redirect_to).into();
    reply["verification_type"] = issued.kind.link_type().into();
    Ok(Json(reply))
}
