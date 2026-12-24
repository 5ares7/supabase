//! Calling functions through `/rest/v1/rpc/{function}`.

use std::{collections::BTreeSet, sync::Arc};

use axum::{
    body::Bytes,
    extract::{Path, RawQuery, State},
    http::{HeaderMap, Method, StatusCode},
    response::{IntoResponse, Response},
};
use serde_json::{Map, Value};

use super::{
    headers::{self, Format},
    query::{self, Query},
    read::{self, PageRequest, Source},
    render::{Binds, Renderer},
    respond::{self, Page},
};
use crate::{
    AppState,
    auth::AuthContext,
    db,
    error::ApiError,
    schema::{Function, Returns, SchemaCache},
    sql::{qualified, quote_ident},
};

const RESERVED: [&str; 6] = ["select", "order", "limit", "offset", "and", "or"];

/// How the arguments reach the function.
#[derive(Debug)]
enum Arguments {
    /// By name, from the keys of a JSON object.
    Named(Map<String, Value>),
    /// The whole body as the single unnamed parameter.
    Body(String),
}

fn matches(function: &Function, names: &BTreeSet<&str>) -> bool {
    names.iter().all(|n| function.args.iter().any(|a| a.name == *n))
        && function.args.iter().all(|a| a.has_default || a.variadic || names.contains(a.name.as_str()))
}

/// Pick the overload that accepts exactly the supplied argument names.
fn resolve<'a>(
    cache: &'a SchemaCache,
    schema: &str,
    name: &str,
    names: &BTreeSet<&str>,
    has_body: bool,
) -> Result<(&'a Function, bool), ApiError> {
    let overloads = cache.functions.get(&(schema.to_owned(), name.to_owned())).map_or(&[][..], Vec::as_slice);
    let mut found: Vec<&Function> = overloads.iter().filter(|f| matches(f, names)).collect();
    // Prefer the overload that needs no default to be filled in.
    if found.len() > 1 && found.iter().any(|f| f.args.len() == names.len()) {
        found.retain(|f| f.args.len() == names.len());
    }
    let not_found = || ApiError::Api {
        status: StatusCode::NOT_FOUND,
        code: "PGRST202",
        message: format!("Could not find the function {schema}.{name} with the given arguments in the schema cache"),
        details: (!names.is_empty())
            .then(|| format!("Searched for parameters: {}", names.iter().copied().collect::<Vec<_>>().join(", "))),
        hint: None,
    };
    match found.as_slice() {
        [function] => Ok((function, false)),
        [] => {
            let unnamed = overloads.iter().find(|f| {
                matches!(f.args.as_slice(), [a] if a.name.is_empty()
                    && matches!(a.sql_type.as_str(), "json" | "jsonb" | "text"))
            });
            unnamed.filter(|_| has_body).map(|f| (f, true)).ok_or_else(not_found)
        }
        _ => Err(ApiError::api(
            StatusCode::MULTIPLE_CHOICES,
            "PGRST203",
            format!("Could not choose the best candidate function for {schema}.{name}"),
        )),
    }
}

/// A `from` item that types the JSON arguments, and the call that reads them.
fn call(function: &Function, arguments: Arguments, binds: &mut Binds) -> (Option<String>, String) {
    let name = qualified(&function.schema, &function.name);
    let values = match arguments {
        Arguments::Body(body) => {
            let sql_type = function.args.first().map_or("json", |a| a.sql_type.as_str());
            return (None, format!("{name}({}::{sql_type})", binds.text(body)));
        }
        Arguments::Named(values) => values,
    };
    let mut definitions = Vec::new();
    let mut passed = Vec::new();
    for argument in &function.args {
        let column = quote_ident(&argument.name);
        let keyword = if argument.variadic { "variadic " } else { "" };
        if values.contains_key(&argument.name) {
            definitions.push(format!("{column} {}", argument.sql_type));
            passed.push(format!("{keyword}{column} := _a.{column}"));
        } else if argument.variadic && !argument.has_default {
            passed.push(format!("{keyword}{column} := '{{}}'::{}", argument.sql_type));
        }
    }
    let call = format!("{name}({})", passed.join(", "));
    if definitions.is_empty() {
        return (None, call);
    }
    let json = binds.text(Value::Object(values).to_string());
    (Some(format!("json_to_record({json}::json) as _a({})", definitions.join(", "))), call)
}

/// Arguments sent in the query string are strings; let Postgres parse them,
/// except where JSON itself must be parsed here.
fn query_arguments(function: &Function, pairs: &[(String, String)]) -> Map<String, Value> {
    let mut values = Map::new();
    for argument in &function.args {
        let mut given = pairs.iter().filter(|(k, _)| *k == argument.name).map(|(_, v)| v);
        let Some(first) = given.next() else { continue };
        let parse = |v: &String| match argument.sql_type.as_str() {
            "json" | "jsonb" => serde_json::from_str(v).unwrap_or_else(|_| Value::String(v.clone())),
            _ => Value::String(v.clone()),
        };
        let rest: Vec<Value> = given.map(parse).collect();
        let value = if argument.variadic && (!rest.is_empty() || !first.starts_with('{')) {
            Value::Array(std::iter::once(parse(first)).chain(rest).collect())
        } else {
            parse(first)
        };
        values.insert(argument.name.clone(), value);
    }
    values
}

