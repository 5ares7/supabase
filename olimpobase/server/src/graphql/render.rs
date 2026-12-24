//! SQL that builds the JSON of a selection in one statement: related rows are
//! correlated subqueries, so nesting never adds round trips. Identifiers and
//! type names come from the catalog; every value is a bind parameter.

use serde_json::{Map, Value};

use super::{
    catalog::{Catalog, Column, Kind, Scalar, Table},
    collect::Selected,
    error::{GraphQlError, fail},
    filter,
    node_id::decode_array,
};
use crate::sql::{Binds, qualified, quote_ident};

/// Helper columns of a page, named not to collide with table columns.
const ROW_NUMBER: &str = "\"_ob_rn\"";
const CURSOR: &str = "\"_ob_cursor\"";

pub struct Renderer<'c> {
    pub catalog: &'c Catalog,
    pub binds: Binds,
    aliases: usize,
}

/// One term of an `order by`.
#[derive(Clone, Copy)]
struct Term {
    column: usize,
    descending: bool,
    nulls_first: bool,
}

impl Term {
    fn reversed(self) -> Self {
        Self { descending: !self.descending, nulls_first: !self.nulls_first, ..self }
    }
}

/// The rows a connection pages over.
pub struct Source<'a> {
    pub table: usize,
    /// A `from` item: the table, or the result of a function.
    pub from: String,
    /// Relationship and parent alias, for the rows related to a parent.
    pub parent: Option<(usize, &'a str)>,
}

/// `(select row_to_json(..))` over named expressions, keeping their order.
pub fn json_object(fields: &[(&str, String)]) -> String {
    let columns: Vec<String> = fields.iter().map(|(key, sql)| format!("{sql} as {}", quote_ident(key))).collect();
    format!("(select row_to_json(_o) from (select {}) as _o)", columns.join(", "))
}

fn base64(json: &str) -> String {
    format!("translate(encode(convert_to(({json})::text, 'utf8'), 'base64'), E'\\n', '')")
}

fn and(conditions: &[String]) -> String {
    if conditions.is_empty() { String::new() } else { format!(" where {}", conditions.join(" and ")) }
}

impl<'c> Renderer<'c> {
    pub fn new(catalog: &'c Catalog) -> Self {
        Self { catalog, binds: Binds::default(), aliases: 0 }
    }

    pub fn alias(&mut self) -> String {
        self.aliases += 1;
        format!("_t{}", self.aliases)
    }

    pub fn table_name(&self, table: usize) -> String {
        let table = &self.catalog.tables[table];
        qualified(&table.schema, &table.name)
    }

    /// The columns the role can read, which is all a statement may carry.
    pub fn readable(table: &Table, alias: &str) -> String {
        let columns = table.columns.iter().filter(|c| c.select);
        columns.map(|c| format!("{alias}.{}", quote_ident(&c.name))).collect::<Vec<_>>().join(", ")
    }

    /// A value as text cast to `kind`; `null` stays null.
    pub fn value(&mut self, kind: &Kind, value: &Value) -> String {
        if kind.array && !value.is_null() {
            let element = Kind { array: false, sql_type: kind.element_type().to_owned(), ..kind.clone() };
            let items = value.as_array().map_or(std::slice::from_ref(value), Vec::as_slice);
            let items: Vec<String> = items.iter().map(|i| self.value(&element, i)).collect();
            return format!("array[{}]::{}[]", items.join(", "), element.sql_type);
        }
        match value {
            Value::Null => format!("null::{}", kind.sql_type),
            value => {
                let text = self.text_of(kind, value);
                format!("{}::{}", self.binds.text(text), kind.sql_type)
            }
        }
    }

    /// The SQL spelling of a coerced value.
    pub fn text_of(&self, kind: &Kind, value: &Value) -> String {
        let text = match value {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        };
        if let Scalar::Enum(oid) = kind.scalar
            && let Some(labels) = self.catalog.enums.get(&oid)
            && let Some((label, _)) = labels.values.iter().find(|(_, v)| *v == text)
        {
            return label.clone();
        }
        text
    }

