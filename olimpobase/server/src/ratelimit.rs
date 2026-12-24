//! Per client IP rate limiting (token bucket, via `governor`).

use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    num::NonZeroU32,
    sync::Arc,
    time::Duration,
};

use axum::{
    extract::{ConnectInfo, Request, State},
    middleware::Next,
    response::{IntoResponse, Response},
};
use governor::{DefaultKeyedRateLimiter, Quota, RateLimiter};

use crate::error::ApiError;

#[derive(Clone)]
pub struct IpRateLimiter {
    limiter: Arc<DefaultKeyedRateLimiter<IpAddr>>,
    trust_proxy_headers: bool,
}

impl IpRateLimiter {
    pub fn new(per_second: u32, burst: u32, trust_proxy_headers: bool) -> Self {
        let per_second = NonZeroU32::new(per_second).unwrap_or(NonZeroU32::MIN);
        let burst = NonZeroU32::new(burst).unwrap_or(NonZeroU32::MIN);
        let limiter = Arc::new(RateLimiter::keyed(Quota::per_second(per_second).allow_burst(burst)));
        Self { limiter, trust_proxy_headers }
    }

    /// A limiter for expensive or guessable operations, counted per minute.
    /// Zero is treated as one, so a mistaken setting never disables the limit.
    pub fn per_minute(per_minute: u32, trust_proxy_headers: bool) -> Self {
        let per_minute = NonZeroU32::new(per_minute).unwrap_or(NonZeroU32::MIN);
        let limiter = Arc::new(RateLimiter::keyed(Quota::per_minute(per_minute)));
        Self { limiter, trust_proxy_headers }
    }

    /// Count this request against its client's bucket.
    pub fn allows(&self, req: &Request) -> bool {
        self.limiter.check_key(&self.client_ip(req)).is_ok()
    }

    /// Periodically drop idle buckets so memory stays bounded.
    pub fn spawn_cleanup(&self) {
        let limiter = Arc::clone(&self.limiter);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(60));
            loop {
                tick.tick().await;
                limiter.retain_recent();
                limiter.shrink_to_fit();
            }
        });
    }

    fn client_ip(&self, req: &Request) -> IpAddr {
        client_ip(req, self.trust_proxy_headers)
    }
}

/// Address of the caller, honoring the trusted proxy when there is one.
pub fn client_ip(req: &Request, trust_proxy_headers: bool) -> IpAddr {
    if trust_proxy_headers
        && let Some(ip) = req
            .headers()
            .get("x-forwarded-for")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.rsplit(',').next())
            .and_then(|v| v.trim().parse().ok())
    {
        return ip;
    }
    req.extensions().get::<ConnectInfo<SocketAddr>>().map_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED), |c| c.0.ip())
}

/// Take one request from the client's quota.
pub fn check(limiter: &IpRateLimiter, req: &Request) -> Result<(), ApiError> {
    limiter.limiter.check_key(&limiter.client_ip(req)).map_err(|_| ApiError::RateLimited)
}

pub async fn middleware(State(limiter): State<IpRateLimiter>, req: Request, next: Next) -> Response {
    if let Err(err) = check(&limiter, &req) {
        let mut res = err.into_response();
        res.headers_mut().insert("retry-after", axum::http::HeaderValue::from_static("1"));
        return res;
    }
    next.run(req).await
}
