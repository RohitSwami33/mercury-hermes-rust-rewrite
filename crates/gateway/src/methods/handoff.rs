//! Durable handoff queue (`handoff.request` / `handoff.state` / `handoff.fail`).
//!
//! A request persists one record per (session, platform) under the profile
//! root at `handoffs/queue.json`, guarded by an fs2 lock and written through
//! an atomic `NamedTempFile` replace, mirroring the worker registry store.
//! The record state is the published contract vocabulary: `pending` (queued,
//! not yet claimed by a watcher), `running` (claimed), `completed`
//! (delivered), or `failed`.
//!
//! Delivery honesty: when the platform has a configured home destination
//! route, the request stages the session context into the messaging outbox
//! through the same `manual_notification` path `messaging.send` uses. That
//! call returning only proves the delivery intent was queued in the outbox;
//! the adapter send happens asynchronously, so it cannot prove the platform
//! accepted the message. The record therefore stays `pending` here and is
//! never marked `completed` by this code. `handoff.fail` is the watcher-side
//! CAS that settles a still-unclaimed record as `failed` when the client
//! poll times out; it refuses records that are already terminal or claimed.
use super::*;
use std::io::Write as _;

const HANDOFF_PENDING: &str = "pending";
const HANDOFF_RUNNING: &str = "running";
const HANDOFF_COMPLETED: &str = "completed";
const HANDOFF_FAILED: &str = "failed";

/// Largest transcript body staged into the messaging outbox for a handoff.
/// The outbox notification itself caps at the messaging text bound; the
/// handoff keeps a smaller tail so a long session does not flood the
/// platform home channel.
const HANDOFF_TEXT_MAX_BYTES: usize = 16 * 1024;

#[derive(Clone, Serialize, Deserialize)]
struct HandoffRecord {
    session_id: String,
    platform: String,
    state: String,
    #[serde(default)]
    error: String,
    /// Display name of the configured home destination. No messaging store
    /// records a display name for a home route (only the route id and its
    /// room), so this stays empty until a real name is configured.
    #[serde(default)]
    home_name: String,
    created_at: i64,
    updated_at: i64,
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct HandoffFile {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    records: Vec<HandoffRecord>,
}

impl HandoffFile {
    /// The newest record for a session (records are kept in queue order;
    /// a re-queued terminal record moves to the back).
    fn latest(&self, session_id: &str) -> Option<&HandoffRecord> {
        self.records.iter().rev().find(|record| record.session_id == session_id)
    }
}

struct HandoffQueue {
    root: PathBuf,
}

impl HandoffQueue {
    fn new(root: PathBuf) -> Self {
        Self { root }
    }

    fn dir(&self) -> PathBuf {
        self.root.join("handoffs")
    }

    fn data_path(&self) -> PathBuf {
        self.dir().join("queue.json")
    }