    /// An expression of `kind` as the response spells it.
    pub fn output(&mut self, kind: &Kind, expression: String) -> String {
        let suffix = if kind.array { "[]" } else { "" };
        match kind.scalar {
            // Strings keep every digit, and JSON documents their spelling.
            Scalar::BigInt | Scalar::BigFloat | Scalar::Json => format!("{expression}::text{suffix}"),
            Scalar::Enum(oid) => {
                let renamed: Vec<(String, String)> = self.catalog.enums.get(&oid).map_or_else(Vec::new, |e| {
                    e.values.iter().filter(|(label, value)| label != value).cloned().collect()
                });
                if renamed.is_empty() {
                    return expression;
                }
                let one = if kind.array { "_e".to_owned() } else { expression.clone() };
                let cases: Vec<String> = renamed
                    .into_iter()
                    .map(|(label, value)| format!("when {} then {}", self.binds.text(label), self.binds.text(value)))
                    .collect();
                let mapped = format!("case {one}::text {} else {one}::text end", cases.join(" "));
                if kind.array {
                    format!("(select array_agg({mapped}) from unnest({expression}) as _e)")
                } else {
                    mapped
                }
            }
            _ => expression,
        }
    }

    fn column(&mut self, column: &Column, alias: &str) -> String {
        self.output(&column.kind, format!("{alias}.{}", quote_ident(&column.name)))
    }

    fn node_id(&mut self, table: &Table, alias: &str) -> String {
        let mut parts = vec![self.binds.text(table.schema.clone()), self.binds.text(table.name.clone())];
        parts.extend(table.primary_key.iter().map(|&c| format!("{alias}.{}", quote_ident(&table.columns[c].name))));
        base64(&format!("jsonb_build_array({})", parts.join(", ")))
    }

    /// The JSON of the row `alias` of `table`.
    pub fn node(&mut self, table: usize, alias: &str, selections: &[Selected]) -> Result<String, GraphQlError> {
        use super::types::Resolve;
        let catalog = self.catalog;
        let row = &catalog.tables[table];
        let mut fields = Vec::with_capacity(selections.len());
        for selected in selections {
            let sql = match selected.resolve {
                Resolve::Column(index) => self.column(&row.columns[index], alias),
                Resolve::NodeId => self.node_id(row, alias),
                Resolve::ToOne(index) => self.single(table, alias, index, selected)?,
                Resolve::ToMany(index) => {
                    let target = catalog.relationships[index].from;
                    let source = Source { table: target, from: self.table_name(target), parent: Some((index, alias)) };
                    self.connection(&source, &selected.args, &selected.children)?
                }
                _ => self.binds.text(selected.type_name.clone()),
            };
            fields.push((selected.key.as_str(), sql));
        }
        Ok(json_object(&fields))
    }

    /// The single row related to `alias`, from either end of the key.
    fn single(&mut self, table: usize, alias: &str, index: usize, selected: &Selected) -> Result<String, GraphQlError> {
        let relationship = &self.catalog.relationships[index];
        let forward = relationship.from == table && selected.name == relationship.foreign_name;
        let target = if forward { relationship.to } else { relationship.from };
        let child = self.alias();
        let join = self.join(index, forward, alias, &child).join(" and ");
        let node = self.node(target, &child, &selected.children)?;
        Ok(format!("(select {node} from {} as {child} where {join} limit 1)", self.table_name(target)))
    }

    /// Conditions tying `child` to `parent`; `forward` when the parent holds
    /// the foreign key.
    fn join(&self, index: usize, forward: bool, parent: &str, child: &str) -> Vec<String> {
        let relationship = &self.catalog.relationships[index];
        let (from, to) = (&self.catalog.tables[relationship.from], &self.catalog.tables[relationship.to]);
        relationship
            .pairs
            .iter()
            .map(|&(f, t)| {
                let (f, t) = (quote_ident(&from.columns[f].name), quote_ident(&to.columns[t].name));
                if forward { format!("{child}.{t} = {parent}.{f}") } else { format!("{child}.{f} = {parent}.{t}") }
            })
            .collect()
    }

