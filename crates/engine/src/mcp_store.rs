//! Per-profile named HTTP MCP servers, persisted as `mcp-servers.json` in the
//! profile root. Only HTTP servers live here: a stdio server would mean
//! executing a client-supplied command, which needs a trust design this store
//! deliberately does not have (the gateway refuses stdio explicitly).
//!
//! Each entry carries a canonical URL, plain headers, and an optional API
//! token sealed exactly like the single connector endpoint (see
//! [`crate::connector::save`]): `crate::secret::seal` unless already sealed.
//! Values of secret-named headers (authorization, cookie, token, secret,
//! key, password — the same patterns the prompt snapshot scrubs) are sealed
//! the same way and unsealed at connect time; a `${VAR}` template is never
//! sealed because the value it resolves to never touches disk. The file,
//! when present, is authoritative: the legacy single endpoint in
//! `mcp-endpoint.json` and the `MERCURY_MCP_URL` environment fallback are
//! migrated into this shape by the connector on read, and persisted here on
//! the first mutation, so reads never write. An emptied store deletes the
//! file under the lock, so the legacy/environment fallback resumes instead
//! of an empty file shadowing it forever.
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

fn is_false(value: &bool) -> bool {
    !*value
}

/// Header names whose values are credentials. Mirrors the scrub list in
/// `mcp::model_specs`: a name containing any of these patterns is treated
/// as secret-carrying, sealed at rest, and unsealed only at connect time.
pub(crate) fn is_secret_header(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    [
        "authorization",
        "cookie",
        "token",
        "secret",
        "key",
        "password",
    ]
    .iter()
    .any(|pattern| name.contains(pattern))
}

/// One configured HTTP MCP server. `token` is stored sealed (or plain where
/// the secret store is unavailable, exactly as the connector keeps it); it is
/// never exposed by summaries, which report only whether one exists. Secret
/// header values are sealed the same way. When `env_token` is set the token
/// came from `MERCURY_MCP_TOKEN` at migration time: no disk copy is ever
/// persisted for it, and the connector re-reads the variable at connect
/// time so rotation keeps working.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Server {
    pub name: String,
    /// Canonical URL as produced by `connector::validated`.
    pub url: String,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub env_token: bool,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
}

impl std::fmt::Debug for Server {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let headers: BTreeMap<&String, String> = self
            .headers
            .iter()
            .map(|(name, value)| {
                (
                    name,
                    if is_secret_header(name) {
                        "<redacted>".to_owned()
                    } else {
                        value.clone()
                    },
                )
            })
            .collect();
        formatter
            .debug_struct("Server")
            .field("name", &self.name)
            .field("url", &self.url)
            .field("headers", &headers)
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .field("env_token", &self.env_token)
            .field("enabled", &self.enabled)
            .finish()
    }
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

    /// Seal secret-named header values in place, exactly like the token.
    /// A `${VAR}` template stays a template (its resolved value never
    /// touches disk) and an already-sealed value is left byte-identical so
    /// unrelated mutations do not churn stored credentials.
    pub fn seal_headers(&mut self, root: &Path) -> Result<()> {
        for (name, value) in &mut self.headers {
            if is_secret_header(name)
                && !value.is_empty()
                && !value.contains("${")
                && !crate::secret::is_sealed(value)
            {
                let sealed = crate::secret::seal(root, value)?;
                *value = sealed;
            }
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
            && !value.chars().any(char::is_control)
            && !crate::secret::is_sealed(value),
        "value is not a valid credential"
    );
    Ok(value.to_owned())
}

/// Lowercase every header name in place. HTTP header names are
/// case-insensitive, so two entries differing only by case are one header;
/// normalizing on the way in makes such a duplicate impossible to persist
/// (it is refused instead of silently keeping whichever came last).
pub fn normalize_header_names(headers: &mut BTreeMap<String, String>) -> Result<()> {
    let drained = std::mem::take(headers);
    for (name, value) in drained {
        let lowered = name.to_ascii_lowercase();
        ensure!(
            !headers.contains_key(&lowered),
            "duplicate MCP server header '{lowered}' (case-insensitive)"
        );
        headers.insert(lowered, value);
    }
    Ok(())
}

