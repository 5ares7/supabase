//! Phone sign in and the access token hook. Owns `ob_test_auth_phone`.

mod client;
mod common;

use std::sync::{Arc, Mutex};

use axum::{
    Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, Method, StatusCode},
    routing::post,
};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use client::{Reply, json as call, key};
use hmac::{Hmac, KeyInit, Mac};
use olimpobase::config::SmsHook;
use serde_json::{Value, json};
use sha2::Sha256;

const DB: &str = "ob_test_auth_phone";
const PASSWORD: &str = "correct horse battery";
const HOOK_KEY: &[u8] = b"sms-hook-signing-key-for-tests";
const FIXTURES: &str = "
create function public.add_plan(event jsonb) returns jsonb language plpgsql as $$
begin
  if event->'claims'->>'phone' = '34600000666' then
    return jsonb_build_object('error', jsonb_build_object('http_code', 403, 'message', 'no'));
  elsif event->'claims'->>'phone' = '34600000667' then
    return jsonb_build_object('claims', (event->'claims') - 'session_id');
  end if;
  return jsonb_set(event, '{claims,plan}', to_jsonb('pro-' || (event->>'authentication_method')));
end $$;
revoke execute on function public.add_plan(jsonb) from public;
grant execute on function public.add_plan(jsonb) to supabase_auth_admin;
";

/// Verified messages, as (phone, code).
#[derive(Clone, Default)]
struct Inbox(Arc<Mutex<Vec<(String, String)>>>);

impl Inbox {
    fn code(&self, phone: &str) -> String {
        let sent = self.0.lock().unwrap();
        sent.iter().rev().find(|(to, _)| to == phone).unwrap_or_else(|| panic!("nothing sent to {phone}")).1.clone()
    }

    fn count(&self, phone: &str) -> usize {
        self.0.lock().unwrap().iter().filter(|(to, _)| to == phone).count()
    }
}

/// The operator's endpoint: checks the signature like a Standard Webhooks library.
async fn receive(State(inbox): State<Inbox>, headers: HeaderMap, body: Bytes) -> StatusCode {
    let text = |name: &str| headers[name].to_str().unwrap().to_owned();
    let mut mac = Hmac::<Sha256>::new_from_slice(HOOK_KEY).unwrap();
    mac.update(format!("{}.{}.", text("webhook-id"), text("webhook-timestamp")).as_bytes());
    mac.update(&body);
    let signature = STANDARD.decode(text("webhook-signature").strip_prefix("v1,").unwrap()).unwrap();
    mac.verify_slice(&signature).expect("signature");
    let message: Value = serde_json::from_slice(&body).unwrap();
    let phone = message["user"]["phone"].as_str().unwrap().to_owned();
    if phone == "34600000500" {
        return StatusCode::BAD_GATEWAY;
    }
    inbox.0.lock().unwrap().push((phone, message["sms"]["otp"].as_str().unwrap().to_owned()));
    StatusCode::OK
}

async fn app(hook: Option<&str>) -> (Router, Inbox) {
    let inbox = Inbox::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let endpoint = Router::new().route("/", post(receive)).with_state(inbox.clone());
    tokio::spawn(async move { axum::serve(listener, endpoint).await });
    let mut config = common::config(DB);
    config.auth.autoconfirm = true;
    config.auth.sms_hook = Some(SmsHook { url, secret: format!("v1,whsec_{}", STANDARD.encode(HOOK_KEY)) });
    config.auth.access_token_hook = hook.map(|name| olimpobase::config::qualified_name(name.into()).unwrap());
    (common::router(DB, FIXTURES, config).await, inbox)
}

async fn post_json(app: &Router, uri: &str, body: Value) -> Reply {
    call(app, Method::POST, uri, None, body).await
}

async fn verify(app: &Router, kind: &str, phone: &str, code: &str) -> Reply {
    post_json(app, "/auth/v1/verify", json!({ "type": kind, "phone": phone, "token": code })).await
}

async fn password(app: &Router, login: Value) -> Reply {
    let mut body = login;
    if body.get("password").is_none() {
        body["password"] = PASSWORD.into();
    }
    post_json(app, "/auth/v1/token?grant_type=password", body).await
}

