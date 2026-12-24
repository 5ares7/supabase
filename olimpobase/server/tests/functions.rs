//! Functions, with a real Deno. `OB_TEST_DENO` must point at the executable.

mod common;

use std::{net::SocketAddr, time::Duration};

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use http_body_util::BodyExt;
use olimpobase::{
    AppState,
    auth::mint_token,
    config::{Config, PanelConfig},
    functions::FunctionsConfig,
};
use serde_json::{Value, json};
use tower::ServiceExt;

const DB: &str = "ob_test_functions";
const PASSWORD: &str = "a-long-enough-password";

struct App {
    router: Router,
    cookie: String,
    _root: tempfile::TempDir,
}

impl App {
    async fn new() -> Self {
        let deno = std::env::var_os("OB_TEST_DENO").expect("OB_TEST_DENO must point at a Deno executable");
        let root = tempfile::tempdir().unwrap();
        let base = common::config(DB);
        let functions = FunctionsConfig {
            deno: Some(deno.into()),
            root: root.path().to_owned(),
            request_timeout: Duration::from_secs(5),
            idle_timeout: Duration::from_secs(1),
            ..base.functions.clone()
        };
        let config = Config {
            admin_database_url: Some(common::admin_url_for(DB)),
            sql_api_enabled: true,
            panel: Some(PanelConfig { username: "admin".into(), password: PASSWORD.into() }),
            functions,
            ..base
        };
        let state: AppState = common::state(DB, "", config).await;
        olimpobase::functions::spawn(&state);
        let router = olimpobase::router(state);
        let login = Request::post("/panel/api/login")
            .body(Body::from(json!({"username": "admin", "password": PASSWORD}).to_string()))
            .unwrap();
        let res = router.clone().oneshot(login).await.unwrap();
        let cookie = res.headers()["set-cookie"].to_str().unwrap().split(';').next().unwrap().to_owned();
        Self { router, cookie, _root: root }
    }

    async fn panel(&self, method: &str, path: &str, body: Value) -> (StatusCode, Value) {
        let req = Request::builder()
            .method(method)
            .uri(format!("/panel/api/{path}"))
            .header("cookie", &self.cookie)
            .header("content-type", "application/json")
            .body(if body.is_null() { Body::empty() } else { Body::from(body.to_string()) })
            .unwrap();
        self.send(req).await
    }

    async fn publish(&self, slug: &str, verify_jwt: bool, source: &str) {
        let body = json!({"source": source, "verify_jwt": verify_jwt});
        let (status, body) = self.panel("PUT", &format!("functions/{slug}"), body).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    async fn send(&self, req: Request<Body>) -> (StatusCode, Value) {
        let res = self.router.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        let text = String::from_utf8(bytes.to_vec()).unwrap();
        (status, serde_json::from_str(&text).unwrap_or(Value::String(text)))
    }

    async fn call(&self, path: &str) -> (StatusCode, Value) {
        self.send(Request::get(format!("/functions/v1/{path}")).body(Body::empty()).unwrap()).await
    }

    async fn logs(&self, slug: &str) -> String {
        self.panel("GET", &format!("functions/{slug}/logs"), Value::Null).await.1.to_string()
    }

    /// Output is stored in the background.
    async fn wait_for_log(&self, slug: &str, text: &str) {
        for _ in 0..50 {
            if self.logs(slug).await.contains(text) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("{text:?} never reached the log: {}", self.logs(slug).await);
    }

    async fn running(&self, slug: &str) -> bool {
        let (_, body) = self.panel("GET", "functions", Value::Null).await;
        body["functions"].as_array().unwrap().iter().any(|f| f["slug"] == slug && f["running"] == true)
    }
}

#[tokio::test]
async fn serves_requests_and_republishes() {
    let app = App::new().await;
    let source = r#"Deno.serve(async (req) => {
        console.log("called", req.method);
        const { pathname, search } = new URL(req.url);
        return Response.json({ pathname, search, body: await req.text(), extra: req.headers.get("x-extra") }, { status: 201 });
    })"#;
    app.publish("echo", false, source).await;
    let req = Request::post("/functions/v1/echo/a/b?c=d").header("x-extra", "1").body(Body::from("hola")).unwrap();
    let (status, body) = app.send(req).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body, json!({"pathname": "/echo/a/b", "search": "?c=d", "body": "hola", "extra": "1"}));
    app.wait_for_log("echo", "called POST").await;

    app.publish("echo", false, "Deno.serve(() => new Response('v2'))").await;
    assert_eq!(app.call("echo").await, (StatusCode::OK, json!("v2")));

    let again = json!({"source": "", "verify_jwt": true, "create": true});
    assert_eq!(app.panel("PUT", "functions/echo", again).await.0, StatusCode::CONFLICT);
    let bad = json!({"source": "", "verify_jwt": true});
    assert_eq!(app.panel("PUT", "functions/..%2Fetc", bad).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(app.panel("DELETE", "functions/echo", Value::Null).await.0, StatusCode::NO_CONTENT);
    assert_eq!(app.call("echo").await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn checks_the_key_unless_told_otherwise() {
    let app = App::new().await;
    app.publish("private", true, "Deno.serve(() => new Response('in'))").await;
    assert_eq!(app.call("private").await.0, StatusCode::UNAUTHORIZED);
    let token = mint_token(common::SECRET, "anon", None, 60).unwrap();
    let req = Request::get("/functions/v1/private").header("apikey", token).body(Body::empty()).unwrap();
    assert_eq!(app.send(req).await, (StatusCode::OK, json!("in")));
}

#[tokio::test]
async fn the_process_is_confined() {
    let app = App::new().await;
    let source = r#"Deno.serve(async () => {
        const attempt = async (f) => { try { await f(); return "allowed" } catch (e) { return e.name } };
        return Response.json({
            read: await attempt(() => Deno.readTextFile("/etc/passwd")),
            write: await attempt(() => Deno.writeTextFile("/tmp/ob-escape", "x")),
            run: await attempt(() => new Deno.Command("/usr/bin/id").output()),
            leaked: Object.keys(Deno.env.toObject()).filter((k) => k.startsWith("OB_") || k.startsWith("CARGO")),
        });
    })"#;
    app.publish("confined", false, source).await;
    let (status, body) = app.call("confined").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!({"read": "NotCapable", "write": "NotCapable", "run": "NotCapable", "leaked": []}));
}

