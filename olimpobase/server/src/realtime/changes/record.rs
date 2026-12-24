//! Turning the text values of a replicated row into typed JSON.

use serde_json::{Number, Value};

use super::pgoutput::Datum;

/// Type OIDs of the built-in types that have a JSON counterpart.
const BOOL: u32 = 16;
const INT8: u32 = 20;
const INT2: u32 = 21;
const INT4: u32 = 23;
const OID: u32 = 26;
const JSON: u32 = 114;
const FLOAT4: u32 = 700;
const FLOAT8: u32 = 701;
const NUMERIC: u32 = 1700;
const JSONB: u32 = 3802;

/// A number only if JSON keeps every digit; large numerics stay strings.
fn number(text: &str) -> Value {
    if let Ok(n) = text.parse::<i64>() {
        return n.into();
    }
    text.parse::<f64>()
        .ok()
        .filter(|f| f.to_string() == text)
        .and_then(Number::from_f64)
        .map_or_else(|| Value::String(text.to_owned()), Value::Number)
}

/// `None` for a value Postgres did not send.
pub fn value(type_oid: u32, datum: &Datum) -> Option<Value> {
    let text = match datum {
        Datum::Unchanged => return None,
        Datum::Null => return Some(Value::Null),
        Datum::Text(text) => text,
    };
    let string = || Value::String(text.clone());
    Some(match type_oid {
        BOOL => Value::Bool(text == "t"),
        INT2 | INT4 | INT8 | OID | FLOAT4 | FLOAT8 | NUMERIC => number(text),
        // The text of a json column is valid JSON; keep it as text if the
        // parser's depth limit says otherwise.
        JSON | JSONB => serde_json::from_str(text).unwrap_or_else(|_| string()),
        _ => string(),
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn types_values_without_losing_precision() {
        let text = |s: &str| Datum::Text(s.into());
        assert_eq!(value(INT8, &text("9007199254740993")), Some(json!(9_007_199_254_740_993_i64)));
        assert_eq!(value(NUMERIC, &text("12.5")), Some(json!(12.5)));
        assert_eq!(value(NUMERIC, &text("0.1234567890123456789")), Some(json!("0.1234567890123456789")));
        assert_eq!(value(FLOAT8, &text("NaN")), Some(json!("NaN")));
        assert_eq!(value(BOOL, &text("f")), Some(json!(false)));
        assert_eq!(value(JSONB, &text("{\"a\": 1}")), Some(json!({ "a": 1 })));
        assert_eq!(value(INT4, &Datum::Null), Some(Value::Null));
        assert_eq!(value(INT4, &Datum::Unchanged), None);
    }
}
