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
//! the same way and unsealed at connect time; a whole-value `${VAR}`
//! template is never sealed because the value it resolves to never touches
//! disk, while a mixed literal-plus-template value is sealed like any other
//! secret (unsealing precedes expansion at connect). The file, when
//! present, is authoritative: the legacy single endpoint in
//! `mcp-endpoint.json` and the `MERCURY_MCP_URL` environment fallback are
//! migrated into this shape by the connector on read, and persisted here on
//! the first mutation, so reads never write. Emptying the store writes an
//! empty store file under the lock: its presence shadows the legacy and
//! environment fallback, so removing the last server never resurrects an
//! endpoint the user already replaced. The empty file records the name(s)
//! whose removal emptied it (`cleared_by`); a remove against the
//! already-empty store clears the file only when it names one of those
//! servers (a legitimate retry of that removal), and the fallback then
//! resumes. Any other name is refused and leaves the empty file intact.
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

/// Whether the whole value is one `${VAR}` template (and nothing else).
/// Only that shape skips sealing: a mixed literal-plus-template secret is
/// sealed at rest and unsealed before expansion at connect time.
fn is_whole_template(value: &str) -> bool {
    let Some(inner) = value
        .strip_prefix("${")
        .and_then(|rest| rest.strip_suffix('}'))
    else {
        return false;
    };
    !inner.is_empty()
        && inner
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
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
    /// Fresh on creation, including when a removed server is added back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry_id: Option<String>,
    /// Named filters are installed with the entry. Legacy rows use the URL settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<crate::settings::McpToolFilter>,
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
    /// A whole-value `${VAR}` template stays a template (its resolved
    /// value never touches disk); a mixed literal-plus-template value is
    /// sealed like any other secret and unsealed before expansion at
    /// connect time. An already-sealed value is left byte-identical so
    /// unrelated mutations do not churn stored credentials.
    pub fn seal_headers(&mut self, root: &Path) -> Result<()> {
        for (name, value) in &mut self.headers {
            if is_secret_header(name)
                && !value.is_empty()
                && !is_whole_template(value)
                && !crate::secret::is_sealed(value)
            {
                let sealed = crate::secret::seal(root, value)?;
                *value = sealed;
            }
        }
        Ok(())
    }
}

/// The stored credential shape of one server entry, captured before a
/// flow that may replace the credential begins. A conditional write
/// compares the live entry against this snapshot inside the store lock,
/// so a credential installed (or an entry disabled, re-pointed, or
/// re-headed) after the snapshot is never clobbered by a stale writer
/// that only checked the URL. Values are the at-rest stored forms
/// (sealed token / sealed or template Authorization header), exactly as
/// a raw store read presents them.
#[derive(Clone, PartialEq, Eq)]
pub struct CredentialSnapshot {
    pub entry_binding: String,
    pub url: String,
    pub token: Option<String>,
    pub env_token: bool,
    pub enabled: bool,
    pub authorization_header: Option<String>,
}

impl std::fmt::Debug for CredentialSnapshot {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("CredentialSnapshot")
            .field("url", &self.url)
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .field("env_token", &self.env_token)
            .field("enabled", &self.enabled)
            .field(
                "authorization_header",
                &self.authorization_header.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

impl CredentialSnapshot {
    pub fn of(server: &Server) -> Self {
        let mut binding = vec![server.name.as_str(), server.entry_id.as_deref().unwrap_or_default()];
        for (name, value) in &server.headers {
            binding.extend([name.as_str(), value.as_str()]);
        }
        Self {
            entry_binding: crate::prompt_snapshot::identity(&binding),
            url: server.url.clone(),
            token: server.token.clone(),
            env_token: server.env_token,
            enabled: server.enabled,
            authorization_header: server
                .headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("authorization"))
                .map(|(_, value)| value.clone()),
        }
    }

    /// Whether `server` still carries exactly the snapshotted stored
    /// credential shape (URL, sealed token, env-sourced flag, enabled
    /// flag, and Authorization header presence and stored value).
    pub fn matches(&self, server: &Server) -> bool {
        *self == Self::of(server)
    }
}

/// A server name becomes part of exposed tool names (`{name}__{tool}`), so it
/// is restricted to a short tool-safe token.
pub fn validate_name(name: &str) -> Result<String> {
    let name = name.trim();
    ensure!(!name.contains("__") && !name.ends_with('_'), "MCP server name conflicts with the '__' tool separator");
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

/// Strip any `Bearer ` scheme prefix (matched case-insensitively, and
/// repeated so a double-prefixed credential can never be stored and then
/// presented as `Bearer Bearer ...`), as upstream does for HTTP servers,
/// and reject empty or control-bearing credentials.
pub fn normalize_credential(value: &str) -> Result<String> {
    let mut value = value.trim();
    loop {
        match value.get(..7) {
            Some(prefix) if prefix.eq_ignore_ascii_case("bearer ") => {
                value = value[7..].trim();
            }
            _ => break,
        }
    }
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

pub(crate) fn optional_file_result<T>(result: std::io::Result<T>) -> Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) => match error.kind() {
            std::io::ErrorKind::NotFound => Ok(None),
            _ => Err(error.into()),
        },
    }
}

