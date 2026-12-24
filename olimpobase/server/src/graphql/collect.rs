//! Validating a selection set against the schema and flattening it: fragments
//! expanded, directives applied, equal response keys merged and arguments
//! coerced. What comes out can be executed without further checks.

use async_graphql_parser::{
    Positioned,
    types::{Directive, Field, FragmentDefinition, Selection, SelectionSet},
};
use async_graphql_value::Name;
use serde_json::{Map, Value};
use std::collections::HashMap;

use super::{
    error::{GraphQlError, fail},
    input::{self, Variables},
    node_id::NodeId,
    types::{InputDef, Resolve, Schema, TypeDef, TypeRef},
};

/// Fields and fragment spreads one request may expand to.
const MAX_SELECTIONS: usize = 5_000;
const MAX_DEPTH: usize = 16;
/// Introspection nests `ofType` deeply but is answered from memory.
const MAX_META_DEPTH: usize = 32;

/// One field to resolve.
#[derive(Debug)]
pub struct Selected {
    /// Name in the response.
    pub key: String,
    pub name: String,
    /// The object type the field belongs to.
    pub type_name: String,
    pub resolve: Resolve,
    pub args: Map<String, Value>,
    pub children: Vec<Selected>,
}

/// A field as written, possibly in several places with the same key.
struct Occurrence<'d> {
    field: &'d Field,
    args: Map<String, Value>,
    sets: Vec<&'d SelectionSet>,
}

pub struct Collector<'d> {
    pub schema: &'d Schema,
    pub fragments: &'d HashMap<Name, Positioned<FragmentDefinition>>,
    pub variables: &'d Variables,
    budget: usize,
}

impl<'d> Collector<'d> {
    pub fn new(
        schema: &'d Schema,
        fragments: &'d HashMap<Name, Positioned<FragmentDefinition>>,
        variables: &'d Variables,
    ) -> Self {
        Self { schema, fragments, variables, budget: MAX_SELECTIONS }
    }

    fn spend(&mut self) -> Result<(), GraphQlError> {
        match self.budget.checked_sub(1) {
            Some(left) => {
                self.budget = left;
                Ok(())
            }
            None => fail("the request is too complex"),
        }
    }

