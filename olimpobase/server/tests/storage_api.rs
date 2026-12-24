//! Storage API against a real Postgres. Requires `OB_TEST_ADMIN_URL`; owns
//! `ob_test_storage`.

mod common;
mod support;

use axum::{
    Router,
    body::{Body, Bytes},
    http::{Method, StatusCode},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use olimpobase::config::Config;
use serde_json::{Value, json};
use support::{Reply, json as call, key, request, send, user_token};
use tempfile::TempDir;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use uuid::Uuid;

const DB: &str = "ob_test_storage";

/// Owners manage their objects; `inbox` additionally accepts blind uploads.
const POLICIES: &str = "
create policy own_select on storage.objects for select to authenticated
  using (bucket_id <> 'inbox' and owner = auth.uid());
create policy own_insert on storage.objects for insert to authenticated
  with check (bucket_id <> 'inbox' and owner = auth.uid());
create policy own_update on storage.objects for update to authenticated
  using (owner = auth.uid()) with check (owner = auth.uid());
create policy own_delete on storage.objects for delete to authenticated using (owner = auth.uid());
create policy inbox_insert on storage.objects for insert to authenticated with check (bucket_id = 'inbox');
";

struct Harness {
    app: Router,
    root: TempDir,
    service: String,
}

async fn harness() -> Harness {
    harness_with(|_| {}).await
}

async fn harness_with(adjust: impl FnOnce(&mut Config)) -> Harness {
    let root = tempfile::tempdir().unwrap();
    let mut config = common::config(DB);
    config.storage.root = root.path().to_owned();
    adjust(&mut config);
    Harness { app: common::router(DB, POLICIES, config).await, root, service: key("service_role") }
}

/// A signed in user.
fn user() -> String {
    user_token(&Uuid::new_v4().to_string())
}

fn unique(prefix: &str) -> String {
    format!("{prefix}-{}", Uuid::new_v4().simple())
}

impl Harness {
    async fn bucket(&self, settings: Value) -> String {
        let id = unique("b");
        let mut body = json!({ "id": id, "name": id });
        for (k, v) in settings.as_object().into_iter().flatten() {
            body[k] = v.clone();
        }
        let r = self.admin(Method::POST, "/storage/v1/bucket", body).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        id
    }

    async fn admin(&self, method: Method, uri: &str, body: Value) -> Reply {
        call(&self.app, method, uri, Some(&self.service), body).await
    }

    async fn raw(
        &self,
        method: Method,
        uri: &str,
        token: Option<&str>,
        headers: &[(&str, &str)],
        body: impl Into<Body>,
    ) -> Reply {
        let mut req = request(method, uri, token);
        for (name, value) in headers {
            req = req.header(*name, *value);
        }
        send(&self.app, req.body(body.into()).unwrap()).await
    }

    async fn put_text(&self, uri: &str, token: &str, content: &'static str) -> Reply {
        let headers = [("content-type", "text/plain")];
        self.raw(Method::POST, uri, Some(token), &headers, content).await
    }

    async fn get(&self, uri: &str, token: Option<&str>) -> Reply {
        self.raw(Method::GET, uri, token, &[], Body::empty()).await
    }

    /// Stored versions and abandoned temporaries on disk.
    fn files(&self) -> Vec<String> {
        fn walk(dir: &std::path::Path, out: &mut Vec<String>) {
            let Ok(entries) = std::fs::read_dir(dir) else { return };
            for entry in entries {
                let path = entry.unwrap().path();
                if path.is_dir() { walk(&path, out) } else { out.push(path.display().to_string()) }
            }
        }
        let mut out = Vec::new();
        walk(self.root.path(), &mut out);
        out
    }
}

fn object(bucket: &str, name: &str) -> String {
    format!("/storage/v1/object/{bucket}/{name}")
}

fn chunked(chunks: Vec<&'static str>) -> Body {
    Body::from_stream(futures_util::stream::iter(
        chunks.into_iter().map(|c| Ok::<_, std::io::Error>(Bytes::from_static(c.as_bytes()))),
    ))
}

fn multipart(mime: &str, content: &str) -> (String, String) {
    let body = format!(
        "--XX\r\nContent-Disposition: form-data; name=\"cacheControl\"\r\n\r\n60\r\n\
         --XX\r\nContent-Disposition: form-data; name=\"metadata\"\r\n\r\n{{\"tag\":\"a\"}}\r\n\
         --XX\r\nContent-Disposition: form-data; name=\"\"; filename=\"f\"\r\nContent-Type: {mime}\r\n\r\n\
         {content}\r\n--XX--\r\n"
    );
    ("multipart/form-data; boundary=XX".to_owned(), body)
}

#[tokio::test]
async fn upload_and_download_with_http_semantics() {
    let h = harness().await;
    let (bucket, alice) = (h.bucket(json!({})).await, user());
    let uri = object(&bucket, "docs/hello%20world.txt");
    let (content_type, body) = multipart("text/plain", "0123456789");
    let r = h.raw(Method::POST, &uri, Some(&alice), &[("content-type", &content_type)], body).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.text("Key"), format!("{bucket}/docs/hello world.txt"));

    let r = h.get(&uri, Some(&alice)).await;
    assert_eq!((r.status, r.bytes.as_slice()), (StatusCode::OK, b"0123456789".as_slice()));
    assert_eq!(r.headers["content-type"], "text/plain");
    assert_eq!(r.headers["content-length"], "10");
    assert_eq!(r.headers["cache-control"], "private, max-age=60");
    assert_eq!(r.headers["x-content-type-options"], "nosniff");
    assert_eq!(r.headers["content-security-policy"], "default-src 'none'; sandbox");
    assert!(r.headers.contains_key("last-modified"));
    let etag = r.headers["etag"].to_str().unwrap().to_owned();

    let r = h.raw(Method::GET, &uri, Some(&alice), &[("if-none-match", &etag)], Body::empty()).await;
    assert_eq!((r.status, r.bytes.len()), (StatusCode::NOT_MODIFIED, 0));
    let r = h.raw(Method::GET, &uri, Some(&alice), &[("range", "bytes=2-4")], Body::empty()).await;
    assert_eq!((r.status, r.bytes.as_slice()), (StatusCode::PARTIAL_CONTENT, b"234".as_slice()));
    assert_eq!(r.headers["content-range"], "bytes 2-4/10");
    let r = h.raw(Method::GET, &uri, Some(&alice), &[("range", "bytes=10-")], Body::empty()).await;
    assert_eq!(r.status, StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(r.headers["content-range"], "bytes */10");
    let r = h.raw(Method::HEAD, &uri, Some(&alice), &[], Body::empty()).await;
    assert_eq!((r.status, r.bytes.len()), (StatusCode::OK, 0));
    assert_eq!(r.headers["content-length"], "10");
    let r = h.get(&format!("{uri}?download=report.txt"), Some(&alice)).await;
    assert!(r.headers["content-disposition"].to_str().unwrap().starts_with("attachment; filename=\"report.txt\""));

    let r = h.get(&format!("/storage/v1/object/info/{bucket}/docs/hello%20world.txt"), Some(&alice)).await;
    assert_eq!(r.body["size"], 10);
    assert_eq!(r.body["content_type"], "text/plain");
    assert_eq!(r.body["metadata"], json!({ "tag": "a" }));
}

#[tokio::test]
async fn raw_uploads_keep_headers_and_metadata() {
    let h = harness().await;
    let (bucket, alice) = (h.bucket(json!({})).await, user());
    let uri = object(&bucket, "raw.bin");
    let metadata = STANDARD.encode(r#"{"k":1}"#);
    let headers = [("content-type", "image/png"), ("cache-control", "max-age=5"), ("x-metadata", &metadata)];
    let r = h.raw(Method::POST, &uri, Some(&alice), &headers, "png").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let r = h.get(&format!("/storage/v1/object/info/authenticated/{bucket}/raw.bin"), Some(&alice)).await;
    assert_eq!(r.body["cache_control"], "max-age=5");
    assert_eq!(r.body["metadata"], json!({ "k": 1 }));
}

#[tokio::test]
async fn duplicates_upserts_and_replacements() {
    let h = harness().await;
    let (bucket, alice) = (h.bucket(json!({})).await, user());
    let uri = object(&bucket, "a.txt");
    let first = h.put_text(&uri, &alice, "one").await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.body);
    let r = h.put_text(&uri, &alice, "two").await;
    assert_eq!((r.status, r.text("statusCode")), (StatusCode::CONFLICT, "409"));
    let r = h.raw(Method::POST, &uri, Some(&alice), &[("x-upsert", "true")], "two").await;
    assert_eq!(r.body["Id"], first.body["Id"]);
    let r = h.raw(Method::PUT, &uri, Some(&alice), &[], "three").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(h.get(&uri, Some(&alice)).await.bytes, b"three");
    assert_eq!(h.files().len(), 1, "replaced versions are removed: {:?}", h.files());
    let r = h.raw(Method::PUT, &object(&bucket, "missing"), Some(&alice), &[], "x").await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    let r = h.raw(Method::DELETE, &uri, Some(&alice), &[], Body::empty()).await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(h.files().is_empty());
}

#[tokio::test]
async fn row_level_security_separates_users() {
    let h = harness().await;
    let (bucket, alice, mallory) = (h.bucket(json!({})).await, user(), user());
    let uri = object(&bucket, "secret.txt");
    assert_eq!(h.put_text(&uri, &alice, "secret").await.status, StatusCode::OK);

    assert_eq!(h.get(&uri, Some(&mallory)).await.status, StatusCode::NOT_FOUND);
    assert_eq!(h.get(&uri, Some(&key("anon"))).await.status, StatusCode::NOT_FOUND);
    let info = format!("/storage/v1/object/info/{bucket}/secret.txt");
    assert_eq!(h.get(&info, Some(&mallory)).await.status, StatusCode::NOT_FOUND);
    for headers in [vec![], vec![("x-upsert", "true")]] {
        let r = h.raw(Method::POST, &uri, Some(&mallory), &headers, "evil").await;
        assert!(matches!(r.status, StatusCode::FORBIDDEN | StatusCode::CONFLICT), "{}", r.body);
    }
    let r = h.raw(Method::PUT, &uri, Some(&mallory), &[], "evil").await;
    assert!(r.status.is_client_error(), "{}", r.body);
    let r = h.raw(Method::DELETE, &uri, Some(&mallory), &[], Body::empty()).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    let remove = json!({ "prefixes": ["secret.txt"] });
    let r = call(&h.app, Method::DELETE, &format!("/storage/v1/object/{bucket}"), Some(&mallory), remove).await;
    assert_eq!(r.body, json!([]));
    let transfer = json!({ "bucketId": bucket, "sourceKey": "secret.txt", "destinationKey": "mine.txt" });
    for uri in ["/storage/v1/object/move", "/storage/v1/object/copy"] {
        let r = call(&h.app, Method::POST, uri, Some(&mallory), transfer.clone()).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{uri} {}", r.body);
    }
    let sign = format!("/storage/v1/object/sign/{bucket}/secret.txt");
    let r = call(&h.app, Method::POST, &sign, Some(&mallory), json!({ "expiresIn": 60 })).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    let list = format!("/storage/v1/object/list/{bucket}");
    let r = call(&h.app, Method::POST, &list, Some(&mallory), json!({ "prefix": "" })).await;
    assert_eq!(r.body, json!([]));
    assert_eq!(h.get(&uri, Some(&alice)).await.bytes, b"secret");
    assert_eq!(h.files().len(), 1);
}

#[tokio::test]
async fn refused_uploads_store_nothing_and_blind_uploads_work() {
    let h = harness().await;
    let bucket = h.bucket(json!({})).await;
    let r = h.put_text(&object(&bucket, "a"), &key("anon"), "data").await;
    assert_eq!((r.status, r.text("error")), (StatusCode::FORBIDDEN, "Unauthorized"), "{}", r.body);
    let r = h.raw(Method::POST, &object(&bucket, "a"), None, &[("authorization", "Bearer a.b.c")], "data").await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    let r = h.put_text(&object("no-such-bucket", "a"), &user(), "data").await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    assert!(h.files().is_empty());

    // Only an insert policy: no permission to read back is needed to upload.
    let r = h.admin(Method::POST, "/storage/v1/bucket", json!({ "id": "inbox" })).await;
    assert!(r.status == StatusCode::OK || r.status == StatusCode::CONFLICT, "{}", r.body);
    let alice = user();
    let uri = object("inbox", &unique("drop"));
    let r = h.put_text(&uri, &alice, "blind").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(h.get(&uri, Some(&alice)).await.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn dangerous_names_are_rejected() {
    let h = harness().await;
    let (bucket, alice) = (h.bucket(json!({})).await, user());
    for name in ["../x", "%2E%2E/x", "a%2F..%2F..%2Fb", "a//b", "a/", "a%5Cb", "a%00b", "a%0Ab", "./a"] {
        let r = h.put_text(&object(&bucket, name), &alice, "x").await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{name}: {}", r.body);
    }
    assert_eq!(h.put_text(&object(&bucket, "ok"), &alice, "x").await.status, StatusCode::OK);
    let transfer = json!({ "bucketId": bucket, "sourceKey": "ok", "destinationKey": "../escape" });
    for uri in ["/storage/v1/object/move", "/storage/v1/object/copy"] {
        let r = call(&h.app, Method::POST, uri, Some(&alice), transfer.clone()).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{uri}");
    }
    assert_eq!(h.files().len(), 1);
}

#[tokio::test]
async fn size_limits_apply_while_streaming() {
    let h = harness_with(|c| c.storage.max_object_bytes = 16).await;
    let alice = user();
    let small = h.bucket(json!({ "file_size_limit": 4 })).await;
    let large = h.bucket(json!({ "file_size_limit": "1MB" })).await;
    let declared = h.raw(Method::POST, &object(&small, "a"), Some(&alice), &[("content-length", "5")], "12345").await;
    assert_eq!(declared.status, StatusCode::PAYLOAD_TOO_LARGE);
    let streamed = h.raw(Method::POST, &object(&small, "a"), Some(&alice), &[], chunked(vec!["123", "45"])).await;
    assert_eq!((streamed.status, streamed.text("statusCode")), (StatusCode::PAYLOAD_TOO_LARGE, "413"));
    let (content_type, body) = multipart("text/plain", "12345");
    let r = h.raw(Method::POST, &object(&small, "a"), Some(&alice), &[("content-type", &content_type)], body).await;
    assert_eq!(r.status, StatusCode::PAYLOAD_TOO_LARGE);
    // The server wide limit caps the bucket's.
    let r = h.raw(Method::POST, &object(&large, "a"), Some(&alice), &[], chunked(vec!["123456789"; 2])).await;
    assert_eq!(r.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert!(h.files().is_empty(), "{:?}", h.files());
    let r = h.raw(Method::POST, &object(&small, "a"), Some(&alice), &[], chunked(vec!["12", "34"])).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
}

#[tokio::test]
async fn mime_allow_list_covers_uploads_copies_and_moves() {
    let h = harness().await;
    let alice = user();
    let images = h.bucket(json!({ "allowed_mime_types": ["image/*"] })).await;
    let any = h.bucket(json!({})).await;
    let uri = object(&images, "x");
    for headers in [vec![("content-type", "text/html")], vec![], vec![("content-type", "image/*")]] {
        let r = h.raw(Method::POST, &uri, Some(&alice), &headers, "<script>").await;
        assert_eq!(r.status, StatusCode::UNSUPPORTED_MEDIA_TYPE, "{headers:?}");
    }
    let (content_type, body) = multipart("text/html", "<script>");
    let r = h.raw(Method::POST, &uri, Some(&alice), &[("content-type", &content_type)], body).await;
    assert_eq!(r.status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    assert!(h.files().is_empty());

    assert_eq!(h.put_text(&object(&any, "t"), &alice, "text").await.status, StatusCode::OK);
    let transfer = json!({ "bucketId": any, "sourceKey": "t", "destinationKey": "t", "destinationBucket": images });
    for uri in ["/storage/v1/object/move", "/storage/v1/object/copy"] {
        let r = call(&h.app, Method::POST, uri, Some(&alice), transfer.clone()).await;
        assert_eq!(r.status, StatusCode::UNSUPPORTED_MEDIA_TYPE, "{uri}");
    }
}

#[tokio::test]
async fn public_buckets_serve_without_a_token() {
    let h = harness().await;
    let alice = user();
    let public = h.bucket(json!({ "public": true })).await;
    let private = h.bucket(json!({})).await;
    for bucket in [&public, &private] {
        assert_eq!(h.put_text(&object(bucket, "p.txt"), &alice, "hi").await.status, StatusCode::OK);
    }
    let r = h.get(&format!("/storage/v1/object/public/{public}/p.txt"), None).await;
    assert_eq!((r.status, r.bytes.as_slice()), (StatusCode::OK, b"hi".as_slice()));
    assert!(r.headers["cache-control"].to_str().unwrap().starts_with("public, "));
    let info = h.get(&format!("/storage/v1/object/info/public/{public}/p.txt"), None).await;
    assert_eq!(info.body["size"], 2);
    for uri in [
        format!("/storage/v1/object/public/{private}/p.txt"),
        format!("/storage/v1/object/info/public/{private}/p.txt"),
        format!("/storage/v1/object/public/{public}/missing"),
    ] {
        assert_eq!(h.get(&uri, None).await.status, StatusCode::NOT_FOUND, "{uri}");
    }
}

fn token_of(url: &str) -> &str {
    url.split_once("token=").unwrap().1
}

#[tokio::test]
async fn signed_urls_are_bound_and_expire() {
    let h = harness().await;
    let (bucket, alice) = (h.bucket(json!({})).await, user());
    for name in ["a.txt", "b.txt"] {
        assert_eq!(h.put_text(&object(&bucket, name), &alice, "signed").await.status, StatusCode::OK);
    }
    let sign = format!("/storage/v1/object/sign/{bucket}/a.txt");
    let r = call(&h.app, Method::POST, &sign, Some(&alice), json!({ "expiresIn": 60 })).await;
    let url = r.text("signedURL").to_owned();
    let token = token_of(&url);
    assert!(url.starts_with(&format!("/object/sign/{bucket}/a.txt?token=")));
    let r = h.get(&format!("/storage/v1{url}"), None).await;
    assert_eq!((r.status, r.bytes.as_slice()), (StatusCode::OK, b"signed".as_slice()));

    let mut tampered = token.to_owned();
    let last = tampered.pop().unwrap();
    tampered.insert(0, last);
    for uri in [
        format!("/storage/v1/object/sign/{bucket}/b.txt?token={token}"),
        format!("/storage/v1/object/sign/{bucket}/a.txt?token={tampered}"),
        format!("/storage/v1/object/sign/{bucket}/a.txt"),
        format!("/storage/v1/object/sign/{bucket}/a.txt?token={alice}"),
    ] {
        let r = h.get(&uri, None).await;
        assert_eq!((r.status, r.text("error")), (StatusCode::BAD_REQUEST, "InvalidSignature"), "{uri}");
    }
    // A download token neither uploads nor authenticates.
    let upload = format!("/storage/v1/object/upload/sign/{bucket}/a.txt?token={token}");
    let r = h.raw(Method::PUT, &upload, None, &[], "overwrite").await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert_eq!(h.get(&object(&bucket, "a.txt"), Some(token)).await.status, StatusCode::UNAUTHORIZED);

    let r = call(&h.app, Method::POST, &sign, Some(&alice), json!({ "expiresIn": 0 })).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    let r = call(&h.app, Method::POST, &sign, Some(&alice), json!({ "expiresIn": 1 })).await;
    let short = format!("/storage/v1{}", r.text("signedURL"));
    tokio::time::sleep(std::time::Duration::from_millis(2100)).await;
    assert_eq!(h.get(&short, None).await.status, StatusCode::BAD_REQUEST);

    let many = json!({ "expiresIn": 60, "paths": ["a.txt", "nope"] });
    let r = call(&h.app, Method::POST, &format!("/storage/v1/object/sign/{bucket}"), Some(&alice), many).await;
    assert!(r.body[0]["signedURL"].is_string() && r.body[0]["error"].is_null(), "{}", r.body);
    assert!(r.body[1]["signedURL"].is_null() && r.body[1]["error"].is_string(), "{}", r.body);
}

#[tokio::test]
async fn signed_upload_urls() {
    let h = harness().await;
    let (bucket, alice) = (h.bucket(json!({})).await, user());
    let sign = format!("/storage/v1/object/upload/sign/{bucket}/up.txt");
    let r = call(&h.app, Method::POST, &sign, Some(&key("anon")), Value::Null).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
    let r = call(&h.app, Method::POST, &sign, Some(&alice), Value::Null).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let url = format!("/storage/v1{}", r.text("url"));
    assert_eq!(r.text("token"), token_of(&url));

    let other = url.replace("up.txt", "other.txt");
    assert_eq!(h.raw(Method::PUT, &other, None, &[], "x").await.status, StatusCode::BAD_REQUEST);
    let r = h.raw(Method::PUT, &url, None, &[], "via url").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.text("Key"), format!("{bucket}/up.txt"));
    // The object belongs to whoever asked for the URL.
    assert_eq!(h.get(&object(&bucket, "up.txt"), Some(&alice)).await.bytes, b"via url");
    // Without upsert the URL cannot overwrite.
    assert_eq!(h.raw(Method::PUT, &url, None, &[], "again").await.status, StatusCode::CONFLICT);
    assert_eq!(h.files().len(), 1);

    let r = h.raw(Method::POST, &sign, Some(&alice), &[("x-upsert", "true")], Body::empty()).await;
    let url = format!("/storage/v1{}", r.text("url"));
    assert_eq!(h.raw(Method::PUT, &url, None, &[], "upserted").await.status, StatusCode::OK);
    assert_eq!(h.get(&object(&bucket, "up.txt"), Some(&alice)).await.bytes, b"upserted");
}

fn names(entries: &Value) -> Vec<&str> {
    entries.as_array().unwrap().iter().map(|e| e["name"].as_str().unwrap()).collect()
}

#[tokio::test]
async fn listing_shows_folders_searches_and_pages() {
    let h = harness().await;
    let (bucket, alice) = (h.bucket(json!({})).await, user());
    for name in ["b.txt", "a_1.txt", "ax1.txt", "dir/one", "dir/two", "dir/sub/three"] {
        assert_eq!(h.put_text(&object(&bucket, name), &alice, "x").await.status, StatusCode::OK);
    }
    let list = async |body: Value| {
        let r = call(&h.app, Method::POST, &format!("/storage/v1/object/list/{bucket}"), Some(&alice), body).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        r.body
    };
    let root = list(json!({ "prefix": "" })).await;
    assert_eq!(names(&root), ["dir", "a_1.txt", "ax1.txt", "b.txt"]);
    assert!(root[0]["id"].is_null() && root[1]["id"].is_string());
    assert_eq!(root[1]["metadata"]["size"], 1);
    assert_eq!(names(&list(json!({ "prefix": "dir" })).await), ["sub", "one", "two"]);
    // `_` is text, not a wildcard.
    assert_eq!(names(&list(json!({ "prefix": "", "search": "a_" })).await), ["a_1.txt"]);
    let body = json!({ "prefix": "", "limit": 2, "offset": 1, "sortBy": { "column": "name", "order": "desc" } });
    assert_eq!(names(&list(body).await), ["b.txt", "ax1.txt"]);
    let body = json!({ "prefix": "", "sortBy": { "column": "name; drop table storage.objects" } });
    let r = call(&h.app, Method::POST, &format!("/storage/v1/object/list/{bucket}"), Some(&alice), body).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);

    let uri = format!("/storage/v1/object/list-v2/{bucket}");
    let mut cursor = Value::Null;
    let (mut folders, mut objects) = (Vec::new(), Vec::new());
    loop {
        let body = json!({ "limit": 2, "with_delimiter": true, "cursor": cursor });
        let r = call(&h.app, Method::POST, &uri, Some(&alice), body).await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        folders.extend(names(&r.body["folders"]).into_iter().map(str::to_owned));
        objects.extend(names(&r.body["objects"]).into_iter().map(str::to_owned));
        if r.body["hasNext"] != true {
            break;
        }
        cursor = r.body["nextCursor"].clone();
    }
    assert_eq!(folders, ["dir/"]);
    assert_eq!(objects, ["a_1.txt", "ax1.txt", "b.txt"]);
}

#[tokio::test]
async fn move_copy_and_batch_delete() {
    let h = harness().await;
    let (bucket, alice) = (h.bucket(json!({})).await, user());
    let other = h.bucket(json!({})).await;
    assert_eq!(h.put_text(&object(&bucket, "src"), &alice, "body").await.status, StatusCode::OK);
    let transfer = |from: &str, to: &str| json!({ "bucketId": bucket, "sourceKey": from, "destinationKey": to, "destinationBucket": other });
    let post = async |uri: &str, body: Value| call(&h.app, Method::POST, uri, Some(&alice), body).await;
    let r = post("/storage/v1/object/copy", transfer("src", "copied")).await;
    assert_eq!(r.text("Key"), format!("{other}/copied"), "{}", r.body);
    let r = post("/storage/v1/object/copy", transfer("src", "copied")).await;
    assert_eq!(r.status, StatusCode::CONFLICT);
    assert_eq!(h.files().len(), 2);
    let r = post("/storage/v1/object/move", transfer("src", "moved")).await;
    assert_eq!(r.text("message"), "Successfully moved", "{}", r.body);
    assert_eq!(h.get(&object(&bucket, "src"), Some(&alice)).await.status, StatusCode::NOT_FOUND);
    for name in ["moved", "copied"] {
        assert_eq!(h.get(&object(&other, name), Some(&alice)).await.bytes, b"body");
    }
    let remove = json!({ "prefixes": ["moved", "copied", "ghost"] });
    let r = call(&h.app, Method::DELETE, &format!("/storage/v1/object/{other}"), Some(&alice), remove).await;
    assert_eq!(r.body.as_array().unwrap().len(), 2, "{}", r.body);
    assert!(h.files().is_empty());
}

#[tokio::test]
async fn rows_without_recorded_contents_cannot_be_transferred() {
    let h = harness().await;
    let (bucket, alice) = (h.bucket(json!({ "file_size_limit": 4 })).await, user());
    common::admin_client(&common::admin_url_for(DB))
        .await
        .execute(
            "insert into storage.objects (id, bucket_id, name, version) values ($1, $2, 'bare', $3)",
            &[&Uuid::new_v4(), &bucket, &Uuid::new_v4().to_string()],
        )
        .await
        .unwrap();
    let transfer = json!({ "bucketId": bucket, "sourceKey": "bare", "destinationKey": "other" });
    for uri in ["/storage/v1/object/move", "/storage/v1/object/copy"] {
        let r = h.admin(Method::POST, uri, transfer.clone()).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{uri} {}", r.body);
    }
    assert_eq!(h.get(&object(&bucket, "bare"), Some(&h.service)).await.status, StatusCode::NOT_FOUND);
    assert_eq!(h.get(&object(&bucket, "bare"), Some(&alice)).await.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn contents_without_a_recorded_etag_get_no_validator() {
    let h = harness().await;
    let bucket = h.bucket(json!({})).await;
    let (id, version) = (Uuid::new_v4(), Uuid::new_v4().to_string());
    let shard = h.root.path().join("objects").join(&id.to_string()[..2]);
    std::fs::create_dir_all(&shard).unwrap();
    std::fs::write(shard.join(format!("{id}.{version}")), "imported").unwrap();
    common::admin_client(&common::admin_url_for(DB))
        .await
        .execute(
            "insert into storage.objects (id, bucket_id, name, version) values ($1, $2, 'imported', $3)",
            &[&id, &bucket, &version],
        )
        .await
        .unwrap();
    let uri = object(&bucket, "imported");
    let r = h.raw(Method::GET, &uri, Some(&h.service), &[("if-none-match", "")], Body::empty()).await;
    assert_eq!((r.status, r.bytes.as_slice()), (StatusCode::OK, b"imported".as_slice()));
    assert!(!r.headers.contains_key("etag"));
}

#[tokio::test]
async fn bucket_management() {
    let h = harness().await;
    let alice = user();
    let bucket = h.bucket(json!({ "file_size_limit": "2KB", "allowed_mime_types": ["image/png"] })).await;
    let uri = format!("/storage/v1/bucket/{bucket}");
    let r = h.admin(Method::GET, &uri, Value::Null).await;
    assert_eq!(r.body["file_size_limit"], 2048);
    assert_eq!(r.body["public"], false);
    let r = h.admin(Method::POST, "/storage/v1/bucket", json!({ "id": bucket })).await;
    assert_eq!(r.status, StatusCode::CONFLICT);
    for id in ["public", "a/b", ".."] {
        let r = h.admin(Method::POST, "/storage/v1/bucket", json!({ "id": id })).await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{id}");
    }
    let r = h.admin(Method::PUT, &uri, json!({ "public": true, "file_size_limit": null })).await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let r = h.admin(Method::GET, &uri, Value::Null).await;
    assert_eq!(r.body["public"], true);
    assert!(r.body["file_size_limit"].is_null());
    assert_eq!(r.body["allowed_mime_types"], json!(["image/png"]));
    let r = h.admin(Method::GET, &format!("/storage/v1/bucket?search={bucket}&limit=1"), Value::Null).await;
    assert_eq!(r.body[0]["id"], bucket.as_str());

    // Without policies on buckets, users see and change nothing.
    assert_eq!(call(&h.app, Method::GET, "/storage/v1/bucket", Some(&alice), Value::Null).await.body, json!([]));
    let r = call(&h.app, Method::POST, "/storage/v1/bucket", Some(&alice), json!({ "id": "mine" })).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{}", r.body);
    for (method, uri) in [
        (Method::GET, uri.clone()),
        (Method::PUT, uri.clone()),
        (Method::DELETE, uri.clone()),
        (Method::POST, format!("{uri}/empty")),
    ] {
        let r = call(&h.app, method.clone(), &uri, Some(&alice), json!({ "public": false })).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{method} {uri}");
    }

    let file = object(&bucket, "f.png");
    let r = h.raw(Method::POST, &file, Some(&h.service), &[("content-type", "image/png")], "x").await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    let r = h.admin(Method::DELETE, &uri, Value::Null).await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{}", r.body);
    assert_eq!(h.admin(Method::POST, &format!("{uri}/empty"), Value::Null).await.status, StatusCode::OK);
    assert!(h.files().is_empty());
    assert_eq!(h.admin(Method::DELETE, &uri, Value::Null).await.status, StatusCode::OK);
    assert_eq!(h.admin(Method::GET, &uri, Value::Null).await.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn concurrent_creates_of_one_key_keep_exactly_one() {
    let h = harness().await;
    let (bucket, alice) = (h.bucket(json!({})).await, user());
    let uri = object(&bucket, "race");
    let post = || h.put_text(&uri, &alice, "content");
    let replies = tokio::join!(post(), post(), post(), post());
    let statuses = [replies.0.status, replies.1.status, replies.2.status, replies.3.status];
    assert_eq!(statuses.iter().filter(|s| **s == StatusCode::OK).count(), 1, "{statuses:?}");
    assert_eq!(statuses.iter().filter(|s| **s == StatusCode::CONFLICT).count(), 3, "{statuses:?}");
    assert_eq!(h.files().len(), 1);
}

#[tokio::test]
async fn reads_and_copies_survive_concurrent_replacement() {
    let h = harness().await;
    let (bucket, alice) = (h.bucket(json!({})).await, user());
    let uri = object(&bucket, "hot");
    assert_eq!(h.put_text(&uri, &alice, "version").await.status, StatusCode::OK);
    let writer = async {
        for _ in 0..60 {
            let r = h.raw(Method::PUT, &uri, Some(&alice), &[], "version").await;
            assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        }
    };
    let reader = async || {
        for _ in 0..60 {
            let r = h.get(&uri, Some(&alice)).await;
            assert_eq!((r.status, r.bytes.as_slice()), (StatusCode::OK, b"version".as_slice()), "{}", r.body);
        }
    };
    let copier = async {
        let body = json!({ "bucketId": bucket, "sourceKey": "hot", "destinationKey": "snapshot" });
        for _ in 0..30 {
            let mut req = request(Method::POST, "/storage/v1/object/copy", Some(&alice));
            req = req.header("x-upsert", "true");
            let r = send(&h.app, req.body(Body::from(body.to_string())).unwrap()).await;
            assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        }
    };
    tokio::join!(writer, reader(), reader(), copier);
    assert_eq!(h.files().len(), 2, "{:?}", h.files());
}

/// A writer holds the key's lock from before it commits until the old file may
/// go. Stand in for one, and check that readers wait and see the new version.
#[tokio::test]
async fn readers_wait_for_a_writer_of_the_same_key() {
    let h = harness().await;
    let (bucket, alice) = (h.bucket(json!({})).await, user());
    let uri = object(&bucket, "locked");
    assert_eq!(h.put_text(&uri, &alice, "old").await.status, StatusCode::OK);
    let old = std::path::PathBuf::from(&h.files()[0]);

    let url = common::admin_url_for(DB);
    let (mut writer, observer) = (common::admin_client(&url).await, common::admin_client(&url).await);
    let tx = writer.transaction().await.unwrap();
    let key = format!("{bucket}/locked");
    tx.execute("select pg_advisory_xact_lock(hashtextextended($1, 0))", &[&key]).await.unwrap();

    let copy = json!({ "bucketId": bucket, "sourceKey": "locked", "destinationKey": "snapshot" });
    let replace = async {
        support::wait_for_blocked(&observer, DB, 2).await;
        let version = Uuid::new_v4().to_string();
        std::fs::write(old.with_extension(&version), "new").unwrap();
        std::fs::remove_file(&old).unwrap();
        tx.execute("update storage.objects set version = $2 where bucket_id = $1", &[&bucket, &version]).await.unwrap();
        tx.commit().await.unwrap();
    };
    let (read, copied, ()) = tokio::join!(
        h.get(&uri, Some(&alice)),
        call(&h.app, Method::POST, "/storage/v1/object/copy", Some(&alice), copy),
        replace
    );
    assert_eq!((read.status, read.bytes.as_slice()), (StatusCode::OK, b"new".as_slice()), "{}", read.body);
    assert_eq!(copied.status, StatusCode::OK, "{}", copied.body);
    assert_eq!(h.get(&object(&bucket, "snapshot"), Some(&alice)).await.bytes, b"new");
}

#[tokio::test]
async fn out_of_scope_features_say_so() {
    let h = harness().await;
    for uri in ["/storage/v1/render/image/public/b/x.png", "/storage/v1/upload/resumable", "/storage/v1/s3/b"] {
        let r = h.get(uri, Some(&h.service)).await;
        assert_eq!((r.status, r.text("error")), (StatusCode::NOT_IMPLEMENTED, "not_implemented"), "{uri}");
    }
}

/// Relay to Postgres that loses the server's answer to the commit of an upload,
/// as a network failure would: the transaction commits, the client never knows.
async fn lossy_database() -> u16 {
    let admin: tokio_postgres::Config = common::admin_url().parse().unwrap();
    let port = admin.get_ports().first().copied().unwrap_or(5432);
    let host = admin.get_hosts()[0].clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((client, _)) = listener.accept().await {
            match &host {
                tokio_postgres::config::Host::Tcp(name) => {
                    let server = tokio::net::TcpStream::connect((name.as_str(), port)).await.unwrap();
                    tokio::spawn(relay(client, server));
                }
                tokio_postgres::config::Host::Unix(dir) => {
                    let socket = dir.join(format!(".s.PGSQL.{port}"));
                    let server = tokio::net::UnixStream::connect(socket).await.unwrap();
                    tokio::spawn(relay(client, server));
                }
            }
        }
    });
    local
}

async fn relay(mut client: tokio::net::TcpStream, mut server: impl AsyncRead + AsyncWrite + Unpin) {
    let contains = |haystack: &[u8], needle: &str| haystack.windows(needle.len()).any(|w| w == needle.as_bytes());
    let (mut up, mut down) = (vec![0; 64 * 1024], vec![0; 64 * 1024]);
    let mut writing_object = false;
    loop {
        tokio::select! {
            read = client.read(&mut up) => {
                let Ok(n @ 1..) = read else { return };
                let sent = &up[..n];
                writing_object |= contains(sent, "insert into storage.objects");
                writing_object &= !contains(sent, "ROLLBACK");
                let commit = writing_object && contains(sent, "COMMIT");
                if server.write_all(sent).await.is_err() {
                    return;
                }
                if commit {
                    // Wait for the server to finish, then hang up without telling.
                    let _answer = server.read(&mut down).await;
                    return;
                }
            }
            read = server.read(&mut down) => {
                let Ok(n @ 1..) = read else { return };
                if client.write_all(&down[..n]).await.is_err() {
                    return;
                }
            }
        }
    }
}

#[tokio::test]
async fn a_lost_commit_reply_never_deletes_a_committed_file() {
    let h = harness().await;
    let (bucket, alice) = (h.bucket(json!({})).await, user());
    let port = lossy_database().await;
    let admin = common::admin_url();
    let flaky = harness_with(|c| {
        c.database_url = c.database_url.replacen(&admin, &format!("host=127.0.0.1 port={port}"), 1);
    })
    .await;

    let uri = object(&bucket, "kept");
    let r = flaky.put_text(&uri, &alice, "precious").await;
    assert_eq!(r.status, StatusCode::INTERNAL_SERVER_ERROR, "the reply was not lost: {}", r.body);

    // The row did commit, so its contents must still be there.
    let version: String = common::admin_client(&common::admin_url_for(DB))
        .await
        .query_one("select version from storage.objects where bucket_id = $1", &[&bucket])
        .await
        .unwrap()
        .get(0);
    let stored = flaky.files();
    assert_eq!(stored.len(), 1, "{stored:?}");
    assert!(stored[0].ends_with(&version), "{stored:?}");
}
