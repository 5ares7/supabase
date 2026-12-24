//! A column reference with an optional JSON path: `data->items->>0`.

use super::lex::{parse_error, unquote};
use crate::error::ApiError;

const MAX_PATH: usize = 16;

#[derive(Clone, Debug, PartialEq)]
pub struct Step {
    /// `->>` (text result) rather than `->` (JSON result).
    pub text: bool,
    pub key: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Field {
    pub column: String,
    pub path: Vec<Step>,
}

impl Field {
    pub fn parse(input: &str) -> Result<Self, ApiError> {
        let mut pieces = input.split("->");
        let column = unquote(pieces.next().unwrap_or_default().trim());
        if column.is_empty() {
            return Err(parse_error("empty column name"));
        }
        let mut path = Vec::new();
        for piece in pieces {
            let (text, key) = match piece.strip_prefix('>') {
                Some(key) => (true, key),
                None => (false, piece),
            };
            let key = unquote(key.trim());
            if key.is_empty() || key.contains('\0') || path.len() == MAX_PATH {
                return Err(parse_error(format!("invalid JSON path in \"{input}\"")));
            }
            path.push(Step { text, key });
        }
        Ok(Self { column, path })
    }

    /// Default output name: the last key that is not an array index.
    pub fn output_name(&self) -> &str {
        self.path.iter().rev().map(|s| s.key.as_str()).find(|k| k.parse::<i32>().is_err()).unwrap_or(&self.column)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_paths() {
        let field = Field::parse("data->a->>0").unwrap();
        assert_eq!(field.column, "data");
        assert_eq!(field.path, [Step { text: false, key: "a".into() }, Step { text: true, key: "0".into() }]);
        assert_eq!(field.output_name(), "a");
        assert!(Field::parse("data->").is_err());
        assert!(Field::parse("->a").is_err());
    }
}
