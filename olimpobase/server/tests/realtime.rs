//! The realtime service over real WebSockets against a bound server.

mod common;

use std::{net::SocketAddr, time::Duration};

use futures_util::{SinkExt, StreamExt};
use olimpobase::{AppState, auth, auth::mint_token, realtime::Limits};
use serde_json::{Map, Value, json};
use tokio::{net::TcpStream, time::timeout};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};

const DB: &str = "ob_test_realtime";
const WAIT: Duration = Duration::from_secs(10);
const USER_A: &str = "00000000-0000-4000-8000-00000000000a";
const USER_B: &str = "00000000-0000-4000-8000-00000000000b";

fn token(role: &str, sub: Option<&str>) -> String {
    mint_token(common::SECRET, role, sub, 3600).unwrap()
}

fn anon() -> String {
    token("anon", None)
}

fn user(sub: &str) -> String {
    token("authenticated", Some(sub))
}

/// A token that expires `seconds` from now.
fn short_lived(sub: &str, seconds: i64) -> String {
    let mut claims = Map::new();
    claims.insert("role".into(), "authenticated".into());
    claims.insert("sub".into(), sub.into());
    claims.insert("exp".into(), (chrono::Utc::now().timestamp() + seconds).into());
    auth::sign_claims(common::SECRET, &claims).unwrap()
}

struct Server {
    addr: SocketAddr,
    state: AppState,
}

impl Server {
    async fn start() -> Self {
        Self::start_with(|_| {}).await
    }

    async fn start_with(adjust: impl FnOnce(&mut olimpobase::config::Config)) -> Self {
        let mut config = common::config(DB);
        config.realtime.poll_interval = Duration::from_millis(50);
        adjust(&mut config);
        let state = common::state(DB, include_str!("realtime_fixtures.sql"), config).await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        olimpobase::realtime::spawn(&state);
        let app = olimpobase::router(state.clone()).into_make_service_with_connect_info::<SocketAddr>();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { addr, state }
    }

    fn url(&self, query: &str) -> String {
        format!("ws://{}/realtime/v1/websocket?{query}", self.addr)
    }

    async fn connect(&self, token: &str) -> Client {
        let (socket, _) = connect_async(self.url(&format!("apikey={token}&vsn=2.0.0"))).await.unwrap();
        Client { socket, next_ref: 0 }
    }

    /// `POST /realtime/v1/api/broadcast`, returning the status code.
    async fn broadcast(&self, token: &str, messages: Value) -> u16 {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let body = json!({ "messages": messages }).to_string();
        let mut stream = TcpStream::connect(self.addr).await.unwrap();
        let request = format!(
            "POST /realtime/v1/api/broadcast HTTP/1.1\r\nhost: t\r\napikey: {token}\r\n\
             content-type: application/json\r\nconnection: close\r\ncontent-length: {}\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut response = Vec::new();
        stream.read_to_end(&mut response).await.unwrap();
        String::from_utf8_lossy(&response).split_whitespace().nth(1).unwrap().parse().unwrap()
    }
}

/// A decoded server frame.
#[derive(Debug)]
struct Frame {
    join_ref: Value,
    reference: Value,
    topic: String,
    event: String,
    payload: Value,
}

struct Client {
    socket: WebSocketStream<MaybeTlsStream<TcpStream>>,
    next_ref: u32,
}

impl Client {
    async fn send_raw(&mut self, message: Message) {
        self.socket.send(message).await.unwrap();
    }

    /// Send with `join_ref` equal to the reference of the topic's join.
    async fn push(&mut self, join_ref: &str, topic: &str, event: &str, payload: Value) -> String {
        self.next_ref += 1;
        let reference = format!("m{}", self.next_ref);
        let frame = json!([join_ref, reference, topic, event, payload]).to_string();
        self.send_raw(Message::text(frame)).await;
        reference
    }

    /// The next data message, or `None` once the server closes.
    async fn message(&mut self) -> Option<Message> {
        loop {
            match timeout(WAIT, self.socket.next()).await.expect("timed out") {
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return None,
                Some(Ok(message)) => return Some(message),
            }
        }
    }

