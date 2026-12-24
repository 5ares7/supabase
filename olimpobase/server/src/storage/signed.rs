//! Signed URLs: a capability for one object, one purpose and a limited time.
//!
//! The key is derived from the JWT secret and the format is not a JWT, so a
//! signed URL token can never act as an API token, nor the reverse.

use axum::{
    Json,
    body::Bytes,
    extract::{Path, Query, Request, State},
    http::{HeaderMap, Method},
    response::Response,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    body,
    db::{self, Actor, Mode},
    error::StorageError,
    objects::{MAX_BATCH, caller},
    serve,
    upload::{self, Destination},
    validate,
};
use crate::{AppState, crypto};

const KEY_CONTEXT: &[u8] = b"storage-url-signing";
const UPLOAD_LIFETIME_SECS: i64 = 2 * 3600;
const MAX_LIFETIME_SECS: i64 = 10 * 365 * 86_400;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Purpose {
    Download,
    Upload,
}

#[derive(Debug, Serialize, Deserialize)]
struct Claims {
    purpose: Purpose,
    bucket: String,
    name: String,
    /// Expiry, seconds since the epoch.
    exp: i64,
    #[serde(default)]
    upsert: bool,
    /// Subject of whoever requested an upload URL.
    owner: Option<String>,
}

fn mac(secret: &str, payload: &str) -> Result<Vec<u8>, StorageError> {
    let key = crypto::hmac_sha256(secret.as_bytes(), KEY_CONTEXT)?;
    Ok(crypto::hmac_sha256(&key, payload.as_bytes())?)
}

fn sign(secret: &str, claims: &Claims) -> Result<String, StorageError> {
    let json = serde_json::to_vec(claims).map_err(|_| StorageError::internal())?;
    let payload = URL_SAFE_NO_PAD.encode(json);
    let tag = URL_SAFE_NO_PAD.encode(mac(secret, &payload)?);
    Ok(format!("{payload}.{tag}"))
}

