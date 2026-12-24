//! How SQL names become GraphQL names.

/// `true` when `name` is a legal GraphQL name outside the reserved `__` space.
pub fn is_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !name.starts_with("__")
}

pub fn lower_first(name: &str) -> String {
    let mut chars = name.chars();
    chars.next().map(|c| c.to_lowercase().chain(chars).collect()).unwrap_or_default()
}

fn pascal(name: &str) -> String {
    name.split('_')
        .map(|part| {
            let mut chars = part.chars();
            chars.next().map(|c| c.to_uppercase().chain(chars).collect::<String>()).unwrap_or_default()
        })
        .collect()
}

/// Type name of a table or enum.
pub fn type_name(sql: &str, inflect: bool) -> String {
    if inflect { pascal(sql) } else { sql.to_owned() }
}

/// Field name of a column, function or argument.
pub fn field_name(sql: &str, inflect: bool) -> String {
    if inflect { lower_first(&pascal(sql)) } else { sql.to_owned() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inflects_only_when_asked() {
        assert_eq!(type_name("blog_post", false), "blog_post");
        assert_eq!(type_name("blog_post", true), "BlogPost");
        assert_eq!(field_name("created_at", true), "createdAt");
        assert_eq!(lower_first("Blog"), "blog");
    }

    #[test]
    fn rejects_names_graphql_cannot_express() {
        assert!(is_name("_a1"));
        assert!(!is_name("1a"));
        assert!(!is_name("a-b"));
        assert!(!is_name("__typename"));
        assert!(!is_name(""));
    }
}
