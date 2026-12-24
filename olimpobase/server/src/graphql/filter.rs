//! The `<Table>Filter` input as a SQL condition.
//!
//! An explicit `null` matches nothing: treating it as "no condition" would let
//! an empty variable widen an update or a delete.

use serde_json::{Map, Value};

use super::{
    catalog::{Kind, Scalar, Table},
    error::{GraphQlError, fail},
    node_id::NodeId,
    render::Renderer,
};
use crate::sql::quote_ident;

const NOTHING: &str = "false";

/// The conditions that all hold for `filter`; none for an empty one.
pub fn render(
    renderer: &mut Renderer<'_>,
    table: &Table,
    alias: &str,
    filter: &Map<String, Value>,
) -> Result<Vec<String>, GraphQlError> {
    let mut conditions = Vec::new();
    for (name, value) in filter {
        if value.is_null() {
            conditions.push(NOTHING.into());
            continue;
        }
        match name.as_str() {
            "and" | "or" => {
                let mut groups = Vec::new();
                for group in value.as_array().into_iter().flatten().filter_map(Value::as_object) {
                    let parts = render(renderer, table, alias, group)?;
                    groups.push(all_of(&parts));
                }
                if !groups.is_empty() {
                    conditions.push(format!("({})", groups.join(&format!(" {name} "))));
                }
            }
            "not" => {
                let parts = match value.as_object() {
                    Some(inner) => render(renderer, table, alias, inner)?,
                    None => Vec::new(),
                };
                if !parts.is_empty() {
                    // A comparison with a null column is unknown, not false.
                    conditions.push(format!("not {}", all_of(&parts)));
                }
            }
            "nodeId" => {
                if let Some(id) = value.get("eq") {
                    conditions.push(node_id(renderer, table, alias, id)?);
                }
            }
            field => {
                let Some(column) = table.columns.iter().find(|c| c.field == field && c.select) else {
                    return fail(format!("cannot filter on {field}"));
                };
                let left = format!("{alias}.{}", quote_ident(&column.name));
                for (operator, operand) in value.as_object().into_iter().flatten() {
                    conditions.push(operation(renderer, &column.kind, &left, operator, operand)?);
                }
            }
        }
    }
    Ok(conditions)
}

fn all_of(parts: &[String]) -> String {
    if parts.is_empty() { "true".into() } else { format!("({})", parts.join(" and ")) }
}

fn node_id(renderer: &mut Renderer<'_>, table: &Table, alias: &str, id: &Value) -> Result<String, GraphQlError> {
    let Some(id) = id.as_str() else { return Ok(NOTHING.into()) };
    let id = NodeId::decode(id)?;
    if (&id.schema, &id.table) != (&table.schema, &table.name) || id.key.len() != table.primary_key.len() {
        return Ok(NOTHING.into());
    }
    let parts: Vec<String> = table
        .primary_key
        .iter()
        .zip(id.key)
        .map(|(&c, value)| {
            let column = &table.columns[c];
            let value = renderer.binds.text(value);
            format!("{alias}.{} = {value}::{}", quote_ident(&column.name), column.kind.sql_type)
        })
        .collect();
    Ok(all_of(&parts))
}

fn operation(
    renderer: &mut Renderer<'_>,
    kind: &Kind,
    left: &str,
    operator: &str,
    operand: &Value,
) -> Result<String, GraphQlError> {
    if operand.is_null() {
        return Ok(NOTHING.into());
    }
    let comparison = match operator {
        "eq" => "=",
        "neq" => "<>",
        "gt" => ">",
        "gte" => ">=",
        "lt" => "<",
        "lte" => "<=",
        "contains" => "@>",
        "containedBy" => "<@",
        "overlaps" => "&&",
        "like" => "like",
        "ilike" => "ilike",
        "regex" => "~",
        "iregex" => "~*",
        "is" if operand == "NULL" => return Ok(format!("{left} is null")),
        "is" => return Ok(format!("{left} is not null")),
        "startsWith" => {
            let prefix = renderer.binds.text(renderer.text_of(kind, operand));
            return Ok(format!("starts_with({left}::text, {prefix})"));
        }
        "in" => {
            let items = operand.as_array().into_iter().flatten().filter(|v| !v.is_null());
            let values = items.map(|v| renderer.text_of(kind, v)).collect();
            return Ok(format!("{left} = any({}::{}[])", renderer.binds.array(values), kind.sql_type));
        }
        other => return fail(format!("unsupported filter operator {other}")),
    };
    // Patterns are matched against the text form of the column.
    if matches!(operator, "like" | "ilike" | "regex" | "iregex") {
        let pattern = renderer.binds.text(renderer.text_of(kind, operand));
        return Ok(format!("{left}::text {comparison} {pattern}"));
    }
    if kind.scalar == Scalar::Opaque {
        // Compared as text: an opaque type need not have an equality operator.
        let value = renderer.binds.text(renderer.text_of(kind, operand));
        return Ok(format!("{left}::text {comparison} {value}"));
    }
    Ok(format!("{left} {comparison} {}", renderer.value(kind, operand)))
}