/// Refuse to replace a symlink (or other non-regular file) at the store path,
/// as the endpoint store does: a planted link must never redirect a write.
fn reject_link(path: &Path) -> Result<()> {
    if let Some(metadata) = optional_file_result(fs::symlink_metadata(path))? {
        ensure!(
            metadata.is_file() && !metadata.file_type().is_symlink(),
            "MCP servers storage path must be a regular file"
        );
    }
    Ok(())
}

pub fn exists(root: &Path) -> bool {
    store_path(root).exists()
}

// Windows can report NotFound when a parent component is a regular file.
// A missing profile is fine, but its nearest existing ancestor must be a directory.
fn check_missing_store_root(root: &Path) -> Result<()> {
    for parent in root.ancestors() {
        match fs::metadata(parent) {
            Ok(metadata) => {
                ensure!(metadata.is_dir(), "MCP profile path crosses a non-directory");
                break;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

/// The raw store contents, or an empty list when no store file exists yet.
/// Callers wanting the effective view (with migration) use the connector.
fn open_store_file(root: &Path) -> Result<Option<fs::File>> {
    let path = store_path(root);
    let Some(metadata) = optional_file_result(fs::symlink_metadata(&path))? else {
        check_missing_store_root(root)?;
        return Ok(None);
    };
    ensure!(
        metadata.is_file() && metadata.len() <= MAX_STORE_BYTES,
        "Invalid MCP servers file"
    );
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
    Ok(Some(store_file))
}

/// The names recorded in an empty store file's tombstone: the servers
/// whose removal emptied the store. Unknown fields are tolerated by
/// [`read`], and a file without the field (or no file) records none.
pub(crate) fn tombstone_names(root: &Path) -> Result<Vec<String>> {
    #[derive(Deserialize)]
    struct TombstoneFile {
        #[serde(default)]
        cleared_by: Vec<String>,
    }
    let Some(store_file) = open_store_file(root)? else {
        return Ok(Vec::new());
    };
    let file: TombstoneFile =
        serde_json::from_reader(store_file).context("Invalid MCP servers file")?;
    Ok(file.cleared_by)
}

pub fn read(root: &Path) -> Result<Vec<Server>> {
    #[derive(Deserialize)]
    struct StoreFile {
        #[serde(default)]
        servers: Vec<Server>,
    }
    let Some(store_file) = open_store_file(root)? else {
        return Ok(Vec::new());
    };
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
        if let Some(tools) = &server.tools {
            tools.validate()?;
        }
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
    if let Some(metadata) = optional_file_result(fs::symlink_metadata(&path))? {
        ensure!(
            metadata.is_file() && !metadata.file_type().is_symlink(),
            "MCP servers lock path must be a regular file"
        );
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

/// Best-effort sync of the profile directory so a rename (or unlink) of
/// the store file is durable, mirroring the checkpoint store. This runs
/// only after the mutation itself has committed (the rename or unlink
/// already happened), so a sync failure is logged and swallowed: it must
/// never fail an already-committed mutation.
#[cfg_attr(test, mutants::skip)]
pub(crate) fn sync_parent_dir(root: &Path) {
    #[cfg(not(unix))]
    let _ = root;
    #[cfg(unix)]
    if let Err(error) = fs::File::open(root).and_then(|dir| dir.sync_all()) {
        eprintln!(
            "MCP servers: could not sync profile directory {} after committing a store change: {error}",
            root.display()
        );
    }
}

/// Normalize an a844-pinned environment token on the default entry: an
/// early migration copied the then-current `MERCURY_MCP_TOKEN` value into
/// the store as an ordinary sealed token. When the stored token unseals
/// to exactly the current environment value, flip the entry to
/// env-sourced (`env_token`, no stored token) so rotation is seen again.
/// This is a cheap equality heuristic: it cannot recognize the pinned
/// value after the environment token has rotated away from it (the old
/// pinned token then wins), and an explicit key that happens to equal the
/// environment value is flipped too. The next mutation persists the
/// normalized shape, after which rotation is tracked permanently.
pub(crate) fn normalize_pinned_env_token(servers: &mut [Server]) {
    let Ok(Some(env_token)) = crate::environment::var("MERCURY_MCP_TOKEN") else {
        return;
    };
    reconcile_env_token(servers, &env_token);
}

fn reconcile_env_token(servers: &mut [Server], env_token: &str) {
    if env_token.is_empty() {
        return;
    }
    let Some(default) = servers
        .iter_mut()
        .find(|server| server.name == DEFAULT_NAME)
    else {
        return;
    };
    if default.env_token {
        return;
    }
    let Some(token) = default.token.as_deref() else {
        return;
    };
    if token.is_empty() {
        return;
    }
    if let Ok(unsealed) = crate::secret::unseal(token)
        && unsealed == env_token
    {
        default.token = None;
        default.env_token = true;
    }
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
    mutate_locked_conditional(root, _lock, base, |servers| {
        change(servers).map(|()| true)
    })
}

/// Like [`mutate_locked`], but the change closure reports whether the
/// result must be persisted: returning `false` aborts the write under the
/// same lock (nothing is written, not even a migrated view), which is
/// what a conditional removal that turns out not to apply needs.
pub(crate) fn mutate_locked_conditional(
    root: &Path,
    _lock: &fs::File,
    base: impl FnOnce() -> Result<Vec<Server>>,
    change: impl FnOnce(&mut Vec<Server>) -> Result<bool>,
) -> Result<Vec<Server>> {
    // Re-read inside the lock so a concurrent writer's entries survive; the
    // lazily computed base is only the fallback for the not-yet-migrated
    // case, which by construction has no store file another writer could
    // own — except a racing first migration, whose entry the re-read wins.
    let mut servers = if exists(root) { read(root)? } else { base()? };
    let before_names: Vec<String> = servers
        .iter()
        .map(|server| server.name.clone())
        .collect();
    let persist = change(&mut servers)?;
    if !persist {
        return Ok(servers);
    }
    ensure!(servers.len() <= MAX_SERVERS, "Too many MCP servers");
    // Any mutation is also a load: flip an a844-pinned environment token
    // on the default entry to env-sourced so it is not re-pinned below.
    normalize_pinned_env_token(&mut servers);
    for server in &mut servers {
        normalize_header_names(&mut server.headers)?;
        validate_headers(&server.headers)?;
        if let Some(tools) = &server.tools {
            tools.validate()?;
        }
        // An environment-sourced token is never copied to disk, even when
        // an unrelated mutation carries the materialized entry through.
        if server.env_token {
            server.token = None;
        }
        server.seal_token(root)?;
        server.seal_headers(root)?;
    }
    let path = store_path(root);
    // An emptied store is written as an empty file under the lock, never
    // deleted: its presence shadows the legacy endpoint and the
    // environment fallback, so emptying the store cannot resurrect a
    // server the user already replaced. The empty file records the
    // name(s) this mutation removed (`cleared_by`); the repair path for
    // it is [`clear_empty_store`], reached only through a remove whose
    // name matches that tombstone. A mutation that leaves an already-
    // empty store empty preserves the tombstone recorded earlier.
    let cleared_by: Vec<String> = if servers.is_empty() {
        if before_names.is_empty() {
            tombstone_names(root)?
        } else {
            before_names
        }
    } else {
        Vec::new()
    };
    reject_link(&path)?;
    #[derive(Serialize)]
    struct StoreFile<'a> {
        servers: &'a [Server],
        #[serde(skip_serializing_if = "Vec::is_empty")]
        cleared_by: &'a Vec<String>,
    }
    let mut temp = tempfile::NamedTempFile::new_in(root)?;
    serde_json::to_writer_pretty(
        &mut temp,
        &StoreFile {
            servers: &servers,
            cleared_by: &cleared_by,
        },
    )?;
    temp.flush()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o600))?;
    }
    temp.as_file().sync_all()?;
    crate::history::persist_with_retry(temp, &path)?;
    // The rename has committed; a directory-sync failure is logged by
    // the helper and must not fail the mutation.
    sync_parent_dir(root);
    Ok(servers)
}

/// Clear an already-empty parsed store file under the lock, but only
/// for a legitimate retry: `name` must be one of the names whose removal
/// emptied the store (recorded as `cleared_by` when the file was
/// emptied). Any other name — a server that never emptied the store, or
/// one that never existed — returns `false` with the tombstone file left
/// intact, so a stray remove cannot resurrect the legacy and
/// environment fallback. Returns `true` only when an empty file was
/// actually deleted; a non-empty store is left untouched. Clearing
/// resumes the fallback by design — that is the repair.
pub fn clear_empty_store(root: &Path, name: &str) -> Result<bool> {
    let _lock = lock_store(root)?;
    if !exists(root) {
        return Ok(false);
    }
    if !read(root)?.is_empty() {
        return Ok(false);
    }
    if !tombstone_names(root)?
        .iter()
        .any(|recorded| recorded == name)
    {
        return Ok(false);
    }
    // The read above refused a symlink or non-regular path, so this
    // unlinks the empty regular file itself; an empty-but-unreadable
    // path propagates the read error above instead of being deleted blind.
    unlink_store(root)
}

fn unlink_store(root: &Path) -> Result<bool> {
    let removed = optional_file_result(fs::remove_file(store_path(root)))?.is_some();
    if removed {
        sync_parent_dir(root);
    }
    Ok(removed)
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
    // Probe with `symlink_metadata` and require a regular file before
    // anything opens the path: a directory or FIFO planted at the store
    // path must be refused outright, never opened (opening a FIFO would
    // block here, holding the lock).
    let Some(metadata) = optional_file_result(fs::symlink_metadata(&path))? else {
        return Ok(false);
    };
    ensure!(
        metadata.is_file() && !metadata.file_type().is_symlink(),
        "MCP servers storage path must be a regular file"
    );
    // Only a regular file we can open but not parse/validate counts as
    // corrupt; an I/O failure must not delete a healthy store.
    let read_error = match read(root) {
        Ok(_) => return Ok(false),
        Err(error) => error,
    };
    // Re-open with O_NOFOLLOW on Unix, so a symlink swapped in after the
    // probe above is refused at open instead of followed: a FIFO behind
    // a swapped-in symlink can then never block here holding the lock.
    #[cfg(unix)]
    let probe = {
        use std::os::unix::fs::OpenOptionsExt;
        fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)
    };
    #[cfg(not(unix))]
    let probe = fs::File::open(&path);
    if probe.is_err() {
        return Err(read_error);
    }
    // The probe above refused symlinks and non-regular files, so this
    // unlinks the corrupt regular file itself.
    unlink_store(root)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, url: &str) -> Server {
        Server {
            name: name.into(),
            entry_id: None,
            tools: None,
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
        assert!(validate_name("a__b").is_err());
        assert!(validate_name("a_").is_err());
        assert_eq!(validate_name("a_b").unwrap(), "a_b");
        assert!(validate_name("has space").is_err());
        assert!(validate_name(&"x".repeat(49)).is_err());
        assert_eq!(env_var_for("mcp"), "MCP_MCP_API_KEY");
        assert_eq!(env_var_for("my-server"), "MCP_MY_SERVER_API_KEY");
        assert_eq!(validate_env_var("MY_KEY1").unwrap(), "MY_KEY1");
        assert!(validate_env_var("1BAD").is_err());
        assert_eq!(normalize_credential("  Bearer abc ").unwrap(), "abc");
        // The scheme match is case-insensitive, and repeated prefixes can
        // never survive to become a double-Bearer on the wire.
        assert_eq!(normalize_credential("BEARER abc").unwrap(), "abc");
        assert_eq!(normalize_credential("bEaReR abc").unwrap(), "abc");
        assert_eq!(normalize_credential("Bearer Bearer abc").unwrap(), "abc");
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
        assert!(!text.contains("fixture-secret"), "store text mismatch");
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
            exists(root),
            "an emptied store is written empty so its presence shadows legacy and env fallback"
        );
        assert!(read(root).unwrap().is_empty());
        // The empty file tombstones the removal that emptied it.
        let text = fs::read_to_string(store_path(root)).unwrap();
        assert!(text.contains("\"cleared_by\""), "store text mismatch");
        assert!(text.contains("\"files\""), "store text mismatch");
        // Only that name may clear it (a legitimate retry); a ghost name
        // is refused and the tombstone survives.
        assert!(!clear_empty_store(root, "ghost").unwrap());
        assert!(exists(root), "a ghost clear leaves the tombstone intact");
        assert!(clear_empty_store(root, "files").unwrap());
        assert!(!exists(root));
        assert!(!clear_empty_store(root, "files").unwrap());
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
            (
                "X-Mixed-Token".to_owned(),
                "Bearer ${MY_TOKEN} mixed-secret".to_owned(),
            ),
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
            assert!(!text.contains(secret), "secret leaked into store text");
        }
        // Header names are normalized to lowercase; the template and the
        // plain header stay literal.
        assert!(text.contains("\"x-api-key\""), "store text mismatch");
        assert!(text.contains("\"authorization\""), "store text mismatch");
        assert!(text.contains("${MY_TOKEN}"), "store text mismatch");
        assert!(text.contains("\"on\""), "store text mismatch");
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
        // A mixed literal-plus-template secret does not skip sealing (only
        // a whole-value template does); unsealing before expansion at
        // connect recovers the template-bearing literal.
        assert!(crate::secret::is_sealed(&headers["x-mixed-token"]));
        assert_eq!(
            crate::secret::unseal(&headers["x-mixed-token"]).unwrap(),
            "Bearer ${MY_TOKEN} mixed-secret"
        );
        assert!(!text.contains("mixed-secret"), "store text mismatch");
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

    #[test]
    fn directory_sync_after_commit_is_best_effort() {
        // The helper logs and swallows failures (here: a directory that
        // does not exist): it runs after the rename/unlink committed, so
        // it must never surface as a mutation failure. Returning at all
        // without panicking is the assertion; the failure is logged.
        let dir = tempfile::tempdir().unwrap();
        sync_parent_dir(&dir.path().join("missing"));
        sync_parent_dir(dir.path());
    }

    #[cfg(unix)]
    #[test]
    fn corrupt_repair_refuses_a_directory_at_the_store_path() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir(store_path(root)).unwrap();
        // Refused by the symlink_metadata probe before any open, so it
        // neither blocks nor deletes the directory.
        assert!(remove_corrupt(root).is_err());
        assert!(store_path(root).is_dir());
    }

    #[cfg(unix)]
    #[test]
    fn corrupt_repair_refuses_a_fifo_at_the_store_path() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let fifo = store_path(root);
        let made = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .is_ok_and(|status| status.success());
        if !made {
            return;
        }
        // Opening a FIFO for reading would block holding the lock; the
        // metadata probe must refuse it first (this test returning at
        // all proves it did not block).
        assert!(remove_corrupt(root).is_err());
        use std::os::unix::fs::FileTypeExt;
        assert!(fs::symlink_metadata(&fifo).unwrap().file_type().is_fifo());
    }

    #[test]
    fn store_file_size_bound_is_exact() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let base = r#"{"servers":[]}"#;
        // Trailing whitespace keeps the JSON valid at exactly the cap.
        let mut text = base.to_owned();
        text.push_str(&" ".repeat(512 * 1024 - base.len()));
        // The cap is exactly 512 KiB; assert the literal rather than the
        // constant so a mutated constant cannot satisfy its own boundary.
        assert_eq!(MAX_STORE_BYTES, 512 * 1024);
        assert_eq!(text.len() as u64, MAX_STORE_BYTES);
        fs::write(store_path(root), &text).unwrap();
        assert!(read(root).is_ok());
        text.push(' ');
        fs::write(store_path(root), &text).unwrap();
        assert!(read(root).is_err());
    }

    #[test]
    fn env_token_is_serialized_only_when_true() {
        let mut server = entry("files", "http://127.0.0.1:9/mcp");
        let json = serde_json::to_string(&server).unwrap();
        assert!(!json.contains("env_token"), "{json}");
        server.env_token = true;
        let json = serde_json::to_string(&server).unwrap();
        assert!(json.contains("\"env_token\":true"), "{json}");
    }

    #[test]
    fn credential_snapshot_debug_redacts_and_names_fields() {
        let mut server = entry("files", "http://127.0.0.1:9/mcp");
        server.token = Some("snapshot-secret".into());
        server
            .headers
            .insert("Authorization".into(), "Bearer header-secret".into());
        let snapshot = CredentialSnapshot::of(&server);
        let rendered = format!("{snapshot:?}");
        assert!(rendered.contains("CredentialSnapshot"), "{rendered}");
        assert!(rendered.contains("url"), "{rendered}");
        assert!(rendered.contains("env_token"), "{rendered}");
        assert!(rendered.contains("enabled"), "{rendered}");
        assert!(rendered.contains("authorization_header"), "{rendered}");
        assert!(rendered.contains("<redacted>"), "{rendered}");
        assert!(!rendered.contains("snapshot-secret"), "{rendered}");
        assert!(!rendered.contains("header-secret"), "{rendered}");
    }

    #[test]
    fn header_validation_enforces_count_name_and_value_bounds() {
        // Count: exactly MAX_HEADERS passes, one more fails.
        let at_max: BTreeMap<String, String> = (0..MAX_HEADERS)
            .map(|index| (format!("h{index}"), "v".to_owned()))
            .collect();
        assert!(validate_headers(&at_max).is_ok());
        let over_max: BTreeMap<String, String> = (0..=MAX_HEADERS)
            .map(|index| (format!("h{index}"), "v".to_owned()))
            .collect();
        assert!(validate_headers(&over_max).is_err());
        // Empty and over-long names fail; exactly 128 passes.
        assert!(validate_headers(&BTreeMap::from([("".to_owned(), "v".to_owned())])).is_err());
        assert!(validate_headers(&BTreeMap::from([("a".repeat(128), "v".to_owned())])).is_ok());
        assert!(validate_headers(&BTreeMap::from([("a".repeat(129), "v".to_owned())])).is_err());
        // Plain values: 8191 passes, 8192 fails.
        assert!(validate_headers(&BTreeMap::from([("x-long".to_owned(), "a".repeat(8191))])).is_ok());
        assert!(validate_headers(&BTreeMap::from([("x-long".to_owned(), "a".repeat(8192))])).is_err());
        // Sealed values get the wider bound: 16383 passes, 16384 fails.
        let sealed_at = format!("mercury-sealed:1:{}", "A".repeat(16_383 - "mercury-sealed:1:".len()));
        assert_eq!(sealed_at.len(), 16_383);
        assert!(validate_headers(&BTreeMap::from([("x-long".to_owned(), sealed_at)])).is_ok());
        let sealed_over = format!("mercury-sealed:1:{}", "A".repeat(16_384 - "mercury-sealed:1:".len()));
        assert_eq!(sealed_over.len(), 16_384);
        assert!(validate_headers(&BTreeMap::from([("x-long".to_owned(), sealed_over)])).is_err());
        // Illegal header name / value shapes fail via reqwest validation.
        assert!(validate_headers(&BTreeMap::from([("bad name".to_owned(), "v".to_owned())])).is_err());
        assert!(validate_headers(&BTreeMap::from([("x-trace".to_owned(), "a\nb".to_owned())])).is_err());
    }

    #[test]
    fn stored_token_bounds_are_enforced_on_read() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let write_token = |token: &str| {
            fs::write(
                store_path(root),
                format!(
                    r#"{{"servers":[{{"name":"files","url":"http://127.0.0.1:9/mcp","token":"{token}"}}]}}"#
                ),
            )
            .unwrap();
        };
        // A short plain token reads fine.
        write_token("abc");
        assert!(read(root).is_ok());
        write_token(&"a".repeat(8191));
        assert!(read(root).is_ok());
        write_token(&"a".repeat(8192));
        assert!(read(root).is_err());
        write_token(&"a".repeat(16_384));
        assert!(read(root).is_err());
        // Sealed tokens get the wider bound: 16383 passes, 16384 fails.
        let sealed_at = format!("mercury-sealed:1:{}", "A".repeat(16_383 - "mercury-sealed:1:".len()));
        write_token(&sealed_at);
        assert!(read(root).is_ok());
        let sealed_over = format!("mercury-sealed:1:{}", "A".repeat(16_384 - "mercury-sealed:1:".len()));
        write_token(&sealed_over);
        assert!(read(root).is_err());
        // Control-bearing tokens are refused even when short (the \u0001
        // escape survives JSON parsing as a control character).
        write_token("a\\u0001b");
        assert!(read(root).is_err());
    }

    #[test]
    fn a_missing_profile_reads_as_empty_without_creating_directories() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("missing").join("profile");
        assert!(read(&root).unwrap().is_empty());
        assert!(!root.exists());
    }

    #[test]
    fn read_refuses_a_store_path_through_a_regular_file() {
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("blocker");
        fs::write(&blocker, "not a directory").unwrap();
        let root = blocker.join("profile");
        assert!(check_missing_store_root(&root).is_err());
        assert!(read(&root).is_err());
        assert!(remove_corrupt(&root).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn reject_link_refuses_symlinks_and_directories() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let target = root.join("elsewhere.json");
        fs::write(&target, "{}").unwrap();
        std::os::unix::fs::symlink(&target, store_path(root)).unwrap();
        assert!(reject_link(&store_path(root)).is_err());
        fs::remove_file(store_path(root)).unwrap();
        fs::create_dir(store_path(root)).unwrap();
        assert!(reject_link(&store_path(root)).is_err());
        fs::remove_dir(store_path(root)).unwrap();
        // A missing path is fine (first write creates it) and so is a
        // regular file.
        assert!(reject_link(&store_path(root)).is_ok());
        fs::write(store_path(root), "{}").unwrap();
        assert!(reject_link(&store_path(root)).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn clear_empty_store_propagates_non_notfound_removal_errors() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // Empty tombstoned store plus a pre-existing lock file, then make
        // the profile directory read-only so the final unlink fails with
        // EACCES (not NotFound): the error must propagate, not be read as
        // "nothing to do".
        fs::write(store_path(root), r#"{"servers":[],"cleared_by":["files"]}"#).unwrap();
        fs::write(root.join(LOCK_FILE), "").unwrap();
        fs::set_permissions(root, fs::Permissions::from_mode(0o555)).unwrap();
        let result = clear_empty_store(root, "files");
        fs::set_permissions(root, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(result.is_err());
        assert!(exists(root));
    }

    #[cfg(unix)]
    #[test]
    fn remove_corrupt_propagates_non_notfound_removal_errors() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // Corrupt store plus a pre-existing lock file, directory read-only
        // so the repair unlink fails with EACCES (not NotFound) and the
        // error propagates instead of reporting "nothing removed".
        fs::write(store_path(root), "not json").unwrap();
        fs::write(root.join(LOCK_FILE), "").unwrap();
        fs::set_permissions(root, fs::Permissions::from_mode(0o555)).unwrap();
        let result = remove_corrupt(root);
        fs::set_permissions(root, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(result.is_err());
        assert!(store_path(root).exists());
    }

    #[test]
    fn remove_corrupt_on_missing_store_is_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        // symlink_metadata reports NotFound: nothing to repair, no error.
        assert!(!remove_corrupt(dir.path()).unwrap());
    }
    #[test]
    fn omitted_activation_defaults_enabled_and_token_presence_is_exact() {
        let mut server: Server = serde_json::from_value(serde_json::json!({
            "name": "files", "url": "https://files.example/mcp"
        })).unwrap();
        assert!(server.enabled);
        assert!(!server.has_token());
        server.token = Some(String::new());
        assert!(!server.has_token());
        server.token = Some("fixture".into());
        assert!(server.has_token());
    }

    #[test]
    fn only_one_nonempty_variable_can_skip_sealing() {
        assert!(is_whole_template("${API_KEY}"));
        assert!(!is_whole_template("${}"));
        assert!(!is_whole_template("${API-KEY}"));
        assert!(!is_whole_template("Bearer ${API_KEY}"));
    }

    #[test]
    fn credential_snapshots_match_the_original_but_not_a_changed_credential() {
        let mut server = entry("files", "https://files.example/mcp");
        server.token = Some("fixture".into());
        let snapshot = CredentialSnapshot::of(&server);
        assert!(snapshot.matches(&server));
        server.token = Some("replacement".into());
        assert!(!snapshot.matches(&server));
    }

    #[test]
    fn only_the_default_server_matching_the_environment_token_can_pin_it() {
        let mut named = entry("files", "https://files.example/mcp");
        named.token = Some("fixture".into());
        let mut default = entry(DEFAULT_NAME, "https://default.example/mcp");
        default.token = Some("different".into());
        let mut servers = [named, default];
        reconcile_env_token(&mut servers, "fixture");
        assert!(!servers[0].env_token && !servers[1].env_token);
        assert_eq!(servers[1].token.as_deref(), Some("different"));
        servers[1].token = Some("fixture".into());
        reconcile_env_token(&mut servers, "fixture");
        assert!(!servers[0].env_token);
        assert_eq!(servers[0].token.as_deref(), Some("fixture"));
        assert!(servers[1].env_token);
        assert!(servers[1].token.is_none());
    }

    #[test]
    fn unlinking_reports_absence_but_refuses_other_file_errors() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert!(!unlink_store(root).unwrap());
        fs::write(store_path(root), "{}").unwrap();
        assert!(unlink_store(root).unwrap());
        fs::create_dir(store_path(root)).unwrap();
        assert!(unlink_store(root).is_err());
        let failure = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        assert!(optional_file_result::<()>(Err(failure)).is_err());
        let invalid = root.join("invalid\0path");
        assert!(reject_link(&invalid).is_err());
        assert!(check_missing_store_root(&invalid).is_err());
    }

    #[test]
    fn pinned_environment_token_is_normalized_through_the_profile_entry_point() {
        const CHILD: &str = "MERCURY_TEST_MCP_ENV_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let mut default = entry(DEFAULT_NAME, "https://mcp.example/mcp");
            default.token = Some("fixture".into());
            let mut servers = [default];
            normalize_pinned_env_token(&mut servers);
            assert!(servers[0].env_token);
            assert!(servers[0].token.is_none());
            println!("fixture reached token normalization");
            return;
        }
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command.args([
            "--exact",
            "mcp_store::tests::pinned_environment_token_is_normalized_through_the_profile_entry_point",
            "--nocapture",
        ]).env(CHILD, "1").env("MERCURY_MCP_TOKEN", "fixture");
        if let Some(legacy) = crate::environment::legacy("MERCURY_MCP_TOKEN") {
            command.env_remove(legacy);
        }
        let output = command.output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success() && stdout.contains("fixture reached token normalization"), "{stdout}");
    }

    #[test]
    fn lock_creation_refuses_invalid_or_non_regular_paths() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert!(lock_store(&root.join("invalid\0path")).is_err());
        let path = root.join(LOCK_FILE);
        fs::create_dir(&path).unwrap();
        assert!(lock_store(root).is_err());
        fs::remove_dir(&path).unwrap();
        let lock = lock_store(root).unwrap();
        assert!(lock.metadata().unwrap().is_file());
    }

}