    async fn frame(&mut self) -> Frame {
        let message = self.message().await.expect("connection closed");
        let Message::Text(text) = message else { panic!("expected text, got {message:?}") };
        let (join_ref, reference, topic, event, payload) = serde_json::from_str(&text).unwrap();
        Frame { join_ref, reference, topic, event, payload }
    }

    /// The next frame, which must be `event`.
    async fn expect(&mut self, event: &str) -> Frame {
        let frame = self.frame().await;
        assert_eq!(frame.event, event, "{frame:?}");
        frame
    }

    /// Assert that nothing is queued: a heartbeat reply must come next.
    async fn expect_silence(&mut self) {
        tokio::time::sleep(Duration::from_millis(300)).await;
        self.push("0", "phoenix", "heartbeat", json!({})).await;
        let frame = self.expect("phx_reply").await;
        assert_eq!(frame.topic, "phoenix");
    }

    async fn closed(&mut self) {
        while self.message().await.is_some() {}
    }

    /// Join and return the reply payload.
    async fn join(&mut self, topic: &str, payload: Value) -> Value {
        self.next_ref += 1;
        let reference = format!("j{}", self.next_ref);
        let frame = json!([reference, reference, topic, "phx_join", payload]).to_string();
        self.send_raw(Message::text(frame)).await;
        let reply = self.expect("phx_reply").await;
        assert_eq!((reply.reference.as_str(), reply.topic.as_str()), (Some(reference.as_str()), topic));
        reply.payload
    }

