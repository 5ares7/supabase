//! Catalog introspection that fills the [`SchemaCache`].

use std::{collections::HashMap, sync::Arc};

use deadpool_postgres::Pool;
use tokio_postgres::{GenericClient, Row};

use super::{Argument, Column, ForeignKey, Function, Relation, Returns, SchemaCache};
use crate::error::ApiError;

const RELATIONS: &str = r"
select n.nspname::text, c.relname::text, c.relkind in ('r', 'p'),
       a.attname::text, format_type(a.atttypid, -1),
       a.attnotnull, a.atthasdef or a.attidentity <> '',
       array_position(i.indkey::int2[], a.attnum)
from pg_class c
join pg_namespace n on n.oid = c.relnamespace
join pg_attribute a on a.attrelid = c.oid
left join pg_index i on i.indrelid = c.oid and i.indisprimary
where n.nspname = any($1)
  and c.relkind in ('r', 'p', 'v', 'm', 'f')
  and a.attnum > 0
  and not a.attisdropped
order by n.nspname, c.relname, a.attnum";

const FOREIGN_KEYS: &str = r"
select k.conname::text, n.nspname::text, c.relname::text,
       (select array_agg(a.attname::text order by u.i)
          from unnest(k.conkey) with ordinality u(num, i)
          join pg_attribute a on a.attrelid = k.conrelid and a.attnum = u.num),
       fn.nspname::text, f.relname::text,
       (select array_agg(a.attname::text order by u.i)
          from unnest(k.confkey) with ordinality u(num, i)
          join pg_attribute a on a.attrelid = k.confrelid and a.attnum = u.num),
       exists (select 1 from pg_index x
                where x.indrelid = k.conrelid and x.indisunique and x.indpred is null
                  and x.indexprs is null
                  and (x.indkey::int2[])[0:x.indnkeyatts - 1] <@ k.conkey)
from pg_constraint k
join pg_class c on c.oid = k.conrelid
join pg_namespace n on n.oid = c.relnamespace
join pg_class f on f.oid = k.confrelid
join pg_namespace fn on fn.oid = f.relnamespace
where k.contype = 'f' and n.nspname = any($1) and fn.nspname = any($1)
  and k.conparentid = 0
order by k.conname";

const FUNCTIONS: &str = r"
select n.nspname::text, p.proname::text, p.provolatile = 'v', p.proretset,
       p.pronargdefaults::int4,
       p.proargnames,
       p.proargmodes::text[],
       array(select format_type(u.t, -1)
               from unnest(coalesce(p.proallargtypes, p.proargtypes::oid[]))
                    with ordinality u(t, i)
              order by u.i),
       rt.typname::text, rn.nspname::text, rc.relname::text, rc.relkind::text,
       array(select a.attname::text from pg_attribute a
              where a.attrelid = rt.typrelid and a.attnum > 0 and not a.attisdropped
              order by a.attnum),
       array(select format_type(a.atttypid, -1) from pg_attribute a
              where a.attrelid = rt.typrelid and a.attnum > 0 and not a.attisdropped
              order by a.attnum)
from pg_proc p
join pg_namespace n on n.oid = p.pronamespace
join pg_type rt on rt.oid = p.prorettype
left join pg_class rc on rc.oid = rt.typrelid
left join pg_namespace rn on rn.oid = rc.relnamespace
where n.nspname = any($1)
  and p.prokind = 'f'
  and rt.typname not in ('trigger', 'event_trigger', 'internal')
order by n.nspname, p.proname, p.oid";

impl SchemaCache {
    pub async fn load(pool: &Pool, schemas: &[String]) -> Result<Self, ApiError> {
        let client = pool.get().await?;
        let client = client.client();
        let relations = load_relations(client, schemas).await?;
        let foreign_keys = client.query(FOREIGN_KEYS, &[&schemas]).await?.iter().map(foreign_key).collect();
        let mut functions: HashMap<(String, String), Vec<Function>> = HashMap::new();
        for row in client.query(FUNCTIONS, &[&schemas]).await? {
            let function = function(&row, &relations);
            functions.entry((function.schema.clone(), function.name.clone())).or_default().push(function);
        }
        tracing::info!(relations = relations.len(), functions = functions.len(), "schema cache loaded");
        Ok(Self { schemas: schemas.to_vec(), relations, foreign_keys, functions })
    }
}

