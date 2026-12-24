//! Deciding who may see a change, and what of it.

use std::collections::{HashMap, HashSet, hash_map::Entry};

use serde_json::{Map, Value, json};

use super::{
    Subscriber,
    pgoutput::{self, Datum, Old, Tuple},
    record,
    spec::{Binding, Filter, Kind},
};
use crate::{
    AppState,
    auth::AuthContext,
    db,
    error::ApiError,
    sql::{qualified, quote_ident},
};

/// Catalog facts about a replicated table.
pub struct Table {
    pub relation: pgoutput::Relation,
    row_security: bool,
    /// Name and SQL type of each primary key column.
    primary_key: Vec<(String, String)>,
    /// `(typname, sql type)` by column position.
    types: Vec<(String, String)>,
}

const PRIMARY_KEY: &str = "select a.attname::text, format_type(a.atttypid, -1) from pg_index i \
     join pg_attribute a on a.attrelid = i.indrelid and a.attnum = any(i.indkey) \
     where i.indrelid = $1 and i.indisprimary order by a.attnum";

impl Table {
    pub async fn load(state: &AppState, relation: pgoutput::Relation) -> Result<Self, ApiError> {
        let client = state.pool.get().await?;
        let row_security = client
            .query_opt("select relrowsecurity from pg_class where oid = $1", &[&relation.id])
            .await?
            // Dropped since: nothing can be checked, so assume the strictest.
            .is_none_or(|r| r.get(0));
        let primary_key =
            client.query(PRIMARY_KEY, &[&relation.id]).await?.iter().map(|r| (r.get(0), r.get(1))).collect();
        let mut types = Vec::with_capacity(relation.columns.len());
        for column in &relation.columns {
            let row = client
                .query_one(
                    "select typname::text, format_type(oid, -1) from pg_type where oid = $1",
                    &[&column.type_oid],
                )
                .await?;
            types.push((row.get(0), row.get(1)));
        }
        Ok(Self { relation, row_security, primary_key, types })
    }
}

/// One row change of a committed transaction.
pub struct Change<'a> {
    pub table: &'a Table,
    pub kind: Kind,
    pub committed_at: &'a str,
    pub new: Option<Tuple>,
    pub old: Option<Old>,
}

/// What one identity may see of a change.
struct Access {
    columns: HashSet<String>,
}

const VISIBLE_COLUMNS: &str = "select a.attname::text from pg_attribute a join pg_class c on c.oid = a.attrelid \
     where a.attrelid = $1 and a.attnum > 0 and not a.attisdropped \
       and has_schema_privilege(c.relnamespace, 'usage') \
       and has_column_privilege(a.attrelid, a.attnum, 'select')";

/// Ask the database, as the subscriber, what of this change it may read.
async fn access(state: &AppState, auth: &AuthContext, change: &Change<'_>) -> Result<Option<Access>, ApiError> {
    let table = change.table;
    let relation = &table.relation;
    if auth.is_service() {
        return Ok(Some(Access { columns: relation.columns.iter().map(|c| c.name.clone()).collect() }));
    }
    let mut client = state.pool.get().await?;
    let tx = db::begin(&mut client, auth, true, state.config.statement_timeout).await?;
    let columns: HashSet<String> = tx.query(VISIBLE_COLUMNS, &[&relation.id]).await?.iter().map(|r| r.get(0)).collect();
    if columns.is_empty() {
        return Ok(None);
    }
    if !table.row_security {
        return Ok(Some(Access { columns }));
    }
    // With Row Level Security a row is identified by its key; without one
    // that the subscriber can read there is nothing safe to send.
    if table.primary_key.is_empty() || !table.primary_key.iter().all(|(name, _)| columns.contains(name)) {
        return Ok(None);
    }
    // A deleted row cannot be checked against policies, so only its key is
    // sent. Inserts and updates must be selectable right now.
    let Some(new) = &change.new else {
        let keys = table.primary_key.iter().map(|(name, _)| name.clone()).collect();
        return Ok(Some(Access { columns: keys }));
    };
    let mut conditions = Vec::new();
    let mut values = Vec::new();
    for (name, sql_type) in &table.primary_key {
        let position = relation.columns.iter().position(|c| c.name == *name);
        let Some(Datum::Text(value)) = position.and_then(|i| new.get(i)) else { return Ok(None) };
        values.push(value.clone());
        conditions.push(format!("{} = ${}::text::{sql_type}", quote_ident(name), values.len()));
    }
    let sql = format!(
        "select exists (select 1 from {} where {})",
        qualified(&relation.schema, &relation.name),
        conditions.join(" and ")
    );
    let params: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> =
        values.iter().map(|v| v as &(dyn tokio_postgres::types::ToSql + Sync)).collect();
    let visible: bool = tx.query_one(&sql, &params).await?.get(0);
    tx.commit().await?;
    Ok(visible.then_some(Access { columns }))
}

