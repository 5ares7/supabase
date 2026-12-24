//! Catalog introspection that fills the [`SchemaCache`].

use std::{collections::HashMap, sync::Arc};

use deadpool_postgres::Pool;
use tokio_postgres::{GenericClient, Row};

use super::{
    Argument, Column, ComputedField, ComputedRelationship, ForeignKey, Function, Relation, Returns, SchemaCache,
    view::{self, KeyColumns, View},
};
use crate::error::ApiError;

const RELATIONS: &str = r"
select n.nspname::text, c.relname::text, c.relkind in ('r', 'p'),
       a.attname::text, format_type(a.atttypid, -1),
       a.attnotnull, a.atthasdef or a.attidentity <> '',
       array_position(i.indkey::int2[], a.attnum),
       a.attgenerated <> '' or a.attidentity = 'a'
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
                  and (x.indkey::int2[])[0:x.indnkeyatts - 1] <@ k.conkey),
       k.conrelid, k.conkey, k.confrelid, k.confkey
from pg_constraint k
join pg_class c on c.oid = k.conrelid
join pg_namespace n on n.oid = c.relnamespace
join pg_class f on f.oid = k.confrelid
join pg_namespace fn on fn.oid = f.relnamespace
where k.contype = 'f' and k.conparentid = 0
order by k.conname";

const VIEWS: &str = r"
select c.oid, n.nspname::text, c.relname::text, r.ev_action::text,
       array(select a.attname::text from pg_attribute a
              where a.attrelid = c.oid and a.attnum > 0 and not a.attisdropped
              order by a.attnum)
from pg_class c
join pg_namespace n on n.oid = c.relnamespace
join pg_rewrite r on r.ev_class = c.oid and r.ev_type = '1'
where c.relkind in ('v', 'm') and n.nspname not in ('pg_catalog', 'information_schema')";

/// Functions of one argument whose type is the row of an exposed relation.
/// The last columns name the relation returned, when it is one.
const ROW_FUNCTIONS: &str = r"
select n.nspname::text, p.proname::text, an.nspname::text, ac.relname::text,
       rn.nspname::text, rc.relname::text, p.proretset, p.prorows = 1,
       format_type(p.prorettype, -1), rt.typtype = 'p'
from pg_proc p
join pg_namespace n on n.oid = p.pronamespace
join pg_type at on at.oid = p.proargtypes[0]
join pg_class ac on ac.oid = at.typrelid and ac.relkind in ('r', 'p', 'v', 'm', 'f')
join pg_namespace an on an.oid = ac.relnamespace
join pg_type rt on rt.oid = p.prorettype
left join pg_class rc on rc.oid = rt.typrelid and rc.relkind in ('r', 'p', 'v', 'm', 'f')
left join pg_namespace rn on rn.oid = rc.relnamespace
where p.prokind = 'f' and p.pronargs = 1 and p.proargmodes is null
  and n.nspname = any($1) and an.nspname = any($1)
order by n.nspname, p.proname";

const TIMEZONES: &str = "select name::text from pg_timezone_names";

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
        let foreign_keys = load_foreign_keys(client, &relations).await?;
        let mut functions: HashMap<(String, String), Vec<Function>> = HashMap::new();
        for row in client.query(FUNCTIONS, &[&schemas]).await? {
            let function = function(&row, &relations);
            functions.entry((function.schema.clone(), function.name.clone())).or_default().push(function);
        }
        let mut cache = Self { schemas: schemas.to_vec(), relations, foreign_keys, functions, ..Self::default() };
        for row in client.query(ROW_FUNCTIONS, &[&schemas]).await? {
            cache.add_row_function(&row);
        }
        cache.timezones = client.query(TIMEZONES, &[]).await?.iter().map(|row| row.get(0)).collect();
        tracing::info!(relations = cache.relations.len(), functions = cache.functions.len(), "schema cache loaded");
        Ok(cache)
    }

    /// Classify a function of a row: a relationship when it returns rows of an
    /// exposed relation, a computed field when it returns a single value.
    fn add_row_function(&mut self, row: &Row) {
        let (schema, name): (String, String) = (row.get(0), row.get(1));
        let origin: (String, String) = (row.get(2), row.get(3));
        let returned: Option<(String, String)> = row.get::<_, Option<String>>(4).zip(row.get::<_, Option<String>>(5));
        let (returns_set, one_row, pseudo): (bool, bool, bool) = (row.get(6), row.get(7), row.get(9));
        match returned {
            Some(target) => {
                if self.relations.contains_key(&target) {
                    let to_one = !returns_set || one_row;
                    let relationship = ComputedRelationship { name, schema, target, to_one };
                    self.computed_relationships.entry(origin).or_default().push(relationship);
                }
            }
            None if !returns_set && !pseudo => {
                let field = ComputedField { name, schema, sql_type: row.get(8) };
                self.computed_fields.entry(origin).or_default().push(field);
            }
            None => {}
        }
    }
}

/// Foreign keys between exposed relations: the declared ones and the ones they
/// imply for views, whose base tables need not be exposed.
async fn load_foreign_keys(
    client: &impl GenericClient,
    relations: &HashMap<(String, String), Arc<Relation>>,
) -> Result<Vec<ForeignKey>, ApiError> {
    let keys: Vec<(KeyColumns, ForeignKey)> = client
        .query(FOREIGN_KEYS, &[])
        .await?
        .iter()
        .map(|row| {
            let columns = KeyColumns {
                relation: row.get(8),
                numbers: row.get(9),
                ref_relation: row.get(10),
                ref_numbers: row.get(11),
            };
            (columns, foreign_key(row))
        })
        .collect();
    let views: HashMap<u32, View> = client
        .query(VIEWS, &[])
        .await?
        .iter()
        .map(|row| {
            let origins = view::origins(row.get(3));
            (row.get(0), View { schema: row.get(1), name: row.get(2), columns: row.get(4), origins })
        })
        .collect();
    let mut found = view::derive(&views, &keys);
    found.extend(keys.into_iter().map(|(_, key)| key));
    let exposed = |schema: &str, name: &str| relations.contains_key(&(schema.to_owned(), name.to_owned()));
    found.retain(|k| exposed(&k.schema, &k.table) && exposed(&k.ref_schema, &k.ref_table));
    found.sort_by(|a, b| (&a.name, &a.table, &a.ref_table).cmp(&(&b.name, &b.table, &b.ref_table)));
    Ok(found)
}

async fn load_relations(
    client: &impl GenericClient,
    schemas: &[String],
) -> Result<HashMap<(String, String), Arc<Relation>>, ApiError> {
    let mut relations: HashMap<(String, String), Relation> = HashMap::new();
    let mut keys: HashMap<(String, String), Vec<(i32, String)>> = HashMap::new();
    for row in client.query(RELATIONS, &[&schemas]).await? {
        let id: (String, String) = (row.get(0), row.get(1));
        let column = Column {
            name: row.get(3),
            sql_type: row.get(4),
            not_null: row.get(5),
            has_default: row.get(6),
            generated: row.get(8),
        };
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
            outputs.push(Column {
                name: column_name,
                sql_type: sql_type.clone(),
                not_null: false,
                has_default: false,
                generated: false,
            });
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
                    .map(|(name, sql_type)| Column {
                        name,
                        sql_type,
                        not_null: false,
                        has_default: false,
                        generated: false,
                    })
                    .collect(),
            ),
        }
    } else {
        Returns::Scalar
    };

    Function { schema, name, args, returns, returns_set: row.get(3), volatile: row.get(2) }
}
