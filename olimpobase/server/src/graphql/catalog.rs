//! What one role may see of the exposed schemas, read from the Postgres
//! catalog inside a transaction that already runs as that role.

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value};
use tokio_postgres::{GenericClient, Row};

use super::{directive, naming};
use crate::error::ApiError;

const DEFAULT_MAX_ROWS: i64 = 30;

/// Type names the API defines itself; tables and enums cannot take them.
const RESERVED: [&str; 19] = [
    "Query",
    "Mutation",
    "Subscription",
    "Node",
    "PageInfo",
    "OrderByDirection",
    "FilterIs",
    "Int",
    "Float",
    "String",
    "Boolean",
    "ID",
    "Cursor",
    "UUID",
    "BigInt",
    "BigFloat",
    "Date",
    "Datetime",
    "Time",
];
const RESERVED_SCALARS: [&str; 2] = ["JSON", "Opaque"];
/// Appended to a table's type name to name its companion types.
const DERIVED: [&str; 10] = [
    "",
    "Connection",
    "Edge",
    "Filter",
    "OrderBy",
    "InsertInput",
    "UpdateInput",
    "InsertResponse",
    "UpdateResponse",
    "DeleteResponse",
];

const RELATIONS: &str = r"
select c.oid, n.nspname::text, c.relname::text, c.relkind in ('r', 'p'),
       obj_description(c.oid, 'pg_class'), obj_description(n.oid, 'pg_namespace'),
       pg_relation_is_updatable(c.oid, true)::int4, has_table_privilege(c.oid, 'DELETE'),
       a.attname::text, format_type(a.atttypid, -1), a.attnotnull,
       a.attgenerated <> '' or a.attidentity = 'a',
       coalesce(e.typname, t.typname)::text, e.oid is not null, coalesce(e.oid, t.oid),
       has_column_privilege(c.oid, a.attnum, 'SELECT'), has_column_privilege(c.oid, a.attnum, 'INSERT'),
       has_column_privilege(c.oid, a.attnum, 'UPDATE'), col_description(c.oid, a.attnum),
       array_position(i.indkey::int2[], a.attnum)
from pg_class c
join pg_namespace n on n.oid = c.relnamespace
join pg_attribute a on a.attrelid = c.oid and a.attnum > 0 and not a.attisdropped
join pg_type t on t.oid = a.atttypid
left join pg_type e on e.oid = t.typelem and t.typcategory = 'A'
left join pg_index i on i.indrelid = c.oid and i.indisprimary
where n.nspname = any($1) and has_schema_privilege(n.oid, 'USAGE')
  and c.relkind in ('r', 'p', 'v', 'm', 'f') and not c.relispartition
order by array_position($1, n.nspname::text), c.relname, a.attnum";

const FOREIGN_KEYS: &str = r"
select obj_description(k.oid, 'pg_constraint'), k.conrelid, k.confrelid,
       (select array_agg(a.attname::text order by u.i)
          from unnest(k.conkey) with ordinality u(num, i)
          join pg_attribute a on a.attrelid = k.conrelid and a.attnum = u.num),
       (select array_agg(a.attname::text order by u.i)
          from unnest(k.confkey) with ordinality u(num, i)
          join pg_attribute a on a.attrelid = k.confrelid and a.attnum = u.num),
       exists (select 1 from pg_index x
                where x.indrelid = k.conrelid and x.indisunique and x.indpred is null
                  and x.indexprs is null
                  and (x.indkey::int2[])[0:x.indnkeyatts - 1] <@ k.conkey)
from pg_constraint k
where k.contype = 'f' and k.conparentid = 0
order by k.conname";

const ENUMS: &str = r"
select t.oid, t.typname::text, obj_description(t.oid, 'pg_type'), obj_description(t.typnamespace, 'pg_namespace'),
       array(select enumlabel::text from pg_enum where enumtypid = t.oid order by enumsortorder)
from pg_type t where t.typtype = 'e'";

