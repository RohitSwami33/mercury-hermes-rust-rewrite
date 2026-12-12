use super::{
    Metadata, key_digest,
    storage::{Disk, Index, index_path, read_index},
};
use mercury_engine::cliproxyapi::{self, CliproxyApiOptions, url};
use anyhow::{Result, ensure};
use futures_util::{StreamExt, stream};
use reqwest::{Client, RequestBuilder, StatusCode, Url};
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    time::{Duration, Instant},
};

pub(super) mod registry;

pub(super) const MAX_MODELS: usize = 20_000;
pub(super) const MAX_CATALOG_BYTES: usize = 8 * 1024 * 1024;
pub(super) const PROBE_TIMEOUT: Duration = Duration::from_secs(4);
const BILLING_STORAGE: &str = "cliproxyapi-billing";
const BILLING_BUDGET: Duration = Duration::from_secs(10);
const ANTHROPIC_DEFAULT_OUTPUT: u64 = 64_000;
const CLOAKED_ANTHROPIC_ID: &str = "claude-fable-5-dd-";

pub(super) fn request(client: &Client, url: Url, key: &str) -> RequestBuilder {
    let request = client.get(url).header("accept", "application/json");
    if key.is_empty() {
        request
    } else {
        request.bearer_auth(key)
    }
}

#[derive(Debug)]
pub(super) enum ReadError {
    Http(StatusCode),
    Payload,
}

pub(super) async fn read<T: DeserializeOwned>(
    request: RequestBuilder,
    max_bytes: usize,
) -> Result<T, ReadError> {
    read_with_headers(request, max_bytes).await.map(|(body, _)| body)
}

pub(super) async fn read_with_headers<T: DeserializeOwned>(
    request: RequestBuilder,
    max_bytes: usize,
) -> Result<(T, reqwest::header::HeaderMap), ReadError> {
    let mut response = request.send().await.map_err(|_| ReadError::Payload)?;
    if !response.status().is_success() {
        return Err(ReadError::Http(response.status()));
    }
    if response
        .content_length()
        .is_some_and(|size| size > max_bytes as u64)
    {
        return Err(ReadError::Payload);
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| ReadError::Payload)? {
        if chunk.len() > max_bytes - bytes.len() {
            return Err(ReadError::Payload);
        }
        bytes.extend_from_slice(&chunk);
    }
    let value = serde_json::from_slice(&bytes).map_err(|_| ReadError::Payload)?;
    Ok((value, std::mem::take(response.headers_mut())))
}

pub(super) fn entries<'a>(payload: &'a Value, key: &str) -> impl Iterator<Item = &'a Value> {
    payload
        .get(key)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .take(MAX_MODELS)
}

pub(super) fn model_id(value: &Value) -> Option<&str> {
    value
        .as_str()
        .filter(|id| !id.trim().is_empty() && id.len() <= 1024)
}

fn number(value: &Value) -> Option<u64> {
    value.as_u64().filter(|number| *number > 0)
}

fn vision(value: &Value) -> Option<bool> {
    let modalities = value.as_array()?;
    let mut names = modalities.iter().filter_map(Value::as_str).peekable();
    names.peek()?;
    Some(names.any(|modality| modality.eq_ignore_ascii_case("image")))
}

pub(super) const EFFORTS: [&str; 8] = [
    "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
];

fn efforts<'a>(values: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut reported = [false; EFFORTS.len()];
    for value in values {
        if let Some(index) = EFFORTS
            .iter()
            .position(|effort| value.eq_ignore_ascii_case(effort))
        {
            reported[index] = true;
        }
    }
    EFFORTS
        .into_iter()
        .zip(reported)
        .filter(|(_, seen)| *seen)
        .map(|(effort, _)| effort.to_owned())
        .collect()
}

