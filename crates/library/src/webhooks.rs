//! Webhook subscriptions (app/webhooks, gateway webhook platform): a named
//! endpoint `POST /webhooks/<name>` on the Rust gateway. Each delivery is
//! verified with its route's signature scheme (defaulting to timestamped
//! generic V2 / Standard Webhooks), filtered by event and payload rules, and
//! then runs the agent with the subscription's prompt (or is only logged).
use crate::{Library, atomic_json};
use anyhow::{Context, Result, ensure};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use fs2::FileExt;

/// Replay window for timestamp-bound webhook signatures (±5 minutes).
pub const REPLAY_WINDOW_SECS: i64 = 300;
const DEFAULT_COALESCE_WINDOW_SECS: f64 = 30.0;
const DEFAULT_COALESCE_MAX_WAIT_SECS: f64 = 300.0;

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Delivery {
    pub at: String, pub event: String, pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
}

/// The chat a delivery was sent to.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Binding {
    pub delivery: String,
    pub chat: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coalesced_count: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub superseded_by: Option<String>,
}

/// Durable pending burst waiting for its coalescing debounce window to flush.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct PendingCoalesced {
    pub group_key: String,
    pub generation: u64,
    pub first_at_ms: i64,
    pub last_at_ms: i64,
    pub count: usize,
    pub seen_ids: Vec<String>,
    pub delivery_id: String,
    pub event: String,
    pub payload: Value,
    pub body_b64: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destination: Option<String>,
    pub at: String,
}

/// Bindings kept per subscription, newest first: far more than the display log, so a sender's
/// late redelivery still finds its chat.
const MAX_BINDINGS: usize = 500;

/// Per-route signature scheme pinned on a webhook subscription.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum SignatureScheme {
    /// Timestamped generic V2 (`X-Webhook-Signature-V2` + `X-Webhook-Timestamp`, or
    /// `X-Hermes-Signature` + `X-Hermes-Timestamp`) and Standard Webhooks / Svix.
    #[default]
    Generic,
    /// GitHub `X-Hub-Signature-256` (`sha256=<hex>` over the raw body).
    Github,
    /// GitLab `X-Gitlab-Token` (constant-time token match) or Standard Webhooks headers.
    Gitlab,
    /// Linear `Linear-Signature` (bare hex HMAC-SHA256 over the raw body).
    Linear,
}

impl SignatureScheme {
    pub const ALL: [Self; 4] = [Self::Generic, Self::Github, Self::Gitlab, Self::Linear];

    pub fn label(self) -> &'static str {
        match self {
            Self::Generic => "Generic V2",
            Self::Github => "GitHub",
            Self::Gitlab => "GitLab",
            Self::Linear => "Linear",
        }
    }
}

fn deserialize_some_value<'de, D>(deserializer: D) -> std::result::Result<Option<Value>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Value::deserialize(deserializer).map(Some)
}

/// Declarative payload filter matching Mercury 1.0's route filter rules.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct WebhookFilter {
    #[serde(default, skip_serializing_if = "Option::is_none")] pub field: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub exists: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub missing: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_some_value", skip_serializing_if = "Option::is_none")] pub equals: Option<Value>,
    #[serde(default, deserialize_with = "deserialize_some_value", skip_serializing_if = "Option::is_none")] pub not_equals: Option<Value>,
    #[serde(default, deserialize_with = "deserialize_some_value", skip_serializing_if = "Option::is_none")] pub contains: Option<Value>,
    #[serde(default, rename = "in", skip_serializing_if = "Option::is_none")] pub in_values: Option<Vec<Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub all: Option<Vec<WebhookFilter>>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub any: Option<Vec<WebhookFilter>>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub not: Option<Box<WebhookFilter>>,
}

/// Per-route debounce configuration for coalescing rapid events on one entity.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct CoalesceConfig {
    pub key: String,
    #[serde(default = "default_coalesce_window_seconds")] pub window_seconds: f64,
    #[serde(default = "default_coalesce_max_wait_seconds")] pub max_wait_seconds: f64,
}

fn default_coalesce_window_seconds() -> f64 { DEFAULT_COALESCE_WINDOW_SECS }
fn default_coalesce_max_wait_seconds() -> f64 { DEFAULT_COALESCE_MAX_WAIT_SECS }

impl CoalesceConfig {
    pub fn validate(&self) -> Result<()> {
        ensure!(!self.key.trim().is_empty(), "Coalesce key must be a non-empty field or template");
        ensure!(self.window_seconds.is_finite() && self.window_seconds > 0.0, "Coalesce window_seconds must be positive");
        ensure!(self.max_wait_seconds.is_finite() && self.max_wait_seconds > 0.0, "Coalesce max_wait_seconds must be positive");
        Ok(())
    }

    pub fn resolve_key(&self, payload: &Value, event: &str) -> Option<String> {
        let template = self.key.trim();
        let resolve = |path: &str| -> Option<String> {
            if path == "event" || path == "event_type" {
                return (!event.is_empty()).then(|| event.to_owned());
            }
            scalar_to_key(resolve_payload_field(path, payload)?)
        };
        if !template.contains('{') {
            return resolve(template);
        }
        let mut out = String::with_capacity(template.len());
        let mut rest = template;
        let mut resolved_any = false;
        while let Some(open) = rest.find('{') {
            out.push_str(&rest[..open]);
            let after_open = &rest[open + 1..];
            let close = after_open.find('}')?;
            let path = after_open[..close].trim();
            if path.is_empty() { return None; }
            out.push_str(&resolve(path)?);
            resolved_any = true;
            rest = &after_open[close + 1..];
        }
        out.push_str(rest);
        resolved_any.then_some(out)
    }
}

