//! Resumable uploads against a real Postgres. Requires `OB_TEST_ADMIN_URL`;
//! owns `ob_test_storage_tus`.

mod client;
mod common;

use axum::{
    Router,
    body::{Body, Bytes},
    http::{Method, StatusCode},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use client::{Reply, json as call, key, request, send, user_token};
use serde_json::{Value, json};
use tempfile::TempDir;
use uuid::Uuid;

const DB: &str = "ob_test_storage_tus";
const CHUNK: &str = "application/offset+octet-stream";
const BASE: &str = "/storage/v1/upload/resumable";

/// Owners manage their objects, except that nobody may write under `locked/`
/// once the flag table says so: the check at the end of an upload.
const POLICIES: &str = "
create table public.gate (open boolean not null);
insert into public.gate values (true);
grant select on public.gate to authenticated;
create policy own_select on storage.objects for select to authenticated using (owner = auth.uid());
create policy own_insert on storage.objects for insert to authenticated
  with check (owner = auth.uid() and bucket_id not like 'ro-%'
              and (name not like 'gated/%' or (select open from public.gate)));
create policy own_update on storage.objects for update to authenticated
  using (owner = auth.uid()) with check (owner = auth.uid());
";

struct Harness {
    app: Router,
    root: TempDir,
    service: String,
}

async fn harness() -> Harness {
    let root = tempfile::tempdir().unwrap();
    let mut config = common::config(DB);
    config.storage.root = root.path().to_owned();
    Harness { app: common::router(DB, POLICIES, config).await, root, service: key("service_role") }
}

fn user() -> String {
    user_token(&Uuid::new_v4().to_string())
}

fn metadata(bucket: &str, name: &str) -> String {
    [("bucketName", bucket), ("objectName", name), ("contentType", "text/plain"), ("cacheControl", "60")]
        .map(|(key, value)| format!("{key} {}", STANDARD.encode(value)))
        .join(",")
}

impl Harness {
    async fn bucket(&self, prefix: &str, limit: Option<u64>) -> String {
        let id = format!("{prefix}-{}", Uuid::new_v4().simple());
        let body = json!({ "id": id, "name": id, "file_size_limit": limit });
        let r = call(&self.app, Method::POST, "/storage/v1/bucket", Some(&self.service), body).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        id
    }

    async fn tus(
        &self,
        method: Method,
        uri: &str,
        token: Option<&str>,
        headers: &[(&str, &str)],
        body: impl Into<Body>,
    ) -> Reply {
        let mut req = request(method, uri, token).header("tus-resumable", "1.0.0");
        for (name, value) in headers {
            req = req.header(*name, *value);
        }
        send(&self.app, req.body(body.into()).unwrap()).await
    }

    async fn create(&self, token: &str, bucket: &str, name: &str, length: usize) -> Reply {
        let length = length.to_string();
        let meta = metadata(bucket, name);
        let headers = [("upload-length", length.as_str()), ("upload-metadata", meta.as_str())];
        self.tus(Method::POST, BASE, Some(token), &headers, Body::empty()).await
    }

    async fn created(&self, token: &str, bucket: &str, name: &str, length: usize) -> String {
        let r = self.create(token, bucket, name, length).await;
        assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
        r.headers["location"].to_str().unwrap().to_owned()
    }

    async fn patch(&self, token: &str, location: &str, offset: usize, body: impl Into<Body>) -> Reply {
        let offset = offset.to_string();
        let headers = [("content-type", CHUNK), ("upload-offset", offset.as_str())];
        self.tus(Method::PATCH, location, Some(token), &headers, body).await
    }

    async fn head(&self, token: &str, location: &str) -> Reply {
        self.tus(Method::HEAD, location, Some(token), &[], Body::empty()).await
    }

    async fn download(&self, token: &str, bucket: &str, name: &str) -> Reply {
        let uri = format!("/storage/v1/object/{bucket}/{name}");
        send(&self.app, request(Method::GET, &uri, Some(token)).body(Body::empty()).unwrap()).await
    }

    fn files(&self, directory: &str) -> usize {
        fn walk(dir: &std::path::Path) -> usize {
            let Ok(entries) = std::fs::read_dir(dir) else { return 0 };
            entries.map(|e| e.unwrap().path()).map(|p| if p.is_dir() { walk(&p) } else { 1 }).sum()
        }
        walk(&self.root.path().join(directory))
    }
}

fn header<'a>(reply: &'a Reply, name: &str) -> &'a str {
    reply.headers.get(name).map_or("", |v| v.to_str().unwrap())
}

