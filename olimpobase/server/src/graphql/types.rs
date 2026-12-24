//! The GraphQL type system. One description drives validation, execution and
//! introspection, so the three cannot disagree.

use std::collections::BTreeMap;

use serde_json::Value;

#[derive(Clone, Debug, PartialEq)]
pub enum TypeRef {
    Named(String),
    List(Box<TypeRef>),
    NonNull(Box<TypeRef>),
}

impl TypeRef {
    pub fn named(name: impl Into<String>) -> Self {
        Self::Named(name.into())
    }

    pub fn list(self) -> Self {
        Self::List(Box::new(self))
    }

    pub fn required(self) -> Self {
        Self::NonNull(Box::new(self))
    }

    /// The type under every list and non-null wrapper.
    pub fn name(&self) -> &str {
        match self {
            Self::Named(name) => name,
            Self::List(inner) | Self::NonNull(inner) => inner.name(),
        }
    }
}

impl std::fmt::Display for TypeRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Named(name) => f.write_str(name),
            Self::List(inner) => write!(f, "[{inner}]"),
            Self::NonNull(inner) => write!(f, "{inner}!"),
        }
    }
}

/// An argument or an input object field.
#[derive(Debug)]
pub struct InputDef {
    pub name: String,
    pub ty: TypeRef,
    /// Value used when absent, as a GraphQL literal and as JSON.
    pub default: Option<(&'static str, Value)>,
}

impl InputDef {
    pub fn new(name: impl Into<String>, ty: TypeRef) -> Self {
        Self { name: name.into(), ty, default: None }
    }
}

/// What resolving a field means. Indexes refer to the catalog.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Resolve {
    /// Resolved by the object that owns it, by name.
    Fixed,
    Column(usize),
    NodeId,
    ToOne(usize),
    ToMany(usize),
    Collection(usize),
    Node,
    Insert(usize),
    Update(usize),
    Delete(usize),
    Function(usize),
    Schema,
    Type,
}

#[derive(Debug)]
pub struct FieldDef {
    pub name: String,
    pub description: Option<String>,
    pub args: Vec<InputDef>,
    pub ty: TypeRef,
    pub resolve: Resolve,
}

impl FieldDef {
    pub fn new(name: impl Into<String>, ty: TypeRef) -> Self {
        Self { name: name.into(), description: None, args: Vec::new(), ty, resolve: Resolve::Fixed }
    }

    pub fn resolving(mut self, resolve: Resolve) -> Self {
        self.resolve = resolve;
        self
    }

    pub fn with(mut self, args: Vec<InputDef>) -> Self {
        self.args = args;
        self
    }

    pub fn described(mut self, description: Option<String>) -> Self {
        self.description = description;
        self
    }
}

#[derive(Debug)]
pub enum TypeDef {
    Scalar,
    Object { fields: Vec<FieldDef>, interfaces: Vec<String> },
    Interface { fields: Vec<FieldDef>, possible: Vec<String> },
    Input { fields: Vec<InputDef> },
    Enum { values: Vec<String> },
}

impl TypeDef {
    pub fn object(fields: Vec<FieldDef>) -> Self {
        Self::Object { fields, interfaces: Vec::new() }
    }

    pub fn fields(&self) -> &[FieldDef] {
        match self {
            Self::Object { fields, .. } | Self::Interface { fields, .. } => fields,
            _ => &[],
        }
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Self::Scalar => "SCALAR",
            Self::Object { .. } => "OBJECT",
            Self::Interface { .. } => "INTERFACE",
            Self::Input { .. } => "INPUT_OBJECT",
            Self::Enum { .. } => "ENUM",
        }
    }
}

#[derive(Debug, Default)]
pub struct Schema {
    pub types: BTreeMap<String, TypeDef>,
    /// The `(schema, table)` behind each node type.
    pub tables: BTreeMap<String, (String, String)>,
}

impl Schema {
    pub fn get(&self, name: &str) -> Option<&TypeDef> {
        self.types.get(name)
    }

    pub fn field(&self, type_name: &str, field: &str) -> Option<&FieldDef> {
        self.get(type_name)?.fields().iter().find(|f| f.name == field)
    }
}
