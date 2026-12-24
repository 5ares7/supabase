//! Small, audited helpers for building SQL text.
//!
//! Only identifiers that were first validated against the schema cache (or
//! that come from the Postgres catalog itself) ever reach these helpers. User
//! supplied *values* are always sent as bind parameters, never inlined.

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
