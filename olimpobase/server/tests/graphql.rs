//! `/graphql/v1`: the shapes of `pg_graphql`, with the roles and policies of
//! the database deciding what is visible.

mod common;
mod support;

use axum::{
    Router,
    http::{Method, StatusCode},
};
use serde_json::{Value, json};
use support::{USER_A, USER_B, send, token, user};

const DB: &str = "ob_test_graphql";
const FIXTURES: &str = include_str!("graphql_fixtures.sql");

async fn app() -> Router {
    common::router(DB, FIXTURES, common::config(DB)).await
}

async fn request(app: &Router, token: &str, query: &str, variables: Value) -> Value {
    let body = Some(json!({"query": query, "variables": variables}));
    let reply = send(app, Method::POST, "/graphql/v1", token, &[], body).await;
    assert_eq!(reply.status, StatusCode::OK, "{query}: {}", reply.text);
    reply.body
}

/// The `data` of a request that must not fail.
async fn data(app: &Router, token: &str, query: &str) -> Value {
    let mut body = request(app, token, query, Value::Null).await;
    assert!(body.get("errors").is_none(), "{query}: {body}");
    body["data"].take()
}

async fn error(app: &Router, token: &str, query: &str) -> String {
    let body = request(app, token, query, Value::Null).await;
    assert_eq!(body["data"], Value::Null, "{query}: {body}");
    body["errors"][0]["message"].as_str().unwrap_or_else(|| panic!("{query}: no error in {body}")).to_owned()
}

fn service() -> String {
    token("service_role", None)
}

fn anon() -> String {
    token("anon", None)
}

/// The values of `field` in each edge of a connection.
fn column(connection: &Value, field: &str) -> Vec<Value> {
    connection["edges"].as_array().unwrap().iter().map(|e| e["node"][field].clone()).collect()
}

#[tokio::test]
async fn reads_scalars_relations_and_aliases_in_one_request() {
    let app = app().await;
    let query = r#"
        query {
          posts: postCollection(first: 2) {
            __typename
            totalCount
            edges { node {
              __typename title views price tags meta mood created_at
              author { name profile { bio } }
              titleRows { edges { node { original { title } } } }
            } }
          }
          authorCollection {
            edges { node { name postCollection(orderBy: [{title: DescNullsLast}]) { totalCount edges { node { title } } } } }
          }
        }"#;
    let found = data(&app, &service(), query).await;
    let first = &found["posts"]["edges"][0]["node"];
    assert_eq!(found["posts"]["__typename"], "postConnection");
    assert_eq!(found["posts"]["totalCount"], 4);
    assert_eq!(first["__typename"], "post");
    assert_eq!(first["views"], "9007199254740993");
    assert_eq!(first["price"], "1.50");
    assert_eq!(first["tags"], json!(["a", "b"]));
    assert_eq!(first["meta"], "{\"k\": 1}");
    assert_eq!(first["author"], json!({"name": "ana", "profile": {"bio": "writer"}}));
    assert_eq!(first["titleRows"]["edges"], json!([{"node": {"original": {"title": "alpha"}}}]));
    assert_eq!(found["posts"]["edges"][1]["node"]["mood"], "VERY_SAD");
    let authors = &found["authorCollection"]["edges"];
    assert_eq!(column(&authors[1]["node"]["postCollection"], "title"), [json!("gamma"), json!("delta")]);
    assert_eq!(authors[2]["node"]["postCollection"], json!({"totalCount": 0, "edges": []}));
    // Response keys keep the order of the request.
    let keys: Vec<&String> = first.as_object().unwrap().keys().take(3).collect();
    assert_eq!(keys, ["__typename", "title", "views"]);
}

