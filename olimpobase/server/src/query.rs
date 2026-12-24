//! Translation of REST query strings into parameterized SQL.
//!
//! Grammar (compatible in spirit with PostgREST):
//!
//! * `select=col1,col2` or `select=*`
//! * `<column>=[not.]<op>.<value>` with `op` one of
//!   `eq neq gt gte lt lte like ilike in is`
//! * `order=col.desc.nullslast,col2`
//! * `limit=<n>` (capped by the server) and `offset=<n>`
//!
//! Identifiers are validated against the [`Relation`]; values are always bind
//! parameters, cast server-side to the column's catalog type.

use tokio_postgres::types::ToSql;

use crate::{
    error::ApiError,
    schema::{Column, Relation},
    sql::quote_ident,
};

/// A bind parameter. Everything is sent as text and cast in SQL.
#[derive(Clone, Debug, PartialEq)]
pub enum Param {
    Text(String),
    TextArray(Vec<String>),
}

impl Param {
    pub fn as_sql(&self) -> &(dyn ToSql + Sync) {
        match self {
            Self::Text(v) => v,
            Self::TextArray(v) => v,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Op {
    Eq,
    Neq,
    Gt,
    Gte,
    Lt,
    Lte,
    Like,
    Ilike,
    In,
    Is,
}

impl Op {
    fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "eq" => Self::Eq,
            "neq" => Self::Neq,
            "gt" => Self::Gt,
            "gte" => Self::Gte,
            "lt" => Self::Lt,
            "lte" => Self::Lte,
            "like" => Self::Like,
            "ilike" => Self::Ilike,
            "in" => Self::In,
            "is" => Self::Is,
            _ => return None,
        })
    }

    fn comparison(self) -> Option<&'static str> {
        Some(match self {
            Self::Eq => "=",
            Self::Neq => "<>",
            Self::Gt => ">",
            Self::Gte => ">=",
            Self::Lt => "<",
            Self::Lte => "<=",
            _ => return None,
        })
    }
}

/// Parsed, validated request query.
#[derive(Debug, Default)]
pub struct QuerySpec {
    /// Quoted column list, or `*`.
    pub select: String,
    pub filters: Vec<Filter>,
    pub order: Vec<String>,
    pub limit: Option<i64>,
    pub offset: i64,
}

#[derive(Debug)]
pub struct Filter {
    column: Column,
    negate: bool,
    op: Op,
    value: String,
}

const RESERVED: [&str; 4] = ["select", "order", "limit", "offset"];

impl QuerySpec {
    pub fn parse(rel: &Relation, raw_query: Option<&str>) -> Result<Self, ApiError> {
        let mut spec = Self { select: "*".into(), ..Self::default() };
        let pairs = form_urlencoded::parse(raw_query.unwrap_or_default().as_bytes());
        for (key, value) in pairs {
            match key.as_ref() {
                "select" => spec.select = parse_select(rel, &value)?,
                "order" => spec.order = parse_order(rel, &value)?,
                "limit" => spec.limit = Some(parse_non_negative("limit", &value)?),
                "offset" => spec.offset = parse_non_negative("offset", &value)?,
                column => spec.filters.push(parse_filter(rel, column, &value)?),
            }
        }
        Ok(spec)
    }

    /// Render the `WHERE` clause. Bind placeholders start at `$first_param`.
    pub fn where_clause(&self, first_param: usize, params: &mut Vec<Param>) -> Result<String, ApiError> {
        if self.filters.is_empty() {
            return Ok(String::new());
        }
        let mut parts = Vec::with_capacity(self.filters.len());
        let mut next = first_param;
        for filter in &self.filters {
            parts.push(filter.render(&mut next, params)?);
        }
        Ok(format!(" where {}", parts.join(" and ")))
    }

    pub fn order_clause(&self) -> String {
        if self.order.is_empty() { String::new() } else { format!(" order by {}", self.order.join(", ")) }
    }
}

fn parse_non_negative(name: &str, value: &str) -> Result<i64, ApiError> {
    value
        .parse::<i64>()
        .ok()
        .filter(|n| *n >= 0)
        .ok_or_else(|| ApiError::BadRequest(format!("{name} must be a non-negative integer")))
}