#[tokio::test]
async fn secrets_reach_the_function_and_nobody_else() {
    let app = App::new().await;
    app.publish("secret", false, "Deno.serve(() => new Response(Deno.env.get('MI_CLAVE') ?? 'none'))").await;
    assert_eq!(app.call("secret").await.1, json!("none"));
    let value = json!({"value": "valor-secreto"});
    assert_eq!(app.panel("PUT", "function-secrets/MI_CLAVE", value.clone()).await.0, StatusCode::NO_CONTENT);
    // The running process is replaced so it sees the new value.
    assert_eq!(app.call("secret").await.1, json!("valor-secreto"));
    let (_, list) = app.panel("GET", "function-secrets", Value::Null).await;
    assert!(list.to_string().contains("MI_CLAVE") && !list.to_string().contains("valor-secreto"));
    for name in ["SUPABASE_URL", "LD_PRELOAD", "minusculas"] {
        let (status, _) = app.panel("PUT", &format!("function-secrets/{name}"), value.clone()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{name}");
    }
}

#[tokio::test]
async fn failures_are_reported() {
    let app = App::new().await;
    app.publish("broken", false, "this is not code").await;
    let (status, body) = app.call("broken").await;
    assert_eq!((status, &body["code"]), (StatusCode::SERVICE_UNAVAILABLE, &json!("BOOT_ERROR")));
    app.wait_for_log("broken", "error").await;
    // A new version is tried at once.
    app.publish("broken", false, "Deno.serve(() => new Response('fixed'))").await;
    assert_eq!(app.call("broken").await.0, StatusCode::OK);

    app.publish("stuck", false, "Deno.serve(() => { while (true) {} })").await;
    assert_eq!(app.call("stuck").await.0, StatusCode::GATEWAY_TIMEOUT);

    app.publish("exits", false, "Deno.serve(() => Deno.exit(1))").await;
    assert_eq!(app.call("exits").await.0, StatusCode::BAD_GATEWAY);
    assert_eq!(app.call("exits").await.0, StatusCode::BAD_GATEWAY, "a dead process is replaced");
}

#[tokio::test]
async fn concurrent_requests_share_a_process_and_idle_ones_stop() {
    let app = App::new().await;
    let source = "const id = crypto.randomUUID(); Deno.serve(async () => { \
                  await new Promise((r) => setTimeout(r, 1500)); return new Response(id) })";
    app.publish("shared", false, source).await;
    // Longer than the idle limit: a request in progress keeps the process.
    let (a, b, c) = tokio::join!(app.call("shared"), app.call("shared"), app.call("shared"));
    assert_eq!(a.0, StatusCode::OK, "{a:?}");
    assert!(a == b && b == c);
    for _ in 0..50 {
        if !app.running("shared").await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("the idle process was not stopped");
}

#[tokio::test]
async fn functions_can_use_the_platform() {
    let deno_config = App::new().await;
    // A real listener, since the function calls back over the network.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();
    let router = deno_config.router.clone();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let source = format!(
        "Deno.serve(async () => {{ const key = Deno.env.get('SUPABASE_SERVICE_ROLE_KEY'); \
         const res = await fetch('http://{addr}/pg/query', {{ method: 'POST', body: JSON.stringify({{ query: 'select 7 as n' }}), \
         headers: {{ apikey: key, 'content-type': 'application/json' }} }}); return Response.json(await res.json()) }})"
    );
    deno_config.publish("platform", false, &source).await;
    assert_eq!(deno_config.call("platform").await, (StatusCode::OK, json!([{"n": 7}])));
}

#[tokio::test]
async fn pages_from_functions_cannot_act_as_the_panel() {
    let app = App::new().await;
    let html = "Deno.serve(() => new Response('<b>', { headers: { 'content-type': 'text/html' } }))";
    app.publish("page", false, html).await;
    let req = Request::get("/functions/v1/page").body(Body::empty()).unwrap();
    let res = app.router.clone().oneshot(req).await.unwrap();
    let policy = res.headers()["content-security-policy"].to_str().unwrap();
    assert!(policy.starts_with("sandbox") && !policy.contains("allow-same-origin"), "{policy}");
    assert_eq!(res.headers()["x-content-type-options"], "nosniff");
}
