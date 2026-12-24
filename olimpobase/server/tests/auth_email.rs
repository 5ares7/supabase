//! Email flows end to end: a tiny SMTP server captures the mails and the
//! tests follow their links and codes. Requires `OB_TEST_ADMIN_URL`; owns
//! `ob_test_authmail`.

mod client;
mod common;

use std::{sync::Arc, time::Duration};

use axum::{
    Router,
    body::Body,
    http::{Method, Request, StatusCode},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use client::{Reply, json as call, key, send};
use olimpobase::config::{Config, SmtpConfig, SmtpTls};
use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::mpsc,
};
use tokio_rustls::{
    TlsAcceptor,
    rustls::{ServerConfig, pki_types::PrivatePkcs8KeyDer},
};

const DB: &str = "ob_test_authmail";
const PASSWORD: &str = "correct horse battery";
const SITE: &str = "http://127.0.0.1:3000";

struct Mail {
    to: String,
    text: String,
}

impl Mail {
    /// Path and query of the verification link.
    fn link(&self) -> String {
        let start = self.text.find("http://127.0.0.1:8080/auth/v1/verify").expect("link in mail");
        let link = self.text[start..].split_whitespace().next().unwrap();
        link.trim_start_matches("http://127.0.0.1:8080").to_owned()
    }

    fn token(&self) -> String {
        param(&self.link(), "token")
    }

    fn code(&self) -> String {
        let start = self.text.find("digo: ").expect("code in mail") + "digo: ".len();
        self.text[start..].chars().take(6).collect()
    }
}

fn param(url: &str, name: &str) -> String {
    let query = url.split(['?', '#']).skip(1).collect::<Vec<_>>().join("&");
    form_urlencoded::parse(query.as_bytes())
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.into_owned())
        .unwrap_or_else(|| panic!("no {name} in {url}"))
}

/// Undo quoted-printable transfer encoding.
fn decode(body: &str) -> String {
    let joined = body.replace("=\r\n", "");
    let mut bytes = Vec::new();
    let mut rest = joined.as_str();
    while let Some(at) = rest.find('=') {
        bytes.extend_from_slice(&rest.as_bytes()[..at]);
        match rest.get(at + 1..at + 3).and_then(|h| u8::from_str_radix(h, 16).ok()) {
            Some(byte) => {
                bytes.push(byte);
                rest = &rest[at + 3..];
            }
            None => {
                bytes.push(b'=');
                rest = &rest[at + 1..];
            }
        }
    }
    bytes.extend_from_slice(rest.as_bytes());
    String::from_utf8(bytes).expect("mail is UTF-8")
}

/// Speak SMTP until the client quits. Returns early, handing the stream back,
/// when the client asks to start TLS.
async fn converse<S>(
    stream: S,
    greet: bool,
    offer_starttls: bool,
    inbox: &mpsc::UnboundedSender<Mail>,
) -> std::io::Result<Option<S>>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut lines = BufReader::new(stream).lines();
    if greet {
        lines.get_mut().write_all(b"220 fake ESMTP\r\n").await?;
    }
    let mut to = String::new();
    while let Some(line) = lines.next_line().await? {
        let command = line.to_ascii_uppercase();
        if offer_starttls && command.starts_with("EHLO") {
            lines.get_mut().write_all(b"250-fake\r\n250 STARTTLS\r\n").await?;
            continue;
        }
        if offer_starttls && command.starts_with("STARTTLS") {
            lines.get_mut().write_all(b"220 go ahead\r\n").await?;
            return Ok(Some(lines.into_inner().into_inner()));
        }
        let reply: &[u8] = if command.starts_with("DATA") {
            lines.get_mut().write_all(b"354 go\r\n").await?;
            let mut data = String::new();
            while let Some(line) = lines.next_line().await? {
                if line == "." {
                    break;
                }
                data.push_str(&line);
                data.push_str("\r\n");
            }
            // The plain text alternative comes first.
            let end = data.find("Content-Type: text/html").unwrap_or(data.len());
            // The receiving test may already be over.
            if inbox.send(Mail { to: to.clone(), text: decode(&data[..end]) }).is_err() {
                break;
            }
            b"250 queued\r\n"
        } else if command.starts_with("QUIT") {
            lines.get_mut().write_all(b"221 bye\r\n").await?;
            break;
        } else {
            if command.starts_with("RCPT TO:") {
                to = line[8..].trim().trim_matches(['<', '>']).to_owned();
            }
            b"250 ok\r\n"
        };
        lines.get_mut().write_all(reply).await?;
    }
    Ok(None)
}

