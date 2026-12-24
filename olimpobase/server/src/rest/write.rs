//! Inserts, upserts, updates and deletes.

use std::collections::BTreeSet;

use axum::{
    body::Bytes,
    extract::{Path, RawQuery, State},
    http::{HeaderMap, Method, StatusCode},
    response::{IntoResponse, Response},
};
use serde_json::{Map, Value};

use super::{
    headers::{self, Count, Media, Prefer, Resolution},
    query::{self, Query},
    render::Renderer,
    respond,
};
use crate::{
    AppState,
    auth::AuthContext,
    db,
    error::ApiError,
    schema::{Relation, SchemaCache},
    sql::{Binds, qualified, quote_ident},
};

/// Rows with different column sets need their own statement so that the
/// missing ones take their default. This bounds how many there may be.
const MAX_GROUPS: usize = 500;

/// The request after authentication and validation of its target.
struct Target {
    auth: AuthContext,
    cache: std::sync::Arc<SchemaCache>,
    relation: std::sync::Arc<Relation>,
    query: Query,
    prefer: Prefer,
    media: Media,
}

impl Target {
    fn resolve(
        state: &AppState,
        method: &Method,
        headers: &HeaderMap,
        relation: &str,
        raw: Option<&str>,
    ) -> Result<Self, ApiError> {
        // Authenticate before doing any work on the request.
        let auth = state.verifier.authenticate(headers)?;
        let cache = state.schema();
        let schema = cache.profile(headers::profile(method, headers))?;
        let relation = std::sync::Arc::clone(cache.relation(schema, relation)?);
        let query = Query::parse(&query::pairs(raw))?;
        Ok(Self {
            auth,
            cache,
            relation,
            query,
            prefer: Prefer::from_headers(headers),
            media: Media::from_headers(headers),
        })
    }

    fn table(&self) -> String {
        qualified(&self.relation.schema, &self.relation.name)
    }

    fn known_column(&self, name: &str) -> Result<(), ApiError> {
        self.relation.column(name).map(|_| ()).ok_or_else(|| {
            ApiError::api(
                StatusCode::BAD_REQUEST,
                "PGRST204",
                format!("Could not find the '{name}' column of '{}' in the schema cache", self.relation.name),
            )
        })
    }

    /// Filters are mandatory on update and delete: a missing one is almost
    /// always a mistake that would touch every row.
    fn require_filters(&self, verb: &str) -> Result<(), ApiError> {
        let level = self.query.root();
        if level.conditions.is_empty() {
            return Err(body_error(format!("{verb} requires at least one filter")));
        }
        // Ignoring a limit would modify more rows than the caller asked for.
        if level.limit.is_some() || level.offset.is_some() {
            return Err(body_error(format!("limit and offset are not supported on {verb}")));
        }
        Ok(())
    }
}

fn body_error(message: impl Into<String>) -> ApiError {
    ApiError::api(StatusCode::BAD_REQUEST, "PGRST102", message)
}

fn parse_body(body: &Bytes) -> Result<Value, ApiError> {
    serde_json::from_slice(body).map_err(|e| body_error(format!("invalid JSON body: {e}")))
}

/// A data-modifying statement without its `returning` clause.
struct Statement {
    sql: String,
    /// How many times to run it: `default values` inserts one row each.
    times: usize,
}

/// Run `statements` in one transaction and render the response.
async fn execute(
    state: &AppState,
    target: &Target,
    mut renderer: Renderer<'_>,
    statements: Vec<Statement>,
    success: StatusCode,
) -> Result<Response, ApiError> {
    let mut client = state.pool.get().await?;
    let tx = db::begin(&mut client, &target.auth, false, state.config.statement_timeout).await?;
    let is_insert = success == StatusCode::CREATED;
    let exact = target.prefer.count != Count::None;

    if !target.prefer.representation {
        let mut affected: u64 = 0;
        let params = renderer.binds.as_sql();
        // Each statement only references its own parameters, so they are
        // prepared with exactly those.
        for statement in &statements {
            let (sql, used) = renumber(&statement.sql, &params);
            for _ in 0..statement.times {
                affected += tx.execute(&sql, &used).await?;
            }
        }
        tx.commit().await?;
        let affected = i64::try_from(affected).unwrap_or(i64::MAX);
        let status = if is_insert { success } else { StatusCode::NO_CONTENT };
        let returned = if is_insert { 0 } else { affected };
        let range = respond::content_range(0, returned, exact.then_some(affected));
        return Ok(respond::with_range(status.into_response(), &range));
    }

    renderer.check_levels()?;
    let relation = &target.relation;
    let returning = renderer.returning(relation, "_t0")?;
    let mut with: Vec<String> = statements
        .iter()
        .flat_map(|s| std::iter::repeat_n(&s.sql, s.times))
        .enumerate()
        .map(|(i, sql)| format!("_w{i} as ({sql} returning {returning})"))
        .collect();
    let union = (0..with.len()).map(|i| format!("select * from _w{i}")).collect::<Vec<_>>().join(" union all ");
    with.push(format!("_w as ({union})"));
    let projection = renderer.projection(relation, "_t0", &target.query.select, &[])?;
    let mut level = target.query.root();
    let order = renderer.order(relation, "_t0", &target.query.select, &[], &level.order)?;
    level.conditions.clear();
    let inner = renderer.filters(relation, "_t0", &[], &target.query.select, &[], &level)?;
    with.push(format!("_page as (select {} from _w as _t0{}{inner}{order})", projection.columns(), projection.joins));
    let sql = format!("with {} select {}", with.join(", "), respond::aggregate(target.media));
    let row = tx.query_one(&sql, &renderer.binds.as_sql()).await?;
    let (body, returned): (String, i64) = (row.get(0), row.get(1));
    // Returning early drops the transaction, which rolls the write back.
    respond::require_single(target.media, returned)?;
    tx.commit().await?;
    let range = respond::content_range(0, if is_insert { 0 } else { returned }, exact.then_some(returned));
    Ok(respond::with_range(respond::body(success, target.media, body), &range))
}

