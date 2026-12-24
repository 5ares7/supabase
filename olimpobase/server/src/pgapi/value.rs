//! Postgres text output to JSON, with the same typing rules as upstream.

use serde_json::{Number, Value};
use tokio_postgres::types::{Kind, Type};

/// Largest integer a JavaScript client reads without losing precision.
const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;

pub fn from_text(ty: &Type, text: Option<&str>) -> Value {
    let Some(text) = text else { return Value::Null };
    let string = || Value::String(text.to_owned());
    if let Kind::Array(element) = ty.kind() {
        return parse_array(element, text).unwrap_or_else(string);
    }
    match *ty {
        Type::BOOL => Value::Bool(text == "t"),
        Type::INT2 | Type::INT4 | Type::INT8 | Type::OID => match text.parse::<i64>() {
            Ok(n) if n.unsigned_abs() <= MAX_SAFE_INTEGER => n.into(),
            _ => string(),
        },
        // NaN and Infinity have no JSON number.
        Type::FLOAT4 | Type::FLOAT8 => {
            text.parse::<f64>().ok().and_then(Number::from_f64).map_or_else(string, Value::Number)
        }
        Type::JSON | Type::JSONB => serde_json::from_str(text).unwrap_or_else(|_| string()),
        _ => string(),
    }
}

/// Parse `{1,2,{...}}`. `None` when the text is not a plain array literal
/// (for example with explicit bounds, `[0:1]={1,2}`).
fn parse_array(element: &Type, text: &str) -> Option<Value> {
    let mut chars = text.chars().peekable();
    if chars.next()? != '{' {
        return None;
    }
    // One entry per open brace.
    let mut stack: Vec<Vec<Value>> = vec![Vec::new()];
    loop {
        match chars.next()? {
            '{' => stack.push(Vec::new()),
            '}' => {
                let done = Value::Array(stack.pop()?);
                match stack.last_mut() {
                    Some(parent) => parent.push(done),
                    None => return chars.next().is_none().then_some(done),
                }
            }
            ',' => {}
            '"' => {
                let mut item = String::new();
                loop {
                    match chars.next()? {
                        '\\' => item.push(chars.next()?),
                        '"' => break,
                        c => item.push(c),
                    }
                }
                stack.last_mut()?.push(from_text(element, Some(&item)));
            }
            first => {
                let mut item = String::from(first);
                while let Some(c) = chars.next_if(|c| !matches!(c, ',' | '}')) {
                    item.push(c);
                }
                let value = if item == "NULL" { None } else { Some(item.as_str()) };
                stack.last_mut()?.push(from_text(element, value));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn scalars() {
        assert_eq!(from_text(&Type::BOOL, Some("t")), json!(true));
        assert_eq!(from_text(&Type::INT8, Some("42")), json!(42));
        assert_eq!(from_text(&Type::INT8, Some("9223372036854775807")), json!("9223372036854775807"));
        assert_eq!(from_text(&Type::NUMERIC, Some("1.10")), json!("1.10"));
        assert_eq!(from_text(&Type::FLOAT8, Some("NaN")), json!("NaN"));
        assert_eq!(from_text(&Type::JSONB, Some("{\"a\":1}")), json!({"a": 1}));
        assert_eq!(from_text(&Type::TEXT, None), Value::Null);
    }

    #[test]
    fn arrays() {
        assert_eq!(from_text(&Type::INT4_ARRAY, Some("{1,NULL,3}")), json!([1, null, 3]));
        assert_eq!(from_text(&Type::INT4_ARRAY, Some("{{1,2},{3,4}}")), json!([[1, 2], [3, 4]]));
        assert_eq!(
            from_text(&Type::TEXT_ARRAY, Some(r#"{a,"b,c","q\"\\","NULL",""}"#)),
            json!(["a", "b,c", "q\"\\", "NULL", ""])
        );
        assert_eq!(from_text(&Type::TEXT_ARRAY, Some("{}")), json!([]));
        assert_eq!(from_text(&Type::INT4_ARRAY, Some("[0:1]={1,2}")), json!("[0:1]={1,2}"));
        assert_eq!(from_text(&Type::INT4_ARRAY, Some("{1,2")), json!("{1,2"));
    }
}
