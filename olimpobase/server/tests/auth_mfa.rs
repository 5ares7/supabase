//! TOTP second factor against a real Postgres. Owns `ob_test_auth_mfa`.

mod client;
mod common;

use std::time::{SystemTime, UNIX_EPOCH};

use axum::{
    Router,
    http::{Method, StatusCode},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use client::{Reply, json as call, key};
use hmac::{Hmac, KeyInit, Mac};
use serde_json::{Value, json};

const DB: &str = "ob_test_auth_mfa";
const PASSWORD: &str = "correct horse battery";

async fn app() -> Router {
    let mut config = common::config(DB);
    config.auth.autoconfirm = true;
    common::router(DB, "", config).await
}

async fn db() -> tokio_postgres::Client {
    common::admin_client(&common::admin_url_for(DB)).await
}

fn decode32(text: &str) -> Vec<u8> {
    let (mut out, mut buffer, mut bits) = (Vec::new(), 0_u32, 0);
    for c in text.chars() {
        let value = "ABCDEFGHIJKLMNOPQRSTUVWXYZ234567".find(c).unwrap();
        buffer = (buffer << 5 | u32::try_from(value).unwrap()) & 0xFFFF;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
        }
    }
    out
}

/// What an authenticator app would show, `offset` steps from now.
fn totp(secret: &str, offset: i64) -> String {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
    let step = (now / 30).checked_add_signed(offset).unwrap();
    let mut mac = Hmac::<sha1::Sha1>::new_from_slice(&decode32(secret)).unwrap();
    mac.update(&step.to_be_bytes());
    let digest = mac.finalize().into_bytes();
    let at = usize::from(digest[19] & 15);
    let word = u32::from_be_bytes(digest[at..at + 4].try_into().unwrap()) & 0x7FFF_FFFF;
    format!("{:06}", word % 1_000_000)
}

/// A code that is certainly none of the three the server accepts.
fn wrong(secret: &str) -> String {
    let valid = [totp(secret, -1), totp(secret, 0), totp(secret, 1), totp(secret, 2)];
    (0..).map(|n| format!("{n:06}")).find(|c| !valid.contains(c)).unwrap()
}

fn claims(session: &Value) -> Value {
    let payload = session["access_token"].as_str().unwrap().split('.').nth(1).unwrap().to_owned();
    serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).unwrap()).unwrap()
}

async fn signup(app: &Router, email: &str) -> Value {
    let r = call(app, Method::POST, "/auth/v1/signup", None, json!({ "email": email, "password": PASSWORD })).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    r.body
}

async fn login(app: &Router, email: &str) -> Value {
    let body = json!({ "email": email, "password": PASSWORD });
    call(app, Method::POST, "/auth/v1/token?grant_type=password", None, body).await.body
}

async fn post(app: &Router, session: &Value, uri: &str, body: Value) -> Reply {
    call(app, Method::POST, uri, session["access_token"].as_str(), body).await
}

async fn enroll(app: &Router, session: &Value, name: &str) -> (String, String) {
    let r = post(app, session, "/auth/v1/factors", json!({ "factor_type": "totp", "friendly_name": name })).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert!(r.body["totp"]["qr_code"].as_str().unwrap().contains("<svg"));
    assert!(r.body["totp"]["uri"].as_str().unwrap().starts_with("otpauth://totp/"));
    (r.text("id").to_owned(), r.body["totp"]["secret"].as_str().unwrap().to_owned())
}

async fn attempt(app: &Router, session: &Value, factor: &str, code: &str) -> Reply {
    let r = post(app, session, &format!("/auth/v1/factors/{factor}/challenge"), json!({})).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let body = json!({ "challenge_id": r.body["id"], "code": code });
    post(app, session, &format!("/auth/v1/factors/{factor}/verify"), body).await
}

