//! Filter operators and `and=`/`or=` logic trees.

use super::{
    field::Field,
    lex::{parse_error, quoted_prefix, split_top, unquote},
};
use crate::error::ApiError;

const MAX_LOGIC_DEPTH: usize = 8;
const MAX_LIST_ITEMS: usize = 1000;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Compare {
    Eq,
    Neq,
    Gt,
    Gte,
    Lt,
    Lte,
    Like,
    Ilike,
    Match,
    Imatch,
}

/// `eq(any)`/`like(all)`: compare against every element of an array.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Quantifier {
    Any,
    All,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TextSearch {
    Raw,
    Plain,
    Phrase,
    Web,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Operation {
    Compare {
        op: Compare,
        quantifier: Option<Quantifier>,
        value: String,
    },
    In(Vec<String>),
    Is(&'static str),
    IsDistinct(String),
    /// `cs cd ov sl sr nxl nxr adj`: the operand has the column's type.
    Containment {
        operator: &'static str,
        value: String,
    },
    Search {
        kind: TextSearch,
        config: Option<String>,
        value: String,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub enum Condition {
    Filter { field: Field, negate: bool, operation: Operation },
    Group { any: bool, negate: bool, conditions: Vec<Condition> },
}

/// Parse the value side of `column=[not.]op.operand`.
pub fn parse_filter(column: &str, value: &str) -> Result<Condition, ApiError> {
    let field = Field::parse(column)?;
    let (negate, rest) = match value.strip_prefix("not.") {
        Some(rest) => (true, rest),
        None => (false, value),
    };
    let (op, operand) = rest
        .split_once('.')
        .ok_or_else(|| parse_error(format!("filter on \"{column}\" must look like <op>.<value>")))?;
    Ok(Condition::Filter { field, negate, operation: parse_operation(op, operand)? })
}

fn parse_operation(op: &str, operand: &str) -> Result<Operation, ApiError> {
    let unknown = || parse_error(format!("unknown operator \"{op}\""));
    let (name, argument) = match op.split_once('(') {
        Some((name, rest)) => (name, Some(rest.strip_suffix(')').ok_or_else(unknown)?)),
        None => (op, None),
    };
    let compare = match name {
        "eq" => Some(Compare::Eq),
        "neq" => Some(Compare::Neq),
        "gt" => Some(Compare::Gt),
        "gte" => Some(Compare::Gte),
        "lt" => Some(Compare::Lt),
        "lte" => Some(Compare::Lte),
        "like" => Some(Compare::Like),
        "ilike" => Some(Compare::Ilike),
        "match" => Some(Compare::Match),
        "imatch" => Some(Compare::Imatch),
        _ => None,
    };
    if let Some(op) = compare {
        let quantifier = match argument {
            None => None,
            Some("any") => Some(Quantifier::Any),
            Some("all") => Some(Quantifier::All),
            Some(_) => return Err(unknown()),
        };
        return Ok(Operation::Compare { op, quantifier, value: operand.to_owned() });
    }
    let search = match name {
        "fts" => Some(TextSearch::Raw),
        "plfts" => Some(TextSearch::Plain),
        "phfts" => Some(TextSearch::Phrase),
        "wfts" => Some(TextSearch::Web),
        _ => None,
    };
    if let Some(kind) = search {
        return Ok(Operation::Search { kind, config: argument.map(str::to_owned), value: operand.to_owned() });
    }
    if argument.is_some() {
        return Err(unknown());
    }
    let containment = match name {
        "cs" => Some("@>"),
        "cd" => Some("<@"),
        "ov" => Some("&&"),
        "sl" => Some("<<"),
        "sr" => Some(">>"),
        "nxl" => Some("&>"),
        "nxr" => Some("&<"),
        "adj" => Some("-|-"),
        _ => None,
    };
    if let Some(operator) = containment {
        return Ok(Operation::Containment { operator, value: operand.to_owned() });
    }
    Ok(match name {
        "in" => Operation::In(parse_list(operand)?),
        "isdistinct" => Operation::IsDistinct(operand.to_owned()),
        "is" => Operation::Is(match operand {
            "null" => "null",
            "not_null" => "not null",
            "true" => "true",
            "false" => "false",
            "unknown" => "unknown",
            _ => return Err(parse_error("is. accepts null, not_null, true, false or unknown")),
        }),
        _ => return Err(unknown()),
    })
}

/// Parse `(a,b,"c,d")` into its items.
pub fn parse_list(raw: &str) -> Result<Vec<String>, ApiError> {
    let inner = raw
        .strip_prefix('(')
        .and_then(|r| r.strip_suffix(')'))
        .ok_or_else(|| parse_error("in. expects a list like (a,b,c)"))?;
    let mut items = Vec::new();
    let mut rest = (!inner.is_empty()).then_some(inner);
    while let Some(input) = rest {
        let (item, tail) = list_item(input);
        items.push(item);
        rest = tail.strip_prefix(',');
    }
    if items.len() > MAX_LIST_ITEMS {
        return Err(parse_error("list has too many items"));
    }
    Ok(items)
}

/// The first item of a list and the text after it. An item is quoted only if
/// the closing quote also ends it.
fn list_item(input: &str) -> (String, &str) {
    match quoted_prefix(input) {
        Some((value, tail)) if tail.is_empty() || tail.starts_with(',') => (value, tail),
        _ => {
            let (item, tail) = input.split_at(input.find(',').unwrap_or(input.len()));
            (item.to_owned(), tail)
        }
    }
}

/// Parse the value of `and=`/`or=`: `(cond,cond,...)`.
pub fn parse_group(any: bool, negate: bool, value: &str) -> Result<Condition, ApiError> {
    group(any, negate, value, 0)
}

fn group(any: bool, negate: bool, value: &str, depth: usize) -> Result<Condition, ApiError> {
    if depth >= MAX_LOGIC_DEPTH {
        return Err(parse_error("logic tree is nested too deeply"));
    }
    let inner = value
        .strip_prefix('(')
        .and_then(|v| v.strip_suffix(')'))
        .ok_or_else(|| parse_error("logic operators expect a list like (a.eq.1,b.eq.2)"))?;
    let conditions =
        split_top(inner, ',')?.into_iter().map(|part| condition(part.trim(), depth)).collect::<Result<Vec<_>, _>>()?;
    Ok(Condition::Group { any, negate, conditions })
}

fn condition(input: &str, depth: usize) -> Result<Condition, ApiError> {
    for (prefix, any, negate) in
        [("and(", false, false), ("or(", true, false), ("not.and(", false, true), ("not.or(", true, true)]
    {
        if input.starts_with(prefix) {
            return group(any, negate, &input[prefix.len() - 1..], depth + 1);
        }
    }
    let (column, rest) = input.split_once('.').ok_or_else(|| parse_error(format!("invalid condition \"{input}\"")))?;
    let mut condition = parse_filter(column, rest)?;
    // Inside a logic tree values are quoted to protect `,` and `)`.
    if let Condition::Filter { operation, .. } = &mut condition {
        match operation {
            Operation::Compare { value, .. }
            | Operation::IsDistinct(value)
            | Operation::Containment { value, .. }
            | Operation::Search { value, .. } => *value = unquote(value),
            Operation::In(_) | Operation::Is(_) => {}
        }
    }
    Ok(condition)
}

impl Condition {
    /// Number of leaf filters, to bound the size of the generated SQL.
    pub fn leaves(&self) -> usize {
        match self {
            Self::Filter { .. } => 1,
            Self::Group { conditions, .. } => conditions.iter().map(Self::leaves).sum::<usize>().max(1),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn operation(value: &str) -> Operation {
        match parse_filter("c", value).unwrap() {
            Condition::Filter { operation, .. } => operation,
            Condition::Group { .. } => panic!("filter"),
        }
    }

    #[test]
    fn parses_operators_and_modifiers() {
        assert_eq!(
            operation("like(any).{a*,b}"),
            Operation::Compare { op: Compare::Like, quantifier: Some(Quantifier::Any), value: "{a*,b}".into() }
        );
        assert_eq!(
            operation("wfts(spanish).hola"),
            Operation::Search { kind: TextSearch::Web, config: Some("spanish".into()), value: "hola".into() }
        );
        assert_eq!(operation("adj.[1,2)"), Operation::Containment { operator: "-|-", value: "[1,2)".into() });
        assert_eq!(operation("in.(\"a,b\",c)"), Operation::In(vec!["a,b".into(), "c".into()]));
        assert!(parse_filter("c", "between.1").is_err());
        assert!(parse_filter("c", "5").is_err());
        assert!(parse_filter("c", "is.maybe").is_err());
        assert!(parse_filter("c", "eq(some).1").is_err());
        assert!(parse_filter("c", "in(any).(1)").is_err());
    }

    #[test]
    fn parses_logic_trees_with_quoting() {
        let tree = parse_group(true, false, "(a.eq.\"x,)y\",not.and(b.is.null,c.in.(1,2)),d.cs.{1,2})").unwrap();
        let Condition::Group { any: true, conditions, .. } = tree else { panic!("group") };
        assert_eq!(conditions.len(), 3);
        assert!(matches!(&conditions[0],
            Condition::Filter { operation: Operation::Compare { value, .. }, .. } if value == "x,)y"));
        assert!(matches!(&conditions[1], Condition::Group { any: false, negate: true, .. }));
    }

    /// `postgrest-js` sends a quote inside a value as is.
    #[test]
    fn a_quote_inside_an_unquoted_value_is_literal() {
        assert_eq!(parse_list("(5\" pipe,x)").unwrap(), ["5\" pipe", "x"]);
        assert_eq!(parse_list("(\"a,b\",\"c\\\"d\",)").unwrap(), ["a,b", "c\"d", ""]);
        assert_eq!(parse_list("(\"a\"b,c)").unwrap(), ["\"a\"b", "c"]);
        assert_eq!(parse_list("(\"open,c)").unwrap(), ["\"open", "c"]);
        let tree = parse_group(true, false, "(a.eq.5\" pipe,b.cs.{x,\"y}\"},c.eq.1)").unwrap();
        let Condition::Group { conditions, .. } = tree else { panic!("group") };
        assert_eq!(conditions.len(), 3);
    }

    #[test]
    fn bounds_logic_depth() {
        let deep = format!("({}a.eq.1{})", "and(".repeat(12), ")".repeat(12));
        assert!(parse_group(false, false, &deep).is_err());
        assert!(parse_group(false, false, "a.eq.1").is_err());
    }
}
