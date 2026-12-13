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
//! never marked `completed` by this code. `queued: true` is answered only
//! when that staging actually happened (or an earlier attempt already
//! staged this record); a staging failure — no home route, an unreadable
//! session context, or a refused outbox enqueue — settles the record as
//! `failed` with the staging error stored on it and answers
//! `queued: false`. `handoff.fail` is the watcher-side CAS that settles a
//! still-unclaimed record as `failed` when the client poll times out; it
//! refuses records that are already terminal or claimed.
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

/// Stored error text (watcher `handoff.fail` errors and staging errors)
/// is bounded and control-free, like the platform validation below.
const HANDOFF_ERROR_MAX_CHARS: usize = 512;
const HANDOFF_SESSION_ID_MAX_BYTES: usize = 1024;

/// Strip control characters and cap stored error text at
/// `HANDOFF_ERROR_MAX_CHARS` characters.
fn bounded_handoff_text(raw: &str) -> String {
    let bounded: String = raw
        .chars()
        .filter(|character| !character.is_control())
        .take(HANDOFF_ERROR_MAX_CHARS)
        .collect();
    bounded.trim().to_owned()
}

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
    /// Whether this record's context was staged into the messaging
    /// outbox. A pending record with this unset (a crash between persist
    /// and staging, or a queue written by an older build) retries
    /// staging on the next request instead of claiming `queued`.
    #[serde(default)]
    staged: bool,
    #[serde(default)]
    staged_at: Option<i64>,
    /// The last staging failure, bounded. On a staging settle the same
    /// text is also stored in `error`, where `handoff.state` surfaces it.
    #[serde(default)]
    staging_error: String,
    /// Per-(session, platform) generation, starting at 1. Together with
    /// `created_at` it distinguishes this record's outbox delivery
    /// intent from earlier, already-settled intents for the same pair.
    #[serde(default)]
    generation: u64,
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
    /// The newest record for a session, restricted to one platform when
    /// `platform` is given (records are kept in queue order; a re-queued
    /// terminal record moves to the back). No platform means the newest
    /// record for the session, the pre-existing session-only reading.
    fn latest(&self, session_id: &str, platform: Option<&str>) -> Option<&HandoffRecord> {
        self.records.iter().rev().find(|record| {
            record.session_id == session_id
                && platform.is_none_or(|wanted| record.platform == wanted)
        })
    }
}

