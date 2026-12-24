//! Grammar of the `select` parameter.
//!
//! ```text
//! items := item ("," item)*
//! item  := "*" | [alias ":"] field ["::" type]
//!        | ["..."] [alias ":"] relation ["!" hint] ["!inner"] "(" items ")"
//! ```

use super::{
    field::Field,
    lex::{parse_error, split_top, unquote},
};
use crate::error::ApiError;

const MAX_DEPTH: usize = 6;
const MAX_EMBEDS: usize = 30;
const MAX_ITEMS: usize = 300;

/// Casts a client may request. Plain built-in type names only.
const CASTS: [&str; 22] = [
    "text",
    "varchar",
    "int2",
    "int4",
    "int8",
    "smallint",
    "integer",
    "bigint",
    "numeric",
    "decimal",
    "real",
    "float4",
    "float8",
    "boolean",
    "bool",
    "json",
    "jsonb",
    "date",
    "time",
    "timestamp",
    "timestamptz",
    "uuid",
];

#[derive(Clone, Debug, PartialEq)]
pub enum Item {
    Star,
    Column { field: Field, cast: Option<&'static str>, alias: Option<String> },
    Embed(Embed),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Embed {
    pub target: String,
    pub alias: Option<String>,
    pub hint: Option<String>,
    pub inner: bool,
    /// `...rel(cols)`: merge the columns into the parent object.
    pub spread: bool,
    pub items: Vec<Item>,
}

impl Embed {
    /// The key under which the embed appears and is addressed by filters.
    pub fn name(&self) -> &str {
        self.alias.as_deref().unwrap_or(&self.target)
    }
}

struct Limits {
    embeds: usize,
    items: usize,
}

pub fn parse(input: &str) -> Result<Vec<Item>, ApiError> {
    if input.trim().is_empty() {
        return Ok(vec![Item::Star]);
    }
    parse_items(input, 0, &mut Limits { embeds: 0, items: 0 })
}

fn parse_items(input: &str, depth: usize, limits: &mut Limits) -> Result<Vec<Item>, ApiError> {
    split_top(input, ',')?
        .into_iter()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|item| {
            limits.items += 1;
            if limits.items > MAX_ITEMS {
                return Err(parse_error("select has too many items"));
            }
            parse_item(item, depth, limits)
        })
        .collect()
}

fn parse_item(item: &str, depth: usize, limits: &mut Limits) -> Result<Item, ApiError> {
    if item == "*" {
        return Ok(Item::Star);
    }
    let (spread, item) = match item.strip_prefix("...") {
        Some(rest) => (true, rest),
        None => (false, item),
    };
    let (head, body) = match item.split_once('(') {
        Some((head, rest)) => {
            let body = rest.strip_suffix(')').ok_or_else(|| parse_error(format!("unexpected text in \"{item}\"")))?;
            (head, Some(body))
        }
        None => (item, None),
    };
    let (alias, rest) = split_alias(head)?;
    let Some(body) = body else {
        if spread {
            return Err(parse_error("spread requires an embedded resource"));
        }
        let (field, cast) = match rest.split_once("::") {
            Some((field, cast)) => {
                let cast = CASTS.into_iter().find(|c| *c == cast.trim());
                (field, Some(cast.ok_or_else(|| parse_error(format!("unsupported cast in \"{item}\"")))?))
            }
            None => (rest, None),
        };
        return Ok(Item::Column { field: Field::parse(field)?, cast, alias });
    };

    limits.embeds += 1;
    if depth >= MAX_DEPTH || limits.embeds > MAX_EMBEDS {
        return Err(parse_error("too many embedded resources"));
    }
    let mut parts = rest.split('!').map(str::trim);
    let target = unquote(parts.next().unwrap_or_default());
    if target.is_empty() {
        return Err(parse_error("empty resource name"));
    }
    let (mut hint, mut inner) = (None, false);
    for part in parts {
        match part {
            "inner" => inner = true,
            "left" => inner = false,
            "" => return Err(parse_error("empty hint")),
            name => hint = Some(unquote(name)),
        }
    }
    Ok(Item::Embed(Embed { target, alias, hint, inner, spread, items: parse_items(body, depth + 1, limits)? }))
}

/// Split `alias:rest`, ignoring the `::` of a cast.
fn split_alias(head: &str) -> Result<(Option<String>, &str), ApiError> {
    let bytes = head.as_bytes();
    let mut quoted = false;
    for (i, byte) in bytes.iter().enumerate() {
        match byte {
            b'"' => quoted = !quoted,
            b':' if !quoted => {
                if bytes.get(i + 1) == Some(&b':') || (i > 0 && bytes[i - 1] == b':') {
                    continue;
                }
                let alias = unquote(head[..i].trim());
                if alias.is_empty() || alias.len() > 63 || alias.contains('\0') {
                    return Err(parse_error("invalid alias"));
                }
                return Ok((Some(alias), head[i + 1..].trim()));
            }
            _ => {}
        }
    }
    Ok((None, head.trim()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_columns_aliases_casts_and_paths() {
        let items = parse("*,a:id::text,data->k->>k2,\"odd col\"").unwrap();
        assert_eq!(items[0], Item::Star);
        let Item::Column { field, cast, alias } = &items[1] else { panic!("column") };
        assert_eq!((field.column.as_str(), *cast, alias.as_deref()), ("id", Some("text"), Some("a")));
        let Item::Column { field, .. } = &items[2] else { panic!("column") };
        assert_eq!(field.path.len(), 2);
        let Item::Column { field, .. } = &items[3] else { panic!("column") };
        assert_eq!(field.column, "odd col");
    }

    #[test]
    fn parses_nested_embeds_hints_and_spread() {
        let items = parse("id,boss:users!manager_id!inner(name,teams(*)),...profiles(bio)").unwrap();
        let Item::Embed(boss) = &items[1] else { panic!("embed") };
        assert_eq!((boss.name(), boss.target.as_str(), boss.hint.as_deref()), ("boss", "users", Some("manager_id")));
        assert!(boss.inner && !boss.spread);
        assert!(matches!(&boss.items[1], Item::Embed(e) if e.target == "teams" && e.items == [Item::Star]));
        assert!(matches!(&items[2], Item::Embed(e) if e.spread));
    }

    #[test]
    fn rejects_hostile_input() {
        assert!(parse("id::regclass").is_err());
        assert!(parse("id::text;drop table x").is_err());
        assert!(parse("a(b").is_err());
        assert!(parse("a()x").is_err());
        assert!(parse("...id").is_err());
        assert!(parse(&format!("{}id{}", "a(".repeat(10), ")".repeat(10))).is_err());
        assert!(parse(&"a(id),".repeat(40)).is_err());
    }
}
