//! What each kind of provider needs: where to send the browser, how to trade
//! the code, and who the person turned out to be.

use std::time::{Duration, Instant};

use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header, jwk::JwkSet};
use serde::Deserialize;
use serde_json::{Map, Value};
use tokio::sync::Mutex;

use super::http::{Http, HttpError};
use crate::{config::OAuthProvider, crypto};

/// How long discovery documents and signing keys are trusted.
const CACHE_TTL: Duration = Duration::from_secs(3600);
/// An unknown key id refetches early, but no more often than this.
const REFETCH_FLOOR: Duration = Duration::from_secs(60);
/// Only asymmetric algorithms: a shared secret algorithm would let anyone who
/// knows a public key forge tokens.
const ALGORITHMS: [Algorithm; 8] = [
    Algorithm::RS256,
    Algorithm::RS384,
    Algorithm::RS512,
    Algorithm::PS256,
    Algorithm::PS384,
    Algorithm::PS512,
    Algorithm::ES256,
    Algorithm::ES384,
];

#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    #[error(transparent)]
    Http(#[from] HttpError),
    #[error("invalid token: {0}")]
    Token(#[from] jsonwebtoken::errors::Error),
    #[error("{0}")]
    Invalid(&'static str),
}

/// The person a provider vouches for.
#[derive(Debug, Clone)]
pub struct Profile {
    pub subject: String,
    pub email: Option<String>,
    pub email_verified: bool,
    pub claims: Map<String, Value>,
}

/// The provider's tokens, handed to the client once.
#[derive(Debug, Default, Clone, Deserialize, serde::Serialize)]
pub struct Tokens {
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: Option<String>,
    #[serde(default, skip_serializing)]
    pub id_token: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct Discovery {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    jwks_uri: String,
    #[serde(default)]
    userinfo_endpoint: Option<String>,
}

pub struct Provider {
    pub config: OAuthProvider,
    discovery: Mutex<Option<(Instant, Discovery)>>,
    keys: Mutex<Option<(Instant, JwkSet)>>,
}

/// What the flow that requested an ID token expects it to be bound to.
pub enum Nonce<'a> {
    /// Our own value, sent in the authorization request.
    Exact(&'a str),
    /// `signInWithIdToken`: the token carries the SHA-256 of the client's value.
    HashOf(Option<&'a str>),
}

impl Provider {
    pub fn new(config: OAuthProvider) -> Self {
        Self { config, discovery: Mutex::new(None), keys: Mutex::new(None) }
    }

    pub fn client_id(&self) -> &str {
        self.config.client_ids.first().map_or("", String::as_str)
    }

    async fn discovery(&self, http: &Http) -> Result<Discovery, ProviderError> {
        let issuer = self.config.issuer.as_deref().ok_or(ProviderError::Invalid("not an OpenID provider"))?;
        let mut cached = self.discovery.lock().await;
        if let Some((at, document)) = cached.as_ref()
            && at.elapsed() < CACHE_TTL
        {
            return Ok(document.clone());
        }
        let url = format!("{}/.well-known/openid-configuration", issuer.trim_end_matches('/'));
        let document: Discovery = http.get(&url, None).await?;
        // A document naming another issuer could redirect trust elsewhere.
        if document.issuer != issuer {
            return Err(ProviderError::Invalid("discovery document names a different issuer"));
        }
        *cached = Some((Instant::now(), document.clone()));
        Ok(document)
    }

    async fn key(&self, http: &Http, uri: &str, kid: Option<&str>) -> Result<DecodingKey, ProviderError> {
        let find = |set: &JwkSet| match kid {
            Some(kid) => set.find(kid).cloned(),
            None if set.keys.len() == 1 => set.keys.first().cloned(),
            None => None,
        };
        let mut cached = self.keys.lock().await;
        if let Some((at, set)) = cached.as_ref() {
            let fresh = at.elapsed() < CACHE_TTL;
            match find(set) {
                Some(key) if fresh => return Ok(DecodingKey::from_jwk(&key)?),
                None if at.elapsed() < REFETCH_FLOOR => return Err(ProviderError::Invalid("unknown signing key")),
                _ => {}
            }
        }
        let set: JwkSet = http.get(uri, None).await?;
        let key = find(&set);
        *cached = Some((Instant::now(), set));
        Ok(DecodingKey::from_jwk(&key.ok_or(ProviderError::Invalid("unknown signing key"))?)?)
    }

    /// Check signature, issuer, audience, expiry and nonce of an ID token.
    pub async fn verify_id_token(&self, http: &Http, token: &str, nonce: Nonce<'_>) -> Result<Profile, ProviderError> {
        let document = self.discovery(http).await?;
        let header = decode_header(token)?;
        if !ALGORITHMS.contains(&header.alg) {
            return Err(ProviderError::Invalid("unsupported signing algorithm"));
        }
        let key = self.key(http, &document.jwks_uri, header.kid.as_deref()).await?;
        let mut validation = Validation::new(header.alg);
        validation.set_issuer(&[&document.issuer]);
        validation.set_audience(&self.config.client_ids);
        validation.set_required_spec_claims(&["exp", "iss", "aud", "sub"]);
        let claims = decode::<Map<String, Value>>(token, &key, &validation)?.claims;

        let found = claims.get("nonce").and_then(Value::as_str);
        let matches = match nonce {
            Nonce::Exact(expected) => found == Some(expected),
            Nonce::HashOf(Some(raw)) => found == Some(crypto::sha256_hex(raw).as_str()),
            Nonce::HashOf(None) => found.is_none(),
        };
        if !matches {
            return Err(ProviderError::Invalid("nonce does not match"));
        }
        profile(claims)
    }

    pub async fn authorize_endpoint(&self, http: &Http) -> Result<String, ProviderError> {
        match self.config.issuer {
            Some(_) => Ok(self.discovery(http).await?.authorization_endpoint),
            None => Ok(self.config.github.authorize.clone()),
        }
    }

    pub fn default_scopes(&self) -> &'static [&'static str] {
        if self.config.issuer.is_some() { &["openid", "email", "profile"] } else { &["read:user", "user:email"] }
    }

    /// Trade the authorization code and learn who authorized it.
    pub async fn exchange(
        &self,
        http: &Http,
        code: &str,
        redirect_uri: &str,
        verifier: &str,
        nonce: &str,
    ) -> Result<(Profile, Tokens), ProviderError> {
        let token_endpoint = match self.config.issuer {
            Some(_) => self.discovery(http).await?.token_endpoint,
            None => self.config.github.token.clone(),
        };
        let form = [
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", redirect_uri),
            ("client_id", self.client_id()),
            ("client_secret", &self.config.secret),
            ("code_verifier", verifier),
        ];
        let tokens: Tokens = http.post_form(&token_endpoint, &form).await?;
        let profile = match &self.config.issuer {
            Some(_) => self.oidc_profile(http, &tokens, nonce).await?,
            None => self.github_profile(http, &tokens.access_token).await?,
        };
        Ok((profile, tokens))
    }

    async fn oidc_profile(&self, http: &Http, tokens: &Tokens, nonce: &str) -> Result<Profile, ProviderError> {
        let id_token = tokens.id_token.as_deref().ok_or(ProviderError::Invalid("no ID token"))?;
        let mut profile = self.verify_id_token(http, id_token, Nonce::Exact(nonce)).await?;
        // Some providers publish the address only at the userinfo endpoint.
        if profile.email.is_none()
            && let Some(endpoint) = self.discovery(http).await?.userinfo_endpoint
        {
            let info: Map<String, Value> = http.get(&endpoint, Some(&tokens.access_token)).await?;
            let info = self::profile(info)?;
            if info.subject != profile.subject {
                return Err(ProviderError::Invalid("userinfo belongs to someone else"));
            }
            profile.email = info.email;
            profile.email_verified = info.email_verified;
        }
        Ok(profile)
    }

    async fn github_profile(&self, http: &Http, token: &str) -> Result<Profile, ProviderError> {
        #[derive(Deserialize)]
        struct Address {
            email: String,
            primary: bool,
            verified: bool,
        }
        let api = self.config.github.api.trim_end_matches('/');
        let user: Map<String, Value> = http.get(&format!("{api}/user"), Some(token)).await?;
        let subject = user.get("id").and_then(Value::as_u64).ok_or(ProviderError::Invalid("no user id"))?.to_string();
        let addresses: Vec<Address> = http.get(&format!("{api}/user/emails"), Some(token)).await?;
        let chosen = addresses
            .iter()
            .find(|a| a.primary && a.verified)
            .or_else(|| addresses.iter().find(|a| a.verified))
            .or_else(|| addresses.iter().find(|a| a.primary));
        let mut claims = Map::new();
        for (from, to) in [("login", "user_name"), ("name", "full_name"), ("avatar_url", "avatar_url")] {
            if let Some(value) = user.get(from).filter(|v| !v.is_null()) {
                claims.insert(to.into(), value.clone());
            }
        }
        Ok(Profile {
            subject,
            email: chosen.map(|a| a.email.to_lowercase()),
            email_verified: chosen.is_some_and(|a| a.verified),
            claims,
        })
    }
}

/// Read the standard claims; protocol fields are not profile data.
fn profile(mut claims: Map<String, Value>) -> Result<Profile, ProviderError> {
    let subject = claims.get("sub").and_then(Value::as_str).filter(|s| !s.is_empty() && s.len() <= 255);
    let subject = subject.ok_or(ProviderError::Invalid("no subject"))?.to_owned();
    let email = claims.get("email").and_then(Value::as_str).filter(|e| !e.is_empty()).map(str::to_lowercase);
    // Some providers send the flag as a string.
    let email_verified =
        claims.get("email_verified").is_some_and(|v| v.as_bool() == Some(true) || v.as_str() == Some("true"));
    for key in ["aud", "exp", "iat", "nbf", "nonce", "at_hash", "azp", "jti", "c_hash", "auth_time"] {
        claims.remove(key);
    }
    Ok(Profile { subject, email, email_verified, claims })
}
