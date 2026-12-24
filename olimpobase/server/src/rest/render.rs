//! SQL generation. Identifiers come from the schema cache (or are quoted
//! output aliases); every value is a bind parameter.

use axum::http::StatusCode;

use super::{
    field::Field,
    filter::{Compare, Condition, Operation, Quantifier, TextSearch},
    lex::parse_error,
    query::{Level, OrderTerm, Query},
    select::{Embed, Item},
};
use crate::{
    error::ApiError,
    schema::{
        Column, Relation, SchemaCache,
        relationship::{Join, Relationship},
    },
    sql::{Binds, qualified, quote_ident},
};

/// A rendered row source: what goes after `select`, and its clauses.
#[derive(Debug, Default)]
pub struct Projection {
    pub columns: Vec<String>,
    /// Lateral joins that back spread embeds.
    pub joins: String,
}

impl Projection {
    pub fn columns(&self) -> String {
        self.columns.join(", ")
    }
}

pub fn unknown_column(relation: &Relation, name: &str) -> ApiError {
    ApiError::Api {
        status: StatusCode::BAD_REQUEST,
        code: "42703",
        message: format!("column \"{name}\" does not exist on \"{}\"", relation.name),
        details: None,
        hint: None,
    }
}

pub fn column<'a>(relation: &'a Relation, name: &str) -> Result<&'a Column, ApiError> {
    relation.column(name).ok_or_else(|| unknown_column(relation, name))
}

fn not_embedded(name: &str) -> ApiError {
    ApiError::api(StatusCode::BAD_REQUEST, "PGRST108", format!("'{name}' is not an embedded resource in this request"))
}

fn equalities(left: &str, right: &str, pairs: &[(String, String)]) -> String {
    pairs
        .iter()
        .map(|(l, r)| format!("{right}.{} = {left}.{}", quote_ident(r), quote_ident(l)))
        .collect::<Vec<_>>()
        .join(" and ")
}

fn and_clause(parts: &[String]) -> String {
    if parts.is_empty() { String::new() } else { format!(" where {}", parts.join(" and ")) }
}

pub struct Renderer<'a> {
    pub schema: &'a SchemaCache,
    pub query: &'a Query,
    pub binds: Binds,
    /// Row cap applied to every level.
    pub max_rows: i64,
    aliases: usize,
}

impl<'a> Renderer<'a> {
    pub fn new(schema: &'a SchemaCache, query: &'a Query, max_rows: i64) -> Self {
        Self { schema, query, binds: Binds::default(), max_rows, aliases: 0 }
    }

    fn alias(&mut self) -> String {
        self.aliases += 1;
        format!("_t{}", self.aliases)
    }

    /// Reject modifiers that address an embed the request does not select.
    pub fn check_levels(&self) -> Result<(), ApiError> {
        for path in self.query.levels.keys() {
            let mut items = &self.query.select;
            for name in path {
                let embed = items.iter().find_map(|i| match i {
                    Item::Embed(e) if e.name() == name => Some(e),
                    _ => None,
                });
                items = &embed.ok_or_else(|| not_embedded(name))?.items;
            }
        }
        Ok(())
    }

    /// Output columns of `relation` aliased as `alias`.
    pub fn projection(
        &mut self,
        relation: &Relation,
        alias: &str,
        items: &[Item],
        path: &[String],
    ) -> Result<Projection, ApiError> {
        let mut projection = Projection::default();
        for item in items {
            match item {
                Item::Star => projection.columns.push(format!("{alias}.*")),
                Item::Column { field, cast, alias: name } => {
                    let (mut sql, _) = self.field(relation, alias, field)?;
                    if let Some(cast) = cast {
                        sql = format!("({sql})::{cast}");
                    }
                    let renamed = name
                        .as_deref()
                        .or_else(|| (cast.is_some() || !field.path.is_empty()).then(|| field.output_name()));
                    if let Some(name) = renamed {
                        sql = format!("{sql} as {}", quote_ident(name));
                    }
                    projection.columns.push(sql);
                }
                Item::Embed(embed) => self.embed(relation, alias, embed, path, &mut projection)?,
            }
        }
        Ok(projection)
    }