/// Rewrite the `$n` placeholders of one statement to `$1..`, returning the
/// parameters it uses. Only the renderer writes `$` into statements: values
/// are never inlined and quoted identifiers are skipped.
fn renumber<'a, T: ?Sized>(sql: &str, params: &[&'a T]) -> (String, Vec<&'a T>) {
    let mut out = String::with_capacity(sql.len());
    let mut used = Vec::new();
    let mut chars = sql.chars().peekable();
    let mut quoted = false;
    while let Some(ch) = chars.next() {
        out.push(ch);
        quoted ^= ch == '"';
        if ch != '$' || quoted {
            continue;
        }
        let mut number = 0;
        while let Some(digit) = chars.peek().and_then(|c| c.to_digit(10)) {
            number = number * 10 + digit as usize;
            chars.next();
        }
        match number.checked_sub(1).and_then(|i| params.get(i)) {
            Some(param) => {
                used.push(*param);
                out.push_str(&used.len().to_string());
            }
            None => out.push_str(&number.to_string()),
        }
    }
    (out, used)
}

/// Consecutive rows that set the same columns.
struct Group {
    columns: Vec<String>,
    rows: Vec<Value>,
}

fn group_rows(rows: Vec<Map<String, Value>>, columns: &[String], per_row: bool) -> Vec<Group> {
    let mut groups: Vec<Group> = Vec::new();
    for row in rows {
        let present: Vec<String> = columns.iter().filter(|c| !per_row || row.contains_key(*c)).cloned().collect();
        match groups.last_mut() {
            Some(group) if group.columns == present => group.rows.push(Value::Object(row)),
            _ => groups.push(Group { columns: present, rows: vec![Value::Object(row)] }),
        }
    }
    groups
}

/// The `on conflict` clause of an upsert.
fn conflict_clause(target: &Target, columns: &[String]) -> Result<String, ApiError> {
    let Some(resolution) = target.prefer.resolution else { return Ok(String::new()) };
    let conflict = target.query.on_conflict.as_ref().unwrap_or(&target.relation.primary_key);
    for name in conflict {
        target.known_column(name)?;
    }
    let list = conflict.iter().map(|c| quote_ident(c)).collect::<Vec<_>>().join(", ");
    Ok(match resolution {
        Resolution::Ignore if conflict.is_empty() => " on conflict do nothing".into(),
        Resolution::Ignore => format!(" on conflict ({list}) do nothing"),
        // Without a key there is nothing to merge on.
        Resolution::Merge if conflict.is_empty() => String::new(),
        Resolution::Merge if columns.is_empty() => format!(" on conflict ({list}) do nothing"),
        Resolution::Merge => {
            let set =
                columns.iter().map(|c| format!("{0} = excluded.{0}", quote_ident(c))).collect::<Vec<_>>().join(", ");
            format!(" on conflict ({list}) do update set {set}")
        }
    })
}

