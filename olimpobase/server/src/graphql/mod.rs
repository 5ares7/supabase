//! The GraphQL API (`/graphql/v1`), compatible with `pg_graphql`.
//!
//! Requests run in the same kind of transaction as REST ones, so roles, JWT
//! claims and Row Level Security apply unchanged. The schema a client sees is
//! built from what its role may use.

mod build;
mod catalog;
mod collect;
mod directive;
mod error;
mod execute;
mod filter;
mod input;
mod introspection;
mod naming;
mod node_id;
mod render;
mod request;
mod types;

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, PoisonError},
};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    routing::get,
};
use deadpool_postgres::Transaction;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use self::{catalog::Catalog, collect::Collector, error::GraphQlError, types::Schema};
use crate::{AppState, auth::AuthContext, db, error::ApiError, schema::SchemaCache};

/// What one role sees.
struct Model {
    catalog: Catalog,
    schema: Schema,
}

/// A model and the schema snapshot it was built under.
type Built = (Arc<SchemaCache>, Arc<Model>);

/// Models by role.
#[derive(Default)]
pub struct Cache(Mutex<HashMap<String, Built>>);

impl Cache {
    async fn model(
        &self,
        tx: &Transaction<'_>,
        role: &str,
        snapshot: Arc<SchemaCache>,
    ) -> Result<Arc<Model>, ApiError> {
        let cached = self.0.lock().unwrap_or_else(PoisonError::into_inner).get(role).cloned();
        if let Some((built_for, model)) = cached
            && Arc::ptr_eq(&built_for, &snapshot)
        {
            return Ok(model);
        }
        let catalog = Catalog::load(tx.client(), &snapshot.schemas).await?;
        let schema = build::schema(&catalog);
        let model = Arc::new(Model { catalog, schema });
        let mut models = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        models.insert(role.to_owned(), (snapshot, Arc::clone(&model)));
        Ok(model)
    }
}

#[derive(Deserialize)]
struct Body {
    query: Option<String>,
    variables: Option<Map<String, Value>>,
    #[serde(rename = "operationName")]
    operation_name: Option<String>,
}

#[derive(Deserialize)]
struct Parameters {
    query: Option<String>,
    variables: Option<String>,
    #[serde(rename = "operationName")]
    operation_name: Option<String>,
}

pub fn router(_state: &AppState) -> Router<AppState> {
    Router::new().route("/graphql/v1", get(get_request).post(post_request))
}

async fn post_request(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> Result<Json<Value>, ApiError> {
    let auth = state.verifier.authenticate(&headers)?;
    let body: Body = serde_json::from_slice(&body)
        .map_err(|_| ApiError::BadRequest("the body must be a JSON object with a query".into()))?;
    respond(&state, &auth, body, false).await
}

async fn get_request(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(parameters): Query<Parameters>,
) -> Result<Json<Value>, ApiError> {
    let auth = state.verifier.authenticate(&headers)?;
    let variables = match parameters.variables.as_deref().filter(|v| !v.is_empty()) {
        Some(text) => {
            serde_json::from_str(text).map_err(|_| ApiError::BadRequest("variables must be a JSON object".into()))?
        }
        None => None,
    };
    let body = Body { query: parameters.query, variables, operation_name: parameters.operation_name };
    respond(&state, &auth, body, true).await
}

async fn respond(state: &AppState, auth: &AuthContext, body: Body, get: bool) -> Result<Json<Value>, ApiError> {
    match run(state, auth, body, get).await {
        Ok(data) => Ok(Json(json!({ "data": data }))),
        Err(GraphQlError::Request(message)) => Ok(Json(json!({ "data": null, "errors": [{ "message": message }] }))),
        Err(GraphQlError::Server(err)) => Err(err),
    }
}

async fn run(state: &AppState, auth: &AuthContext, body: Body, get: bool) -> Result<Value, GraphQlError> {
    let Some(query) = body.query else { return error::fail("the request has no query") };
    let operation = request::parse(&query, body.operation_name.as_deref())?;
    let mutation = operation.is_mutation();
    if mutation && get {
        let status = StatusCode::METHOD_NOT_ALLOWED;
        return Err(GraphQlError::Server(ApiError::api(status, "OB405", "mutations must use POST")));
    }
    let mut client = state.pool.get().await.map_err(ApiError::from)?;
    let tx = db::begin(&mut client, auth, !mutation, state.config.statement_timeout).await?;
    let model = state.graphql.model(&tx, auth.role, state.schema()).await?;

    let variables = request::variables(&model.schema, &operation.definition, body.variables.unwrap_or_default())?;
    let root = if mutation { "Mutation" } else { "Query" };
    if model.schema.get(root).is_none() {
        return error::fail(format!("this role has no {root} fields"));
    }
    let mut collector = Collector::new(&model.schema, &operation.fragments, &variables);
    // Everything is validated before the first statement runs.
    let fields = collector.collect(root, &[&operation.definition.selection_set.node], 1)?;

    let mut data = Map::new();
    for field in &fields {
        data.insert(field.key.clone(), execute::root(&tx, &model, field).await?);
    }
    tx.commit().await?;
    Ok(Value::Object(data))
}
