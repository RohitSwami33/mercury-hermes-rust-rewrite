//! Per-profile named HTTP MCP servers, persisted as `mcp-servers.json` in the
//! profile root. Only HTTP servers live here: a stdio server would mean
//! executing a client-supplied command, which needs a trust design this store
//! deliberately does not have (the gateway refuses stdio explicitly).
//!
//! Each entry carries a canonical URL, plain headers, and an optional API
//! token sealed exactly like the single connector endpoint (see
//! [`crate::connector::save`]): `crate::secret::seal` unless already sealed.
//! The file, when present, is authoritative: the legacy single endpoint in
//! `mcp-endpoint.json` and the `MERCURY_MCP_URL` environment fallback are
//! migrated into this shape by the connector on read, and persisted here on
//! the first mutation, so reads never write.
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    path::Path,
};

pub const STORE_FILE: &str = "mcp-servers.json";
pub const LOCK_FILE: &str = "mcp-servers.lock";
/// The legacy single endpoint keeps the name `mcp` in every view.
pub const DEFAULT_NAME: &str = "mcp";
const MAX_STORE_BYTES: u64 = 512 * 1024;
const MAX_SERVERS: usize = 64;
const MAX_HEADERS: usize = 64;

fn default_enabled() -> bool {
    true
}

/// One configured HTTP MCP server. `token` is stored sealed (or plain where
/// the secret store is unavailable, exactly as the connector keeps it); it is
/// never exposed by summaries, which report only whether one exists.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Server {
    pub name: String,
    /// Canonical URL as produced by `connector::validated`.
    pub url: String,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
}

impl Server {
    pub fn has_token(&self) -> bool {
        self.token.as_deref().is_some_and(|token| !token.is_empty())
    }

    /// `"bearer"` when a credential will be presented, else `"none"`. Header
    /// values never take part in any summary.
    pub fn auth(&self) -> &'static str {
        let header_auth = self
            .headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("authorization"));
        if self.has_token() || header_auth {
            "bearer"
        } else {
            "none"
        }
    }

    pub fn seal_token(&mut self, root: &Path) -> Result<()> {
        if let Some(token) = &self.token
            && !token.is_empty()
            && !crate::secret::is_sealed(token)
        {
            let sealed = crate::secret::seal(root, token)?;
            self.token = Some(sealed);
        }
        Ok(())
    }
}

/// A server name becomes part of exposed tool names (`{name}__{tool}`), so it
/// is restricted to a short tool-safe token.
pub fn validate_name(name: &str) -> Result<String> {
    let name = name.trim();
    ensure!(
        !name.is_empty()
            && name.len() <= 48
            && name
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphanumeric())
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')),
        "MCP server name must be 1 to 48 letters, digits, '-' or '_' and start with a letter or digit"
    );
    Ok(name.to_owned())
}

/// The environment-variable name upstream derives for a server's API key
/// (`MCP_<NAME>_API_KEY`); Mercury seals the value instead of writing `.env`.
pub fn env_var_for(name: &str) -> String {
    let slug: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect();
    format!("MCP_{slug}_API_KEY")
}

pub fn validate_env_var(name: &str) -> Result<String> {
    let name = name.trim();
    ensure!(
        !name.is_empty()
            && name.len() <= 128
            && name
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_'),
        "env_var must be a valid environment variable name"
    );
    Ok(name.to_owned())
}

/// Strip one optional `Bearer ` scheme prefix, as upstream does for HTTP
/// servers, and reject empty or control-bearing credentials.
pub fn normalize_credential(value: &str) -> Result<String> {
    let trimmed = value.trim();
    let value = trimmed
        .strip_prefix("Bearer ")
        .or_else(|| trimmed.strip_prefix("bearer "))
        .map_or(trimmed, str::trim);
    ensure!(
        !value.is_empty()
            && !value.eq_ignore_ascii_case("bearer")
            && value.len() < 8192
            && !value.chars().any(char::is_control),
        "value is not a valid credential"
    );
    Ok(value.to_owned())
}

pub fn validate_headers(headers: &BTreeMap<String, String>) -> Result<()> {
    ensure!(headers.len() <= MAX_HEADERS, "Too many MCP server headers");
    for (name, value) in headers {
        ensure!(
            !name.is_empty() && name.len() <= 128 && value.len() < 8192,
            "Invalid MCP server header"
        );
        reqwest::header::HeaderName::from_bytes(name.as_bytes())
            .with_context(|| format!("Invalid MCP server header name: {name}"))?;
        reqwest::header::HeaderValue::from_str(value)
            .with_context(|| format!("Invalid value for MCP server header {name}"))?;
    }
    Ok(())
}