fn scalar_to_key(value: &Value) -> Option<String> {
    match value {
        Value::String(text) if !text.is_empty() => Some(text.clone()),
        Value::Number(num) => Some(num.to_string()),
        Value::Bool(flag) => Some(flag.to_string()),
        _ => None,
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Webhook {
    pub name: String,
    /// Stable per-subscription identity preserved across secret rotation and replaced on recreation.
    #[serde(default, skip_serializing_if = "String::is_empty")] pub id: String,
    #[serde(default)] pub description: String,
    #[serde(default)] pub prompt: String,
    #[serde(default)] pub events: Vec<String>,
    #[serde(default)] pub skills: Vec<String>,
    #[serde(default)] pub signature: SignatureScheme,
    #[serde(default, skip_serializing_if = "Vec::is_empty")] pub filters: Vec<WebhookFilter>,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub coalesce: Option<CoalesceConfig>,
    /// "log" records the local result. "channel:<route>" also queues a gateway delivery.
    #[serde(default = "log")] pub deliver: String,
    /// Record the payload without running the agent.
    #[serde(default)] pub deliver_only: bool,
    #[serde(default = "yes")] pub enabled: bool,
    pub secret: String,
    #[serde(default)] pub created_at: String,
    #[serde(default)] pub session_id: Option<String>,
    /// Chats this subscription ran in before `session_id`. A late retry is found in the
    /// one that admitted it, so rotating the chat never runs a delivery twice.
    #[serde(default, skip_serializing_if = "Vec::is_empty")] pub earlier_sessions: Vec<String>,
    /// Which chat each recent delivery went to. A retry goes back there, and a retry whose
    /// chat was deleted is refused instead of running again.
    #[serde(default, skip_serializing_if = "Vec::is_empty")] pub bindings: Vec<Binding>,
    /// Durable coalesced bursts waiting to flush to a session turn.
    #[serde(default, skip_serializing_if = "Vec::is_empty")] pub pending_coalesced: Vec<PendingCoalesced>,
    #[serde(default)] pub deliveries: Vec<Delivery>,
}

fn retain_delivery_bindings(bindings: &mut Vec<Binding>) {
    let mut ordinary = 0;
    bindings.retain(|binding| {
        // A burst's members do not have their own session receipts. Keep their
        // aliases and the winning receipt's count beyond the recent binding list.
        if binding.superseded_by.is_some() || binding.coalesced_count.is_some() {
            return true;
        }
        ordinary += 1;
        ordinary <= MAX_BINDINGS
    });
}

impl Webhook {
    /// Stable identity for this subscription instance across secret rotations.
    pub fn subscription_id(&self) -> &str {
        if !self.id.is_empty() { &self.id } else if !self.created_at.is_empty() { &self.created_at } else { &self.secret }
    }
}
fn log() -> String { "log".into() }
fn yes() -> bool { true }

pub fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 64 && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

fn generate_secret() -> Result<String> {
    let mut secret = [0u8; 24];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut secret).map_err(|_| anyhow::anyhow!("No system randomness"))?;
    Ok(secret.iter().map(|b| format!("{b:02x}")).collect())
}

impl Library {
    fn lock_webhooks(&self) -> Result<std::fs::File> {
        let lock = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(self.root().join(".webhooks.lock"))?;
        lock.lock_exclusive()?;
        Ok(lock)
    }
    fn webhooks_path(&self) -> std::path::PathBuf { self.root().join("webhooks.json") }
    pub fn webhooks(&self) -> Result<Vec<Webhook>> {
        match std::fs::read(self.webhooks_path()) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes).context("Invalid webhooks.json")?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
            Err(e) => Err(e.into()),
        }
    }
    fn save_webhooks(&self, list: &[Webhook]) -> Result<()> { atomic_json(&self.webhooks_path(), &list) }
    /// Create a subscription; the returned secret is shown once.
    pub fn create_webhook(&self, mut hook: Webhook) -> Result<Webhook> {
        let _lock = self.lock_webhooks()?;
        hook.name = hook.name.trim().to_lowercase().replace(' ', "-");
        ensure!(valid_name(&hook.name), "Use lowercase letters, numbers, - or _ for the name (up to 64)");
        if let Some(coalesce) = &hook.coalesce {
            ensure!(!hook.deliver_only, "Coalescing only applies to agent-mode webhooks, not log-only routes");
            coalesce.validate()?;
        }
        let mut list = self.webhooks()?;
        ensure!(!list.iter().any(|w| w.name == hook.name), "A webhook with that name already exists");
        hook.id = generate_secret()?;
        hook.secret = generate_secret()?;
        hook.created_at = chrono::Utc::now().to_rfc3339();
        hook.enabled = true;
        if hook.deliver.is_empty() { hook.deliver = log(); }
        list.push(hook.clone());
        self.save_webhooks(&list)?;
        Ok(hook)
    }
    /// Replace a subscription's signing secret immediately so captured traffic under
    /// the old secret stops validating. Returns the updated subscription with its new secret.
    pub fn rotate_webhook_secret(&self, name: &str) -> Result<Webhook> {
        let _lock = self.lock_webhooks()?;
        let mut list = self.webhooks()?;
        let hook = list.iter_mut().find(|w| w.name == name).context("No such webhook")?;
        hook.secret = generate_secret()?;
        let updated = hook.clone();
        self.save_webhooks(&list)?;
        Ok(updated)
    }
    pub fn set_webhook_enabled(&self, name: &str, enabled: bool) -> Result<()> {
        let _lock = self.lock_webhooks()?;
        let mut list = self.webhooks()?;
        list.iter_mut().find(|w| w.name == name).context("No such webhook")?.enabled = enabled;
        self.save_webhooks(&list)
    }
    pub fn set_webhook_signature(&self, name: &str, signature: SignatureScheme) -> Result<()> {
        let _lock = self.lock_webhooks()?;
        let mut list = self.webhooks()?;
        list.iter_mut().find(|hook| hook.name == name).context("No such webhook")?.signature = signature;
        self.save_webhooks(&list)
    }
    pub fn delete_webhook(&self, name: &str) -> Result<()> {
        let _lock = self.lock_webhooks()?;
        let mut list = self.webhooks()?;
        let before = list.len();
        list.retain(|w| w.name != name);
        ensure!(list.len() < before, "No such webhook");
        self.save_webhooks(&list)
    }
    /// Remember a delivery (newest first, 20 kept). A chat binds the delivery to it, and makes it
    /// the subscription's chat.
    pub fn record_delivery(&self, name: &str, delivery: Delivery, session_id: Option<String>) -> Result<()> {
        self.record_delivery_inner(name, None, delivery, session_id)
    }
    /// Bind a verified delivery only if its subscription has not been replaced or disabled.
    pub fn record_delivery_checked(&self, name: &str, secret: &str, delivery: Delivery, session_id: Option<String>) -> Result<()> {
        self.record_delivery_inner(name, Some(secret), delivery, session_id)
    }
    fn record_delivery_inner(&self, name: &str, expected_secret: Option<&str>, delivery: Delivery, session_id: Option<String>) -> Result<()> {
        let _lock = self.lock_webhooks()?;
        let mut list = self.webhooks()?;
        let hook = list.iter_mut().find(|w| w.name == name).context("No such webhook")?;
        if let Some(secret) = expected_secret { ensure!(hook.enabled && hook.secret == secret, "Webhook changed while processing delivery"); }
        if let (Some(chat), Some(id)) = (&session_id, &delivery.id)
            && !hook.bindings.iter().any(|binding| &binding.delivery == id)
        {
            hook.bindings.insert(0, Binding { delivery: id.clone(), chat: chat.clone(), coalesced_count: None, superseded_by: None });
            retain_delivery_bindings(&mut hook.bindings);
        }
        if !delivery.id.as_ref().is_some_and(|id| hook.deliveries.iter().any(|item| item.id.as_ref() == Some(id))) {
            hook.deliveries.insert(0, delivery);
        }
        hook.deliveries.truncate(20);
        if let Some(id) = session_id
            && let Some(previous) = hook.session_id.replace(id)
            && Some(&previous) != hook.session_id.as_ref()
            && !hook.earlier_sessions.contains(&previous)
        {
            hook.earlier_sessions.push(previous);
        }
        self.save_webhooks(&list)
    }
    /// Update a retained delivery without replacing another subscription's log.
    /// Accepts either the subscription's stable `subscription_id()` (survives secret rotation)
    /// or its current `secret`.
    pub fn update_delivery_status(&self, name: &str, guard: &str, id: &str, status: &str) -> Result<()> {
        let _lock = self.lock_webhooks()?;
        let mut list = self.webhooks()?;
        let Some(hook) = list.iter_mut().find(|hook| hook.name == name && (hook.subscription_id() == guard || hook.secret == guard)) else { return Ok(()); };
        let Some(delivery) = hook.deliveries.iter_mut().find(|delivery| delivery.id.as_deref() == Some(id)) else { return Ok(()); };
        if delivery.status != status { delivery.status = status.to_owned(); self.save_webhooks(&list)?; }
        Ok(())
    }
    /// Persist a coalesced delivery into the subscription's durable pending burst table before
    /// returning HTTP 202. Returns the updated pending group and whether this delivery was a
    /// duplicate of an already-pending burst member.
    #[allow(clippy::too_many_arguments)]
    pub fn upsert_pending_coalesced(
        &self,
        name: &str,
        secret: &str,
        group_key: &str,
        delivery_id: &str,
        event: String,
        payload: Value,
        body: &[u8],
        destination: Option<String>,
        at: String,
        now_ms: i64,
    ) -> Result<(PendingCoalesced, bool)> {
        let _lock = self.lock_webhooks()?;
        let mut list = self.webhooks()?;
        let hook = list.iter_mut().find(|w| w.name == name).context("No such webhook")?;
        ensure!(hook.enabled && hook.secret == secret, "Webhook changed while processing delivery");
        if let Some(existing) = hook.pending_coalesced.iter().find(|p| p.group_key == group_key)
            && existing.seen_ids.iter().any(|id| id == delivery_id)
        {
            return Ok((existing.clone(), true));
        }
        let body_b64 = base64::engine::general_purpose::STANDARD.encode(body);
        let next_gen = hook.pending_coalesced.iter().map(|p| p.generation).max().unwrap_or(0).wrapping_add(1);
        let updated = if let Some(existing) = hook.pending_coalesced.iter_mut().find(|p| p.group_key == group_key) {
            existing.generation = next_gen;
            existing.last_at_ms = now_ms;
            existing.count += 1;
            existing.seen_ids.push(delivery_id.to_owned());
            existing.delivery_id = delivery_id.to_owned();
            existing.event = event;
            existing.payload = payload;
            existing.body_b64 = body_b64;
            existing.destination = destination;
            existing.at = at;
            existing.clone()
        } else {
            let group = PendingCoalesced {
                group_key: group_key.to_owned(),
                generation: next_gen,
                first_at_ms: now_ms,
                last_at_ms: now_ms,
                count: 1,
                seen_ids: vec![delivery_id.to_owned()],
                delivery_id: delivery_id.to_owned(),
                event,
                payload,
                body_b64,
                destination,
                at,
            };
            hook.pending_coalesced.push(group.clone());
            group
        };
        self.save_webhooks(&list)?;
        Ok((updated, false))
    }
    /// Record burst metadata for an admitted coalesced turn (winning delivery's burst count and
    /// every superseded member's pointer to the winning delivery) and remove the flushed pending
    /// group atomically.
    pub fn finalize_coalesced_group(
        &self,
        name: &str,
        subscription_id: &str,
        group_key: &str,
        generation: u64,
        chat: &str,
        winning_delivery: &str,
        count: usize,
        seen_ids: &[String],
    ) -> Result<()> {
        let _lock = self.lock_webhooks()?;
        let mut list = self.webhooks()?;
        let Some(hook) = list.iter_mut().find(|w| w.name == name && w.subscription_id() == subscription_id) else {
            return Ok(());
        };
        let burst_count = (count > 1).then_some(count);
        if let Some(binding) = hook.bindings.iter_mut().find(|b| b.delivery == winning_delivery) {
            binding.coalesced_count = burst_count;
            binding.superseded_by = None;
        } else {
            hook.bindings.insert(0, Binding {
                delivery: winning_delivery.to_owned(),
                chat: chat.to_owned(),
                coalesced_count: burst_count,
                superseded_by: None,
            });
        }
        for id in seen_ids {
            if id == winning_delivery { continue; }
            if let Some(binding) = hook.bindings.iter_mut().find(|b| b.delivery == *id) {
                binding.chat = chat.to_owned();
                binding.coalesced_count = burst_count;
                binding.superseded_by = Some(winning_delivery.to_owned());
            } else {
                hook.bindings.insert(0, Binding {
                    delivery: id.clone(),
                    chat: chat.to_owned(),
                    coalesced_count: burst_count,
                    superseded_by: Some(winning_delivery.to_owned()),
                });
            }
        }
        retain_delivery_bindings(&mut hook.bindings);
        hook.pending_coalesced.retain(|p| !(p.group_key == group_key && p.generation == generation));
        self.save_webhooks(&list)
    }
    /// Remove a pending coalesced group when its route is disabled or admission permanently fails.
    pub fn clear_pending_coalesced(&self, name: &str, subscription_id: &str, group_key: &str, generation: u64) -> Result<()> {
        let _lock = self.lock_webhooks()?;
        let mut list = self.webhooks()?;
        let Some(hook) = list.iter_mut().find(|w| w.name == name && w.subscription_id() == subscription_id) else {
            return Ok(());
        };
        let before = hook.pending_coalesced.len();
        hook.pending_coalesced.retain(|p| !(p.group_key == group_key && p.generation == generation));
        if hook.pending_coalesced.len() != before {
            self.save_webhooks(&list)?;
        }
        Ok(())
    }
}