/// Whether the record identified by (`created_at`, `generation`) may still
/// be staged: it must be the newest record for its pair, still `pending`,
/// and not already staged. A watcher `handoff.fail` (or a re-queue that
/// replaced it) therefore aborts a staging attempt that re-checks this
/// immediately before the outbox enqueue.
fn handoff_stageable(
    file: &HandoffFile,
    session_id: &str,
    platform: &str,
    created_at: i64,
    generation: u64,
) -> bool {
    file.latest(session_id, Some(platform)).is_some_and(|record| {
        record.created_at == created_at
            && record.generation == generation
            && record.state == HANDOFF_PENDING
            && !record.staged
    })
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
            Ok(raw) if raw.trim().is_empty() => Ok(HandoffFile::default()),
            Ok(raw) => {
                let mut file: HandoffFile =
                    serde_json::from_str(&raw).map_err(RpcError::internal)?;
                if file.version > 1 {
                    return Err(RpcError::internal(format!(
                        "Handoff queue format {} is newer than this build supports",
                        file.version
                    )));
                }
                // Terminal history is retained (newest-record reads pick
                // the latest generation); only records in a state this
                // build does not recognise are pruned, so corrupt or
                // foreign rows cannot shadow the recognised queue.
                file.records.retain(|record| {
                    matches!(
                        record.state.as_str(),
                        HANDOFF_PENDING | HANDOFF_RUNNING | HANDOFF_COMPLETED | HANDOFF_FAILED
                    )
                });
                // Platforms are stored lowercased; normalise rows an
                // older build wrote with their original case.
                for record in &mut file.records {
                    record.platform = record.platform.trim().to_lowercase();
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
    /// idempotent while queued); a terminal record is kept as history
    /// and a fresh pending one is appended at the back of the queue.
    fn enqueue(
        &self,
        session_id: &str,
        platform: &str,
        now: i64,
    ) -> Result<(HandoffRecord, bool), RpcError> {
        self.locked(true, |file| {
            if let Some(existing) = file.records.iter().rev().find(|record| {
                record.session_id == session_id
                    && record.platform == platform
                    && matches!(record.state.as_str(), HANDOFF_PENDING | HANDOFF_RUNNING)
            }) {
                return Ok((existing.clone(), false));
            }
            let generation = file
                .records
                .iter()
                .filter(|record| {
                    record.session_id == session_id && record.platform == platform
                })
                .count() as u64
                + 1;
            let record = HandoffRecord {
                session_id: session_id.to_owned(),
                platform: platform.to_owned(),
                state: HANDOFF_PENDING.to_owned(),
                error: String::new(),
                home_name: String::new(),
                staged: false,
                staged_at: None,
                staging_error: String::new(),
                generation,
                created_at: now,
                updated_at: now,
            };
            file.records.push(record.clone());
            Ok((record, true))
        })
    }

    fn latest(
        &self,
        session_id: &str,
        platform: Option<&str>,
    ) -> Result<Option<HandoffRecord>, RpcError> {
        self.locked(false, |file| Ok(file.latest(session_id, platform).cloned()))
    }

    /// CAS a still-pending record to `failed`, optionally restricted to
    /// one platform. Claimed (`running`) and terminal records refuse:
    /// the returned state is what the record is now, and nothing is
    /// written. The stored error is the bounded, control-free text.
    fn fail(
        &self,
        session_id: &str,
        platform: Option<&str>,
        error: &str,
        now: i64,
    ) -> Result<(bool, String), RpcError> {
        self.locked(true, |file| {
            let Some(record) = file.latest(session_id, platform).cloned() else {
                return Ok((false, String::new()));
            };
            if record.state != HANDOFF_PENDING {
                return Ok((false, record.state));
            }
            let stored = file
                .records
                .iter_mut()
                .rev()
                .find(|candidate| {
                    candidate.session_id == session_id
                        && platform.is_none_or(|wanted| candidate.platform == wanted)
                })
                .expect("latest record exists");
            stored.state = HANDOFF_FAILED.to_owned();
            stored.error = bounded_handoff_text(error);
            stored.updated_at = now;
            Ok((true, HANDOFF_FAILED.to_owned()))
        })
    }

    /// Settle a record whose staging attempt failed, when it is still
    /// the pending generation that was staged. The bounded staging error
    /// lands in both `staging_error` and `error`, where `handoff.state`
    /// surfaces it. A record a watcher already failed (or a newer
    /// generation) keeps its own state and error; returns whether this
    /// call performed the settle.
    fn settle_staging_failed(
        &self,
        session_id: &str,
        platform: &str,
        created_at: i64,
        generation: u64,
        staging_error: &str,
        now: i64,
    ) -> Result<bool, RpcError> {
        self.locked(true, |file| {
            let Some(stored) = file.latest(session_id, Some(platform)) else {
                return Ok(false);
            };
            if stored.created_at != created_at
                || stored.generation != generation
                || stored.state != HANDOFF_PENDING
            {
                return Ok(false);
            }
            let bounded = bounded_handoff_text(staging_error);
            let stored = file
                .records
                .iter_mut()
                .rev()
                .find(|candidate| {
                    candidate.session_id == session_id && candidate.platform == platform
                })
                .expect("latest record exists");
            stored.state = HANDOFF_FAILED.to_owned();
            stored.error = bounded.clone();
            stored.staging_error = bounded;
            stored.updated_at = now;
            Ok(true)
        })
    }
}

fn handoff_queue(root: &Path) -> HandoffQueue {
    HandoffQueue::new(root.to_path_buf())
}

/// The addressed session name (an id or an exact title, resolved by
/// the caller through the library resolver). `session_id` wins over
/// `session_key`, matching `session_address`; carrying both names for
/// different chats refuses rather than resolving by precedence, and an
/// overlong name refuses before any lookup.
fn handoff_session_target(params: &Value) -> Result<String, RpcError> {
    let by_id = optional_string(params, "session_id")?
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let by_key = optional_string(params, "session_key")?
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let target = match (by_id, by_key) {
        (Some(id), Some(key)) if id != key => {
            return Err(RpcError::invalid(
                "session_id and session_key disagree; name one session",
            ));
        }
        (Some(id), _) => id,
        (_, Some(key)) => key,
        _ => return Err(RpcError::invalid("session_id is required")),
    };
    if target.len() > HANDOFF_SESSION_ID_MAX_BYTES {
        return Err(RpcError::invalid("session_id is too long"));
    }
    Ok(target.to_owned())
}

/// One platform name, trimmed and lowercased once, so every verb (and
/// the home-route lookup, which is case-insensitive) agrees on the
/// stored spelling.
fn handoff_platform_value(raw: &str) -> Result<String, RpcError> {
    let platform = raw.trim();
    if platform.is_empty() || platform.len() > 128 || platform.chars().any(char::is_control) {
        return Err(RpcError::invalid("platform is required"));
    }
    Ok(platform.to_lowercase())
}

fn handoff_platform(params: &Value) -> Result<String, RpcError> {
    handoff_platform_value(required_string(params, "platform")?)
}

fn handoff_optional_platform(params: &Value) -> Result<Option<String>, RpcError> {
    match optional_string(params, "platform")? {
        None => Ok(None),
        Some(platform) => handoff_platform_value(platform).map(Some),
    }
}

/// The same private-local re-check `image.generate` applies: handoff
/// verbs move a session's context to an external platform, so a scoped
/// grant, a member, or a non-local peer refuses in the handler itself,
/// behind the dispatch gate.
fn handoff_require_private(peer: &Peer) -> Result<(), RpcError> {
    if peer.grant().is_some() || peer.member.is_some() || !peer.local_native {
        return Err(RpcError::new(
            4403,
            "permission_denied",
            "This needs the private profile client",
        ));
    }
    Ok(())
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
/// user and assistant text, tail-capped with the header counted inside
/// the cap. Lines are accumulated newest-first until the cap is reached
/// (a single oversize newest line keeps its own tail), so assembly never
/// materialises the whole conversation just to slice it. `None` when the
/// session has no readable conversation content to hand off.
pub(super) fn handoff_transcript_text(
    session_id: &str,
    platform: &str,
    turns: &[mercury_engine::Turn],
) -> Option<String> {
    let header = format!("Handoff of session {session_id} to {platform}:\n\n");
    let omitted = "[earlier conversation omitted]\n\n";
    // Reserve the header and the omission marker up front; a transcript
    // that fits whole simply does not use the marker.
    let mut used = header.len() + omitted.len();
    let mut tail: Vec<String> = Vec::new();
    let mut truncated = false;
    'collect: for turn in turns.iter().rev() {
        // Newest-first within the turn: entries reversed, then the
        // turn prompt, whose forward position precedes its entries.
        let mut turn_lines: Vec<String> = Vec::new();
        for entry in turn.entries.iter().rev() {
            match entry {
                Entry::User { text } if !text.trim().is_empty() => {
                    turn_lines.push(format!("User: {}", text.trim()));
                }
                Entry::Assistant { text, .. } if !text.trim().is_empty() => {
                    turn_lines.push(format!("Assistant: {}", text.trim()));
                }
                _ => {}
            }
        }
        if !turn.prompt.trim().is_empty() {
            turn_lines.push(format!("User: {}", turn.prompt.trim()));
        }
        for line in turn_lines {
            let separator = if tail.is_empty() { 0 } else { 2 };
            if used + separator + line.len() <= HANDOFF_TEXT_MAX_BYTES {
                used += separator + line.len();
                tail.push(line);
            } else if used + separator < HANDOFF_TEXT_MAX_BYTES {
                let available = HANDOFF_TEXT_MAX_BYTES - used - separator;
                let cut = line.len() - available;
                let cut = line
                    .char_indices()
                    .map(|(index, _)| index)
                    .find(|index| *index >= cut)
                    .unwrap_or(line.len());
                if cut < line.len() {
                    tail.push(line[cut..].to_owned());
                }
                truncated = true;
                break 'collect;
            } else {
                truncated = true;
                break 'collect;
            }
        }
    }
    if tail.is_empty() {
        return None;
    }
    tail.reverse();
    let body = tail.join("\n\n");
    if truncated {
        Some(format!("{header}{omitted}{body}"))
    } else {
        Some(format!("{header}{body}"))
    }
}

/// A bounded, id-safe producer identity for the outbox notification.
/// The record's `created_at` and per-pair `generation` are part of it,
/// so a re-queued (session, platform) stages under a fresh delivery
/// intent instead of colliding with the settled generation's outbox
/// intent, while retries of one generation reuse that generation's.
fn handoff_request_id(
    session_id: &str,
    platform: &str,
    created_at: i64,
    generation: u64,
) -> String {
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
    let joined = format!(
        "handoff-{}-{}-{created_at}-{generation}",
        clean(session_id),
        clean(platform)
    );
    joined.chars().take(480).collect()
}

/// Outcome of one staging attempt. `Staged` proves only that the
/// outbox accepted the intent (the record stays `pending`, delivery
/// unproven). `Aborted` means the record was failed or replaced while
/// staging was in flight, so nothing was enqueued for it. `Failed`
/// carries the bounded staging error to settle onto the record.
enum HandoffStageOutcome {
    Staged,
    Aborted,
    Failed(String),
}

/// Enqueue one record's context into the messaging outbox, re-checking
/// under the queue lock immediately before the enqueue that the record
/// is still the pending, unstaged generation being staged. A watcher
/// `handoff.fail` that landed first (or a re-queue) aborts the attempt
/// instead of delivering a record that is already settled.
fn handoff_stage_into_outbox(
    queue: &HandoffQueue,
    messaging: &crate::messaging::Host,
    record: &HandoffRecord,
    route: &str,
    text: String,
    now: i64,
) -> Result<HandoffStageOutcome, RpcError> {
    let request_id = handoff_request_id(
        &record.session_id,
        &record.platform,
        record.created_at,
        record.generation,
    );
    queue.locked(true, |file| {
        if !handoff_stageable(
            file,
            &record.session_id,
            &record.platform,
            record.created_at,
            record.generation,
        ) {
            // Already staged by a concurrent retry counts as staged;
            // failed or replaced underneath us aborts.
            let already_staged = file
                .latest(&record.session_id, Some(&record.platform))
                .is_some_and(|current| {
                    current.created_at == record.created_at
                        && current.generation == record.generation
                        && current.staged
                });
            return Ok(if already_staged {
                HandoffStageOutcome::Staged
            } else {
                HandoffStageOutcome::Aborted
            });
        }
        match messaging.manual_notification(route, &request_id, text) {
            Ok(_) => {
                let stored = file
                    .records
                    .iter_mut()
                    .rev()
                    .find(|candidate| {
                        candidate.session_id == record.session_id
                            && candidate.platform == record.platform
                    })
                    .expect("stageable record exists");
                stored.staged = true;
                stored.staged_at = Some(now);
                stored.staging_error.clear();
                stored.updated_at = now;
                Ok(HandoffStageOutcome::Staged)
            }
            Err(error) => {
                let bounded =
                    bounded_handoff_text(&format!("messaging outbox staging failed: {error}"));
                let stored = file
                    .records
                    .iter_mut()
                    .rev()
                    .find(|candidate| {
                        candidate.session_id == record.session_id
                            && candidate.platform == record.platform
                    })
                    .expect("stageable record exists");
                stored.staging_error = bounded.clone();
                stored.updated_at = now;
                Ok(HandoffStageOutcome::Failed(bounded))
            }
        }
    })
}

impl Shared {
    fn queue(&self) -> HandoffQueue {
        handoff_queue(&self.library.root().to_path_buf())
    }

    /// Resolve the addressed session name to a stored session id: a
    /// live session exact match first, then the library resolver (an
    /// exact id or an exact title), like the stored-session verbs. An
    /// unknown name is a typed `not_found`, never a fabricated record.
    async fn handoff_resolve_session(&self, target: &str) -> Result<String, RpcError> {
        if let Some(session) = self.sessions.lock().await.get(target).cloned() {
            return Ok(lock(&session.summary).id.clone());
        }
        let library = self.library.clone();
        let target = target.to_owned();
        blocking(move || {
            let sessions = library.authority_sessions()?;
            if sessions.iter().any(|session| session.id == target) {
                return Ok(Some(target));
            }
            let mut titled = sessions.into_iter().filter(|session| session.title == target);
            let pick = titled
                .clone()
                .find(|session| !session.archived)
                .or_else(|| titled.next());
            Ok(pick.map(|session| session.id))
        })
        .await?
        .ok_or_else(|| RpcError::new(4004, "not_found", "session not found"))
    }

    /// Stage one record's session context into the messaging outbox
    /// when the platform has a configured home destination route.
    /// Every failure to stage — no home route, a home-route lookup
    /// error, an unreadable or empty session context, a refused
    /// outbox enqueue — is reported as `Failed` with bounded text for
    /// the caller to settle onto the record, never discarded.
    /// Enqueueing proves only that the outbox accepted the intent; the
    /// record stays `pending` because no platform send has been
    /// proven here.
    async fn handoff_stage_delivery(
        &self,
        record: &HandoffRecord,
    ) -> Result<HandoffStageOutcome, RpcError> {
        let route = match self.messaging.home_route_for_platform(&record.platform) {
            Ok(Some(route)) => route,
            Ok(None) => {
                return Ok(HandoffStageOutcome::Failed(format!(
                    "no home destination is configured for platform {}",
                    record.platform
                )));
            }
            Err(error) => {
                return Ok(HandoffStageOutcome::Failed(bounded_handoff_text(
                    &format!("home destination lookup failed: {error}"),
                )));
            }
        };
        let turns = match self.sessions.lock().await.get(&record.session_id).cloned() {
            Some(session) => lock(&session.view).history.turns.clone(),
            None => {
                let library = self.library.clone();
                let sid = record.session_id.clone();
                match blocking(move || -> Result<Option<Vec<mercury_engine::Turn>>> {
                    let Ok(dir) = library.session_dir(&sid) else {
                        return Ok(None);
                    };
                    Ok(Some(read_history(&dir)?.turns))
                })
                .await
                {
                    Ok(Some(turns)) => turns,
                    _ => {
                        return Ok(HandoffStageOutcome::Failed(
                            "session context could not be read".to_owned(),
                        ));
                    }
                }
            }
        };
        let Some(text) =
            handoff_transcript_text(&record.session_id, &record.platform, &turns)
        else {
            return Ok(HandoffStageOutcome::Failed(
                "session has no conversation content to hand off".to_owned(),
            ));
        };
        let now = chrono::Utc::now().timestamp();
        handoff_stage_into_outbox(&self.queue(), &self.messaging, record, &route, text, now)
    }

    pub(super) async fn handoff_request(&self, params: &Value, peer: &Peer) -> RpcResult {
        handoff_require_private(peer)?;
        handoff_reject_unknown(
            params,
            &["session_id", "session_key", "platform", "profile", "profile_id"],
        )?;
        let _profile = optional_string(params, "profile")?;
        let target = handoff_session_target(params)?;
        let platform = handoff_platform(params)?;
        let session_id = self.handoff_resolve_session(&target).await?;
        let now = chrono::Utc::now().timestamp();
        let (record, _fresh) = self.queue().enqueue(&session_id, &platform, now)?;
        // `queued` claims staging, not delivery: only a record an
        // earlier attempt already staged is queued. A claimed but
        // unstaged record (watcher won the race before staging
        // landed) is not queued either. A fresh record, and a pending
        // record whose staging never landed (crash between persist
        // and staging), (re)attempt staging now; failure settles the
        // record failed with the staging error, and an abort (watcher
        // fail or re-queue won the race) keeps that newer state.
        let queued = if record.staged {
            true
        } else if record.state == HANDOFF_PENDING {
            match self.handoff_stage_delivery(&record).await? {
                HandoffStageOutcome::Staged => true,
                HandoffStageOutcome::Aborted => false,
                HandoffStageOutcome::Failed(error) => {
                    let settled_at = chrono::Utc::now().timestamp();
                    self.queue().settle_staging_failed(
                        &record.session_id,
                        &record.platform,
                        record.created_at,
                        record.generation,
                        &error,
                        settled_at,
                    )?;
                    false
                }
            }
        } else {
            false
        };
        Ok(json!({
            "queued": queued,
            "session_key": record.session_id,
            "platform": record.platform,
            "home_name": record.home_name,
        }))
    }

    pub(super) async fn handoff_state(&self, params: &Value, peer: &Peer) -> RpcResult {
        handoff_require_private(peer)?;
        handoff_reject_unknown(
            params,
            &["session_id", "session_key", "platform", "profile", "profile_id"],
        )?;
        let _profile = optional_string(params, "profile")?;
        let target = handoff_session_target(params)?;
        let platform = handoff_optional_platform(params)?;
        let session_id = self.handoff_resolve_session(&target).await?;
        match self.queue().latest(&session_id, platform.as_deref())? {
            Some(record) => Ok(json!({
                "state": record.state,
                "platform": record.platform,
                "error": record.error,
            })),
            None => Ok(json!({"state": "", "platform": "", "error": ""})),
        }
    }

    pub(super) async fn handoff_fail(&self, params: &Value, peer: &Peer) -> RpcResult {
        handoff_require_private(peer)?;
        handoff_reject_unknown(
            params,
            &["session_id", "session_key", "platform", "profile", "profile_id", "error"],
        )?;
        let _profile = optional_string(params, "profile")?;
        let target = handoff_session_target(params)?;
        let platform = handoff_optional_platform(params)?;
        let error = bounded_handoff_text(optional_string(params, "error")?.unwrap_or(""));
        let session_id = self.handoff_resolve_session(&target).await?;
        let now = chrono::Utc::now().timestamp();
        let (failed, state) =
            self.queue().fail(&session_id, platform.as_deref(), &error, now)?;
        Ok(json!({"failed": failed, "state": state}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_text_strips_controls_and_caps() {
        assert_eq!(bounded_handoff_text("a\u{1}b\u{7}c"), "abc");
        let capped = bounded_handoff_text(&"x".repeat(600));
        assert_eq!(capped.chars().count(), HANDOFF_ERROR_MAX_CHARS);
        assert_eq!(bounded_handoff_text("  padded  "), "padded");
    }

    #[test]
    fn staging_settle_retry_and_requeue_generations() {
        let dir = tempfile::tempdir().unwrap();
        let queue = HandoffQueue::new(dir.path().to_path_buf());
        let (record, fresh) = queue.enqueue("s1", "telegram", 100).unwrap();
        assert!(fresh);
        assert_eq!(record.generation, 1);
        assert!(!record.staged);
        let file = queue.load().unwrap();
        assert!(handoff_stageable(&file, "s1", "telegram", 100, 1));

        // Repeat while pending and unstaged returns the same record so
        // the caller retries staging for this generation.
        let (again, fresh) = queue.enqueue("s1", "telegram", 101).unwrap();
        assert!(!fresh);
        assert_eq!(again.created_at, 100);

        // A staging failure settles this generation failed with the
        // bounded error visible in both error fields; a second settle
        // cannot overwrite a terminal record.
        assert!(queue
            .settle_staging_failed("s1", "telegram", 100, 1, "no home\u{1} route", 102)
            .unwrap());
        assert!(!queue
            .settle_staging_failed("s1", "telegram", 100, 1, "later", 103)
            .unwrap());
        let settled = queue.latest("s1", Some("telegram")).unwrap().unwrap();
        assert_eq!(settled.state, HANDOFF_FAILED);
        assert_eq!(settled.error, "no home route");
        assert_eq!(settled.staging_error, "no home route");
        assert!(!handoff_stageable(
            &queue.load().unwrap(),
            "s1",
            "telegram",
            100,
            1
        ));

        // Re-queue keeps the terminal record as history, appends the
        // next generation, and the outbox intent changes with it.
        let (requeued, fresh) = queue.enqueue("s1", "telegram", 200).unwrap();
        assert!(fresh);
        assert_eq!(requeued.generation, 2);
        assert_eq!(queue.load().unwrap().records.len(), 2);
        assert_ne!(
            handoff_request_id("s1", "telegram", 100, 1),
            handoff_request_id("s1", "telegram", 200, 2)
        );
        assert_eq!(
            handoff_request_id("s1", "telegram", 200, 2),
            "handoff-s1-telegram-200-2"
        );
        // The settled generation is no longer stageable; the new one is.
        let file = queue.load().unwrap();
        assert!(!handoff_stageable(&file, "s1", "telegram", 100, 1));
        assert!(handoff_stageable(&file, "s1", "telegram", 200, 2));

        // A watcher fail wins over a later staging attempt for the
        // same generation (the fail-during-staging abort).
        let (failed, state) = queue.fail("s1", Some("telegram"), "poll timeout", 201).unwrap();
        assert!(failed);
        assert_eq!(state, HANDOFF_FAILED);
        assert!(!handoff_stageable(
            &queue.load().unwrap(),
            "s1",
            "telegram",
            200,
            2
        ));
    }

    #[test]
    fn load_prunes_unrecognised_states_and_lowercases_platforms() {
        let dir = tempfile::tempdir().unwrap();
        let queue = HandoffQueue::new(dir.path().to_path_buf());
        std::fs::create_dir_all(queue.dir()).unwrap();
        std::fs::write(
            queue.data_path(),
            serde_json::json!({
                "version": 1,
                "records": [
                    {"session_id":"s1","platform":"Telegram","state":"bogus",
                     "created_at":1,"updated_at":1},
                    {"session_id":"s1","platform":"Telegram","state":"pending",
                     "created_at":2,"updated_at":2}
                ]
            })
            .to_string(),
        )
        .unwrap();
        let file = queue.load().unwrap();
        assert_eq!(file.records.len(), 1);
        assert_eq!(file.records[0].platform, "telegram");
        assert!(file.latest("s1", Some("telegram")).is_some());
    }
}
