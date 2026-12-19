//! Server-URL binding for stored MCP OAuth tokens.
//!
//! A token file is keyed by the configured server name, and the name survives an
//! edit of the server's URL. A token recorded for one server URL is therefore not
//! usable at another: writes record the URL they were granted for, a record
//! granted for a different URL reads as absent (so the server asks for sign-in
//! instead). A record saved before the binding existed migrates only when its
//! recorded OAuth resource matches the configured URL. Equivalent URLs share a grant.

use reqwest::Url;
use serde_json::{Value, json};

/// The bookkeeping key recording the server URL a token file was granted for.
pub(super) const BINDING_KEY: &str = "server_url";

/// `url` normalized for comparing a grant's server URL: HTTP origins compare
/// case-insensitively with default ports dropped, trailing path slashes ignored,
/// and path case and query values kept as written. Missing, malformed and non-HTTP
/// values cannot establish provenance. User information and fragments are refused.
pub(super) fn resource_key(url: &str) -> Option<String> {
    let raw = url.trim();
    if raw.is_empty() {
        return None;
    }
    let parsed = Url::parse(raw).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") || !parsed.username().is_empty()
        || parsed.password().is_some() || parsed.fragment().is_some() {
        return None;
    }
    let Some(host) = parsed.host_str() else {
        return None;
    };
    let mut key = format!("{}://", parsed.scheme());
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
    /// A record without a binding whose recorded resource matches this URL.
    Legacy,
    /// Recorded for an equivalent server URL.
    Matches,
    /// Recorded for a different server URL: the grant does not apply.
    Mismatch,
}

/// Classify a stored record against the destination. Legacy migration requires
/// the resource already present in the record, before any access or refresh.
pub(super) fn classify(state: &Value, server_url: &str) -> Bound {
    let Some(binding) = resource_key(server_url) else {
        return Bound::Mismatch;
    };
    if state.get(BINDING_KEY).is_some() {
        return if stored_binding(state).as_deref() == Some(binding.as_str()) { Bound::Matches } else { Bound::Mismatch };
    }
    match state.get("resource").and_then(Value::as_str).and_then(resource_key) {
        Some(resource) if resource == binding => Bound::Legacy,
        _ => Bound::Mismatch,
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
    fn malformed_and_non_http_values_cannot_establish_provenance() {
        assert_eq!(resource_key(""), None);
        assert_eq!(resource_key("   "), None);
        assert_eq!(resource_key("not a url"), None);
        assert_eq!(resource_key("stdio://server"), None);
        assert_eq!(resource_key("https://user:secret@mcp.example/mcp"), None);
        assert_eq!(resource_key("https://user@mcp.example/mcp"), None);
        assert_eq!(resource_key("https://:secret@mcp.example/mcp"), None);
        assert_eq!(resource_key("https://mcp.example/mcp#other"), None);
        assert_eq!(resource_key("https://[::1]:8443/mcp"), Some("https://[::1]:8443/mcp".to_owned()));
    }

    #[test]
    fn a_legacy_record_migrates_only_at_its_recorded_resource() {
        let legacy = json!({"access_token": "a", "resource":"https://mcp.example/mcp"});
        assert_eq!(classify(&legacy, "https://mcp.example/mcp"), Bound::Legacy);
        assert_eq!(classify(&legacy, "https://other.example/mcp"), Bound::Mismatch);
        assert_eq!(classify(&json!({"access_token":"a"}), "https://mcp.example/mcp"), Bound::Mismatch);
        let bound = json!({"access_token": "a", BINDING_KEY: "https://mcp.example/mcp"});
        assert_eq!(classify(&bound, "https://MCP.EXAMPLE:443/mcp/"), Bound::Matches);
        assert_eq!(classify(&bound, "https://other.example/mcp"), Bound::Mismatch);
        assert_eq!(classify(&json!({"access_token": "a", BINDING_KEY: "not a url"}), "https://mcp.example/mcp"), Bound::Mismatch);
        assert_eq!(classify(&bound, "  "), Bound::Mismatch);
        assert_eq!(classify(&json!({"resource":"https://mcp.example/mcp", BINDING_KEY:null}), "https://mcp.example/mcp"), Bound::Mismatch);
    }
}
