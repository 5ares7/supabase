//! JWT authentication and mapping of tokens to Postgres roles.
//!
//! Every request must carry a JWT, either as `Authorization: Bearer <jwt>` or
//! in the `apikey` header. The `role` claim selects the Postgres role the
//! request runs as; only roles in [`ALLOWED_ROLES`] are accepted, so a token
//! can never escalate to an arbitrary database role.

use std::time::{SystemTime, UNIX_EPOCH};

use axum::http::{HeaderMap, header::AUTHORIZATION};
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, Validation};
use serde_json::{Map, Value};

use crate::error::ApiError;

pub const ROLE_ANON: &str = "anon";
pub const ROLE_AUTHENTICATED: &str = "authenticated";
pub const ROLE_SERVICE: &str = "service_role";
pub const ALLOWED_ROLES: [&str; 3] = [ROLE_ANON, ROLE_AUTHENTICATED, ROLE_SERVICE];

/// Identity of the caller for one request.
#[derive(Clone, Debug)]
pub struct AuthContext {
    /// One of [`ALLOWED_ROLES`]; safe to pass to `set_config('role', ...)`.
    pub role: &'static str,
    /// Verified claims, serialized as JSON for `request.jwt.claims`.
    pub claims_json: String,
    /// The same claims, parsed.
    pub claims: Map<String, Value>,
}

impl AuthContext {
    pub fn claim(&self, name: &str) -> Option<&str> {
        self.claims.get(name).and_then(Value::as_str)
    }

    pub fn is_service(&self) -> bool {
        self.role == ROLE_SERVICE
    }
}

pub struct JwtVerifier {
    key: DecodingKey,
    validation: Validation,
}

impl JwtVerifier {
    pub fn new(secret: &str, audience: Option<&str>) -> Result<Self, jsonwebtoken::errors::Error> {
        let mut validation = Validation::new(Algorithm::HS256);
        validation.set_required_spec_claims(&["exp"]);
        validation.leeway = 30;
        match audience {
            Some(aud) => validation.set_audience(&[aud]),
            None => validation.validate_aud = false,
        }
        Ok(Self { key: DecodingKey::from_secret(secret.as_bytes())?, validation })
    }

    pub fn authenticate(&self, headers: &HeaderMap) -> Result<AuthContext, ApiError> {
        let token = bearer_token(headers)?.ok_or(ApiError::Unauthorized("missing API key or bearer token"))?;
        self.verify(token)
    }

    /// Verify a raw token, e.g. one received over a WebSocket.
    pub fn verify(&self, token: &str) -> Result<AuthContext, ApiError> {
        let data = jsonwebtoken::decode::<Map<String, Value>>(token, &self.key, &self.validation).map_err(|err| {
            tracing::debug!(error = %err, "rejected JWT");
            ApiError::Unauthorized("invalid or expired token")
        })?;
        let claimed = data.claims.get("role").and_then(Value::as_str).unwrap_or_default();
        let role = ALLOWED_ROLES
            .iter()
            .copied()
            .find(|r| *r == claimed)
            .ok_or(ApiError::Unauthorized("token role is not allowed"))?;
        let claims_json = serde_json::to_string(&data.claims).map_err(|_| ApiError::Internal)?;
        Ok(AuthContext { role, claims_json, claims: data.claims })
    }
}

fn bearer_token(headers: &HeaderMap) -> Result<Option<&str>, ApiError> {
    if let Some(value) = headers.get(AUTHORIZATION) {
        let value = value.to_str().map_err(|_| ApiError::Unauthorized("malformed authorization header"))?;
        let token = value
            .strip_prefix("Bearer ")
            .or_else(|| value.strip_prefix("bearer "))
            .ok_or(ApiError::Unauthorized("authorization header must use the Bearer scheme"))?;
        return Ok(Some(token.trim()));
    }
    match headers.get("apikey") {
        Some(value) => Ok(Some(value.to_str().map_err(|_| ApiError::Unauthorized("malformed apikey header"))?)),
        None => Ok(None),
    }
}