    /// The requested order followed by the primary key, which makes it total.
    fn terms(&self, table: &Table, order_by: Option<&Value>) -> Result<Vec<Term>, GraphQlError> {
        let mut terms: Vec<Term> = Vec::new();
        let objects = order_by.and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_object);
        for (field, direction) in objects.flatten() {
            let column = table.columns.iter().position(|c| c.field == *field);
            let (Some(column), Some(direction)) = (column, direction.as_str()) else {
                return fail(format!("cannot order by {field}"));
            };
            terms.push(Term {
                column,
                descending: direction.starts_with("Desc"),
                nulls_first: direction.ends_with("NullsFirst"),
            });
        }
        for &column in &table.primary_key {
            if terms.iter().all(|t| t.column != column) {
                terms.push(Term { column, descending: false, nulls_first: false });
            }
        }
        Ok(terms)
    }

    /// Rows that come strictly after `cursor` in the order of `terms`.
    fn after(&mut self, table: &Table, alias: &str, terms: &[Term], cursor: &str) -> Result<String, GraphQlError> {
        let values = decode_array(cursor).filter(|v| v.len() == terms.len());
        let Some(values) = values else { return fail("invalid cursor for this ordering") };
        let mut alternatives = Vec::new();
        let mut equal: Vec<String> = Vec::new();
        for (term, value) in terms.iter().zip(values) {
            let column = &table.columns[term.column];
            let name = format!("{alias}.{}", quote_ident(&column.name));
            let bound = value.map(|v| format!("{}::{}", self.binds.text(v), column.kind.sql_type));
            let operator = if term.descending { "<" } else { ">" };
            let beyond = match &bound {
                Some(v) if term.nulls_first => Some(format!("{name} {operator} {v}")),
                Some(v) => Some(format!("({name} {operator} {v} or {name} is null)")),
                None if term.nulls_first => Some(format!("{name} is not null")),
                None => None,
            };
            if let Some(beyond) = beyond {
                let mut parts = equal.clone();
                parts.push(beyond);
                alternatives.push(format!("({})", parts.join(" and ")));
            }
            equal.push(match bound {
                Some(v) => format!("{name} = {v}"),
                None => format!("{name} is null"),
            });
        }
        // Every bound value has to appear for Postgres to type its parameter.
        alternatives.push(format!("(false and {})", equal.join(" and ")));
        Ok(format!("coalesce({}, false)", alternatives.join(" or ")))
    }

    /// A page of a collection with its `pageInfo` and `totalCount`.
    pub fn connection(
        &mut self,
        source: &Source<'_>,
        args: &Map<String, Value>,
        selections: &[Selected],
    ) -> Result<String, GraphQlError> {
        let catalog = self.catalog;
        let table = &catalog.tables[source.table];
        let page = Page::from_args(args, table.max_rows)?;
        let row = self.alias();

        let mut conditions =
            source.parent.map_or_else(Vec::new, |(index, parent)| self.join(index, false, parent, &row));
        if let Some(Value::Object(given)) = args.get("filter") {
            conditions.extend(filter::render(self, table, &row, given)?);
        }
        let mut terms = self.terms(table, args.get("orderBy"))?;
        let order_key: Vec<String> =
            terms.iter().map(|t| format!("{row}.{}::text", quote_ident(&table.columns[t.column].name))).collect();
        if page.backward {
            terms = terms.into_iter().map(Term::reversed).collect();
        }
        let cursor_condition = match page.cursor {
            Some(cursor) => Some(self.after(table, &row, &terms, cursor)?),
            None => None,
        };
        let order: Vec<String> = terms
            .iter()
            .map(|t| {
                let direction = if t.descending { "desc" } else { "asc" };
                let nulls = if t.nulls_first { "first" } else { "last" };
                format!("{row}.{} {direction} nulls {nulls}", quote_ident(&table.columns[t.column].name))
            })
            .collect();
        let order = order.join(", ");

        let from = &source.from;
        let matching = format!("from {from} as {row}{}", and(&conditions));
        let mut page_conditions = conditions.clone();
        page_conditions.extend(cursor_condition.clone());
        let rows = self.alias();
        let columns = Self::readable(table, &row);
        let with = format!(
            "with {rows} as (select {columns}, {} as {CURSOR}, row_number() over (order by {order}) as {ROW_NUMBER} \
             from {from} as {row}{} order by {order} limit {} offset {})",
            base64(&format!("jsonb_build_array({})", order_key.join(", "))),
            and(&page_conditions),
            page.size.saturating_add(1),
            page.offset,
        );
        // Rows are numbered before the offset skips them.
        let last_row = page.offset.saturating_add(page.size);
        let within = format!("{ROW_NUMBER} <= {last_row}");
        let (natural, inverse) = if page.backward { ("desc", "asc") } else { ("asc", "desc") };

        let beyond = format!("exists (select 1 from {rows} where {ROW_NUMBER} > {last_row})");
        // Whether there are rows on the side the page started from.
        let behind = match &cursor_condition {
            Some(condition) => {
                let mut passed = conditions.clone();
                passed.push(format!("not {condition}"));
                format!("exists (select 1 from {from} as {row}{})", and(&passed))
            }
            None if page.offset > 0 => format!("exists (select 1 {matching})"),
            None => "false".to_owned(),
        };
        let (next, previous) = if page.backward { (behind, beyond) } else { (beyond, behind) };

        let mut fields = Vec::with_capacity(selections.len());
        for selected in selections {
            let sql = match selected.name.as_str() {
                "edges" => {
                    let item = self.alias();
                    let edge = self.edge(source.table, &item, &selected.children)?;
                    format!(
                        "(select coalesce(json_agg({edge} order by {item}.{ROW_NUMBER} {natural}), '[]'::json) \
                         from {rows} as {item} where {item}.{within})"
                    )
                }
                "pageInfo" => {
                    let end = |direction: &str| {
                        format!(
                            "(select {CURSOR} from {rows} where {within} order by {ROW_NUMBER} {direction} limit 1)"
                        )
                    };
                    let mut info = Vec::new();
                    for child in &selected.children {
                        let sql = match child.name.as_str() {
                            "hasNextPage" => next.clone(),
                            "hasPreviousPage" => previous.clone(),
                            "startCursor" => end(natural),
                            "endCursor" => end(inverse),
                            _ => self.binds.text(child.type_name.clone()),
                        };
                        info.push((child.key.as_str(), sql));
                    }
                    json_object(&info)
                }
                "totalCount" => format!("(select count(*) {matching})"),
                _ => self.binds.text(selected.type_name.clone()),
            };
            fields.push((selected.key.as_str(), sql));
        }
        // Even unused, the CTE keeps every bound value referenced.
        Ok(format!("({with} select {})", json_object(&fields)))
    }

    fn edge(&mut self, table: usize, row: &str, selections: &[Selected]) -> Result<String, GraphQlError> {
        let mut fields = Vec::with_capacity(selections.len());
        for selected in selections {
            let sql = match selected.name.as_str() {
                "cursor" => format!("{row}.{CURSOR}"),
                "node" => self.node(table, row, &selected.children)?,
                _ => self.binds.text(selected.type_name.clone()),
            };
            fields.push((selected.key.as_str(), sql));
        }
        Ok(json_object(&fields))
    }
}

/// The pagination arguments of a collection.
struct Page<'a> {
    size: i64,
    offset: i64,
    /// Read from the end: `last` or `before`.
    backward: bool,
    cursor: Option<&'a str>,
}

impl<'a> Page<'a> {
    fn from_args(args: &'a Map<String, Value>, max_rows: i64) -> Result<Self, GraphQlError> {
        let number = |name: &str| match args.get(name).and_then(Value::as_i64) {
            Some(n) if n < 0 => fail(format!("{name} cannot be negative")),
            other => Ok(other),
        };
        let cursor = |name: &str| args.get(name).and_then(Value::as_str);
        let (first, last, offset) = (number("first")?, number("last")?, number("offset")?);
        let (before, after) = (cursor("before"), cursor("after"));
        let backward = last.is_some() || before.is_some();
        if backward && (first.is_some() || after.is_some() || offset.is_some()) {
            return fail("\"last\" and \"before\" cannot be combined with \"first\", \"after\" or \"offset\"");
        }
        Ok(Self {
            size: first.or(last).map_or(max_rows, |n| n.min(max_rows)),
            offset: offset.unwrap_or(0),
            backward,
            cursor: before.or(after),
        })
    }
}
