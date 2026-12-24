//! External sign in against a fake provider served over TLS with a private
//! authority. Owns `ob_test_auth_oauth`.

mod client;
mod common;

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};

use axum::{
    Router,
    body::Body,
    http::{Method, Request, StatusCode},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use client::{Reply, json as call, send};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use olimpobase::config::{Config, GithubEndpoints, OAuthProvider};
use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair, PublicKeyData};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
};
use tokio_rustls::{TlsAcceptor, rustls::ServerConfig, rustls::pki_types::PrivatePkcs8KeyDer};

const DB: &str = "ob_test_auth_oauth";
const PASSWORD: &str = "correct horse battery";
const CLIENT: &str = "olimpo-client";
const SECRET: &str = "olimpo-client-secret";

/// What the fake provider knows: codes it handed out and who each one is.
#[derive(Default)]
struct Grants {
    codes: HashMap<String, (Value, String)>,
    discovery_issuer: Option<String>,
}

#[derive(Clone)]
struct Fake {
    url: String,
    signing: Arc<EncodingKey>,
    jwk: Value,
    grants: Arc<Mutex<Grants>>,
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs()
}

impl Fake {
    fn id_token_with(&self, key: &EncodingKey, claims: &Value) -> String {
        let mut header = Header::new(Algorithm::ES256);
        header.kid = Some("k1".into());
        jsonwebtoken::encode(&header, claims, key).unwrap()
    }

    /// Claims of a person, valid unless the caller overrides them.
    fn person(&self, sub: &str, email: &str, extra: Value) -> Value {
        let mut claims = json!({
            "iss": self.url, "aud": CLIENT, "sub": sub, "email": email, "email_verified": true,
            "name": format!("Person {sub}"), "iat": now(), "exp": now() + 600,
        });
        for (key, value) in extra.as_object().unwrap() {
            claims[key] = value.clone();
        }
        claims
    }

    fn answer(&self, method: &str, path: &str, bearer: &str, body: &str) -> (u16, Value) {
        let form: HashMap<String, String> = form_urlencoded::parse(body.as_bytes()).into_owned().collect();
        let mut grants = self.grants.lock().unwrap();
        match (method, path) {
            ("GET", "/.well-known/openid-configuration") => (
                200,
                json!({
                    "issuer": grants.discovery_issuer.clone().unwrap_or_else(|| self.url.clone()),
                    "authorization_endpoint": format!("{}/auth", self.url),
                    "token_endpoint": format!("{}/token", self.url),
                    "jwks_uri": format!("{}/jwks", self.url),
                }),
            ),
            ("GET", "/jwks") => (200, json!({ "keys": [self.jwk] })),
            ("POST", "/token" | "/gh/token") => {
                let Some((claims, challenge)) = grants.codes.remove(form.get("code").map_or("", String::as_str)) else {
                    return (400, json!({ "error": "invalid_grant" }));
                };
                let proof = URL_SAFE_NO_PAD.encode(Sha256::digest(form["code_verifier"].as_bytes()));
                if form["client_secret"] != SECRET || proof != challenge {
                    return (401, json!({ "error": "invalid_client" }));
                }
                let access = format!("provider-access-{}", claims["sub"].as_str().unwrap());
                let id_token = self.id_token_with(&self.signing, &claims);
                (200, json!({ "access_token": access, "refresh_token": "provider-refresh", "id_token": id_token }))
            }
            ("GET", "/gh/api/user") => (200, json!({ "id": 4242, "login": bearer, "name": "Octo" })),
            ("GET", "/gh/api/user/emails") => (
                200,
                json!([{ "email": "octo@example.com", "primary": true, "verified": !bearer.ends_with("unverified") }]),
            ),
            _ => (404, json!({})),
        }
    }
}

async fn serve<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(stream: S, fake: Fake) -> std::io::Result<()> {
    let mut stream = BufReader::new(stream);
    let mut line = String::new();
    stream.read_line(&mut line).await?;
    let mut parts = line.split_whitespace().map(str::to_owned);
    let (method, path) = (parts.next().unwrap_or_default(), parts.next().unwrap_or_default());
    let (mut length, mut bearer) = (0, String::new());
    loop {
        let mut header = String::new();
        stream.read_line(&mut header).await?;
        if header.trim().is_empty() {
            break;
        }
        let Some((name, value)) = header.split_once(':') else { continue };
        match name.to_ascii_lowercase().as_str() {
            "content-length" => length = value.trim().parse().unwrap_or(0),
            "authorization" => bearer = value.trim().trim_start_matches("Bearer ").to_owned(),
            _ => {}
        }
    }
    let mut body = vec![0; length];
    stream.read_exact(&mut body).await?;
    let (status, reply) = fake.answer(&method, &path, &bearer, &String::from_utf8_lossy(&body));
    let reply = reply.to_string();
    let head = format!(
        "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        reply.len()
    );
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(reply.as_bytes()).await?;
    stream.shutdown().await
}