fn store_path(root: &Path) -> std::path::PathBuf {
    root.join(STORE_FILE)
}

/// Refuse to replace a symlink (or other non-regular file) at the store path,
/// as the endpoint store does: a planted link must never redirect a write.
fn reject_link(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => ensure!(
            metadata.is_file() && !metadata.file_type().is_symlink(),
            "MCP servers storage path must be a regular file"
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

/// Whether a named-server store file exists. Its presence is what makes it
/// authoritative over the legacy endpoint file and the environment.
pub fn exists(root: &Path) -> bool {
    store_path(root).exists()
}

/// The raw store contents, or an empty list when no store file exists yet.
/// Callers wanting the effective view (with migration) use the connector.
pub fn read(root: &Path) -> Result<Vec<Server>> {
    let path = store_path(root);
    let metadata = match fs::symlink_metadata(&path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
        Ok(metadata) => metadata,
    };
    ensure!(
        metadata.is_file() && metadata.len() <= MAX_STORE_BYTES,
        "Invalid MCP servers file"
    );
    #[derive(Deserialize)]
    struct StoreFile {
        #[serde(default)]
        servers: Vec<Server>,
    }
    let file: StoreFile = serde_json::from_reader(fs::File::open(&path)?)
        .context("Invalid MCP servers file")?;
    ensure!(file.servers.len() <= MAX_SERVERS, "Too many MCP servers");
    let mut seen = std::collections::BTreeSet::new();
    for server in &file.servers {
        let name = validate_name(&server.name)?;
        ensure!(name == server.name, "Invalid MCP server name in store");
        ensure!(
            !server.url.trim().is_empty(),
            "MCP server '{}' in store has no URL",
            server.name
        );
        // Re-canonicalize so a hand-edited file cannot smuggle a URL shape
        // the connector would refuse at connect time.
        let canonical = crate::connector::validated(&server.url)?.to_string();
        ensure!(
            canonical == server.url,
            "MCP server '{}' in store has a non-canonical URL",
            server.name
        );
        validate_headers(&server.headers)?;
        if let Some(token) = &server.token {
            ensure!(
                token.len() < 8192 && !token.chars().any(char::is_control),
                "MCP server '{}' in store has an invalid credential",
                server.name
            );
        }
        ensure!(
            seen.insert(server.name.clone()),
            "Duplicate MCP server '{}' in store",
            server.name
        );
    }
    Ok(file.servers)
}

/// Apply `change` to `base` (the effective view, migration included) under
/// the store lock and persist the result atomically with tokens sealed.
/// Returns the persisted entries.
pub fn mutate(
    root: &Path,
    base: Vec<Server>,
    change: impl FnOnce(&mut Vec<Server>) -> Result<()>,
) -> Result<Vec<Server>> {
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(root.join(LOCK_FILE))?;
    fs2::FileExt::lock_exclusive(&lock)?;
    // Re-read inside the lock so a concurrent writer's entries survive; the
    // caller's base is only the fallback for the not-yet-migrated case,
    // which by construction has no store file another writer could own —
    // except a racing first migration, whose entry the re-read then wins.
    let mut servers = if exists(root) { read(root)? } else { base };
    change(&mut servers)?;
    ensure!(servers.len() <= MAX_SERVERS, "Too many MCP servers");
    for server in &mut servers {
        server.seal_token(root)?;
    }
    reject_link(&store_path(root))?;
    #[derive(Serialize)]
    struct StoreFile<'a> {
        servers: &'a [Server],
    }
    let mut temp = tempfile::NamedTempFile::new_in(root)?;
    serde_json::to_writer_pretty(&mut temp, &StoreFile { servers: &servers })?;
    temp.flush()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o600))?;
    }
    temp.as_file().sync_all()?;
    temp.persist(store_path(root))?;
    Ok(servers)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, url: &str) -> Server {
        Server {
            name: name.into(),
            url: url.into(),
            headers: BTreeMap::new(),
            token: None,
            enabled: true,
        }
    }

    #[test]
    fn names_and_env_vars_follow_upstream_shapes() {
        assert_eq!(validate_name("  filesystem ").unwrap(), "filesystem");
        assert!(validate_name("").is_err());
        assert!(validate_name("-bad").is_err());
        assert!(validate_name("has space").is_err());
        assert!(validate_name(&"x".repeat(49)).is_err());
        assert_eq!(env_var_for("mcp"), "MCP_MCP_API_KEY");
        assert_eq!(env_var_for("my-server"), "MCP_MY_SERVER_API_KEY");
        assert_eq!(validate_env_var("MY_KEY1").unwrap(), "MY_KEY1");
        assert!(validate_env_var("1BAD").is_err());
        assert_eq!(normalize_credential("  Bearer abc ").unwrap(), "abc");
        assert_eq!(normalize_credential("abc").unwrap(), "abc");
        assert!(normalize_credential("Bearer").is_err());
        assert!(normalize_credential("  ").is_err());
        assert!(normalize_credential("a\nb").is_err());
    }

    #[test]
    fn store_round_trips_and_seals_tokens() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(".sealed-in-tests"), "").unwrap();
        let root = dir.path();
        assert!(!exists(root));
        assert!(read(root).unwrap().is_empty());

        let mut server = entry("files", "http://127.0.0.1:9/mcp");
        server.token = Some("fixture-secret".into());
        server
            .headers
            .insert("X-Trace".into(), "on".into());
        let written = mutate(root, vec![server], |servers| {
            for entry in servers {
                entry.url = crate::connector::validated(&entry.url)?.to_string();
            }
            Ok(())
        })
        .unwrap();
        assert!(exists(root));
        let text = fs::read_to_string(store_path(root)).unwrap();
        assert!(!text.contains("fixture-secret"), "{text}");
        assert!(written[0].has_token());
        assert_eq!(written[0].auth(), "bearer");
        assert_eq!(
            crate::secret::unseal(written[0].token.as_deref().unwrap()).unwrap(),
            "fixture-secret"
        );
        assert_eq!(read(root).unwrap(), written);

        // A later mutation keeps the sealed token byte-identical.
        let again = mutate(root, vec![], |servers| {
            servers[0].enabled = false;
            Ok(())
        }).unwrap();
        assert_eq!(again[0].token, written[0].token);
        assert!(!again[0].enabled);
        assert_eq!(again[0].auth(), "bearer");

        let emptied = mutate(root, vec![], |servers| {
            servers.retain(|server| server.name != "files");
            Ok(())
        }).unwrap();
        assert!(emptied.is_empty());
        assert!(exists(root), "an emptied store still shadows legacy and env");
    }

    #[cfg(unix)]
    #[test]
    fn symlink_store_is_refused_and_never_modified() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let target = root.join("elsewhere.json");
        fs::write(&target, r#"{"servers":[]}"#).unwrap();
        std::os::unix::fs::symlink(&target, store_path(root)).unwrap();
        assert!(read(root).is_err());
        assert!(
            mutate(root, vec![entry("files", "http://127.0.0.1:9/mcp")], |servers| {
                for entry in servers {
                    entry.url = crate::connector::validated(&entry.url)?.to_string();
                }
                Ok(())
            })
            .is_err()
        );
        assert_eq!(fs::read_to_string(&target).unwrap(), r#"{"servers":[]}"#);
    }

    #[cfg(unix)]
    #[test]
    fn store_file_is_written_0600() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        mutate(root, vec![entry("files", "http://127.0.0.1:9/mcp")], |servers| {
            for entry in servers {
                entry.url = crate::connector::validated(&entry.url)?.to_string();
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(
            fs::metadata(store_path(root)).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn corrupt_or_noncanonical_store_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            store_path(dir.path()),
            r#"{"servers":[{"name":"files","url":"http://127.0.0.1:9/mcp?x=1"}]}"#,
        )
        .unwrap();
        assert!(read(dir.path()).is_err());
        fs::write(
            store_path(dir.path()),
            r#"{"servers":[{"name":"files","url":"http://127.0.0.1:9/mcp"},{"name":"files","url":"http://127.0.0.1:9/mcp"}]}"#,
        )
        .unwrap();
        assert!(read(dir.path()).is_err());
        fs::write(store_path(dir.path()), "not json").unwrap();
        assert!(read(dir.path()).is_err());
    }
}
