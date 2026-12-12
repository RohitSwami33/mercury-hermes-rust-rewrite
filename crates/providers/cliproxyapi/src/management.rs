//! Read the provider membership and model definitions without fetching credential contents.
use super::catalog::{self, MAX_CATALOG_BYTES, ReadError, entries, model_id, read, request};
use super::storage::{Disk, Index, index_path, read_index};
use super::{Metadata, provider_group};
use anyhow::{Context, Result};
use reqwest::{Client, StatusCode, Url};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const STORAGE: &str = "cliproxyapi-management";
const TTL: u64 = 15 * 60;
const MAX_CALLS: usize = 32;
const PER_PROVIDER: usize = 3;
pub(super) const MANAGEMENT_BYTES: usize = 32 * 1024 * 1024;
pub(super) const KEY_REJECTED: &str =
    "CLIProxyAPI rejected this management key. Update the key to try again.";
const BUDGET: Duration = Duration::from_secs(20);
const TIMEOUT: Duration = Duration::from_secs(8);
const OPERATOR_WAIT: Duration = Duration::from_secs(25);

#[derive(Clone, Default, Deserialize, Serialize)]
pub(super) struct Management {
    pub members: BTreeMap<String, BTreeSet<String>>,
    pub definitions: HashMap<String, Metadata>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct Record {
    checked_at: u64,
    rejected: bool,
    data: Management,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    bindings: BTreeSet<String>,
}

fn binding_id(index: &Index<Record>, binding: [u8; 32]) -> String {
    let scoped: String = binding.iter().map(|byte| format!("{byte:02x}")).collect();
    index.fingerprint(&format!("bound-management:{scoped}"))
}

pub(super) fn cached_projection(
    root: &Url,
    key: &str,
    binding: Option<[u8; 32]>,
) -> Result<Management> {
    if key.is_empty() && binding.is_none() {
        return Ok(Management::default());
    }
    let index: Index<Record> = read_index(&index_path(STORAGE, root)?)?;
    let record = if key.is_empty() {
        let id = binding_id(&index, binding.expect("management binding is configured"));
        let mut candidates = index.records.values().filter(|record| record.bindings.contains(&id));
        let candidate = candidates.next();
        candidate.filter(|_| candidates.next().is_none())
    } else {
        index.records.get(&index.fingerprint(key))
    };
    Ok(record
        .filter(|record| !record.rejected)
        .map(|record| record.data.clone())
        .unwrap_or_default())
}

pub(super) fn rejected(root: &Url, key: &str) -> bool {
    if key.is_empty() {
        return false;
    }
    let record = index_path(STORAGE, root)
        .and_then(|path| read_index::<Record>(&path));
    record.is_ok_and(|index| {
        index.records.get(&index.fingerprint(key)).is_some_and(|record| record.rejected)
    })
}

pub(super) async fn cached(root: &Url, key: &str, binding: Option<[u8; 32]>) -> Management {
    if key.is_empty() && binding.is_none() {
        return Management::default();
    }
    let (root, key) = (root.clone(), key.to_owned());
    tokio::task::spawn_blocking(move || cached_projection(&root, &key, binding))
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default()
}

enum Refresh {
    Cached(Management),
    Check {
        disk: Disk,
        index: Index<Record>,
        fingerprint: String,
        previous: Record,
    },
}

fn prepare(root: &Url, key: &str, binding: Option<[u8; 32]>, now: u64) -> Result<Refresh> {
    let path = index_path(STORAGE, root)?;
    let Ok(disk) = Disk::open(path.clone()) else {
        // Atomic replacement allows readers to keep using the most recent result during a check.
        let mut index: Index<Record> = read_index(&path)?;
        return Ok(Refresh::Cached(
            index
                .records
                .remove(&index.fingerprint(key))
                .unwrap_or_default()
                .data,
        ));
    };
    let mut index: Index<Record> = read_index(&path)?;
    let fingerprint = index.fingerprint(key);
    let mut previous = index.records.remove(&fingerprint).unwrap_or_default();
    let mut moved_binding = false;
    if let Some(binding) = binding {
        let id = binding_id(&index, binding);
        for record in index.records.values_mut() {
            moved_binding |= record.bindings.remove(&id);
        }
        if previous.bindings.len() >= 64 && !previous.bindings.contains(&id) {
            previous.bindings.pop_first();
        }
        moved_binding |= previous.bindings.insert(id);
    }
    if previous.rejected
        || now
            .checked_sub(previous.checked_at)
            .is_some_and(|age| age < TTL)
    {
        if moved_binding {
            index.records.insert(fingerprint, previous.clone());
            disk.save(&index)?;
            super::discard_catalogs(root, true);
        }
        return Ok(Refresh::Cached(previous.data));
    }
    if index.records.len() >= 32
        && let Some(expired) = index
            .records
            .iter()
            .min_by_key(|(_, value)| (value.rejected, value.checked_at))
            .map(|(key, _)| key.clone())
    {
        index.records.remove(&expired);
    }
    // Reserve the attempt before a network request. App restarts and cancelled refreshes
    // cannot repeatedly hit a proxy while a rejected key is being recorded.
    previous.checked_at = now;
    index.records.insert(fingerprint.clone(), previous.clone());
    if disk.save(&index).is_err() {
        return Ok(Refresh::Cached(previous.data));
    }
    if moved_binding {
        super::discard_catalogs(root, true);
    }
    Ok(Refresh::Check {
        disk,
        index,
        fingerprint,
        previous,
    })
}

pub(super) async fn refresh(
    client: &Client,
    root: &Url,
    key: &str,
    binding: Option<[u8; 32]>,
) -> Management {
    if key.is_empty() {
        return cached(root, key, binding).await;
    }
    let (root_for_disk, key_for_disk) = (root.clone(), key.to_owned());
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let state =
        tokio::task::spawn_blocking(move || prepare(&root_for_disk, &key_for_disk, binding, now)).await;
    let (disk, mut index, fingerprint, mut record) = match state {
        Ok(Ok(Refresh::Cached(cached))) => return cached,
        Ok(Ok(Refresh::Check {
            disk,
            index,
            fingerprint,
            previous,
        })) => (disk, index, fingerprint, previous),
        _ => return Management::default(),
    };
    match fetch(client, root, key).await {
        Ok(data) => record.data = data,
        Err(ReadError::Http(StatusCode::UNAUTHORIZED)) => {
            record.rejected = true;
            record.data = Management::default();
        }
        Err(_) => {}
    }
    let result = record.data.clone();
    let rejected = record.rejected;
    index.records.insert(fingerprint, record);
    // Keep the lock through the write, including when a 401 disabled this key.
    let _ = tokio::task::spawn_blocking(move || disk.save(&index)).await;
    if rejected {
        super::discard_catalogs(root, false);
    }
    result
}

pub(super) struct OperatorGuard {
    root: Url,
    disk: Disk,
    index: Index<Record>,
    fingerprint: String,
}

impl OperatorGuard {
    pub(super) async fn acquire(root: Url, key: String) -> Result<Self> {
        let disk_root = root.clone();
        let path = tokio::task::spawn_blocking(move || index_path(STORAGE, &disk_root)).await??;
        let expires = tokio::time::Instant::now() + OPERATOR_WAIT;
        let contended = fs2::lock_contended_error().raw_os_error();
        let disk = loop {
            let lock_path = path.clone();
            match tokio::task::spawn_blocking(move || Disk::open(lock_path)).await? {
                Ok(disk) => break disk,
                Err(error)
                    if error
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|error| error.raw_os_error() == contended) =>
                {
                    let remaining = expires.saturating_duration_since(tokio::time::Instant::now());
                    anyhow::ensure!(!remaining.is_zero(), "CLIProxyAPI management is busy");
                    tokio::time::sleep(remaining.min(Duration::from_millis(100))).await;
                }
                Err(error) => {
                    return Err(error.context("Could not lock CLIProxyAPI management state"));
                }
            }
        };
        tokio::task::spawn_blocking(move || {
            let index: Index<Record> =
                read_index(&path).context("Could not read CLIProxyAPI management state")?;
            let fingerprint = index.fingerprint(&key);
            anyhow::ensure!(
                !index
                    .records
                    .get(&fingerprint)
                    .is_some_and(|record| record.rejected),
                "{KEY_REJECTED}"
            );
            Ok(Self {
                root,
                disk,
                index,
                fingerprint,
            })
        })
        .await?
    }