async fn session(stream: TcpStream, inbox: mpsc::UnboundedSender<Mail>) -> std::io::Result<()> {
    converse(stream, true, false, &inbox).await.map(|_| ())
}

struct Harness {
    app: Router,
    inbox: mpsc::UnboundedReceiver<Mail>,
}

async fn harness() -> Harness {
    harness_with(|_| {}).await
}

async fn harness_with(adjust: impl FnOnce(&mut Config)) -> Harness {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (sender, inbox) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(session(stream, sender.clone()));
        }
    });
    let mut config = common::config(DB);
    config.auth.smtp = Some(SmtpConfig {
        host: "127.0.0.1".into(),
        port,
        username: None,
        password: None,
        from: "Olimpobase <no-reply@example.com>".into(),
        tls: SmtpTls::Off,
        ca_file: None,
    });
    config.auth.redirect_allow_list = vec!["https://app.example.com/*".into()];
    adjust(&mut config);
    Harness { app: common::router(DB, "", config).await, inbox }
}

impl Harness {
    async fn mail(&mut self) -> Mail {
        tokio::time::timeout(Duration::from_secs(10), self.inbox.recv()).await.expect("a mail").unwrap()
    }

    async fn no_mail(&mut self) {
        let got = tokio::time::timeout(Duration::from_millis(500), self.inbox.recv()).await;
        assert!(got.is_err(), "unexpected mail");
    }

    async fn post(&self, uri: &str, body: Value) -> Reply {
        call(&self.app, Method::POST, uri, None, body).await
    }

    /// Open an emailed link the way a browser would: no headers at all.
    async fn follow(&self, link: &str) -> String {
        let r = send(&self.app, Request::builder().uri(link).body(Body::empty()).unwrap()).await;
        assert_eq!(r.status, StatusCode::SEE_OTHER, "{}", r.body);
        r.headers["location"].to_str().unwrap().to_owned()
    }

    async fn login(&self, email: &str) -> Reply {
        let body = json!({ "email": email, "password": PASSWORD });
        self.post("/auth/v1/token?grant_type=password", body).await
    }

    /// Sign up and confirm, returning a session.
    async fn confirmed(&mut self, email: &str) -> Value {
        let r = self.post("/auth/v1/signup", json!({ "email": email, "password": PASSWORD })).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        let code = self.mail().await.code();
        let r = self.post("/auth/v1/verify", json!({ "type": "signup", "email": email, "token": code })).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        r.body
    }
}

async fn db() -> tokio_postgres::Client {
    common::admin_client(&common::admin_url_for(DB)).await
}

