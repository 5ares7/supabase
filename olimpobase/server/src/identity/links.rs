//! One-time tokens (email links and six digit codes) and the PKCE flow state.

use deadpool_postgres::Transaction;
use uuid::Uuid;

use super::{error::AuthError, users};
use crate::{AppState, crypto};

const LIFETIME_SECS: f64 = 3600.0;
const SEND_COOLDOWN_SECS: f64 = 60.0;
const MAX_CODE_ATTEMPTS: i32 = 5;
const AUTH_CODE_LIFETIME_SECS: f64 = 300.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Confirmation,
    Magiclink,
    Recovery,
    Invite,
    EmailChange,
    /// Approval of an email change by the address being replaced.
    EmailChangeCurrent,
    /// Code that lets a signed in user change the password.
    Reauthentication,
    /// Code for signing in with a phone number.
    Sms,
    /// Code that proves a new phone number.
    PhoneChange,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Confirmation => "confirmation",
            Self::Magiclink => "magiclink",
            Self::Recovery => "recovery",
            Self::Invite => "invite",
            Self::EmailChange => "email_change",
            Self::EmailChangeCurrent => "email_change_current",
            Self::Reauthentication => "reauthentication",
            Self::Sms => "sms",
            Self::PhoneChange => "phone_change",
        }
    }

    /// The `type` query value of the email link.
    pub fn link_type(self) -> &'static str {
        match self {
            Self::Confirmation => "signup",
            Self::Magiclink => "magiclink",
            Self::Recovery => "recovery",
            Self::Invite => "invite",
            Self::EmailChange | Self::EmailChangeCurrent => "email_change",
            Self::Reauthentication => "reauthentication",
            Self::Sms => "sms",
            Self::PhoneChange => "phone_change",
        }
    }

    /// Stored kinds that satisfy a verification `type` sent by a client.
    pub fn accepted(verify_type: &str) -> Result<&'static [Self], AuthError> {
        Ok(match verify_type {
            "signup" => &[Self::Confirmation],
            "email" | "magiclink" => &[Self::Magiclink, Self::Confirmation],
            "recovery" => &[Self::Recovery],
            "invite" => &[Self::Invite],
            "email_change" => &[Self::EmailChange, Self::EmailChangeCurrent],
            _ => return Err(AuthError::validation("Unsupported verification type")),
        })
    }
}

pub struct Issued {
    pub kind: Kind,
    pub token: String,
    pub code: String,
}

/// PKCE parameters sent by the client with the request that triggers an email.
pub struct Challenge<'a> {
    pub challenge: &'a str,
    pub method: &'static str,
}

impl<'a> Challenge<'a> {
    pub fn parse(challenge: Option<&'a str>, method: Option<&str>) -> Result<Option<Self>, AuthError> {
        let Some(challenge) = challenge.filter(|c| !c.is_empty()) else {
            return Ok(None);
        };
        if !(43..=128).contains(&challenge.len()) {
            return Err(AuthError::validation("Invalid code_challenge"));
        }
        let method = match method.map(str::to_ascii_lowercase).as_deref() {
            Some("s256") => "s256",
            None | Some("" | "plain") => "plain",
            Some(_) => return Err(AuthError::validation("Invalid code_challenge_method")),
        };
        Ok(Some(Self { challenge, method }))
    }
}

/// Codes have only a million values, so their hash is keyed with the server
/// secret and bound to the user and kind.
fn code_hash(state: &AppState, user: Uuid, kind: Kind, code: &str) -> Result<String, AuthError> {
    let data = format!("otp:{user}:{}:{code}", kind.name());
    Ok(hex::encode(crypto::hmac_sha256(state.config.jwt_secret.as_bytes(), data.as_bytes())?))
}

/// Whether an email of this kind was sent too recently to send another.
///
/// Holds a lock until the transaction ends, so that parallel requests cannot
/// all pass the check before any of them has recorded its send.
pub async fn cooling_down(tx: &Transaction<'_>, user: Uuid, kind: Kind) -> Result<bool, AuthError> {
    tx.execute("select pg_advisory_xact_lock(hashtextextended($1 || $2, 0))", &[&user.to_string(), &kind.name()])
        .await?;
    let row = tx
        .query_opt(
            "select 1 from auth.one_time_tokens where user_id = $1 and token_type = $2 \
             and created_at > now() - make_interval(secs => $3)",
            &[&user, &kind.name(), &SEND_COOLDOWN_SECS],
        )
        .await?;
    Ok(row.is_some())
}