    pub(super) async fn reject(mut self) {
        let record = self.index.records.entry(self.fingerprint).or_default();
        record.rejected = true;
        record.data = Management::default();
        let root = self.root.clone();
        let _ = tokio::task::spawn_blocking(move || self.disk.save(&self.index)).await;
        super::discard_catalogs(&root, false);
    }
}

#[derive(Deserialize)]
struct Credentials {
    files: Vec<Credential>,
}

// Keep only the fields used to select a few accounts. Credential payloads and
// per-account usage statistics have no place in the model catalog.
#[derive(Deserialize)]
struct Credential {
    provider: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
    name: Option<String>,
    id: Option<String>,
    #[serde(default)]
    disabled: bool,
    #[serde(default)]
    unavailable: bool,
}

fn sample(listing: Credentials) -> BTreeMap<String, Vec<String>> {
    let mut providers = BTreeMap::<String, (Vec<String>, Vec<String>)>::new();
    for account in listing.files {
        if account.disabled {
            continue;
        }
        let Some(provider) = account
            .provider
            .filter(|value| !value.is_empty())
            .or(account.kind)
            .and_then(|value| provider_group(&value))
        else {
            continue;
        };
        let Some(name) = account
            .name
            .filter(|name| !name.is_empty())
            .or(account.id)
            .filter(|name| !name.is_empty() && name.len() <= 1024)
        else {
            continue;
        };
        let (available, later) = providers.entry(provider).or_default();
        let target = if account.unavailable {
            later
        } else {
            available
        };
        if target.len() < PER_PROVIDER && !target.contains(&name) {
            target.push(name);
        }
    }
    providers
        .into_iter()
        .map(|(group, (available, later))| {
            (
                group,
                available
                    .into_iter()
                    .chain(later)
                    .take(PER_PROVIDER)
                    .collect(),
            )
        })
        .collect()
}