/// Lift the send cooldown of one user instead of waiting a minute.
async fn age_tokens(email: &str) {
    db().await
        .execute(
            "update auth.one_time_tokens set created_at = now() - interval '2 minutes' where relates_to = $1",
            &[&email],
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn signup_is_confirmed_by_a_single_use_link() {
    let mut h = harness().await;
    let body = json!({ "email": "link@example.com", "password": PASSWORD, "data": { "n": 1 } });
    let r = h.post("/auth/v1/signup?redirect_to=https://app.example.com/welcome", body).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert!(r.body.get("access_token").is_none());
    assert_eq!(r.body["email"], "link@example.com");
    assert!(r.body["confirmation_sent_at"].is_string());
    assert_eq!(h.login("link@example.com").await.text("code"), "email_not_confirmed");

    let mail = h.mail().await;
    assert_eq!(mail.to, "link@example.com");
    assert_eq!(param(&mail.link(), "type"), "signup");
    let location = h.follow(&mail.link()).await;
    assert!(location.starts_with("https://app.example.com/welcome#"), "{location}");
    assert_eq!(param(&location, "type"), "signup");
    assert_eq!(param(&location, "token_type"), "bearer");
    let token = param(&location, "access_token");
    let user = call(&h.app, Method::GET, "/auth/v1/user", Some(&token), Value::Null).await;
    assert!(user.body["email_confirmed_at"].is_string(), "{}", user.body);
    assert_eq!(h.login("link@example.com").await.status, StatusCode::OK);

    let again = h.follow(&mail.link()).await;
    assert_eq!(param(&again, "error_code"), "otp_expired");
    let r = h.post("/auth/v1/verify", json!({ "type": "signup", "token_hash": mail.token() })).await;
    assert_eq!(r.text("code"), "otp_expired");
}

#[tokio::test]
async fn existing_addresses_are_not_disclosed() {
    let mut h = harness().await;
    let real = h.confirmed("taken@example.com").await;
    let body = json!({ "email": "taken@example.com", "password": "attacker password" });
    let r = h.post("/auth/v1/signup", body).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_ne!(r.body["id"], real["user"]["id"]);
    assert_eq!(r.body["identities"], json!([]));
    h.no_mail().await;
    assert_eq!(h.login("taken@example.com").await.status, StatusCode::OK);

    for uri in ["/auth/v1/recover", "/auth/v1/resend"] {
        let r = h.post(uri, json!({ "email": "ghost@example.com", "type": "signup" })).await;
        assert_eq!((r.status, r.body), (StatusCode::OK, json!({})), "{uri}");
    }
    let r = h.post("/auth/v1/otp", json!({ "email": "ghost@example.com", "create_user": false })).await;
    assert_eq!((r.status, r.body), (StatusCode::OK, json!({})));
    h.no_mail().await;
}

/// Block writes to `table` (reads go on), start the requests, and release once
/// all of them are queued: every check-then-write race is then exercised.
async fn overlapping(h: &Harness, table: &str, uri: &str, body: &Value) -> [Reply; 3] {
    let mut blocker = db().await;
    let observer = db().await;
    let tx = blocker.transaction().await.unwrap();
    tx.batch_execute(&format!("lock table {table} in share mode")).await.unwrap();
    let post = || h.post(uri, body.clone());
    let release = async {
        client::wait_for_blocked(&observer, DB, 3).await;
        tx.commit().await.unwrap();
    };
    let (a, b, c, ()) = tokio::join!(post(), post(), post(), release);
    [a, b, c]
}

#[tokio::test]
async fn concurrent_signups_of_one_address_stay_indistinguishable() {
    let mut h = harness().await;
    let body = json!({ "email": "twice@example.com", "password": PASSWORD });
    for r in overlapping(&h, "auth.users", "/auth/v1/signup", &body).await {
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        assert_eq!(r.body["email"], "twice@example.com");
    }
    h.mail().await;
    h.no_mail().await;
}

#[tokio::test]
async fn concurrent_otp_requests_create_one_account() {
    let mut h = harness().await;
    let body = json!({ "email": "otp-twice@example.com" });
    for r in overlapping(&h, "auth.users", "/auth/v1/otp", &body).await {
        assert_eq!((r.status, r.body), (StatusCode::OK, json!({})));
    }
    h.mail().await;
    h.no_mail().await;
}

#[tokio::test]
async fn codes_expire_and_have_limited_attempts() {
    let mut h = harness().await;
    let email = "attempts@example.com";
    h.post("/auth/v1/signup", json!({ "email": email, "password": PASSWORD })).await;
    let mail = h.mail().await;
    let code = mail.code();
    let wrong = if code == "000000" { "111111" } else { "000000" };
    for _ in 0..5 {
        let r = h.post("/auth/v1/verify", json!({ "type": "signup", "email": email, "token": wrong })).await;
        assert_eq!(r.text("code"), "otp_expired");
    }
    let r = h.post("/auth/v1/verify", json!({ "type": "signup", "email": email, "token": code })).await;
    assert_eq!(r.text("code"), "otp_expired", "guessing must lock the code");

    age_tokens(email).await;
    assert_eq!(h.post("/auth/v1/resend", json!({ "type": "signup", "email": email })).await.status, StatusCode::OK);
    let fresh = h.mail().await;
    db().await
        .execute("update auth.one_time_tokens set expires_at = now() where relates_to = $1", &[&email])
        .await
        .unwrap();
    let body = json!({ "type": "signup", "token_hash": fresh.token() });
    assert_eq!(h.post("/auth/v1/verify", body).await.text("code"), "otp_expired");
    // The replaced token is dead too.
    let body = json!({ "type": "signup", "token_hash": mail.token() });
    assert_eq!(h.post("/auth/v1/verify", body).await.text("code"), "otp_expired");
}

#[tokio::test]
async fn sends_are_throttled_per_address_even_in_parallel() {
    let mut h = harness().await;
    let email = "cooldown@example.com";
    h.confirmed(email).await;
    let body = json!({ "email": email });
    for r in overlapping(&h, "auth.one_time_tokens", "/auth/v1/recover", &body).await {
        assert_eq!((r.status, r.body), (StatusCode::OK, json!({})));
    }
    h.mail().await;
    h.no_mail().await;
}

#[tokio::test]
async fn recovery_signs_in_and_allows_a_new_password() {
    let mut h = harness().await;
    h.confirmed("recover@example.com").await;
    h.post("/auth/v1/recover", json!({ "email": "Recover@example.com" })).await;
    let mail = h.mail().await;
    let location = h.follow(&mail.link()).await;
    assert_eq!(param(&location, "type"), "recovery");
    let token = param(&location, "access_token");
    let body = json!({ "password": "a brand new password" });
    let r = call(&h.app, Method::PUT, "/auth/v1/user", Some(&token), body).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let body = json!({ "email": "recover@example.com", "password": "a brand new password" });
    assert_eq!(h.post("/auth/v1/token?grant_type=password", body).await.status, StatusCode::OK);
}

#[tokio::test]
async fn otp_creates_the_user_and_discards_unproven_passwords() {
    let mut h = harness().await;
    let email = "otp@example.com";
    assert_eq!(h.post("/auth/v1/otp", json!({ "email": email, "data": { "via": "otp" } })).await.body, json!({}));
    let code = h.mail().await.code();
    let r = h.post("/auth/v1/verify", json!({ "type": "email", "email": email, "token": code })).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.body["user"]["user_metadata"]["via"], "otp");

    // Someone registers an address they do not own; its owner signs in by mail.
    let victim = "victim@example.com";
    h.post("/auth/v1/signup", json!({ "email": victim, "password": PASSWORD })).await;
    h.mail().await;
    h.post("/auth/v1/otp", json!({ "email": victim })).await;
    let link = h.mail().await.link();
    assert!(!param(&h.follow(&link).await, "access_token").is_empty());
    assert_eq!(h.login(victim).await.text("code"), "invalid_credentials");
}

#[tokio::test]
async fn redirects_outside_the_allow_list_fall_back_to_the_site() {
    let mut h = harness().await;
    let body = json!({ "email": "redirect@example.com" });
    h.post("/auth/v1/otp?redirect_to=https://app.example.com.evil.com/x", body).await;
    let mail = h.mail().await;
    assert_eq!(param(&mail.link(), "redirect_to"), SITE);

    // Tampering with the link does not help either.
    let tampered = mail.link().replace(&encoded(SITE), &encoded("https://evil.com"));
    assert_ne!(tampered, mail.link());
    let location = h.follow(&tampered).await;
    assert!(location.starts_with(&format!("{SITE}#")), "{location}");
}

fn encoded(value: &str) -> String {
    form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

#[tokio::test]
async fn pkce_links_yield_a_code_bound_to_the_verifier() {
    let mut h = harness().await;
    let verifier = "a-verifier-that-is-long-enough-to-be-accepted-123";
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let body = json!({ "email": "pkce@example.com", "code_challenge": challenge, "code_challenge_method": "s256" });
    h.post("/auth/v1/otp?redirect_to=https://app.example.com/cb?x=1", body).await;
    let link = h.mail().await.link();
    let location = h.follow(&link).await;
    assert!(location.starts_with("https://app.example.com/cb?x=1&code="), "{location}");
    let code = param(&location, "code");
    let exchange = |verifier: &str| json!({ "auth_code": code, "code_verifier": verifier });
    let uri = "/auth/v1/token?grant_type=pkce";
    assert_eq!(h.post(uri, exchange("wrong")).await.text("code"), "bad_code_verifier");
    let r = h.post(uri, exchange(verifier)).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.body["user"]["email"], "pkce@example.com");
    assert_eq!(h.post(uri, exchange(verifier)).await.text("code"), "flow_state_not_found");
}

impl Harness {
    async fn change_email(&mut self, session: &Value, to: &str) -> [Mail; 2] {
        let token = session["access_token"].as_str();
        let r = call(&self.app, Method::PUT, "/auth/v1/user", token, json!({ "email": to })).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        assert_eq!(r.body["new_email"], to);
        let (first, second) = (self.mail().await, self.mail().await);
        if first.to == to { [first, second] } else { [second, first] }
    }

    async fn code_change(&self, email: &str, code: &str) -> Reply {
        self.post("/auth/v1/verify", json!({ "type": "email_change", "email": email, "token": code })).await
    }

    async fn email_of(&self, session: &Value) -> Value {
        let token = session["access_token"].as_str();
        call(&self.app, Method::GET, "/auth/v1/user", token, Value::Null).await.body["email"].clone()
    }
}

#[tokio::test]
async fn an_email_change_needs_both_addresses() {
    let mut h = harness().await;
    let session = h.confirmed("old@example.com").await;
    let [to_new, to_old] = h.change_email(&session, "new@example.com").await;
    assert_eq!((to_new.to.as_str(), to_old.to.as_str()), ("new@example.com", "old@example.com"));
    // A second request inside the cooldown must say so, not pretend it sent.
    let body = json!({ "email": "other@example.com" });
    let r = call(&h.app, Method::PUT, "/auth/v1/user", session["access_token"].as_str(), body).await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "{}", r.body);
    h.no_mail().await;

    let r = h.code_change("new@example.com", &to_new.code()).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert!(r.body.get("access_token").is_none() && r.text("msg").contains("other email"), "{}", r.body);
    assert_eq!(h.email_of(&session).await, "old@example.com");
    // Asking again only re-sends to the side still missing.
    age_tokens("old@example.com").await;
    let body = json!({ "type": "email_change", "email": "old@example.com" });
    assert_eq!(h.post("/auth/v1/resend", body).await.status, StatusCode::OK);
    let again = h.mail().await;
    assert_eq!(again.to, "old@example.com");
    h.no_mail().await;

    let location = h.follow(&again.link()).await;
    assert_eq!(param(&location, "type"), "email_change");
    assert_eq!(h.login("new@example.com").await.status, StatusCode::OK);
    assert_eq!(h.login("old@example.com").await.text("code"), "invalid_credentials");
}

