//! Which URLs an email link or grant may send the browser to.
//!
//! An open redirect here would leak session tokens, so anything doubtful falls
//! back to the configured site URL.

use crate::config::AuthConfig;

/// `(origin, rest)` of an absolute URL, or `None` when it looks hostile.
fn split(url: &str) -> Option<(String, &str)> {
    if url.chars().any(|c| c.is_control() || c.is_whitespace() || c == '\\') {
        return None;
    }
    let (scheme, after) = url.split_once("://")?;
    let valid_scheme = scheme.starts_with(|c: char| c.is_ascii_alphabetic())
        && scheme.chars().all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c));
    if !valid_scheme {
        return None;
    }
    let end = after.find(['/', '?', '#']).unwrap_or(after.len());
    let (authority, rest) = after.split_at(end);
    // `user@host` is the classic way to disguise the real destination.
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    Some((format!("{scheme}://{authority}").to_ascii_lowercase(), rest))
}

/// Dot segments would let a path wildcard escape its prefix.
fn traverses(rest: &str) -> bool {
    let path = rest.split(['?', '#']).next().unwrap_or_default().to_ascii_lowercase().replace("%2e", ".");
    path.split('/').any(|segment| segment == "..")
}

pub fn is_allowed(config: &AuthConfig, candidate: &str) -> bool {
    let Some((origin, rest)) = split(candidate) else {
        return false;
    };
    if traverses(rest) {
        return false;
    }
    if split(&config.site_url).is_some_and(|(site, _)| site == origin) {
        return true;
    }
    config.redirect_allow_list.iter().any(|entry| match entry.strip_suffix('*') {
        // The wildcard only ever extends the path: the origin must match whole.
        Some(prefix) => split(prefix).is_some_and(|(o, path)| o == origin && rest.starts_with(path)),
        None => entry == candidate,
    })
}

/// The requested target if allowed, the site URL otherwise.
pub fn resolve(config: &AuthConfig, requested: Option<&str>) -> String {
    match requested {
        Some(url) if is_allowed(config, url) => url.to_owned(),
        _ => config.site_url.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    fn config() -> AuthConfig {
        let mut auth = Config::with_defaults(String::new(), String::new()).auth;
        auth.site_url = "https://app.example.com".into();
        auth.redirect_allow_list =
            vec!["https://good.com*".into(), "https://docs.example.com/cb/*".into(), "myapp://login".into()];
        auth
    }

    #[test]
    fn accepts_site_origin_exact_and_wildcard_entries() {
        for url in [
            "https://app.example.com",
            "https://app.example.com/a?b=1",
            "HTTPS://APP.EXAMPLE.COM/x",
            "https://good.com/anything",
            "https://docs.example.com/cb/done",
            "myapp://login",
        ] {
            assert!(is_allowed(&config(), url), "{url}");
        }
    }

    #[test]
    fn rejects_prefix_userinfo_and_traversal_tricks() {
        for url in [
            "https://good.com.evil.com",
            "https://good.com@evil.com",
            "https://app.example.com.evil.com/",
            "https://app.example.com:8443/",
            "http://app.example.com/",
            "https://evil.com/?u=https://app.example.com",
            "https://evil.com\\@app.example.com",
            "https://docs.example.com/cb/../admin",
            "https://docs.example.com/cb/%2E%2e/admin",
            "https://docs.example.com/other",
            "//evil.com",
            "/relative",
            "javascript:alert(1)",
            "myapp://login/extra",
        ] {
            assert!(!is_allowed(&config(), url), "{url}");
        }
        assert_eq!(resolve(&config(), Some("https://evil.com")), "https://app.example.com");
        assert_eq!(resolve(&config(), None), "https://app.example.com");
    }
}