const FUNCTIONS: &str = r"
select n.nspname::text, p.proname::text, p.provolatile = 'v', p.proretset, p.pronargdefaults::int4,
       p.proargnames,
       array(select format_type(u.t, -1) from unnest(p.proargtypes::oid[]) with ordinality u(t, i) order by u.i),
       array(select coalesce(e.typname, a.typname)::text || case when e.oid is null then '' else '[]' end
               from unnest(p.proargtypes::oid[]) with ordinality u(t, i)
               join pg_type a on a.oid = u.t
               left join pg_type e on e.oid = a.typelem and a.typcategory = 'A'
              order by u.i),
       coalesce(re.typname, r.typname)::text, re.oid is not null, coalesce(re.typtype, r.typtype)::text,
       r.typrelid, obj_description(p.oid, 'pg_proc'), obj_description(n.oid, 'pg_namespace'),
       coalesce(p.proargmodes::text[], '{}'), p.provariadic <> 0,
       (select count(*) from pg_proc o where o.pronamespace = p.pronamespace and o.proname = p.proname) > 1
from pg_proc p
join pg_namespace n on n.oid = p.pronamespace
join pg_type r on r.oid = p.prorettype
left join pg_type re on re.oid = r.typelem and r.typcategory = 'A'
where n.nspname = any($1) and p.prokind = 'f'
  and has_schema_privilege(n.oid, 'USAGE') and has_function_privilege(p.oid, 'EXECUTE')
order by array_position($1, n.nspname::text), p.proname";

/// The GraphQL scalar a SQL type is exposed as.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Scalar {
    Int,
    Float,
    String,
    Boolean,
    Uuid,
    BigInt,
    BigFloat,
    Date,
    Datetime,
    Time,
    Json,
    Enum(u32),
    Opaque,
}

impl Scalar {
    fn of(type_name: &str, oid: u32, enums: &HashMap<u32, Enum>) -> Self {
        match type_name {
            "int2" | "int4" => Self::Int,
            "int8" => Self::BigInt,
            "float4" | "float8" => Self::Float,
            "numeric" => Self::BigFloat,
            "bool" => Self::Boolean,
            "text" | "varchar" | "bpchar" | "name" | "citext" => Self::String,
            "uuid" => Self::Uuid,
            "date" => Self::Date,
            "timestamp" | "timestamptz" => Self::Datetime,
            "time" | "timetz" => Self::Time,
            "json" | "jsonb" => Self::Json,
            _ if enums.contains_key(&oid) => Self::Enum(oid),
            _ => Self::Opaque,
        }
    }

    /// Whether values have a total order, so they can be sorted and compared.
    pub fn is_ordered(&self) -> bool {
        !matches!(self, Self::Json | Self::Opaque | Self::Boolean | Self::Uuid)
    }

    pub fn is_sortable(&self) -> bool {
        !matches!(self, Self::Json | Self::Opaque)
    }
}

/// A SQL type as GraphQL sees it.
#[derive(Clone, Debug)]
pub struct Kind {
    pub scalar: Scalar,
    pub array: bool,
    /// From `format_type`, hence a trusted SQL fragment.
    pub sql_type: String,
}

impl Kind {
    /// The element type of an array, the type itself otherwise.
    pub fn element_type(&self) -> &str {
        self.sql_type.strip_suffix("[]").unwrap_or(&self.sql_type)
    }
}

#[derive(Debug)]
pub struct Enum {
    pub name: String,
    /// `(SQL label, GraphQL value)`.
    pub values: Vec<(String, String)>,
}

#[derive(Debug)]
pub struct Column {
    pub name: String,
    pub field: String,
    pub kind: Kind,
    pub not_null: bool,
    pub select: bool,
    pub insert: bool,
    pub update: bool,
    pub description: Option<String>,
}

#[derive(Debug)]
pub struct Table {
    pub oid: u32,
    pub schema: String,
    pub name: String,
    pub type_name: String,
    pub columns: Vec<Column>,
    /// Indexes into `columns`, in key order.
    pub primary_key: Vec<usize>,
    pub insert: bool,
    pub update: bool,
    pub delete: bool,
    pub total_count: bool,
    pub max_rows: i64,
    directive: Map<String, Value>,
    inflect: bool,
}

impl Table {
    pub fn column(&self, name: &str) -> Option<usize> {
        self.columns.iter().position(|c| c.name == name)
    }
}