/// The claims, if the token is authentic, unexpired and bound to this request.
fn verify(
    secret: &str,
    token: &str,
    purpose: Purpose,
    bucket: &str,
    name: &str,
    now: i64,
) -> Result<Claims, StorageError> {
    let invalid = StorageError::bad_signature;
    let (payload, tag) = token.split_once('.').ok_or_else(invalid)?;
    let tag = URL_SAFE_NO_PAD.decode(tag).map_err(|_| invalid())?;
    if !crypto::constant_time_eq(&tag, &mac(secret, payload)?) {
        return Err(invalid());
    }
    let json = URL_SAFE_NO_PAD.decode(payload).map_err(|_| invalid())?;
    let claims: Claims = serde_json::from_slice(&json).map_err(|_| invalid())?;
    if claims.purpose != purpose || claims.bucket != bucket || claims.name != name || claims.exp <= now {
        return Err(invalid());
    }
    Ok(claims)
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

fn lifetime(expires_in: i64) -> Result<i64, StorageError> {
    if (1..=MAX_LIFETIME_SECS).contains(&expires_in) {
        Ok(expires_in)
    } else {
        Err(StorageError::invalid("expiresIn is out of range"))
    }
}

fn download_url(secret: &str, bucket: &str, name: &str, expires_in: i64) -> Result<String, StorageError> {
    let claims = Claims {
        purpose: Purpose::Download,
        bucket: bucket.to_owned(),
        name: name.to_owned(),
        exp: now() + expires_in,
        upsert: false,
        owner: None,
    };
    Ok(format!("/object/sign/{bucket}/{name}?token={}", sign(secret, &claims)?))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Sign {
    expires_in: i64,
    #[serde(default)]
    paths: Vec<String>,
}

/// Which of `names` the caller's select policy lets them see.
async fn readable(
    state: &AppState,
    headers: &HeaderMap,
    bucket: &str,
    names: &[String],
) -> Result<std::collections::HashSet<String>, StorageError> {
    let auth = caller(state, headers)?;
    let mut client = state.pool.get().await?;
    let tx = db::begin(state, &mut client, Actor::Caller(&auth)).await?;
    let rows = tx
        .query("select name from storage.objects where bucket_id = $1 and name = any($2)", &[&bucket, &names])
        .await?;
    tx.commit().await?;
    Ok(rows.iter().map(|r| r.get(0)).collect())
}

pub async fn create(
    State(state): State<AppState>,
    Path((bucket, name)): Path<(String, String)>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Json<Value>, StorageError> {
    let input: Sign = body(&bytes)?;
    let expires_in = lifetime(input.expires_in)?;
    if !readable(&state, &headers, &bucket, std::slice::from_ref(&name)).await?.contains(&name) {
        return Err(StorageError::not_found("Object"));
    }
    let url = download_url(&state.config.jwt_secret, &bucket, &name, expires_in)?;
    Ok(Json(json!({ "signedURL": url })))
}

pub async fn create_many(
    State(state): State<AppState>,
    Path(bucket): Path<String>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Result<Json<Vec<Value>>, StorageError> {
    let input: Sign = body(&bytes)?;
    let expires_in = lifetime(input.expires_in)?;
    if input.paths.len() > MAX_BATCH {
        return Err(StorageError::invalid("Too many paths in one request"));
    }
    let found = readable(&state, &headers, &bucket, &input.paths).await?;
    let missing = StorageError::not_found("Object");
    let mut reply = Vec::with_capacity(input.paths.len());
    for path in input.paths {
        reply.push(if found.contains(&path) {
            let url = download_url(&state.config.jwt_secret, &bucket, &path, expires_in)?;
            json!({ "signedURL": url, "path": path, "error": null })
        } else {
            json!({ "signedURL": null, "path": path, "error": missing.message() })
        });
    }
    Ok(Json(reply))
}

#[derive(Deserialize)]
pub struct TokenQuery {
    #[serde(default)]
    token: String,
    download: Option<String>,
}

pub async fn download(
    State(state): State<AppState>,
    Path((bucket, name)): Path<(String, String)>,
    Query(query): Query<TokenQuery>,
    method: Method,
    headers: HeaderMap,
) -> Result<Response, StorageError> {
    verify(&state.config.jwt_secret, &query.token, Purpose::Download, &bucket, &name, now())?;
    let (row, file) = db::open(&state, Actor::Server, &bucket, &name).await?;
    let request =
        serve::Request { method: &method, headers: &headers, download: query.download.as_deref(), public: false };
    serve::object(&row, file, request).await
}

/// Issue a URL that lets its holder upload this key; requires that the caller
/// could upload it now.
pub async fn create_upload(
    State(state): State<AppState>,
    Path((bucket, name)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Json<Value>, StorageError> {
    let auth = caller(&state, &headers)?;
    validate::object_name(&name)?;
    db::bucket(&state, &bucket).await?;
    let mode = upload::create_mode(&headers);
    let destination =
        Destination { actor: Actor::Caller(&auth), owner: auth.claim("sub"), bucket: &bucket, name: &name, mode };
    upload::probe(&state, &destination).await?;
    let claims = Claims {
        purpose: Purpose::Upload,
        exp: now() + UPLOAD_LIFETIME_SECS,
        upsert: mode == Mode::Upsert,
        owner: auth.claim("sub").map(str::to_owned),
        bucket,
        name,
    };
    let token = sign(&state.config.jwt_secret, &claims)?;
    let url = format!("/object/upload/sign/{}/{}?token={token}", claims.bucket, claims.name);
    Ok(Json(json!({ "url": url, "token": token })))
}

/// What an upload token for this key grants: who asked for it, and whether it
/// may replace an object.
pub fn upload_grant(
    secret: &str,
    token: &str,
    bucket: &str,
    name: &str,
) -> Result<(Option<String>, Mode), StorageError> {
    let claims = verify(secret, token, Purpose::Upload, bucket, name, now())?;
    let mode = if claims.upsert { Mode::Upsert } else { Mode::Create };
    Ok((claims.owner, mode))
}

pub async fn upload(
    State(state): State<AppState>,
    Path((bucket, name)): Path<(String, String)>,
    Query(query): Query<TokenQuery>,
    request: Request,
) -> Result<Json<Value>, StorageError> {
    let (owner, mode) = upload_grant(&state.config.jwt_secret, &query.token, &bucket, &name)?;
    let destination = Destination { actor: Actor::Server, owner: owner.as_deref(), bucket: &bucket, name: &name, mode };
    upload::store(&state, destination, request).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::JwtVerifier;

    const SECRET: &str = "0123456789abcdef0123456789abcdef";

    fn claims() -> Claims {
        Claims {
            purpose: Purpose::Download,
            bucket: "b".into(),
            name: "a/b.txt".into(),
            exp: 100,
            upsert: false,
            owner: None,
        }
    }

    #[test]
    fn binds_purpose_object_and_expiry() {
        let token = sign(SECRET, &claims()).unwrap();
        let check = |t: &str, p, b: &str, n: &str, now| verify(SECRET, t, p, b, n, now).is_ok();
        assert!(check(&token, Purpose::Download, "b", "a/b.txt", 99));
        assert!(!check(&token, Purpose::Upload, "b", "a/b.txt", 99));
        assert!(!check(&token, Purpose::Download, "c", "a/b.txt", 99));
        assert!(!check(&token, Purpose::Download, "b", "a/c.txt", 99));
        assert!(!check(&token, Purpose::Download, "b", "a/b.txt", 100));
        let (payload, _) = token.split_once('.').unwrap();
        let other = sign("ffffffffffffffffffffffffffffffff", &claims()).unwrap();
        let (_, tag) = other.split_once('.').unwrap();
        assert!(!check(&format!("{payload}.{tag}"), Purpose::Download, "b", "a/b.txt", 99));
        assert!(!check("garbage", Purpose::Download, "b", "a/b.txt", 99));
    }

    #[test]
    fn signed_tokens_and_api_tokens_are_not_interchangeable() {
        let verifier = JwtVerifier::new(SECRET, None).unwrap();
        assert!(verifier.verify(&sign(SECRET, &claims()).unwrap()).is_err());
        let jwt = crate::auth::mint_token(SECRET, "service_role", None, 60).unwrap();
        assert!(verify(SECRET, &jwt, Purpose::Download, "b", "a/b.txt", 99).is_err());
    }
}