#[tokio::test]
async fn approvals_do_not_carry_over_to_another_target() {
    let mut h = harness().await;
    let session = h.confirmed("victim@example.com").await;
    let [_, to_old] = h.change_email(&session, "wanted@example.com").await;
    let location = h.follow(&to_old.link()).await;
    assert!(param(&location, "message").contains("other email"));

    age_tokens("wanted@example.com").await;
    age_tokens("victim@example.com").await;
    let [to_attacker, to_old] = h.change_email(&session, "attacker@example.com").await;
    let r = h.code_change("attacker@example.com", &to_attacker.code()).await;
    assert!(r.body.get("access_token").is_none(), "{}", r.body);
    assert_eq!(h.email_of(&session).await, "victim@example.com");
    // Only the current address can finish it.
    let r = h.code_change("victim@example.com", &to_old.code()).await;
    assert_eq!(r.body["user"]["email"], "attacker@example.com", "{}", r.body);
}

#[tokio::test]
async fn without_secure_email_change_the_new_address_is_enough() {
    let mut h = harness_with(|c| c.auth.secure_email_change = false).await;
    let session = h.confirmed("easy@example.com").await;
    let [to_new, notice] = h.change_email(&session, "easy2@example.com").await;
    assert_eq!(notice.to, "easy@example.com");
    assert!(!notice.text.contains("/verify"));
    let r = h.code_change("easy2@example.com", &to_new.code()).await;
    assert_eq!(r.body["user"]["email"], "easy2@example.com", "{}", r.body);
}

