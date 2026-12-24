//! Coercing literals and variables to the types the schema declares, as the
//! GraphQL specification describes.

use async_graphql_value::{Name, Value as Literal};
use serde_json::{Map, Value};
use std::collections::HashSet;

use super::{
    error::{GraphQlError, fail},
    types::{InputDef, Schema, TypeDef, TypeRef},
};

/// The variables of the running operation.
#[derive(Debug, Default)]
pub struct Variables {
    pub declared: HashSet<String>,
    /// Coerced values of those that were given or have a default.
    pub values: Map<String, Value>,
}

/// A literal as JSON. `None` when it is a variable that was not given, which
/// is different from an explicit null.
fn literal(value: &Literal, variables: &Variables) -> Result<Option<Value>, GraphQlError> {
    Ok(Some(match value {
        Literal::Variable(name) => {
            // A misspelled variable would silently drop a filter.
            if !variables.declared.contains(name.as_str()) {
                return fail(format!("variable ${name} is not declared by the operation"));
            }
            return Ok(variables.values.get(name.as_str()).cloned());
        }
        Literal::Null => Value::Null,
        Literal::Number(number) => Value::Number(number.clone()),
        Literal::String(text) => Value::String(text.clone()),
        Literal::Boolean(flag) => Value::Bool(*flag),
        Literal::Enum(name) => Value::String(name.to_string()),
        Literal::Binary(_) => return fail("binary literals are not supported"),
        Literal::List(items) => {
            let items = items.iter().map(|i| Ok(literal(i, variables)?.unwrap_or(Value::Null)));
            Value::Array(items.collect::<Result<_, GraphQlError>>()?)
        }
        Literal::Object(fields) => {
            let mut object = Map::new();
            for (name, value) in fields {
                if let Some(value) = literal(value, variables)? {
                    object.insert(name.to_string(), value);
                }
            }
            Value::Object(object)
        }
    }))
}

/// Coerce `value` to `ty`; `what` names it in the error.
pub fn coerce(schema: &Schema, ty: &TypeRef, value: Value, what: &str) -> Result<Value, GraphQlError> {
    match ty {
        TypeRef::NonNull(inner) => match value {
            Value::Null => fail(format!("{what} cannot be null")),
            value => coerce(schema, inner, value, what),
        },
        _ if value.is_null() => Ok(Value::Null),
        TypeRef::List(inner) => {
            let items = match value {
                Value::Array(items) => items,
                // A single value stands for a list of one.
                single => vec![single],
            };
            let items = items.into_iter().map(|i| coerce(schema, inner, i, what));
            Ok(Value::Array(items.collect::<Result<_, _>>()?))
        }
        TypeRef::Named(name) => match schema.get(name) {
            Some(TypeDef::Input { fields }) => match value {
                Value::Object(given) => object(schema, fields, given, what).map(Value::Object),
                _ => fail(format!("{what} must be an object of type {name}")),
            },
            Some(TypeDef::Enum { values }) => match value.as_str() {
                Some(text) if values.iter().any(|v| v == text) => Ok(value),
                _ => fail(format!("{what} is not a value of {name}")),
            },
            Some(TypeDef::Scalar) => scalar(name, value, what),
            _ => fail(format!("unknown input type {name}")),
        },
    }
}

fn scalar(name: &str, value: Value, what: &str) -> Result<Value, GraphQlError> {
    let ok = match name {
        "Int" => value.as_i64().is_some_and(|n| i32::try_from(n).is_ok()),
        "Float" => value.is_number(),
        "Boolean" => value.is_boolean(),
        "ID" => value.is_string() || value.is_i64(),
        // Exact numbers travel as strings; plain numbers are accepted too.
        "BigInt" | "BigFloat" => value.is_string() || value.is_number(),
        // A JSON document may be given as a string holding it, or literally.
        "JSON" | "Opaque" => true,
        _ => value.is_string(),
    };
    if ok { Ok(value) } else { fail(format!("{what} is not a valid {name}")) }
}

fn object(
    schema: &Schema,
    definitions: &[InputDef],
    mut given: Map<String, Value>,
    what: &str,
) -> Result<Map<String, Value>, GraphQlError> {
    if let Some(unknown) = given.keys().find(|k| !definitions.iter().any(|d| d.name == **k)) {
        return fail(format!("unknown field \"{unknown}\" in {what}"));
    }
    let names: Vec<String> = given.keys().cloned().collect();
    let mut out = Map::new();
    // The order the client wrote matters for `orderBy`.
    for name in names {
        let Some(definition) = definitions.iter().find(|d| d.name == name) else { continue };
        let value = given.remove(&name).unwrap_or(Value::Null);
        out.insert(name.clone(), coerce(schema, &definition.ty, value, &format!("{what}.{name}"))?);
    }
    for definition in definitions.iter().filter(|d| !out.contains_key(&d.name)).collect::<Vec<_>>() {
        match &definition.default {
            Some((_, value)) => {
                out.insert(definition.name.clone(), value.clone());
            }
            None if matches!(definition.ty, TypeRef::NonNull(_)) => {
                return fail(format!("{what}.{} is required", definition.name));
            }
            None => {}
        }
    }
    Ok(out)
}

/// The arguments of a field or directive.
pub fn arguments(
    schema: &Schema,
    definitions: &[InputDef],
    given: &[(async_graphql_parser::Positioned<Name>, async_graphql_parser::Positioned<Literal>)],
    variables: &Variables,
    field: &str,
) -> Result<Map<String, Value>, GraphQlError> {
    let mut values = Map::new();
    for (name, value) in given {
        if let Some(value) = literal(&value.node, variables)? {
            if values.insert(name.node.to_string(), value).is_some() {
                return fail(format!("argument \"{}\" of {field} is repeated", name.node));
            }
        } else if !definitions.iter().any(|d| d.name == name.node.as_str()) {
            return fail(format!("unknown argument \"{}\" on {field}", name.node));
        }
    }
    object(schema, definitions, values, field)
}