/// Why an inbound webhook request failed signature verification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VerifyFailure {
    MissingSecret,
    MissingSignature,
    ObsoleteV1,
    SchemeMismatch,
    MissingTimestamp,
    ExpiredTimestamp,
    InvalidSignature,
}

/// True when `raw` parses as an integer Unix timestamp within `window_secs` of `now_secs`.
pub fn timestamp_fresh(raw: &str, now_secs: i64, window_secs: i64) -> bool {
    if window_secs < 0 { return false; }
    let Ok(parsed) = raw.trim().parse::<i64>() else { return false; };
    now_secs.abs_diff(parsed) <= window_secs as u64
}

fn hmac_sha256_bytes(key: &[u8], parts: &[&[u8]]) -> ring::hmac::Tag {
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, key);
    let mut ctx = ring::hmac::Context::with_key(&key);
    for part in parts { ctx.update(part); }
    ctx.sign()
}

fn hex_lower(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn decode_hex(hex: &str) -> Option<Vec<u8>> {
    if hex.is_empty() || !hex.len().is_multiple_of(2) { return None; }
    (0..hex.len()).step_by(2).map(|i| hex.get(i..i + 2).and_then(|b| u8::from_str_radix(b, 16).ok())).collect()
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, b"mercury-webhook-constant-time");
    let expected = ring::hmac::sign(&key, b);
    ring::hmac::verify(&key, a, expected.as_ref()).is_ok()
}

/// Compute a Mercury 1.0 generic V2 signature (`hex(HMAC-SHA256(secret, "{timestamp}.{body}"))`).
pub fn sign_v2(secret: &str, timestamp: i64, body: &[u8]) -> String {
    let ts = timestamp.to_string();
    hex_lower(hmac_sha256_bytes(secret.as_bytes(), &[ts.as_bytes(), b".", body]).as_ref())
}