    fn embed(
        &mut self,
        parent: &Relation,
        parent_alias: &str,
        embed: &Embed,
        path: &[String],
        projection: &mut Projection,
    ) -> Result<(), ApiError> {
        let relationship = self.schema.relationship(parent, &embed.target, embed.hint.as_deref())?;
        if embed.spread && !relationship.to_one {
            return Err(ApiError::api(
                StatusCode::BAD_REQUEST,
                "PGRST119",
                format!("'{}' cannot be spread because it is a to-many relationship", embed.name()),
            ));
        }
        // Without columns the embed only serves as a filter.
        if embed.items.is_empty() {
            return Ok(());
        }
        let child_path: Vec<String> = path.iter().cloned().chain([embed.name().to_owned()]).collect();
        let level = self.query.levels.get(&child_path).cloned().unwrap_or_default();
        let child = self.alias();
        let target = &relationship.target;
        let inner = self.projection(target, &child, &embed.items, &child_path)?;
        let (from, join) = related_rows(&relationship, parent_alias, &child);
        let filters = self.filters(target, &child, &join, &embed.items, &child_path, &level)?;
        let order = self.order(target, &child, &embed.items, &child_path, &level.order)?;
        let limit = level.limit.map_or(self.max_rows, |l| l.min(self.max_rows));
        let limit = if relationship.to_one { limit.min(1) } else { limit };
        let offset = level.offset.unwrap_or(0);
        let select = format!(
            "select {} from {from}{}{filters}{order} limit {limit} offset {offset}",
            inner.columns(),
            inner.joins,
        );
        let wrapper = self.alias();
        let name = quote_ident(embed.name());
        if embed.spread {
            projection.joins.push_str(&format!(" left join lateral ({select}) as {wrapper} on true"));
            projection.columns.push(format!("{wrapper}.*"));
        } else if relationship.to_one {
            projection.columns.push(format!("(select row_to_json({wrapper}) from ({select}) as {wrapper}) as {name}"));
        } else {
            projection.columns.push(format!(
                "(select coalesce(json_agg({wrapper}), '[]'::json) from ({select}) as {wrapper}) as {name}"
            ));
        }
        Ok(())
    }

    /// The filters of a write. Embeds never widen or narrow which rows are
    /// modified, except through an explicit `embed=is.null` filter.
    pub fn write_filters(&mut self, relation: &Relation, alias: &str) -> Result<String, ApiError> {
        let level = self.query.root();
        let parts = level
            .conditions
            .iter()
            .map(|c| self.condition(relation, alias, &self.query.select, &[], c))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(and_clause(&parts))
    }

    /// `WHERE` clause of one level: the join to the parent, its filters and
    /// the existence of every `!inner` embed.
    pub fn filters(
        &mut self,
        relation: &Relation,
        alias: &str,
        join: &[String],
        items: &[Item],
        path: &[String],
        level: &Level,
    ) -> Result<String, ApiError> {
        let mut parts = join.to_vec();
        for condition in &level.conditions {
            parts.push(self.condition(relation, alias, items, path, condition)?);
        }
        for item in items {
            if let Item::Embed(embed) = item
                && embed.inner
            {
                parts.push(self.exists(relation, alias, embed, path)?);
            }
        }
        Ok(and_clause(&parts))
    }