#[tokio::test]
async fn a_verified_factor_raises_the_session_and_guards_credentials() {
    let app = app().await;
    let session = signup(&app, "mfa@example.com").await;
    let other = login(&app, "mfa@example.com").await;
    let (factor, secret) = enroll(&app, &session, "phone app").await;
    let r =
        post(&app, &session, "/auth/v1/factors", json!({ "factor_type": "totp", "friendly_name": "phone app" })).await;
    assert_eq!(r.text("code"), "mfa_factor_name_conflict");
    let stored: Vec<u8> = db()
        .await
        .query_one("select secret from auth.mfa_factors where id::text = $1", &[&factor])
        .await
        .unwrap()
        .get(0);
    assert!(!stored.windows(20).any(|w| w == decode32(&secret)), "secret stored in the clear");

    let r = attempt(&app, &session, &factor, &wrong(&secret)).await;
    assert_eq!(r.text("code"), "mfa_verification_failed");
    let code = totp(&secret, 0);
    let raised = attempt(&app, &session, &factor, &code).await;
    assert_eq!(raised.status, StatusCode::OK, "{}", raised.body);
    assert_eq!(claims(&raised.body)["aal"], "aal2");
    assert_eq!(claims(&raised.body)["amr"][0]["method"], "totp");
    assert_eq!(raised.body["user"]["factors"][0]["status"], "verified");
    // Sessions that never proved the factor end when it is first verified.
    let body = json!({ "refresh_token": other["refresh_token"] });
    let r = call(&app, Method::POST, "/auth/v1/token?grant_type=refresh_token", None, body).await;
    assert_eq!(r.text("code"), "refresh_token_not_found");
    // The level survives a refresh.
    let body = json!({ "refresh_token": raised.body["refresh_token"] });
    let refreshed = call(&app, Method::POST, "/auth/v1/token?grant_type=refresh_token", None, body).await;
    assert_eq!(claims(&refreshed.body)["aal"], "aal2", "{}", refreshed.body);
    // A code is good once.
    let r = attempt(&app, &refreshed.body, &factor, &code).await;
    assert_eq!(r.text("code"), "mfa_verification_failed");

    let first_factor_only = login(&app, "mfa@example.com").await;
    assert_eq!(claims(&first_factor_only)["aal"], "aal1");
    let token = first_factor_only["access_token"].as_str();
    for body in [json!({ "password": "attacker password" }), json!({ "email": "thief@example.com" })] {
        let r = call(&app, Method::PUT, "/auth/v1/user", token, body).await;
        assert_eq!(r.text("code"), "insufficient_aal", "{}", r.body);
    }
    let r = post(&app, &first_factor_only, "/auth/v1/factors", json!({ "factor_type": "totp" })).await;
    assert_eq!(r.text("code"), "insufficient_aal");
    let uri = format!("/auth/v1/factors/{factor}");
    let r = call(&app, Method::DELETE, &uri, token, Value::Null).await;
    assert_eq!(r.text("code"), "insufficient_aal");

    // Another user can neither challenge nor remove it.
    let stranger = signup(&app, "stranger@example.com").await;
    let r = post(&app, &stranger, &format!("{uri}/challenge"), json!({})).await;
    assert_eq!(r.text("code"), "mfa_factor_not_found");

    let token = refreshed.body["access_token"].as_str();
    let r = call(&app, Method::DELETE, &uri, token, Value::Null).await;
    assert_eq!(r.body["id"], factor.as_str(), "{}", r.body);
    let body = json!({ "refresh_token": refreshed.body["refresh_token"] });
    let lowered = call(&app, Method::POST, "/auth/v1/token?grant_type=refresh_token", None, body).await;
    assert_eq!(claims(&lowered.body)["aal"], "aal1", "{}", lowered.body);
}

#[tokio::test]
async fn guessing_locks_the_factor_and_admins_can_remove_it() {
    let app = app().await;
    let session = signup(&app, "guess@example.com").await;
    let (factor, secret) = enroll(&app, &session, "").await;
    for _ in 0..5 {
        let r = attempt(&app, &session, &factor, &wrong(&secret)).await;
        assert_eq!(r.text("code"), "mfa_verification_failed", "{}", r.body);
    }
    let r = attempt(&app, &session, &factor, &totp(&secret, 0)).await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "{}", r.body);

    let admin = key("service_role");
    let id = session["user"]["id"].as_str().unwrap();
    let uri = format!("/auth/v1/admin/users/{id}/factors");
    let r = call(&app, Method::GET, &uri, session["access_token"].as_str(), Value::Null).await;
    assert_eq!(r.text("code"), "not_admin");
    let r = call(&app, Method::GET, &uri, Some(&admin), Value::Null).await;
    assert_eq!(r.body[0]["id"], factor.as_str(), "{}", r.body);
    let r = call(&app, Method::DELETE, &format!("{uri}/{factor}"), Some(&admin), Value::Null).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let r = call(&app, Method::GET, &uri, Some(&admin), Value::Null).await;
    assert_eq!(r.body, json!([]));
}

#[tokio::test]
async fn challenges_expire_and_belong_to_their_factor() {
    let app = app().await;
    let session = signup(&app, "expiry@example.com").await;
    let (factor, secret) = enroll(&app, &session, "a").await;
    let (second, _) = enroll(&app, &session, "b").await;
    let r = post(&app, &session, &format!("/auth/v1/factors/{factor}/challenge"), json!({})).await;
    let challenge = r.text("id").to_owned();
    let body = json!({ "challenge_id": challenge, "code": totp(&secret, 0) });
    let r = post(&app, &session, &format!("/auth/v1/factors/{second}/verify"), body.clone()).await;
    assert_eq!(r.text("code"), "mfa_challenge_expired", "{}", r.body);
    db().await
        .execute(
            "update auth.mfa_challenges set expires_at = now() - interval '1 second' where id::text = $1",
            &[&challenge],
        )
        .await
        .unwrap();
    let r = post(&app, &session, &format!("/auth/v1/factors/{factor}/verify"), body).await;
    assert_eq!(r.text("code"), "mfa_challenge_expired", "{}", r.body);
    // Verifying one factor discards the enrollments that were abandoned.
    let r = attempt(&app, &session, &factor, &totp(&secret, 0)).await;
    assert_eq!(r.body["user"]["factors"].as_array().unwrap().len(), 1, "{}", r.body);
}
