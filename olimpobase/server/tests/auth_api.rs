//! Identity API against a real Postgres, with email confirmation off.
//! Requires `OB_TEST_ADMIN_URL`; owns `ob_test_auth`.

mod client;
mod common;

use axum::{
    Router,
    body::Body,
    http::{Method, Request, StatusCode},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use client::{Reply, json as call, key, send};
use olimpobase::config::Config;
use serde_json::{Value, json};

const DB: &str = "ob_test_auth";
const PASSWORD: &str = "correct horse battery";

fn config() -> Config {
    let mut config = common::config(DB);
    config.auth.autoconfirm = true;
    config
}

async fn app_with(config: Config) -> Router {
    common::router(DB, "", config).await
}

async fn app() -> Router {
    app_with(config()).await
}

async fn admin_db() -> tokio_postgres::Client {
    common::admin_client(&common::admin_url_for(DB)).await
}

async fn signup(app: &Router, email: &str) -> Value {
    let r = call(app, Method::POST, "/auth/v1/signup", None, json!({ "email": email, "password": PASSWORD })).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    r.body
}

async fn login(app: &Router, email: &str, password: &str) -> Reply {
    let body = json!({ "email": email, "password": password });
    call(app, Method::POST, "/auth/v1/token?grant_type=password", None, body).await
}

async fn refresh(app: &Router, token: &Value) -> Reply {
    call(app, Method::POST, "/auth/v1/token?grant_type=refresh_token", None, json!({ "refresh_token": token })).await
}

async fn get_user(app: &Router, session: &Value) -> Reply {
    call(app, Method::GET, "/auth/v1/user", session["access_token"].as_str(), Value::Null).await
}

fn claims(session: &Value) -> Value {
    let token = session["access_token"].as_str().unwrap();
    let payload = token.split('.').nth(1).unwrap();
    serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).unwrap()).unwrap()
}

#[tokio::test]
async fn signup_returns_a_session_with_the_expected_claims() {
    let app = app().await;
    let body = json!({
        "email": "  Claims@Example.com ", "password": PASSWORD,
        "data": { "name": "Ana", "role": "service_role", "app_metadata": { "admin": true } },
    });
    let r = call(&app, Method::POST, "/auth/v1/signup", None, body).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.text("token_type"), "bearer");
    assert!(r.body["expires_at"].as_u64().unwrap() > 0);
    let user = &r.body["user"];
    assert_eq!(user["email"], "claims@example.com");
    assert_eq!(user["role"], "authenticated");
    assert_eq!(user["app_metadata"], json!({ "provider": "email", "providers": ["email"] }));
    assert_eq!(user["identities"][0]["provider"], "email");
    assert!(user["email_confirmed_at"].is_string());
    assert!(!r.body.to_string().contains("argon2"));

    let claims = claims(&r.body);
    assert_eq!(claims["role"], "authenticated");
    assert_eq!(claims["aud"], "authenticated");
    assert_eq!(claims["sub"], user["id"]);
    assert_eq!(claims["aal"], "aal1");
    assert_eq!(claims["amr"][0]["method"], "password");
    assert_eq!(claims["iss"], "http://127.0.0.1:8080/auth/v1");
    assert_eq!(claims["user_metadata"]["name"], "Ana");
    assert!(claims["session_id"].is_string());
    assert_eq!(get_user(&app, &r.body).await.status, StatusCode::OK);
}

#[tokio::test]
async fn rejects_bad_signups() {
    let app = app().await;
    signup(&app, "dup@example.com").await;
    for (body, code) in [
        (json!({ "email": "DUP@example.com", "password": PASSWORD }), "user_already_exists"),
        (json!({ "email": "weak@example.com", "password": "short" }), "weak_password"),
        (json!({ "email": "not-an-email", "password": PASSWORD }), "validation_failed"),
        (json!({ "email": "meta@example.com", "password": PASSWORD, "data": [1] }), "validation_failed"),
        (json!({ "phone": "+34600000000", "password": PASSWORD }), "phone_provider_disabled"),
        (json!({}), "anonymous_provider_disabled"),
    ] {
        let r = call(&app, Method::POST, "/auth/v1/signup", None, body.clone()).await;
        assert_eq!(r.text("code"), code, "{body}");
        assert_eq!(r.headers["x-supabase-api-version"], "2024-01-01");
    }
}