fn insert_statements(target: &Target, body: &Bytes, binds: &mut Binds) -> Result<Vec<Statement>, ApiError> {
    let rows = match parse_body(body)? {
        Value::Object(row) => vec![row],
        Value::Array(items) => items
            .into_iter()
            .map(|v| match v {
                Value::Object(row) => Ok(row),
                _ => Err(body_error("array items must be JSON objects")),
            })
            .collect::<Result<_, _>>()?,
        _ => return Err(body_error("body must be a JSON object or array of objects")),
    };
    let columns: Vec<String> = match &target.query.columns {
        Some(columns) => columns.iter().cloned().collect::<BTreeSet<_>>().into_iter().collect(),
        None => rows.iter().flat_map(Map::keys).cloned().collect::<BTreeSet<_>>().into_iter().collect(),
    };
    for column in &columns {
        target.known_column(column)?;
    }
    let groups = group_rows(rows, &columns, target.prefer.missing_default);
    if groups.len() > MAX_GROUPS {
        return Err(body_error("too many distinct column sets; send homogeneous objects"));
    }
    let table = target.table();
    let mut statements = Vec::with_capacity(groups.len());
    for group in groups {
        let conflict = conflict_clause(target, &group.columns)?;
        statements.push(if group.columns.is_empty() {
            Statement {
                sql: format!("insert into {table} as _t0 default values{conflict}"),
                times: group.rows.len().min(MAX_GROUPS),
            }
        } else {
            let list = group.columns.iter().map(|c| quote_ident(c)).collect::<Vec<_>>().join(", ");
            let rows = binds.text(Value::Array(group.rows).to_string());
            Statement {
                sql: format!(
                    "insert into {table} as _t0 ({list}) select {list} \
                     from json_populate_recordset(null::{table}, {rows}::json){conflict}"
                ),
                times: 1,
            }
        });
    }
    Ok(statements)
}

pub async fn insert(
    State(state): State<AppState>,
    Path(relation): Path<String>,
    RawQuery(raw): RawQuery,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let target = Target::resolve(&state, &Method::POST, &headers, &relation, raw.as_deref())?;
    if !target.query.root().conditions.is_empty() {
        return Err(body_error("filters are not allowed on insert"));
    }
    let mut renderer = Renderer::new(&target.cache, &target.query, state.config.max_rows);
    let statements = insert_statements(&target, &body, &mut renderer.binds)?;
    if statements.is_empty() {
        // An empty array inserts nothing.
        let response = if target.prefer.representation {
            respond::body(StatusCode::CREATED, target.media, "[]".into())
        } else {
            StatusCode::CREATED.into_response()
        };
        return Ok(respond::with_range(response, "*/*"));
    }
    execute(&state, &target, renderer, statements, StatusCode::CREATED).await
}

pub async fn update(
    State(state): State<AppState>,
    Path(relation): Path<String>,
    RawQuery(raw): RawQuery,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let target = Target::resolve(&state, &Method::PATCH, &headers, &relation, raw.as_deref())?;
    target.require_filters("update")?;
    let Value::Object(row) = parse_body(&body)? else { return Err(body_error("body must be a JSON object")) };
    if row.is_empty() {
        return Err(body_error("body must set at least one column"));
    }
    let mut columns = Vec::with_capacity(row.len());
    for name in row.keys() {
        target.known_column(name)?;
        columns.push(quote_ident(name));
    }
    let columns = columns.join(", ");
    let table = target.table();
    let mut renderer = Renderer::new(&target.cache, &target.query, state.config.max_rows);
    let json = renderer.binds.text(Value::Object(row).to_string());
    let filters = renderer.write_filters(&target.relation, "_t0")?;
    let sql = format!(
        "update {table} as _t0 set ({columns}) = \
         (select {columns} from json_populate_record(null::{table}, {json}::json)){filters}"
    );
    execute(&state, &target, renderer, vec![Statement { sql, times: 1 }], StatusCode::OK).await
}

pub async fn delete(
    State(state): State<AppState>,
    Path(relation): Path<String>,
    RawQuery(raw): RawQuery,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let target = Target::resolve(&state, &Method::DELETE, &headers, &relation, raw.as_deref())?;
    target.require_filters("delete")?;
    let mut renderer = Renderer::new(&target.cache, &target.query, state.config.max_rows);
    let filters = renderer.write_filters(&target.relation, "_t0")?;
    let sql = format!("delete from {} as _t0{filters}", target.table());
    execute(&state, &target, renderer, vec![Statement { sql, times: 1 }], StatusCode::OK).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renumbers_placeholders_per_statement() {
        let params = ["a", "b", "c"];
        let (sql, used) = renumber("x = $3 and \"col$1\" = $2", &params.each_ref().map(|p| *p));
        assert_eq!(sql, "x = $1 and \"col$1\" = $2");
        assert_eq!(used, ["c", "b"]);
    }

    #[test]
    fn groups_consecutive_rows_by_columns() {
        let rows: Vec<Map<String, Value>> = serde_json::from_str(r#"[{"a":1},{"a":2},{"b":1},{"a":3}]"#).unwrap();
        let columns = vec!["a".to_owned(), "b".to_owned()];
        assert_eq!(group_rows(rows.clone(), &columns, true).len(), 3);
        assert_eq!(group_rows(rows, &columns, false).len(), 1);
    }
}
