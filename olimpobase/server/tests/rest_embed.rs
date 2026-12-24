//! Resource embedding, the filter grammar and the response formats.

mod common;
mod support;

use axum::{
    Router,
    http::{Method, StatusCode},
};
use serde_json::{Value, json};
use support::{USER_A, USER_B, get, rows, send, token, user};

const DB: &str = "ob_test_embed";

async fn app() -> Router {
    common::router(DB, include_str!("embed_fixtures.sql"), common::config(DB)).await
}

fn service() -> String {
    token("service_role", None)
}

fn anon() -> String {
    token("anon", None)
}

#[tokio::test]
async fn embeds_in_every_direction_and_nested() {
    let app = app().await;
    let body = rows(
        &app,
        "/rest/v1/books?select=title,writer:authors!author_id(name,profiles(bio)),chapters(title),genres(name)\
         &id=eq.10&chapters.order=id.desc&genres.order=id",
        &anon(),
    )
    .await;
    assert_eq!(
        body,
        json!([{
            "title": "Alpha",
            "writer": { "name": "Ana", "profiles": { "bio": "writes" } },
            "chapters": [{ "title": "two" }, { "title": "one" }],
            "genres": [{ "name": "drama" }, { "name": "humor" }],
        }])
    );
    // The column itself can name a many-to-one relationship.
    let body = rows(&app, "/rest/v1/books?select=editor_id(name)&id=in.(10,11)&order=id", &anon()).await;
    assert_eq!(body, json!([{ "editor_id": { "name": "Bo" } }, { "editor_id": null }]));
    // Self reference: the hint gives children, the column gives the parent.
    let body = rows(
        &app,
        "/rest/v1/comments?select=body,replies:comments!parent_id(body),parent:parent_id(body)&order=id&limit=2\
         &replies.order=id",
        &anon(),
    )
    .await;
    assert_eq!(body[0]["replies"], json!([{ "body": "child" }, { "body": "child2" }]));
    assert_eq!(body[1]["parent"], json!({ "body": "root" }));
}

#[tokio::test]
async fn inner_joins_embed_filters_and_spread() {
    let app = app().await;
    // A filter on an embed narrows the embedded rows, not the parents.
    let body = rows(&app, "/rest/v1/books?select=id,chapters(title)&chapters.title=eq.one&order=id", &anon()).await;
    assert_eq!(body.as_array().unwrap().len(), 3);
    assert_eq!(body[0]["chapters"], json!([{ "title": "one" }]));
    assert_eq!(body[1]["chapters"], json!([]));
    // With !inner it narrows the parents too.
    let body = rows(&app, "/rest/v1/books?select=id,chapters!inner()&chapters.title=eq.one", &anon()).await;
    assert_eq!(body, json!([{ "id": 10 }]));
    let body = rows(
        &app,
        "/rest/v1/authors?select=name,books!books_author_id_fkey!inner(title,genres!inner(name))\
         &books.genres.name=eq.drama",
        &anon(),
    )
    .await;
    assert_eq!(body, json!([{ "name": "Ana", "books": [{ "title": "Alpha", "genres": [{ "name": "drama" }] }] }]));
    let body = rows(&app, "/rest/v1/authors?select=name,profiles(bio)&profiles=is.null", &anon()).await;
    assert_eq!(body, json!([{ "name": "Cy", "profiles": null }]));
    let body = rows(&app, "/rest/v1/authors?select=name,...profiles(bio)&order=id", &anon()).await;
    assert_eq!(body[0], json!({ "name": "Ana", "bio": "writes" }));
    assert_eq!(body[2], json!({ "name": "Cy", "bio": null }));
    let body = rows(
        &app,
        "/rest/v1/books?select=id,chapters(title)&id=eq.10&chapters.or=(id.eq.101,title.eq.zzz)&chapters.limit=1",
        &anon(),
    )
    .await;
    assert_eq!(body[0]["chapters"], json!([{ "title": "two" }]));
}

#[tokio::test]
async fn relationship_errors() {
    let app = app().await;
    let reply = get(&app, "/rest/v1/books?select=authors(name)", &anon()).await;
    assert_eq!(reply.status, StatusCode::MULTIPLE_CHOICES);
    assert_eq!(reply.body["code"], "PGRST201");
    assert!(reply.body["details"].as_str().unwrap().contains("books_editor_id_fkey"));
    let reply = get(&app, "/rest/v1/books?select=lonely(*)", &anon()).await;
    assert_eq!((reply.status, &reply.body["code"]), (StatusCode::BAD_REQUEST, &json!("PGRST200")));
    let reply = get(&app, "/rest/v1/books?select=nothing(*)", &anon()).await;
    assert_eq!(reply.body["code"], "PGRST200");
    let reply = get(&app, "/rest/v1/books?select=id&chapters.id=eq.1", &anon()).await;
    assert_eq!(reply.body["code"], "PGRST108");
    let reply = get(&app, "/rest/v1/authors?select=...books!author_id(title)", &anon()).await;
    assert_eq!(reply.body["code"], "PGRST119");
}

