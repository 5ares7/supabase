//! Delivery of text messages through the operator's webhook.
//!
//! The request follows Standard Webhooks, with the payload of the upstream
//! `send_sms` hook, so existing hook implementations work unchanged.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::{Engine, engine::general_purpose::STANDARD};
use reqwest::{Client, header, redirect::Policy};
use serde_json::{Value, json};
use uuid::Uuid;

use super::error::AuthError;
use crate::{config::SmsHook, crypto};

const TIMEOUT: Duration = Duration::from_secs(5);

pub struct Sms {
    client: Client,
    url: String,
    key: Vec<u8>,
}

fn signing_key(secret: &str) -> Option<Vec<u8>> {
    let secret = secret.strip_prefix("v1,").unwrap_or(secret);
    let key = STANDARD.decode(secret.strip_prefix("whsec_").unwrap_or(secret)).ok()?;
    (!key.is_empty()).then_some(key)
}

impl Sms {
    /// `None`, with the reason logged, when phone sign in cannot work.
    pub fn new(hook: &SmsHook) -> Option<Self> {
        let Some(key) = signing_key(&hook.secret) else {
            tracing::error!("OB_SMS_HOOK_SECRET is not a base64 webhook secret; phone sign in is disabled");
            return None;
        };
        match Client::builder().redirect(Policy::none()).timeout(TIMEOUT).build() {
            Ok(client) => Some(Self { client, url: hook.url.clone(), key }),
            Err(err) => {
                tracing::error!(%err, "cannot build the SMS client; phone sign in is disabled");
                None
            }
        }
    }

    /// `user` is the user object with `phone` set to the destination.
    pub async fn send(&self, user: &Value, otp: &str) -> Result<(), AuthError> {
        let id = format!("msg_{}", Uuid::new_v4().simple());
        let timestamp =
            SystemTime::now().duration_since(UNIX_EPOCH).map_err(|_| AuthError::internal())?.as_secs().to_string();
        let body = json!({ "user": user, "sms": { "otp": otp } }).to_string();
        let signed = format!("{id}.{timestamp}.{body}");
        let mac = crypto::hmac_sha256(&self.key, signed.as_bytes()).map_err(|_| AuthError::internal())?;
        let response = self
            .client
            .post(&self.url)
            .header(header::CONTENT_TYPE, "application/json")
            .header("webhook-id", id)
            .header("webhook-timestamp", timestamp)
            .header("webhook-signature", format!("v1,{}", STANDARD.encode(mac)))
            .body(body)
            .send()
            .await;
        match response {
            Ok(r) if r.status().is_success() => Ok(()),
            Ok(r) => {
                tracing::warn!(status = %r.status(), "the SMS hook refused the message");
                Err(AuthError::sms_send_failed())
            }
            Err(err) => {
                tracing::warn!(err = %err.without_url(), "the SMS hook could not be reached");
                Err(AuthError::sms_send_failed())
            }
        }
    }
}