#[tokio::test]
async fn old_sessions_must_reauthenticate_to_change_the_password() {
    let mut h = harness_with(|c| c.auth.require_reauthentication = true).await;
    let session = h.confirmed("reauth@example.com").await;
    let token = session["access_token"].as_str();
    let app = h.app.clone();
    let put = move |body: Value| {
        let (app, token) = (app.clone(), token.map(str::to_owned));
        async move { call(&app, Method::PUT, "/auth/v1/user", token.as_deref(), body).await }
    };
    // A session that has just signed in needs no code.
    assert_eq!(put(json!({ "password": "first new password" })).await.status, StatusCode::OK);
    db().await.execute("update auth.sessions set created_at = now() - interval '25 hours'", &[]).await.unwrap();
    let r = put(json!({ "password": "second new password" })).await;
    assert_eq!(r.text("code"), "reauthentication_needed");

    let r = call(&h.app, Method::GET, "/auth/v1/reauthenticate", token, Value::Null).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let mail = h.mail().await;
    assert!(!mail.text.contains("/verify"));
    let code = mail.code();
    let wrong = if code == "000000" { "000001" } else { "000000" };
    let r = put(json!({ "password": "second new password", "nonce": wrong })).await;
    assert_eq!(r.text("code"), "reauthentication_not_valid");
    let attempts = db()
        .await
        .query_one("select attempts from auth.one_time_tokens where token_type = 'reauthentication'", &[])
        .await
        .unwrap();
    assert_eq!(attempts.get::<_, i32>(0), 1);
    let r = put(json!({ "password": "second new password", "nonce": code })).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    // The code is spent.
    let r = put(json!({ "password": "third new password", "nonce": code })).await;
    assert_eq!(r.text("code"), "reauthentication_not_valid");
}

