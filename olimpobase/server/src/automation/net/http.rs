//! A small HTTP client for `net.http_*`: it connects to the very address it
//! checked, so a name that changes between the check and the connection cannot
//! reach a forbidden one.

use std::{net::SocketAddr, sync::Arc};

use axum::{
    body::Body,
    http::{HeaderMap, HeaderName, HeaderValue, Method, Request, StatusCode, header},
};
use hyper_util::rt::TokioIo;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::{TcpStream, lookup_host},
};
use tokio_rustls::{
    TlsConnector,
    rustls::{ClientConfig, RootCertStore, crypto::aws_lc_rs, pki_types::ServerName},
};
use url::{Host, Url};

use super::address::is_blocked;

const MAX_REDIRECTS: usize = 5;
pub const MAX_RESPONSE_BYTES: usize = 5 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum HttpError {
    #[error("only http and https URLs can be requested")]
    Scheme,
    #[error("invalid URL: {0}")]
    Url(#[from] url::ParseError),
    #[error("invalid request header {0:?}")]
    Header(String),
    #[error("the address of {0} is not allowed")]
    Blocked(String),
    #[error("could not reach the server: {0}")]
    Io(#[from] std::io::Error),
    #[error("TLS setup failed: {0}")]
    Tls(#[from] tokio_rustls::rustls::Error),
    #[error("the request failed: {0}")]
    Protocol(#[from] hyper::Error),
    #[error("invalid request: {0}")]
    Request(#[from] axum::http::Error),
    #[error("more than {MAX_REDIRECTS} redirects")]
    Redirects,
    #[error("could not read the response (limit {MAX_RESPONSE_BYTES} bytes): {0}")]
    Response(axum::Error),
}

pub struct Outgoing {
    pub method: Method,
    pub url: Url,
    pub headers: HeaderMap,
    pub body: Vec<u8>,
}

pub struct Incoming {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Vec<u8>,
}

#[derive(Clone)]
pub struct Client {
    tls: TlsConnector,
}

pub fn header_map<'a>(pairs: impl Iterator<Item = (&'a str, &'a str)>) -> Result<HeaderMap, HttpError> {
    pairs
        .map(|(name, value)| {
            let header = HeaderName::try_from(name).map_err(|_| HttpError::Header(name.into()))?;
            let value = HeaderValue::try_from(value).map_err(|_| HttpError::Header(name.into()))?;
            Ok((header, value))
        })
        .collect()
}

impl Client {
    pub fn new() -> Result<Self, HttpError> {
        let roots = RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
        // The provider is named because the mail client compiles in another
        // one. `aws-lc-rs` offers post-quantum key exchange.
        let config = ClientConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
            .with_safe_default_protocol_versions()?
            .with_root_certificates(roots)
            .with_no_client_auth();
        Ok(Self { tls: TlsConnector::from(Arc::new(config)) })
    }

    /// Send the request, following redirects the way browsers do.
    pub async fn send(&self, mut outgoing: Outgoing) -> Result<Incoming, HttpError> {
        for _ in 0..=MAX_REDIRECTS {
            let response = self.send_once(&outgoing).await?;
            let location = response.headers.get(header::LOCATION).and_then(|v| v.to_str().ok());
            let (true, Some(location)) = (response.status.is_redirection(), location) else { return Ok(response) };
            let next = outgoing.url.join(location)?;
            if next.origin() != outgoing.url.origin() {
                outgoing.headers.remove(header::AUTHORIZATION);
                outgoing.headers.remove(header::COOKIE);
                outgoing.headers.remove(header::HOST);
            }
            let keeps_method = matches!(response.status.as_u16(), 307 | 308);
            if !keeps_method && outgoing.method == Method::POST {
                outgoing.method = Method::GET;
                outgoing.body.clear();
                outgoing.headers.remove(header::CONTENT_TYPE);
            }
            outgoing.url = next;
        }
        Err(HttpError::Redirects)
    }

    async fn send_once(&self, outgoing: &Outgoing) -> Result<Incoming, HttpError> {
        let url = &outgoing.url;
        let tls = match url.scheme() {
            "http" => false,
            "https" => true,
            _ => return Err(HttpError::Scheme),
        };
        let host = url.host().ok_or(HttpError::Scheme)?;
        let port = url.port_or_known_default().ok_or(HttpError::Scheme)?;
        let addresses: Vec<SocketAddr> = match &host {
            Host::Domain(name) => lookup_host((*name, port)).await?.collect(),
            Host::Ipv4(ip) => vec![(*ip, port).into()],
            Host::Ipv6(ip) => vec![(*ip, port).into()],
        };
        let allowed: Vec<SocketAddr> = addresses.into_iter().filter(|a| !is_blocked(a.ip())).collect();
        if allowed.is_empty() {
            return Err(HttpError::Blocked(host.to_string()));
        }
        let stream = TcpStream::connect(&allowed[..]).await?;
        if !tls {
            return exchange(stream, outgoing).await;
        }
        let name = match host {
            Host::Domain(name) => ServerName::try_from(name.to_owned()).map_err(|_| HttpError::Scheme)?,
            Host::Ipv4(ip) => ServerName::from(std::net::IpAddr::from(ip)),
            Host::Ipv6(ip) => ServerName::from(std::net::IpAddr::from(ip)),
        };
        exchange(self.tls.connect(name, stream).await?, outgoing).await
    }
}

async fn exchange<S>(stream: S, outgoing: &Outgoing) -> Result<Incoming, HttpError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await?;
    let driver = tokio::spawn(connection);
    let url = &outgoing.url;
    let target = url.query().map_or_else(|| url.path().to_owned(), |query| format!("{}?{query}", url.path()));
    let mut request =
        Request::builder().method(&outgoing.method).uri(target).body(Body::from(outgoing.body.clone()))?;
    let headers = request.headers_mut();
    let authority = match (url.host_str(), url.port()) {
        (Some(host), Some(port)) => format!("{host}:{port}"),
        (Some(host), None) => host.to_owned(),
        (None, _) => return Err(HttpError::Scheme),
    };
    headers.insert(header::HOST, HeaderValue::try_from(authority).map_err(|_| HttpError::Scheme)?);
    headers.insert(header::USER_AGENT, HeaderValue::from_static(concat!("olimpobase-net/", env!("CARGO_PKG_VERSION"))));
    for name in outgoing.headers.keys() {
        headers.remove(name);
    }
    for (name, value) in &outgoing.headers {
        headers.append(name.clone(), value.clone());
    }
    let response = sender.send_request(request).await;
    let result = match response {
        Ok(response) => {
            let (parts, body) = response.into_parts();
            axum::body::to_bytes(Body::new(body), MAX_RESPONSE_BYTES)
                .await
                .map(|body| Incoming { status: parts.status, headers: parts.headers, body: body.to_vec() })
                .map_err(HttpError::Response)
        }
        Err(err) => Err(err.into()),
    };
    driver.abort();
    result
}