    async fn join_ok(&mut self, topic: &str, config: Value) -> Value {
        let reply = self.join(topic, json!({ "config": config })).await;
        assert_eq!(reply["status"], "ok", "{reply}");
        reply["response"].clone()
    }
}

fn broadcast(event: &str, payload: Value) -> Value {
    json!({ "type": "broadcast", "event": event, "payload": payload })
}

fn private() -> Value {
    json!({ "private": true })
}

#[tokio::test]
async fn upgrades_require_a_valid_key_and_capacity() {
    let server = Server::start_with(|c| c.realtime.max_connections = 1).await;
    for query in ["vsn=2.0.0", "apikey=junk", &format!("apikey={}&vsn=9", anon())] {
        assert!(connect_async(server.url(query)).await.is_err(), "{query}");
    }
    let first = server.connect(&anon()).await;
    assert!(connect_async(server.url(&format!("apikey={}", anon()))).await.is_err(), "over capacity");
    drop(first);
    for _ in 0..50 {
        if connect_async(server.url(&format!("apikey={}", anon()))).await.is_ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the slot of a closed connection was not released");
}

#[tokio::test]
async fn broadcast_reaches_members_in_every_encoding() {
    let server = Server::start().await;
    let topic = "realtime:lobby";
    let mut alice = server.connect(&anon()).await;
    let mut bob = server.connect(&anon()).await;
    let (mut old, _) = connect_async(server.url(&format!("apikey={}", anon()))).await.unwrap();
    alice.join_ok(topic, json!({ "broadcast": { "ack": true } })).await;
    bob.join_ok(topic, json!({ "broadcast": { "self": true } })).await;
    let join = json!({ "topic": topic, "event": "phx_join", "ref": "1", "payload": {} });
    old.send(Message::text(join.to_string())).await.unwrap();
    assert!(old.next().await.unwrap().unwrap().to_text().unwrap().contains("\"ok\""));

    let join_ref = "j1";
    let reference = alice.push(join_ref, topic, "broadcast", broadcast("hi", json!({ "n": 1 }))).await;
    // Alice gets the ack but not her own message.
    let reply = alice.expect("phx_reply").await;
    assert_eq!((reply.reference, reply.payload["status"].as_str()), (json!(reference), Some("ok")));
    let got = bob.expect("broadcast").await;
    assert_eq!(got.payload, broadcast("hi", json!({ "n": 1 })));
    assert_eq!((got.join_ref, got.reference), (Value::Null, Value::Null));
    let legacy = old.next().await.unwrap().unwrap();
    let legacy: Value = serde_json::from_str(legacy.to_text().unwrap()).unwrap();
    assert_eq!(legacy["payload"]["payload"], json!({ "n": 1 }));

    // A binary user broadcast (kind 3) is forwarded as kind 4.
    let mut frame = vec![3, 2, 1, u8::try_from(topic.len()).unwrap(), 3, 0, 0];
    for part in [join_ref.as_bytes(), b"9", topic.as_bytes(), b"raw", &[1, 2, 255]] {
        frame.extend_from_slice(part);
    }
    alice.send_raw(Message::binary(frame)).await;
    assert_eq!(alice.expect("phx_reply").await.payload["status"], "ok");
    let Some(Message::Binary(received)) = bob.message().await else { panic!("binary") };
    let mut expected = vec![4, u8::try_from(topic.len()).unwrap(), 3, 0, 0];
    for part in [topic.as_bytes(), b"raw", &[1, 2, 255]] {
        expected.extend_from_slice(part);
    }
    assert_eq!(received.as_ref(), expected);

    // Over HTTP, without joining.
    assert_eq!(server.broadcast(&anon(), json!([{ "topic": "lobby", "event": "h", "payload": 7 }])).await, 202);
    assert_eq!(alice.expect("broadcast").await.payload, broadcast("h", json!(7)));
    assert_eq!(bob.expect("broadcast").await.payload["event"], "h");
    assert_eq!(server.broadcast("junk", json!([])).await, 401);
}

#[tokio::test]
async fn presence_leave_and_duplicate_joins() {
    let server = Server::start().await;
    let topic = "realtime:presence-room";
    let config = |key: &str| json!({ "presence": { "key": key, "enabled": true } });
    let mut alice = server.connect(&anon()).await;
    alice.join_ok(topic, config("alice")).await;
    assert_eq!(alice.expect("presence_state").await.payload, json!({}));
    let track = json!({ "type": "presence", "event": "track", "payload": { "color": "red" } });
    alice.push("j1", topic, "presence", track.clone()).await;
    let diff = alice.expect("presence_diff").await.payload;
    assert_eq!(diff["joins"]["alice"]["metas"][0]["color"], "red");
    assert_eq!(alice.expect("phx_reply").await.payload["status"], "ok");

    let mut bob = server.connect(&anon()).await;
    bob.join_ok(topic, config("bob")).await;
    let state = bob.expect("presence_state").await.payload;
    assert!(state["alice"]["metas"][0]["phx_ref"].is_string());

    // Joining again closes the previous channel, with its join_ref.
    let reference = "j9";
    let frame = json!([reference, reference, topic, "phx_join", { "config": config("alice") }]);
    alice.send_raw(Message::text(frame.to_string())).await;
    let close = alice.expect("phx_close").await;
    assert_eq!(close.join_ref, "j1");
    assert_eq!(alice.expect("phx_reply").await.join_ref, reference);
    alice.expect("presence_state").await;
    assert!(bob.expect("presence_diff").await.payload["leaves"]["alice"].is_object());

    alice.push(reference, topic, "presence", track).await;
    alice.expect("presence_diff").await;
    alice.expect("phx_reply").await;
    assert!(bob.expect("presence_diff").await.payload["joins"]["alice"].is_object());
    // A dropped connection leaves.
    drop(alice);
    assert!(bob.expect("presence_diff").await.payload["leaves"]["alice"].is_object());

    bob.push("j1", topic, "phx_leave", json!({})).await;
    assert_eq!(bob.expect("phx_reply").await.payload["status"], "ok");
    assert_eq!(bob.expect("phx_close").await.join_ref, "j1");
    bob.push("j1", topic, "broadcast_nope", json!({})).await;
    assert_eq!(bob.expect("phx_reply").await.payload["status"], "error");
}

#[tokio::test]
async fn hostile_connections_are_closed() {
    let server = Server::start_with(|c| c.realtime.max_channels_per_connection = 1).await;
    let mut client = server.connect(&anon()).await;
    client.join_ok("realtime:one", json!({})).await;
    let reply = client.join("realtime:two", json!({})).await;
    assert_eq!(reply["response"]["reason"], "too many channels");
    client.push("0", "realtime:one", "phx_leave", json!({})).await;
    client.expect("phx_reply").await;
    client.expect("phx_close").await;
    for (topic, payload) in [
        ("nope", json!({})),
        ("realtime:", json!({})),
        ("realtime:x", json!({ "config": 1 })),
        ("realtime:x", json!({ "access_token": "junk" })),
        (&format!("realtime:{}", "x".repeat(300)), json!({})),
    ] {
        assert_eq!(client.join(topic, payload).await["status"], "error", "{topic}");
    }

    for bad in [
        Message::text("not json"),
        Message::binary(vec![3, 200]),
        Message::binary(vec![9, 0, 0, 0, 0, 0, 0]),
        Message::text("x".repeat(300 * 1024)),
    ] {
        let mut client = server.connect(&anon()).await;
        // The server may close while an oversized message is still in flight.
        match client.socket.send(bad).await {
            Ok(()) => client.closed().await,
            Err(err) => eprintln!("send interrupted by close: {err}"),
        }
    }
    let huge = json!([{ "topic": "a", "event": "b", "payload": "x".repeat(300 * 1024) }]);
    assert_eq!(server.broadcast(&anon(), huge).await, 413);
}

#[tokio::test]
async fn limits_disconnect_idle_flooding_and_slow_clients() {
    let server = Server::start().await;
    let default = server.state.realtime.limits();

    server.state.realtime.set_limits(Limits { idle_timeout: Duration::from_millis(300), ..default });
    let mut idle = server.connect(&anon()).await;
    idle.closed().await;

    server.state.realtime.set_limits(Limits { messages_per_second: 1, message_burst: 3, ..default });
    let mut flood = server.connect(&anon()).await;
    for _ in 0..10 {
        let frame = json!([null, "1", "phoenix", "heartbeat", {}]).to_string();
        // Sending fails once the server has closed, which is the point.
        if flood.socket.send(Message::text(frame)).await.is_err() {
            break;
        }
    }
    flood.closed().await;

    server.state.realtime.set_limits(Limits { outbound_queue: 4, ..default });
    let mut slow = server.connect(&anon()).await;
    slow.join_ok("realtime:firehose", json!({})).await;
    let message = json!({ "topic": "firehose", "event": "big", "payload": "x".repeat(200 * 1024) });
    for _ in 0..100 {
        assert_eq!(server.broadcast(&anon(), json!([message])).await, 202);
    }
    let mut received = 0;
    while slow.message().await.is_some() {
        received += 1;
    }
    assert!(received < 100, "a consumer that never reads must be cut off");
}

#[tokio::test]
async fn private_channels_follow_row_level_security() {
    let server = Server::start().await;
    let room = format!("realtime:room:{USER_A}");
    let mut a = server.connect(&user(USER_A)).await;
    let mut b = server.connect(&user(USER_B)).await;
    let mut public = server.connect(&anon()).await;
    a.join_ok(&room, private()).await;
    let denied = b.join(&room, json!({ "config": private() })).await;
    assert_eq!(denied["status"], "error", "{denied}");
    let denied = public.join(&room, json!({ "config": private() })).await;
    assert_eq!(denied["status"], "error");
    // The public channel of the same name is a different topic.
    public.join_ok(&room, json!({})).await;

    let room_name = format!("room:{USER_A}");
    let secret = json!([{ "topic": room_name, "event": "s", "payload": 1, "private": true }]);
    assert_eq!(server.broadcast(&user(USER_B), secret.clone()).await, 403);
    assert_eq!(server.broadcast(&anon(), secret.clone()).await, 403);
    assert_eq!(server.broadcast(&user(USER_A), secret).await, 202);
    assert_eq!(a.expect("broadcast").await.payload["event"], "s");
    public.expect_silence().await;

    // Listen only: no INSERT policy for `announcements`.
    let topic = "realtime:announcements";
    b.join_ok(topic, json!({ "private": true, "broadcast": { "ack": true }, "presence": { "enabled": true } })).await;
    b.expect("presence_state").await;
    b.push("x", topic, "broadcast", broadcast("spam", json!(1))).await;
    assert_eq!(b.expect("phx_reply").await.payload["status"], "error");
    b.push("x", topic, "presence", json!({ "event": "track", "payload": {} })).await;
    assert_eq!(b.expect("phx_reply").await.payload["status"], "error");

    // The probes used to authorize were rolled back.
    let admin = common::admin_client(&common::admin_url_for(DB)).await;
    let stored: i64 =
        admin.query_one("select count(*) from realtime.messages where topic = $1", &[&room_name]).await.unwrap().get(0);
    assert_eq!(stored, 0);
}

/// An authenticated token with the extra claim the `mixed` topic looks at.
fn with_presence_claim(sub: &str) -> String {
    let mut claims = Map::new();
    claims.insert("role".into(), "authenticated".into());
    claims.insert("sub".into(), sub.into());
    claims.insert("presence".into(), "yes".into());
    claims.insert("exp".into(), (chrono::Utc::now().timestamp() + 600).into());
    auth::sign_claims(common::SECRET, &claims).unwrap()
}

#[tokio::test]
async fn a_refreshed_token_can_gain_and_lose_presence() {
    let server = Server::start().await;
    let topic = "realtime:mixed";
    let config = json!({ "private": true, "presence": { "enabled": true } });
    let mut client = server.connect(&user(USER_A)).await;
    client.join_ok(topic, config).await;
    client.expect_silence().await;
    let refresh = |token: String| json!({ "access_token": token });
    client.push("x", topic, "access_token", refresh(with_presence_claim(USER_A))).await;
    assert_eq!(client.expect("presence_state").await.payload, json!({}));
    client.push("x", topic, "access_token", refresh(user(USER_A))).await;
    client.push("x", topic, "access_token", refresh(with_presence_claim(USER_A))).await;
    client.expect("presence_state").await;
}

#[tokio::test]
async fn sql_send_reaches_subscribers() {
    let server = Server::start().await;
    let mut a = server.connect(&user(USER_B)).await;
    let mut public = server.connect(&anon()).await;
    a.join_ok(&format!("realtime:room:{USER_B}"), private()).await;
    public.join_ok("realtime:sql-public", json!({})).await;
    let admin = common::admin_client(&common::admin_url_for(DB)).await;
    let send = "select realtime.send($1::text::jsonb, 'from_sql', $2, $3)";
    // Larger than a NOTIFY payload may be.
    let big = json!({ "blob": "y".repeat(20_000) }).to_string();
    // The listener may still be connecting.
    tokio::time::sleep(Duration::from_millis(500)).await;
    admin.execute(send, &[&big, &format!("room:{USER_B}"), &true]).await.unwrap();
    let got = a.expect("broadcast").await.payload;
    assert_eq!(
        (got["event"].as_str(), got["payload"]["blob"].as_str().map(str::len)),
        (Some("from_sql"), Some(20_000))
    );
    admin.execute(send, &[&"{\"n\":1}", &"sql-public", &false]).await.unwrap();
    assert_eq!(public.expect("broadcast").await.payload["payload"], json!({ "n": 1 }));
    let huge = json!("z".repeat(300_000)).to_string();
    assert!(admin.execute(send, &[&huge, &"sql-public", &false]).await.is_err());
}

#[tokio::test]
async fn expired_and_bad_tokens_end_the_channel() {
    let server = Server::start().await;
    let mut client = server.connect(&anon()).await;
    let topic = "realtime:announcements";
    let reply = client.join(topic, json!({ "config": private(), "access_token": short_lived(USER_A, 2) })).await;
    assert_eq!(reply["status"], "ok", "{reply}");
    let system = client.expect("system").await;
    assert_eq!(system.payload["message"], "Token has expired");
    client.expect("phx_close").await;

    client.join_ok("realtime:other", json!({})).await;
    client.push("x", "realtime:other", "access_token", json!({ "access_token": user(USER_A) })).await;
    client.expect_silence().await;
    client.push("x", "realtime:other", "access_token", json!({ "access_token": "junk" })).await;
    client.expect("system").await;
    client.expect("phx_close").await;
    let expired = client.join(topic, json!({ "access_token": short_lived(USER_A, -5) })).await;
    assert_eq!(expired["status"], "error");
}

fn changes(bindings: Value) -> Value {
    json!({ "postgres_changes": bindings })
}

/// Join and wait until the server says changes are being captured.
async fn subscribe(client: &mut Client, topic: &str, bindings: Value) -> Vec<u64> {
    let response = client.join_ok(topic, changes(bindings)).await;
    let system = client.expect("system").await;
    assert_eq!(system.payload["status"], "ok", "{system:?}");
    response["postgres_changes"].as_array().unwrap().iter().map(|b| b["id"].as_u64().unwrap()).collect()
}

async fn admin() -> tokio_postgres::Client {
    common::admin_client(&common::admin_url_for(DB)).await
}

async fn change(client: &mut Client) -> (Value, Value) {
    let payload = client.expect("postgres_changes").await.payload;
    (payload["ids"].clone(), payload["data"].clone())
}

#[tokio::test]
async fn changes_respect_row_level_security_and_filters() {
    let server = Server::start().await;
    let sql = admin().await;
    let mut a = server.connect(&user(USER_A)).await;
    let mut b = server.connect(&user(USER_B)).await;
    let mut service = server.connect(&token("service_role", None)).await;
    let todos = json!({ "event": "*", "schema": "public", "table": "todos" });
    let ids = subscribe(&mut a, "realtime:a", json!([todos])).await;
    subscribe(&mut b, "realtime:b", json!([todos])).await;
    let done = json!({ "event": "UPDATE", "schema": "public", "table": "todos", "filter": "done=eq.true" });
    let service_ids = subscribe(&mut service, "realtime:s", json!([todos, done])).await;

    sql.execute("insert into todos values (1, $1::text::uuid, 'mine', false, '{\"k\":[1]}')", &[&USER_A])
        .await
        .unwrap();
    let (got_ids, data) = change(&mut a).await;
    assert_eq!(got_ids, json!(ids));
    assert_eq!(data["type"], "INSERT");
    assert_eq!(
        data["record"],
        json!({ "id": 1, "owner": USER_A, "title": "mine", "done": false, "meta": { "k": [1] } })
    );
    assert_eq!(data["columns"][0], json!({ "name": "id", "type": "int4" }));
    assert!(chrono::DateTime::parse_from_rfc3339(data["commit_timestamp"].as_str().unwrap()).is_ok());
    assert_eq!(change(&mut service).await.0, json!([service_ids[0]]));
    b.expect_silence().await;

    sql.batch_execute("update todos set done = true where id = 1").await.unwrap();
    let (_, data) = change(&mut a).await;
    assert_eq!((data["type"].as_str(), &data["record"]["done"]), (Some("UPDATE"), &json!(true)));
    // Old values were never checked against the policy: keys only.
    assert_eq!(data["old_record"], json!({ "id": 1 }));
    assert_eq!(change(&mut service).await.0, json!(service_ids));

    sql.batch_execute("delete from todos where id = 1").await.unwrap();
    for client in [&mut a, &mut b] {
        let (_, data) = change(client).await;
        assert_eq!((data["type"].as_str(), &data["old_record"]), (Some("DELETE"), &json!({ "id": 1 })));
        assert!(data.get("record").is_none());
    }
    change(&mut service).await;
    b.expect_silence().await;
}

#[tokio::test]
async fn enabling_row_security_applies_to_the_next_change() {
    let server = Server::start().await;
    let sql = admin().await;
    let mut client = server.connect(&user(USER_A)).await;
    let binding = json!([{ "event": "INSERT", "schema": "public", "table": "toggled" }]);
    subscribe(&mut client, "realtime:t", binding).await;
    sql.batch_execute("insert into toggled values (1)").await.unwrap();
    assert_eq!(change(&mut client).await.1["record"], json!({ "id": 1 }));
    sql.batch_execute("alter table toggled enable row level security; insert into toggled values (2)").await.unwrap();
    client.expect_silence().await;
}

#[tokio::test]
async fn changes_hide_forbidden_columns_and_tables() {
    let server = Server::start().await;
    let sql = admin().await;
    let mut a = server.connect(&user(USER_A)).await;
    let mut public = server.connect(&anon()).await;
    let people = json!({ "event": "INSERT", "schema": "public", "table": "people" });
    let by_salary = json!({ "event": "INSERT", "schema": "public", "table": "people", "filter": "salary=gt.10" });
    let by_name = json!({ "event": "INSERT", "schema": "public", "table": "people", "filter": "name=in.(ana,bo)" });
    let ids = subscribe(&mut a, "realtime:a", json!([people, by_salary, by_name])).await;
    subscribe(&mut public, "realtime:p", json!([people])).await;

    sql.batch_execute("insert into people values (1, 'ana', 5000, null)").await.unwrap();
    let (got, data) = change(&mut a).await;
    // The filter on a hidden column matches nothing.
    assert_eq!(got, json!([ids[0], ids[2]]));
    assert_eq!(data["record"], json!({ "id": 1, "name": "ana" }));
    assert_eq!(data["columns"].as_array().unwrap().len(), 2);
    public.expect_silence().await;

    // `json` has no equality operator: accepting it would never match.
    for filter in ["id=eq.abc", "nope=eq.1", "id=like.1", "id=eq.1);drop table people;--", "raw=eq.{}"] {
        let binding = json!({ "event": "*", "schema": "public", "table": "people", "filter": filter });
        let reply = a.join("realtime:bad", json!({ "config": changes(json!([binding])) })).await;
        assert_eq!(reply["status"], "error", "{filter}");
    }
}

#[tokio::test]
async fn the_slot_lives_only_while_needed_and_recovers() {
    // Its own database: slots of other tests must not be counted.
    const OWN: &str = "ob_test_realtime_slot";
    // Creates the cluster wide roles and the authenticator password.
    common::prepare(DB, include_str!("realtime_fixtures.sql"));
    let admin = common::admin_client(&common::admin_url()).await;
    // Migrations of concurrent test binaries must not race on the roles.
    admin.batch_execute("select pg_advisory_lock(727272)").await.unwrap();
    admin.batch_execute(&format!("drop database if exists {OWN} with (force)")).await.unwrap();
    admin.batch_execute(&format!("create database {OWN}")).await.unwrap();
    olimpobase::migrate::run(&common::admin_url_for(OWN)).await.unwrap();
    admin.batch_execute("select pg_advisory_unlock(727272)").await.unwrap();
    let sql = common::admin_client(&common::admin_url_for(OWN)).await;
    sql.batch_execute(
        "create table public.plain (id int primary key, body text); grant select on public.plain to anon; \
         alter publication supabase_realtime add table public.plain",
    )
    .await
    .unwrap();
    let mut config = common::config(OWN);
    config.realtime.poll_interval = Duration::from_millis(50);
    let state = AppState::connect(config).await.unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server = Server { addr: listener.local_addr().unwrap(), state: state.clone() };
    let app = olimpobase::router(state).into_make_service_with_connect_info::<SocketAddr>();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let count = async || {
        let query = "select count(*) from pg_replication_slots where database = $1";
        sql.query_one(query, &[&OWN]).await.unwrap().get::<_, i64>(0)
    };
    let becomes = async |wanted: i64| {
        for _ in 0..100 {
            if count().await == wanted {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("expected {wanted} slots, found {}", count().await);
    };

    assert_eq!(count().await, 0);
    let mut client = server.connect(&anon()).await;
    let plain = json!([{ "event": "*", "schema": "public", "table": "plain" }]);
    subscribe(&mut client, "realtime:p", plain.clone()).await;
    becomes(1).await;
    client.push("x", "realtime:p", "phx_leave", json!({})).await;
    client.expect("phx_reply").await;
    client.expect("phx_close").await;
    becomes(0).await;

    subscribe(&mut client, "realtime:p", plain).await;
    sql.batch_execute("insert into plain values (1, 'one')").await.unwrap();
    assert_eq!(change(&mut client).await.1["record"]["body"], "one");

    // Losing the database connection loses the slot; a new one is made.
    let killed: i64 = sql
        .query_one(
            "select count(pg_terminate_backend(pid)) from pg_stat_activity \
             where datname = $1 and query like '%realtime.read_changes%' and pid <> pg_backend_pid()",
            &[&OWN],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(killed, 1);
    // Changes may have been lost, so the client is told both ways.
    assert_eq!(client.expect("system").await.payload["status"], "error");
    assert_eq!(client.expect("system").await.payload["status"], "ok");
    sql.batch_execute("insert into plain values (2, 'two')").await.unwrap();
    assert_eq!(change(&mut client).await.1["record"]["body"], "two");
    drop(client);
    becomes(0).await;
}
