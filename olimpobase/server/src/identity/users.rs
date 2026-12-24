//! Queries over `auth.users` shared by every flow.

use deadpool_postgres::Transaction;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::error::AuthError;

/// The columns flows make decisions on.
pub struct User {
    pub id: Uuid,
    pub email: Option<String>,
    pub password_hash: Option<String>,
    pub confirmed: bool,
    pub banned: bool,
    pub phone: Option<String>,
    pub phone_confirmed: bool,
}

impl User {
    /// Someone already proved to own this account, or an administrator gave it
    /// both an address and a number. An unauthenticated sign up must not
    /// replace its password.
    pub fn established(&self) -> bool {
        self.confirmed || self.phone_confirmed || (self.email.is_some() && self.phone.is_some())
    }
}

const COLUMNS: &str = "id, email, encrypted_password, email_confirmed_at is not null, \
                       coalesce(banned_until > now(), false), phone, phone_confirmed_at is not null";

fn from_row(row: &tokio_postgres::Row) -> User {
    User {
        id: row.get(0),
        email: row.get(1),
        password_hash: row.get(2),
        confirmed: row.get(3),
        banned: row.get(4),
        phone: row.get(5),
        phone_confirmed: row.get(6),
    }
}

/// Live user with this (normalized) email.
pub async fn by_email(tx: &Transaction<'_>, email: &str) -> Result<Option<User>, AuthError> {
    let sql = format!(
        "select {COLUMNS} from auth.users \
         where lower(email) = $1 and deleted_at is null and is_sso_user = false"
    );
    Ok(tx.query_opt(&sql, &[&email]).await?.as_ref().map(from_row))
}

/// Live user with this (normalized) phone number.
pub async fn by_phone(tx: &Transaction<'_>, phone: &str) -> Result<Option<User>, AuthError> {
    let sql = format!("select {COLUMNS} from auth.users where phone = $1 and deleted_at is null");
    Ok(tx.query_opt(&sql, &[&phone]).await?.as_ref().map(from_row))
}

pub async fn by_id(tx: &Transaction<'_>, id: Uuid) -> Result<Option<User>, AuthError> {
    let sql = format!("select {COLUMNS} from auth.users where id = $1 and deleted_at is null");
    Ok(tx.query_opt(&sql, &[&id]).await?.as_ref().map(from_row))
}

pub struct NewUser<'a> {
    pub email: Option<&'a str>,
    pub password_hash: Option<&'a str>,
    pub confirmed: bool,
    pub user_metadata: &'a Map<String, Value>,
    pub app_metadata: Map<String, Value>,
    pub role: &'a str,
}

/// Insert a user and, when it has an email, its email identity.
pub async fn create(tx: &Transaction<'_>, new: NewUser<'_>) -> Result<Uuid, AuthError> {
    let id = Uuid::new_v4();
    let mut app = new.app_metadata;
    let anonymous = new.email.is_none();
    if !anonymous {
        app.insert("provider".into(), "email".into());
        app.insert("providers".into(), json!(["email"]));
    }
    tx.execute(
        "insert into auth.users (id, email, encrypted_password, email_confirmed_at, raw_app_meta_data, \
         raw_user_meta_data, role, is_anonymous) \
         values ($1, $2, $3, case when $4 then now() end, $5, $6, $7, $8)",
        &[
            &id,
            &new.email,
            &new.password_hash,
            &new.confirmed,
            &Value::Object(app),
            &Value::Object(new.user_metadata.clone()),
            &new.role,
            &anonymous,
        ],
    )
    .await?;
    if let Some(email) = new.email {
        set_identity(tx, id, email).await?;
    }
    Ok(id)
}

/// Take the user's row before touching its sessions or tokens.
///
/// Every writer follows this order (user row first, then dependents), which is
/// what keeps concurrent requests for one account from deadlocking.
pub async fn lock(tx: &Transaction<'_>, user: Uuid) -> Result<(), AuthError> {
    tx.execute("select 1 from auth.users where id = $1 for no key update", &[&user]).await?;
    Ok(())
}

/// Create or update the user's email identity.
pub async fn set_identity(tx: &Transaction<'_>, user: Uuid, email: &str) -> Result<(), AuthError> {
    let data = json!({ "sub": user.to_string(), "email": email });
    tx.execute(
        "insert into auth.identities (id, provider_id, user_id, identity_data, provider) \
         values ($1, $2, $3, $4, 'email') \
         on conflict (provider_id, provider) do update set identity_data = $4, updated_at = now()",
        &[&Uuid::new_v4(), &user.to_string(), &user, &data],
    )
    .await?;
    refresh_providers(tx, user).await
}