pub async fn get(
    State(state): State<AppState>,
    Path(function): Path<String>,
    RawQuery(raw): RawQuery,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let auth = state.verifier.authenticate(&headers)?;
    let cache = state.schema();
    let schema = cache.profile(headers::profile(&Method::GET, &headers))?;
    let pairs = query::pairs(raw.as_deref());
    let overloads = cache.functions.get(&(schema.to_owned(), function.clone()));
    let is_argument = |key: &str| {
        !RESERVED.contains(&key) && overloads.is_some_and(|f| f.iter().any(|f| f.args.iter().any(|a| a.name == key)))
    };
    let names: BTreeSet<&str> = pairs.iter().map(|p| p.0.as_str()).filter(|k| is_argument(k)).collect();
    let (target, _) = resolve(&cache, schema, &function, &names, false)?;
    if target.volatile {
        return Err(ApiError::api(
            StatusCode::METHOD_NOT_ALLOWED,
            "PGRST101",
            "volatile functions must be called with POST",
        ));
    }
    let arguments = query_arguments(target, &pairs);
    let query = Query::parse(pairs.iter().filter(|p| !names.contains(p.0.as_str())))?;
    let invocation =
        Invocation { auth, function: target, arguments: Arguments::Named(arguments), query, read_only: true };
    invoke(&state, &cache, &headers, invocation).await
}

pub async fn post(
    State(state): State<AppState>,
    Path(function): Path<String>,
    RawQuery(raw): RawQuery,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let auth = state.verifier.authenticate(&headers)?;
    let cache = state.schema();
    let schema = cache.profile(headers::profile(&Method::POST, &headers))?;
    let invalid = |m: String| ApiError::api(StatusCode::BAD_REQUEST, "PGRST102", m);
    let value: Value = if body.is_empty() {
        Value::Object(Map::new())
    } else {
        serde_json::from_slice(&body).map_err(|e| invalid(format!("invalid JSON body: {e}")))?
    };
    let names: BTreeSet<&str> = value.as_object().map(|o| o.keys().map(String::as_str).collect()).unwrap_or_default();
    // A non-object body can only feed the single unnamed parameter.
    let (target, whole_body) = resolve(&cache, schema, &function, &names, !body.is_empty())?;
    let arguments = if whole_body {
        Arguments::Body(value.to_string())
    } else {
        let Value::Object(values) = value else { return Err(invalid("body must be a JSON object".into())) };
        Arguments::Named(values)
    };
    let query = Query::parse(&query::pairs(raw.as_deref()))?;
    let invocation = Invocation { auth, function: target, arguments, query, read_only: !target.volatile };
    invoke(&state, &cache, &headers, invocation).await
}

/// One resolved call, ready to run.
struct Invocation<'a> {
    auth: AuthContext,
    function: &'a Function,
    arguments: Arguments,
    query: Query,
    read_only: bool,
}

async fn invoke(
    state: &AppState,
    cache: &SchemaCache,
    headers: &HeaderMap,
    invocation: Invocation<'_>,
) -> Result<Response, ApiError> {
    let Invocation { auth, function, arguments, ref query, read_only } = invocation;
    let mut renderer = Renderer::new(cache, query, state.config.max_rows);
    let request = PageRequest::new(headers, query, state.config.max_rows);
    let (arguments, call) = call(function, arguments, &mut renderer.binds);
    let mut client = state.pool.get().await?;
    let tx = db::begin(&mut client, &auth, read_only, state.config.statement_timeout).await?;

    let response = match &function.returns {
        Returns::Void => {
            let from = arguments.map(|a| format!(" from {a}")).unwrap_or_default();
            tx.execute(&format!("select {call}{from}"), &renderer.binds.as_sql()).await?;
            StatusCode::NO_CONTENT.into_response()
        }
        Returns::Scalar => {
            let has_modifiers = !query.levels.is_empty()
                && query.levels.values().any(|l| !l.conditions.is_empty() || !l.order.is_empty());
            if has_modifiers {
                return Err(ApiError::api(
                    StatusCode::BAD_REQUEST,
                    "PGRST100",
                    "filters and ordering require a function that returns rows",
                ));
            }
            let from = arguments.map(|a| format!(" from {a}")).unwrap_or_default();
            let paging = if function.returns_set {
                format!(" limit {} offset {}", request.limit, request.offset)
            } else {
                String::new()
            };
            let aggregate = if function.returns_set {
                "coalesce(json_agg(_s._v), '[]'::json)::text"
            } else {
                "coalesce((json_agg(_s._v)->0)::text, 'null')"
            };
            let sql = format!("select {aggregate}, count(*) from (select {call} as _v{from}{paging}) as _s");
            let row = tx.query_one(&sql, &renderer.binds.as_sql()).await?;
            let media = headers::Media { format: Format::Array, ..request.media };
            let range = respond::content_range(request.offset, row.get(1), None);
            respond::with_range(respond::body(StatusCode::OK, media, row.get(0)), &range)
        }
        Returns::Row(relation) => {
            let relation = Arc::clone(relation);
            let from = arguments.map(|a| format!("{a}, lateral ")).unwrap_or_default();
            // Materialized so a count never runs the function a second time.
            let source = Source {
                relation: &relation,
                from: "_rpc".into(),
                with: vec![format!("_rpc as materialized (select _f.* from {from}{call} as _f)")],
                estimable: false,
            };
            if function.returns_set {
                let page = read::fetch(&tx, renderer, source, request).await?;
                respond::page(request.media, page, request.offset)?
            } else {
                // A single row is an object whatever `Accept` says.
                let request =
                    PageRequest { media: headers::Media { format: Format::Object, ..request.media }, ..request };
                let page: Page = read::fetch(&tx, renderer, source, request).await?;
                respond::body(StatusCode::OK, request.media, page.body)
            }
        }
    };
    tx.commit().await?;
    Ok(response)
}
