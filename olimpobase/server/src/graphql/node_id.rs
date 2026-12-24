//! The global identifier of a row: base64 of `["schema", "table", key...]`.

use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::Value;

use super::{
    error::{GraphQlError, fail},
    types::Schema,
};

pub struct NodeId {
    pub schema: String,
    pub table: String,
    /// Key values as text, to be cast to the column types.
    pub key: Vec<String>,
}

/// The values of a base64 encoded JSON array, as text; `None` when `id` is not
/// one.
pub fn decode_array(id: &str) -> Option<Vec<Option<String>>> {
    let values: Vec<Value> = serde_json::from_slice(&STANDARD.decode(id).ok()?).ok()?;
    values
        .into_iter()
        .map(|value| match value {
            Value::Null => Some(None),
            Value::String(text) => Some(Some(text)),
            Value::Number(number) => Some(Some(number.to_string())),
            Value::Bool(flag) => Some(Some(flag.to_string())),
            Value::Array(_) | Value::Object(_) => None,
        })
        .collect()
}

impl NodeId {
    pub fn decode(id: &str) -> Result<Self, GraphQlError> {
        let mut parts = decode_array(id).and_then(|p| p.into_iter().collect::<Option<Vec<_>>>()).unwrap_or_default();
        if parts.len() < 3 {
            return fail("invalid nodeId");
        }
        let key = parts.split_off(2);
        let table = parts.pop().unwrap_or_default();
        Ok(Self { schema: parts.pop().unwrap_or_default(), table, key })
    }

    /// The node type of the table the identifier names.
    pub fn type_name(&self, schema: &Schema) -> Result<String, GraphQlError> {
        let found = schema.tables.iter().find(|(_, (s, t))| *s == self.schema && *t == self.table);
        found.map_or_else(|| fail("invalid nodeId"), |(name, _)| Ok(name.clone()))
    }
}