#[tokio::test]
async fn embeds_respect_row_level_security() {
    let app = app().await;
    let uri = "/rest/v1/authors?id=eq.1&select=name,secrets(secret)";
    assert_eq!(rows(&app, uri, &user(USER_A)).await[0]["secrets"], json!([{ "secret": "a-secret" }]));
    assert_eq!(rows(&app, uri, &user(USER_B)).await[0]["secrets"], json!([{ "secret": "b-secret" }]));
    // An inner filter cannot be used to probe rows that are not visible.
    let probe = "/rest/v1/authors?select=name,secrets!inner()&secrets.secret=eq.a-secret";
    assert_eq!(rows(&app, probe, &user(USER_B)).await, json!([]));
    assert_eq!(rows(&app, probe, &user(USER_A)).await, json!([{ "name": "Ana" }]));
    // anon has SELECT but no policy.
    assert_eq!(rows(&app, uri, &anon()).await[0]["secrets"], json!([]));
}

#[tokio::test]
async fn extended_operators_json_paths_and_logic() {
    let app = app().await;
    let ids = async |query: &str| -> Vec<i64> {
        let body = rows(&app, &format!("/rest/v1/books?select=id&order=id&{query}"), &anon()).await;
        body.as_array().unwrap().iter().map(|r| r["id"].as_i64().unwrap()).collect()
    };
    assert_eq!(ids("tags=cs.{sci}").await, [10]);
    assert_eq!(ids("tags=cd.{poetry,x}").await, [11, 12]);
    assert_eq!(ids("tags=ov.{fi,poetry}").await, [10, 11]);
    assert_eq!(ids("span=sl.[10,11)").await, [10]);
    assert_eq!(ids("span=sr.[5,6)").await, [11]);
    assert_eq!(ids("span=adj.[5,10)").await, [10, 11]);
    assert_eq!(ids("span=nxl.[10,12)").await, [11]);
    assert_eq!(ids("span=nxr.[1,5)").await, [10]);
    assert_eq!(ids("title=fts(simple).alpha").await, [10]);
    assert_eq!(ids("title=plfts.gamma%20draft").await, [12]);
    assert_eq!(ids("title=wfts(english).beta%20or%20alpha").await, [10, 11]);
    assert_eq!(ids("title=match.^Al").await, [10]);
    assert_eq!(ids("title=imatch.^beta$").await, [11]);
    assert_eq!(ids("editor_id=isdistinct.2").await, [11, 12]);
    assert_eq!(ids("title=like(any).{Al*,Be*}").await, [10, 11]);
    assert_eq!(ids("title=like(all).{*a*,B*}").await, [11]);
    assert_eq!(ids("id=eq(any).{10,12}").await, [10, 12]);
    assert_eq!(ids("info->pages=gt.50").await, [10]);
    assert_eq!(ids("info->>pages=eq.30").await, [11]);
    assert_eq!(ids("or=(id.eq.10,and(title.eq.\"Gamma%20(draft),%20\\\"v2\\\"\",editor_id.eq.1))").await, [10, 12]);
    assert_eq!(ids("not.or=(id.eq.10,id.eq.11)").await, [12]);
    assert_eq!(ids("and=(id.gt.10,not.or(id.eq.12))").await, [11]);
    assert_eq!(ids("id=not.in.(10,11)").await, [12]);
    // A quote inside an unquoted value, as `postgrest-js` sends it.
    assert_eq!(ids("title=in.(5\" pipe,Beta)").await, [11]);
    assert_eq!(ids("or=(title.eq.5\" pipe,id.eq.10)").await, [10]);

    let body = rows(
        &app,
        "/rest/v1/authors?id=eq.1&select=n:name,meta->city->>name,first:meta->langs->>0,key:id::text",
        &anon(),
    )
    .await;
    assert_eq!(body, json!([{ "n": "Ana", "name": "Lima", "first": "es", "key": "1" }]));
}

