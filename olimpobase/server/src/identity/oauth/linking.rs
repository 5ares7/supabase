//! Which account a proven provider identity belongs to.
//!
//! An identity already on record names its user. Otherwise the provider must
//! say the email address is verified before it is trusted to reach an existing
//! account or to create one.

use deadpool_postgres::Transaction;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::{
    super::{error::AuthError, session, users},
    provider::Profile,
};
use crate::AppState;

fn identity_data(state: &AppState, profile: &Profile) -> Value {
    let mut data = profile.claims.clone();
    data.insert("sub".into(), profile.subject.clone().into());
    if let Some(email) = &profile.email {
        data.insert("email".into(), email.clone().into());
    }
    data.insert("email_verified".into(), profile.email_verified.into());
    data.entry("iss").or_insert_with(|| format!("{}/auth/v1", state.config.external_url).into());
    Value::Object(data)
}

async fn owner(tx: &Transaction<'_>, provider: &str, subject: &str) -> Result<Option<Uuid>, AuthError> {
    let row = tx
        .query_opt(
            "select user_id from auth.identities where provider = $1 and provider_id = $2",
            &[&provider, &subject],
        )
        .await?;
    Ok(row.map(|r| r.get(0)))
}

async fn attach(
    tx: &Transaction<'_>,
    user: Uuid,
    provider: &str,
    subject: &str,
    data: &Value,
) -> Result<(), AuthError> {
    let inserted = tx
        .execute(
            "insert into auth.identities (id, provider_id, user_id, identity_data, provider) \
             values ($1, $2, $3, $4, $5) on conflict (provider_id, provider) do nothing",
            &[&Uuid::new_v4(), &subject, &user, data, &provider],
        )
        .await?;
    if inserted == 0 {
        // Someone else attached it between the lookup and here.
        return Err(AuthError::identity_already_exists());
    }
    users::refresh_providers(tx, user).await?;
    users::audit(tx, "identity_linked", user).await
}

/// Add the identity to the account that asked for it.
pub async fn link(
    state: &AppState,
    tx: &Transaction<'_>,
    user: Uuid,
    provider: &str,
    profile: &Profile,
) -> Result<(), AuthError> {
    users::lock(tx, user).await?;
    if owner(tx, provider, &profile.subject).await?.is_some() {
        return Err(AuthError::identity_already_exists());
    }
    attach(tx, user, provider, &profile.subject, &identity_data(state, profile)).await?;
    // An anonymous account gains a permanent way in.
    tx.execute("update auth.users set is_anonymous = false where id = $1", &[&user]).await?;
    Ok(())
}

/// The account to sign in, creating or linking it as the rules allow.
pub async fn sign_in(
    state: &AppState,
    tx: &Transaction<'_>,
    provider: &str,
    profile: &Profile,
) -> Result<Uuid, AuthError> {
    let data = identity_data(state, profile);
    let user = if let Some(user) = owner(tx, provider, &profile.subject).await? {
        users::lock(tx, user).await?;
        tx.execute(
            "update auth.identities set identity_data = $3, updated_at = now() \
             where provider = $1 and provider_id = $2",
            &[&provider, &profile.subject, &data],
        )
        .await?;
        user
    } else {
        if profile.email.is_some() && !profile.email_verified {
            return Err(AuthError::provider_email_needs_verification());
        }
        let existing = match &profile.email {
            Some(email) => users::by_email(tx, email).await?,
            None => None,
        };
        match existing {
            Some(found) => {
                users::lock(tx, found.id).await?;
                if !found.confirmed {
                    // Whoever registered this address never proved it was
                    // theirs: nothing they set up survives.
                    tx.execute(
                        "update auth.users set email_confirmed_at = now(), encrypted_password = null, \
                         updated_at = now() where id = $1",
                        &[&found.id],
                    )
                    .await?;
                    session::revoke_all(tx, found.id, None).await?;
                    tx.execute("delete from auth.one_time_tokens where user_id = $1", &[&found.id]).await?;
                }
                attach(tx, found.id, provider, &profile.subject, &data).await?;
                found.id
            }
            None => create(state, tx, provider, profile, &data).await?,
        }
    };
    let banned = users::by_id(tx, user).await?.is_none_or(|u| u.banned);
    if banned {
        return Err(AuthError::user_banned());
    }
    let mut metadata = profile.claims.clone();
    metadata.insert("sub".into(), profile.subject.clone().into());
    metadata.insert("email_verified".into(), profile.email_verified.into());
    if let Some(email) = &profile.email {
        metadata.insert("email".into(), email.clone().into());
    }
    // Fills gaps only: the user's own edits win over the provider.
    tx.execute(
        "update auth.users set raw_user_meta_data = $2::jsonb || raw_user_meta_data where id = $1",
        &[&user, &Value::Object(metadata)],
    )
    .await?;
    Ok(user)
}

async fn create(
    state: &AppState,
    tx: &Transaction<'_>,
    provider: &str,
    profile: &Profile,
    data: &Value,
) -> Result<Uuid, AuthError> {
    if state.config.auth.disable_signup {
        return Err(AuthError::signup_disabled());
    }
    let id = Uuid::new_v4();
    tx.execute(
        "insert into auth.users (id, email, email_confirmed_at, raw_app_meta_data, raw_user_meta_data) \
         values ($1, $2, case when $2::text is not null then now() end, $3, $4)",
        &[&id, &profile.email, &json!({}), &Value::Object(Map::new())],
    )
    .await?;
    attach(tx, id, provider, &profile.subject, data).await?;
    users::audit(tx, "user_signedup", id).await?;
    Ok(id)
}

/// Remove one way of signing in, never the last one.
pub async fn unlink(tx: &Transaction<'_>, user: Uuid, identity: Uuid) -> Result<(), AuthError> {
    let count: i64 = tx.query_one("select count(*) from auth.identities where user_id = $1", &[&user]).await?.get(0);
    let found =
        tx.query_opt("select 1 from auth.identities where id = $1 and user_id = $2", &[&identity, &user]).await?;
    if found.is_none() {
        return Err(AuthError::identity_not_found());
    }
    if count < 2 {
        return Err(AuthError::single_identity_not_deletable());
    }
    tx.execute("delete from auth.identities where id = $1", &[&identity]).await?;
    users::refresh_providers(tx, user).await?;
    users::audit(tx, "identity_unlinked", user).await
}
