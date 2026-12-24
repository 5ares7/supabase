//! Outbound calls to identity providers.
//!
//! Only endpoints an operator configured, or that a configured issuer
//! advertises, are ever contacted: HTTPS only, no redirects, bounded in time
//! and size, so a provider cannot steer the server elsewhere.

use std::{path::Path, time::Duration};

use reqwest::{Certificate, Client, Response, header, redirect::Policy};
use serde::de::DeserializeOwned;

const TIMEOUT: Duration = Duration::from_secs(10);
const MAX_RESPONSE_BYTES: usize = 512 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum HttpError {
    #[error("cannot read the authority file: {0}")]
    Authority(#[from] std::io::Error),
    #[error("request failed: {0}")]
    Request(#[from] reqwest::Error),
    #[error("provider answered {0}")]
    Status(reqwest::StatusCode),
    #[error("provider response is too large")]
    TooLarge,
    #[error("provider response is not the expected JSON: {0}")]
    Json(#[from] serde_json::Error),
}

pub struct Http(Client);

impl Http {
    pub fn new(ca_file: Option<&Path>) -> Result<Self, HttpError> {
        let mut builder =
            Client::builder().https_only(true).redirect(Policy::none()).timeout(TIMEOUT).user_agent("olimpobase");
        if let Some(path) = ca_file {
            builder = builder.tls_certs_merge(Certificate::from_pem_bundle(&std::fs::read(path)?)?);
        }
        Ok(Self(builder.build()?))
    }

    async fn read<T: DeserializeOwned>(mut response: Response) -> Result<T, HttpError> {
        if !response.status().is_success() {
            return Err(HttpError::Status(response.status()));
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            if body.len() + chunk.len() > MAX_RESPONSE_BYTES {
                return Err(HttpError::TooLarge);
            }
            body.extend_from_slice(&chunk);
        }
        Ok(serde_json::from_slice(&body)?)
    }

    pub async fn get<T: DeserializeOwned>(&self, url: &str, bearer: Option<&str>) -> Result<T, HttpError> {
        let mut request = self.0.get(url).header(header::ACCEPT, "application/json");
        if let Some(token) = bearer {
            request = request.bearer_auth(token);
        }
        Self::read(request.send().await?).await
    }

    pub async fn post_form<T: DeserializeOwned>(&self, url: &str, form: &[(&str, &str)]) -> Result<T, HttpError> {
        let body = form_urlencoded::Serializer::new(String::new()).extend_pairs(form).finish();
        let request = self
            .0
            .post(url)
            .header(header::ACCEPT, "application/json")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(body);
        Self::read(request.send().await?).await
    }
}