    fn exists(
        &mut self,
        parent: &Relation,
        parent_alias: &str,
        embed: &Embed,
        path: &[String],
    ) -> Result<String, ApiError> {
        let relationship = self.schema.relationship(parent, &embed.target, embed.hint.as_deref())?;
        let child_path: Vec<String> = path.iter().cloned().chain([embed.name().to_owned()]).collect();
        let level = self.query.levels.get(&child_path).cloned().unwrap_or_default();
        let child = self.alias();
        let (from, join) = related_rows(&relationship, parent_alias, &child);
        let filters = self.filters(&relationship.target, &child, &join, &embed.items, &child_path, &level)?;
        Ok(format!("exists (select 1 from {from}{filters})"))
    }

    fn condition(
        &mut self,
        relation: &Relation,
        alias: &str,
        items: &[Item],
        path: &[String],
        condition: &Condition,
    ) -> Result<String, ApiError> {
        match condition {
            Condition::Group { any, negate, conditions } => {
                let parts = conditions
                    .iter()
                    .map(|c| self.condition(relation, alias, items, path, c))
                    .collect::<Result<Vec<_>, _>>()?;
                let joined = match parts.is_empty() {
                    true => "true".to_owned(),
                    false => parts.join(if *any { " or " } else { " and " }),
                };
                Ok(if *negate { format!("not ({joined})") } else { format!("({joined})") })
            }
            Condition::Filter { field, negate, operation } => {
                // `embed=is.null` asks whether related rows exist at all.
                if relation.column(&field.column).is_none()
                    && let Operation::Is(kind @ ("null" | "not null")) = operation
                    && let Some(embed) = items.iter().find_map(|i| match i {
                        Item::Embed(e) if e.name() == field.column => Some(e),
                        _ => None,
                    })
                {
                    let exists = self.exists(relation, alias, embed, path)?;
                    let absent = (*kind == "null") != *negate;
                    return Ok(if absent { format!("not {exists}") } else { exists });
                }
                let (left, sql_type) = self.field(relation, alias, field)?;
                let sql = self.operation(&left, &sql_type, operation)?;
                Ok(if *negate { format!("not ({sql})") } else { sql })
            }
        }
    }

    /// Render a column, computed field or JSON path, returning the SQL and
    /// its type.
    fn field(&mut self, relation: &Relation, alias: &str, field: &Field) -> Result<(String, String), ApiError> {
        let (mut sql, mut sql_type) = match relation.column(&field.column) {
            Some(column) => (format!("{alias}.{}", quote_ident(&column.name)), column.sql_type.clone()),
            None => {
                let computed = self
                    .schema
                    .computed_field(relation, &field.column)
                    .ok_or_else(|| unknown_column(relation, &field.column))?;
                // The cast gives the row of a common table expression its type.
                let row = qualified(&relation.schema, &relation.name);
                let call = format!("{}({alias}::{row})", qualified(&computed.schema, &computed.name));
                (call, computed.sql_type.clone())
            }
        };
        for step in &field.path {
            let operator = if step.text { "->>" } else { "->" };
            let is_index = step.key.parse::<i32>().is_ok();
            let key = self.binds.text(step.key.clone());
            sql = if is_index { format!("{sql} {operator} {key}::int4") } else { format!("{sql} {operator} {key}") };
            if step.text {
                sql_type = "text".into();
            }
        }
        Ok((sql, sql_type))
    }

    fn operation(&mut self, left: &str, sql_type: &str, operation: &Operation) -> Result<String, ApiError> {
        Ok(match operation {
            Operation::Compare { op, quantifier, value } => self.compare(left, sql_type, *op, *quantifier, value)?,
            Operation::In(values) => {
                if sql_type.ends_with("[]") {
                    return Err(parse_error("in. is not supported on array columns"));
                }
                format!("{left} = any({}::{sql_type}[])", self.binds.array(values.clone()))
            }
            Operation::Is(kind) => format!("{left} is {kind}"),
            Operation::IsDistinct(value) => {
                format!("{left} is distinct from {}::{sql_type}", self.binds.text(value.clone()))
            }
            Operation::Containment { operator, value } => {
                format!("{left} {operator} {}::{sql_type}", self.binds.text(value.clone()))
            }
            Operation::Search { kind, config, value } => {
                let function = match kind {
                    TextSearch::Raw => "to_tsquery",
                    TextSearch::Plain => "plainto_tsquery",
                    TextSearch::Phrase => "phraseto_tsquery",
                    TextSearch::Web => "websearch_to_tsquery",
                };
                let config = config.as_deref();
                let document = match config {
                    _ if sql_type == "tsvector" => left.to_owned(),
                    Some(config) => format!("to_tsvector({}::regconfig, {left})", self.binds.text(config)),
                    None => format!("to_tsvector({left})"),
                };
                let prefix = config.map(|c| format!("{}::regconfig, ", self.binds.text(c))).unwrap_or_default();
                format!("{document} @@ {function}({prefix}{})", self.binds.text(value.clone()))
            }
        })
    }