#[tokio::test]
async fn login_does_not_reveal_which_accounts_exist() {
    let app = app().await;
    signup(&app, "known@example.com").await;
    assert_eq!(login(&app, "known@example.com", PASSWORD).await.status, StatusCode::OK);
    let wrong = login(&app, "known@example.com", "wrong password").await;
    let unknown = login(&app, "unknown@example.com", "wrong password").await;
    let huge = login(&app, "known@example.com", &"x".repeat(5000)).await;
    for r in [&wrong, &unknown, &huge] {
        assert_eq!(r.status, StatusCode::BAD_REQUEST);
        assert_eq!(r.body, wrong.body);
        assert_eq!(r.text("code"), "invalid_credentials");
    }
}

#[tokio::test]
async fn refresh_tokens_rotate_and_reuse_revokes_the_session() {
    let app = app().await;
    let first = signup(&app, "rotate@example.com").await;
    let second = refresh(&app, &first["refresh_token"]).await;
    assert_eq!(second.status, StatusCode::OK, "{}", second.body);
    assert_ne!(second.body["refresh_token"], first["refresh_token"]);
    assert_eq!(claims(&second.body)["session_id"], claims(&first)["session_id"]);

    // Concurrent tabs: the immediate parent still works for a few seconds.
    let sibling = refresh(&app, &first["refresh_token"]).await;
    assert_eq!(sibling.status, StatusCode::OK, "{}", sibling.body);

    // A grandparent is reuse even inside the grace period.
    let third = refresh(&app, &second.body["refresh_token"]).await;
    assert_eq!(third.status, StatusCode::OK);
    let reused = refresh(&app, &first["refresh_token"]).await;
    assert_eq!(reused.text("code"), "refresh_token_already_used");
    let after = refresh(&app, &third.body["refresh_token"]).await;
    assert_eq!(after.text("code"), "refresh_token_not_found");
    assert_eq!(get_user(&app, &third.body).await.text("code"), "session_not_found");
    assert_eq!(refresh(&app, &json!("made-up")).await.text("code"), "refresh_token_not_found");

    let stored: i64 = admin_db()
        .await
        .query_one(
            "select count(*) from auth.refresh_tokens where token_hash = $1",
            &[&first["refresh_token"].as_str().unwrap()],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(stored, 0, "tokens must be stored hashed");
}

#[tokio::test]
async fn reuse_after_the_grace_period_revokes() {
    let app = app().await;
    let first = signup(&app, "late@example.com").await;
    let second = refresh(&app, &first["refresh_token"]).await;
    admin_db()
        .await
        .execute(
            "update auth.refresh_tokens set revoked_at = now() - interval '11 seconds' \
             where revoked and user_id::text = $1",
            &[&first["user"]["id"].as_str().unwrap()],
        )
        .await
        .unwrap();
    assert_eq!(refresh(&app, &first["refresh_token"]).await.text("code"), "refresh_token_already_used");
    assert_eq!(refresh(&app, &second.body["refresh_token"]).await.text("code"), "refresh_token_not_found");
}

#[tokio::test]
async fn concurrent_refreshes_of_one_token_keep_the_session() {
    let app = app().await;
    let first = signup(&app, "race@example.com").await;
    let token = &first["refresh_token"];
    let (a, b, c, d) =
        tokio::join!(refresh(&app, token), refresh(&app, token), refresh(&app, token), refresh(&app, token));
    let mut issued = std::collections::HashSet::new();
    for r in [&a, &b, &c, &d] {
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        issued.insert(r.text("refresh_token").to_owned());
    }
    assert_eq!(issued.len(), 4);
    assert_eq!(get_user(&app, &a.body).await.status, StatusCode::OK);
}

#[tokio::test]
async fn logout_scopes() {
    let app = app().await;
    let a = signup(&app, "logout@example.com").await;
    let b = login(&app, "logout@example.com", PASSWORD).await.body;
    let c = login(&app, "logout@example.com", PASSWORD).await.body;
    let logout = |session: &Value, scope: &str| {
        let token = session["access_token"].as_str().unwrap().to_owned();
        let uri = format!("/auth/v1/logout?scope={scope}");
        let app = app.clone();
        async move { call(&app, Method::POST, &uri, Some(&token), Value::Null).await }
    };
    assert_eq!(logout(&a, "bogus").await.text("code"), "validation_failed");
    assert_eq!(logout(&a, "local").await.status, StatusCode::NO_CONTENT);
    assert_eq!(get_user(&app, &a).await.status, StatusCode::FORBIDDEN);
    assert_eq!(logout(&a, "local").await.text("code"), "session_not_found");
    assert_eq!(logout(&b, "others").await.status, StatusCode::NO_CONTENT);
    assert_eq!(get_user(&app, &c).await.text("code"), "session_not_found");
    assert_eq!(logout(&b, "global").await.status, StatusCode::NO_CONTENT);
    assert_eq!(refresh(&app, &b["refresh_token"]).await.text("code"), "refresh_token_not_found");
}

#[tokio::test]
async fn update_user_merges_metadata_and_password_change_revokes_other_sessions() {
    let app = app().await;
    let current = signup(&app, "update@example.com").await;
    let other = login(&app, "update@example.com", PASSWORD).await.body;
    let token = current["access_token"].as_str();

    let body = json!({ "data": { "a": 1, "b": 2 }, "role": "service_role", "app_metadata": { "x": 1 } });
    assert_eq!(call(&app, Method::PUT, "/auth/v1/user", token, body).await.status, StatusCode::OK);
    let r = call(&app, Method::PUT, "/auth/v1/user", token, json!({ "data": { "a": null, "c": 3 } })).await;
    assert_eq!(r.body["user_metadata"], json!({ "b": 2, "c": 3 }));
    assert_eq!(r.body["role"], "authenticated");
    assert!(r.body["app_metadata"].get("x").is_none());

    let r = call(&app, Method::PUT, "/auth/v1/user", token, json!({ "password": PASSWORD })).await;
    assert_eq!(r.text("code"), "same_password");
    let r = call(&app, Method::PUT, "/auth/v1/user", token, json!({ "password": "a brand new password" })).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(get_user(&app, &current).await.status, StatusCode::OK);
    assert_eq!(get_user(&app, &other).await.text("code"), "session_not_found");
    assert_eq!(login(&app, "update@example.com", PASSWORD).await.text("code"), "invalid_credentials");
    assert_eq!(login(&app, "update@example.com", "a brand new password").await.status, StatusCode::OK);

    // An API key is a valid JWT but not a signed in user.
    let r = call(&app, Method::GET, "/auth/v1/user", Some(&key("service_role")), Value::Null).await;
    assert_eq!(r.text("code"), "bad_jwt");
}

#[tokio::test]
async fn admin_endpoints_require_service_role() {
    let app = app().await;
    let session = signup(&app, "plain@example.com").await;
    let id = session["user"]["id"].as_str().unwrap();
    for token in [None, session["access_token"].as_str()] {
        for (method, uri) in [
            (Method::GET, "/auth/v1/admin/users".to_owned()),
            (Method::POST, "/auth/v1/admin/users".to_owned()),
            (Method::GET, format!("/auth/v1/admin/users/{id}")),
            (Method::PUT, format!("/auth/v1/admin/users/{id}")),
            (Method::DELETE, format!("/auth/v1/admin/users/{id}")),
            (Method::POST, "/auth/v1/invite".to_owned()),
            (Method::POST, "/auth/v1/admin/generate_link".to_owned()),
        ] {
            let body = json!({ "email": "x@example.com", "type": "magiclink" });
            let r = call(&app, method.clone(), &uri, token, body).await;
            assert_eq!(r.text("code"), "not_admin", "{method} {uri}");
        }
    }
}

#[tokio::test]
async fn admin_manages_users_and_bans_apply() {
    let app = app().await;
    let admin = key("service_role");
    let admin = Some(admin.as_str());
    let body = json!({
        "email": "managed@example.com", "password": PASSWORD, "email_confirm": true,
        "user_metadata": { "n": 1 }, "app_metadata": { "plan": "pro" },
    });
    let r = call(&app, Method::POST, "/auth/v1/admin/users", admin, body.clone()).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.body["app_metadata"]["plan"], "pro");
    assert_eq!(r.body["app_metadata"]["provider"], "email");
    let uri = format!("/auth/v1/admin/users/{}", r.text("id"));
    assert_eq!(call(&app, Method::POST, "/auth/v1/admin/users", admin, body).await.text("code"), "email_exists");
    let r = call(&app, Method::PUT, &uri, admin, json!({ "role": "service_role" })).await;
    assert_eq!(r.text("code"), "validation_failed");

    let session = login(&app, "managed@example.com", PASSWORD).await.body;
    let r = call(&app, Method::PUT, &uri, admin, json!({ "ban_duration": "24h" })).await;
    assert!(r.body["banned_until"].is_string(), "{}", r.body);
    assert_eq!(login(&app, "managed@example.com", PASSWORD).await.text("code"), "user_banned");
    assert_eq!(login(&app, "managed@example.com", "wrong password").await.text("code"), "invalid_credentials");
    assert_eq!(refresh(&app, &session["refresh_token"]).await.text("code"), "user_banned");
    assert_eq!(get_user(&app, &session).await.text("code"), "user_banned");
    let r = call(&app, Method::PUT, &uri, admin, json!({ "ban_duration": "none" })).await;
    assert!(r.body.get("banned_until").is_none(), "{}", r.body);
    assert_eq!(login(&app, "managed@example.com", PASSWORD).await.status, StatusCode::OK);

    let r = call(&app, Method::PUT, &uri, admin, json!({ "password": "another password" })).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(get_user(&app, &session).await.text("code"), "session_not_found");

    let r = call(&app, Method::GET, &uri, admin, Value::Null).await;
    assert_eq!(r.body["email"], "managed@example.com");
    assert_eq!(call(&app, Method::DELETE, &uri, admin, Value::Null).await.status, StatusCode::OK);
    assert_eq!(call(&app, Method::GET, &uri, admin, Value::Null).await.text("code"), "user_not_found");
}

