//! Tokenizing helpers shared by the query string parsers.

use axum::http::StatusCode;

use crate::error::ApiError;

/// A malformed query string.
pub fn parse_error(message: impl Into<String>) -> ApiError {
    ApiError::api(StatusCode::BAD_REQUEST, "PGRST100", message)
}

/// Deepest bracket nesting accepted anywhere in a query string.
const MAX_BRACKETS: usize = 32;

/// Whether a `"` after `previous` starts a quoted value or name rather than
/// being part of unquoted text.
fn opens_quote(previous: char, separator: char, open: Option<&char>) -> bool {
    previous == separator || matches!(previous, ',' | '(' | '.' | ':' | '!' | '>') || matches!(open, Some('{' | '['))
}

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
                '"' if opens_quote(previous, separator, stack.last()) => quoted = true,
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

/// The double quoted string that `input` starts with, unescaped, and what
/// follows it.
pub fn quoted_prefix(input: &str) -> Option<(String, &str)> {
    let mut chars = input.strip_prefix('"')?.char_indices();
    let mut value = String::new();
    while let Some((i, ch)) = chars.next() {
        match ch {
            '\\' => value.extend(chars.next().map(|(_, escaped)| escaped)),
            // `i` counts from after the opening quote.
            '"' => return Some((value, &input[i + 2..])),
            _ => value.push(ch),
        }
    }
    None
}

/// Remove the quotes and escapes of a value that is quoted as a whole. As in
/// PostgREST, any other quote is an ordinary character.
pub fn unquote(input: &str) -> String {
    match quoted_prefix(input) {
        Some((value, "")) => value,
        _ => input.to_owned(),
    }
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
        assert_eq!(unquote("\"a\\\"b\""), "a\"b");
        assert_eq!(unquote("\"a\"b\""), "\"a\"b\"");
        assert_eq!(unquote("plain"), "plain");
    }
}