/// Compute a Standard Webhooks / Svix `v1,<base64>` signature over `"{msg_id}.{timestamp}.{body}"`.
pub fn sign_standard(secret: &str, msg_id: &str, timestamp: i64, body: &[u8]) -> Result<String> {
    let key = decode_standard_secret(secret).context("Invalid webhook signing secret")?;
    let ts = timestamp.to_string();
    let tag = hmac_sha256_bytes(&key, &[msg_id.as_bytes(), b".", ts.as_bytes(), b".", body]);
    Ok(format!("v1,{}", base64::engine::general_purpose::STANDARD.encode(tag.as_ref())))
}

/// Compute a GitHub `X-Hub-Signature-256` header (`sha256=<hex>`).
pub fn sign_github(secret: &str, body: &[u8]) -> String {
    format!("sha256={}", hex_lower(hmac_sha256_bytes(secret.as_bytes(), &[body]).as_ref()))
}

/// Compute a Linear `Linear-Signature` header (`<hex>`).
pub fn sign_linear(secret: &str, body: &[u8]) -> String {
    hex_lower(hmac_sha256_bytes(secret.as_bytes(), &[body]).as_ref())
}

fn decode_standard_secret(secret: &str) -> Option<Vec<u8>> {
    if secret.trim().is_empty() { return None; }
    if let Some(encoded) = secret.strip_prefix("whsec_") {
        let key = base64::engine::general_purpose::STANDARD.decode(encoded).ok()?;
        let usable = key.iter().any(|b| !matches!(b, 0 | b' ' | b'\t' | b'\r' | b'\n' | 0x0b | 0x0c));
        return usable.then_some(key);
    }
    Some(secret.as_bytes().to_vec())
}

fn verify_hmac_hex(secret: &str, parts: &[&[u8]], hex: &str) -> bool {
    let Some(given) = decode_hex(hex.trim()) else { return false; };
    constant_time_eq(hmac_sha256_bytes(secret.as_bytes(), parts).as_ref(), &given)
}

fn verify_standard(secret: &str, msg_id: &str, timestamp: &str, signature_header: &str, body: &[u8], now_secs: i64) -> Result<(), VerifyFailure> {
    if timestamp.trim().is_empty() { return Err(VerifyFailure::MissingTimestamp); }
    if !timestamp_fresh(timestamp, now_secs, REPLAY_WINDOW_SECS) { return Err(VerifyFailure::ExpiredTimestamp); }
    if [msg_id, signature_header.trim()].contains(&"") { return Err(VerifyFailure::InvalidSignature); }
    let Some(key) = decode_standard_secret(secret) else { return Err(VerifyFailure::InvalidSignature); };
    let expected = hmac_sha256_bytes(&key, &[msg_id.as_bytes(), b".", timestamp.as_bytes(), b".", body]);
    let expected_b64 = base64::engine::general_purpose::STANDARD.encode(expected.as_ref());
    let matched = signature_header.split_whitespace().any(|entry| {
        entry.split_once(',').is_some_and(|(version, sig)| version == "v1" && constant_time_eq(sig.as_bytes(), expected_b64.as_bytes()))
    });
    if matched { Ok(()) } else { Err(VerifyFailure::InvalidSignature) }
}

/// Verify an inbound webhook request against the route's pinned [`SignatureScheme`].
/// Header lookup receives lowercase header names. Legacy body-only V1 headers are rejected.
/// Returns `Ok(Some(msg_id))` when the signature binds a Standard Webhooks / Svix message ID
/// (`svix-id` or `webhook-id`) so callers pin replay deduplication to the signed identity.
pub fn verify_request<'a, F>(scheme: SignatureScheme, secret: &str, body: &[u8], now_secs: i64, header: F) -> Result<Option<String>, VerifyFailure>
where
    F: Fn(&str) -> Option<&'a str>,
{
    if secret.trim().is_empty() { return Err(VerifyFailure::MissingSecret); }
    let get = |name: &str| header(name).map(str::trim).filter(|v| !v.is_empty());

    let svix = (get("svix-id"), get("svix-timestamp"), get("svix-signature"));
    let has_svix = svix.0.is_some() || svix.1.is_some() || svix.2.is_some();
    let standard = if has_svix {
        Some((svix.0.unwrap_or_default(), svix.1.unwrap_or_default(), svix.2.unwrap_or_default()))
    } else {
        get("webhook-signature").map(|sig| (get("webhook-id").unwrap_or_default(), get("webhook-timestamp").unwrap_or_default(), sig))
    };

    if let Some((msg_id, timestamp, sig)) = standard {
        if !matches!(scheme, SignatureScheme::Generic | SignatureScheme::Gitlab) { return Err(VerifyFailure::SchemeMismatch); }
        verify_standard(secret, msg_id, timestamp, sig, body, now_secs)?;
        return Ok(Some(msg_id.to_owned()));
    }
    if let Some(linear) = get("linear-signature") {
        if scheme != SignatureScheme::Linear { return Err(VerifyFailure::SchemeMismatch); }
        return if verify_hmac_hex(secret, &[body], linear) { Ok(None) } else { Err(VerifyFailure::InvalidSignature) };
    }
    if let Some(github) = get("x-hub-signature-256") {
        if scheme != SignatureScheme::Github { return Err(VerifyFailure::SchemeMismatch); }
        let Some(hex) = github.strip_prefix("sha256=") else { return Err(VerifyFailure::InvalidSignature); };
        return if verify_hmac_hex(secret, &[body], hex) { Ok(None) } else { Err(VerifyFailure::InvalidSignature) };
    }
    if let Some(gitlab) = get("x-gitlab-token") {
        if scheme != SignatureScheme::Gitlab { return Err(VerifyFailure::SchemeMismatch); }
        return if constant_time_eq(gitlab.as_bytes(), secret.as_bytes()) { Ok(None) } else { Err(VerifyFailure::InvalidSignature) };
    }
    if let Some(v2_sig) = get("x-webhook-signature-v2") {
        if scheme != SignatureScheme::Generic { return Err(VerifyFailure::SchemeMismatch); }
        let Some(timestamp) = get("x-webhook-timestamp") else { return Err(VerifyFailure::MissingTimestamp); };
        verify_v2_fields(secret, timestamp, v2_sig, body, now_secs)?;
        return Ok(None);
    }
    if let Some(mercury_sig) = get("x-hermes-signature") {
        let Some(timestamp) = get("x-hermes-timestamp") else { return Err(VerifyFailure::ObsoleteV1); };
        if scheme != SignatureScheme::Generic { return Err(VerifyFailure::SchemeMismatch); }
        verify_v2_fields(secret, timestamp, mercury_sig, body, now_secs)?;
        return Ok(None);
    }
    if get("x-webhook-signature").is_some() { return Err(VerifyFailure::ObsoleteV1); }
    Err(VerifyFailure::MissingSignature)
}

fn verify_v2_fields(secret: &str, timestamp: &str, signature: &str, body: &[u8], now_secs: i64) -> Result<(), VerifyFailure> {
    if !timestamp_fresh(timestamp, now_secs, REPLAY_WINDOW_SECS) { return Err(VerifyFailure::ExpiredTimestamp); }
    let hex = signature.strip_prefix("sha256=").unwrap_or(signature);
    if verify_hmac_hex(secret, &[timestamp.as_bytes(), b".", body], hex) { Ok(()) } else { Err(VerifyFailure::InvalidSignature) }
}

