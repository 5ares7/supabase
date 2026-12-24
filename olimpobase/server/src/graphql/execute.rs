//! Running the root fields of one operation inside its transaction.

use deadpool_postgres::Transaction;
use serde_json::{Map, Value, json};

use super::{
    Model,
    catalog::{Function, Returns},
    collect::Selected,
    error::{GraphQlError, fail},
    filter, introspection,
    node_id::NodeId,
    render::{Renderer, Source, json_object},
    types::Resolve,
};
use crate::sql::{qualified, quote_ident};

#[derive(Clone, Copy, Debug)]
enum Change {
    Update,
    Delete,
}

async fn query_json(tx: &Transaction<'_>, renderer: &Renderer<'_>, sql: &str) -> Result<Value, GraphQlError> {
    let row = tx.query_opt(sql, &renderer.binds.as_sql()).await?;
    Ok(row.and_then(|r| r.get::<_, Option<Value>>(0)).unwrap_or(Value::Null))
}

pub async fn root(tx: &Transaction<'_>, model: &Model, selected: &Selected) -> Result<Value, GraphQlError> {
    let renderer = Renderer::new(&model.catalog);
    match selected.resolve {
        Resolve::Schema => Ok(introspection::schema(&model.schema, &selected.children)),
        Resolve::Type => {
            let name = selected.args.get("name").and_then(Value::as_str).unwrap_or_default();
            Ok(introspection::named_type(&model.schema, name, &selected.children))
        }
        Resolve::Collection(table) => collection(tx, renderer, table, selected).await,
        Resolve::Node => node(tx, renderer, selected).await,
        Resolve::Function(index) => function(tx, renderer, &model.catalog.functions[index], selected).await,
        Resolve::Insert(table) => insert(tx, renderer, table, selected).await,
        Resolve::Update(table) => change(tx, renderer, Change::Update, table, selected).await,
        Resolve::Delete(table) => change(tx, renderer, Change::Delete, table, selected).await,
        _ => Ok(json!(selected.type_name)),
    }
}

async fn collection(
    tx: &Transaction<'_>,
    mut renderer: Renderer<'_>,
    table: usize,
    selected: &Selected,
) -> Result<Value, GraphQlError> {
    let source = Source { table, from: renderer.table_name(table), parent: None };
    let sql = format!("select {}", renderer.connection(&source, &selected.args, &selected.children)?);
    query_json(tx, &renderer, &sql).await
}

async fn node(tx: &Transaction<'_>, mut renderer: Renderer<'_>, selected: &Selected) -> Result<Value, GraphQlError> {
    let id = selected.args.get("nodeId").and_then(Value::as_str).unwrap_or_default();
    let id = NodeId::decode(id)?;
    let catalog = renderer.catalog;
    let found = catalog.tables.iter().position(|t| (&t.schema, &t.name) == (&id.schema, &id.table));
    let Some(table) = found else { return fail("invalid nodeId") };
    let row = renderer.alias();
    let mut given = Map::new();
    given.insert("eq".into(), selected.args.get("nodeId").cloned().unwrap_or(Value::Null));
    let filter = Map::from_iter([("nodeId".to_owned(), Value::Object(given))]);
    let conditions = filter::render(&mut renderer, &catalog.tables[table], &row, &filter)?;
    // Without a selection there is nothing to build, only existence to report.
    let json = renderer.node(table, &row, &selected.children)?;
    let sql = format!("select {json} from {} as {row} where {}", renderer.table_name(table), conditions.join(" and "));
    query_json(tx, &renderer, &sql).await
}

fn call(renderer: &mut Renderer<'_>, function: &Function, args: &Map<String, Value>) -> String {
    let mut passed = Vec::new();
    for argument in &function.args {
        if let Some(value) = args.get(&argument.field) {
            let value = renderer.value(&argument.kind, value);
            passed.push(format!("{} := {value}", quote_ident(&argument.name)));
        }
    }
    format!("{}({})", qualified(&function.schema, &function.name), passed.join(", "))
}

async fn function(
    tx: &Transaction<'_>,
    mut renderer: Renderer<'_>,
    function: &Function,
    selected: &Selected,
) -> Result<Value, GraphQlError> {
    let call = call(&mut renderer, function, &selected.args);
    let sql = match &function.returns {
        Returns::Scalar(kind) if function.set => {
            let value = renderer.output(kind, "_v".into());
            format!("select coalesce(json_agg({value}), '[]'::json) from {call} as _v")
        }
        Returns::Scalar(kind) => {
            let value = renderer.output(kind, "_v".into());
            format!("select to_json({value}) from (select {call} as _v) as _f")
        }
        Returns::Row(table) if function.set => {
            // Materialized: a volatile function must run exactly once.
            let source = Source { table: *table, from: "_source".into(), parent: None };
            let page = renderer.connection(&source, &selected.args, &selected.children)?;
            format!("with _source as materialized (select * from {call}) select {page}")
        }
        Returns::Row(table) => {
            let row = renderer.alias();
            let json = renderer.node(*table, &row, &selected.children)?;
            format!("select {json} from {call} as {row} where not ({row} is null)")
        }
    };
    query_json(tx, &renderer, &sql).await
}

