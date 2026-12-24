//! What the request log may contain. A binary of its own because it installs
//! the process wide subscriber. Requires `OB_TEST_ADMIN_URL`; owns
//! `ob_test_requestlog`.

mod common;
mod support;

use std::sync::{Arc, Mutex};

use axum::{body::Body, http::Request};

const DB: &str = "ob_test_requestlog";

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Email links and signed URLs carry their secret in the query string.
#[tokio::test]
async fn request_logs_never_contain_query_tokens() {
    let app = common::router(DB, "", common::config(DB)).await;
    let log = Captured::default();
    let writer = log.clone();
    tracing_subscriber::fmt().with_max_level(tracing::Level::DEBUG).with_writer(move || writer.clone()).init();

    for uri in
        ["/auth/v1/verify?type=signup&token=very-secret-token", "/storage/v1/object/sign/b/o?token=very-secret-token"]
    {
        support::send(&app, Request::builder().uri(uri).body(Body::empty()).unwrap()).await;
    }

    let log = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    assert!(log.contains("/auth/v1/verify") && log.contains("/object/sign/b/o"), "requests must be traced: {log}");
    assert!(!log.contains("very-secret-token"), "{log}");
}