fn column<'a>(rel: &'a Relation, name: &str) -> Result<&'a Column, ApiError> {
    rel.column(name)
        .ok_or_else(|| ApiError::BadRequest(format!("column \"{name}\" does not exist on \"{}\"", rel.name)))
}

fn parse_select(rel: &Relation, value: &str) -> Result<String, ApiError> {
    let value = value.trim();
    if value.is_empty() || value == "*" {
        return Ok("*".into());
    }
    let cols =
        value.split(',').map(|c| column(rel, c.trim()).map(|c| quote_ident(&c.name))).collect::<Result<Vec<_>, _>>()?;
    Ok(cols.join(", "))
}

fn parse_order(rel: &Relation, value: &str) -> Result<Vec<String>, ApiError> {
    value
        .split(',')
        .filter(|s| !s.trim().is_empty())
        .map(|term| {
            let mut parts = term.trim().split('.');
            let col = column(rel, parts.next().unwrap_or_default())?;
            let mut sql = quote_ident(&col.name);
            for modifier in parts {
                sql.push_str(match modifier {
                    "asc" => " asc",
                    "desc" => " desc",
                    "nullsfirst" => " nulls first",
                    "nullslast" => " nulls last",
                    other => return Err(ApiError::BadRequest(format!("invalid order modifier \"{other}\""))),
                });
            }
            Ok(sql)
        })
        .collect()
}

fn parse_filter(rel: &Relation, name: &str, value: &str) -> Result<Filter, ApiError> {
    debug_assert!(!RESERVED.contains(&name));
    let column = column(rel, name)?.clone();
    let (negate, rest) = match value.strip_prefix("not.") {
        Some(rest) => (true, rest),
        None => (false, value),
    };
    let (op, operand) = rest
        .split_once('.')
        .ok_or_else(|| ApiError::BadRequest(format!("filter on \"{name}\" must look like <op>.<value>")))?;
    let op = Op::parse(op).ok_or_else(|| ApiError::BadRequest(format!("unknown operator \"{op}\"")))?;
    Ok(Filter { column, negate, op, value: operand.to_owned() })
}

/// Parse `(a,b,"c,d")` into its items.
fn parse_list(raw: &str) -> Result<Vec<String>, ApiError> {
    let inner = raw
        .strip_prefix('(')
        .and_then(|r| r.strip_suffix(')'))
        .ok_or_else(|| ApiError::BadRequest("in. expects a list like (a,b,c)".into()))?;
    let mut items = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    let mut chars = inner.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '"' if quoted && chars.peek() == Some(&'"') => {
                current.push('"');
                chars.next();
            }
            '"' => quoted = !quoted,
            ',' if !quoted => items.push(std::mem::take(&mut current)),
            _ => current.push(ch),
        }
    }
    if quoted {
        return Err(ApiError::BadRequest("unterminated quote in list".into()));
    }
    if !inner.is_empty() {
        items.push(current);
    }
    Ok(items)
}

