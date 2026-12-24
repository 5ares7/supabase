//! Embedding through views and computed relationships, computed fields,
//! ordering by a related column.

mod common;
mod support;

use axum::{Router, http::StatusCode};
use serde_json::json;
use support::{get, rows, token};

const DB: &str = "ob_test_rest_gaps";

async fn app() -> Router {
    common::router(DB, include_str!("gaps_fixtures.sql"), common::config(DB)).await
}

fn anon() -> String {
    token("anon", None)
}

#[tokio::test]
async fn views_inherit_the_foreign_keys_of_their_base_tables() {
    let app = app().await;
    // The view renames the key column, and a view of the view renames it again.
    for view in ["film_list", "film_titles"] {
        let uri = format!("/rest/v1/{view}?select=people(first_name)&who=eq.2");
        assert_eq!(rows(&app, &uri, &anon()).await, json!([{ "people": { "first_name": "Bela" } }]));
    }
    // From the referenced side, both table and view targets work.
    let body = rows(&app, "/rest/v1/people?select=first_name,film_list(title)&id=eq.1", &anon()).await;
    assert_eq!(body, json!([{ "first_name": "Agnes", "film_list": [{ "title": "Cleo" }] }]));
    let body = rows(&app, "/rest/v1/directors?select=film_titles(name)&id=eq.1", &anon()).await;
    assert_eq!(body, json!([{ "film_titles": [{ "name": "Cleo" }] }]));
    // Views over a schema that is not exposed still relate to each other.
    let body = rows(&app, "/rest/v1/lots?select=id,studios(name)", &anon()).await;
    assert_eq!(body, json!([{ "id": 10, "studios": { "name": "North" } }]));

    // A view without the key column has no relationship, nor has a union.
    for view in ["untied", "all_films"] {
        let reply = get(&app, &format!("/rest/v1/{view}?select=people(id)"), &anon()).await;
        assert_eq!((reply.status, reply.body["code"].as_str()), (StatusCode::BAD_REQUEST, Some("PGRST200")), "{view}");
    }
}

#[tokio::test]
async fn computed_relationships_embed_and_override() {
    let app = app().await;
    let body =
        rows(&app, "/rest/v1/films?select=title,premieres(location)&id=in.(1,3)&order=id&premieres.order=id", &anon())
            .await;
    assert_eq!(
        body,
        json!([
            { "title": "Cleo", "premieres": [{ "location": "Cannes" }, { "location": "Berlin" }] },
            { "title": "Jeanne", "premieres": [] },
        ])
    );
    // `rows 1` makes it to-one.
    let body = rows(&app, "/rest/v1/premieres?select=film(title)&id=eq.3", &anon()).await;
    assert_eq!(body, json!([{ "film": { "title": "Satantango" } }]));
    // The function wins over the foreign key of the same name.
    let body = rows(&app, "/rest/v1/films?select=id,directors(first_name)&id=in.(1,2)&order=id", &anon()).await;
    assert_eq!(body, json!([{ "id": 1, "directors": { "first_name": "Agnes" } }, { "id": 2, "directors": null }]));
    // Nested, filtered and required.
    let body = rows(
        &app,
        "/rest/v1/films?select=title,premieres!inner(location,film(year))&premieres.location=eq.Venice",
        &anon(),
    )
    .await;
    assert_eq!(
        body,
        json!([{ "title": "Satantango", "premieres": [{ "location": "Venice", "film": { "year": 1994 } }] }])
    );
}

#[tokio::test]
async fn computed_fields_are_selected_filtered_and_ordered() {
    let app = app().await;
    let body =
        rows(&app, "/rest/v1/directors?select=full_name,id&full_name=ilike.*ar*&order=full_name.desc", &anon()).await;
    assert_eq!(body, json!([{ "full_name": "Bela Tarr", "id": 2 }, { "full_name": "Agnes Varda", "id": 1 }]));
    // Not part of `*`, and usable inside an embed with a cast.
    let body = rows(&app, "/rest/v1/films?select=*,directors(full_name)&id=eq.1", &anon()).await;
    assert_eq!(body[0]["directors"], json!({ "full_name": "Agnes Varda" }));
    assert_eq!(body[0].get("age_of"), None);
    let body = rows(&app, "/rest/v1/films?select=age:age_of::text&id=eq.1", &anon()).await;
    assert_eq!(body, json!([{ "age": "68" }]));
    // A function of one table is not a column of another.
    let reply = get(&app, "/rest/v1/films?select=full_name", &anon()).await;
    assert_eq!((reply.status, reply.body["code"].as_str()), (StatusCode::BAD_REQUEST, Some("42703")));
}

#[tokio::test]
async fn the_top_level_is_ordered_by_a_to_one_column() {
    let app = app().await;
    let body =
        rows(&app, "/rest/v1/film_list?select=title,people(last_name)&order=people(last_name).desc.nullslast", &anon())
            .await;
    let titles: Vec<&str> = body.as_array().unwrap().iter().filter_map(|r| r["title"].as_str()).collect();
    assert_eq!(titles, ["Cleo", "Satantango", "Jeanne", "Unknown"]);
    // The order sees what the embed shows: a filtered out row counts as null.
    let body = rows(
        &app,
        "/rest/v1/film_list?select=title,who:people(first_name)&who.first_name=neq.Agnes&order=who(first_name).asc.nullsfirst,film_id",
        &anon(),
    )
    .await;
    let titles: Vec<&str> = body.as_array().unwrap().iter().filter_map(|r| r["title"].as_str()).collect();
    assert_eq!(titles, ["Cleo", "Unknown", "Satantango", "Jeanne"]);
    // Ordering inside an embed by its own to-one column.
    let body = rows(
        &app,
        "/rest/v1/people?select=film_list(title,people(first_name))&film_list.order=people(first_name)&id=eq.1",
        &anon(),
    )
    .await;
    assert_eq!(body[0]["film_list"][0]["title"], "Cleo");

    for (uri, code) in [
        ("/rest/v1/films?select=title,premieres(location)&order=premieres(location)", "PGRST118"),
        ("/rest/v1/films?select=title&order=directors(last_name)", "PGRST108"),
        ("/rest/v1/films?select=title,directors(id)&order=directors(nope)", "42703"),
        ("/rest/v1/films?select=title,directors(id)&order=directors(last_name);drop", "PGRST100"),
    ] {
        let reply = get(&app, uri, &anon()).await;
        assert_eq!((reply.status, reply.body["code"].as_str()), (StatusCode::BAD_REQUEST, Some(code)), "{uri}");
    }
}