fn es256_key() -> KeyPair {
    KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap()
}

/// Start the provider and write its authority where the server can trust it.
async fn provider() -> (Fake, tempfile::NamedTempFile) {
    let ca_key = KeyPair::generate().unwrap();
    let mut ca = CertificateParams::new(Vec::new()).unwrap();
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca_cert = ca.self_signed(&ca_key).unwrap();
    let issuer = Issuer::new(ca, ca_key);
    let tls_key = KeyPair::generate().unwrap();
    let leaf = CertificateParams::new(vec!["localhost".to_owned()]).unwrap().signed_by(&tls_key, &issuer).unwrap();
    let crypto = Arc::new(tokio_rustls::rustls::crypto::aws_lc_rs::default_provider());
    let tls = ServerConfig::builder_with_provider(crypto)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![leaf.der().clone()], PrivatePkcs8KeyDer::from(tls_key.serialize_der()).into())
        .unwrap();
    let acceptor = TlsAcceptor::from(Arc::new(tls));

    let signing = es256_key();
    let point = signing.der_bytes();
    let jwk = json!({
        "kty": "EC", "crv": "P-256", "kid": "k1", "alg": "ES256", "use": "sig",
        "x": URL_SAFE_NO_PAD.encode(&point[1..33]), "y": URL_SAFE_NO_PAD.encode(&point[33..65]),
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fake = Fake {
        url: format!("https://localhost:{}", listener.local_addr().unwrap().port()),
        signing: Arc::new(EncodingKey::from_ec_der(&signing.serialize_der())),
        jwk,
        grants: Arc::default(),
    };
    let server = fake.clone();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let (acceptor, fake) = (acceptor.clone(), server.clone());
            tokio::spawn(async move {
                if let Ok(stream) = acceptor.accept(stream).await {
                    // A failure here reaches the test as a failed sign in.
                    let _ = serve(stream, fake).await;
                }
            });
        }
    });
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), ca_cert.pem()).unwrap();
    (fake, file)
}

struct Harness {
    app: Router,
    fake: Fake,
    _ca: tempfile::NamedTempFile,
}

/// Where a flow currently is: the browser's cookie and the provider request.
struct Flow {
    cookie: String,
    request: HashMap<String, String>,
}

async fn harness() -> Harness {
    harness_with(|_| {}).await
}

async fn harness_with(adjust: impl FnOnce(&mut Config)) -> Harness {
    let (fake, ca) = provider().await;
    let mut config = common::config(DB);
    config.auth.autoconfirm = true;
    config.auth.redirect_allow_list = vec!["https://app.example.com/*".into()];
    config.auth.oauth_ca_file = Some(ca.path().to_owned());
    let provider = |name: &str, issuer: Option<String>| OAuthProvider {
        name: name.into(),
        client_ids: vec![CLIENT.into(), "olimpo-ios".into()],
        secret: SECRET.into(),
        issuer,
        scopes: vec![],
        github: GithubEndpoints {
            authorize: format!("{}/gh/authorize", fake.url),
            token: format!("{}/gh/token", fake.url),
            api: format!("{}/gh/api", fake.url),
        },
    };
    config.auth.oauth = vec![provider("google", Some(fake.url.clone())), provider("github", None)];
    adjust(&mut config);
    Harness { app: common::router(DB, "", config).await, fake, _ca: ca }
}

fn pairs(url: &str) -> HashMap<String, String> {
    let query = url.split_once(['?', '#']).map_or("", |(_, q)| q);
    let query = query.split('#').next().unwrap();
    form_urlencoded::parse(query.as_bytes()).into_owned().collect()
}

impl Harness {
    async fn get(&self, uri: &str, cookie: Option<&str>) -> Reply {
        let mut request = Request::builder().uri(uri);
        if let Some(cookie) = cookie {
            request = request.header("cookie", cookie);
        }
        send(&self.app, request.body(Body::empty()).unwrap()).await
    }