async fn admin(app: &Router, method: Method, uri: &str, body: Value) -> Reply {
    call(app, method, uri, Some(&key("service_role")), body).await
}

fn claims(session: &Value) -> Value {
    let payload = session["access_token"].as_str().unwrap().split('.').nth(1).unwrap().to_owned();
    serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).unwrap()).unwrap()
}

#[tokio::test]
async fn a_code_signs_in_and_creates_the_account() {
    let (app, inbox) = app(None).await;
    let r = post_json(&app, "/auth/v1/otp", json!({ "phone": "+34 600-000-001" })).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let code = inbox.code("34600000001");
    let wrong = if code == "000000" { "000001" } else { "000000" };
    assert_eq!(verify(&app, "sms", "+34600000001", wrong).await.status, StatusCode::FORBIDDEN);
    let r = verify(&app, "sms", "+34600000001", &code).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.body["user"]["phone"], "34600000001");
    assert_eq!(r.body["user"]["app_metadata"]["providers"], json!(["phone"]));
    assert_eq!(claims(&r.body)["phone"], "34600000001");
    assert_eq!(verify(&app, "sms", "+34600000001", &code).await.status, StatusCode::FORBIDDEN, "single use");
    // Unknown numbers are not revealed, and nothing is sent to them.
    let r = post_json(&app, "/auth/v1/otp", json!({ "phone": "+34600000002", "create_user": false })).await;
    assert_eq!((r.status, inbox.count("34600000002")), (StatusCode::OK, 0));
    for bad in ["12", "+0123456789", "+34abc000000", "+1234567890123456"] {
        let r = post_json(&app, "/auth/v1/otp", json!({ "phone": bad })).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{bad}");
    }
}

#[tokio::test]
async fn sign_up_with_a_password_needs_the_code() {
    let (app, inbox) = app(None).await;
    let phone = "+34600000010";
    let signup = json!({ "phone": phone, "password": PASSWORD, "data": { "name": "Ñu" } });
    let r = post_json(&app, "/auth/v1/signup", signup.clone()).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert!(r.body.get("access_token").is_none());
    let r = password(&app, json!({ "phone": phone })).await;
    assert_eq!(r.body["code"], "phone_not_confirmed");
    let r = verify(&app, "sms", phone, &inbox.code("34600000010")).await;
    assert_eq!(r.body["user"]["user_metadata"]["name"], "Ñu");
    assert_eq!(password(&app, json!({ "phone": phone })).await.status, StatusCode::OK);
    let r = password(&app, json!({ "phone": phone, "password": "not the password" })).await;
    assert_eq!(r.body["code"], "invalid_credentials");
    // Taken: same shape, no message, password untouched.
    let mut again = signup;
    again["password"] = "another password".into();
    let r = post_json(&app, "/auth/v1/signup", again).await;
    assert_eq!((r.status, inbox.count("34600000010")), (StatusCode::OK, 1));
    assert_eq!(password(&app, json!({ "phone": phone })).await.status, StatusCode::OK);
}

/// A stranger may register a number first; whoever proves it must not inherit
/// the stranger's password.
#[tokio::test]
async fn proving_a_number_discards_an_unproven_password() {
    let (app, inbox) = app(None).await;
    let phone = "+34600000020";
    post_json(&app, "/auth/v1/signup", json!({ "phone": phone, "password": PASSWORD })).await;
    post_json(&app, "/auth/v1/otp", json!({ "phone": phone })).await;
    assert_eq!(verify(&app, "sms", phone, &inbox.code("34600000020")).await.status, StatusCode::OK);
    assert_eq!(password(&app, json!({ "phone": phone })).await.body["code"], "invalid_credentials");
}