#[tokio::test]
async fn admin_lists_with_pagination_and_soft_deletes() {
    let app = app().await;
    let admin = key("service_role");
    let admin = Some(admin.as_str());
    let a = signup(&app, "list-a@example.com").await;
    signup(&app, "list-b@example.com").await;
    let r = call(&app, Method::GET, "/auth/v1/admin/users?page=1&per_page=1", admin, Value::Null).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["users"].as_array().unwrap().len(), 1);
    assert_eq!(r.body["aud"], "authenticated");
    assert!(r.headers["x-total-count"].to_str().unwrap().parse::<u32>().unwrap() >= 2);
    let link = r.headers["link"].to_str().unwrap();
    assert!(link.contains("page=2&per_page=1>; rel=\"next\""), "{link}");
    let r = call(&app, Method::GET, "/auth/v1/admin/users?page=&per_page=", admin, Value::Null).await;
    assert_eq!(r.status, StatusCode::OK);
    for query in ["page=zero", "per_page=-1", "page=0"] {
        let uri = format!("/auth/v1/admin/users?{query}");
        let r = call(&app, Method::GET, &uri, admin, Value::Null).await;
        assert_eq!(r.text("code"), "validation_failed", "{query}");
    }

    let id = a["user"]["id"].as_str().unwrap();
    let uri = format!("/auth/v1/admin/users/{id}");
    let r = call(&app, Method::DELETE, &uri, admin, json!({ "should_soft_delete": true })).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(login(&app, "list-a@example.com", PASSWORD).await.text("code"), "invalid_credentials");
    assert_eq!(get_user(&app, &a).await.text("code"), "session_not_found");
    let kept: i64 = admin_db()
        .await
        .query_one("select count(*) from auth.users where id::text = $1 and email is null", &[&id])
        .await
        .unwrap()
        .get(0);
    assert_eq!(kept, 1);
    // The address is free again.
    signup(&app, "list-a@example.com").await;
}

