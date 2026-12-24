//! Parsing a request and choosing its operation.

use std::collections::{HashMap, HashSet};

use async_graphql_parser::{
    Positioned, parse_query,
    types::{BaseType, ExecutableDocument, FragmentDefinition, OperationDefinition, OperationType, Type},
};
use async_graphql_value::Name;
use serde_json::{Map, Value};

use super::{
    error::{GraphQlError, fail},
    input::{self, Variables},
    types::{Schema, TypeRef},
};

const MAX_QUERY_BYTES: usize = 100_000;
/// Brackets one inside another. The parser recurses on them.
const MAX_NESTING: usize = 64;

pub struct Operation {
    pub definition: OperationDefinition,
    pub fragments: HashMap<Name, Positioned<FragmentDefinition>>,
}

impl Operation {
    pub fn is_mutation(&self) -> bool {
        self.definition.ty == OperationType::Mutation
    }
}

/// The deepest nesting of `{`, `(` and `[` outside strings and comments.
fn nesting(query: &str) -> usize {
    let (mut depth, mut deepest) = (0usize, 0);
    let mut rest = query;
    while let Some(first) = rest.chars().next() {
        let skip = if let Some(block) = rest.strip_prefix("\"\"\"") {
            3 + block.find("\"\"\"").map_or(block.len(), |end| end + 3)
        } else if first == '"' {
            let mut escaped = false;
            let end = rest.char_indices().skip(1).find(|&(_, c)| {
                let closes = c == '"' && !escaped;
                escaped = c == '\\' && !escaped;
                closes
            });
            end.map_or(rest.len(), |(i, _)| i + 1)
        } else if first == '#' {
            rest.find(['\n', '\r']).unwrap_or(rest.len())
        } else {
            match first {
                '{' | '(' | '[' => {
                    depth += 1;
                    deepest = deepest.max(depth);
                }
                '}' | ')' | ']' => depth = depth.saturating_sub(1),
                _ => {}
            }
            first.len_utf8()
        };
        rest = rest.get(skip..).unwrap_or_default();
    }
    deepest
}

pub fn parse(query: &str, operation_name: Option<&str>) -> Result<Operation, GraphQlError> {
    if query.len() > MAX_QUERY_BYTES {
        return fail("the query is too long");
    }
    if nesting(query) > MAX_NESTING {
        return fail("the query is nested too deeply");
    }
    let document: ExecutableDocument = parse_query(query).map_err(|e| GraphQlError::Request(e.to_string()))?;
    let mut operations: Vec<(Option<Name>, Positioned<OperationDefinition>)> =
        document.operations.iter().map(|(name, op)| (name.cloned(), op.clone())).collect();
    let chosen = match operation_name {
        Some(wanted) => operations.iter().position(|(name, _)| name.as_deref().is_some_and(|n| n == wanted)),
        None if operations.len() == 1 => Some(0),
        None => return fail("operationName is required when the query has several operations"),
    };
    let Some(chosen) = chosen else { return fail("the requested operation is not in the query") };
    let definition = operations.swap_remove(chosen).1.node;
    if definition.ty == OperationType::Subscription {
        return fail("subscriptions are not supported; use Realtime");
    }
    Ok(Operation { definition, fragments: document.fragments })
}

fn type_ref(ty: &Type) -> TypeRef {
    let base = match &ty.base {
        BaseType::Named(name) => TypeRef::named(name.as_str()),
        BaseType::List(inner) => type_ref(inner).list(),
    };
    if ty.nullable { base } else { base.required() }
}

/// Coerce the given variables to the types the operation declares.
pub fn variables(
    schema: &Schema,
    definition: &OperationDefinition,
    mut given: Map<String, Value>,
) -> Result<Variables, GraphQlError> {
    let mut variables = Variables { declared: HashSet::new(), values: Map::new() };
    for declaration in &definition.variable_definitions {
        let declaration = &declaration.node;
        let name = declaration.name.node.to_string();
        let ty = type_ref(&declaration.var_type.node);
        if schema.get(ty.name()).is_none() {
            return fail(format!("unknown type \"{}\" for ${name}", ty.name()));
        }
        let value = match (given.remove(&name), &declaration.default_value) {
            (Some(value), _) => Some(value),
            (None, Some(default)) => Some(
                default
                    .node
                    .clone()
                    .into_json()
                    .map_err(|e| GraphQlError::Request(format!("invalid default for ${name}: {e}")))?,
            ),
            (None, None) if matches!(ty, TypeRef::NonNull(_)) => return fail(format!("${name} is required")),
            (None, None) => None,
        };
        if let Some(value) = value {
            let value = input::coerce(schema, &ty, value, &format!("${name}"))?;
            variables.values.insert(name.clone(), value);
        }
        variables.declared.insert(name);
    }
    Ok(variables)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nesting_ignores_strings_and_comments() {
        assert_eq!(nesting("{ a(x: [1]) { b } }"), 3);
        assert_eq!(nesting("{ a(x: \"{{{\\\"[[\") } # {{{{\n"), 2);
        assert_eq!(nesting("{ a(x: \"\"\"{{{{\"\"\") }"), 2);
        assert_eq!(nesting("\"unterminated {{{"), 0);
        assert_eq!(nesting(&"[".repeat(100)), 100);
    }

    #[test]
    fn hostile_documents_are_refused_before_parsing() {
        let deep = format!("{{ a(x: {}{}) }}", "[".repeat(10_000), "]".repeat(10_000));
        assert!(parse(&deep, None).is_err());
        assert!(parse(&" ".repeat(MAX_QUERY_BYTES + 1), None).is_err());
        assert!(parse("query A { a } query B { b }", None).is_err());
        assert!(parse("query A { a } query B { b }", Some("B")).is_ok());
    }
}
