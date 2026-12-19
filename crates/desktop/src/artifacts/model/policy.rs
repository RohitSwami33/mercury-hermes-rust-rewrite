//! Which local file an artifact may read or open. Text the model writes can name any path, so
//! nothing reads or opens one before `check` allows it. Ported from the stock gateway's media
//! delivery check (`validate_media_delivery_path`) and the stock desktop's sensitive-file refusals
//! (`electron/hardening.ts`): the path is resolved, `..` and links included, before the rules; it
//! must be an existing regular file; and secret env files, key material, credential stores,
//! system folders and Windows device or network paths are refused. There is no extension allow-list.
use crate::i18n::tr;
use std::{
    borrow::Cow,
    fs, io,
    path::{Component, Path, PathBuf},
};
use url::Url;

/// `.env.<suffix>` files that document a shape instead of holding values.
const SAFE_ENV_SUFFIXES: [&str; 4] = ["dist", "example", "sample", "template"];
/// Project env files the stock read guard refuses anywhere on disk.
const PROJECT_ENV_FILES: [&str; 6] = [".env.local", ".env.development", ".env.production", ".env.test", ".env.staging", ".envrc"];
const SSH_KEYS: [&str; 4] = ["id_rsa", "id_dsa", "id_ecdsa", "id_ed25519"];
const KEY_EXTENSIONS: [&str; 4] = ["kdbx", "p12", "pem", "pfx"];
const AUTH_FILES: [&str; 3] = [".npmrc", ".netrc", ".pypirc"];
/// System locations, except the one that is the user's own home (a desktop run as root).
const SYSTEM: [&str; 9] = ["/etc", "/proc", "/sys", "/dev", "/root", "/boot", "/var/log", "/var/lib", "/var/run"];
/// Credential and configuration folders under a home, beside the engine's `@` reference list.
const HOME_FOLDERS: [&str; 9] = [".ssh", ".aws", ".gnupg", ".kube", ".docker", ".config", ".azure", ".gcloud", "Library/Keychains"];
/// Credential stores, transcripts and browser state under a stock home and each of its profiles.
const STOCK_STORES: [&str; 41] = [
    ".env", ".op.env", "auth.json", "auth.lock", "credentials", "config.yaml", ".anthropic_oauth.json",
    "google_token.json", "google_client_secret.json", "google_oauth_pending.json", "auth/google_oauth.json",
    "webhook_subscriptions.json", "bws_cache.json", "bws_cache.enc.json", "op_cache.json", "photon-sidecar.json",
    "cache/bws_cache.json", "cache/bws_cache.enc.json", "cache/op_cache.json", "runtime/photon-sidecar.json",
    "proxy_token", "mcp-tokens", "vault", "pairing", "platforms/pairing", "whatsapp/session",
    "platforms/whatsapp/session", "matrix/store", "platforms/matrix/store", "backend_migration", "webapp",
    "sessions", "browser-profile", "state.db", "state.db-wal", "state.db-shm", "state.db-journal",
    "kanban.db", "kanban.db-wal", "kanban.db-shm", "kanban.db-journal",
];
/// Saved secrets under Mercury's data root and each of its profiles: the gateway token, sign-ins,
/// connection tokens, provider keys and messaging secrets. Chats under `sessions/` stay readable.
const NATIVE_STORES: [&str; 12] = [
    "gateway.token", "gateway-oauth.json", "accounts-oauth.json", "portal-oauth.json", "portal-guest.json",
    "mcp-endpoint.json", "messaging-secrets.json", "messaging-secrets", "connection-token",
    "connection-token.unmigrated", "connection-tokens", "providers",
];

const STORE: &str = "Credential stores are blocked.";
const HOME_FOLDER: &str = "Credential and configuration folders are blocked.";
const SYSTEM_FILE: &str = "System files are blocked.";
/// The answer for every file while the protected locations are unknown.
const UNCHECKED: &str = "Protected locations could not be checked, so this file is blocked.";

fn unchecked<E>(_: E) -> String {
    tr(UNCHECKED).to_owned()
}

/// The homes whose credentials the rules cover.
pub(super) struct Homes {
    /// The user's home folders; the first expands `~`.
    pub(super) users: Vec<PathBuf>,
    /// Stock homes, each with its `profiles/<name>` homes.
    pub(super) stock: Vec<PathBuf>,
    /// Mercury data roots, each with its `profiles/<name>` homes.
    pub(super) native: Vec<PathBuf>,
}