/// Replace the user's token of this kind with a fresh one.
pub async fn issue(
    state: &AppState,
    tx: &Transaction<'_>,
    user: Uuid,
    kind: Kind,
    email: &str,
    challenge: Option<&Challenge<'_>>,
) -> Result<Issued, AuthError> {
    users::lock(tx, user).await?;
    let token = crypto::random_token();
    let code = format!("{:06}", rand::random_range(0..1_000_000u32));
    let flow = match challenge {
        Some(c) => {
            let id = Uuid::new_v4();
            tx.execute(
                "insert into auth.flow_state (id, user_id, code_challenge, code_challenge_method, \
                 authentication_method) values ($1, $2, $3, $4, $5)",
                &[&id, &user, &c.challenge, &c.method, &kind.link_type()],
            )
            .await?;
            Some(id)
        }
        None => None,
    };
    tx.execute(
        "insert into auth.one_time_tokens (id, user_id, token_type, token_hash, code_hash, relates_to, \
           flow_state_id, expires_at) \
         values ($1, $2, $3, $4, $5, $6, $7, now() + make_interval(secs => $8)) \
         on conflict (user_id, token_type) do update set token_hash = $4, code_hash = $5, relates_to = $6, \
           flow_state_id = $7, expires_at = excluded.expires_at, attempts = 0, created_at = now()",
        &[
            &Uuid::new_v4(),
            &user,
            &kind.name(),
            &crypto::sha256_hex(&token),
            &code_hash(state, user, kind, &code)?,
            &email,
            &flow,
            &LIFETIME_SECS,
        ],
    )
    .await?;
    let sent_column = match kind {
        Kind::Confirmation | Kind::Invite | Kind::Magiclink | Kind::Sms => "confirmation_sent_at",
        Kind::Recovery => "recovery_sent_at",
        Kind::EmailChange | Kind::EmailChangeCurrent => "email_change_sent_at",
        Kind::Reauthentication => "reauthentication_sent_at",
        Kind::PhoneChange => "phone_change_sent_at",
    };
    tx.execute(&format!("update auth.users set {sent_column} = now() where id = $1"), &[&user]).await?;
    Ok(Issued { kind, token, code })
}

/// A token that has just been used up.
pub struct Consumed {
    pub user: Uuid,
    pub kind: Kind,
    pub email: String,
    pub flow: Option<Uuid>,
}

fn consumed(row: &tokio_postgres::Row, kind: Kind) -> Consumed {
    Consumed { user: row.get(0), kind, email: row.get(1), flow: row.get(2) }
}

/// Use up the long token of an email link. Single use is guaranteed by the delete.
pub async fn consume_token(tx: &Transaction<'_>, kinds: &[Kind], token: &str) -> Result<Option<Consumed>, AuthError> {
    let hash = crypto::sha256_hex(token);
    let Some(owner) = tx.query_opt("select user_id from auth.one_time_tokens where token_hash = $1", &[&hash]).await?
    else {
        return Ok(None);
    };
    users::lock(tx, owner.get(0)).await?;
    for &kind in kinds {
        let row = tx
            .query_opt(
                "delete from auth.one_time_tokens where token_hash = $1 and token_type = $2 and expires_at > now() \
                 returning user_id, relates_to, flow_state_id",
                &[&hash, &kind.name()],
            )
            .await?;
        if let Some(row) = row {
            return Ok(Some(consumed(&row, kind)));
        }
    }
    Ok(None)
}

/// Use up a six digit code. Wrong guesses are counted, so the caller must
/// commit even when this returns `None`.
pub async fn consume_code(
    state: &AppState,
    tx: &Transaction<'_>,
    kinds: &[Kind],
    email: &str,
    code: &str,
) -> Result<Option<Consumed>, AuthError> {
    for &kind in kinds {
        // Either side of an email change is named by the address the token
        // was sent to.
        let user = if matches!(kind, Kind::EmailChange | Kind::EmailChangeCurrent) {
            tx.query_opt(
                "select user_id from auth.one_time_tokens where token_type = $2 and relates_to = $1 \
                 order by created_at desc limit 1",
                &[&email, &kind.name()],
            )
            .await?
            .map(|r| r.get::<_, Uuid>(0))
        } else {
            users::by_email(tx, email).await?.map(|u| u.id)
        };
        let Some(user) = user else { continue };
        if let Some(found) = consume_user_code(state, tx, user, kind, code).await? {
            return Ok(Some(found));
        }
    }
    Ok(None)
}

