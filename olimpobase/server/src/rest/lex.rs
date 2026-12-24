//! Tokenizing helpers shared by the query string parsers.

use axum::http::StatusCode;

use crate::error::ApiError;

/// A malformed query string.
pub fn parse_error(message: impl Into<String>) -> ApiError {
    ApiError::api(StatusCode::BAD_REQUEST, "PGRST100", message)
}

/// Deepest bracket nesting accepted anywhere in a query string.
const MAX_BRACKETS: usize = 32;

/// Split at `separator` outside quotes and brackets.
///
/// `{` and `[` only open a group when they start an operand (after `.`), so
/// they can appear freely inside unquoted text. A range literal such as
/// `[1,10)` closes with either bracket.
pub fn split_top(input: &str, separator: char) -> Result<Vec<&str>, ApiError> {
    let mut parts = Vec::new();
    let mut stack = Vec::new();
    let (mut start, mut quoted, mut escaped, mut previous) = (0, false, false, separator);
    for (i, ch) in input.char_indices() {
        if quoted {
            match ch {
                _ if escaped => escaped = false,
                '\\' => escaped = true,
                '"' => quoted = false,
                _ => {}
            }
        } else {
            match ch {
                '"' => quoted = true,
                '(' => stack.push('('),
                '{' | '[' if previous == '.' => stack.push(ch),
                ')' if stack.pop().is_none() => return Err(parse_error("unbalanced parentheses")),
                '}' if stack.last() == Some(&'{') => {
                    stack.pop();
                }
                ']' if stack.last() == Some(&'[') => {
                    stack.pop();
                }
                _ if ch == separator && stack.is_empty() => {
                    parts.push(&input[start..i]);
                    start = i + ch.len_utf8();
                }
                _ => {}
            }
            if stack.len() > MAX_BRACKETS {
                return Err(parse_error("expression is nested too deeply"));
            }
        }
        previous = ch;
    }
    if quoted || !stack.is_empty() {
        return Err(parse_error("unterminated quote or parenthesis"));
    }
    parts.push(&input[start..]);
    Ok(parts)
}

/// Remove surrounding double quotes and backslash escapes, if quoted.
pub fn unquote(input: &str) -> String {
    let Some(inner) = input.strip_prefix('"').and_then(|s| s.strip_suffix('"')) else {
        return input.to_owned();
    };
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => out.extend(chars.next()),
            '"' if chars.peek() == Some(&'"') => out.extend(chars.next()),
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_outside_groups_and_quotes() {
        let split = |s| split_top(s, ',').unwrap();
        assert_eq!(split("a,b(c,d),\"e,f\""), ["a", "b(c,d)", "\"e,f\""]);
        assert_eq!(split("a.cs.{x,y},r.ov.[1,10),n.eq.a[b"), ["a.cs.{x,y}", "r.ov.[1,10)", "n.eq.a[b"]);
        assert_eq!(split("a.eq.\"x\\\",y\",b"), ["a.eq.\"x\\\",y\"", "b"]);
    }

    #[test]
    fn rejects_unbalanced_and_too_deep() {
        assert!(split_top("a(b", ',').is_err());
        assert!(split_top("a)", ',').is_err());
        assert!(split_top("\"a", ',').is_err());
        assert!(split_top(&"(".repeat(100), ',').is_err());
    }

    #[test]
    fn unquotes() {
        assert_eq!(unquote("\"a\\\"b\"\"c\""), "a\"b\"c");
        assert_eq!(unquote("plain"), "plain");
    }
}