struct Paths {
    credentials: &'static str,
    models: &'static str,
    definitions: &'static str,
}

const V8: Paths = Paths {
    credentials: "/v8/management/credentials",
    models: "/v8/management/credentials/models",
    definitions: "/v8/management/routing/model-definitions/",
};
const V0: Paths = Paths {
    credentials: "/v0/management/auth-files",
    models: "/v0/management/auth-files/models",
    definitions: "/v0/management/model-definitions/",
};

struct Pass<'a> {
    client: &'a Client,
    key: &'a str,
    remaining: usize,
    deadline: Instant,
}

impl Pass<'_> {
    async fn get<T: serde::de::DeserializeOwned>(
        &mut self,
        url: Url,
        max_bytes: usize,
    ) -> Result<T, ReadError> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        if self.remaining == 0 || left.is_zero() {
            return Err(ReadError::Payload);
        }
        self.remaining -= 1;
        read(
            request(self.client, url, self.key).timeout(left.min(TIMEOUT)),
            max_bytes,
        )
        .await
    }

    fn can_call(&self) -> bool {
        self.remaining > 0 && Instant::now() < self.deadline
    }
}

fn optional<T>(result: Result<T, ReadError>) -> Result<Option<T>, ReadError> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error @ ReadError::Http(StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN)) => {
            Err(error)
        }
        Err(_) => Ok(None),
    }
}

fn built_in(group: &str) -> bool {
    matches!(
        group,
        "claude"
            | "gemini"
            | "gemini-interactions"
            | "vertex"
            | "aistudio"
            | "codex"
            | "kimi"
            | "antigravity"
            | "xai"
            | "devin"
            | "meta"
    )
}

async fn fetch(client: &Client, root: &Url, key: &str) -> Result<Management, ReadError> {
    let mut pass = Pass {
        client,
        key,
        remaining: MAX_CALLS,
        deadline: Instant::now() + BUDGET,
    };
    let url = |path: &str| mercury_engine::cliproxyapi::url(root, path);
    let (paths, listing) = match pass.get(url(V8.credentials), MANAGEMENT_BYTES).await {
        Err(ReadError::Http(StatusCode::NOT_FOUND)) => {
            (&V0, pass.get(url(V0.credentials), MANAGEMENT_BYTES).await?)
        }
        result => (&V8, result?),
    };
    let mut result = Management::default();
    for (group, accounts) in sample(listing) {
        if !pass.can_call() {
            break;
        }
        let mut served = BTreeSet::new();
        for name in accounts {
            if !pass.can_call() {
                break;
            }
            let mut endpoint = url(paths.models);
            endpoint.query_pairs_mut().append_pair("name", &name);
            if let Some(payload) = optional(pass.get::<Value>(endpoint, MAX_CATALOG_BYTES).await)? {
                served.extend(
                    entries(&payload, "models")
                        .filter_map(|row| model_id(&row["id"]))
                        .map(str::to_owned),
                );
            }
        }
        if !served.is_empty() {
            result.members.insert(group, served);
        }
    }
    let mut groups: Vec<_> = result.members.keys().collect();
    groups.sort_by_key(|group| !built_in(group));
    for group in groups {
        if !pass.can_call() {
            break;
        }
        if let Some(payload) = optional(
            pass.get::<Value>(
                url(&format!("{}{group}", paths.definitions)),
                MAX_CATALOG_BYTES,
            )
            .await,
        )? {
            for row in entries(&payload, "models") {
                if let Some(id) = model_id(&row["id"]) {
                    let meta = catalog::definition(row);
                    if meta != Metadata::default() {
                        result.definitions.entry(id.to_owned()).or_insert(meta);
                    }
                }
            }
        }
    }
    Ok(result)
}