#[tokio::test]
async fn filters_and_orders() {
    let app = app().await;
    let cases = [
        (r#"{rating: {eq: 3}}"#, "beta,delta"),
        (r#"{rating: {neq: 3}}"#, "alpha"),
        (r#"{rating: {gt: 3, lte: 5}}"#, "alpha"),
        (r#"{rating: {is: NULL}}"#, "gamma"),
        (r#"{rating: {is: NOT_NULL}, not: {rating: {gte: 4}}}"#, "beta,delta"),
        (r#"{id: {in: [1, 3]}}"#, "alpha,gamma"),
        (r#"{id: {in: []}}"#, ""),
        (r#"{title: {startsWith: "a"}}"#, "alpha"),
        (r#"{title: {like: "%lt%"}}"#, "delta"),
        (r#"{title: {ilike: "BE%"}}"#, "beta"),
        (r#"{title: {regex: "^g"}}"#, "gamma"),
        (r#"{title: {iregex: "^G"}}"#, "gamma"),
        (r#"{or: [{title: {eq: "alpha"}}, {title: {eq: "beta"}}]}"#, "alpha,beta"),
        (r#"{and: [{rating: {eq: 3}}, {views: {eq: "3"}}]}"#, "delta"),
        (r#"{tags: {contains: ["b"]}}"#, "alpha,beta"),
        (r#"{tags: {overlaps: ["c", "a"]}}"#, "alpha,delta"),
        (r#"{mood: {eq: VERY_SAD}}"#, "beta"),
        (r#"{created_at: {gt: "2027-01-01T00:00:00Z"}}"#, ""),
        (r#"{rating: {eq: null}}"#, ""),
        (r#"{and: [], or: [], not: {}}"#, "alpha,beta,gamma,delta"),
    ];
    for (filter, expected) in cases {
        let query = format!("{{ postCollection(filter: {filter}) {{ edges {{ node {{ title }} }} }} }}");
        let found = data(&app, &service(), &query).await;
        let titles: Vec<String> =
            column(&found["postCollection"], "title").iter().map(|t| t.as_str().unwrap().to_owned()).collect();
        assert_eq!(titles.join(","), expected, "{filter}");
    }
    let ordered = data(
        &app,
        &service(),
        "{ postCollection(orderBy: [{rating: AscNullsFirst}, {title: DescNullsLast}]) { edges { node { title } } } }",
    )
    .await;
    assert_eq!(column(&ordered["postCollection"], "title"), ["gamma", "delta", "beta", "alpha"].map(Value::from));
}

#[tokio::test]
async fn pages_forwards_and_backwards_with_ties_and_nulls() {
    let app = app().await;
    let page = async |arguments: String| {
        let query = format!(
            "{{ postCollection(orderBy: [{{rating: AscNullsLast}}], {arguments}) {{ \
             pageInfo {{ hasNextPage hasPreviousPage startCursor endCursor }} edges {{ cursor node {{ title }} }} }} }}"
        );
        data(&app, &service(), &query).await["postCollection"].take()
    };
    let flags = |p: &Value| (p["pageInfo"]["hasPreviousPage"] == true, p["pageInfo"]["hasNextPage"] == true);
    // One row at a time, through the tie and into the null.
    let mut seen = Vec::new();
    let mut after = String::new();
    loop {
        let found = page(format!("first: 1{after}")).await;
        seen.extend(column(&found, "title"));
        assert_eq!(flags(&found).0, seen.len() > 1);
        assert_eq!(found["pageInfo"]["startCursor"], found["edges"][0]["cursor"]);
        if !flags(&found).1 {
            break;
        }
        after = format!(", after: {}", found["pageInfo"]["endCursor"]);
    }
    let all = ["beta", "delta", "alpha", "gamma"].map(Value::from);
    assert_eq!(seen, all);

    let last = page("last: 3".into()).await;
    assert_eq!(column(&last, "title"), all[1..]);
    assert_eq!(flags(&last), (true, false));
    let before = page(format!("last: 3, before: {}", last["pageInfo"]["startCursor"])).await;
    assert_eq!(column(&before, "title"), all[..1]);
    assert_eq!(flags(&before), (false, true));
    let skipped = page("first: 2, offset: 2".into()).await;
    assert_eq!(column(&skipped, "title"), all[2..]);
    assert_eq!(flags(&skipped), (true, false));
    let none = page("first: 0".into()).await;
    assert_eq!(none["edges"], json!([]));
    assert_eq!(none["pageInfo"]["startCursor"], Value::Null);
    // `max_rows` caps the page.
    assert_eq!(column(&page("first: 100".into()).await, "title").len(), 4);

    for bad in ["first: -1", "first: 1, last: 1", "after: \"nonsense\"", "after: \"WzFd\""] {
        let query =
            format!("{{ postCollection(orderBy: [{{rating: AscNullsLast}}], {bad}) {{ edges {{ cursor }} }} }}");
        error(&app, &service(), &query).await;
    }
}

#[tokio::test]
async fn variables_fragments_and_directives() {
    let app = app().await;
    let query = r#"
        query Titles($n: Int = 1, $filter: postFilter, $with: Boolean!) {
          postCollection(first: $n, filter: $filter) { edges { node { ...Parts ... on post { rating @skip(if: $with) } } } }
        }
        query Other { authorCollection { edges { node { id } } } }
        fragment Parts on post { title author @include(if: $with) { name } }"#;
    let body = Some(json!({
        "query": query,
        "operationName": "Titles",
        "variables": {"filter": {"rating": {"eq": 3}}, "with": true},
    }));
    let reply = send(&app, Method::POST, "/graphql/v1", &service(), &[], body).await;
    assert_eq!(
        reply.body["data"]["postCollection"]["edges"],
        json!([{"node": {"title": "beta", "author": {"name": "ana"}}}]),
        "{}",
        reply.text
    );

    let cases = [
        ("query ($x: Int!) { postCollection(first: $x) { edges { cursor } } }", "$x is required"),
        ("{ postCollection(first: $x) { edges { cursor } } }", "not declared"),
        ("{ postCollection(first: \"1\") { edges { cursor } } }", "not a valid Int"),
        ("{ postCollection(nope: 1) { edges { cursor } } }", "unknown field"),
        ("{ postCollection { edges { node { nope } } } }", "Unknown field \"nope\""),
        ("{ postCollection { edges } }", "needs a selection"),
        ("{ postCollection { edges { cursor { a } } } }", "has no subfields"),
        ("{ a: postCollection { totalCount } a: authorCollection { edges { cursor } } }", "conflict"),
        ("{ ...A } fragment A on Query { ...B } fragment B on Query { ...A }", "includes itself"),
        ("subscription { x }", "Realtime"),
        ("{", "expected"),
    ];
    for (query, expected) in cases {
        let message = error(&app, &service(), query).await;
        assert!(message.contains(expected), "{query}: {message}");
    }
}

#[tokio::test]
async fn hostile_requests_are_bounded() {
    let app = app().await;
    let deep = format!(
        "{{ postCollection {{ edges {{ node {{ {} id {} }} }} }} }}",
        "author { postCollection { edges { node {".repeat(5),
        "} } } }".repeat(5)
    );
    assert!(error(&app, &service(), &deep).await.contains("deeper"));
    let wide: String = (0..5100).map(|i| format!("a{i}: __typename ")).collect();
    assert!(error(&app, &service(), &format!("{{ {wide} }}")).await.contains("too complex"));
    // Fragments that double at every step.
    let bomb: String = (0..30).map(|i| format!("fragment F{i} on Query {{ ...F{} ...F{} }} ", i + 1, i + 1)).collect();
    let bomb = format!("{{ ...F0 }} {bomb} fragment F30 on Query {{ __typename }}");
    assert!(error(&app, &service(), &bomb).await.contains("too complex"));
}

#[tokio::test]
async fn node_ids_identify_rows() {
    let app = app().await;
    let found = data(&app, &service(), "{ postCollection(first: 1) { edges { node { nodeId title } } } }").await;
    let id = found["postCollection"]["edges"][0]["node"]["nodeId"].as_str().unwrap().to_owned();
    let query = format!(
        "{{ node(nodeId: \"{id}\") {{ __typename nodeId ... on post {{ title }} ... on author {{ name }} }} \
         postCollection(filter: {{nodeId: {{eq: \"{id}\"}}}}) {{ edges {{ node {{ id }} }} }} }}"
    );
    let found = data(&app, &service(), &query).await;
    assert_eq!(found["node"], json!({"__typename": "post", "nodeId": id, "title": "alpha"}));
    assert_eq!(found["postCollection"]["edges"], json!([{"node": {"id": 1}}]));
    assert!(error(&app, &service(), "{ node(nodeId: \"xyz\") { nodeId } }").await.contains("invalid nodeId"));
}

#[tokio::test]
async fn row_level_security_and_privileges_shape_the_answer() {
    let app = app().await;
    let titles = async |token: String| {
        let found = data(&app, &token, "{ postCollection { totalCount edges { node { title } } } }").await;
        column(&found["postCollection"], "title")
    };
    assert_eq!(titles(user(USER_A)).await, ["alpha", "beta"].map(Value::from));
    assert_eq!(titles(user(USER_B)).await, ["gamma", "delta"].map(Value::from));
    // Related rows obey the policies too.
    let found =
        data(&app, &user(USER_B), "{ authorCollection { edges { node { postCollection { totalCount } } } } }").await;
    let counts: Vec<&Value> =
        found["authorCollection"]["edges"].as_array().unwrap().iter().map(|e| &e["node"]["postCollection"]).collect();
    assert_eq!(counts, [&json!({"totalCount": 0}), &json!({"totalCount": 2}), &json!({"totalCount": 0})]);

    // A column the role cannot read does not exist for it.
    let secret = "{ authorCollection { edges { node { secret } } } }";
    assert!(error(&app, &anon(), secret).await.contains("Unknown field \"secret\""));
    data(&app, &service(), secret).await;
    data(&app, &anon(), "{ authorCollection { edges { node { name } } } }").await;
    let filtered = "{ authorCollection(filter: {secret: {eq: \"s1\"}}) { edges { cursor } } }";
    assert!(error(&app, &anon(), filtered).await.contains("unknown field"));
    // Neither do mutations it was not granted, hidden functions or keyless tables.
    let insert = "mutation { insertIntoauthorCollection(objects: [{name: \"x\"}]) { affectedCount } }";
    error(&app, &anon(), insert).await;
    assert!(error(&app, &anon(), "{ hidden }").await.contains("Unknown field"));
    assert!(error(&app, &service(), "{ no_keyCollection { edges { cursor } } }").await.contains("Unknown field"));
    let reply =
        send(&app, Method::POST, "/graphql/v1", "not-a-token", &[], Some(json!({"query": "{ __typename }"}))).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn functions_become_fields() {
    let app = app().await;
    let found = data(
        &app,
        &service(),
        "{ add_numbers(a: 1) twelve: add_numbers(a: 1, b: 11) first_author { name } no_author { name } \
         posts_by_author(author: 1, first: 1, orderBy: [{title: DescNullsLast}]) { edges { node { title } } } }",
    )
    .await;
    assert_eq!(found["add_numbers"], 11);
    assert_eq!(found["twelve"], 12);
    assert_eq!(found["first_author"], json!({"name": "ana"}));
    assert_eq!(found["no_author"], Value::Null);
    assert_eq!(found["posts_by_author"]["edges"], json!([{"node": {"title": "beta"}}]));
    // Volatile functions are mutations.
    assert!(error(&app, &service(), "{ rename_author(target: 1, new_name: \"x\") { id } }").await.contains("Unknown"));
}

/// Writes use rows of their own so that the tests stay independent.
#[tokio::test]
async fn mutations_write_under_policies_and_limits() {
    let app = app().await;
    let token = user(USER_A);
    let count = async |title: &str| {
        let query = format!("{{ taskCollection(filter: {{title: {{like: \"{title}\"}}}}) {{ totalCount }} }}");
        data(&app, &service(), &query).await["taskCollection"]["totalCount"].as_i64().unwrap()
    };
    let insert = format!(
        "mutation {{ insertIntotaskCollection(objects: [\
           {{author_id: 3, owner: \"{USER_A}\", title: \"w1\", tags: [\"z\"], meta: \"{{\\\"a\\\": 2}}\", views: \"7\"}},\
           {{author_id: 3, owner: \"{USER_A}\", title: \"w2\", mood: VERY_SAD}}]) \
         {{ affectedCount records {{ title views mood meta author {{ name }} }} }} }}"
    );
    let found = data(&app, &token, &insert).await;
    let records = &found["insertIntotaskCollection"]["records"];
    assert_eq!(found["insertIntotaskCollection"]["affectedCount"], 2);
    assert_eq!(
        records[0],
        json!({"title": "w1", "views": "7", "mood": null, "meta": "{\"a\": 2}", "author": {"name": "eve"}})
    );
    assert_eq!(records[1]["views"], "0");
    assert_eq!(records[1]["mood"], "VERY_SAD");

    // The policy rejects rows for someone else.
    let stolen = format!(
        "mutation {{ insertIntotaskCollection(objects: [{{author_id: 3, owner: \"{USER_B}\", title: \"w3\"}}]) {{ affectedCount }} }}"
    );
    assert!(error(&app, &token, &stolen).await.contains("row-level security"));

    // More rows than atMost: nothing changes.
    let update =
        "mutation { updatetaskCollection(set: {title: \"w9\"}, filter: {title: {like: \"w_\"}}) { affectedCount } }";
    assert!(error(&app, &token, update).await.contains("too many records"));
    assert_eq!(count("w9").await, 0);
    let update = "mutation { updatetaskCollection(set: {rating: null, title: \"w9\"}, filter: {title: {eq: \"w1\"}}) { affectedCount records { title } } }";
    assert_eq!(data(&app, &token, update).await["updatetaskCollection"]["records"], json!([{"title": "w9"}]));

    // Another user's filter finds nothing; a null never widens a delete.
    let delete = "mutation { deleteFromtaskCollection(filter: {title: {like: \"w%\"}}, atMost: 10) { affectedCount } }";
    assert_eq!(data(&app, &user(USER_B), delete).await["deleteFromtaskCollection"]["affectedCount"], 0);
    let null = "mutation { deleteFromtaskCollection(filter: {title: {eq: null}}, atMost: 10) { affectedCount } }";
    assert_eq!(data(&app, &token, null).await["deleteFromtaskCollection"]["affectedCount"], 0);

    // One failing field undoes the whole request.
    let both = format!(
        "mutation {{ a: insertIntotaskCollection(objects: [{{author_id: 3, owner: \"{USER_A}\", title: \"w4\"}}]) {{ affectedCount }} \
                 b: insertIntotaskCollection(objects: [{{author_id: 999, owner: \"{USER_A}\", title: \"w5\"}}]) {{ affectedCount }} }}"
    );
    error(&app, &token, &both).await;
    assert_eq!(count("w4").await, 0);
    assert_eq!(data(&app, &token, delete).await["deleteFromtaskCollection"]["affectedCount"], 2);

    let renamed = data(&app, &service(), "mutation { rename_author(target: 3, new_name: \"eve\") { name } }").await;
    assert_eq!(renamed["rename_author"]["name"], "eve");

    // A mutation is refused over GET.
    let uri = "/graphql/v1?query=mutation%20%7B%20__typename%20%7D";
    assert_eq!(support::get(&app, uri, &service()).await.status, StatusCode::METHOD_NOT_ALLOWED);
    let uri = "/graphql/v1?query=query($n:Int){taskCollection(first:$n){totalCount}}&variables=%7B%22n%22:1%7D";
    let reply = support::get(&app, uri, &token).await;
    assert!(reply.body["data"]["taskCollection"]["totalCount"].is_i64(), "{}", reply.text);
}

#[tokio::test]
async fn names_graphql_cannot_express_do_not_break_the_schema() {
    let app = app().await;
    let found = data(&app, &service(), "{ oddCollection { edges { node { value } } } }").await;
    assert_eq!(found["oddCollection"]["edges"][0]["node"]["value"], "not a name");
    let found = data(&app, &service(), "{ __schema { types { name kind } } }").await;
    let names: Vec<&str> =
        found["__schema"]["types"].as_array().unwrap().iter().filter_map(|t| t["name"].as_str()).collect();
    assert!(!names.contains(&"spaced") && !names.contains(&"internal_state"), "{names:?}");
    assert_eq!(names.iter().filter(|n| **n == "Query").count(), 1);
    // Everything skipped by a directive leaves an empty object.
    let empty = "{ oddCollection { edges { node { id @skip(if: true) } } } }";
    assert_eq!(data(&app, &service(), empty).await["oddCollection"]["edges"], json!([{"node": {}}]));
}

/// The query GraphiQL and code generators send, verbatim from graphql-js.
#[tokio::test]
async fn standard_introspection_describes_what_the_role_sees() {
    let app = app().await;
    let query = include_str!("graphql_introspection.graphql");
    let found = data(&app, &service(), query).await;
    let types = found["__schema"]["types"].as_array().unwrap();
    let type_named = |name: &str| types.iter().find(|t| t["name"] == name);
    for name in ["post", "postConnection", "postFilter", "postOrderBy", "mood", "Node", "PageInfo", "__Type"] {
        assert!(type_named(name).is_some(), "{name}");
    }
    assert_eq!(type_named("mood").unwrap()["enumValues"][1]["name"], "VERY_SAD");
    let seen =
        data(&app, &anon(), "{ __type(name: \"author\") { fields { name } } missing: __type(name: \"x\") { name } }")
            .await;
    let names: Vec<&str> =
        seen["__type"]["fields"].as_array().unwrap().iter().filter_map(|f| f["name"].as_str()).collect();
    assert!(names.contains(&"name") && !names.contains(&"secret"), "{names:?}");
    assert_eq!(seen["missing"], Value::Null);
}

#[tokio::test]
async fn inflection_and_ddl_reload() {
    let state = common::state(DB, FIXTURES, common::config(DB)).await;
    olimpobase::rest::spawn_schema_listener(&state);
    let app = olimpobase::router(state);
    let admin = common::admin_client(&common::admin_url_for(DB)).await;
    admin
        .batch_execute(
            "create schema if not exists other; create table if not exists public.late_table (id int primary key); \
             grant select on public.late_table to service_role;",
        )
        .await
        .unwrap();
    let query = "{ late_tableCollection { edges { cursor } } }";
    let mut body = Value::Null;
    for _ in 0..100 {
        body = request(&app, &service(), query, Value::Null).await;
        if body.get("errors").is_none() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(body["data"], json!({"late_tableCollection": {"edges": []}}), "{body}");
}