/// A foreign key, real or declared by a comment directive.
#[derive(Debug)]
pub struct Relationship {
    pub from: usize,
    pub to: usize,
    /// `(column of from, column of to)`, as column indexes.
    pub pairs: Vec<(usize, usize)>,
    pub unique: bool,
    /// Field on `from` naming the row of `to`.
    pub foreign_name: String,
    /// Field on `to` naming the rows of `from`.
    pub local_name: String,
}

#[derive(Debug)]
pub struct Argument {
    pub name: String,
    pub field: String,
    pub kind: Kind,
    pub has_default: bool,
}

#[derive(Debug)]
pub enum Returns {
    Scalar(Kind),
    Row(usize),
}

#[derive(Debug)]
pub struct Function {
    pub schema: String,
    pub name: String,
    pub field: String,
    pub args: Vec<Argument>,
    pub returns: Returns,
    pub set: bool,
    pub volatile: bool,
    pub description: Option<String>,
}

#[derive(Debug, Default)]
pub struct Catalog {
    pub tables: Vec<Table>,
    pub relationships: Vec<Relationship>,
    pub functions: Vec<Function>,
    pub enums: HashMap<u32, Enum>,
}

impl Catalog {
    pub async fn load(client: &impl GenericClient, schemas: &[String]) -> Result<Self, ApiError> {
        let mut enums: HashMap<u32, Enum> =
            client.query(ENUMS, &[]).await?.iter().map(|row| (row.get(0), enum_type(row))).collect();
        // What GraphQL cannot name is exposed as `Opaque`.
        enums.retain(|_, e| {
            naming::is_name(&e.name) && !is_reserved(&e.name) && e.values.iter().all(|(_, v)| naming::is_name(v))
        });
        let tables = tables(&client.query(RELATIONS, &[&schemas]).await?, &enums);
        let relationships = relationships(&tables, &client.query(FOREIGN_KEYS, &[]).await?);
        let functions = client
            .query(FUNCTIONS, &[&schemas])
            .await?
            .iter()
            .filter_map(|row| function(row, &tables, &enums))
            .collect();
        Ok(Self { tables, relationships, functions, enums })
    }
}

fn enum_type(row: &Row) -> Enum {
    let name: String = row.get(1);
    let own = directive::parse(row.get::<_, Option<&str>>(2));
    let inflect = directive::flag(&directive::parse(row.get::<_, Option<&str>>(3)), "inflect_names");
    let mappings = own.get("mappings").and_then(Value::as_object);
    let values = row
        .get::<_, Vec<String>>(4)
        .into_iter()
        .map(|label| {
            let mapped = mappings.and_then(|m| m.get(&label)).and_then(Value::as_str).map(str::to_owned);
            let value = mapped.unwrap_or_else(|| label.clone());
            (label, value)
        })
        .collect();
    Enum { name: directive::string(&own, "name").unwrap_or_else(|| naming::type_name(&name, inflect)), values }
}

fn is_reserved(name: &str) -> bool {
    RESERVED.contains(&name) || RESERVED_SCALARS.contains(&name)
}