#[tokio::test]
async fn anonymous_sign_in_when_enabled() {
    let mut config = config();
    config.auth.anonymous_users = true;
    let app = app_with(config).await;
    let r = call(&app, Method::POST, "/auth/v1/signup", None, json!({ "data": { "guest": true } })).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.body["user"]["is_anonymous"], true);
    assert_eq!(claims(&r.body)["is_anonymous"], true);
    let body = json!({ "email": "converted@example.com", "password": PASSWORD });
    let r = call(&app, Method::PUT, "/auth/v1/user", r.body["access_token"].as_str(), body).await;
    assert_eq!(r.body["is_anonymous"], false, "{}", r.body);
    assert_eq!(login(&app, "converted@example.com", PASSWORD).await.status, StatusCode::OK);
}

#[tokio::test]
async fn disabled_signup_and_missing_email_delivery() {
    let mut disabled = config();
    disabled.auth.disable_signup = true;
    let app = app_with(disabled).await;
    let body = json!({ "email": "no@example.com", "password": PASSWORD });
    let r = call(&app, Method::POST, "/auth/v1/signup", None, body.clone()).await;
    assert_eq!(r.text("code"), "signup_disabled");

    // Confirmation required but no SMTP: fail instead of leaving a stuck user.
    let mut unconfigured = config();
    unconfigured.auth.autoconfirm = false;
    let app = app_with(unconfigured).await;
    for (uri, body) in [
        ("/auth/v1/signup", body),
        ("/auth/v1/otp", json!({ "email": "no@example.com" })),
        ("/auth/v1/recover", json!({ "email": "no@example.com" })),
    ] {
        let r = call(&app, Method::POST, uri, None, body).await;
        assert_eq!(r.text("code"), "email_provider_disabled", "{uri}");
    }
    let created: i64 = admin_db()
        .await
        .query_one("select count(*) from auth.users where email = 'no@example.com'", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(created, 0);
}

#[tokio::test]
async fn apikey_requirements_and_public_endpoints() {
    let app = app().await;
    let get = |uri: &str| Request::builder().uri(uri).body(Body::empty()).unwrap();
    assert_eq!(send(&app, get("/auth/v1/health")).await.status, StatusCode::OK);
    assert_eq!(send(&app, get("/auth/v1/.well-known/jwks.json")).await.body, json!({ "keys": [] }));
    assert_eq!(send(&app, get("/auth/v1/settings")).await.text("code"), "no_authorization");
    let forged = Request::builder().uri("/auth/v1/settings").header("apikey", "a.b.c").body(Body::empty()).unwrap();
    assert_eq!(send(&app, forged).await.text("code"), "bad_jwt");
    let r = call(&app, Method::GET, "/auth/v1/settings", None, Value::Null).await;
    assert_eq!(r.body["external"]["email"], true);
    assert_eq!(r.body["external"]["phone"], false);
    let r = call(&app, Method::POST, "/auth/v1/token?grant_type=id_token", None, json!({})).await;
    assert_eq!(r.text("code"), "provider_disabled");
    let r = call(&app, Method::GET, "/auth/v1/authorize?provider=google", None, Value::Null).await;
    assert_eq!(r.text("code"), "provider_disabled");
}

#[tokio::test]
async fn credential_endpoints_have_their_own_limit() {
    let mut config = config();
    config.auth.rate_limit_per_minute = 3;
    let app = app_with(config).await;
    let mut last = None;
    for _ in 0..4 {
        last = Some(login(&app, "nobody@example.com", "whatever password").await);
    }
    let last = last.unwrap();
    assert_eq!(last.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(last.text("code"), "over_request_rate_limit");
    let r = call(&app, Method::GET, "/auth/v1/settings", None, Value::Null).await;
    assert_eq!(r.status, StatusCode::OK);
}

#[tokio::test]
async fn auth_tables_are_private_to_the_identity_role() {
    let app = app().await;
    signup(&app, "private@example.com").await;
    let mut db = admin_db().await;
    for role in ["anon", "authenticated", "service_role", "supabase_storage_admin"] {
        for table in ["users", "refresh_tokens", "sessions", "one_time_tokens"] {
            let tx = db.transaction().await.unwrap();
            tx.batch_execute(&format!("set local role {role}")).await.unwrap();
            let denied = tx.query(&format!("select * from auth.{table}"), &[]).await.unwrap_err();
            assert_eq!(denied.code().unwrap().code(), "42501", "{role} {table}");
        }
    }
    // Project tables can still point at users.
    db.batch_execute(
        "create table if not exists public.profiles (id uuid primary key references auth.users (id) on delete cascade)",
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn imported_bcrypt_passwords_work_and_are_upgraded() {
    let app = app().await;
    let admin = key("service_role");
    let email = "imported@example.com";
    // bcrypt of "legacy password", cost 4.
    let hash = bcrypt::hash("legacy password", 4).unwrap();
    let body = json!({ "email": email, "password_hash": hash, "email_confirm": true });
    let r = call(&app, Method::POST, "/auth/v1/admin/users", Some(&admin), body).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let stored = || async {
        let row =
            admin_db().await.query_one("select encrypted_password from auth.users where email = $1", &[&email]).await;
        row.unwrap().get::<_, String>(0)
    };
    assert_eq!(stored().await, hash);
    assert_eq!(login(&app, email, "wrong password").await.text("code"), "invalid_credentials");
    assert_eq!(stored().await, hash);
    assert_eq!(login(&app, email, "legacy password").await.status, StatusCode::OK);
    assert!(stored().await.starts_with("$argon2id$"));
    assert_eq!(login(&app, email, "legacy password").await.status, StatusCode::OK);

    for body in [
        json!({ "email": "bad1@example.com", "password_hash": "$2b$31$abcdefghijklmnopqrstuuKfdM9PaHY3fRa0vJ5xiXpJzSLGz3PjW" }),
        json!({ "email": "bad2@example.com", "password_hash": "plaintext" }),
        json!({ "email": "bad3@example.com", "password_hash": hash, "password": "another password" }),
    ] {
        let r = call(&app, Method::POST, "/auth/v1/admin/users", Some(&admin), body).await;
        assert_eq!(r.text("code"), "validation_failed", "{}", r.body);
    }
}

/// An administrator locks the user and then removes its sessions. A password
/// change that held the session while asking for the user would deadlock.
#[tokio::test]
async fn updating_a_user_locks_the_user_before_the_session() {
    let app = app().await;
    let session = signup(&app, "lockorder@example.com").await;
    let id = session["user"]["id"].as_str().unwrap().to_owned();
    let mut blocker = admin_db().await;
    let observer = admin_db().await;
    let tx = blocker.transaction().await.unwrap();
    tx.query(&format!("select 1 from auth.users where id = '{id}' for no key update"), &[]).await.unwrap();
    let token = session["access_token"].as_str();
    let update = call(&app, Method::PUT, "/auth/v1/user", token, json!({ "data": { "a": 1 } }));
    let other = async {
        client::wait_for_blocked(&observer, DB, 1).await;
        tx.batch_execute(&format!("set local lock_timeout = '3s'; delete from auth.sessions where user_id = '{id}'"))
            .await
            .expect("the request holds a session while waiting for the user");
        tx.commit().await.unwrap();
    };
    let (r, ()) = tokio::join!(update, other);
    assert_eq!(r.text("code"), "session_not_found");
}