/// An account that owns an address keeps its password when a stranger signs up
/// with its still unconfirmed number, and the other way round.
#[tokio::test]
async fn sign_up_never_replaces_the_password_of_an_existing_account() {
    let (app, inbox) = app(None).await;
    let both = |email: &str, phone: &str, by: &str| {
        let mut user = json!({ "email": email, "phone": phone, "password": PASSWORD });
        user[by] = true.into();
        user
    };
    let one = both("dueña@example.com", "+34600000030", "email_confirm");
    let r = admin(&app, Method::POST, "/auth/v1/admin/users", one).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let theft = "stolen password";
    post_json(&app, "/auth/v1/signup", json!({ "phone": "+34600000030", "password": theft })).await;
    assert_eq!(inbox.count("34600000030"), 0);
    let r = password(&app, json!({ "email": "dueña@example.com", "password": theft })).await;
    assert_eq!(r.body["code"], "invalid_credentials");
    assert_eq!(password(&app, json!({ "email": "dueña@example.com" })).await.status, StatusCode::OK);

    let two = both("otra@example.com", "+34600000031", "phone_confirm");
    admin(&app, Method::POST, "/auth/v1/admin/users", two).await;
    post_json(&app, "/auth/v1/signup", json!({ "email": "otra@example.com", "password": theft })).await;
    let r = password(&app, json!({ "phone": "+34600000031", "password": theft })).await;
    assert_eq!(r.body["code"], "invalid_credentials");
    assert_eq!(password(&app, json!({ "phone": "+34600000031" })).await.status, StatusCode::OK);
}

#[tokio::test]
async fn a_number_changes_only_with_the_code_sent_to_it() {
    let (app, inbox) = app(None).await;
    let user = json!({ "phone": "+34600000040", "phone_confirm": true, "password": PASSWORD });
    let r = admin(&app, Method::POST, "/auth/v1/admin/users", user).await;
    assert_eq!(r.body["phone"], "34600000040", "{}", r.body);
    let session = password(&app, json!({ "phone": "+34600000040" })).await.body;
    let token = session["access_token"].as_str();
    let taken = json!({ "phone": "+34600000049", "phone_confirm": true });
    admin(&app, Method::POST, "/auth/v1/admin/users", taken.clone()).await;
    let r = call(&app, Method::PUT, "/auth/v1/user", token, json!({ "phone": "+34600000049" })).await;
    assert_eq!(r.body["code"], "phone_exists");
    let r = admin(&app, Method::POST, "/auth/v1/admin/users", taken).await;
    assert_eq!(r.body["code"], "phone_exists");

    let r = call(&app, Method::PUT, "/auth/v1/user", token, json!({ "phone": "+34600000041" })).await;
    assert_eq!((r.status, &r.body["phone"]), (StatusCode::OK, &json!("34600000040")), "{}", r.body);
    assert_eq!(r.body["new_phone"], "34600000041");
    let code = inbox.code("34600000041");
    assert_eq!(verify(&app, "sms", "+34600000041", &code).await.status, StatusCode::FORBIDDEN);
    let r = verify(&app, "phone_change", "+34600000041", &code).await;
    assert_eq!(r.body["user"]["phone"], "34600000041", "{}", r.body);
    assert_eq!(password(&app, json!({ "phone": "+34600000041" })).await.status, StatusCode::OK);
    assert_eq!(password(&app, json!({ "phone": "+34600000040" })).await.status, StatusCode::BAD_REQUEST);
}

/// A provider failure is reported and does not start the cooldown.
#[tokio::test]
async fn a_failed_delivery_is_reported_and_can_be_retried() {
    let (app, _) = app(None).await;
    for _ in 0..2 {
        let r = post_json(&app, "/auth/v1/otp", json!({ "phone": "+34600000500" })).await;
        assert_eq!(r.body["code"], "sms_send_failed", "{}", r.body);
    }
}

#[tokio::test]
async fn the_hook_rewrites_claims_and_fails_closed() {
    let (app, _) = app(Some("public.add_plan")).await;
    for phone in ["+34600000060", "+34600000666", "+34600000667"] {
        let user = json!({ "phone": phone, "phone_confirm": true, "password": PASSWORD });
        admin(&app, Method::POST, "/auth/v1/admin/users", user).await;
    }
    let session = password(&app, json!({ "phone": "+34600000060" })).await.body;
    assert_eq!(claims(&session)["plan"], "pro-password");
    let refresh = json!({ "refresh_token": session["refresh_token"] });
    let r = post_json(&app, "/auth/v1/token?grant_type=refresh_token", refresh).await;
    assert_eq!(claims(&r.body)["plan"], "pro-token_refresh");
    for refused in ["+34600000666", "+34600000667"] {
        let r = password(&app, json!({ "phone": refused })).await;
        assert_eq!(r.status, StatusCode::INTERNAL_SERVER_ERROR, "{}", r.body);
    }
}