    async fn begin(&self, uri: &str) -> Flow {
        let r = self.get(uri, None).await;
        assert_eq!(r.status, StatusCode::FOUND, "{}", r.body);
        let location = r.headers["location"].to_str().unwrap();
        assert!(location.starts_with(&self.fake.url), "{location}");
        let cookie = r.headers["set-cookie"].to_str().unwrap();
        assert!(cookie.contains("HttpOnly") && cookie.contains("SameSite=Lax"), "{cookie}");
        Flow { cookie: cookie.split(';').next().unwrap().to_owned(), request: pairs(location) }
    }

    /// The person approves at the provider; returns the callback URL.
    fn approve(&self, flow: &Flow, mut claims: Value) -> String {
        if let Some(nonce) = flow.request.get("nonce") {
            claims["nonce"] = json!(nonce);
        }
        let code = format!("code-{}", uuid::Uuid::new_v4());
        let challenge = flow.request["code_challenge"].clone();
        self.fake.grants.lock().unwrap().codes.insert(code.clone(), (claims, challenge));
        format!("/auth/v1/callback?code={code}&state={}", flow.request["state"])
    }

    async fn finish(&self, uri: &str, cookie: &str) -> String {
        let r = self.get(uri, Some(cookie)).await;
        assert_eq!(r.status, StatusCode::FOUND, "{}", r.body);
        r.headers["location"].to_str().unwrap().to_owned()
    }

    /// A whole implicit sign in; the parameters of the final redirect.
    async fn sign_in(&self, provider: &str, claims: Value) -> HashMap<String, String> {
        let flow = self.begin(&format!("/auth/v1/authorize?provider={provider}")).await;
        let callback = self.approve(&flow, claims);
        pairs(&self.finish(&callback, &flow.cookie).await)
    }

    async fn user(&self, token: &str) -> Value {
        call(&self.app, Method::GET, "/auth/v1/user", Some(token), Value::Null).await.body
    }

    async fn signup(&self, email: &str) -> Value {
        let body = json!({ "email": email, "password": PASSWORD });
        call(&self.app, Method::POST, "/auth/v1/signup", None, body).await.body
    }

    async fn id_token(&self, token: &str, nonce: Option<&str>) -> Reply {
        let body = json!({ "provider": "google", "id_token": token, "nonce": nonce });
        call(&self.app, Method::POST, "/auth/v1/token?grant_type=id_token", None, body).await
    }
}

async fn db() -> tokio_postgres::Client {
    common::admin_client(&common::admin_url_for(DB)).await
}

#[tokio::test]
async fn implicit_sign_in_creates_an_account_bound_to_one_browser_and_one_use() {
    let h = harness().await;
    let flow = h.begin("/auth/v1/authorize?provider=google&redirect_to=https://app.example.com/in").await;
    assert_eq!(flow.request["client_id"], CLIENT);
    assert_eq!(flow.request["scope"], "openid email profile");
    assert_eq!(flow.request["redirect_uri"], format!("{}/auth/v1/callback", common::config(DB).external_url));
    let callback = h.approve(&flow, h.fake.person("g1", "new@example.com", json!({})));

    // Without the cookie, or with another flow's, the callback is worthless.
    assert_eq!(h.get(&callback, None).await.text("code"), "bad_oauth_state");
    let other = h.begin("/auth/v1/authorize?provider=google").await;
    assert_eq!(h.get(&callback, Some(&other.cookie)).await.text("code"), "bad_oauth_state");

    let location = h.finish(&callback, &flow.cookie).await;
    assert!(location.starts_with("https://app.example.com/in#"), "{location}");
    let params = pairs(&location);
    assert_eq!(params["provider_token"], "provider-access-g1");
    let user = h.user(&params["access_token"]).await;
    assert_eq!(user["email"], "new@example.com");
    assert_eq!(user["app_metadata"]["provider"], "google");
    assert_eq!(user["user_metadata"]["name"], "Person g1");
    assert!(user["email_confirmed_at"].is_string());
    // Spent.
    assert_eq!(h.get(&callback, Some(&flow.cookie)).await.text("code"), "bad_oauth_state");

    // Coming back finds the same account.
    let again = h.sign_in("google", h.fake.person("g1", "new@example.com", json!({}))).await;
    assert_eq!(h.user(&again["access_token"]).await["id"], user["id"]);
}