    fn compare(
        &mut self,
        left: &str,
        sql_type: &str,
        op: Compare,
        quantifier: Option<Quantifier>,
        value: &str,
    ) -> Result<String, ApiError> {
        let (operator, pattern) = match op {
            Compare::Eq => ("=", false),
            Compare::Neq => ("<>", false),
            Compare::Gt => (">", false),
            Compare::Gte => (">=", false),
            Compare::Lt => ("<", false),
            Compare::Lte => ("<=", false),
            Compare::Like => ("like", true),
            Compare::Ilike => ("ilike", true),
            Compare::Match => ("~", true),
            Compare::Imatch => ("~*", true),
        };
        // `*` is the URL friendly spelling of `%`; regexes keep it.
        let wildcard = matches!(op, Compare::Like | Compare::Ilike);
        let translate = |v: &str| if wildcard { v.replace('*', "%") } else { v.to_owned() };
        let left = if pattern { format!("{left}::text") } else { left.to_owned() };
        let operand_type = if pattern { "text" } else { sql_type };
        let Some(quantifier) = quantifier else {
            return Ok(format!("{left} {operator} {}::{operand_type}", self.binds.text(translate(value))));
        };
        let values = value
            .strip_prefix('{')
            .and_then(|v| v.strip_suffix('}'))
            .ok_or_else(|| parse_error("any/all expect a list like {a,b,c}"))?;
        let values =
            super::lex::split_top(values, ',')?.into_iter().map(|v| translate(&super::lex::unquote(v))).collect();
        let keyword = match quantifier {
            Quantifier::Any => "any",
            Quantifier::All => "all",
        };
        Ok(format!("{left} {operator} {keyword}({}::{operand_type}[])", self.binds.array(values)))
    }

    /// `ORDER BY` of one level, whose select list is `items`.
    pub fn order(
        &mut self,
        relation: &Relation,
        alias: &str,
        items: &[Item],
        path: &[String],
        terms: &[OrderTerm],
    ) -> Result<String, ApiError> {
        let mut parts = Vec::with_capacity(terms.len());
        for term in terms {
            let mut sql = match &term.relation {
                None => self.field(relation, alias, &term.field)?.0,
                Some(name) => self.related_value(relation, alias, items, path, name, &term.field)?,
            };
            if let Some(descending) = term.descending {
                sql.push_str(if descending { " desc" } else { " asc" });
            }
            if let Some(first) = term.nulls_first {
                sql.push_str(if first { " nulls first" } else { " nulls last" });
            }
            parts.push(sql);
        }
        Ok(if parts.is_empty() { String::new() } else { format!(" order by {}", parts.join(", ")) })
    }