/// Mint an HS256 token. Used by the `token` CLI command and by tests.
pub fn mint_token(secret: &str, role: &str, sub: Option<&str>, ttl_secs: u64) -> Result<String, String> {
    if !ALLOWED_ROLES.contains(&role) {
        return Err(format!("role must be one of {ALLOWED_ROLES:?}"));
    }
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_err(|e| e.to_string())?.as_secs();
    let mut claims = Map::new();
    claims.insert("role".into(), role.into());
    claims.insert("iat".into(), now.into());
    claims.insert("exp".into(), (now + ttl_secs).into());
    claims.insert("iss".into(), "olimpobase".into());
    if let Some(sub) = sub {
        claims.insert("sub".into(), sub.into());
    }
    sign_claims(secret, &claims)
}

/// Sign an arbitrary claim set with HS256.
pub fn sign_claims(secret: &str, claims: &Map<String, Value>) -> Result<String, String> {
    jsonwebtoken::encode(
        &Header::new(Algorithm::HS256),
        claims,
        &EncodingKey::from_secret(secret.as_bytes()).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "0123456789abcdef0123456789abcdef";

    fn headers(name: &'static str, value: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(name, value.parse().unwrap());
        h
    }

    #[test]
    fn accepts_valid_tokens() {
        let v = JwtVerifier::new(SECRET, None).unwrap();
        let token = mint_token(SECRET, ROLE_AUTHENTICATED, Some("u1"), 60).unwrap();
        let ctx = v.authenticate(&headers("authorization", &format!("Bearer {token}"))).unwrap();
        assert_eq!(ctx.role, ROLE_AUTHENTICATED);
        assert!(ctx.claims_json.contains("\"sub\":\"u1\""));
        let ctx = v.authenticate(&headers("apikey", &token)).unwrap();
        assert_eq!(ctx.role, ROLE_AUTHENTICATED);
    }

    #[test]
    fn rejects_missing_wrong_secret_and_expired() {
        let v = JwtVerifier::new(SECRET, None).unwrap();
        assert!(v.authenticate(&HeaderMap::new()).is_err());
        let other = mint_token("ffffffffffffffffffffffffffffffff", ROLE_ANON, None, 60).unwrap();
        assert!(v.authenticate(&headers("apikey", &other)).is_err());
        let expired = {
            let mut c = Map::new();
            c.insert("role".into(), "anon".into());
            c.insert("exp".into(), 1_000.into());
            jsonwebtoken::encode(&Header::default(), &c, &EncodingKey::from_secret(SECRET.as_bytes()).unwrap()).unwrap()
        };
        assert!(v.authenticate(&headers("apikey", &expired)).is_err());
    }

    #[test]
    fn rejects_unknown_roles() {
        let v = JwtVerifier::new(SECRET, None).unwrap();
        let mut c = Map::new();
        c.insert("role".into(), "postgres".into());
        c.insert("exp".into(), (u32::MAX as u64).into());
        let t = jsonwebtoken::encode(&Header::default(), &c, &EncodingKey::from_secret(SECRET.as_bytes()).unwrap())
            .unwrap();
        assert!(v.authenticate(&headers("apikey", &t)).is_err());
        assert!(mint_token(SECRET, "postgres", None, 60).is_err());
    }

    #[test]
    fn rejects_alg_none_and_basic_scheme() {
        let v = JwtVerifier::new(SECRET, None).unwrap();
        // header {"alg":"none","typ":"JWT"} / payload {"role":"service_role","exp":9999999999}
        let forged = "eyJhbGciOiJub25lIiwidHlwIjoiSldUIn0.eyJyb2xlIjoic2VydmljZV9yb2xlIiwiZXhwIjo5OTk5OTk5OTk5fQ.";
        assert!(v.authenticate(&headers("apikey", forged)).is_err());
        assert!(v.authenticate(&headers("authorization", "Basic abc")).is_err());
    }
}