impl Change<'_> {
    /// The current version of the row, or the deleted one.
    fn current(&self) -> Option<&Tuple> {
        self.new.as_ref().or(self.old.as_ref().map(|o| &o.tuple))
    }

    fn record(&self, tuple: &Tuple, columns: &HashSet<String>, key_only: bool) -> Value {
        let record: Map<String, Value> = self
            .table
            .relation
            .columns
            .iter()
            .zip(tuple)
            .enumerate()
            .filter(|(_, (column, _))| columns.contains(&column.name) && (!key_only || column.key))
            .filter_map(|(position, (column, datum))| {
                // An untouched large value is only available in the old row.
                let datum = match datum {
                    Datum::Unchanged => self.old.as_ref().and_then(|o| o.tuple.get(position)).unwrap_or(datum),
                    _ => datum,
                };
                Some((column.name.clone(), record::value(column.type_oid, datum)?))
            })
            .collect();
        Value::Object(record)
    }

    /// The `data` member of a `postgres_changes` message.
    fn data(&self, access: &Access) -> Value {
        let table = self.table;
        let columns: Vec<Value> = table
            .relation
            .columns
            .iter()
            .zip(&table.types)
            .filter(|(c, _)| access.columns.contains(&c.name))
            .map(|(c, (typname, _))| json!({ "name": c.name, "type": typname }))
            .collect();
        let mut data = json!({
            "schema": table.relation.schema,
            "table": table.relation.name,
            "commit_timestamp": self.committed_at,
            "type": self.kind.name(),
            "columns": columns,
            "errors": null,
        });
        if let Some(new) = &self.new {
            data["record"] = self.record(new, &access.columns, false);
        }
        match (self.kind, &self.old, &self.new) {
            (Kind::Insert, _, _) => {}
            (_, Some(old), _) => {
                // Under Row Level Security the old values were never checked.
                let key_only = old.key_only || table.row_security;
                data["old_record"] = self.record(&old.tuple, &access.columns, key_only);
            }
            // The key did not change, so Postgres sent no old tuple.
            (_, None, Some(new)) => data["old_record"] = self.record(new, &access.columns, true),
            (_, None, None) => {}
        }
        data
    }

    /// Whether the change passes `filter`. Only columns the subscriber can
    /// see are consulted, so a filter cannot be used to guess hidden values.
    async fn passes(&self, state: &AppState, filter: &Filter, access: &Access) -> Result<bool, ApiError> {
        let columns = &self.table.relation.columns;
        let Some(position) = columns.iter().position(|c| c.name == filter.column) else { return Ok(false) };
        if !access.columns.contains(&filter.column) {
            return Ok(false);
        }
        let Some(Datum::Text(value)) = self.current().and_then(|t| t.get(position)) else { return Ok(false) };
        let Some((_, sql_type)) = self.table.types.get(position) else { return Ok(false) };
        let client = state.pool.get().await?;
        Ok(filter.evaluate(&client, sql_type, value).await?)
    }

    /// Send the change to every subscriber that asked for it and may see it.
    /// Permission checks are shared by subscribers with identical claims.
    pub async fn deliver(&self, state: &AppState, subscribers: &[Subscriber]) {
        let mut checked: HashMap<(&str, &str), Option<Access>> = HashMap::new();
        for subscriber in subscribers {
            let wanted: Vec<&Binding> =
                subscriber.bindings.iter().filter(|b| b.matches(&self.table.relation, self.kind)).collect();
            if wanted.is_empty() {
                continue;
            }
            let identity = (subscriber.auth.role, subscriber.auth.claims_json.as_str());
            let access = match checked.entry(identity) {
                Entry::Occupied(known) => known.into_mut(),
                Entry::Vacant(unknown) => {
                    let access = access(state, &subscriber.auth, self).await.unwrap_or_else(|err| {
                        // Fail closed: what cannot be checked is not sent.
                        tracing::warn!(error = %err, "could not authorize a change");
                        None
                    });
                    unknown.insert(access)
                }
            };
            let Some(access) = access else { continue };
            let mut ids = Vec::with_capacity(wanted.len());
            for binding in wanted {
                let passes = match &binding.filter {
                    None => true,
                    Some(filter) => self.passes(state, filter, access).await.unwrap_or_else(|err| {
                        tracing::warn!(error = %err, "could not evaluate a change filter");
                        false
                    }),
                };
                if passes {
                    ids.push(binding.id);
                }
            }
            if !ids.is_empty() {
                let payload = json!({ "ids": ids, "data": self.data(access) });
                let join_ref = subscriber.join_ref.as_deref();
                subscriber.sink.push(join_ref, &subscriber.topic, "postgres_changes", &payload);
            }
        }
    }
}
