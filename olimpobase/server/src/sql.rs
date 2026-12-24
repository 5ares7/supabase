//! Small, audited helpers for building SQL text.
//!
//! Only identifiers that were first validated against the schema cache (or
//! that come from the Postgres catalog itself) ever reach these helpers. User
//! supplied *values* are always sent as bind parameters, never inlined.

use tokio_postgres::types::ToSql;

/// Quote an identifier for Postgres (`my"col` -> `"my""col"`).
pub fn quote_ident(ident: &str) -> String {
    let mut out = String::with_capacity(ident.len() + 2);
    out.push('"');
    for ch in ident.chars() {
        if ch == '"' {
            out.push('"');
        }
        out.push(ch);
    }
    out.push('"');
    out
}

/// Fully qualified, quoted relation name.
pub fn qualified(schema: &str, name: &str) -> String {
    format!("{}.{}", quote_ident(schema), quote_ident(name))
}

/// `true` for lowercase identifiers made of `[a-z0-9_]`, not starting with a digit.
pub fn is_plain_identifier(ident: &str) -> bool {
    let mut chars = ident.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_lowercase() || c == '_')
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        && ident.len() <= 63
}

/// A bind parameter. Everything is sent as text and cast in SQL.
#[derive(Clone, Debug, PartialEq)]
pub enum Param {
    Text(String),
    TextArray(Vec<String>),
}

#[derive(Debug, Default)]
pub struct Binds(Vec<Param>);

impl Binds {
    fn push(&mut self, param: Param) -> usize {
        self.0.push(param);
        self.0.len()
    }

    /// Placeholder for a `text` value.
    pub fn text(&mut self, value: impl Into<String>) -> String {
        let n = self.push(Param::Text(value.into()));
        format!("${n}::text")
    }

    /// Placeholder for a `text[]` value.
    pub fn array(&mut self, value: Vec<String>) -> String {
        let n = self.push(Param::TextArray(value));
        format!("${n}::text[]")
    }

    pub fn as_sql(&self) -> Vec<&(dyn ToSql + Sync)> {
        self.0
            .iter()
            .map(|p| match p {
                Param::Text(v) => v as &(dyn ToSql + Sync),
                Param::TextArray(v) => v,
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_embedded_quotes() {
        assert_eq!(quote_ident("a\"b"), "\"a\"\"b\"");
        assert_eq!(qualified("public", "todos"), "\"public\".\"todos\"");
    }

    #[test]
    fn plain_identifiers() {
        assert!(is_plain_identifier("public"));
        assert!(is_plain_identifier("_x1"));
        assert!(!is_plain_identifier("1x"));
        assert!(!is_plain_identifier("Public"));
        assert!(!is_plain_identifier("a;drop"));
        assert!(!is_plain_identifier(""));
    }
}