async fn load_relations(
    client: &impl GenericClient,
    schemas: &[String],
) -> Result<HashMap<(String, String), Arc<Relation>>, ApiError> {
    let mut relations: HashMap<(String, String), Relation> = HashMap::new();
    let mut keys: HashMap<(String, String), Vec<(i32, String)>> = HashMap::new();
    for row in client.query(RELATIONS, &[&schemas]).await? {
        let id: (String, String) = (row.get(0), row.get(1));
        let column = Column { name: row.get(3), sql_type: row.get(4), not_null: row.get(5), has_default: row.get(6) };
        if let Some(position) = row.get::<_, Option<i32>>(7) {
            keys.entry(id.clone()).or_default().push((position, column.name.clone()));
        }
        relations
            .entry(id.clone())
            .or_insert_with(|| Relation {
                schema: id.0,
                name: id.1,
                is_table: row.get(2),
                columns: Vec::new(),
                primary_key: Vec::new(),
            })
            .columns
            .push(column);
    }
    Ok(relations
        .into_iter()
        .map(|(id, mut relation)| {
            let mut key = keys.remove(&id).unwrap_or_default();
            key.sort();
            relation.primary_key = key.into_iter().map(|(_, name)| name).collect();
            (id, Arc::new(relation))
        })
        .collect())
}

fn foreign_key(row: &Row) -> ForeignKey {
    ForeignKey {
        name: row.get(0),
        schema: row.get(1),
        table: row.get(2),
        columns: row.get(3),
        ref_schema: row.get(4),
        ref_table: row.get(5),
        ref_columns: row.get(6),
        unique: row.get(7),
    }
}

fn function(row: &Row, relations: &HashMap<(String, String), Arc<Relation>>) -> Function {
    let schema: String = row.get(0);
    let name: String = row.get(1);
    let defaults = usize::try_from(row.get::<_, i32>(4)).unwrap_or_default();
    let names: Vec<Option<String>> = row.get::<_, Option<Vec<Option<String>>>>(5).unwrap_or_default();
    let modes: Vec<String> = row.get::<_, Option<Vec<String>>>(6).unwrap_or_default();
    let types: Vec<String> = row.get(7);

    let mut args = Vec::new();
    let mut outputs = Vec::new();
    for (i, sql_type) in types.into_iter().enumerate() {
        let mode = modes.get(i).map_or("i", String::as_str);
        let arg_name = names.get(i).cloned().flatten().unwrap_or_default();
        if matches!(mode, "o" | "b" | "t") {
            let column_name = if arg_name.is_empty() { format!("column{}", i + 1) } else { arg_name.clone() };
            outputs.push(Column { name: column_name, sql_type: sql_type.clone(), not_null: false, has_default: false });
        }
        if matches!(mode, "i" | "b" | "v") {
            args.push(Argument { name: arg_name, sql_type, has_default: false, variadic: mode == "v" });
        }
    }
    let first_default = args.len().saturating_sub(defaults);
    args.iter_mut().skip(first_default).for_each(|a| a.has_default = true);

    let type_name: String = row.get(8);
    let attributes: Vec<String> = row.get(12);
    let attribute_types: Vec<String> = row.get(13);
    let synthetic = |columns: Vec<Column>| {
        Returns::Row(Arc::new(Relation {
            schema: schema.clone(),
            name: name.clone(),
            is_table: false,
            columns,
            primary_key: Vec::new(),
        }))
    };
    let returns = if type_name == "void" {
        Returns::Void
    } else if type_name == "record" && outputs.len() > 1 || modes.iter().any(|m| m == "t") && !outputs.is_empty() {
        synthetic(outputs)
    } else if !attributes.is_empty() {
        let exposed = row
            .get::<_, Option<String>>(9)
            .zip(row.get::<_, Option<String>>(10))
            .filter(|_| row.get::<_, Option<String>>(11).is_some_and(|kind| kind != "c"))
            .and_then(|id| relations.get(&id));
        match exposed {
            Some(relation) => Returns::Row(Arc::clone(relation)),
            None => synthetic(
                attributes
                    .into_iter()
                    .zip(attribute_types)
                    .map(|(name, sql_type)| Column { name, sql_type, not_null: false, has_default: false })
                    .collect(),
            ),
        }
    } else {
        Returns::Scalar
    };

    Function { schema, name, args, returns, returns_set: row.get(3), volatile: row.get(2) }
}
