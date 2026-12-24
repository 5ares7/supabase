//! Administration panel: login, session and in-process service access.

mod common;

use axum::{
    Router,
    body::Body,
    http::{Request, Response, StatusCode},
};
use http_body_util::BodyExt;
use olimpobase::{
    AppState,
    config::{Config, PanelConfig},
};
use serde_json::{Value, json};
use tower::ServiceExt;

const DB: &str = "ob_test_panel";
const PASSWORD: &str = "a-long-enough-password";

fn config() -> Config {
    Config {
        admin_database_url: Some(common::admin_url_for(DB)),
        sql_api_enabled: true,
        panel: Some(PanelConfig { username: "admin".into(), password: PASSWORD.into() }),
        ..common::config(DB)
    }
}

async fn send(app: &Router, method: &str, uri: &str, headers: &[(&str, &str)], body: Value) -> Response<Body> {
    let mut req = Request::builder().method(method).uri(uri).header("content-type", "application/json");
    for (name, value) in headers {
        req = req.header(*name, *value);
    }
    let body = if body.is_null() { Body::empty() } else { Body::from(body.to_string()) };
    app.clone().oneshot(req.body(body).unwrap()).await.unwrap()
}

async fn json_of(res: Response<Body>) -> Value {
    serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap()
}

async fn login(app: &Router) -> String {
    let res = send(app, "POST", "/panel/api/login", &[], json!({"username": "admin", "password": PASSWORD})).await;
    assert_eq!(res.status(), StatusCode::OK);
    let cookie = res.headers()["set-cookie"].to_str().unwrap();
    assert!(cookie.contains("HttpOnly") && cookie.contains("SameSite=Strict"), "{cookie}");
    cookie.split(';').next().unwrap().to_owned()
}

#[tokio::test]
async fn session_gives_administrative_access_without_exposing_the_key() {
    let state: AppState = common::state(DB, "", config()).await;
    state.logs.spawn();
    let app = olimpobase::router(state);
    let query = json!({"query": "select current_setting('is_superuser') as su"});
    let uri = "/panel/api/service/pg/query";

    let anonymous = send(&app, "POST", uri, &[], query.clone()).await;
    assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED);
    assert!(anonymous.headers().contains_key("x-panel-session-ended"));
    let wrong = json!({"username": "admin", "password": "wrong"});
    assert_eq!(send(&app, "POST", "/panel/api/login", &[], wrong).await.status(), StatusCode::UNAUTHORIZED);

    let cookie = login(&app).await;
    let session = [("cookie", cookie.as_str())];
    let res = send(&app, "POST", uri, &session, query.clone()).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(json_of(res).await, json!([{"su": "on"}]));

    // The cookie alone is not enough from another origin.
    for foreign in
        [("sec-fetch-site", "cross-site"), ("sec-fetch-site", "same-site"), ("origin", "https://evil.example")]
    {
        let headers = [session[0], foreign];
        assert_eq!(send(&app, "POST", uri, &headers, query.clone()).await.status(), StatusCode::FORBIDDEN);
    }
    // Forged and expired sessions.
    for forged in ["olimpo_session=99999999999.00", "olimpo_session=1.aa", "olimpo_session=x"] {
        assert_eq!(send(&app, "GET", "/panel/api/keys", &[("cookie", forged)], Value::Null).await.status(), 401);
    }
    let settings = json_of(send(&app, "GET", "/panel/api/settings", &session, Value::Null).await).await.to_string();
    assert!(!settings.contains(PASSWORD) && !settings.contains(common::SECRET));

    // The service path only reaches the services, never the panel again.
    // Every service accepts the panel, whichever way it reads the key.
    for path in ["rest/v1/", "auth/v1/admin/users", "storage/v1/bucket"] {
        let res = send(&app, "GET", &format!("/panel/api/service/{path}"), &session, Value::Null).await;
        assert_eq!(res.status(), StatusCode::OK, "{path}");
    }
    let nested = send(&app, "GET", "/panel/api/service/panel/api/keys", &session, Value::Null).await;
    assert_eq!(nested.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn requests_are_logged_without_their_query_string() {
    let state: AppState = common::state(DB, "", config()).await;
    state.logs.spawn();
    let app = olimpobase::router(state);
    assert_eq!(send(&app, "GET", "/rest/v1/nothing?apikey=secret-value", &[], Value::Null).await.status(), 401);
    let cookie = login(&app).await;
    let query =
        json!({"query": "select service, method, path, status from olimpo.request_logs where path like '/rest%'"});
    for attempt in 0.. {
        let res = send(&app, "POST", "/panel/api/service/pg/query", &[("cookie", &cookie)], query.clone()).await;
        let rows = json_of(res).await;
        if rows.as_array().is_some_and(|r| !r.is_empty()) {
            assert_eq!(rows, json!([{"service": "rest", "method": "GET", "path": "/rest/v1/nothing", "status": 401}]));
            break;
        }
        assert!(attempt < 50, "no log entry was written: {rows}");
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}