/// Recompute the providers listed in `app_metadata` from the identities, so
/// that adding one never hides the others.
pub async fn refresh_providers(tx: &Transaction<'_>, user: Uuid) -> Result<(), AuthError> {
    tx.execute(
        "update auth.users u set updated_at = now(), raw_app_meta_data = u.raw_app_meta_data || \
           coalesce((select jsonb_build_object('provider', (array_agg(i.provider order by i.created_at))[1], \
                                               'providers', jsonb_agg(i.provider order by i.created_at)) \
                     from auth.identities i where i.user_id = u.id having count(*) > 0), '{}'::jsonb) \
         where u.id = $1",
        &[&user],
    )
    .await?;
    Ok(())
}

/// Shallow merge into a metadata column; a `null` value removes the key.
pub async fn merge_metadata(
    tx: &Transaction<'_>,
    user: Uuid,
    app: &Map<String, Value>,
    data: &Map<String, Value>,
) -> Result<(), AuthError> {
    let removed = |m: &Map<String, Value>| -> Vec<String> {
        m.iter().filter(|(_, v)| v.is_null()).map(|(k, _)| k.clone()).collect()
    };
    let kept = |m: &Map<String, Value>| -> Value {
        Value::Object(m.iter().filter(|(_, v)| !v.is_null()).map(|(k, v)| (k.clone(), v.clone())).collect())
    };
    if app.is_empty() && data.is_empty() {
        return Ok(());
    }
    tx.execute(
        "update auth.users set raw_app_meta_data = (raw_app_meta_data || $2) - $3::text[], \
         raw_user_meta_data = (raw_user_meta_data || $4) - $5::text[], updated_at = now() where id = $1",
        &[&user, &kept(app), &removed(app), &kept(data), &removed(data)],
    )
    .await?;
    Ok(())
}

/// The user object of the public API.
pub async fn to_json(tx: &Transaction<'_>, id: Uuid) -> Result<Value, AuthError> {
    // Metadata is added after stripping nulls so that client nulls survive.
    let row = tx
        .query_opt(
            "select jsonb_strip_nulls(jsonb_build_object( \
               'id', u.id, 'aud', u.aud, 'role', u.role, 'email', coalesce(u.email, ''), \
               'phone', coalesce(u.phone, ''), 'email_confirmed_at', u.email_confirmed_at, \
               'confirmed_at', u.confirmed_at, 'last_sign_in_at', u.last_sign_in_at, \
               'invited_at', u.invited_at, 'confirmation_sent_at', u.confirmation_sent_at, \
               'recovery_sent_at', u.recovery_sent_at, 'new_email', nullif(u.email_change, ''), \
               'email_change_sent_at', u.email_change_sent_at, 'banned_until', u.banned_until, \
               'phone_confirmed_at', u.phone_confirmed_at, 'new_phone', nullif(u.phone_change, ''), \
               'phone_change_sent_at', u.phone_change_sent_at, \
               'deleted_at', u.deleted_at, 'created_at', u.created_at, 'updated_at', u.updated_at, \
               'is_anonymous', u.is_anonymous)) \
             || jsonb_build_object( \
               'app_metadata', u.raw_app_meta_data, 'user_metadata', u.raw_user_meta_data, \
               'identities', coalesce((select jsonb_agg(jsonb_build_object( \
                   'identity_id', i.id, 'id', i.provider_id, 'user_id', i.user_id, \
                   'identity_data', i.identity_data, 'provider', i.provider, 'email', i.email, \
                   'last_sign_in_at', i.last_sign_in_at, 'created_at', i.created_at, \
                   'updated_at', i.updated_at) order by i.created_at) \
                 from auth.identities i where i.user_id = u.id), '[]'::jsonb)) \
             || coalesce((select jsonb_build_object('factors', jsonb_agg(jsonb_build_object( \
                   'id', f.id, 'friendly_name', nullif(f.friendly_name, ''), 'factor_type', f.factor_type, \
                   'status', f.status, 'created_at', f.created_at, 'updated_at', f.updated_at) \
                   order by f.created_at)) \
                 from auth.mfa_factors f where f.user_id = u.id having count(*) > 0), '{}'::jsonb) \
             from auth.users u where u.id = $1",
            &[&id],
        )
        .await?
        .ok_or_else(AuthError::user_not_found)?;
    Ok(row.get(0))
}

/// Append to the audit trail. Never pass secrets in `detail`.
pub async fn audit(tx: &Transaction<'_>, action: &str, user: Uuid) -> Result<(), AuthError> {
    let payload = json!({ "action": action, "actor_id": user.to_string() });
    tx.execute("insert into auth.audit_log_entries (payload) values ($1)", &[&payload]).await?;
    Ok(())
}
