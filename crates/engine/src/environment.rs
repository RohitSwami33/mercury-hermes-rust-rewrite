//! Native configuration aliases. Stock agent variables belong to the upstream adapters.
use anyhow::{Result, ensure};
use std::ffi::OsString;

pub fn legacy(key: &str) -> Option<&'static str> {
    Some(match key {
        "MERCURY_DATA_DIR" => "HERMES_RUST_DATA_DIR",
        "MERCURY_BASE_URL" => "HERMES_RUST_BASE_URL",
        "MERCURY_MODEL" => "HERMES_RUST_MODEL",
        "MERCURY_API_KEY" => "HERMES_RUST_API_KEY",
        "MERCURY_PROVIDER_KIND" => "HERMES_RUST_PROVIDER_KIND",
        "MERCURY_COMMANDCODE_ZDR" => "HERMES_RUST_COMMANDCODE_ZDR",
        "MERCURY_CLIPROXYAPI_SETTINGS" => "HERMES_RUST_CLIPROXYAPI_SETTINGS",
        "MERCURY_MCP_URL" => "HERMES_RUST_MCP_URL",
        "MERCURY_MCP_TOKEN" => "HERMES_RUST_MCP_TOKEN",
        "MERCURY_GATEWAY_SERVER_TOKEN" => "HERMES_RUST_GATEWAY_TOKEN",
        "MERCURY_GATEWAY_TOKEN" => "HERMES_GATEWAY_TOKEN",
        "MERCURY_GATEWAY_URL" => "HERMES_GATEWAY_URL",
        "MERCURY_DASHBOARD_SESSION_TOKEN" => "HERMES_DASHBOARD_SESSION_TOKEN",
        "MERCURY_DASHBOARD_PUBLIC_URL" => "HERMES_DASHBOARD_PUBLIC_URL",
        "MERCURY_DASHBOARD_BASIC_AUTH_USERNAME" => "HERMES_DASHBOARD_BASIC_AUTH_USERNAME",
        "MERCURY_DASHBOARD_BASIC_AUTH_PASSWORD" => "HERMES_DASHBOARD_BASIC_AUTH_PASSWORD",
        "MERCURY_DASHBOARD_BASIC_AUTH_PASSWORD_HASH" => "HERMES_DASHBOARD_BASIC_AUTH_PASSWORD_HASH",
        "MERCURY_DASHBOARD_BASIC_AUTH_TTL_SECONDS" => "HERMES_DASHBOARD_BASIC_AUTH_TTL_SECONDS",
        "MERCURY_ANON_API_SECRET" => "HERMES_ANON_API_SECRET",
        "MERCURY_PREVIEW_FULL_CONNECTORS" => "HERMES_PREVIEW_FULL_CONNECTORS",
        "MERCURY_HERDR_CORE" => "HERMES_HERDR_CORE",
        "MERCURY_PYTHON_HOST" => "HERMES_PYTHON_HOST",
        "MERCURY_WAYLAND_IME" => "HERMES_WAYLAND_IME",
        "MERCURY_BACKDROP" => "HERMES_RUST_BACKDROP",
        "MERCURY_WEBVIEW_TRACE" => "HERMES_RUST_WEBVIEW_TRACE",
        _ => return None,
    })
}

fn lookup(key: &str, mut read: impl FnMut(&str) -> Option<OsString>) -> Option<OsString> {
    read(key).or_else(|| legacy(key).and_then(read))
}

pub fn var_os(key: &str) -> Option<OsString> {
    lookup(key, |name| std::env::var_os(name))
}

pub fn var(key: &str) -> Result<Option<String>> {
    var_os(key).map(|raw| raw.into_string().map_err(|_| anyhow::anyhow!("{key} must contain valid Unicode"))).transpose()
}

/// Authentication and routing must fail closed when the selected setting is malformed.
pub fn nonempty(key: &str) -> Result<Option<String>> {
    let value = var(key)?;
    ensure!(value.as_ref().is_none_or(|value| !value.trim().is_empty()), "{key} must not be empty");
    Ok(value)
}