    /// Run `f` over the queue file under its exclusive fs2 lock. Mutating
    /// calls (write=true) persist the file only when `f` succeeds.
    fn locked<T>(
        &self,
        write: bool,
        f: impl FnOnce(&mut HandoffFile) -> Result<T, RpcError>,
    ) -> Result<T, RpcError> {
        use fs2::FileExt;
        let dir = self.dir();
        std::fs::create_dir_all(&dir).map_err(RpcError::internal)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
        }
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join("queue.json.lock"))
            .map_err(RpcError::internal)?;
        lock.lock_exclusive().map_err(RpcError::internal)?;
        let result = self.load().and_then(|mut file| {
            let value = f(&mut file)?;
            if write {
                self.save(&file)?;
            }
            Ok(value)
        });
        let _ = lock.unlock();
        result
    }

    fn load(&self) -> Result<HandoffFile, RpcError> {
        match std::fs::read_to_string(self.data_path()) {
            Ok(raw) if raw.trim().is_empty() => {
                Err(RpcError::internal("Handoff queue file is empty"))
            }
            Ok(raw) => {
                let file: HandoffFile = serde_json::from_str(&raw).map_err(RpcError::internal)?;
                if file.version > 1 {
                    return Err(RpcError::internal(format!(
                        "Handoff queue format {} is newer than this build supports",
                        file.version
                    )));
                }
                Ok(file)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Ok(HandoffFile::default())
            }
            Err(error) => Err(RpcError::internal(error)),
        }
    }

    fn save(&self, file: &HandoffFile) -> Result<(), RpcError> {
        let dir = self.dir();
        let mut stored = file.clone();
        stored.version = 1;
        let mut temp = tempfile::NamedTempFile::new_in(&dir).map_err(RpcError::internal)?;
        serde_json::to_writer_pretty(&mut temp, &stored).map_err(RpcError::internal)?;
        temp.write_all(b"\n").map_err(RpcError::internal)?;
        temp.as_file().sync_all().map_err(RpcError::internal)?;
        temp.persist(self.data_path())
            .map_err(|error| RpcError::internal(error.error.to_string()))?;
        #[cfg(unix)]
        {
            let _ = std::fs::File::open(&dir).map(|dir| dir.sync_all());
        }
        Ok(())
    }

    /// Enqueue a handoff. An unclaimed or claimed record for the same
    /// session and platform is returned unchanged (the request is
    /// idempotent while queued); a terminal record is replaced by a fresh
    /// pending one at the back of the queue.
    fn enqueue(
        &self,
        session_id: &str,
        platform: &str,
        now: i64,
    ) -> Result<(HandoffRecord, bool), RpcError> {
        self.locked(true, |file| {
            if let Some(existing) = file.records.iter().find(|record| {
                record.session_id == session_id
                    && record.platform == platform
                    && matches!(record.state.as_str(), HANDOFF_PENDING | HANDOFF_RUNNING)
            }) {
                return Ok((existing.clone(), false));
            }
            file.records.retain(|record| {
                !(record.session_id == session_id
                    && record.platform == platform
                    && matches!(
                        record.state.as_str(),
                        HANDOFF_FAILED | HANDOFF_COMPLETED
                    ))
            });
            let record = HandoffRecord {
                session_id: session_id.to_owned(),
                platform: platform.to_owned(),
                state: HANDOFF_PENDING.to_owned(),
                error: String::new(),
                home_name: String::new(),
                created_at: now,
                updated_at: now,
            };
            file.records.push(record.clone());
            Ok((record, true))
        })
    }

    fn latest(&self, session_id: &str) -> Result<Option<HandoffRecord>, RpcError> {
        self.locked(false, |file| Ok(file.latest(session_id).cloned()))
    }

    /// CAS a still-pending record to `failed`. Claimed (`running`) and
    /// terminal records refuse: the returned state is what the record is
    /// now, and nothing is written.
    fn fail(
        &self,
        session_id: &str,
        error: &str,
        now: i64,
    ) -> Result<(bool, String), RpcError> {
        self.locked(true, |file| {
            let Some(record) = file.latest(session_id).cloned() else {
                return Ok((false, String::new()));
            };
            if record.state != HANDOFF_PENDING {
                return Ok((false, record.state));
            }
            let stored = file
                .records
                .iter_mut()
                .rev()
                .find(|candidate| candidate.session_id == session_id)
                .expect("latest record exists");
            stored.state = HANDOFF_FAILED.to_owned();
            stored.error = error.to_owned();
            stored.updated_at = now;
            Ok((true, HANDOFF_FAILED.to_owned()))
        })
    }
}

fn handoff_queue(root: &Path) -> HandoffQueue {
    HandoffQueue::new(root.to_path_buf())
}

fn handoff_session_id(params: &Value) -> Result<String, RpcError> {
    let id = optional_string(params, "session_id")?
        .or(optional_string(params, "session_key")?)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| RpcError::invalid("session_id is required"))?;
    Ok(id.to_owned())
}

fn handoff_platform(params: &Value) -> Result<String, RpcError> {
    let platform = required_string(params, "platform")?.trim();
    if platform.is_empty() || platform.len() > 128 || platform.chars().any(char::is_control) {
        return Err(RpcError::invalid("platform is required"));
    }
    Ok(platform.to_owned())
}

fn handoff_reject_unknown(params: &Value, allowed: &[&str]) -> Result<(), RpcError> {
    let object = params
        .as_object()
        .ok_or_else(|| RpcError::invalid("params must be an object"))?;
    if let Some(key) = object.keys().find(|key| !allowed.contains(&key.as_str())) {
        return Err(RpcError::invalid(format!("Unknown handoff parameter {key}")));
    }
    Ok(())
}

