//! Server-URL binding for stored MCP OAuth tokens.
//!
//! A token file is keyed by the configured server name, and the name survives an
//! edit of the server's URL. A token recorded for one server URL is therefore not
//! usable at another: writes record the URL they were granted for, a record
//! granted for a different URL reads as absent (so the server asks for sign-in
//! instead), and a record saved before the binding existed adopts the URL it is
//! first used with. Equivalent HTTP origins still share a grant.

use reqwest::Url;
use serde_json::{Value, json};

/// The bookkeeping key recording the server URL a token file was granted for.
pub(super) const BINDING_KEY: &str = "server_url";

/// `url` normalized for comparing a grant's server URL: HTTP origins compare
/// case-insensitively with default ports dropped, trailing path slashes ignored,
/// and path case and query values kept as written. `None` when nothing was
/// given; a malformed or non-HTTP value is kept as written so it never reads as
/// an unbound legacy grant.
pub(super) fn resource_key(url: &str) -> Option<String> {
    let raw = url.trim();
    if raw.is_empty() {
        return None;
    }
    let Ok(parsed) = Url::parse(raw) else {
        return Some(raw.to_owned());
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return Some(raw.to_owned());
    }
    let Some(host) = parsed.host_str() else {
        return Some(raw.to_owned());
    };
    let mut key = format!("{}://", parsed.scheme());
    if !parsed.username().is_empty() || parsed.password().is_some() {
        key.push_str(parsed.username());
        if let Some(password) = parsed.password() {
            key.push(':');
            key.push_str(password);
        }
        key.push('@');
    }
    key.push_str(host);
    if let Some(port) = parsed.port() {
        key.push(':');
        key.push_str(&port.to_string());
    }
    key.push_str(parsed.path().trim_end_matches('/'));
    if let Some(query) = parsed.query() {
        key.push('?');
        key.push_str(query);
    }
    if let Some(fragment) = parsed.fragment() {
        key.push('#');
        key.push_str(fragment);
    }
    Some(key)
}

/// The binding recorded on a stored token record; `None` for a record from
/// before the binding existed.
pub(super) fn stored_binding(state: &Value) -> Option<String> {
    resource_key(state.get(BINDING_KEY)?.as_str()?)
}

/// What a stored record's binding says about a request to one server URL.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Bound {
    /// A record from before the binding existed: adopt the URL on first use.
    Legacy,
    /// Recorded for an equivalent server URL.
    Matches,
    /// Recorded for a different server URL: the grant does not apply.
    Mismatch,
}

/// Classify a stored record against the server URL a request goes to. A URL
/// with no comparable key keeps the record usable, as before the binding.
pub(super) fn classify(state: &Value, server_url: &str) -> Bound {
    let Some(binding) = resource_key(server_url) else {
        return Bound::Matches;
    };
    match stored_binding(state) {
        None => Bound::Legacy,
        Some(stored) if stored == binding => Bound::Matches,
        Some(_) => Bound::Mismatch,
    }
}

/// The value a token write records for `server_url`.
pub(super) fn binding_value(server_url: &str) -> Value {
    json!(resource_key(server_url))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn equivalent_http_origins_share_a_key() {
        assert_eq!(resource_key("https://MCP.Example/mcp/"), resource_key("https://mcp.example/mcp"));
        assert_eq!(resource_key("https://mcp.example:443/mcp"), resource_key("https://mcp.example/mcp"));
        assert_eq!(resource_key("http://mcp.example:80/"), resource_key("http://mcp.example"));
        assert_eq!(resource_key("  https://mcp.example/mcp  "), resource_key("https://mcp.example/mcp"));
    }

    #[test]
    fn path_case_port_path_and_query_stay_significant() {
        assert_ne!(resource_key("https://mcp.example/MCP"), resource_key("https://mcp.example/mcp"));
        assert_ne!(resource_key("https://mcp.example:8443/mcp"), resource_key("https://mcp.example/mcp"));
        assert_ne!(resource_key("https://mcp.example/other"), resource_key("https://mcp.example/mcp"));
        assert_ne!(resource_key("https://mcp.example/mcp?v=1"), resource_key("https://mcp.example/mcp?v=2"));
        assert_ne!(resource_key("http://mcp.example/mcp"), resource_key("https://mcp.example/mcp"));
    }

    #[test]
    fn malformed_and_non_http_values_are_not_unbound() {
        assert_eq!(resource_key(""), None);
        assert_eq!(resource_key("   "), None);
        assert_eq!(resource_key("not a url"), Some("not a url".to_owned()));
        assert_eq!(resource_key("stdio://server"), Some("stdio://server".to_owned()));
        assert_eq!(resource_key("https://[::1]:8443/mcp"), Some("https://[::1]:8443/mcp".to_owned()));
    }

    #[test]
    fn a_legacy_record_adopts_the_url_and_a_record_from_another_url_does_not() {
        let legacy = json!({"access_token": "a"});
        assert_eq!(classify(&legacy, "https://mcp.example/mcp"), Bound::Legacy);
        let bound = json!({"access_token": "a", BINDING_KEY: "https://mcp.example/mcp"});
        assert_eq!(classify(&bound, "https://MCP.EXAMPLE:443/mcp/"), Bound::Matches);
        assert_eq!(classify(&bound, "https://other.example/mcp"), Bound::Mismatch);
        assert_eq!(classify(&json!({"access_token": "a", BINDING_KEY: "not a url"}), "https://mcp.example/mcp"), Bound::Mismatch);
        assert_eq!(classify(&bound, "  "), Bound::Matches);
    }
}
