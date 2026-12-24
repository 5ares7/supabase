//! Schema cache: the set of relations and columns the API may touch.
//!
//! Every table or column name that arrives in a request is checked against
//! this cache before it is used to build SQL. Column types are read from the
//! catalog with `format_type`, so they are trusted SQL fragments.

use std::collections::HashMap;

use deadpool_postgres::Pool;

use crate::error::ApiError;

#[derive(Clone, Debug)]
pub struct Column {
    pub name: String,
    /// SQL type as rendered by `format_type`, e.g. `timestamp with time zone`.
    pub sql_type: String,
}

#[derive(Clone, Debug)]
pub struct Relation {
    pub name: String,
    /// `true` for tables (and partitioned tables), `false` for views.
    pub is_table: bool,
    pub columns: Vec<Column>,
}

impl Relation {
    pub fn column(&self, name: &str) -> Option<&Column> {
        self.columns.iter().find(|c| c.name == name)
    }
}

#[derive(Clone, Debug, Default)]
pub struct SchemaCache {
    pub schema: String,
    pub relations: HashMap<String, Relation>,
}

const INTROSPECT: &str = r"
select c.relname::text,
       c.relkind in ('r', 'p') as is_table,
       a.attname::text,
       format_type(a.atttypid, a.atttypmod) as sql_type
from pg_class c
join pg_namespace n on n.oid = c.relnamespace
join pg_attribute a on a.attrelid = c.oid
where n.nspname = $1
  and c.relkind in ('r', 'p', 'v', 'm')
  and a.attnum > 0
  and not a.attisdropped
order by c.relname, a.attnum";

impl SchemaCache {
    pub async fn load(pool: &Pool, schema: &str) -> Result<Self, ApiError> {
        let client = pool.get().await?;
        let rows = client.query(INTROSPECT, &[&schema]).await?;
        let mut relations: HashMap<String, Relation> = HashMap::new();
        for row in rows {
            let rel: String = row.get(0);
            let entry = relations.entry(rel.clone()).or_insert_with(|| Relation {
                name: rel,
                is_table: row.get(1),
                columns: Vec::new(),
            });
            entry.columns.push(Column { name: row.get(2), sql_type: row.get(3) });
        }
        tracing::info!(schema, relations = relations.len(), "schema cache loaded");
        Ok(Self { schema: schema.to_owned(), relations })
    }

    pub fn relation(&self, name: &str) -> Result<&Relation, ApiError> {
        self.relations.get(name).ok_or_else(|| ApiError::NotFound(name.to_owned()))
    }
}