/// Run `statement`, which returns the changed rows, and build the response.
async fn respond(
    tx: &Transaction<'_>,
    mut renderer: Renderer<'_>,
    statement: String,
    table: usize,
    selected: &Selected,
) -> Result<(Value, i64), GraphQlError> {
    let mut fields = Vec::with_capacity(selected.children.len());
    for child in &selected.children {
        let sql = match child.name.as_str() {
            "affectedCount" => "(select count(*) from _changed)".to_owned(),
            "records" => {
                let row = renderer.alias();
                let node = renderer.node(table, &row, &child.children)?;
                format!("(select coalesce(json_agg({node}), '[]'::json) from _changed as {row})")
            }
            _ => renderer.binds.text(child.type_name.clone()),
        };
        fields.push((child.key.as_str(), sql));
    }
    let sql =
        format!("with _changed as ({statement}) select {}, (select count(*) from _changed)", json_object(&fields));
    let row = tx.query_one(&sql, &renderer.binds.as_sql()).await?;
    Ok((row.get::<_, Option<Value>>(0).unwrap_or(Value::Null), row.get(1)))
}

async fn insert(
    tx: &Transaction<'_>,
    mut renderer: Renderer<'_>,
    table: usize,
    selected: &Selected,
) -> Result<Value, GraphQlError> {
    let catalog = renderer.catalog;
    let target = &catalog.tables[table];
    let objects: Vec<&Map<String, Value>> = selected
        .args
        .get("objects")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .collect();
    if objects.is_empty() {
        return fail("objects cannot be empty");
    }
    let mut columns: Vec<usize> = (0..target.columns.len())
        .filter(|&c| objects.iter().any(|o| o.contains_key(&target.columns[c].field)))
        .collect();
    // Rows of defaults only still need one column to hang them on.
    if columns.is_empty() {
        columns.extend(target.primary_key.first());
    }
    let names: Vec<String> = columns.iter().map(|&c| quote_ident(&target.columns[c].name)).collect();
    let rows: Vec<String> = objects
        .iter()
        .map(|object| {
            let values: Vec<String> = columns
                .iter()
                .map(|&c| match object.get(&target.columns[c].field) {
                    Some(value) => renderer.value(&target.columns[c].kind, value),
                    None => "default".to_owned(),
                })
                .collect();
            format!("({})", values.join(", "))
        })
        .collect();
    let statement = format!(
        "insert into {} as _w ({}) values {} returning {}",
        renderer.table_name(table),
        names.join(", "),
        rows.join(", "),
        Renderer::readable(target, "_w"),
    );
    Ok(respond(tx, renderer, statement, table, selected).await?.0)
}

async fn change(
    tx: &Transaction<'_>,
    mut renderer: Renderer<'_>,
    change: Change,
    table: usize,
    selected: &Selected,
) -> Result<Value, GraphQlError> {
    let catalog = renderer.catalog;
    let target = &catalog.tables[table];
    let at_most = selected.args.get("atMost").and_then(Value::as_i64).unwrap_or(1);
    let name = renderer.table_name(table);
    let mut statement = match change {
        Change::Update => {
            let set = selected.args.get("set").and_then(Value::as_object);
            let mut assignments = Vec::new();
            for (field, value) in set.into_iter().flatten() {
                let Some(column) = target.columns.iter().find(|c| c.field == *field && c.update) else {
                    return fail(format!("cannot update {field}"));
                };
                let value = renderer.value(&column.kind, value);
                assignments.push(format!("{} = {value}", quote_ident(&column.name)));
            }
            if assignments.is_empty() {
                return fail("set cannot be empty");
            }
            format!("update {name} as _w set {}", assignments.join(", "))
        }
        _ => format!("delete from {name} as _w"),
    };
    if let Some(Value::Object(given)) = selected.args.get("filter") {
        let conditions = filter::render(&mut renderer, target, "_w", given)?;
        if !conditions.is_empty() {
            statement.push_str(&format!(" where {}", conditions.join(" and ")));
        }
    }
    statement.push_str(&format!(" returning {}", Renderer::readable(target, "_w")));
    let (response, affected) = respond(tx, renderer, statement, table, selected).await?;
    if affected > at_most {
        // The caller drops the transaction, which undoes the change.
        let verb = if matches!(change, Change::Update) { "update" } else { "delete" };
        return fail(format!("{verb} impacts too many records"));
    }
    Ok(response)
}