/// [`consume_code`] for a user already identified.
pub async fn consume_user_code(
    state: &AppState,
    tx: &Transaction<'_>,
    user: Uuid,
    kind: Kind,
    code: &str,
) -> Result<Option<Consumed>, AuthError> {
    users::lock(tx, user).await?;
    let Some(row) = tx
        .query_opt(
            "update auth.one_time_tokens set attempts = attempts + 1 \
             where user_id = $1 and token_type = $2 and expires_at > now() and attempts < $3 \
             returning user_id, relates_to, flow_state_id, code_hash",
            &[&user, &kind.name(), &MAX_CODE_ATTEMPTS],
        )
        .await?
    else {
        return Ok(None);
    };
    let expected: String = row.get(3);
    if !crypto::constant_time_eq(expected.as_bytes(), code_hash(state, user, kind, code)?.as_bytes()) {
        return Ok(None);
    }
    tx.execute("delete from auth.one_time_tokens where user_id = $1 and token_type = $2", &[&user, &kind.name()])
        .await?;
    Ok(Some(consumed(&row, kind)))
}

/// Turn a verified PKCE flow into the authorization code sent to the client.
pub async fn issue_auth_code(tx: &Transaction<'_>, flow: Uuid) -> Result<String, AuthError> {
    let code = crypto::random_token();
    tx.execute(
        "update auth.flow_state set auth_code_hash = $2, auth_code_issued_at = now() where id = $1",
        &[&flow, &crypto::sha256_hex(&code)],
    )
    .await?;
    Ok(code)
}

/// What an authorization code stood for.
pub struct Redeemed {
    pub user: Uuid,
    pub method: String,
    pub flow: Uuid,
    /// Sealed provider tokens of an external sign in.
    pub provider_tokens: Option<Vec<u8>>,
}

pub async fn redeem_auth_code(tx: &Transaction<'_>, code: &str, verifier: &str) -> Result<Redeemed, AuthError> {
    let row = tx
        .query_opt(
            "delete from auth.flow_state where auth_code_hash = $1 \
             and auth_code_issued_at > now() - make_interval(secs => $2) \
             returning user_id, authentication_method, code_challenge, code_challenge_method, id, provider_tokens",
            &[&crypto::sha256_hex(code), &AUTH_CODE_LIFETIME_SECS],
        )
        .await?
        .ok_or_else(AuthError::flow_state_not_found)?;
    let (challenge, method): (String, String) = (row.get(2), row.get(3));
    if !verifier_matches(&challenge, &method, verifier) {
        // Returning early rolls the delete back: a guess does not burn the code.
        return Err(AuthError::bad_code_verifier());
    }
    Ok(Redeemed { user: row.get(0), method: row.get(1), flow: row.get(4), provider_tokens: row.get(5) })
}

fn verifier_matches(challenge: &str, method: &str, verifier: &str) -> bool {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use sha2::{Digest, Sha256};

    let computed = if method == "s256" {
        URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
    } else {
        verifier.to_owned()
    };
    crypto::constant_time_eq(computed.as_bytes(), challenge.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    // RFC 7636, appendix B.
    const VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
    const CHALLENGE: &str = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";

    #[test]
    fn matches_pkce_verifiers() {
        assert!(verifier_matches(CHALLENGE, "s256", VERIFIER));
        assert!(!verifier_matches(CHALLENGE, "s256", "other"));
        assert!(!verifier_matches(CHALLENGE, "plain", VERIFIER));
        assert!(Challenge::parse(Some("short"), Some("s256")).is_err());
        assert!(Challenge::parse(None, None).unwrap().is_none());
    }

    #[test]
    fn verification_types_map_to_stored_kinds() {
        assert!(Kind::accepted("email").unwrap().contains(&Kind::Confirmation));
        assert_eq!(Kind::accepted("recovery").unwrap(), [Kind::Recovery]);
        assert!(Kind::accepted("sms").is_err(), "phone codes are looked up by phone, not email");
    }
}