#[tokio::test]
async fn hostile_input_stays_data() {
    let app = app().await;
    for uri in [
        "/rest/v1/books?select=id&info->>x'%29%3Bdrop%20table%20books%3B--=eq.1",
        "/rest/v1/books?select=a%22%3Bdrop%20table%20books%3B--:id&limit=1",
        "/rest/v1/books?title=fts(english'%29%3B--).x",
        "/rest/v1/books?select=id&order=id%3Bdrop%20table%20books",
        "/rest/v1/books?select=id::regclass",
        "/rest/v1/books%22%3Bdrop?select=id",
    ] {
        let reply = get(&app, uri, &anon()).await;
        assert_ne!(reply.status, StatusCode::INTERNAL_SERVER_ERROR, "{uri}: {}", reply.text);
    }
    assert_eq!(rows(&app, "/rest/v1/books?select=id", &anon()).await.as_array().unwrap().len(), 3);
    let deep = format!("/rest/v1/comments?select={}body{}", "comments!parent_id(".repeat(9), ")".repeat(9));
    assert_eq!(get(&app, &deep, &anon()).await.status, StatusCode::BAD_REQUEST);
    let many = format!("/rest/v1/books?{}", "id=eq.1&".repeat(200));
    assert_eq!(get(&app, &many, &anon()).await.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn counts_ranges_single_objects_and_csv() {
    let app = app().await;
    let count = async |preference: &str, uri: &str| {
        send(&app, Method::GET, uri, &anon(), &[("prefer", preference)], None).await
    };
    let reply = count("count=exact", "/rest/v1/books?select=id&order=id&limit=1").await;
    assert_eq!(reply.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(reply.headers["content-range"], "0-0/3");
    let reply = count("count=exact", "/rest/v1/books?select=id&offset=5").await;
    assert_eq!((reply.status, &reply.body["code"]), (StatusCode::RANGE_NOT_SATISFIABLE, &json!("PGRST103")));
    let reply = count("count=exact", "/rest/v1/books?select=id,chapters!inner()").await;
    assert_eq!((reply.status, reply.headers["content-range"].to_str().unwrap()), (StatusCode::OK, "0-1/2"));
    for preference in ["count=planned", "count=estimated"] {
        let reply = count(preference, "/rest/v1/books?select=id&id=gt.0").await;
        assert!(reply.status.is_success(), "{preference}: {}", reply.text);
        assert!(!reply.headers["content-range"].to_str().unwrap().ends_with('*'));
    }
    let reply = send(&app, Method::GET, "/rest/v1/books?order=id", &anon(), &[("range", "1-1")], None).await;
    assert_eq!(reply.body[0]["id"], 11);
    assert_eq!(reply.headers["content-range"], "1-1/*");
    let reply = count("count=exact", "/rest/v1/books").await;
    assert_eq!(reply.status, StatusCode::OK);
    let reply = send(&app, Method::HEAD, "/rest/v1/books", &anon(), &[("prefer", "count=exact")], None).await;
    assert_eq!((reply.status, reply.text.as_str()), (StatusCode::OK, ""));
    assert_eq!(reply.headers["content-range"], "0-2/3");

    let object = [("accept", "application/vnd.pgrst.object+json")];
    let reply = send(&app, Method::GET, "/rest/v1/books?select=title&id=eq.10", &anon(), &object, None).await;
    assert_eq!(reply.body, json!({ "title": "Alpha" }));
    for (uri, rows) in [("/rest/v1/books?id=eq.999", 0), ("/rest/v1/books", 3)] {
        let reply = send(&app, Method::GET, uri, &anon(), &object, None).await;
        assert_eq!((reply.status, &reply.body["code"]), (StatusCode::NOT_ACCEPTABLE, &json!("PGRST116")));
        assert_eq!(reply.body["details"], format!("The result contains {rows} rows"));
    }

    let csv = [("accept", "text/csv")];
    let reply = send(&app, Method::GET, "/rest/v1/books?select=id,title,editor_id&order=id", &anon(), &csv, None).await;
    assert_eq!(reply.headers["content-type"], "text/csv; charset=utf-8");
    assert_eq!(reply.text, "id,title,editor_id\n10,Alpha,2\n11,Beta,\n12,\"Gamma (draft), \"\"v2\"\"\",1");
    let reply = send(&app, Method::GET, "/rest/v1/books?id=eq.999", &anon(), &csv, None).await;
    assert_eq!((reply.status, reply.text.as_str()), (StatusCode::OK, ""));
}

#[tokio::test]
async fn writes_return_embeds_upsert_and_roll_back() {
    let app = app().await;
    let admin = service();
    let representation = ("prefer", "return=representation");

    let reply = send(
        &app,
        Method::POST,
        "/rest/v1/genres?select=id,name,books(id)",
        &admin,
        &[representation],
        Some(json!({ "id": 50, "name": "new" })),
    )
    .await;
    assert_eq!(reply.status, StatusCode::CREATED, "{}", reply.text);
    assert_eq!(reply.body, json!([{ "id": 50, "name": "new", "books": [] }]));

    // Minimal by default: no body.
    let reply =
        send(&app, Method::POST, "/rest/v1/genres", &admin, &[], Some(json!({ "id": 51, "name": "quiet" }))).await;
    assert_eq!((reply.status, reply.text.as_str()), (StatusCode::CREATED, ""));

    let upsert = async |resolution: &str, body: Value| {
        let prefer = format!("return=representation,resolution={resolution}-duplicates");
        send(&app, Method::POST, "/rest/v1/genres?select=id,name", &admin, &[("prefer", &prefer)], Some(body)).await
    };
    let reply = upsert("merge", json!([{ "id": 50, "name": "merged" }, { "id": 52, "name": "added" }])).await;
    assert_eq!(reply.body, json!([{ "id": 50, "name": "merged" }, { "id": 52, "name": "added" }]), "{}", reply.text);
    let reply = upsert("ignore", json!([{ "id": 50, "name": "ignored" }])).await;
    assert_eq!(reply.body, json!([]));
    let reply = send(
        &app,
        Method::POST,
        "/rest/v1/genres?on_conflict=nope",
        &admin,
        &[("prefer", "resolution=merge-duplicates")],
        Some(json!({ "id": 1, "name": "x" })),
    )
    .await;
    assert_eq!(reply.body["code"], "PGRST204");

    // Mixed column sets: missing=default fills the gap with the default.
    let columns = "/rest/v1/notes?select=id,tags&columns=\"id\",\"title\",\"tags\"";
    let body = json!([{ "id": 60, "title": "t", "tags": ["x"] }, { "id": 61, "title": "u" }]);
    let reply =
        send(&app, Method::POST, columns, &admin, &[("prefer", "return=representation,missing=default")], Some(body))
            .await;
    assert_eq!(reply.body, json!([{ "id": 60, "tags": ["x"] }, { "id": 61, "tags": [] }]), "{}", reply.text);
    let body = json!([{ "id": 62, "title": "v" }]);
    let reply = send(&app, Method::POST, columns, &admin, &[representation], Some(body)).await;
    assert_eq!(reply.body["code"], "23502", "without it a missing column is null");

    // A single-object write that touches two rows is rolled back.
    let object = ("accept", "application/vnd.pgrst.object+json");
    let reply = send(
        &app,
        Method::PATCH,
        "/rest/v1/chapters?book_id=eq.10",
        &admin,
        &[representation, object],
        Some(json!({ "title": "changed" })),
    )
    .await;
    assert_eq!(reply.status, StatusCode::NOT_ACCEPTABLE, "{}", reply.text);
    assert_eq!(rows(&app, "/rest/v1/chapters?title=eq.changed", &admin).await, json!([]));
    let reply = send(
        &app,
        Method::PATCH,
        "/rest/v1/chapters?id=eq.102&select=title,books(title)",
        &admin,
        &[representation, object],
        Some(json!({ "title": "renamed" })),
    )
    .await;
    assert_eq!(reply.body, json!({ "title": "renamed", "books": { "title": "Beta" } }));

    let reply = send(&app, Method::DELETE, "/rest/v1/genres?id=gte.50&limit=1", &admin, &[], None).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    let reply =
        send(&app, Method::DELETE, "/rest/v1/genres?id=gte.50", &admin, &[("prefer", "count=exact")], None).await;
    assert_eq!(reply.status, StatusCode::NO_CONTENT);
    assert_eq!(reply.headers["content-range"], "0-2/3");
    let reply = send(&app, Method::DELETE, "/rest/v1/genres?or=()", &admin, &[], None).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn openapi_is_for_the_service_role_and_profiles_are_checked() {
    let app = app().await;
    let reply = get(&app, "/rest/v1/", &anon()).await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    let spec = rows(&app, "/rest/v1/", &service()).await;
    assert_eq!(spec["swagger"], "2.0");
    assert_eq!(spec["definitions"]["books"]["properties"]["id"]["type"], "integer");
    assert!(spec["paths"]["/authors"]["get"].is_object());

    for (method, header) in [(Method::GET, "accept-profile"), (Method::DELETE, "content-profile")] {
        let reply = send(&app, method, "/rest/v1/books?id=eq.1", &service(), &[(header, "auth")], None).await;
        assert_eq!((reply.status, &reply.body["code"]), (StatusCode::NOT_ACCEPTABLE, &json!("PGRST106")));
    }
    let reply = send(&app, Method::GET, "/rest/v1/books", &anon(), &[("accept-profile", "public")], None).await;
    assert_eq!(reply.status, StatusCode::OK);
    let reply = get(&app, "/rest/v1/nope", &anon()).await;
    assert_eq!((reply.status, &reply.body["code"]), (StatusCode::NOT_FOUND, &json!("PGRST205")));
}