    /// The value of `field` on the row that the to-one embed `name` shows for
    /// this row, filters included, so the order matches what is returned.
    fn related_value(
        &mut self,
        parent: &Relation,
        parent_alias: &str,
        items: &[Item],
        path: &[String],
        name: &str,
        field: &Field,
    ) -> Result<String, ApiError> {
        let embed = items
            .iter()
            .find_map(|i| match i {
                Item::Embed(e) if e.name() == name => Some(e),
                _ => None,
            })
            .ok_or_else(|| not_embedded(name))?;
        let relationship = self.schema.relationship(parent, &embed.target, embed.hint.as_deref())?;
        if !relationship.to_one {
            return Err(ApiError::Api {
                status: StatusCode::BAD_REQUEST,
                code: "PGRST118",
                message: format!("A related order on '{name}' is not possible"),
                details: Some(format!(
                    "'{}' and '{name}' do not form a many-to-one or one-to-one relationship",
                    parent.name
                )),
                hint: None,
            });
        }
        let child_path: Vec<String> = path.iter().cloned().chain([name.to_owned()]).collect();
        let level = self.query.levels.get(&child_path).cloned().unwrap_or_default();
        let child = self.alias();
        let target = &relationship.target;
        let (value, _) = self.field(target, &child, field)?;
        let (from, join) = related_rows(&relationship, parent_alias, &child);
        let filters = self.filters(target, &child, &join, &embed.items, &child_path, &level)?;
        Ok(format!("(select {value} from {from}{filters} limit 1)"))
    }

    /// Columns a `returning` clause must expose so that `items`, `order` and
    /// the embeds can be evaluated over it. Returning only these keeps writes
    /// within the caller's column privileges.
    pub fn returning(&self, relation: &Relation, alias: &str) -> Result<String, ApiError> {
        let all = || Ok(format!("{alias}.*"));
        if self.query.select.contains(&Item::Star) {
            return all();
        }
        let mut names: Vec<&str> = Vec::new();
        let relationships = self.query.select.iter().filter_map(|i| match i {
            Item::Embed(e) => Some(self.schema.relationship(relation, &e.target, e.hint.as_deref())),
            _ => None,
        });
        let mut joined = Vec::new();
        for relationship in relationships {
            match relationship?.join {
                Join::Direct(pairs) => joined.extend(pairs.into_iter().map(|p| p.0)),
                Join::Through { origin, .. } => joined.extend(origin.into_iter().map(|p| p.0)),
                // Its function takes the whole row.
                Join::Computed { .. } => return all(),
            }
        }
        let selected = self.query.select.iter().filter_map(|i| match i {
            Item::Column { field, .. } => Some(field),
            _ => None,
        });
        let order = self.query.root().order;
        let ordered = order.iter().filter(|t| t.relation.is_none()).map(|t| &t.field);
        for field in selected.chain(ordered) {
            if relation.column(&field.column).is_none() && self.schema.computed_field(relation, &field.column).is_some()
            {
                return all();
            }
            names.push(&column(relation, &field.column)?.name);
        }
        names.extend(joined.iter().map(String::as_str));
        names.sort_unstable();
        names.dedup();
        if names.is_empty() {
            return Ok("1 as _none".into());
        }
        Ok(names.iter().map(|n| format!("{alias}.{}", quote_ident(n))).collect::<Vec<_>>().join(", "))
    }
}

/// The `from` item that yields the rows related to the `parent` row as
/// `child`, and the conditions that tie them to it.
fn related_rows(relationship: &Relationship, parent: &str, child: &str) -> (String, Vec<String>) {
    let target = &relationship.target;
    let from = format!("{} as {child}", qualified(&target.schema, &target.name));
    match &relationship.join {
        Join::Direct(pairs) => (from, vec![equalities(parent, child, pairs)]),
        Join::Through { junction, origin, target } => {
            let through = format!("{child}_j");
            let from_parent = equalities(parent, &through, origin);
            let to_child = equalities(&through, child, target);
            let exists = format!(
                "exists (select 1 from {} as {through} where {from_parent} and {to_child})",
                qualified(&junction.schema, &junction.name)
            );
            (from, vec![exists])
        }
        // The function does the matching.
        Join::Computed { function, row_type } => (format!("{function}({parent}::{row_type}) as {child}"), Vec::new()),
    }
}