/// The tables with a primary key the role can read, the only ones exposed.
fn tables(rows: &[Row], enums: &HashMap<u32, Enum>) -> Vec<Table> {
    let mut all: Vec<(Table, Vec<(i32, usize)>)> = Vec::new();
    for row in rows {
        let oid: u32 = row.get(0);
        if all.last().is_none_or(|(t, _)| t.oid != oid) {
            all.push((table(row), Vec::new()));
        }
        let Some((table, key)) = all.last_mut() else { continue };
        let name: String = row.get(8);
        let own = directive::parse(row.get::<_, Option<&str>>(18));
        let generated: bool = row.get(11);
        let array: bool = row.get(13);
        if let Some(position) = row.get::<_, Option<i32>>(19) {
            key.push((position, table.columns.len()));
        }
        table.columns.push(Column {
            field: directive::string(&own, "name").unwrap_or_else(|| naming::field_name(&name, table.inflect)),
            kind: Kind { scalar: Scalar::of(row.get(12), row.get(14), enums), array, sql_type: row.get(9) },
            not_null: row.get(10),
            select: row.get(15),
            insert: !generated && row.get::<_, bool>(16),
            update: !generated && row.get::<_, bool>(17),
            description: directive::string(&own, "description"),
            name,
        });
    }
    let mut taken: HashSet<String> = enums.values().map(|e| e.name.clone()).collect();
    let mut roots = HashSet::new();
    all.into_iter()
        .filter_map(|(mut table, mut key)| {
            key.sort_unstable();
            table.primary_key = key.into_iter().map(|(_, column)| column).collect();
            // Views and foreign tables declare their key in the comment.
            if table.primary_key.is_empty() {
                let declared = table.directive.get("primary_key_columns").and_then(Value::as_array);
                table.primary_key = declared
                    .into_iter()
                    .flatten()
                    .map(|c| c.as_str().and_then(|c| table.column(c)))
                    .collect::<Option<Vec<_>>>()
                    .unwrap_or_default();
            }
            let readable = !table.primary_key.is_empty() && table.primary_key.iter().all(|&c| table.columns[c].select);
            if !readable {
                return None;
            }
            let names = DERIVED.map(|suffix| format!("{}{suffix}", table.type_name));
            if !naming::is_name(&table.type_name)
                || is_reserved(&table.type_name)
                || names.iter().any(|n| taken.contains(n))
                || !roots.insert(naming::lower_first(&table.type_name))
            {
                tracing::warn!(table = %table.name, schema = %table.schema, "not exposed: unusable or repeated name");
                return None;
            }
            taken.extend(names);
            let mut fields = HashSet::new();
            for column in &mut table.columns {
                if !naming::is_name(&column.field) || !fields.insert(column.field.clone()) {
                    tracing::warn!(table = %table.name, column = %column.name, "column not exposed: unusable name");
                    column.select = false;
                    column.insert = false;
                    column.update = false;
                }
            }
            table.insert &= table.columns.iter().any(|c| c.insert);
            table.update &= table.columns.iter().any(|c| c.update);
            Some(table)
        })
        .collect()
}

fn table(row: &Row) -> Table {
    let name: String = row.get(2);
    let is_table: bool = row.get(3);
    let own = directive::parse(row.get::<_, Option<&str>>(4));
    let schema = directive::parse(row.get::<_, Option<&str>>(5));
    let inflect = directive::flag(&schema, "inflect_names");
    // Bits of `pg_relation_is_updatable`: the rule numbers of the commands.
    let updatable: i32 = row.get(6);
    let max_rows = |d: &Map<String, Value>| d.get("max_rows").and_then(Value::as_i64);
    Table {
        oid: row.get(0),
        schema: row.get(1),
        type_name: directive::string(&own, "name").unwrap_or_else(|| naming::type_name(&name, inflect)),
        columns: Vec::new(),
        primary_key: Vec::new(),
        insert: is_table || updatable & (1 << 3) != 0,
        update: is_table || updatable & (1 << 2) != 0,
        delete: (is_table || updatable & (1 << 4) != 0) && row.get::<_, bool>(7),
        total_count: own.get("totalCount").and_then(|t| t.get("enabled")).and_then(Value::as_bool).unwrap_or(false),
        max_rows: max_rows(&own).or_else(|| max_rows(&schema)).unwrap_or(DEFAULT_MAX_ROWS).max(0),
        directive: own,
        inflect,
        name,
    }
}

struct Names {
    foreign: Option<String>,
    local: Option<String>,
}

fn relationships(tables: &[Table], foreign_keys: &[Row]) -> Vec<Relationship> {
    let by_oid: HashMap<u32, usize> = tables.iter().enumerate().map(|(i, t)| (t.oid, i)).collect();
    let mut found = Vec::new();
    for row in foreign_keys {
        let (Some(&from), Some(&to)) = (by_oid.get(&row.get(1)), by_oid.get(&row.get(2))) else {
            continue;
        };
        let comment = directive::parse(row.get::<_, Option<&str>>(0));
        let names = Names {
            foreign: directive::string(&comment, "foreign_name"),
            local: directive::string(&comment, "local_name"),
        };
        found.extend(relationship(
            tables,
            from,
            to,
            &row.get::<_, Vec<String>>(3),
            &row.get::<_, Vec<String>>(4),
            row.get(5),
            names,
        ));
    }
    for (from, table) in tables.iter().enumerate() {
        let declared = table.directive.get("foreign_keys").and_then(Value::as_array);
        for key in declared.into_iter().flatten().filter_map(Value::as_object) {
            let text = |name: &str| directive::string(key, name);
            let list = |name: &str| -> Vec<String> {
                let values = key.get(name).and_then(Value::as_array);
                values.into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect()
            };
            let target = tables.iter().position(|t| {
                Some(&t.schema) == text("foreign_schema").as_ref() && Some(&t.name) == text("foreign_table").as_ref()
            });
            let names = Names { foreign: text("foreign_name"), local: text("local_name") };
            let built = target.and_then(|to| {
                relationship(tables, from, to, &list("local_columns"), &list("foreign_columns"), false, names)
            });
            if built.is_none() {
                tracing::warn!(table = %table.name, "ignoring a foreign key directive that does not resolve");
            }
            found.extend(built);
        }
    }
    found
}

