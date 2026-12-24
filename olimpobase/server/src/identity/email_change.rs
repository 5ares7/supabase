//! Changing the address of an account.
//!
//! The new address must prove it receives mail. With secure email change (the
//! default, as upstream) the current address must also approve, so a stolen
//! session is not enough to move an account elsewhere.
//!
//! `auth.users.email_change_confirm_status` records which side has confirmed:
//! each side sets its own bit, so confirming one of them twice proves nothing
//! about the other.

use deadpool_postgres::Transaction;
use uuid::Uuid;

use super::{
    error::AuthError,
    links::{self, Challenge, Consumed, Issued, Kind},
    users,
};
use crate::AppState;

const NEW_CONFIRMED: i16 = 1;
const CURRENT_CONFIRMED: i16 = 2;

/// The pending change of a locked user.
struct Pending {
    current: Option<String>,
    target: Option<String>,
    confirmed: i16,
}

async fn pending(tx: &Transaction<'_>, user: Uuid) -> Result<Pending, AuthError> {
    users::lock(tx, user).await?;
    let row = tx
        .query_one(
            "select nullif(email, ''), nullif(email_change, ''), email_change_confirm_status \
             from auth.users where id = $1",
            &[&user],
        )
        .await?;
    Ok(Pending { current: row.get(0), target: row.get(1), confirmed: row.get(2) })
}

/// Point the pending change at `new_email`. A different target voids every
/// approval and link given for the previous one.
pub async fn set_target(tx: &Transaction<'_>, user: Uuid, new_email: &str) -> Result<(), AuthError> {
    let state = pending(tx, user).await?;
    if state.target.as_deref() == Some(new_email) {
        return Ok(());
    }
    tx.execute(
        "delete from auth.one_time_tokens where user_id = $1 and token_type in ('email_change', \
         'email_change_current')",
        &[&user],
    )
    .await?;
    tx.execute(
        "update auth.users set email_change = $2, email_change_confirm_status = 0, updated_at = now() \
         where id = $1",
        &[&user, &new_email],
    )
    .await?;
    Ok(())
}

/// Tokens for every side that still has to confirm, with the address each one
/// goes to.
pub async fn issue(
    state: &AppState,
    tx: &Transaction<'_>,
    user: Uuid,
    challenge: Option<&Challenge<'_>>,
) -> Result<Vec<(String, Issued)>, AuthError> {
    let change = pending(tx, user).await?;
    let Some(target) = change.target else {
        return Ok(Vec::new());
    };
    let mut sides = vec![(NEW_CONFIRMED, Kind::EmailChange, target)];
    if state.config.auth.secure_email_change
        && let Some(current) = change.current
    {
        sides.push((CURRENT_CONFIRMED, Kind::EmailChangeCurrent, current));
    }
    let mut issued = Vec::with_capacity(sides.len());
    for (bit, kind, to) in sides {
        if change.confirmed & bit == 0 {
            let token = links::issue(state, tx, user, kind, &to, challenge).await?;
            issued.push((to, token));
        }
    }
    Ok(issued)
}

/// Whether using a token finished the change.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Changed,
    AwaitingOther,
}

pub async fn confirm(state: &AppState, tx: &Transaction<'_>, token: &Consumed) -> Result<Outcome, AuthError> {
    let change = pending(tx, token.user).await?;
    let target = change.target.ok_or_else(AuthError::otp_expired)?;
    let (bit, expected) = if token.kind == Kind::EmailChange {
        (NEW_CONFIRMED, Some(&target))
    } else {
        (CURRENT_CONFIRMED, change.current.as_ref())
    };
    if expected != Some(&token.email) {
        return Err(AuthError::otp_expired());
    }
    let confirmed = change.confirmed | bit;
    let needs_both = state.config.auth.secure_email_change && change.current.is_some();
    let required = if needs_both { NEW_CONFIRMED | CURRENT_CONFIRMED } else { NEW_CONFIRMED };
    if confirmed & required != required {
        tx.execute("update auth.users set email_change_confirm_status = $2 where id = $1", &[&token.user, &confirmed])
            .await?;
        return Ok(Outcome::AwaitingOther);
    }
    apply(tx, token.user, &target).await?;
    Ok(Outcome::Changed)
}

/// Make `email` the account's proven address.
pub async fn apply(tx: &Transaction<'_>, user: Uuid, email: &str) -> Result<(), AuthError> {
    tx.execute(
        "update auth.users set email = $2, email_change = '', email_change_confirm_status = 0, \
         email_confirmed_at = now(), is_anonymous = false, updated_at = now(), \
         raw_app_meta_data = raw_app_meta_data || '{\"provider\":\"email\",\"providers\":[\"email\"]}' \
         where id = $1",
        &[&user, &email],
    )
    .await?;
    tx.execute(
        "delete from auth.one_time_tokens where user_id = $1 and token_type in ('email_change', \
         'email_change_current')",
        &[&user],
    )
    .await?;
    users::set_identity(tx, user, email).await
}
