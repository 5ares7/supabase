//! Schema cache: the relations, relationships and functions the API may touch.
//!
//! Every table, column, constraint or function name that arrives in a request
//! is checked against this cache before it is used to build SQL. Type names are
//! read from the catalog with `format_type`, so they are trusted SQL fragments.

mod load;
pub mod relationship;
mod view;

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use axum::http::StatusCode;

use crate::error::ApiError;

#[derive(Clone, Debug)]
pub struct Column {
    pub name: String,
    /// SQL type as rendered by `format_type`, e.g. `timestamp with time zone`.
    pub sql_type: String,
    pub not_null: bool,
    pub has_default: bool,
    /// The database writes it: a generated or `generated always` identity column.
    pub generated: bool,
}

#[derive(Clone, Debug)]
pub struct Relation {
    pub schema: String,
    pub name: String,
    /// `true` for tables (and partitioned tables), `false` for views.
    pub is_table: bool,
    pub columns: Vec<Column>,
    /// Primary key column names, in constraint order.
    pub primary_key: Vec<String>,
}

impl Relation {
    pub fn column(&self, name: &str) -> Option<&Column> {
        self.columns.iter().find(|c| c.name == name)
    }
}

/// A foreign key, the source of every relationship that can be embedded.
#[derive(Clone, Debug)]
pub struct ForeignKey {
    pub name: String,
    pub schema: String,
    pub table: String,
    pub columns: Vec<String>,
    pub ref_schema: String,
    pub ref_table: String,
    pub ref_columns: Vec<String>,
    /// The referencing columns are unique, so the relationship is one-to-one.
    pub unique: bool,
}

#[derive(Clone, Debug)]
pub struct Argument {
    /// Empty for unnamed parameters.
    pub name: String,
    pub sql_type: String,
    pub has_default: bool,
    pub variadic: bool,
}

#[derive(Clone, Debug)]
pub enum Returns {
    Void,
    Scalar,
    /// A row type. The relation is the table or view itself when the function
    /// returns one (so it can be embedded), otherwise a synthetic one.
    Row(Arc<Relation>),
}

#[derive(Clone, Debug)]
pub struct Function {
    pub schema: String,
    pub name: String,
    /// Input parameters only (`IN`, `INOUT`, `VARIADIC`).
    pub args: Vec<Argument>,
    pub returns: Returns,
    pub returns_set: bool,
    pub volatile: bool,
}

/// A function that takes a row of one exposed relation and returns rows of
/// another, declaring a relationship no foreign key can express.
#[derive(Clone, Debug)]
pub struct ComputedRelationship {
    /// Also the name under which the relationship is embedded.
    pub name: String,
    pub schema: String,
    pub target: (String, String),
    /// The function returns one row at most (`rows 1` or not `setof`).
    pub to_one: bool,
}

/// A function of a row that behaves as a column of its relation.
#[derive(Clone, Debug)]
pub struct ComputedField {
    pub name: String,
    pub schema: String,
    pub sql_type: String,
}

#[derive(Debug, Default)]
pub struct SchemaCache {
    /// Exposed schemas; the first one is the default.
    pub schemas: Vec<String>,
    pub relations: HashMap<(String, String), Arc<Relation>>,
    pub foreign_keys: Vec<ForeignKey>,
    pub functions: HashMap<(String, String), Vec<Function>>,
    /// Keyed by the relation whose row the function takes.
    pub computed_relationships: HashMap<(String, String), Vec<ComputedRelationship>>,
    pub computed_fields: HashMap<(String, String), Vec<ComputedField>>,
    /// Names accepted by `Prefer: timezone`.
    pub timezones: HashSet<String>,
}

/// Split the configured, comma separated, list of exposed schemas.
pub fn schema_list(configured: &str) -> Vec<String> {
    configured.split(',').map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned).collect()
}

impl SchemaCache {
    /// Resolve the schema requested through `Accept-Profile`/`Content-Profile`.
    pub fn profile(&self, requested: Option<&str>) -> Result<&str, ApiError> {
        let found = match requested {
            None => self.schemas.first(),
            Some(name) => self.schemas.iter().find(|s| *s == name),
        };
        found.map(String::as_str).ok_or_else(|| {
            ApiError::api(
                StatusCode::NOT_ACCEPTABLE,
                "PGRST106",
                format!("The schema must be one of the following: {}", self.schemas.join(", ")),
            )
        })
    }

    pub fn find(&self, schema: &str, name: &str) -> Option<&Arc<Relation>> {
        self.relations.get(&(schema.to_owned(), name.to_owned()))
    }

    /// Whether `relation` is a table or view of the database, as opposed to
    /// the row shape made up for the result of a function. Only those have a
    /// row type and relationships, whatever a synthetic one is named.
    pub fn is_stored(&self, relation: &Relation) -> bool {
        self.find(&relation.schema, &relation.name).is_some_and(|found| std::ptr::eq(found.as_ref(), relation))
    }

    pub fn computed_field(&self, relation: &Relation, name: &str) -> Option<&ComputedField> {
        let key = (relation.schema.clone(), relation.name.clone());
        let fields = self.computed_fields.get(&key).filter(|_| self.is_stored(relation))?;
        fields.iter().find(|f| f.name == name)
    }

    pub fn relation(&self, schema: &str, name: &str) -> Result<&Arc<Relation>, ApiError> {
        self.find(schema, name).ok_or_else(|| {
            ApiError::api(
                StatusCode::NOT_FOUND,
                "PGRST205",
                format!("Could not find the table '{schema}.{name}' in the schema cache"),
            )
        })
    }
}