/// Every writer locks the user's row before any of its sessions or tokens, so
/// that two requests cannot each hold what the other waits for. While `held`
/// is locked, the request must queue on it without owning `free`.
async fn must_wait_without_locking(held: &str, request: impl Future<Output = Reply>, free: &str) -> Reply {
    let mut blocker = db().await;
    let mut observer = db().await;
    let tx = blocker.transaction().await.unwrap();
    tx.query(held, &[]).await.unwrap();
    let check = async {
        client::wait_for_blocked(&observer, DB, 1).await;
        let probe = observer.transaction().await.unwrap();
        probe.query(&format!("{free} nowait"), &[]).await.expect("lock order is inverted");
        probe.rollback().await.unwrap();
        tx.commit().await.unwrap();
    };
    tokio::join!(request, check).0
}

#[tokio::test]
async fn requests_lock_the_user_before_sessions_and_tokens() {
    let mut h = harness().await;
    let email = "order@example.com";
    let session = h.confirmed(email).await;
    let id = session["user"]["id"].as_str().unwrap().to_owned();
    let user = format!("select 1 from auth.users where id = '{id}' for update");
    let tokens = format!("select 1 from auth.one_time_tokens where user_id = '{id}' for update");
    let sessions = format!("select 1 from auth.sessions where user_id = '{id}' for update");

    age_tokens(email).await;
    let r = must_wait_without_locking(&user, h.post("/auth/v1/recover", json!({ "email": email })), &tokens).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let mail = h.mail().await;

    let body = json!({ "refresh_token": session["refresh_token"] });
    let refresh = h.post("/auth/v1/token?grant_type=refresh_token", body);
    let r = must_wait_without_locking(&user, refresh, &sessions).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);

    let body = json!({ "type": "recovery", "token_hash": mail.token() });
    let r = must_wait_without_locking(&user, h.post("/auth/v1/verify", body), &tokens).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);

    age_tokens(email).await;
    h.post("/auth/v1/recover", json!({ "email": email })).await;
    let code = h.mail().await.code();
    let body = json!({ "type": "recovery", "email": email, "token": code });
    let r = must_wait_without_locking(&user, h.post("/auth/v1/verify", body), &tokens).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);

    // Waiting for the send slot must not hold the user's row either.
    let slot = format!("select pg_advisory_xact_lock(hashtextextended('{id}' || 'email_change', 0))");
    let row = format!("select 1 from auth.users where id = '{id}' for no key update");
    let fresh = h.login(email).await.body;
    let token = fresh["access_token"].as_str();
    let body = json!({ "email": "order-new@example.com", "data": { "a": 1 } });
    let put = call(&h.app, Method::PUT, "/auth/v1/user", token, body);
    let r = must_wait_without_locking(&slot, put, &row).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
}

