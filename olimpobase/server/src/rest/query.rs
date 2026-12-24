//! The parsed query string of a request, independent of any schema.

use std::collections::BTreeMap;

use super::{
    field::Field,
    filter::{self, Condition},
    lex::{parse_error, split_top, unquote},
    select::{self, Item},
};
use crate::error::ApiError;

const MAX_FILTERS: usize = 100;
const MAX_ORDER_TERMS: usize = 32;

#[derive(Clone, Debug, PartialEq)]
pub struct OrderTerm {
    /// `relation(column)`: order by a column of an embedded to-one resource.
    pub relation: Option<String>,
    pub field: Field,
    pub descending: Option<bool>,
    pub nulls_first: Option<bool>,
}

/// Modifiers that apply to the root resource or to one embed.
#[derive(Clone, Debug, Default)]
pub struct Level {
    pub conditions: Vec<Condition>,
    pub order: Vec<OrderTerm>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

#[derive(Debug)]
pub struct Query {
    pub select: Vec<Item>,
    /// Keyed by embed path; the empty path is the root.
    pub levels: BTreeMap<Vec<String>, Level>,
    pub on_conflict: Option<Vec<String>>,
    pub columns: Option<Vec<String>>,
}

/// Decode the raw query string into pairs, preserving order and repetition.
pub fn pairs(raw: Option<&str>) -> Vec<(String, String)> {
    form_urlencoded::parse(raw.unwrap_or_default().as_bytes()).into_owned().collect()
}

impl Query {
    pub fn parse<'a>(pairs: impl IntoIterator<Item = &'a (String, String)>) -> Result<Self, ApiError> {
        let mut query = Self { select: vec![Item::Star], levels: BTreeMap::new(), on_conflict: None, columns: None };
        let mut filters = 0;
        for (key, value) in pairs {
            match key.as_str() {
                "select" => query.select = select::parse(value)?,
                "on_conflict" => query.on_conflict = Some(name_list(value)?),
                "columns" => query.columns = Some(name_list(value)?),
                _ => {
                    if let Some(condition) = query.parameter(key, value)? {
                        filters += condition;
                    }
                }
            }
            if filters > MAX_FILTERS {
                return Err(parse_error("too many filters"));
            }
        }
        Ok(query)
    }

    /// Apply one filter or modifier, returning how many filters it added.
    fn parameter(&mut self, key: &str, value: &str) -> Result<Option<usize>, ApiError> {
        let mut path: Vec<String> = split_top(key, '.')?.into_iter().map(str::to_owned).collect();
        let last = path.pop().unwrap_or_default();
        let logic = matches!(last.as_str(), "and" | "or");
        let negate = logic && path.last().is_some_and(|p| p == "not");
        if negate {
            path.pop();
        }
        let level = self.levels.entry(path.iter().map(|p| unquote(p)).collect()).or_default();
        let condition = match last.as_str() {
            "and" => filter::parse_group(false, negate, value)?,
            "or" => filter::parse_group(true, negate, value)?,
            "order" => {
                level.order = parse_order(value)?;
                return Ok(None);
            }
            "limit" => {
                level.limit = Some(non_negative("limit", value)?);
                return Ok(None);
            }
            "offset" => {
                level.offset = Some(non_negative("offset", value)?);
                return Ok(None);
            }
            column => filter::parse_filter(column, value)?,
        };
        let added = condition.leaves();
        level.conditions.push(condition);
        Ok(Some(added))
    }

    pub fn root(&self) -> Level {
        self.levels.get(&Vec::new()).cloned().unwrap_or_default()
    }
}

pub fn non_negative(name: &str, value: &str) -> Result<i64, ApiError> {
    value
        .parse::<i64>()
        .ok()
        .filter(|n| *n >= 0)
        .ok_or_else(|| parse_error(format!("{name} must be a non-negative integer")))
}

/// `a,"b c"` as sent in `on_conflict` and `columns`.
fn name_list(value: &str) -> Result<Vec<String>, ApiError> {
    Ok(split_top(value, ',')?.into_iter().map(|c| unquote(c.trim())).filter(|c| !c.is_empty()).collect())
}

fn parse_order(value: &str) -> Result<Vec<OrderTerm>, ApiError> {
    let terms = split_top(value, ',')?;
    if terms.len() > MAX_ORDER_TERMS {
        return Err(parse_error("too many order terms"));
    }
    terms
        .into_iter()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(|term| {
            let (relation, column, modifiers) = split_order_term(term)?;
            let field = Field::parse(column)?;
            let mut order = OrderTerm { relation, field, descending: None, nulls_first: None };
            for modifier in modifiers.split('.').skip(1) {
                match modifier {
                    "asc" => order.descending = Some(false),
                    "desc" => order.descending = Some(true),
                    "nullsfirst" => order.nulls_first = Some(true),
                    "nullslast" => order.nulls_first = Some(false),
                    other => return Err(parse_error(format!("invalid order modifier \"{other}\""))),
                }
            }
            Ok(order)
        })
        .collect()
}

/// `column.desc` or `relation(column).desc` as the related resource, the
/// column and the modifiers with their leading dot.
fn split_order_term(term: &str) -> Result<(Option<String>, &str, &str), ApiError> {
    let dot = |text: &str| text.find('.').unwrap_or(text.len());
    let paren = term.find('(').filter(|open| *open < dot(term));
    let Some(open) = paren else {
        let (column, modifiers) = term.split_at(dot(term));
        return Ok((None, column, modifiers));
    };
    let invalid = || parse_error(format!("invalid order term \"{term}\""));
    let relation = unquote(term[..open].trim());
    let (column, modifiers) = term[open + 1..].rsplit_once(')').ok_or_else(invalid)?;
    if relation.is_empty() || !(modifiers.is_empty() || modifiers.starts_with('.')) {
        return Err(invalid());
    }
    Ok((Some(relation), column, modifiers))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(raw: &str) -> Result<Query, ApiError> {
        Query::parse(&pairs(Some(raw)))
    }

    #[test]
    fn routes_modifiers_to_embed_levels() {
        let query =
            parse("select=a,b(c)&id=eq.1&b.c=gt.2&b.order=c.desc.nullslast&b.limit=3&b.not.or=(c.eq.1)").unwrap();
        assert_eq!(query.root().conditions.len(), 1);
        let level = &query.levels[&vec!["b".to_owned()]];
        assert_eq!((level.conditions.len(), level.limit), (2, Some(3)));
        assert_eq!(level.order[0].descending, Some(true));
        assert_eq!(level.order[0].nulls_first, Some(false));
    }

    #[test]
    fn reads_related_order_terms() {
        let query = parse("order=author(name).desc.nullsfirst,id").unwrap();
        let order = query.root().order;
        assert_eq!((order[0].relation.as_deref(), order[0].field.column.as_str()), (Some("author"), "name"));
        assert_eq!((order[0].descending, order[0].nulls_first), (Some(true), Some(true)));
        assert_eq!(order[1].relation, None);
        for bad in ["order=a(b", "order=(b)", "order=a(b)c", "order=a()"] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn parses_quoted_lists() {
        let query = parse("columns=\"a\",\"b%20c\"&on_conflict=a").unwrap();
        assert_eq!(query.columns.unwrap(), ["a", "b c"]);
        assert_eq!(query.on_conflict.unwrap(), ["a"]);
    }

    #[test]
    fn rejects_bad_numbers_and_too_many_filters() {
        assert!(parse("limit=-1").is_err());
        assert!(parse("order=a.sideways").is_err());
        assert!(parse(&"a=eq.1&".repeat(101)).is_err());
    }
}