pub(super) async fn metadata(
    client: &Client,
    root: &Url,
    key: &str,
    known: &HashSet<&str>,
) -> HashMap<String, Metadata> {
    let openai = url(root, "/v1/models");
    let grok = request(client, openai.clone(), key)
        .timeout(PROBE_TIMEOUT)
        .header(
            "user-agent",
            concat!(
                "Mercury/",
                env!("CARGO_PKG_VERSION"),
                " grok-shell-compatible"
            ),
        );
    let gemini = request(client, url(root, "/v1beta/models"), key).timeout(PROBE_TIMEOUT);
    let claude = request(client, openai, key)
        .timeout(PROBE_TIMEOUT)
        .header("anthropic-version", "2023-06-01");
    let (grok, gemini, claude) = tokio::join!(
        read::<Value>(grok, MAX_CATALOG_BYTES),
        read::<Value>(gemini, MAX_CATALOG_BYTES),
        read::<Value>(claude, MAX_CATALOG_BYTES),
    );

    let mut result = HashMap::<String, Metadata>::new();
    if let Ok(payload) = grok {
        for row in entries(&payload, "data") {
            let Some(id) = model_id(&row["id"]).filter(|id| known.contains(id)) else {
                continue;
            };
            let meta = result.entry(id.to_owned()).or_default();
            meta.context_length = number(&row["context_window"]);
            let levels = efforts(
                entries(row, "reasoning_efforts").filter_map(|entry| entry["value"].as_str()),
            );
            if !levels.is_empty() {
                meta.reasoning_efforts = Some(levels);
                meta.supports_reasoning = Some(true);
            }
        }
    }
    if let Ok(payload) = gemini {
        for row in entries(&payload, "models") {
            let Some(id) = model_id(&row["name"])
                .map(|name| name.strip_prefix("models/").unwrap_or(name))
                .filter(|id| known.contains(id))
            else {
                continue;
            };
            let meta = result.entry(id.to_owned()).or_default();
            meta.context_length = meta
                .context_length
                .or_else(|| number(&row["inputTokenLimit"]));
            meta.max_output_tokens = number(&row["outputTokenLimit"]);
            meta.supports_vision = vision(&row["supportedInputModalities"]);
        }
    }
    if let Ok(payload) = claude {
        for row in entries(&payload, "data") {
            let Some(raw) = model_id(&row["id"]) else {
                continue;
            };
            let decoded;
            let id = if known.contains(raw) {
                raw
            } else if let Some(encoded) = raw.strip_prefix(CLOAKED_ANTHROPIC_ID) {
                decoded = encoded.chars().rev().collect::<String>();
                decoded.as_str()
            } else {
                continue;
            };
            if known.contains(id)
                && let Some(output) =
                    number(&row["max_tokens"]).filter(|value| *value != ANTHROPIC_DEFAULT_OUTPUT)
            {
                result.entry(id.to_owned()).or_default().max_output_tokens = Some(output);
            }
        }
    }
    result
}

pub(super) fn definition(row: &Value) -> Metadata {
    let thinking = row["thinking"].is_object();
    Metadata {
        context_length: number(&row["context_length"]).or_else(|| number(&row["inputTokenLimit"])),
        max_output_tokens: number(&row["max_completion_tokens"])
            .or_else(|| number(&row["outputTokenLimit"])),
        supports_vision: vision(&row["supportedInputModalities"]),
        supports_reasoning: thinking.then_some(true),
        reasoning_efforts: thinking.then(|| {
            efforts(entries(&row["thinking"], "levels").filter_map(Value::as_str))
        }).filter(|levels| !levels.is_empty()),
        ..Metadata::default()
    }
}

pub(super) type BillingLists = HashMap<[u8; 32], HashSet<String>>;

#[derive(serde::Deserialize, serde::Serialize)]
struct BillingRecord {
    checked_at: i64,
    ids: HashSet<String>,
}

fn load_billing(root: &Url, keys: BTreeMap<[u8; 32], String>) -> Result<BillingLists> {
    let mut index: Index<BillingRecord> = read_index(&index_path(BILLING_STORAGE, root)?)?;
    Ok(keys
        .into_iter()
        .filter_map(|(digest, key)| {
            let fingerprint = index.fingerprint(&key);
            Some((digest, index.records.remove(&fingerprint)?.ids))
        })
        .collect())
}