#[tokio::test]
async fn pkce_flow_returns_a_code_and_the_provider_tokens_once() {
    let h = harness().await;
    let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
    let challenge = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
    let uri = format!(
        "/auth/v1/authorize?provider=google&prompt=consent&state=mine&redirect_to=https://evil.example.net/x\
         &code_challenge={challenge}&code_challenge_method=s256"
    );
    let flow = h.begin(&uri).await;
    assert_eq!(flow.request["prompt"], "consent");
    assert_ne!(flow.request["state"], "mine");
    let callback = h.approve(&flow, h.fake.person("p1", "pkce@example.com", json!({})));
    let location = h.finish(&callback, &flow.cookie).await;
    // A foreign redirect target falls back to the site.
    assert!(location.starts_with(&common::config(DB).auth.site_url), "{location}");
    assert!(!location.contains("access_token"));
    let code = pairs(&location)["code"].clone();
    let exchange = |v: &str| json!({ "auth_code": code, "code_verifier": v });
    let uri = "/auth/v1/token?grant_type=pkce";
    let r = call(&h.app, Method::POST, uri, None, exchange(&"x".repeat(43))).await;
    assert_eq!(r.text("code"), "bad_code_verifier");
    let r = call(&h.app, Method::POST, uri, None, exchange(verifier)).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.body["provider_token"], "provider-access-p1");
    assert_eq!(r.body["provider_refresh_token"], "provider-refresh");
    let r = call(&h.app, Method::POST, uri, None, exchange(verifier)).await;
    assert_eq!(r.text("code"), "flow_state_not_found");
}

#[tokio::test]
async fn existing_accounts_are_joined_only_through_a_verified_address() {
    let h = harness().await;
    let owner = h.signup("owner@example.com").await;
    let unverified = h.fake.person("u1", "owner@example.com", json!({ "email_verified": false }));
    let params = h.sign_in("google", unverified).await;
    assert_eq!(params["error_code"], "provider_email_needs_verification");
    assert!(!params.contains_key("access_token"));

    let params = h.sign_in("google", h.fake.person("u1", "owner@example.com", json!({}))).await;
    let user = h.user(&params["access_token"]).await;
    assert_eq!(user["id"], owner["user"]["id"]);
    assert_eq!(user["app_metadata"]["providers"], json!(["email", "google"]));

    // Someone squatted the address with a password and never confirmed it.
    let squatter = h.signup("squatted@example.com").await;
    let id = squatter["user"]["id"].as_str().unwrap();
    db().await.execute("update auth.users set email_confirmed_at = null where id::text = $1", &[&id]).await.unwrap();
    let params = h.sign_in("google", h.fake.person("s1", "squatted@example.com", json!({}))).await;
    assert_eq!(h.user(&params["access_token"]).await["id"], id);
    let body = json!({ "email": "squatted@example.com", "password": PASSWORD });
    let r = call(&h.app, Method::POST, "/auth/v1/token?grant_type=password", None, body).await;
    assert_eq!(r.text("code"), "invalid_credentials", "{}", r.body);
    let body = json!({ "refresh_token": squatter["refresh_token"] });
    let r = call(&h.app, Method::POST, "/auth/v1/token?grant_type=refresh_token", None, body).await;
    assert_eq!(r.text("code"), "refresh_token_not_found");
}

#[tokio::test]
async fn identities_are_linked_listed_and_unlinked() {
    let h = harness().await;
    let session = h.signup("linker@example.com").await;
    let token = session["access_token"].as_str().unwrap();
    let uri = "/auth/v1/user/identities/authorize?provider=github&skip_http_redirect=true";
    let r = call(&h.app, Method::GET, uri, Some(token), Value::Null).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let url = r.text("url").to_owned();
    let start = url.strip_prefix(&common::config(DB).external_url).unwrap().to_owned();
    let flow = h.begin(&start).await;
    // The ticket in that URL works once.
    assert_eq!(h.get(&start, None).await.text("code"), "flow_state_not_found");
    let callback = h.approve(&flow, json!({ "sub": "octocat" }));
    let params = pairs(&h.finish(&callback, &flow.cookie).await);
    let user = h.user(&params["access_token"]).await;
    assert_eq!(user["id"], session["user"]["id"]);
    assert_eq!(user["app_metadata"]["providers"], json!(["email", "github"]));
    let identity = |provider: &str| {
        let list = user["identities"].as_array().unwrap();
        list.iter().find(|i| i["provider"] == provider).unwrap()["identity_id"].as_str().unwrap().to_owned()
    };

    // The same provider account cannot also belong to someone else.
    let other = h.signup("second@example.com").await;
    let other_token = other["access_token"].as_str().unwrap();
    let r = call(&h.app, Method::GET, uri, Some(other_token), Value::Null).await;
    let start = r.text("url").strip_prefix(&common::config(DB).external_url).unwrap().to_owned();
    let flow = h.begin(&start).await;
    let callback = h.approve(&flow, json!({ "sub": "octocat" }));
    assert_eq!(pairs(&h.finish(&callback, &flow.cookie).await)["error_code"], "identity_already_exists");

    let delete = |id: String| format!("/auth/v1/user/identities/{id}");
    let r = call(&h.app, Method::DELETE, &delete(identity("github")), Some(other_token), Value::Null).await;
    assert_eq!(r.text("code"), "identity_not_found");
    let r = call(&h.app, Method::DELETE, &delete(identity("github")), Some(token), Value::Null).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(h.user(token).await["app_metadata"]["providers"], json!(["email"]));
    let r = call(&h.app, Method::DELETE, &delete(identity("email")), Some(token), Value::Null).await;
    assert_eq!(r.text("code"), "single_identity_not_deletable");

    // Changing the address must not hide the other identities.
    let callback_uri = "/auth/v1/user/identities/authorize?provider=github";
    let r = call(&h.app, Method::GET, callback_uri, Some(token), Value::Null).await;
    let start = r.text("url").strip_prefix(&common::config(DB).external_url).unwrap().to_owned();
    let flow = h.begin(&start).await;
    let callback = h.approve(&flow, json!({ "sub": "octocat" }));
    h.finish(&callback, &flow.cookie).await;
    let body = json!({ "email": "renamed@example.com" });
    let r = call(&h.app, Method::PUT, "/auth/v1/user", Some(token), body).await;
    assert_eq!(r.body["app_metadata"]["providers"], json!(["email", "github"]), "{}", r.body);
}