/// Evaluate all declarative route filters against a parsed payload, event name, and headers.
pub fn filters_match<'a, F>(filters: &[WebhookFilter], payload: &Value, event: &str, header: F) -> bool
where
    F: Fn(&str) -> Option<&'a str> + Copy,
{
    filters.iter().all(|filter| filter_matches(filter, payload, event, header))
}

fn filter_matches<'a, F>(filter: &WebhookFilter, payload: &Value, event: &str, header: F) -> bool
where
    F: Fn(&str) -> Option<&'a str> + Copy,
{
    if let Some(all) = &filter.all { return all.iter().all(|item| filter_matches(item, payload, event, header)); }
    if let Some(any) = &filter.any { return any.iter().any(|item| filter_matches(item, payload, event, header)); }
    if let Some(not) = &filter.not { return !filter_matches(not, payload, event, header); }
    let resolved = filter.field.as_deref().and_then(|field| resolve_filter_field(field, payload, event, header));
    if let Some(expected) = filter.exists { return resolved.is_some() == expected; }
    if filter.missing == Some(true) { return resolved.is_none(); }
    if let Some(expected) = &filter.equals { return resolved.as_ref().is_some_and(|v| v == expected); }
    if let Some(disallowed) = &filter.not_equals { return resolved.as_ref().is_none_or(|v| v != disallowed); }
    if let Some(needle) = &filter.contains { return resolved.as_ref().is_some_and(|v| value_contains(v, needle)); }
    if let Some(allowed) = &filter.in_values { return resolved.as_ref().is_some_and(|v| allowed.contains(v)); }
    false
}

fn value_contains(haystack: &Value, needle: &Value) -> bool {
    match haystack {
        Value::Array(items) => items.iter().any(|item| item == needle),
        Value::Object(map) => needle.as_str().is_some_and(|key| map.contains_key(key)),
        Value::String(text) => match needle {
            Value::String(sub) => text.contains(sub.as_str()),
            other => text.contains(&other.to_string()),
        },
        other => {
            let needle_text = match needle { Value::String(sub) => sub.clone(), value => value.to_string() };
            other.to_string().contains(&needle_text)
        }
    }
}