/// `None` when a column of the key is missing or hidden from the role.
fn relationship(
    tables: &[Table],
    from: usize,
    to: usize,
    local: &[String],
    foreign: &[String],
    unique: bool,
    names: Names,
) -> Option<Relationship> {
    let visible = |table: &Table, name: &str| table.column(name).filter(|&c| table.columns[c].select);
    let pairs: Vec<(usize, usize)> = local
        .iter()
        .zip(foreign)
        .map(|(l, f)| Some((visible(&tables[from], l)?, visible(&tables[to], f)?)))
        .collect::<Option<_>>()?;
    if pairs.is_empty() || local.len() != foreign.len() {
        return None;
    }
    let to_one = naming::lower_first(&tables[to].type_name);
    let many = naming::lower_first(&tables[from].type_name);
    Some(Relationship {
        from,
        to,
        pairs,
        unique,
        foreign_name: names.foreign.unwrap_or(to_one),
        local_name: names.local.unwrap_or_else(|| if unique { many } else { format!("{many}Collection") }),
    })
}

/// `None` for functions `pg_graphql` does not expose either.
fn function(row: &Row, tables: &[Table], enums: &HashMap<u32, Enum>) -> Option<Function> {
    let name: String = row.get(1);
    let names: Vec<String> = row.get::<_, Option<Vec<String>>>(5).unwrap_or_default();
    let sql_types: Vec<String> = row.get(6);
    let type_names: Vec<String> = row.get(7);
    let modes: Vec<String> = row.get(14);
    let (variadic, overloaded): (bool, bool) = (row.get(15), row.get(16));
    if variadic || overloaded || modes.iter().any(|m| m != "i") || names.len() < sql_types.len() {
        return None;
    }
    let own = directive::parse(row.get::<_, Option<&str>>(12));
    let inflect = directive::flag(&directive::parse(row.get::<_, Option<&str>>(13)), "inflect_names");
    let first_default = sql_types.len().saturating_sub(usize::try_from(row.get::<_, i32>(4)).ok()?);
    let mut args = Vec::new();
    for (i, (sql_type, type_name)) in sql_types.into_iter().zip(type_names).enumerate() {
        let array = type_name.ends_with("[]");
        let scalar = Scalar::of(type_name.trim_end_matches("[]"), 0, enums);
        let field = naming::field_name(&names[i], inflect);
        // Composite, enum and other exotic arguments are not supported.
        if scalar == Scalar::Opaque || !naming::is_name(&field) {
            return None;
        }
        let kind = Kind { scalar, array, sql_type };
        args.push(Argument { name: names[i].clone(), field, kind, has_default: i >= first_default });
    }
    let return_name: String = row.get(8);
    let array: bool = row.get(9);
    let category: String = row.get(10);
    let relation: u32 = row.get(11);
    let returns = if category == "c" {
        Returns::Row(tables.iter().position(|t| t.oid == relation).filter(|_| !array)?)
    } else if category == "p" || return_name == "void" {
        return None;
    } else {
        let scalar = Scalar::of(&return_name, 0, enums);
        Returns::Scalar(Kind { scalar, array, sql_type: String::new() })
    };
    let field = directive::string(&own, "name").unwrap_or_else(|| naming::field_name(&name, inflect));
    naming::is_name(&field).then(|| Function {
        schema: row.get(0),
        name,
        field,
        args,
        returns,
        set: row.get(3),
        volatile: row.get(2),
        description: directive::string(&own, "description"),
    })
}