pub fn validate_headers(headers: &BTreeMap<String, String>) -> Result<()> {
    ensure!(headers.len() <= MAX_HEADERS, "Too many MCP server headers");
    for (name, value) in headers {
        // A sealed value is longer than the plaintext it protects; the
        // wider bound applies to the sealed form only.
        let length_ok = value.len() < 8192
            || (crate::secret::is_sealed(value) && value.len() < 16_384);
        ensure!(
            !name.is_empty() && name.len() <= 128 && length_ok,
            "Invalid MCP server header"
        );
        reqwest::header::HeaderName::from_bytes(name.as_bytes())
            .with_context(|| format!("Invalid MCP server header name: {name}"))?;
        reqwest::header::HeaderValue::from_str(value)
            .with_context(|| format!("Invalid value for MCP server header {name}"))?;
    }
    Ok(())
}

/// Validate headers a caller is supplying now (as opposed to ones read back
/// from the store, which may legitimately be sealed). A secret-named
/// header whose value already carries the sealed prefix is refused: the
/// caller must enter the plain value, which the store seals itself.
pub fn validate_new_headers(headers: &BTreeMap<String, String>) -> Result<()> {
    validate_headers(headers)?;
    for (name, value) in headers {
        if is_secret_header(name) {
            ensure!(
                !crate::secret::is_sealed(value),
                "value for MCP server header {name} looks like a sealed credential; enter the plain value"
            );
        }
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
    // O_NOFOLLOW on Unix: the metadata check above already refuses a link,
    // and this closes the race between that check and the open.
    #[cfg(unix)]
    let store_file = {
        use std::os::unix::fs::OpenOptionsExt;
        fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)?
    };
    #[cfg(not(unix))]
    let store_file = fs::File::open(&path)?;
    let file: StoreFile =
        serde_json::from_reader(store_file).context("Invalid MCP servers file")?;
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
        let mut header_names = std::collections::BTreeSet::new();
        for name in server.headers.keys() {
            ensure!(
                header_names.insert(name.to_ascii_lowercase()),
                "MCP server '{}' in store has duplicate headers",
                server.name
            );
        }
        if let Some(token) = &server.token {
            let length_ok = token.len() < 8192
                || (crate::secret::is_sealed(token) && token.len() < 16_384);
            ensure!(
                length_ok && !token.chars().any(char::is_control),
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

/// Open the store lock file and hold it exclusively. A symlink planted at
/// the lock path is refused (and, on Unix, `O_NOFOLLOW` closes the race
/// between the check and the open) so a link can never redirect locking
/// onto an unrelated file. This lock is the first lock in the store's
/// ordering: callers that also touch the legacy endpoint file take its
/// lock only while holding this one.
pub(crate) fn lock_store(root: &Path) -> Result<fs::File> {
    let path = root.join(LOCK_FILE);
    match fs::symlink_metadata(&path) {
        Ok(metadata) => ensure!(
            metadata.is_file() && !metadata.file_type().is_symlink(),
            "MCP servers lock path must be a regular file"
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let mut options = fs::OpenOptions::new();
    options.create(true).truncate(false).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let lock = options.open(&path)?;
    fs2::FileExt::lock_exclusive(&lock)?;
    Ok(lock)
}

/// Sync the profile directory so a rename (or unlink) of the store file is
/// durable, mirroring the checkpoint store.
fn sync_parent_dir(root: &Path) -> Result<()> {
    #[cfg(unix)]
    fs::File::open(root)?.sync_all()?;
    Ok(())
}

/// Apply `change` under the store lock and persist the result atomically
/// with tokens and secret headers sealed. `base` produces the effective
/// view (migration included) and is called inside the lock only when no
/// store file exists yet, so a racing first migration — or a legacy write
/// made under this same lock — can never be overwritten by a stale
/// snapshot taken before the lock. Returns the persisted entries.
pub fn mutate(
    root: &Path,
    base: impl FnOnce() -> Result<Vec<Server>>,
    change: impl FnOnce(&mut Vec<Server>) -> Result<()>,
) -> Result<Vec<Server>> {
    let lock = lock_store(root)?;
    mutate_locked(root, &lock, base, change)
}

/// [`mutate`] for a caller already holding the store lock from
/// [`lock_store`]; the single-lock ordering lives in the caller.
pub(crate) fn mutate_locked(
    root: &Path,
    _lock: &fs::File,
    base: impl FnOnce() -> Result<Vec<Server>>,
    change: impl FnOnce(&mut Vec<Server>) -> Result<()>,
) -> Result<Vec<Server>> {
    // Re-read inside the lock so a concurrent writer's entries survive; the
    // lazily computed base is only the fallback for the not-yet-migrated
    // case, which by construction has no store file another writer could
    // own — except a racing first migration, whose entry the re-read wins.
    let mut servers = if exists(root) { read(root)? } else { base()? };
    change(&mut servers)?;
    ensure!(servers.len() <= MAX_SERVERS, "Too many MCP servers");
    for server in &mut servers {
        normalize_header_names(&mut server.headers)?;
        validate_headers(&server.headers)?;
        // An environment-sourced token is never copied to disk, even when
        // an unrelated mutation carries the materialized entry through.
        if server.env_token {
            server.token = None;
        }
        server.seal_token(root)?;
        server.seal_headers(root)?;
    }
    let path = store_path(root);
    if servers.is_empty() {
        // Delete under the lock instead of writing an empty store: the
        // legacy endpoint and environment fallback resume, exactly as if
        // the store had never been created. Removing a symlink here
        // removes the link itself, never its target.
        match fs::remove_file(&path) {
            Ok(()) => sync_parent_dir(root)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        return Ok(servers);
    }
    reject_link(&path)?;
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
    crate::history::persist_with_retry(temp, &path)?;
    sync_parent_dir(root)?;
    Ok(servers)
}

/// Clear a store file that cannot be read (corrupt JSON, invalid entries)
/// so the remove verb can repair a profile whose store would otherwise
/// refuse every later mutation. Returns `true` only when a file was
/// actually deleted; a healthy store is left untouched and an unreadable
/// (rather than merely invalid) file propagates its error instead of
/// being deleted blind. The caller must already have seen [`read`] fail.
pub fn remove_corrupt(root: &Path) -> Result<bool> {
    let _lock = lock_store(root)?;
    let path = store_path(root);
    if !exists(root) {
        return Ok(false);
    }
    match read(root) {
        Ok(_) => return Ok(false),
        Err(error) => {
            // Only a file we can open but not parse/validate counts as
            // corrupt; an I/O failure must not delete a healthy store.
            match fs::File::open(&path) {
                Ok(_) => {}
                Err(_) => return Err(error),
            }
        }
    }
    // Removing a symlink removes the link itself, never its target.
    match fs::remove_file(&path) {
        Ok(()) => {
            sync_parent_dir(root)?;
            Ok(true)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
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
            env_token: false,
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
        let written = mutate(root, move || Ok(vec![server]), |servers| {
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
        let again = mutate(root, || Ok(Vec::new()), |servers| {
            servers[0].enabled = false;
            Ok(())
        }).unwrap();
        assert_eq!(again[0].token, written[0].token);
        assert!(!again[0].enabled);
        assert_eq!(again[0].auth(), "bearer");

        let emptied = mutate(root, || Ok(Vec::new()), |servers| {
            servers.retain(|server| server.name != "files");
            Ok(())
        }).unwrap();
        assert!(emptied.is_empty());
        assert!(
            !exists(root),
            "an emptied store is deleted so legacy and env fallback resumes"
        );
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
            mutate(root, || Ok(vec![entry("files", "http://127.0.0.1:9/mcp")]), |servers| {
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
        mutate(root, || Ok(vec![entry("files", "http://127.0.0.1:9/mcp")]), |servers| {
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

    #[test]
    fn secret_headers_are_sealed_at_rest_and_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(".sealed-in-tests"), "").unwrap();
        let root = dir.path();
        let mut server = entry("files", "http://127.0.0.1:9/mcp");
        server.headers = [
            ("X-Api-Key".to_owned(), "api-key-secret".to_owned()),
            (
                "Authorization".to_owned(),
                "Basic basic-secret".to_owned(),
            ),
            ("Cookie".to_owned(), "session=cookie-secret".to_owned()),
            ("X-Auth-Token".to_owned(), "${MY_TOKEN}".to_owned()),
            ("X-Trace".to_owned(), "on".to_owned()),
        ]
        .into_iter()
        .collect();
        mutate(root, move || Ok(vec![server]), |servers| {
            for entry in servers {
                entry.url = crate::connector::validated(&entry.url)?.to_string();
            }
            Ok(())
        })
        .unwrap();
        let text = fs::read_to_string(store_path(root)).unwrap();
        for secret in ["api-key-secret", "basic-secret", "cookie-secret"] {
            assert!(!text.contains(secret), "{secret} leaked into {text}");
        }
        // Header names are normalized to lowercase; the template and the
        // plain header stay literal.
        assert!(text.contains("\"x-api-key\""), "{text}");
        assert!(text.contains("\"authorization\""), "{text}");
        assert!(text.contains("${MY_TOKEN}"), "{text}");
        assert!(text.contains("\"on\""), "{text}");
        let stored = read(root).unwrap();
        let headers = &stored[0].headers;
        assert_eq!(
            crate::secret::unseal(&headers["x-api-key"]).unwrap(),
            "api-key-secret"
        );
        assert!(crate::secret::is_sealed(&headers["x-api-key"]));
        assert_eq!(
            crate::secret::unseal(&headers["authorization"]).unwrap(),
            "Basic basic-secret"
        );
        assert_eq!(
            crate::secret::unseal(&headers["cookie"]).unwrap(),
            "session=cookie-secret"
        );
        assert_eq!(headers["x-auth-token"], "${MY_TOKEN}");
        assert_eq!(headers["x-trace"], "on");
    }

    #[test]
    fn case_duplicate_headers_cannot_persist() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(".sealed-in-tests"), "").unwrap();
        let root = dir.path();
        let mut server = entry("files", "http://127.0.0.1:9/mcp");
        server.headers = [
            ("X-Key".to_owned(), "one".to_owned()),
            ("x-key".to_owned(), "two".to_owned()),
        ]
        .into_iter()
        .collect();
        assert!(
            mutate(root, move || Ok(vec![server]), |servers| {
                for entry in servers {
                    entry.url = crate::connector::validated(&entry.url)?.to_string();
                }
                Ok(())
            })
            .is_err()
        );
        assert!(!exists(root), "a refused mutation must not write a store");
    }

    #[test]
    fn sealed_looking_user_credentials_are_rejected_at_validation() {
        assert!(normalize_credential("mercury-sealed:1:AAAA").is_err());
        assert!(normalize_credential("hermes-sealed:1:AAAA").is_err());
        assert!(normalize_credential("Bearer mercury-sealed:1:AAAA").is_err());
        let secret = BTreeMap::from([(
            "x-api-key".to_owned(),
            "mercury-sealed:1:AAAA".to_owned(),
        )]);
        assert!(validate_new_headers(&secret).is_err());
        let plain = BTreeMap::from([("x-trace".to_owned(), "mercury-sealed:1:AAAA".to_owned())]);
        assert!(validate_new_headers(&plain).is_ok());
        // Stored (already sealed) values still validate for the read path.
        assert!(validate_headers(&secret).is_ok());
    }

    #[test]
    fn debug_output_redacts_credentials() {
        let mut server = entry("files", "http://127.0.0.1:9/mcp");
        server.token = Some("token-secret".into());
        server
            .headers
            .insert("x-api-key".into(), "header-secret".into());
        server.headers.insert("x-trace".into(), "on".into());
        let rendered = format!("{server:?}");
        assert!(!rendered.contains("token-secret"), "{rendered}");
        assert!(!rendered.contains("header-secret"), "{rendered}");
        assert!(rendered.contains("<redacted>"), "{rendered}");
        assert!(rendered.contains("on"), "{rendered}");
    }

    #[test]
    fn corrupt_store_can_be_cleared_but_mutations_still_refuse_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(store_path(root), "not json").unwrap();
        assert!(read(root).is_err());
        // Add-style mutations refuse a corrupt store and leave it in place.
        assert!(
            mutate(root, || Ok(vec![entry("files", "http://127.0.0.1:9/mcp")]), |servers| {
                for entry in servers {
                    entry.url = crate::connector::validated(&entry.url)?.to_string();
                }
                Ok(())
            })
            .is_err()
        );
        assert!(exists(root));
        // The repair path clears it exactly once.
        assert!(remove_corrupt(root).unwrap());
        assert!(!exists(root));
        assert!(!remove_corrupt(root).unwrap());
        // A healthy store is never cleared by the repair path.
        mutate(root, || Ok(vec![entry("files", "http://127.0.0.1:9/mcp")]), |servers| {
            for entry in servers {
                entry.url = crate::connector::validated(&entry.url)?.to_string();
            }
            Ok(())
        })
        .unwrap();
        assert!(!remove_corrupt(root).unwrap());
        assert!(exists(root));
    }

    #[cfg(unix)]
    #[test]
    fn symlink_lock_file_is_refused_and_never_modified() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let target = root.join("elsewhere.lock");
        fs::write(&target, "untouched").unwrap();
        std::os::unix::fs::symlink(&target, root.join(LOCK_FILE)).unwrap();
        assert!(
            mutate(root, || Ok(vec![entry("files", "http://127.0.0.1:9/mcp")]), |servers| {
                for entry in servers {
                    entry.url = crate::connector::validated(&entry.url)?.to_string();
                }
                Ok(())
            })
            .is_err()
        );
        assert_eq!(fs::read_to_string(&target).unwrap(), "untouched");
    }
}