impl Homes {
    /// The homes on this machine. A home folder or a data root that cannot be found is a failure,
    /// not an empty list: without them the stores to protect are unknown, so no file is allowed.
    pub(super) fn current() -> Result<Self, String> {
        let mut users: Vec<PathBuf> = directories::BaseDirs::new().map(|dirs| dirs.home_dir().to_owned()).into_iter()
            .chain(std::env::var_os("HOME").map(PathBuf::from))
            .collect();
        users.dedup();
        if users.is_empty() {
            return Err(unchecked(()));
        }
        // The data root, and the earlier one while it still waits to be migrated.
        let (root, earlier) = mercury_engine::native_root::resolve().map_err(unchecked)?;
        Ok(Self {
            users,
            stock: mercury_engine::accounts::upstream_home().into_iter().collect(),
            native: std::iter::once(root).chain(earlier).collect(),
        })
    }

    /// Every refused location, under its given and its resolved spelling, with its reason. Resolving
    /// each store catches one linked elsewhere, as the stock desktop does. Fails when a home's
    /// profiles cannot be listed, because their stores would go unprotected.
    fn refused(&self) -> io::Result<Vec<(String, &'static str)>> {
        let mut refused = vec![];
        let mut add = |path: &Path, reason| refused.extend(spellings(path).into_iter().map(|key| (key, reason)));
        let stock = with_profiles(&self.stock)?;
        for (homes, stores) in [(&stock, &STOCK_STORES[..]), (&with_profiles(&self.native)?, &NATIVE_STORES[..])] {
            for home in homes {
                stores.iter().for_each(|store| add(&home.join(store), STORE));
            }
        }
        // A stock profile may give its tools `<home>/home` as their home folder.
        let users: Vec<PathBuf> = self.users.iter().cloned().chain(stock.iter().map(|home| home.join("home"))).collect();
        for home in &users {
            for folder in HOME_FOLDERS.iter().chain(mercury_engine::references::SENSITIVE) {
                add(&home.join(folder), HOME_FOLDER);
            }
        }
        let homes: Vec<String> = self.users.iter().flat_map(|home| spellings(home)).collect();
        for prefix in SYSTEM {
            refused.extend(spellings(Path::new(prefix)).into_iter().filter(|key| !homes.contains(key)).map(|key| (key, SYSTEM_FILE)));
        }
        Ok(refused)
    }
}

/// Each root with every entry of its `profiles` folder. A root without that folder has no
/// profiles; one whose profiles cannot be listed is an error. An entry that is not a folder holds
/// no stores, so it is listed without being examined.
fn with_profiles(roots: &[PathBuf]) -> io::Result<Vec<PathBuf>> {
    let mut homes = roots.to_vec();
    for root in roots {
        let entries = match fs::read_dir(root.join("profiles")) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        for entry in entries {
            homes.push(entry?.path());
        }
    }
    Ok(homes)
}

/// The path as written and, when it can be resolved, as resolved. The written spelling is always kept.
fn spellings(path: &Path) -> Vec<String> {
    let mut keys = vec![key(path)];
    if let Ok(real) = fs::canonicalize(path) && !keys.contains(&key(&real)) {
        keys.push(key(&real));
    }
    keys
}

/// A path for comparison: forward slashes, lower case, no Windows `\\?\` prefix, no trailing slash.
fn key(path: &Path) -> String {
    plain(&path.to_string_lossy()).replace('\\', "/").to_lowercase().trim_end_matches('/').to_owned()
}

fn under(key: &str, root: &str) -> bool {
    key.strip_prefix(root).is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// A Windows path without the `\\?\` prefix a resolved path carries, so the rules see the drive or
/// share it names. Other paths are returned unchanged.
pub(super) fn plain(text: &str) -> Cow<'_, str> {
    if let Some(share) = text.strip_prefix(r"\\?\UNC\") {
        return Cow::Owned(format!(r"\\{share}"));
    }
    match text.strip_prefix(r"\\?\") {
        Some(rest) if drive(rest) => Cow::Borrowed(rest),
        _ => Cow::Borrowed(text),
    }
}

/// A resolved path without the `\\?\` prefix (see [`plain`]). The app's chat folders arrive
/// resolved, and only the model's own text should be able to make a path a device path.
pub(super) fn unprefixed(path: PathBuf) -> PathBuf {
    match path.to_str() {
        Some(text) => PathBuf::from(plain(text).as_ref()),
        None => path,
    }
}

fn drive(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && matches!(bytes[2], b'/' | b'\\')
}