/// The session context staged to the platform home channel: the header plus
/// user and assistant text, tail-capped. `None` when the session has no
/// readable conversation content to hand off.
pub(super) fn handoff_transcript_text(
    session_id: &str,
    platform: &str,
    turns: &[mercury_engine::Turn],
) -> Option<String> {
    let mut lines: Vec<String> = Vec::new();
    for turn in turns {
        if !turn.prompt.trim().is_empty() {
            lines.push(format!("User: {}", turn.prompt.trim()));
        }
        for entry in &turn.entries {
            match entry {
                Entry::User { text } if !text.trim().is_empty() => {
                    lines.push(format!("User: {}", text.trim()));
                }
                Entry::Assistant { text, .. } if !text.trim().is_empty() => {
                    lines.push(format!("Assistant: {}", text.trim()));
                }
                _ => {}
            }
        }
    }
    if lines.is_empty() {
        return None;
    }
    let mut body = lines.join("\n\n");
    if body.len() > HANDOFF_TEXT_MAX_BYTES {
        let cut = body.len() - HANDOFF_TEXT_MAX_BYTES;
        let cut = body
            .char_indices()
            .map(|(index, _)| index)
            .find(|index| *index >= cut)
            .unwrap_or(body.len());
        body = format!("[earlier conversation omitted]\n\n{}", &body[cut..]);
    }
    Some(format!(
        "Handoff of session {session_id} to {platform}:\n\n{body}"
    ))
}

/// A bounded, id-safe producer identity for the outbox notification, so a
/// repeated handoff for the same session reuses one delivery intent.
fn handoff_request_id(session_id: &str, platform: &str) -> String {
    let clean = |value: &str| -> String {
        value
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                    c
                } else {
                    '-'
                }
            })
            .collect()
    };
    let joined = format!("handoff-{}-{}", clean(session_id), clean(platform));
    joined.chars().take(480).collect()
}

impl Shared {
    fn queue(&self) -> HandoffQueue {
        handoff_queue(&self.library.root().to_path_buf())
    }

    /// Stage the session context into the messaging outbox when the
    /// platform has a configured home destination route. Enqueueing proves
    /// only that the outbox accepted the intent; the record stays
    /// `pending` because no platform send has been proven here.
    async fn handoff_stage_delivery(&self, session_id: &str, platform: &str) {
        let Some(route) = self
            .messaging
            .home_route_for_platform(platform)
            .ok()
            .flatten()
        else {
            return;
        };
        let turns = match self.sessions.lock().await.get(session_id).cloned() {
            Some(session) => lock(&session.view).history.turns.clone(),
            None => {
                let library = self.library.clone();
                let sid = session_id.to_owned();
                match blocking(move || -> Result<Option<Vec<mercury_engine::Turn>>> {
                    let Ok(dir) = library.session_dir(&sid) else {
                        return Ok(None);
                    };
                    Ok(Some(read_history(&dir)?.turns))
                })
                .await
                {
                    Ok(Some(turns)) => turns,
                    _ => return,
                }
            }
        };
        let Some(text) = handoff_transcript_text(session_id, platform, &turns) else {
            return;
        };
        let request = handoff_request_id(session_id, platform);
        let _ = self.messaging.manual_notification(&route, &request, text);
    }

    pub(super) async fn handoff_request(&self, params: &Value) -> RpcResult {
        handoff_reject_unknown(
            params,
            &["session_id", "session_key", "platform", "profile", "profile_id"],
        )?;
        let _profile = optional_string(params, "profile")?;
        let session_id = handoff_session_id(params)?;
        let platform = handoff_platform(params)?;
        let now = chrono::Utc::now().timestamp();
        let (record, fresh) = self.queue().enqueue(&session_id, &platform, now)?;
        if fresh {
            self.handoff_stage_delivery(&session_id, &platform).await;
        }
        Ok(json!({
            "queued": true,
            "session_key": record.session_id,
            "platform": record.platform,
            "home_name": record.home_name,
        }))
    }

    pub(super) async fn handoff_state(&self, params: &Value) -> RpcResult {
        handoff_reject_unknown(
            params,
            &["session_id", "session_key", "profile", "profile_id"],
        )?;
        let _profile = optional_string(params, "profile")?;
        let session_id = handoff_session_id(params)?;
        match self.queue().latest(&session_id)? {
            Some(record) => Ok(json!({
                "state": record.state,
                "platform": record.platform,
                "error": record.error,
            })),
            None => Ok(json!({"state": "", "platform": "", "error": ""})),
        }
    }

    pub(super) async fn handoff_fail(&self, params: &Value) -> RpcResult {
        handoff_reject_unknown(
            params,
            &["session_id", "session_key", "profile", "profile_id", "error"],
        )?;
        let _profile = optional_string(params, "profile")?;
        let session_id = handoff_session_id(params)?;
        let error = optional_string(params, "error")?
            .map(str::trim)
            .unwrap_or("")
            .to_owned();
        let now = chrono::Utc::now().timestamp();
        let (failed, state) = self.queue().fail(&session_id, &error, now)?;
        Ok(json!({"failed": failed, "state": state}))
    }
}