#[tokio::test]
async fn invitations_and_generated_links() {
    let mut h = harness().await;
    let admin = key("service_role");
    let admin = Some(admin.as_str());
    let body = json!({ "email": "guest@example.com", "data": { "team": "a" } });
    let r = call(&h.app, Method::POST, "/auth/v1/invite", admin, body).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert!(r.body["invited_at"].is_string());
    let link = h.mail().await.link();
    let location = h.follow(&link).await;
    assert_eq!(param(&location, "type"), "invite");
    let body = json!({ "email": "guest@example.com" });
    assert_eq!(call(&h.app, Method::POST, "/auth/v1/invite", admin, body).await.text("code"), "email_exists");

    let body = json!({ "type": "signup", "email": "generated@example.com", "password": PASSWORD });
    let r = call(&h.app, Method::POST, "/auth/v1/admin/generate_link", admin, body).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.body["verification_type"], "signup");
    assert_eq!(r.body["email"], "generated@example.com");
    assert!(r.text("action_link").contains(r.text("hashed_token")));
    h.no_mail().await;
    let body = json!({ "type": "signup", "token_hash": r.text("hashed_token") });
    assert_eq!(h.post("/auth/v1/verify", body).await.status, StatusCode::OK);
    // A password set together with the confirmation link survives it.
    assert_eq!(h.login("generated@example.com").await.status, StatusCode::OK);

    let body = json!({ "type": "recovery", "email": "nobody@example.com" });
    let r = call(&h.app, Method::POST, "/auth/v1/admin/generate_link", admin, body).await;
    assert_eq!(r.text("code"), "user_not_found");
}

/// A certificate authority of the test's own and a relay certificate under it.
fn test_pki() -> (String, TlsAcceptor) {
    let ca_key = KeyPair::generate().unwrap();
    let mut ca = CertificateParams::new(Vec::new()).unwrap();
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca_cert = ca.self_signed(&ca_key).unwrap();
    let issuer = Issuer::new(ca, ca_key);
    let key = KeyPair::generate().unwrap();
    let leaf = CertificateParams::new(vec!["localhost".to_owned()]).unwrap().signed_by(&key, &issuer).unwrap();
    let provider = Arc::new(tokio_rustls::rustls::crypto::aws_lc_rs::default_provider());
    let config = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![leaf.der().clone()], PrivatePkcs8KeyDer::from(key.serialize_der()).into())
        .unwrap();
    (ca_cert.pem(), TlsAcceptor::from(Arc::new(config)))
}

/// A relay that only accepts mail inside TLS.
async fn tls_relay(acceptor: TlsAcceptor, starttls: bool) -> (u16, mpsc::UnboundedReceiver<Mail>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (sender, inbox) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let (acceptor, sender) = (acceptor.clone(), sender.clone());
            tokio::spawn(async move {
                let stream = if starttls {
                    match converse(stream, true, true, &sender).await {
                        Ok(Some(stream)) => stream,
                        _ => return,
                    }
                } else {
                    stream
                };
                // A client that rejects the certificate fails here.
                if let Ok(stream) = acceptor.accept(stream).await {
                    // A broken pipe here shows up as a mail that never arrives.
                    let _ = converse(stream, !starttls, false, &sender).await;
                }
            });
        }
    });
    (port, inbox)
}

async fn sends_over(mode: SmtpTls, trust_ca: bool, address: &str) -> Option<Mail> {
    let (ca, acceptor) = test_pki();
    let (port, mut inbox) = tls_relay(acceptor, mode == SmtpTls::Starttls).await;
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), ca).unwrap();
    let mut config = common::config(DB);
    config.auth.smtp = Some(SmtpConfig {
        host: "localhost".into(),
        port,
        username: None,
        password: None,
        from: "Olimpobase <no-reply@example.com>".into(),
        tls: mode,
        ca_file: trust_ca.then(|| file.path().to_owned()),
    });
    let app = common::router(DB, "", config).await;
    let r = call(&app, Method::POST, "/auth/v1/otp", Some(&key("anon")), json!({ "email": address })).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    tokio::time::timeout(Duration::from_secs(3), inbox.recv()).await.ok().flatten()
}

#[tokio::test]
async fn delivers_over_starttls_and_implicit_tls() {
    for (mode, address) in [(SmtpTls::Starttls, "starttls@example.com"), (SmtpTls::Implicit, "implicit@example.com")] {
        let mail = sends_over(mode, true, address).await.unwrap_or_else(|| panic!("no mail over {mode:?}"));
        assert_eq!(mail.to, address);
    }
}

#[tokio::test]
async fn an_untrusted_relay_certificate_gets_no_mail() {
    for (mode, address) in [(SmtpTls::Starttls, "bad1@example.com"), (SmtpTls::Implicit, "bad2@example.com")] {
        assert!(sends_over(mode, false, address).await.is_none(), "{mode:?}");
    }
}
