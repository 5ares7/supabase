//! `@graphql({...})` comment directives, the configuration surface of
//! `pg_graphql`.

use serde_json::{Map, Value};

/// The JSON object of the directive in a catalog comment, if there is one.
/// A malformed directive is logged and ignored, as the object stays usable.
pub fn parse(comment: Option<&str>) -> Map<String, Value> {
    let Some((_, rest)) = comment.and_then(|c| c.split_once("@graphql(")) else {
        return Map::new();
    };
    match serde_json::Deserializer::from_str(rest).into_iter::<Value>().next() {
        Some(Ok(Value::Object(object))) => object,
        _ => {
            tracing::warn!(comment = rest, "ignoring a malformed @graphql comment directive");
            Map::new()
        }
    }
}

pub fn string(directive: &Map<String, Value>, key: &str) -> Option<String> {
    directive.get(key).and_then(Value::as_str).map(str::to_owned)
}

pub fn flag(directive: &Map<String, Value>, key: &str) -> bool {
    directive.get(key).and_then(Value::as_bool).unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_object_inside_a_longer_comment() {
        let found = parse(Some("Posts. @graphql({\"inflect_names\": true, \"name\": \"a)b\"}) more"));
        assert!(flag(&found, "inflect_names"));
        assert_eq!(string(&found, "name").as_deref(), Some("a)b"));
    }

    #[test]
    fn ignores_what_is_not_a_directive() {
        assert!(parse(None).is_empty());
        assert!(parse(Some("plain")).is_empty());
        assert!(parse(Some("@graphql(nonsense)")).is_empty());
    }
}