/// Refuses device, network and malformed path text on every platform.
pub(super) fn syntax(text: &str) -> Result<(), &'static str> {
    if text.contains('\0') {
        return Err("The file path is invalid.");
    }
    let path = text.replace('\\', "/").to_lowercase();
    if path.starts_with("//?/") || path.starts_with("//./") || path.starts_with("globalroot/device/") || path.contains("/globalroot/device/") {
        return Err("Windows device paths are not allowed.");
    }
    if path.starts_with("//") {
        return Err("Network paths are not allowed.");
    }
    Ok(())
}

/// The reason a file is refused by its name and folder alone, wherever it is.
pub(super) fn named(key: &str) -> Option<&'static str> {
    let name = key.rsplit('/').next().unwrap_or(key);
    if key.contains("/.ssh/") {
        return Some("SSH key/config files are blocked.");
    }
    if key.contains("/.gnupg/") {
        return Some("GPG key material is blocked.");
    }
    if key.ends_with("/.aws/credentials") {
        return Some("AWS credential files are blocked.");
    }
    if name == ".env" {
        return Some(".env files are blocked because they commonly contain secrets.");
    }
    if PROJECT_ENV_FILES.contains(&name) || name.strip_prefix(".env.").is_some_and(|suffix| !SAFE_ENV_SUFFIXES.contains(&suffix)) {
        return Some("This file is blocked because it appears to contain environment secrets.");
    }
    if !name.ends_with(".pub") && SSH_KEYS.iter().any(|key| name.strip_prefix(key).is_some_and(|rest| rest.is_empty() || rest.len() > 1 && rest.starts_with('.'))) {
        return Some("SSH private key files are blocked.");
    }
    if name.rsplit_once('.').is_some_and(|(stem, extension)| !stem.is_empty() && KEY_EXTENSIONS.contains(&extension)) {
        return Some("Key and certificate files are blocked.");
    }
    AUTH_FILES.contains(&name).then_some("This file is blocked because it may include auth credentials.")
}

fn refuse(path: &Path, refused: &[(String, &'static str)]) -> Result<(), String> {
    let key = key(path);
    let reason = named(&key).or_else(|| refused.iter().find(|(root, _)| under(&key, root)).map(|(_, reason)| *reason));
    reason.map_or(Ok(()), |reason| Err(tr(reason).to_owned()))
}

/// Where the artifact's text points, before any check: a `file:` URL, `~/…`, an absolute path, or a
/// path relative to the chat's folder.
pub(super) fn requested(value: &str, base_dir: &Path, home: Option<&Path>) -> Result<PathBuf, String> {
    if super::web(value) || value.starts_with("data:") {
        return Err(tr("This artifact is not a local file").to_owned());
    }
    syntax(value).map_err(|reason| tr(reason).to_owned())?;
    let path = if value.to_ascii_lowercase().starts_with("file:") {
        Url::parse(value)
            .map_err(|error| error.to_string())?
            .to_file_path()
            .map_err(|_| tr("This file URL is not a local path on this system").to_owned())?
    } else if let Some(rest) = value.strip_prefix("~/").or_else(|| value.strip_prefix("~\\")) {
        home.ok_or(tr("Could not find your home directory"))?.join(rest)
    } else if !cfg!(windows) && drive(value) {
        return Err(tr("This artifact belongs to a Windows filesystem").to_owned());
    } else {
        unprefixed(base_dir.to_owned()).join(value)
    };
    syntax(&path.to_string_lossy()).map_err(|reason| tr(reason).to_owned())?;
    Ok(path)
}

/// `..` and `.` taken out without touching the disk, for the check before resolving.
fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// The resolved file an artifact names, or why it may not be read or opened. The rules run on the
/// path as written and again once links and `..` are resolved.
pub(super) fn check(value: &str, base_dir: &Path, homes: &Homes) -> Result<PathBuf, String> {
    let path = requested(value, base_dir, homes.users.first().map(PathBuf::as_path))?;
    let refused = homes.refused().map_err(unchecked)?;
    refuse(&lexical(&path), &refused)?;
    let real = unprefixed(fs::canonicalize(&path).map_err(|_| tr("The file does not exist. It may have been deleted or moved, or it lives on another machine.").to_owned())?);
    syntax(&real.to_string_lossy()).map_err(|reason| tr(reason).to_owned())?;
    let metadata = fs::metadata(&real).map_err(|error| error.to_string())?;
    if metadata.is_dir() {
        return Err(tr("The path points to a folder, not a file.").to_owned());
    }
    if !metadata.is_file() {
        return Err(tr("Only regular files can be read.").to_owned());
    }
    refuse(&real, &refused)?;
    Ok(real)
}

#[cfg(test)]
mod tests;