fn save_billing(root: &Url, found: Vec<(String, BillingRecord)>) -> Result<()> {
    let path = index_path(BILLING_STORAGE, root)?;
    let disk = Disk::open_catalog_write(path.clone())?;
    let mut index: Index<BillingRecord> = read_index(&path)?;
    for (key, record) in found {
        let fingerprint = index.fingerprint(&key);
        if index
            .records
            .get(&fingerprint)
            .is_none_or(|previous| previous.checked_at <= record.checked_at)
        {
            index.records.insert(fingerprint, record);
        }
    }
    if index.records.len() > 64 {
        let mut ages: Vec<_> = index
            .records
            .iter()
            .map(|(key, record)| (record.checked_at, key.clone()))
            .collect();
        ages.sort_unstable();
        for (_, key) in ages.into_iter().take(index.records.len() - 64) {
            index.records.remove(&key);
        }
    }
    disk.save(&index)
}

fn billing_keys(settings: &CliproxyApiOptions) -> BTreeMap<[u8; 32], String> {
    std::iter::once(None)
        .chain(settings.groups.keys().map(|group| Some(group.as_str())))
        .filter_map(|group| settings.billing_key(group))
        .map(|key| (key_digest(key), key.to_owned()))
        .collect()
}

pub(super) fn cached_billing(settings: &CliproxyApiOptions) -> Result<BillingLists> {
    let Some(billing) = &settings.billing else { return Ok(BillingLists::new()); };
    load_billing(&cliproxyapi::root(&billing.base_url)?, billing_keys(settings))
}

pub(super) async fn billing_lists(
    client: &Client,
    settings: &CliproxyApiOptions,
    mut previous: BillingLists,
) -> Result<BillingLists> {
    let Some(billing) = &settings.billing else {
        return Ok(BillingLists::new());
    };
    let root = cliproxyapi::root(&billing.base_url)?;
    let url = url(&root, "/v1/models");
    let keys = billing_keys(settings);
    let missing = keys
        .iter()
        .filter(|(digest, _)| !previous.contains_key(*digest))
        .map(|(digest, key)| (*digest, key.clone()))
        .collect::<BTreeMap<_, _>>();
    let path = root.clone();
    if !missing.is_empty()
        && let Ok(Ok(stored)) =
            tokio::task::spawn_blocking(move || load_billing(&path, missing)).await
    {
        previous.extend(stored);
    }
    let checked_at = chrono::Utc::now().timestamp_millis();
    let deadline = Instant::now() + BILLING_BUDGET;
    let mut lists = stream::iter(keys)
        .map(|(digest, key)| {
            let url = url.clone();
            async move {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return (digest, key, None);
                }
                let request = request(client, url, &key).timeout(PROBE_TIMEOUT.min(remaining));
                let ids = read::<Value>(request, MAX_CATALOG_BYTES)
                    .await
                    .ok()
                    .and_then(|payload| {
                        let rows = payload.get("data")?.as_array()?;
                        let ids = entries(&payload, "data")
                            .filter_map(|row| model_id(&row["id"]))
                            .map(str::to_owned)
                            .collect::<HashSet<_>>();
                        (rows.is_empty() || !ids.is_empty()).then_some(ids)
                    });
                (digest, key, ids)
            }
        })
        .buffer_unordered(4);
    let mut found = Vec::new();
    while let Some((digest, key, ids)) = lists.next().await {
        if let Some(ids) = ids {
            previous.insert(digest, ids.clone());
            found.push((key, BillingRecord { checked_at, ids }));
        }
    }
    if !found.is_empty() {
        let _ = tokio::task::spawn_blocking(move || save_billing(&root, found)).await;
    }
    Ok(previous)
}

pub(super) fn group_patterns(
    group: &cliproxyapi::GroupOverride,
) -> Result<Vec<glob::Pattern>> {
    let patterns = group
        .models
        .iter()
        .map(|pattern| glob::Pattern::new(pattern))
        .collect::<Result<Vec<_>, _>>();
    ensure!(patterns.is_ok(), "Invalid CLIProxyAPI model pattern");
    Ok(patterns.unwrap_or_default())
}