    /// The fields selected on the object type `type_name`.
    pub fn collect(
        &mut self,
        type_name: &str,
        sets: &[&'d SelectionSet],
        depth: usize,
    ) -> Result<Vec<Selected>, GraphQlError> {
        let limit = if type_name.starts_with("__") { MAX_META_DEPTH } else { MAX_DEPTH };
        if depth > limit {
            return fail(format!("the request is nested deeper than {limit} levels"));
        }
        let mut grouped: Vec<(String, Occurrence<'d>)> = Vec::new();
        for set in sets {
            self.gather(type_name, set, &mut Vec::new(), &mut grouped)?;
        }
        grouped.into_iter().map(|(key, occurrence)| self.select(type_name, key, occurrence, depth)).collect()
    }

    fn select(
        &mut self,
        type_name: &str,
        key: String,
        occurrence: Occurrence<'d>,
        depth: usize,
    ) -> Result<Selected, GraphQlError> {
        let name = occurrence.field.name.node.to_string();
        // `add` rejected unknown names, so only `__typename` has no definition.
        let definition = self.schema.field(type_name, &name);
        let resolve = definition.map_or(Resolve::Fixed, |f| f.resolve);
        // The concrete type behind `node` is written in its identifier.
        let result = match resolve {
            Resolve::Node => {
                let id = occurrence.args.get("nodeId").and_then(Value::as_str).unwrap_or_default();
                NodeId::decode(id)?.type_name(self.schema)?
            }
            _ => definition.map_or("String", |f| f.ty.name()).to_owned(),
        };
        let composite = matches!(self.schema.get(&result), Some(TypeDef::Object { .. } | TypeDef::Interface { .. }));
        let children = match (composite, occurrence.sets.iter().any(|s| !s.items.is_empty())) {
            (true, true) => self.collect(&result, &occurrence.sets, depth + 1)?,
            (false, false) => Vec::new(),
            (true, false) => return fail(format!("field \"{name}\" needs a selection of subfields")),
            (false, true) => return fail(format!("field \"{name}\" has no subfields")),
        };
        Ok(Selected { key, name, type_name: type_name.to_owned(), resolve, args: occurrence.args, children })
    }

    fn gather(
        &mut self,
        type_name: &str,
        set: &'d SelectionSet,
        spreading: &mut Vec<&'d str>,
        grouped: &mut Vec<(String, Occurrence<'d>)>,
    ) -> Result<(), GraphQlError> {
        for item in &set.items {
            self.spend()?;
            match &item.node {
                Selection::Field(field) => {
                    if !self.included(&field.node.directives)? {
                        continue;
                    }
                    self.add(type_name, &field.node, grouped)?;
                }
                Selection::InlineFragment(fragment) => {
                    let fragment = &fragment.node;
                    let applies = match &fragment.type_condition {
                        Some(condition) => self.applies(condition.node.on.node.as_str(), type_name)?,
                        None => true,
                    };
                    if applies && self.included(&fragment.directives)? {
                        self.gather(type_name, &fragment.selection_set.node, spreading, grouped)?;
                    }
                }
                Selection::FragmentSpread(spread) => {
                    let name = spread.node.fragment_name.node.as_str();
                    if spreading.contains(&name) {
                        return fail(format!("fragment \"{name}\" includes itself"));
                    }
                    let Some(fragment) = self.fragments.get(name) else {
                        return fail(format!("unknown fragment \"{name}\""));
                    };
                    let fragment = &fragment.node;
                    let applies = self.applies(fragment.type_condition.node.on.node.as_str(), type_name)?;
                    if applies && self.included(&spread.node.directives)? {
                        spreading.push(name);
                        self.gather(type_name, &fragment.selection_set.node, spreading, grouped)?;
                        spreading.pop();
                    }
                }
            }
        }
        Ok(())
    }

    fn add(
        &mut self,
        type_name: &str,
        field: &'d Field,
        grouped: &mut Vec<(String, Occurrence<'d>)>,
    ) -> Result<(), GraphQlError> {
        let name = field.name.node.as_str();
        let definitions: &[InputDef] = match self.schema.field(type_name, name) {
            Some(definition) => &definition.args,
            None if name == "__typename" => &[],
            None => return fail(format!("Unknown field \"{name}\" on type {type_name}")),
        };
        let args = input::arguments(self.schema, definitions, &field.arguments, self.variables, name)?;
        let key = field.response_key().node.to_string();
        match grouped.iter_mut().find(|(k, _)| *k == key) {
            Some((_, seen)) => {
                if seen.field.name.node != field.name.node || seen.args != args {
                    return fail(format!("fields \"{key}\" conflict: use different aliases"));
                }
                seen.sets.push(&field.selection_set.node);
            }
            None => grouped.push((key, Occurrence { field, args, sets: vec![&field.selection_set.node] })),
        }
        Ok(())
    }

    /// Whether a fragment on `condition` applies to an object of `type_name`.
    fn applies(&self, condition: &str, type_name: &str) -> Result<bool, GraphQlError> {
        if self.schema.get(condition).is_none() {
            return fail(format!("unknown type \"{condition}\""));
        }
        let implements = matches!(self.schema.get(type_name),
            Some(TypeDef::Object { interfaces, .. }) if interfaces.iter().any(|i| i == condition));
        Ok(condition == type_name || implements)
    }

    /// Apply `@include` and `@skip`.
    fn included(&self, directives: &[Positioned<Directive>]) -> Result<bool, GraphQlError> {
        let condition = [InputDef::new("if", TypeRef::named("Boolean").required())];
        for directive in directives {
            let directive = &directive.node;
            let name = directive.name.node.as_str();
            if !matches!(name, "include" | "skip") {
                return fail(format!("unknown directive \"@{name}\""));
            }
            let args = input::arguments(self.schema, &condition, &directive.arguments, self.variables, name)?;
            let holds = args.get("if").and_then(Value::as_bool).unwrap_or(false);
            if holds != (name == "include") {
                return Ok(false);
            }
        }
        Ok(true)
    }
}
