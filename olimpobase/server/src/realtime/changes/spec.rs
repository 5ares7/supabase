//! What a channel asked to receive: `{event, schema, table, filter}`.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio_postgres::Client;

use super::pgoutput;
use crate::{AppState, sql::quote_ident};

const MAX_IN_VALUES: usize = 100;

/// The binding as the client sent it, echoed back in the join reply.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Spec {
    event: String,
    schema: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    table: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    filter: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    Insert,
    Update,
    Delete,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Insert => "INSERT",
            Self::Update => "UPDATE",
            Self::Delete => "DELETE",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Operator {
    Compare(&'static str),
    In,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Filter {
    pub column: String,
    pub operator: Operator,
    pub values: Vec<String>,
}

impl Filter {
    /// `column=op.value`, or `column=in.(a,b)`.
    fn parse(input: &str) -> Result<Self, String> {
        let invalid = || format!("invalid filter \"{input}\"");
        let (column, rest) = input.split_once('=').ok_or_else(invalid)?;
        let (operator, value) = rest.split_once('.').ok_or_else(invalid)?;
        let operator = match operator {
            "eq" => Operator::Compare("="),
            "neq" => Operator::Compare("<>"),
            "lt" => Operator::Compare("<"),
            "lte" => Operator::Compare("<="),
            "gt" => Operator::Compare(">"),
            "gte" => Operator::Compare(">="),
            "in" => Operator::In,
            _ => return Err(invalid()),
        };
        let values = if operator == Operator::In {
            let list = value.strip_prefix('(').and_then(|v| v.strip_suffix(')')).ok_or_else(invalid)?;
            list.split(',').map(str::to_owned).collect()
        } else {
            vec![value.to_owned()]
        };
        if column.is_empty() || values.len() > MAX_IN_VALUES {
            return Err(invalid());
        }
        Ok(Self { column: column.to_owned(), operator, values })
    }

    /// Whether `value`, read as `sql_type`, passes. Postgres does the
    /// comparison so that it follows the type's own rules.
    pub async fn evaluate(&self, client: &Client, sql_type: &str, value: &str) -> Result<bool, tokio_postgres::Error> {
        let row = match (self.operator, self.values.first()) {
            (Operator::In, _) => {
                let sql = format!("select $1::text::{sql_type} = any($2::text[]::{sql_type}[])");
                client.query_one(&sql, &[&value, &self.values]).await?
            }
            (Operator::Compare(op), Some(wanted)) => {
                let sql = format!("select $1::text::{sql_type} {op} $2::text::{sql_type}");
                client.query_one(&sql, &[&value, wanted]).await?
            }
            (Operator::Compare(_), None) => return Ok(false),
        };
        Ok(row.get::<_, Option<bool>>(0) == Some(true))
    }
}

/// A validated [`Spec`].
#[derive(Debug)]
pub struct Binding {
    pub id: u64,
    spec: Spec,
    kind: Option<Kind>,
    pub filter: Option<Filter>,
}

const COLUMN_TYPE: &str = "select format_type(a.atttypid, -1) from pg_attribute a \
     join pg_class c on c.oid = a.attrelid join pg_namespace n on n.oid = c.relnamespace \
     where n.nspname = $1 and c.relname = $2 and a.attname = $3 and a.attnum > 0 and not a.attisdropped";

impl Binding {
    fn parse(id: u64, spec: Spec) -> Result<Self, String> {
        let kind = match spec.event.as_str() {
            "*" => None,
            "INSERT" => Some(Kind::Insert),
            "UPDATE" => Some(Kind::Update),
            "DELETE" => Some(Kind::Delete),
            other => return Err(format!("invalid postgres_changes event \"{other}\"")),
        };
        let filter = spec.filter.as_deref().filter(|f| !f.is_empty()).map(Filter::parse).transpose()?;
        Ok(Self { id, spec, kind, filter })
    }

    /// Parse, and evaluate the filter once against the column's type so that
    /// a bad value or an unsupported operator is reported at join time instead
    /// of silently matching nothing.
    pub async fn prepare(state: &AppState, id: u64, spec: Spec) -> Result<Self, String> {
        let binding = Self::parse(id, spec)?;
        let Some(filter) = &binding.filter else { return Ok(binding) };
        let table = binding.spec.table.as_deref().filter(|t| *t != "*").ok_or("a filter requires a table")?;
        let failed = |err: &dyn std::fmt::Display| {
            tracing::debug!(error = %err, "rejected a postgres_changes filter");
            format!("invalid filter on column \"{}\"", filter.column)
        };
        let client = state.pool.get().await.map_err(|e| failed(&e))?;
        let sql_type: String = client
            .query_opt(COLUMN_TYPE, &[&binding.spec.schema, &table, &filter.column])
            .await
            .map_err(|e| failed(&e))?
            .ok_or_else(|| format!("column {}.{} does not exist", quote_ident(table), quote_ident(&filter.column)))?
            .get(0);
        if let Some(probe) = filter.values.first() {
            filter.evaluate(&client, &sql_type, probe).await.map_err(|e| failed(&e))?;
        }
        Ok(binding)
    }

    pub fn echo(&self) -> Value {
        let mut echo = json!(self.spec);
        echo["id"] = self.id.into();
        echo
    }

    pub fn matches(&self, relation: &pgoutput::Relation, kind: Kind) -> bool {
        let wildcard = |wanted: &str, actual: &str| wanted == "*" || wanted == actual;
        self.kind.is_none_or(|k| k == kind)
            && wildcard(&self.spec.schema, &relation.schema)
            && self.spec.table.as_deref().is_none_or(|t| wildcard(t, &relation.name))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_filters() {
        let filter = Filter::parse("id=in.(1,2)").unwrap();
        assert_eq!((filter.operator, filter.values), (Operator::In, vec!["1".to_owned(), "2".to_owned()]));
        assert_eq!(Filter::parse("a=gte.x.y").unwrap().values, ["x.y"]);
        for bad in ["id", "id=1", "id=like.a", "=eq.1", "id=in.1,2"] {
            assert!(Filter::parse(bad).is_err(), "{bad}");
        }
        assert!(Filter::parse(&format!("id=in.({})", vec!["1"; 101].join(","))).is_err());
    }

    #[test]
    fn matches_wildcards() {
        let relation = pgoutput::Relation { id: 1, schema: "public".into(), name: "t".into(), columns: Vec::new() };
        let spec = |event: &str, schema: &str, table: Option<&str>| {
            let spec = Spec { event: event.into(), schema: schema.into(), table: table.map(Into::into), filter: None };
            Binding::parse(1, spec).unwrap()
        };
        assert!(spec("*", "*", None).matches(&relation, Kind::Delete));
        assert!(spec("INSERT", "public", Some("t")).matches(&relation, Kind::Insert));
        assert!(!spec("INSERT", "public", Some("t")).matches(&relation, Kind::Update));
        assert!(!spec("*", "public", Some("u")).matches(&relation, Kind::Insert));
    }
}