#[tokio::test]
async fn github_needs_a_verified_address() {
    let h = harness().await;
    let params = h.sign_in("github", json!({ "sub": "unverified" })).await;
    assert_eq!(params["error_code"], "provider_email_needs_verification", "{params:?}");
}

#[tokio::test]
async fn id_tokens_are_checked_in_full() {
    let h = harness().await;
    let person = |extra: Value| h.fake.person("n1", "native@example.com", extra);
    let sign = |claims: Value| h.fake.id_token_with(&h.fake.signing, &claims);
    let hashed = hex::encode(Sha256::digest(b"raw-nonce"));

    let good = sign(person(json!({ "nonce": hashed, "aud": "olimpo-ios" })));
    let r = h.id_token(&good, Some("raw-nonce")).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.body["user"]["email"], "native@example.com");

    let stranger = EncodingKey::from_ec_der(&es256_key().serialize_der());
    let bad = [
        (good.clone(), Some("other-nonce")),
        (good, None),
        (sign(person(json!({}))), Some("raw-nonce")),
        (sign(person(json!({ "aud": "someone-else" }))), None),
        (sign(person(json!({ "iss": "https://evil.example.net" }))), None),
        (sign(person(json!({ "exp": now() - 120 }))), None),
        (h.fake.id_token_with(&stranger, &person(json!({}))), None),
        (
            jsonwebtoken::encode(
                &Header::default(),
                &person(json!({})),
                &EncodingKey::from_secret(SECRET.as_bytes()).unwrap(),
            )
            .unwrap(),
            None,
        ),
    ];
    for (token, nonce) in bad {
        let r = h.id_token(&token, nonce).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{token} {}", r.body);
        assert_eq!(r.text("code"), "bad_jwt", "{}", r.body);
    }
}

#[tokio::test]
async fn a_discovery_document_for_another_issuer_is_refused() {
    let h = harness().await;
    h.fake.grants.lock().unwrap().discovery_issuer = Some("https://evil.example.net".into());
    let r = h.get("/auth/v1/authorize?provider=google", None).await;
    assert_eq!(r.text("code"), "bad_oauth_callback", "{}", r.body);
    let r = h.get("/auth/v1/authorize?provider=facebook", None).await;
    assert_eq!(r.text("code"), "provider_disabled");
}

#[tokio::test]
async fn an_untrusted_provider_certificate_is_refused_and_signup_can_be_closed() {
    let h = harness_with(|c| c.auth.oauth_ca_file = None).await;
    let r = h.get("/auth/v1/authorize?provider=google", None).await;
    assert_eq!(r.text("code"), "bad_oauth_callback", "{}", r.body);

    let h = harness_with(|c| c.auth.disable_signup = true).await;
    let params = h.sign_in("google", h.fake.person("closed", "closed@example.com", json!({}))).await;
    assert_eq!(params["error_code"], "signup_disabled", "{params:?}");
    let settings = call(&h.app, Method::GET, "/auth/v1/settings", None, Value::Null).await;
    assert_eq!(settings.body["external"]["google"], true, "{}", settings.body);
}