impl Filter {
    fn render(&self, next: &mut usize, params: &mut Vec<Param>) -> Result<String, ApiError> {
        let col = quote_ident(&self.column.name);
        let ty = &self.column.sql_type;
        let sql = if let Some(cmp) = self.op.comparison() {
            params.push(Param::Text(self.value.clone()));
            *next += 1;
            format!("{col} {cmp} ${}::text::{ty}", *next - 1)
        } else {
            match self.op {
                Op::Like | Op::Ilike => {
                    let kw = if self.op == Op::Like { "like" } else { "ilike" };
                    params.push(Param::Text(self.value.replace('*', "%")));
                    *next += 1;
                    format!("{col}::text {kw} ${}::text", *next - 1)
                }
                Op::In => {
                    if ty.ends_with("[]") {
                        return Err(ApiError::BadRequest("in. is not supported on array columns".into()));
                    }
                    params.push(Param::TextArray(parse_list(&self.value)?));
                    *next += 1;
                    format!("{col} = any(${}::text[]::{ty}[])", *next - 1)
                }
                Op::Is => {
                    let kw = match self.value.as_str() {
                        "null" => "null",
                        "true" => "true",
                        "false" => "false",
                        "unknown" => "unknown",
                        _ => return Err(ApiError::BadRequest("is. accepts null, true, false or unknown".into())),
                    };
                    format!("{col} is {kw}")
                }
                _ => unreachable!("comparison operators handled above"),
            }
        };
        Ok(if self.negate { format!("not ({sql})") } else { sql })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rel() -> Relation {
        let col = |n: &str, t: &str| Column { name: n.into(), sql_type: t.into() };
        Relation {
            name: "todos".into(),
            is_table: true,
            columns: vec![col("id", "bigint"), col("title", "text"), col("tags", "text[]"), col("done", "boolean")],
        }
    }

    fn render(q: &str) -> (QuerySpec, String, Vec<Param>) {
        let spec = QuerySpec::parse(&rel(), Some(q)).expect("valid query");
        let mut params = Vec::new();
        let sql = spec.where_clause(1, &mut params).expect("renders");
        (spec, sql, params)
    }

    #[test]
    fn defaults_to_star() {
        let (spec, sql, params) = render("");
        assert_eq!(spec.select, "*");
        assert_eq!(sql, "");
        assert!(params.is_empty());
    }

    #[test]
    fn comparison_filters_are_parameterized() {
        let (_, sql, params) = render("id=gte.5&title=eq.hello%20world");
        assert_eq!(sql, " where \"id\" >= $1::text::bigint and \"title\" = $2::text::text");
        assert_eq!(params, vec![Param::Text("5".into()), Param::Text("hello world".into())]);
    }

    #[test]
    fn injection_attempts_stay_in_parameters() {
        let (_, sql, params) = render("title=eq.x';drop table todos;--");
        assert!(!sql.contains("drop"));
        assert_eq!(params, vec![Param::Text("x';drop table todos;--".into())]);
    }

    #[test]
    fn unknown_columns_are_rejected() {
        assert!(QuerySpec::parse(&rel(), Some("nope=eq.1")).is_err());
        assert!(QuerySpec::parse(&rel(), Some("select=id,\"x\"")).is_err());
        assert!(QuerySpec::parse(&rel(), Some("order=nope.desc")).is_err());
    }

    #[test]
    fn in_like_is_and_not() {
        let (_, sql, params) = render("id=in.(1,2,3)&title=ilike.*milk*&done=not.is.true");
        assert_eq!(
            sql,
            " where \"id\" = any($1::text[]::bigint[]) and \"title\"::text ilike $2::text and not (\"done\" is true)"
        );
        assert_eq!(params[0], Param::TextArray(vec!["1".into(), "2".into(), "3".into()]));
        assert_eq!(params[1], Param::Text("%milk%".into()));
    }

    #[test]
    fn quoted_list_items() {
        assert_eq!(parse_list("(\"a,b\",c)").unwrap(), vec!["a,b", "c"]);
        assert_eq!(parse_list("()").unwrap(), Vec::<String>::new());
        assert!(parse_list("a,b").is_err());
    }

    #[test]
    fn select_order_limit() {
        let (spec, _, _) = render("select=id,title&order=id.desc.nullslast,title&limit=10&offset=5");
        assert_eq!(spec.select, "\"id\", \"title\"");
        assert_eq!(spec.order_clause(), " order by \"id\" desc nulls last, \"title\"");
        assert_eq!(spec.limit, Some(10));
        assert_eq!(spec.offset, 5);
    }

    #[test]
    fn rejects_bad_operators_and_numbers() {
        assert!(QuerySpec::parse(&rel(), Some("id=between.1")).is_err());
        assert!(QuerySpec::parse(&rel(), Some("id=5")).is_err());
        assert!(QuerySpec::parse(&rel(), Some("limit=-1")).is_err());
        assert!(QuerySpec::parse(&rel(), Some("tags=in.(a)")).unwrap().where_clause(1, &mut vec![]).is_err());
        assert!(QuerySpec::parse(&rel(), Some("done=is.maybe")).unwrap().where_clause(1, &mut vec![]).is_err());
    }
}