pub fn validate_provider() -> Result<()> {
    if let Some(kind) = var("MERCURY_PROVIDER_KIND")? {
        ensure!(matches!(kind.as_str(), "auto" | "cliproxyapi" | "opencode_go" | "commandcode"),
            "Invalid MERCURY_PROVIDER_KIND. Expected auto, cliproxyapi, opencode_go or commandcode");
    }
    if let Some(value) = var("MERCURY_COMMANDCODE_ZDR")? {
        ensure!(matches!(value.trim(), "0" | "1" | "true" | "false" | "on" | "off"), "Invalid MERCURY_COMMANDCODE_ZDR");
    }
    if let Some(url) = nonempty("MERCURY_BASE_URL")? {
        ensure!(reqwest::Url::parse(&url).is_ok_and(|url| matches!(url.scheme(), "http" | "https") && url.host().is_some()), "Invalid MERCURY_BASE_URL");
    }
    // Local endpoints may intentionally use an empty key or select their own model.
    var("MERCURY_API_KEY")?;
    var("MERCURY_MODEL")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_settings_fall_back_only_to_their_own_legacy_alias() {
        for (key, alias) in [
            ("MERCURY_DATA_DIR", "HERMES_RUST_DATA_DIR"),
            ("MERCURY_BASE_URL", "HERMES_RUST_BASE_URL"),
            ("MERCURY_MODEL", "HERMES_RUST_MODEL"),
            ("MERCURY_API_KEY", "HERMES_RUST_API_KEY"),
            ("MERCURY_PROVIDER_KIND", "HERMES_RUST_PROVIDER_KIND"),
            ("MERCURY_COMMANDCODE_ZDR", "HERMES_RUST_COMMANDCODE_ZDR"),
            ("MERCURY_CLIPROXYAPI_SETTINGS", "HERMES_RUST_CLIPROXYAPI_SETTINGS"),
            ("MERCURY_MCP_URL", "HERMES_RUST_MCP_URL"),
            ("MERCURY_MCP_TOKEN", "HERMES_RUST_MCP_TOKEN"),
            ("MERCURY_GATEWAY_SERVER_TOKEN", "HERMES_RUST_GATEWAY_TOKEN"),
            ("MERCURY_GATEWAY_TOKEN", "HERMES_GATEWAY_TOKEN"),
            ("MERCURY_GATEWAY_URL", "HERMES_GATEWAY_URL"),
            ("MERCURY_DASHBOARD_SESSION_TOKEN", "HERMES_DASHBOARD_SESSION_TOKEN"),
            ("MERCURY_DASHBOARD_PUBLIC_URL", "HERMES_DASHBOARD_PUBLIC_URL"),
            ("MERCURY_DASHBOARD_BASIC_AUTH_USERNAME", "HERMES_DASHBOARD_BASIC_AUTH_USERNAME"),
            ("MERCURY_DASHBOARD_BASIC_AUTH_PASSWORD", "HERMES_DASHBOARD_BASIC_AUTH_PASSWORD"),
            ("MERCURY_DASHBOARD_BASIC_AUTH_PASSWORD_HASH", "HERMES_DASHBOARD_BASIC_AUTH_PASSWORD_HASH"),
            ("MERCURY_DASHBOARD_BASIC_AUTH_TTL_SECONDS", "HERMES_DASHBOARD_BASIC_AUTH_TTL_SECONDS"),
            ("MERCURY_ANON_API_SECRET", "HERMES_ANON_API_SECRET"),
            ("MERCURY_PREVIEW_FULL_CONNECTORS", "HERMES_PREVIEW_FULL_CONNECTORS"),
            ("MERCURY_HERDR_CORE", "HERMES_HERDR_CORE"),
            ("MERCURY_PYTHON_HOST", "HERMES_PYTHON_HOST"),
            ("MERCURY_WAYLAND_IME", "HERMES_WAYLAND_IME"),
            ("MERCURY_BACKDROP", "HERMES_RUST_BACKDROP"),
            ("MERCURY_WEBVIEW_TRACE", "HERMES_RUST_WEBVIEW_TRACE"),
        ] {
            assert_eq!(legacy(key), Some(alias), "{key}");
            for new in [None, Some(""), Some("new")] {
                let value = lookup(key, |name| if name == key { new.map(Into::into) } else {
                    assert_eq!(name, alias);
                    Some("old".into())
                });
                assert_eq!(value, Some(new.unwrap_or("old").into()), "{key}");
            }
        }
        assert_eq!(legacy("MERCURY_HOME"), None);
    }

    #[test]
    fn provider_validation_checks_the_selected_value() {
        const CHILD: &str = "MERCURY_TEST_PROVIDER_VALIDATION";
        if let Ok(expected) = std::env::var(CHILD) {
            let result = validate_provider();
            if expected == "valid" {
                result.unwrap();
            } else {
                let error = result.unwrap_err().to_string();
                assert!(error.contains(&expected), "{error}");
            }
            return;
        }
        for (key, value, expected) in [
            ("MERCURY_PROVIDER_KIND", "commandcode", "valid"),
            ("MERCURY_PROVIDER_KIND", "unknown", "Invalid MERCURY_PROVIDER_KIND"),
            ("MERCURY_COMMANDCODE_ZDR", " true ", "valid"),
            ("MERCURY_COMMANDCODE_ZDR", "sometimes", "Invalid MERCURY_COMMANDCODE_ZDR"),
            ("MERCURY_BASE_URL", "https://example.test/v1", "valid"),
            ("MERCURY_BASE_URL", "  ", "MERCURY_BASE_URL must not be empty"),
            ("MERCURY_BASE_URL", "file:///invalid", "Invalid MERCURY_BASE_URL"),
            ("MERCURY_BASE_URL", "not a URL", "Invalid MERCURY_BASE_URL"),
        ] {
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "environment::tests::provider_validation_checks_the_selected_value"])
                .env(CHILD, expected)
                .env("MERCURY_API_KEY", "")
                .env("MERCURY_MODEL", "")
                .env("MERCURY_PROVIDER_KIND", "auto")
                .env("MERCURY_COMMANDCODE_ZDR", "off")
                .env("MERCURY_BASE_URL", "http://127.0.0.1:1")
                .env(legacy(key).unwrap(), "invalid-legacy")
                .env(key, value)
                .output().unwrap();
            assert!(child.status.success(), "{key}={value}: {}{}", String::from_utf8_lossy(&child.stdout),
                String::from_utf8_lossy(&child.stderr));
        }
    }
}