fn resolve_payload_field<'a>(path: &str, payload: &'a Value) -> Option<&'a Value> {
    let mut parts = path.split('.').filter(|p| !p.is_empty());
    let first = parts.next()?;
    let mut current = if first == "payload" { payload.get("payload").unwrap_or(payload) } else { payload.get(first)? };
    for part in parts {
        current = match current {
            Value::Object(map) => map.get(part)?,
            Value::Array(items) => items.get(part.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(current)
}

fn resolve_filter_field<'a, F>(field: &str, payload: &Value, event: &str, header: F) -> Option<Value>
where
    F: Fn(&str) -> Option<&'a str>,
{
    let trimmed = field.trim();
    if trimmed.is_empty() { return None; }
    if trimmed == "event" || trimmed == "event_type" { return Some(Value::String(event.to_owned())); }
    if let Some(name) = trimmed.strip_prefix("headers.") {
        return header(&name.to_ascii_lowercase()).map(|v| Value::String(v.to_owned()));
    }
    resolve_payload_field(trimmed, payload).cloned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn lookup<'a>(map: &'a HashMap<&'static str, String>) -> impl Fn(&str) -> Option<&'a str> + Copy {
        move |name: &str| map.get(name).map(String::as_str)
    }

    #[test]
    fn create_rotate_record_delete() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let hook = library.create_webhook(Webhook { name: "GitHub Push".into(), prompt: "Summarize".into(), events: vec!["push".into()], signature: SignatureScheme::Github, ..Default::default() }).unwrap();
        assert_eq!(hook.name, "github-push");
        assert_eq!(hook.secret.len(), 48);
        assert_eq!(hook.signature, SignatureScheme::Github);
        assert!(library.create_webhook(Webhook { name: "github-push".into(), ..Default::default() }).is_err(), "names are unique");
        let rotated = library.rotate_webhook_secret("github-push").unwrap();
        assert_ne!(rotated.secret, hook.secret);
        assert_eq!(rotated.secret.len(), 48);
        assert!(library.rotate_webhook_secret("missing").is_err());
        library.record_delivery("github-push", Delivery { at: "now".into(), event: "push".into(), status: "received".into(), id: Some("d-rot".into()) }, Some("s1".into())).unwrap();
        let saved = &library.webhooks().unwrap()[0];
        assert_eq!((saved.deliveries.len(), saved.session_id.as_deref()), (1, Some("s1")));
        library.set_webhook_signature("github-push", SignatureScheme::Linear).unwrap();
        let edited = &library.webhooks().unwrap()[0];
        assert_eq!(edited.signature, SignatureScheme::Linear);
        assert_eq!(edited.secret, rotated.secret);
        assert_eq!(edited.session_id.as_deref(), Some("s1"));
        assert_eq!(edited.deliveries.len(), 1);
        let sub_id = hook.subscription_id().to_owned();
        assert_eq!(rotated.subscription_id(), sub_id);
        assert_eq!(sub_id, hook.id);
        assert_eq!(Webhook { created_at: "legacy-date".into(), ..Default::default() }.subscription_id(), "legacy-date");
        assert_eq!(Webhook { secret: "fixture-only".into(), ..Default::default() }.subscription_id(), "fixture-only");
        let rotated_again = library.rotate_webhook_secret("github-push").unwrap();
        assert_ne!(rotated_again.secret, rotated.secret);
        library.update_delivery_status("github-push", &sub_id, "d-rot", "ran (complete)").unwrap();
        assert_eq!(library.webhooks().unwrap()[0].deliveries[0].status, "ran (complete)");
        library.set_webhook_enabled("github-push", false).unwrap();
        assert!(!library.webhooks().unwrap()[0].enabled);
        library.delete_webhook("github-push").unwrap();
        assert!(library.webhooks().unwrap().is_empty());
        let replacement = library.create_webhook(Webhook { name: "github-push".into(), ..Default::default() }).unwrap();
        assert_eq!(replacement.signature, SignatureScheme::Generic);
        assert_ne!(replacement.secret, rotated_again.secret);
        assert_ne!(replacement.subscription_id(), sub_id);
        library.record_delivery("github-push", Delivery { at: "later".into(), event: "push".into(), status: "received".into(), id: Some("d-rot".into()) }, None).unwrap();
        library.update_delivery_status("github-push", &sub_id, "d-rot", "stale").unwrap();
        assert_eq!(library.webhooks().unwrap()[0].deliveries[0].status, "received");
        assert!(library.record_delivery_checked("github-push", &rotated_again.secret, Delivery { at: "later".into(), event: "push".into(), status: "received".into(), id: Some("old".into()) }, Some("old-session".into())).is_err());
        assert!(library.webhooks().unwrap()[0].session_id.is_none());
    }

    #[test]
    fn burst_receipts_only_settle_the_matching_subscription_group_and_generation() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let hook = library.create_webhook(Webhook { name: "main".into(), ..Default::default() }).unwrap();
        let other = library.create_webhook(Webhook { name: "other".into(), ..Default::default() }).unwrap();
        let add = |route: &Webhook, group, id, now| {
            library.upsert_pending_coalesced(
                &route.name, &route.secret, group, id, "push".into(), serde_json::json!({}),
                b"{}", None, "now".into(), now,
            )
        };
        let (first, retry) = add(&hook, "a", "a1", 1).unwrap();
        assert!(!retry);
        assert_eq!(first.count, 1);
        let (independent, retry) = add(&hook, "b", "b1", 2).unwrap();
        assert!(!retry);
        let (burst, retry) = add(&hook, "a", "a2", 3).unwrap();
        assert!(!retry);
        assert_eq!(burst.count, 2);
        assert_eq!(burst.seen_ids, ["a1", "a2"]);
        let (same, retry) = add(&hook, "a", "a1", 4).unwrap();
        assert!(retry);
        assert_eq!((same.generation, same.last_at_ms), (burst.generation, 3));
        add(&other, "a", "other-a", 1).unwrap();
        assert!(add(&Webhook { secret: other.secret.clone(), ..hook.clone() }, "a", "refused", 4).is_err());

        let current = || library.webhooks().unwrap().into_iter().find(|row| row.name == hook.name).unwrap();
        let finalize = |route: &str, subscription: &str, key: &str, generation, id: &str, count, seen: &[String]| {
            library.finalize_coalesced_group(route, subscription, key, generation, "run", id, count, seen).unwrap();
        };
        for (route, subscription) in [(&hook.name, other.subscription_id()), (&other.name, hook.subscription_id())] {
            finalize(route, subscription, "a", burst.generation, "a2", 2, &burst.seen_ids);
            library.clear_pending_coalesced(route, subscription, "a", burst.generation).unwrap();
        }
        assert!(library.webhooks().unwrap().iter().all(|row| row.bindings.is_empty()));
        assert_eq!(current().pending_coalesced.len(), 2);

        let prior = |id: &str, chat: &str| {
            library.record_delivery(&hook.name, Delivery {
                at: "now".into(), event: "push".into(), status: "received".into(), id: Some(id.into()),
            }, Some(chat.into())).unwrap();
        };
        prior("a1", "prior-chat");
        prior("a2", "run");
        prior("unrelated", "elsewhere");
        finalize(&hook.name, hook.subscription_id(), "a", first.generation, "a2", 2, &burst.seen_ids);
        assert_eq!(current().pending_coalesced.len(), 2, "a stale settlement keeps the current group");
        finalize(&hook.name, hook.subscription_id(), "a", burst.generation, "a2", 2, &burst.seen_ids);

        let saved = current();
        assert_eq!(saved.pending_coalesced.len(), 1);
        assert_eq!(saved.pending_coalesced[0].group_key, "b");
        assert_eq!(saved.bindings.len(), 3);
        let binding = |id| saved.bindings.iter().find(|binding| binding.delivery == id).unwrap();
        assert_eq!(binding("a1").chat, "run");
        assert_eq!(binding("a1").superseded_by.as_deref(), Some("a2"));
        assert_eq!(binding("a2").coalesced_count, Some(2));
        assert_eq!(binding("a2").superseded_by, None);
        assert_eq!(binding("unrelated").coalesced_count, None);

        let mut later = (0..=MAX_BINDINGS).map(|index| Binding {
            delivery: format!("later-{index}"), chat: "later-chat".into(), coalesced_count: None, superseded_by: None,
        }).collect::<Vec<_>>();
        later.extend(saved.bindings);
        retain_delivery_bindings(&mut later);
        assert_eq!(later.len(), MAX_BINDINGS + 2);
        assert!(later.iter().any(|binding| binding.delivery == "a2" && binding.coalesced_count == Some(2)));
        assert!(later.iter().any(|binding| binding.delivery == "a1" && binding.superseded_by.as_deref() == Some("a2")));

        finalize(&hook.name, hook.subscription_id(), "b", independent.generation, "b1", 1, &independent.seen_ids);
        let saved = current();
        assert!(saved.pending_coalesced.is_empty());
        assert_eq!(saved.bindings.iter().find(|binding| binding.delivery == "b1").unwrap().coalesced_count, None);
        let (again, _) = add(&hook, "a", "next", 5).unwrap();
        let (keep, _) = add(&hook, "b", "keep", 5).unwrap();
        library.clear_pending_coalesced(&hook.name, hook.subscription_id(), "a", keep.generation).unwrap();
        assert_eq!(current().pending_coalesced.len(), 2);
        library.clear_pending_coalesced(&hook.name, hook.subscription_id(), "a", again.generation).unwrap();
        assert_eq!(current().pending_coalesced.iter().map(|group| group.group_key.as_str()).collect::<Vec<_>>(), ["b"]);
    }

    #[test]
    fn coalesce_validation_and_key_resolution() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        assert!(library.create_webhook(Webhook { name: "bad-deliver-only".into(), deliver_only: true, coalesce: Some(CoalesceConfig { key: "pr.number".into(), window_seconds: 1.0, max_wait_seconds: 5.0 }), ..Default::default() }).is_err());
        assert!(library.create_webhook(Webhook { name: "bad-key".into(), coalesce: Some(CoalesceConfig { key: "   ".into(), window_seconds: 1.0, max_wait_seconds: 5.0 }), ..Default::default() }).is_err());
        assert!(library.create_webhook(Webhook { name: "bad-window".into(), coalesce: Some(CoalesceConfig { key: "id".into(), window_seconds: 0.0, max_wait_seconds: 5.0 }), ..Default::default() }).is_err());
        assert!(library.create_webhook(Webhook { name: "bad-max-wait".into(), coalesce: Some(CoalesceConfig { key: "id".into(), window_seconds: 1.0, max_wait_seconds: -1.0 }), ..Default::default() }).is_err());
        assert!(CoalesceConfig { key: "id".into(), window_seconds: f64::INFINITY, max_wait_seconds: 5.0 }.validate().is_err());
        assert!(CoalesceConfig { key: "id".into(), window_seconds: 1.0, max_wait_seconds: f64::NAN }.validate().is_err());
        let parsed: CoalesceConfig = serde_json::from_str(r#"{"key":"id"}"#).unwrap();
        assert_eq!((parsed.window_seconds, parsed.max_wait_seconds), (30.0, 300.0));
        let payload = serde_json::json!({"repository": {"full_name": "acme/mercury", "empty": ""}, "pull_request": {"number": 42, "draft": false}});
        let cfg = |key: &str| CoalesceConfig { key: key.into(), window_seconds: 1.0, max_wait_seconds: 5.0 };
        assert_eq!(cfg("pull_request.number").resolve_key(&payload, "pull_request"), Some("42".into()));
        assert_eq!(cfg("{event}:{pull_request.number}").resolve_key(&payload, "pull_request"), Some("pull_request:42".into()));
        assert_eq!(cfg("{event}:{pull_request.number}").resolve_key(&payload, ""), None);
        assert_eq!(cfg("repository.empty").resolve_key(&payload, "pull_request"), None);
        assert_eq!(cfg("{repository.full_name}#{pull_request.number}:{pull_request.draft}").resolve_key(&payload, "pull_request"), Some("acme/mercury#42:false".into()));
        assert_eq!(cfg("{repository.full_name}#{issue.number}").resolve_key(&payload, "pull_request"), None);
        assert_eq!(cfg("{repository.full_name").resolve_key(&payload, "pull_request"), None);
        assert_eq!(cfg("{}").resolve_key(&payload, "pull_request"), None);
        assert_eq!(cfg("pull_request").resolve_key(&payload, "pull_request"), None);
    }

    #[test]
    fn verify_generic_v2_standard_and_provider_schemes() {
        let secret = "route-secret-1234";
        let body = br#"{"ref":"main"}"#;
        let now = 1_700_000_500;

        let mut h = HashMap::new();
        h.insert("x-webhook-timestamp", now.to_string());
        h.insert("x-webhook-signature-v2", sign_v2(secret, now, body));
        assert_eq!(verify_request(SignatureScheme::Generic, secret, body, now, lookup(&h)), Ok(None));
        assert_eq!(verify_request(SignatureScheme::Generic, secret, body, now + 300, lookup(&h)), Ok(None));
        assert_eq!(verify_request(SignatureScheme::Generic, secret, body, now - 300, lookup(&h)), Ok(None));
        assert_eq!(verify_request(SignatureScheme::Generic, secret, body, now + 301, lookup(&h)), Err(VerifyFailure::ExpiredTimestamp));
        assert_eq!(verify_request(SignatureScheme::Generic, secret, body, now - 301, lookup(&h)), Err(VerifyFailure::ExpiredTimestamp));
        assert_eq!(verify_request(SignatureScheme::Generic, secret, b"tampered", now, lookup(&h)), Err(VerifyFailure::InvalidSignature));
        assert_eq!(verify_request(SignatureScheme::Github, secret, body, now, lookup(&h)), Err(VerifyFailure::SchemeMismatch));
        h.remove("x-webhook-timestamp");
        h.insert("x-webhook-signature", sign_linear(secret, body));
        assert_eq!(verify_request(SignatureScheme::Generic, secret, body, now, lookup(&h)), Err(VerifyFailure::MissingTimestamp));

        let mut mercury = HashMap::new();
        mercury.insert("x-hermes-timestamp", now.to_string());
        mercury.insert("x-hermes-signature", format!("sha256={}", sign_v2(secret, now, body)));
        assert_eq!(verify_request(SignatureScheme::Generic, secret, body, now, lookup(&mercury)), Ok(None));
        assert_eq!(verify_request(SignatureScheme::Linear, secret, body, now, lookup(&mercury)), Err(VerifyFailure::SchemeMismatch));
        mercury.remove("x-hermes-timestamp");
        assert_eq!(verify_request(SignatureScheme::Generic, secret, body, now, lookup(&mercury)), Err(VerifyFailure::ObsoleteV1));
        let mut v1 = HashMap::new();
        v1.insert("x-webhook-signature", sign_linear(secret, body));
        assert_eq!(verify_request(SignatureScheme::Generic, secret, body, now, lookup(&v1)), Err(VerifyFailure::ObsoleteV1));

        let whsec = format!("whsec_{}", base64::engine::general_purpose::STANDARD.encode(b"super-secret-bytes"));
        let std_sig = sign_standard(&whsec, "msg_1", now, body).unwrap();
        let unknown_version = std_sig.replacen("v1,", "v2,", 1);
        assert!(timestamp_fresh(&now.to_string(), now, 0));
        assert_eq!(decode_hex(""), None);
        assert_eq!(decode_hex("abb"), None);
        assert_eq!(verify_standard(&whsec, "msg_1", &now.to_string(), "", body, now), Err(VerifyFailure::InvalidSignature));
        assert_eq!(verify_standard(&whsec, "msg_1", &now.to_string(), &unknown_version, body, now), Err(VerifyFailure::InvalidSignature));
        let mut svix = HashMap::new();
        svix.insert("svix-id", "msg_1".into());
        svix.insert("svix-timestamp", now.to_string());
        svix.insert("svix-signature", format!("v1,invalid {std_sig} v2,ignored"));
        assert_eq!(verify_request(SignatureScheme::Generic, &whsec, body, now, lookup(&svix)), Ok(Some("msg_1".into())));
        assert_eq!(verify_request(SignatureScheme::Generic, &whsec, b"changed body", now, lookup(&svix)), Err(VerifyFailure::InvalidSignature));
        assert_eq!(verify_request(SignatureScheme::Gitlab, &whsec, body, now, lookup(&svix)), Ok(Some("msg_1".into())));
        assert_eq!(verify_request(SignatureScheme::Github, &whsec, body, now, lookup(&svix)), Err(VerifyFailure::SchemeMismatch));
        assert_eq!(verify_request(SignatureScheme::Generic, &whsec, body, now + 301, lookup(&svix)), Err(VerifyFailure::ExpiredTimestamp));
        let zero_whsec = format!("whsec_{}", base64::engine::general_purpose::STANDARD.encode([0u8; 16]));
        assert!(sign_standard(&zero_whsec, "msg_1", now, body).is_err());
        assert_eq!(verify_request(SignatureScheme::Generic, &zero_whsec, body, now, lookup(&svix)), Err(VerifyFailure::InvalidSignature));
        assert!(sign_standard("whsec_!!!", "msg_1", now, body).is_err());
        for (name, value, failure) in [
            ("svix-id", "msg_1".into(), VerifyFailure::MissingTimestamp),
            ("svix-timestamp", now.to_string(), VerifyFailure::InvalidSignature),
            ("svix-signature", std_sig, VerifyFailure::MissingTimestamp),
        ] {
            let partial_svix = HashMap::from([(name, value)]);
            assert_eq!(verify_request(SignatureScheme::Generic, &whsec, body, now, lookup(&partial_svix)), Err(failure), "{name} alone");
        }
        let raw_std_sig = sign_standard(secret, "wh_2", now, body).unwrap();
        let mut std_h = HashMap::new();
        std_h.insert("webhook-id", "wh_2".into());
        std_h.insert("webhook-timestamp", now.to_string());
        std_h.insert("webhook-signature", raw_std_sig);
        assert_eq!(verify_request(SignatureScheme::Generic, secret, body, now, lookup(&std_h)), Ok(Some("wh_2".into())));
        std_h.remove("webhook-timestamp");
        assert_eq!(verify_request(SignatureScheme::Generic, secret, body, now, lookup(&std_h)), Err(VerifyFailure::MissingTimestamp));
        std_h.insert("webhook-timestamp", now.to_string());
        std_h.remove("webhook-id");
        assert_eq!(verify_request(SignatureScheme::Generic, secret, body, now, lookup(&std_h)), Err(VerifyFailure::InvalidSignature));

        let mut gh = HashMap::new();
        gh.insert("x-hub-signature-256", sign_github(secret, body));
        assert_eq!(verify_request(SignatureScheme::Github, secret, body, now, lookup(&gh)), Ok(None));
        assert_eq!(verify_request(SignatureScheme::Generic, secret, body, now, lookup(&gh)), Err(VerifyFailure::SchemeMismatch));
        gh.insert("x-hub-signature-256", sign_linear(secret, body));
        assert_eq!(verify_request(SignatureScheme::Github, secret, body, now, lookup(&gh)), Err(VerifyFailure::InvalidSignature));

        let mut gl = HashMap::new();
        gl.insert("webhook-id", "gl-1".into());
        gl.insert("webhook-timestamp", now.to_string());
        gl.insert("x-gitlab-token", secret.into());
        assert_eq!(verify_request(SignatureScheme::Gitlab, secret, body, now, lookup(&gl)), Ok(None));
        assert_eq!(verify_request(SignatureScheme::Generic, secret, body, now, lookup(&gl)), Err(VerifyFailure::SchemeMismatch));
        gl.insert("x-gitlab-token", "wrong".into());
        assert_eq!(verify_request(SignatureScheme::Gitlab, secret, body, now, lookup(&gl)), Err(VerifyFailure::InvalidSignature));

        let mut lin = HashMap::new();
        lin.insert("linear-signature", sign_linear(secret, body));
        assert_eq!(verify_request(SignatureScheme::Linear, secret, body, now, lookup(&lin)), Ok(None));
        assert_eq!(verify_request(SignatureScheme::Generic, secret, body, now, lookup(&lin)), Err(VerifyFailure::SchemeMismatch));
        lin.insert("linear-signature", "zz".into());
        assert_eq!(verify_request(SignatureScheme::Linear, secret, body, now, lookup(&lin)), Err(VerifyFailure::InvalidSignature));
        lin.insert("linear-signature", "abc".into());
        assert_eq!(verify_request(SignatureScheme::Linear, secret, body, now, lookup(&lin)), Err(VerifyFailure::InvalidSignature));

        let empty = HashMap::new();
        assert_eq!(verify_request(SignatureScheme::Generic, "   ", body, now, lookup(&empty)), Err(VerifyFailure::MissingSecret));
        assert_eq!(verify_request(SignatureScheme::Generic, secret, body, now, lookup(&empty)), Err(VerifyFailure::MissingSignature));
        assert!(!timestamp_fresh("1000.5", 1000, 300));
        assert!(!timestamp_fresh("1000", 1000, -1));
        assert_eq!(SignatureScheme::ALL.map(SignatureScheme::label), ["Generic V2", "GitHub", "GitLab", "Linear"]);
    }

    #[test]
    fn declarative_filters_cover_operators_and_combinators() {
        let payload = serde_json::json!({"ref": "refs/heads/main", "payload": {"labels": ["mercury", "urgent"], "meta": {"owner": "ops"}, "priority": 4}, "items": [{"id": "first"}]});
        let mut headers = HashMap::new();
        headers.insert("x-source", "ci-bot".into());
        let approved_item = WebhookFilter { field: Some("items.0.id".into()), in_values: Some(vec![serde_json::json!("first"), serde_json::json!("second")]), ..Default::default() };
        let filters = vec![
            WebhookFilter { field: Some("ref".into()), equals: Some(serde_json::json!("refs/heads/main")), ..Default::default() },
            WebhookFilter { field: Some("payload.labels".into()), contains: Some(serde_json::json!("mercury")), ..Default::default() },
            WebhookFilter { field: Some("payload.meta".into()), contains: Some(serde_json::json!("owner")), ..Default::default() },
            approved_item.clone(),
            WebhookFilter { field: Some("headers.X-Source".into()), contains: Some(serde_json::json!("ci-")), ..Default::default() },
            WebhookFilter { field: Some("event".into()), not_equals: Some(serde_json::json!("deleted")), ..Default::default() },
            WebhookFilter { field: Some("absent.path".into()), missing: Some(true), ..Default::default() },
            WebhookFilter { all: Some(vec![WebhookFilter { any: Some(vec![
                WebhookFilter { field: Some("payload.priority".into()), equals: Some(serde_json::json!(1)), ..Default::default() },
                WebhookFilter { not: Some(Box::new(WebhookFilter { field: Some("payload.priority".into()), exists: Some(false), ..Default::default() })), ..Default::default() },
            ]), ..Default::default() }]), ..Default::default() },
        ];
        assert!(filters_match(&filters, &payload, "push", lookup(&headers)));
        assert!(!filters_match(&filters, &payload, "deleted", lookup(&headers)));
        let unlisted = serde_json::json!({"items": [{"id": "third"}]});
        assert!(!filters_match(&[approved_item], &unlisted, "push", lookup(&headers)));
        assert_eq!(resolve_filter_field("event_type", &payload, "push", lookup(&headers)), Some(serde_json::json!("push")));
        assert!(!value_contains(&payload["payload"]["labels"], &serde_json::json!("missing")));
        let flat = serde_json::json!({"ref": "refs/heads/main", "count": 42});
        assert!(filters_match(&[
            WebhookFilter { field: Some("payload.ref".into()), equals: Some(serde_json::json!("refs/heads/main")), ..Default::default() },
            WebhookFilter { field: Some("count".into()), contains: Some(serde_json::json!("4")), ..Default::default() },
        ], &flat, "push", lookup(&headers)));
        assert!(!filters_match(&[WebhookFilter { field: Some("ref".into()), equals: Some(serde_json::json!("refs/heads/other")), ..Default::default() }], &payload, "push", lookup(&headers)));
        assert!(!filters_match(&[WebhookFilter { field: Some("ref".into()), ..Default::default() }], &payload, "push", lookup(&headers)));

        // Explicit JSON null predicates survive serialization round-trips distinct from omitted predicates.
        let null_eq: WebhookFilter = serde_json::from_str(r#"{"field":"deleted_at","equals":null}"#).unwrap();
        assert_eq!(null_eq.equals, Some(Value::Null));
        let round_trip: WebhookFilter = serde_json::from_str(&serde_json::to_string(&null_eq).unwrap()).unwrap();
        assert_eq!(round_trip.equals, Some(Value::Null));
        let null_ne: WebhookFilter = serde_json::from_str(r#"{"field":"deleted_at","not_equals":null}"#).unwrap();
        assert_eq!(null_ne.not_equals, Some(Value::Null));
        let active = serde_json::json!({"deleted_at": null});
        let deleted = serde_json::json!({"deleted_at": "2026-01-01"});
        assert!(filters_match(&[round_trip.clone()], &active, "push", lookup(&headers)));
        assert!(!filters_match(&[round_trip], &deleted, "push", lookup(&headers)));
        assert!(!filters_match(&[null_ne.clone()], &active, "push", lookup(&headers)));
        assert!(filters_match(&[null_ne], &deleted, "push", lookup(&headers)));
    }
    #[test]
    fn concurrent_subscription_creates_preserve_all_rows() {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
        let threads: Vec<_> = (0..8).map(|i| {
            let library = library.clone(); let barrier = barrier.clone();
            std::thread::spawn(move || { barrier.wait(); library.create_webhook(Webhook { name: format!("hook-{i}"), ..Default::default() }).unwrap(); })
        }).collect();
        for thread in threads { thread.join().unwrap(); }
        assert_eq!(library.webhooks().unwrap().len(), 8);
    }

}
