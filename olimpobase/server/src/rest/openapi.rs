//! A Swagger 2.0 description of the exposed schema, for tooling.

use axum::{Json, extract::State, http::HeaderMap, http::Method};
use serde_json::{Map, Value, json};

use super::headers;
use crate::{
    AppState,
    error::ApiError,
    schema::{Relation, SchemaCache},
};

fn json_type(sql_type: &str) -> &'static str {
    match sql_type {
        t if t.ends_with("[]") => "array",
        "smallint" | "integer" | "bigint" => "integer",
        "numeric" | "real" | "double precision" => "number",
        "boolean" => "boolean",
        "json" | "jsonb" => "object",
        _ => "string",
    }
}

fn definition(relation: &Relation) -> Value {
    let properties: Map<String, Value> = relation
        .columns
        .iter()
        .map(|c| (c.name.clone(), json!({ "type": json_type(&c.sql_type), "format": c.sql_type })))
        .collect();
    let required: Vec<&str> =
        relation.columns.iter().filter(|c| c.not_null && !c.has_default).map(|c| c.name.as_str()).collect();
    json!({ "type": "object", "properties": properties, "required": required })
}

fn describe(cache: &SchemaCache, schema: &str) -> Value {
    let mut paths = Map::new();
    let mut definitions = Map::new();
    let ok = json!({ "200": { "description": "OK" } });
    for relation in cache.relations.values().filter(|r| r.schema == schema) {
        let operations: Map<String, Value> = ["get", "post", "patch", "delete"]
            .into_iter()
            .map(|method| (method.to_owned(), json!({ "tags": [relation.name], "responses": ok })))
            .collect();
        paths.insert(format!("/{}", relation.name), Value::Object(operations));
        definitions.insert(relation.name.clone(), definition(relation));
    }
    for ((_, name), overloads) in cache.functions.iter().filter(|((s, _), _)| s == schema) {
        let parameters: Vec<Value> = overloads
            .iter()
            .flat_map(|f| &f.args)
            .map(
                |a| json!({ "name": a.name, "in": "body", "type": json_type(&a.sql_type), "required": !a.has_default }),
            )
            .collect();
        paths.insert(format!("/rpc/{name}"), json!({ "post": { "parameters": parameters, "responses": ok } }));
    }
    json!({
        "swagger": "2.0",
        "info": { "title": "Olimpobase REST API", "version": env!("CARGO_PKG_VERSION") },
        "basePath": "/rest/v1",
        "consumes": ["application/json"],
        "produces": ["application/json"],
        "paths": paths,
        "definitions": definitions,
    })
}

/// The description lists every relation, so only the backend may read it.
pub async fn root(State(state): State<AppState>, headers: HeaderMap) -> Result<Json<Value>, ApiError> {
    if !state.verifier.authenticate(&headers)?.is_service() {
        return Err(ApiError::Forbidden);
    }
    let cache = state.schema();
    let schema = cache.profile(headers::profile(&Method::GET, &headers))?;
    Ok(Json(describe(&cache, schema)))
}
