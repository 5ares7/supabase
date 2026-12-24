//! Splits a SQL script into statements.
//!
//! The extended protocol, needed to learn column types, takes one statement at
//! a time. The scanner only understands enough SQL to know where a `;` ends a
//! statement: quotes, comments, dollar quoting and `BEGIN ATOMIC` bodies.

use serde_json::Value;

use crate::error::ApiError;

#[derive(Debug, PartialEq)]
pub struct Statement {
    pub sql: String,
    /// `BEGIN`, `COMMIT`, `VACUUM`...: the script manages transactions itself.
    pub controls_transaction: bool,
}

const TRANSACTION_CONTROL: [&str; 6] = ["begin", "start", "commit", "end", "rollback", "abort"];

/// Split `script`, replacing `$n` outside of quotes with `parameters[n - 1]`.
///
/// Parameters become untyped literals, which Postgres resolves exactly like
/// untyped parameters. The caller may already run any SQL, so this is a
/// convenience, not a security boundary.
pub fn split(script: &str, parameters: &[Value]) -> Result<Vec<Statement>, ApiError> {
    let mut statements = Vec::new();
    let mut sql = String::new();
    let mut words: Vec<String> = Vec::new();
    // Nesting inside a `BEGIN ATOMIC ... END` function body.
    let mut atomic_depth = 0_usize;
    let mut rest = script;

    let mut finish = |sql: &mut String, words: &mut Vec<String>| {
        if let Some(first) = words.first() {
            let controls_transaction = TRANSACTION_CONTROL.contains(&first.as_str());
            statements.push(Statement { sql: sql.trim().to_owned(), controls_transaction });
        }
        sql.clear();
        words.clear();
    };

    while let Some(c) = rest.chars().next() {
        let len = match c {
            '\'' => {
                let escapes = words.last().is_some_and(|w| w == "e") && sql.ends_with(['e', 'E']);
                quoted(rest, '\'', escapes)
            }
            '"' => quoted(rest, '"', false),
            '-' if rest.starts_with("--") => rest.find('\n').unwrap_or(rest.len()),
            '/' if rest.starts_with("/*") => block_comment(rest),
            '$' => match dollar_quoted(rest) {
                Some(len) => len,
                None => {
                    let digits = rest[1..].bytes().take_while(u8::is_ascii_digit).count();
                    if digits > 0 && !parameters.is_empty() {
                        sql.push_str(&literal(&rest[1..=digits], parameters)?);
                        rest = &rest[1 + digits..];
                        continue;
                    }
                    1 + digits
                }
            },
            ';' if atomic_depth == 0 => {
                finish(&mut sql, &mut words);
                rest = &rest[1..];
                continue;
            }
            c if c.is_alphabetic() || c == '_' => {
                let len = rest.find(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$')).unwrap_or(rest.len());
                let word = rest[..len].to_ascii_lowercase();
                match word.as_str() {
                    "atomic" if words.last().is_some_and(|w| w == "begin") => atomic_depth = 1,
                    "case" if atomic_depth > 0 => atomic_depth += 1,
                    "end" if atomic_depth > 0 => atomic_depth -= 1,
                    _ => {}
                }
                words.push(word);
                len
            }
            c => {
                if !c.is_whitespace() && words.is_empty() {
                    // `(select 1)` is a statement too.
                    words.push(c.to_string());
                }
                c.len_utf8()
            }
        };
        sql.push_str(&rest[..len]);
        rest = &rest[len..];
    }
    finish(&mut sql, &mut words);
    Ok(statements)
}

/// Length of a quoted token, including both quotes. A doubled quote reads as
/// two adjacent tokens, which is equivalent for splitting.
fn quoted(s: &str, quote: char, escapes: bool) -> usize {
    let mut chars = s.char_indices().skip(1);
    while let Some((i, c)) = chars.next() {
        if c == '\\' && escapes {
            chars.next();
        } else if c == quote {
            if escapes && s[i + 1..].starts_with(quote) {
                chars.next();
                continue;
            }
            return i + 1;
        }
    }
    s.len()
}

/// Block comments nest in Postgres.
fn block_comment(s: &str) -> usize {
    let bytes = s.as_bytes();
    let (mut depth, mut i) = (0_usize, 0);
    while i + 1 < bytes.len() {
        match &bytes[i..i + 2] {
            b"/*" => {
                depth += 1;
                i += 2;
            }
            b"*/" => {
                depth -= 1;
                i += 2;
                if depth == 0 {
                    return i;
                }
            }
            _ => i += 1,
        }
    }
    s.len()
}

/// Length of `$tag$ ... $tag$`, or `None` when `s` does not open one.
fn dollar_quoted(s: &str) -> Option<usize> {
    let end = s[1..].find('$')? + 1;
    let name = &s[1..end];
    if name.starts_with(|c: char| c.is_ascii_digit()) || !name.chars().all(|c| c.is_alphanumeric() || c == '_') {
        return None;
    }
    let tag = &s[..=end];
    Some(s[tag.len()..].find(tag).map_or(s.len(), |i| i + 2 * tag.len()))
}

fn literal(index: &str, parameters: &[Value]) -> Result<String, ApiError> {
    let value = index
        .parse::<usize>()
        .ok()
        .and_then(|n| parameters.get(n.checked_sub(1)?))
        .ok_or_else(|| ApiError::BadRequest(format!("there is no parameter ${index}")))?;
    let text = match value {
        Value::Null => return Ok("null".into()),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    let quoted = text.replace('\'', "''");
    // The E'' form does not depend on standard_conforming_strings.
    Ok(if text.contains('\\') { format!(" E'{}'", quoted.replace('\\', "\\\\")) } else { format!("'{quoted}'") })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sqls(script: &str) -> Vec<String> {
        split(script, &[]).unwrap().into_iter().map(|s| s.sql).collect()
    }

    #[test]
    fn splits_on_top_level_semicolons() {
        assert_eq!(sqls("select 1; select 2;;\n "), ["select 1", "select 2"]);
        assert_eq!(sqls("(select 1); values (2)"), ["(select 1)", "values (2)"]);
        assert!(sqls(" -- only a comment").is_empty());
    }

    #[test]
    fn respects_quotes_and_comments() {
        assert_eq!(sqls("select 'a;''b;', \"c;d\"; select 1").len(), 2);
        assert_eq!(sqls(r"select e'it\'s; fine'; select 1").len(), 2);
        assert_eq!(sqls(r"select 'ends in backslash\'; select 1").len(), 2);
        assert_eq!(sqls("select 1 /* a; /* b; */ c; */; -- d;\nselect 2").len(), 2);
        assert_eq!(sqls("do $x$ begin perform 1; $$;$$ end $x$; select 1").len(), 2);
        assert_eq!(sqls("select 'ñ;é', 'sin cerrar;"), ["select 'ñ;é', 'sin cerrar;"]);
    }

    #[test]
    fn keeps_atomic_bodies_whole() {
        let body = "create function f() returns int begin atomic select 1; select case when true then 1 end; end";
        assert_eq!(sqls(&format!("{body}; select 1")), [body, "select 1"]);
    }

    #[test]
    fn detects_transaction_control() {
        let script = split("BEGIN; select 1; commit", &[]).unwrap();
        assert_eq!(script.iter().map(|s| s.controls_transaction).collect::<Vec<_>>(), [true, false, true]);
    }

    #[test]
    fn inlines_parameters_as_literals() {
        let params = [json!("o'neil"), json!(5), json!(null), json!({"a": "\\"})];
        let out = split("select $1, $2, $3, $4, '$1', $$ $1 $$", &params).unwrap();
        assert_eq!(out[0].sql, r#"select 'o''neil', '5', null,  E'{"a":"\\\\"}', '$1', $$ $1 $$"#);
        assert!(split("select $9", &params).is_err());
        assert_eq!(sqls("select $1"), ["select $1"]);
    }
}