#[tokio::test]
async fn an_upload_resumes_and_becomes_an_object() {
    let h = harness().await;
    let (token, bucket) = (user(), h.bucket("b", None).await);
    let location = h.created(&token, &bucket, "a/hola.txt", 10).await;
    assert!(location.starts_with(&format!("{BASE}/")), "{location}");

    let r = h.patch(&token, &location, 0, "hola ").await;
    assert_eq!((r.status, header(&r, "upload-offset")), (StatusCode::NO_CONTENT, "5"), "{}", r.body);
    assert_eq!(header(&r, "tus-resumable"), "1.0.0");
    // A stale offset is refused and nothing is written.
    assert_eq!(h.patch(&token, &location, 0, "xxxxx").await.status, StatusCode::CONFLICT);
    let r = h.head(&token, &location).await;
    assert_eq!((header(&r, "upload-offset"), header(&r, "upload-length")), ("5", "10"));
    assert_eq!(header(&r, "cache-control"), "no-store");
    // Overrunning the declared length discards the whole chunk.
    assert_eq!(h.patch(&token, &location, 5, "mundo!").await.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(header(&h.head(&token, &location).await, "upload-offset"), "5");
    assert_eq!(h.download(&token, &bucket, "a/hola.txt").await.status, StatusCode::NOT_FOUND);

    let r = h.patch(&token, &location, 5, "mundo").await;
    assert_eq!((r.status, header(&r, "upload-offset")), (StatusCode::NO_CONTENT, "10"), "{}", r.body);
    let r = h.download(&token, &bucket, "a/hola.txt").await;
    assert_eq!(r.bytes, b"hola mundo");
    assert_eq!((header(&r, "content-type"), header(&r, "cache-control")), ("text/plain", "private, max-age=60"));
    assert_eq!((h.files("partial"), h.files("tmp"), h.files("objects")), (0, 0, 1));
    // A client that lost the last reply learns that it is done.
    assert_eq!(header(&h.head(&token, &location).await, "upload-offset"), "10");
    assert_eq!(h.patch(&token, &location, 10, "").await.status, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn creation_with_upload_method_override_upsert_and_termination() {
    let h = harness().await;
    let (token, bucket) = (user(), h.bucket("b", None).await);
    let meta = metadata(&bucket, "f.txt");
    let headers = [("upload-length", "4"), ("upload-metadata", meta.as_str()), ("content-type", CHUNK)];
    let r = h.tus(Method::POST, BASE, Some(&token), &headers, "uno!").await;
    assert_eq!((r.status, header(&r, "upload-offset")), (StatusCode::CREATED, "4"), "{}", r.body);
    assert_eq!(h.download(&token, &bucket, "f.txt").await.bytes, b"uno!");

    // The key is taken unless the client asks to replace it.
    assert_eq!(h.create(&token, &bucket, "f.txt", 4).await.status, StatusCode::CONFLICT);
    let headers =
        [("upload-length", "4"), ("upload-metadata", meta.as_str()), ("content-type", CHUNK), ("x-upsert", "true")];
    let r = h.tus(Method::POST, BASE, Some(&token), &headers, "dos!").await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
    assert_eq!(h.download(&token, &bucket, "f.txt").await.bytes, b"dos!");
    assert_eq!(h.files("objects"), 1);

    let location = h.created(&token, &bucket, "g.txt", 8).await;
    let headers = [("content-type", CHUNK), ("upload-offset", "0"), ("x-http-method-override", "PATCH")];
    let r = h.tus(Method::POST, &location, Some(&token), &headers, "1234").await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.body);
    assert_eq!(h.tus(Method::DELETE, &location, Some(&token), &[], Body::empty()).await.status, StatusCode::NO_CONTENT);
    assert_eq!(h.head(&token, &location).await.status, StatusCode::NOT_FOUND);
    assert_eq!(h.files("partial"), 0);

    // An empty file needs no chunk.
    h.created(&token, &bucket, "empty.txt", 0).await;
    assert_eq!(h.download(&token, &bucket, "empty.txt").await.status, StatusCode::OK);
}

#[tokio::test]
async fn only_the_creator_continues_and_policies_hold_at_both_ends() {
    let h = harness().await;
    let (token, other) = (user(), user());
    let bucket = h.bucket("b", Some(100)).await;
    let read_only = h.bucket("ro", None).await;

    assert_eq!(h.create(&token, &read_only, "x.txt", 3).await.status, StatusCode::FORBIDDEN);
    assert_eq!(h.create(&token, &bucket, "x.txt", 101).await.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(h.create(&token, "nope", "x.txt", 3).await.status, StatusCode::NOT_FOUND);
    assert_eq!(h.create(&token, &bucket, "a/../x", 3).await.status, StatusCode::BAD_REQUEST);
    assert_eq!(h.files("partial"), 0);

    let location = h.created(&token, &bucket, "x.txt", 3).await;
    assert_eq!(h.head(&other, &location).await.status, StatusCode::NOT_FOUND);
    assert_eq!(h.patch(&other, &location, 0, "abc").await.status, StatusCode::NOT_FOUND);
    // The anon key alone is not the creator either.
    let r = h.tus(Method::HEAD, &location, None, &[], Body::empty()).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    let r = send(&h.app, request(Method::HEAD, &location, Some(&token)).body(Body::empty()).unwrap()).await;
    assert_eq!((r.status, header(&r, "tus-resumable")), (StatusCode::PRECONDITION_FAILED, "1.0.0"));
    let r = h.tus(Method::PATCH, &location, Some(&token), &[("upload-offset", "0")], "abc").await;
    assert_eq!(r.status, StatusCode::UNSUPPORTED_MEDIA_TYPE);

    // Permission is checked again when the last byte arrives.
    let gated = h.created(&token, &bucket, "gated/y.txt", 3).await;
    let admin = common::admin_client(&common::admin_url_for(DB)).await;
    admin.batch_execute("update public.gate set open = false").await.unwrap();
    let r = h.patch(&token, &gated, 0, "abc").await;
    admin.batch_execute("update public.gate set open = true").await.unwrap();
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
    assert_eq!(h.files("objects"), 0);
    // The bytes are kept: once allowed, an empty chunk finishes the upload.
    assert_eq!(header(&h.head(&token, &gated).await, "upload-offset"), "3");
    assert_eq!(h.patch(&token, &gated, 3, "").await.status, StatusCode::NO_CONTENT);
    assert_eq!(h.download(&token, &bucket, "gated/y.txt").await.bytes, b"abc");
}

#[tokio::test]
async fn a_signed_upload_url_authorizes_resumable_uploads() {
    let h = harness().await;
    let (token, bucket) = (user(), h.bucket("b", None).await);
    let uri = format!("/storage/v1/object/upload/sign/{bucket}/s.txt");
    let r = call(&h.app, Method::POST, &uri, Some(&token), Value::Null).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let grant = r.text("token").to_owned();

    let sign = format!("{BASE}/sign");
    let meta = metadata(&bucket, "s.txt");
    let other = metadata(&bucket, "other.txt");
    for (signature, meta) in [("nope", &meta), (grant.as_str(), &other)] {
        let headers = [("upload-length", "3"), ("upload-metadata", meta.as_str()), ("x-signature", signature)];
        let r = h.tus(Method::POST, &sign, None, &headers, Body::empty()).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{}", r.body);
    }
    let headers = [("upload-length", "3"), ("upload-metadata", meta.as_str()), ("x-signature", grant.as_str())];
    let r = h.tus(Method::POST, &sign, None, &headers, Body::empty()).await;
    assert_eq!(r.status, StatusCode::CREATED, "{}", r.body);
    let location = header(&r, "location").to_owned();
    assert!(location.starts_with(&format!("{sign}/")), "{location}");
    // Without the signature the same upload cannot be continued.
    assert_eq!(h.patch(&token, &location, 0, "abc").await.status, StatusCode::BAD_REQUEST);
    let headers = [("content-type", CHUNK), ("upload-offset", "0"), ("x-signature", grant.as_str())];
    let r = h.tus(Method::PATCH, &location, None, &headers, "abc").await;
    assert_eq!(r.status, StatusCode::NO_CONTENT, "{}", r.body);
    assert_eq!(h.download(&token, &bucket, "s.txt").await.bytes, b"abc");
}

#[tokio::test]
async fn one_writer_at_a_time_and_expired_uploads_are_gone() {
    let h = harness().await;
    let (token, bucket) = (user(), h.bucket("b", None).await);
    let location = h.created(&token, &bucket, "c.txt", 6).await;

    // A first chunk that stays open while a second request arrives.
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(1);
    let body = Body::from_stream(futures_util::stream::unfold(rx, |mut rx| async {
        rx.recv().await.map(|chunk| (chunk, rx))
    }));
    let slow = {
        let (app, token, location) = (h.app.clone(), token.clone(), location.clone());
        tokio::spawn(async move {
            let req = request(Method::PATCH, &location, Some(&token))
                .header("tus-resumable", "1.0.0")
                .header("content-type", CHUNK)
                .header("upload-offset", "0");
            send(&app, req.body(body).unwrap()).await
        })
    };
    tx.send(Ok(Bytes::from_static(b"abc"))).await.unwrap();
    // Once the byte count shows up, the first request holds the file.
    while header(&h.head(&token, &location).await, "upload-offset") != "3" {
        tokio::task::yield_now().await;
    }
    assert_eq!(h.patch(&token, &location, 3, "def").await.status, StatusCode::LOCKED);
    drop(tx);
    assert_eq!(slow.await.unwrap().status, StatusCode::NO_CONTENT);

    let admin = common::admin_client(&common::admin_url_for(DB)).await;
    let id: Uuid = location.rsplit('/').next().unwrap().parse().unwrap();
    admin
        .execute("update storage.resumable_uploads set expires_at = now() - interval '1 second' where id = $1", &[&id])
        .await
        .unwrap();
    assert_eq!(h.head(&token, &location).await.status, StatusCode::GONE);
}

#[tokio::test]
async fn options_announces_the_protocol() {
    let h = harness().await;
    let r = send(&h.app, request(Method::OPTIONS, BASE, None).body(Body::empty()).unwrap()).await;
    assert_eq!(header(&r, "tus-version"), "1.0.0");
    assert_eq!(header(&r, "tus-extension"), "creation,creation-with-upload,termination,expiration");
    assert_eq!(header(&r, "tus-max-size"), "52428800");
}

#[tokio::test]
async fn the_sweeper_forgets_expired_uploads() {
    let root = tempfile::tempdir().unwrap();
    let mut config = common::config(DB);
    config.storage.root = root.path().to_owned();
    let state = common::state(DB, POLICIES, config).await;
    let h = Harness { app: olimpobase::router(state.clone()), root, service: key("service_role") };
    let (token, bucket) = (user(), h.bucket("b", None).await);
    let location = h.created(&token, &bucket, "old.txt", 6).await;
    let id: Uuid = location.rsplit('/').next().unwrap().parse().unwrap();
    let admin = common::admin_client(&common::admin_url_for(DB)).await;
    admin
        .execute("update storage.resumable_uploads set expires_at = now() - interval '1 second' where id = $1", &[&id])
        .await
        .unwrap();
    assert!(h.root.path().join("partial").join(id.to_string()).exists());

    olimpobase::storage::spawn(&state);
    let gone = async {
        while h.root.path().join("partial").join(id.to_string()).exists() {
            tokio::task::yield_now().await;
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(10), gone).await.expect("swept");
    assert_eq!(h.head(&token, &location).await.status, StatusCode::NOT_FOUND);
}
