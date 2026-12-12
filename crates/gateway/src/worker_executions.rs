//! Managed-worker execution registry and the `worker.*` verbs.
//!
//! Upstream semantics (Hermes `gateway/session_worker.py`, `persistence/workers/`):
//! a worker proves a producer claim over its scope (profile, session, execution,
//! generation, pid, birth, secret, principal) plus live-process proof, then
//! registers on an idle session, adopts under the current authority epoch, and
//! settles durable writes through a sequence-fenced receipt stream. Mercury
//! keeps that contract over its own store: a per-profile JSON registry under
//! `workers/executions.json` (fs2 file lock), and a closed `worker.persist`
//! subset — `execution.finish`, `session.title`, `session.next_title`,
//! `session.lifecycle`, `session.tail_role`. Every other operation refuses
//! `invalid_params` rather than faking a write Mercury cannot settle.
use super::*;
use std::io::Write as _;

/// The `worker.persist` operations Mercury settles over its real store.
pub(crate) const SUPPORTED_OPERATIONS: &[&str] = &[
    "execution.finish",
    "session.lifecycle",
    "session.next_title",
    "session.tail_role",
    "session.title",
];

/// Read-only receipts retire when their execution finishes (upstream compacts
/// them to a marker; a late exact replay then refuses `stale_generation`).
const RETIRE_ON_FINISH: &[&str] = &["session.lifecycle", "session.tail_role"];

/// Upstream's receipt payload bound.
const RECEIPT_PAYLOAD_MAX_BYTES: usize = 4 * 1024 * 1024;

fn refusal(reason: &str, message: &str) -> RpcError {
    let code = match reason {
        "invalid_params" => -32602,
        "permission_denied" => 4403,
        "not_found" => 4004,
        _ => 4001,
    };
    RpcError::new(code, reason, message)
}

fn invalid(message: &str) -> RpcError {
    refusal("invalid_params", message)
}

/// Canonical JSON for fingerprints: object keys sorted, compact separators.
/// Numbers and strings serialize through serde_json, matching Python's
/// `json.dumps(..., sort_keys=True, separators=(",", ":"), ensure_ascii=False)`
/// for the ASCII-dominated scope payloads workers send.
fn canonical_json(value: &Value) -> String {
    match value {
        Value::Object(fields) => {
            let mut keys: Vec<&String> = fields.keys().collect();
            keys.sort();
            let mut out = String::from("{");
            for (index, key) in keys.into_iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(key).unwrap_or_default());
                out.push(':');
                out.push_str(&canonical_json(&fields[key.as_str()]));
            }
            out.push('}');
            out
        }
        Value::Array(items) => {
            let mut out = String::from("[");
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&canonical_json(item));
            }
            out.push(']');
            out
        }
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    ring::digest::digest(&ring::digest::SHA256, bytes)
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Upstream's `admission_fingerprint`: SHA-256 of the canonical
/// `{"target": ..., "payload": ...}` envelope, as hex.
fn admission_fingerprint(canonical_target: &str, payload: &Value) -> String {
    let encoded = canonical_json(&json!({"target": canonical_target, "payload": payload}));
    sha256_hex(encoded.as_bytes())
}

/// A birth supplied as `5` and as `5.0` names the same process start; the
/// fingerprint canonicalizes integral births to the integer form.
fn birth_value(birth: f64) -> Value {
    if birth.fract() == 0.0 && birth.abs() <= 9_007_199_254_740_992.0 {
        if birth >= 0.0 {
            json!(birth as u64)
        } else {
            json!(birth as i64)
        }
    } else {
        serde_json::Number::from_f64(birth).map_or(Value::Null, Value::Number)
    }
}

/// The claimant adoption digest stored for an execution: SHA-256 of the
/// scope fingerprint hex, as upstream stores `_secret_digest(claim)`.
fn adoption_digest(
    profile_id: &str,
    session_id: &str,
    execution_id: &str,
    generation: &Value,
    pid: u64,
    birth: f64,
    secret: &str,
    principal: &str,
) -> String {
    let scope = json!({
        "profile_id": profile_id,
        "session_id": session_id,
        "execution_id": execution_id,
        "generation": generation,
        "pid": pid,
        "birth": birth_value(birth),
        "secret": secret,
        "principal": principal,
    });
    sha256_hex(admission_fingerprint(session_id, &scope).as_bytes())
}

/// The receipt digest: upstream fingerprints `{operation, payload}` over the
/// worker's session, so an exact retry replays and any change conflicts.
fn receipt_digest(session_id: &str, operation: &str, payload: &Value) -> String {
    admission_fingerprint(
        session_id,
        &json!({"operation": operation, "payload": payload}),
    )
}

fn exact_keys(params: &Value, expected: &[&str]) -> Result<(), RpcError> {
    let object = params
        .as_object()
        .ok_or_else(|| invalid("params must be an object"))?;
    if object.len() != expected.len() || expected.iter().any(|key| !object.contains_key(*key)) {
        return Err(invalid("params carry missing or unexpected keys"));
    }
    Ok(())
}

fn text_id(params: &Value, name: &str) -> Result<String, RpcError> {
    let value = params[name]
        .as_str()
        .filter(|value| !value.is_empty() && value.chars().count() <= 1024)
        .ok_or_else(|| invalid("identifier must be a bounded string"))?;
    Ok(value.to_owned())
}

fn generation_of(params: &Value) -> Option<u64> {
    params["generation"].as_u64()
}

// ── live-process proof ───────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum LiveRefusal {
    /// No such process (upstream `worker_not_live`).
    NotLive,
    /// A process exists but the claim does not prove it is the worker:
    /// birth mismatch, a zombie, or another user's process.
    Denied,
}

/// The birth a live proof compares against for `pid`, in the form a worker
/// reports: Linux monotonic seconds since boot (never re-anchored by a
/// `btime` step, upstream `worker_birth`), macOS and Windows epoch seconds.
#[cfg(test)]
pub(crate) fn live_birth(pid: u32) -> Option<f64> {
    #[cfg(target_os = "linux")]
    {
        linux_snapshot(pid).map(|snap| snap.monotonic)
    }
    #[cfg(target_os = "macos")]
    {
        macos_snapshot(pid).ok().map(|snap| snap.birth)
    }
    #[cfg(windows)]
    {
        windows_birth(pid).ok()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = pid;
        None
    }
}

/// Prove `pid` is a live, non-zombie process owned by this user whose start
/// matches `birth`. ESRCH answers `worker_not_live`; EPERM, a birth
/// mismatch, a zombie, or another user's process answers `permission_denied`.
pub(crate) fn prove_live(pid: u32, birth: f64) -> Result<(), LiveRefusal> {
    #[cfg(unix)]
    {
        unix_exists(pid)?;
    }
    #[cfg(target_os = "linux")]
    {
        let snap = linux_snapshot(pid).ok_or(LiveRefusal::NotLive)?;
        if snap.zombie {
            return Err(LiveRefusal::Denied);
        }
        if snap.uid != unsafe { libc::geteuid() } {
            return Err(LiveRefusal::Denied);
        }
        let tolerance = (2.0 / snap.ticks_per_second).max(0.02);
        if (birth - snap.monotonic).abs() > tolerance && (birth - snap.epoch).abs() > tolerance {
            return Err(LiveRefusal::Denied);
        }
        Ok(())
    }
    #[cfg(target_os = "macos")]
    {
        // `kill(pid, 0)` above already proved a process entry exists. If the
        // BSD info is gone anyway, the entry is a zombie (proc_pidinfo fails
        // ESRCH for one while kill still succeeds), which refuses Denied.
        let snap = match macos_snapshot(pid) {
            Ok(snap) => snap,
            Err(LiveRefusal::NotLive) => return Err(LiveRefusal::Denied),
            Err(refusal) => return Err(refusal),
        };
        if snap.zombie {
            return Err(LiveRefusal::Denied);
        }
        if snap.uid != unsafe { libc::geteuid() } {
            return Err(LiveRefusal::Denied);
        }
        if (birth - snap.birth).abs() > 0.05 {
            return Err(LiveRefusal::Denied);
        }
        Ok(())
    }
    #[cfg(windows)]
    {
        let live = windows_birth(pid)?;
        if (birth - live).abs() > 0.05 {
            return Err(LiveRefusal::Denied);
        }
        Ok(())
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = (pid, birth);
        Err(LiveRefusal::Denied)
    }
}

#[cfg(unix)]
fn unix_exists(pid: u32) -> Result<(), LiveRefusal> {
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if rc == 0 {
        return Ok(());
    }
    match std::io::Error::last_os_error().raw_os_error() {
        Some(code) if code == libc::EPERM => Err(LiveRefusal::Denied),
        _ => Err(LiveRefusal::NotLive),
    }
}

#[cfg(target_os = "linux")]
struct LinuxSnapshot {
    zombie: bool,
    uid: u32,
    monotonic: f64,
    epoch: f64,
    ticks_per_second: f64,
}

#[cfg(target_os = "linux")]
fn linux_snapshot(pid: u32) -> Option<LinuxSnapshot> {
    use std::os::unix::fs::MetadataExt;
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // Field 3 (state) and field 22 (starttime) follow the parenthesized comm,
    // which may itself contain spaces and parentheses.
    let close = stat.rfind(')')?;
    let mut fields = stat[close + 1..].split_whitespace();
    let state = fields.next()?;
    let starttime: u64 = fields.nth(18)?.parse().ok()?;
    let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    let hertz = if ticks > 0 { ticks as f64 } else { 100.0 };
    let monotonic = starttime as f64 / hertz;
    let btime = std::fs::read_to_string("/proc/stat")
        .ok()?
        .lines()
        .find_map(|line| line.strip_prefix("btime "))
        .and_then(|value| value.trim().parse::<f64>().ok())
        .unwrap_or(0.0);
    Some(LinuxSnapshot {
        zombie: state == "Z",
        uid: std::fs::metadata(format!("/proc/{pid}")).ok()?.uid(),
        monotonic,
        epoch: btime + monotonic,
        ticks_per_second: hertz,
    })
}

#[cfg(target_os = "macos")]
struct MacosSnapshot {
    zombie: bool,
    uid: u32,
    birth: f64,
}

#[cfg(target_os = "macos")]
fn macos_snapshot(pid: u32) -> Result<MacosSnapshot, LiveRefusal> {
    // libproc's BSD info carries exactly what the proof needs: status (zombie),
    // uid, and the kernel start time in seconds + microseconds.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let written = unsafe {
        libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDTBSDINFO,
            0,
            &mut info as *mut libc::proc_bsdinfo as *mut libc::c_void,
            std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int,
        )
    };
    if written <= 0 {
        return Err(match std::io::Error::last_os_error().raw_os_error() {
            Some(code) if code == libc::EPERM => LiveRefusal::Denied,
            _ => LiveRefusal::NotLive,
        });
    }
    Ok(MacosSnapshot {
        zombie: info.pbi_status == libc::SZOMB,
        uid: info.pbi_uid,
        birth: info.pbi_start_tvsec as f64 + info.pbi_start_tvusec as f64 / 1_000_000.0,
    })
}

#[cfg(windows)]
fn windows_birth(pid: u32) -> Result<f64, LiveRefusal> {
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError};
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        // ERROR_ACCESS_DENIED (5): another user's process. Anything else
        // (notably ERROR_INVALID_PARAMETER for a dead pid) is not live.
        return Err(if unsafe { GetLastError() }.0 == 5 {
            LiveRefusal::Denied
        } else {
            LiveRefusal::NotLive
        });
    }
    let (mut created, mut exited, mut kernel, mut user) = (
        windows_sys::Win32::Foundation::FILETIME::default(),
        windows_sys::Win32::Foundation::FILETIME::default(),
        windows_sys::Win32::Foundation::FILETIME::default(),
        windows_sys::Win32::Foundation::FILETIME::default(),
    );
    let ok = unsafe { GetProcessTimes(handle, &mut created, &mut exited, &mut kernel, &mut user) };
    unsafe {
        CloseHandle(handle);
    }
    if ok == 0 {
        return Err(LiveRefusal::NotLive);
    }
    let ticks = ((created.dwHighDateTime as u64) << 32) | created.dwLowDateTime as u64;
    // FILETIME counts 100ns intervals from 1601; rebase to the Unix epoch.
    Ok(ticks.saturating_sub(116_444_736_000_000_000) as f64 / 10_000_000.0)
}

// ── durable registry ─────────────────────────────────────────────────────────

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct ExecutionRow {
    execution_id: String,
    session_id: String,
    kind: String,
    owner_epoch: u64,
    generation: u64,
    status: String,
    adoption_digest: String,
    last_sequence: u64,
    /// The claiming process, so a dead worker's row can be reaped instead
    /// of bricking its session forever. Zero in rows written before this
    /// field existed; those skip liveness checks.
    #[serde(default)]
    pid: u32,
    #[serde(default)]
    birth: f64,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct ReceiptRow {
    execution_id: String,
    sequence: u64,
    #[serde(default)]
    operation: String,
    payload_digest: String,
    result: Value,
    #[serde(default)]
    retired: bool,
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
struct RegistryFile {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    executions: Vec<ExecutionRow>,
    #[serde(default)]
    receipts: Vec<ReceiptRow>,
}

impl ExecutionRow {
    /// The public `WorkerExecution` record: every stored field but the digest.
    fn public(&self) -> Value {
        json!({
            "execution_id": self.execution_id,
            "session_id": self.session_id,
            "kind": self.kind,
            "owner_epoch": self.owner_epoch,
            "generation": self.generation,
            "status": self.status,
            "last_sequence": self.last_sequence,
        })
    }
}

/// What a `worker.persist` effect may read about already-committed receipts
/// (only `session.next_title`'s candidate check needs it).
pub(crate) struct EffectContext {
    pub(crate) executions: Vec<EffectExecution>,
    pub(crate) receipts: Vec<EffectReceipt>,
}

pub(crate) struct EffectExecution {
    pub(crate) execution_id: String,
    pub(crate) session_id: String,
    pub(crate) status: String,
}

pub(crate) struct EffectReceipt {
    pub(crate) execution_id: String,
    pub(crate) result: Value,
}

/// The per-profile worker registry at `workers/executions.json`.
pub(crate) struct Registry {
    root: PathBuf,
}

impl Registry {
    pub(crate) fn new(root: PathBuf) -> Self {
        Self { root }
    }

    fn dir(&self) -> PathBuf {
        self.root.join("workers")
    }

    fn data_path(&self) -> PathBuf {
        self.dir().join("executions.json")
    }

    /// Run `f` over the registry under its exclusive fs2 lock. Mutating
    /// calls persist the file only when `f` succeeds.
    fn locked<T>(
        &self,
        write: bool,
        f: impl FnOnce(&mut RegistryFile) -> Result<T, RpcError>,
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
            .open(dir.join("executions.json.lock"))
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

    fn load(&self) -> Result<RegistryFile, RpcError> {
        match std::fs::read_to_string(self.data_path()) {
            // An existing but empty file means the registry was truncated
            // outside the atomic save: forgetting terminal fences and
            // sequence state would silently reopen settled writes.
            Ok(raw) if raw.trim().is_empty() => Err(RpcError::internal(
                "Worker registry file is empty",
            )),
            Ok(raw) => {
                let file: RegistryFile =
                    serde_json::from_str(&raw).map_err(RpcError::internal)?;
                if file.version > 1 {
                    return Err(RpcError::internal(format!(
                        "Worker registry format {} is newer than this build supports",
                        file.version
                    )));
                }
                Ok(file)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Ok(RegistryFile::default())
            }
            Err(error) => Err(RpcError::internal(error)),
        }
    }

    fn save(&self, file: &RegistryFile) -> Result<(), RpcError> {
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

    fn assignment<'a>(
        file: &'a RegistryFile,
        execution_id: &str,
        session_id: &str,
        generation: Option<u64>,
        session_generation: u64,
    ) -> Result<&'a ExecutionRow, RpcError> {
        let row = file
            .executions
            .iter()
            .find(|row| row.execution_id == execution_id)
            .ok_or_else(|| refusal("not_found", "No such worker execution"))?;
        if row.session_id != session_id {
            return Err(refusal(
                "permission_denied",
                "Worker execution belongs to another session",
            ));
        }
        if generation != Some(row.generation) || generation != Some(session_generation) {
            return Err(refusal("stale_generation", "Worker generation is stale"));
        }
        Ok(row)
    }

    /// Register a compute execution on an idle session. An identical
    /// re-register returns the existing row; any other existing execution id
    /// conflicts; a busy session or another live worker refuses
    /// `stale_generation` (upstream `register(..., require_idle=True)`).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn register(
        &self,
        epoch: u64,
        current_epoch: u64,
        session_generation: u64,
        session_busy: bool,
        execution_id: &str,
        session_id: &str,
        generation: Option<u64>,
        kind: &str,
        adoption_digest: &str,
        pid: u32,
        birth: f64,
    ) -> Result<Value, RpcError> {
        self.locked(true, |file| {
            if epoch != current_epoch {
                return Err(refusal("stale_epoch", "Authority epoch is stale"));
            }
            if generation != Some(session_generation) {
                return Err(refusal("stale_generation", "Session generation is stale"));
            }
            let generation = generation.unwrap_or_default();
            if let Some(old) = file
                .executions
                .iter()
                .find(|row| row.execution_id == execution_id)
            {
                let identical = old.session_id == session_id
                    && old.generation == generation
                    && old.kind == kind
                    && old.owner_epoch == epoch
                    && same_secret(&old.adoption_digest, adoption_digest);
                if !identical {
                    return Err(refusal(
                        "admission_conflict",
                        "Execution id was already registered with another claim",
                    ));
                }
                return Ok(old.public());
            }
            // Reap this session's executions whose worker process has died:
            // only the claim holder's finish terminal-izes a row, so a
            // SIGKILLed worker would otherwise brick the session forever.
            for row in &mut file.executions {
                if row.session_id == session_id
                    && row.status != "terminal"
                    && row.pid > 0
                    && prove_live(row.pid, row.birth).is_err()
                {
                    row.status = "terminal".to_owned();
                }
            }
            if session_busy
                || file
                    .executions
                    .iter()
                    .any(|row| row.session_id == session_id && row.status != "terminal")
            {
                return Err(refusal(
                    "stale_generation",
                    "Session is not idle for a worker",
                ));
            }
            let row = ExecutionRow {
                execution_id: execution_id.to_owned(),
                session_id: session_id.to_owned(),
                kind: kind.to_owned(),
                owner_epoch: epoch,
                generation,
                status: "registered".to_owned(),
                adoption_digest: adoption_digest.to_owned(),
                last_sequence: 0,
                pid,
                birth,
            };
            let public = row.public();
            file.executions.push(row);
            Ok(public)
        })
    }

    /// The per-request claim check: the row exists, belongs to this session,
    /// its generation matches, and the claimant digest proves the scope.
    pub(crate) fn verify_claim(
        &self,
        execution_id: &str,
        session_id: &str,
        generation: Option<u64>,
        adoption_digest: &str,
    ) -> Result<Value, RpcError> {
        self.locked(false, |file| {
            let row = file
                .executions
                .iter()
                .find(|row| row.execution_id == execution_id)
                .ok_or_else(|| refusal("not_found", "No such worker execution"))?;
            if row.session_id != session_id {
                return Err(refusal(
                    "permission_denied",
                    "Worker execution belongs to another session",
                ));
            }
            if generation != Some(row.generation) {
                return Err(refusal("stale_generation", "Worker generation is stale"));
            }
            if !same_secret(&row.adoption_digest, adoption_digest) {
                return Err(refusal(
                    "permission_denied",
                    "Worker claim does not match the registered execution",
                ));
            }
            Ok(row.public())
        })
    }

    /// Re-own an execution under `epoch` on proof of its claim. Admission
    /// workers (`admission-worker:` ids) never cross an epoch boundary.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn adopt(
        &self,
        epoch: u64,
        current_epoch: u64,
        session_generation: u64,
        execution_id: &str,
        session_id: &str,
        generation: Option<u64>,
        adoption_digest: &str,
    ) -> Result<Value, RpcError> {
        self.locked(true, |file| {
            if epoch != current_epoch {
                return Err(refusal("stale_epoch", "Authority epoch is stale"));
            }
            let (status, stored_digest, owner_epoch) = {
                let row = Self::assignment(
                    file,
                    execution_id,
                    session_id,
                    generation,
                    session_generation,
                )?;
                (
                    row.status.clone(),
                    row.adoption_digest.clone(),
                    row.owner_epoch,
                )
            };
            if status == "terminal" {
                return Err(refusal("stale_generation", "Worker execution is finished"));
            }
            if !same_secret(&stored_digest, adoption_digest) {
                return Err(refusal(
                    "permission_denied",
                    "Worker claim does not match the registered execution",
                ));
            }
            if execution_id.starts_with("admission-worker:") && owner_epoch != epoch {
                return Err(refusal(
                    "stale_epoch",
                    "An admission worker adopts only under its reserving epoch",
                ));
            }
            let row = file
                .executions
                .iter_mut()
                .find(|row| row.execution_id == execution_id)
                .ok_or_else(|| refusal("not_found", "No such worker execution"))?;
            row.owner_epoch = epoch;
            row.status = "running".to_owned();
            Ok(row.public())
        })
    }
}

// ── the receipt transaction ──────────────────────────────────────────────────

impl Registry {
    /// One sequence-fenced `worker.persist` write, in upstream's order: the
    /// supported-operation and sequence checks, the payload bound, the epoch
    /// and assignment fences, the digest-checked replay, the next-sequence
    /// check, then `effect` and the stored receipt. `execution.finish`
    /// terminates the execution and retires its read receipts (and any live
    /// delegated descendants').
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn persist(
        &self,
        epoch: Option<u64>,
        current_epoch: u64,
        session_generation: u64,
        execution_id: &str,
        session_id: &str,
        generation: Option<u64>,
        sequence: Option<u64>,
        operation: &str,
        payload: &Value,
        effect: &mut dyn FnMut(&EffectContext, &str, &Value) -> Result<Value, RpcError>,
    ) -> Result<Value, RpcError> {
        if !SUPPORTED_OPERATIONS.contains(&operation) || sequence.is_none_or(|n| n < 1) {
            return Err(invalid("Unsupported operation or sequence"));
        }
        let sequence = sequence.unwrap_or_default();
        if payload.as_object().is_none()
            || serde_json::to_string(payload).map_or(usize::MAX, |s| s.len())
                > RECEIPT_PAYLOAD_MAX_BYTES
        {
            return Err(invalid("Payload must be a bounded object"));
        }
        let digest = receipt_digest(session_id, operation, payload);
        let operation = operation.to_owned();
        let payload = payload.clone();
        self.locked(true, |file| {
            if epoch != Some(current_epoch) {
                return Err(refusal("stale_epoch", "Authority epoch is stale"));
            }
            let epoch = epoch.unwrap_or_default();
            let (owner_epoch, status, last_sequence, pid, birth) = {
                let row = Self::assignment(
                    file,
                    execution_id,
                    session_id,
                    generation,
                    session_generation,
                )?;
                (
                    row.owner_epoch,
                    row.status.clone(),
                    row.last_sequence,
                    row.pid,
                    row.birth,
                )
            };
            if owner_epoch != epoch {
                return Err(refusal("stale_epoch", "Worker epoch is stale"));
            }
            if let Some(old) = file.receipts.iter().find(|receipt| {
                receipt.execution_id == execution_id && receipt.sequence == sequence
            }) {
                if !same_secret(&old.payload_digest, &digest) {
                    return Err(refusal(
                        "admission_conflict",
                        "Sequence was already settled with another payload",
                    ));
                }
                if old.retired {
                    return Err(refusal(
                        "stale_generation",
                        "Receipt retired when the execution finished",
                    ));
                }
                return Ok(old.result.clone());
            }
            if !matches!(status.as_str(), "registered" | "running") {
                return Err(refusal("stale_generation", "Worker execution is finished"));
            }
            if last_sequence.checked_add(1) != Some(sequence) {
                return Err(invalid("Sequence is not the next in the receipt stream"));
            }
            // The process proved live in the handler may have died during
            // the await before this lock; a dead worker settles nothing.
            if pid > 0 && prove_live(pid, birth).is_err() {
                return Err(refusal("worker_not_live", "Worker process is not live"));
            }
            let context = EffectContext {
                executions: file
                    .executions
                    .iter()
                    .map(|row| EffectExecution {
                        execution_id: row.execution_id.clone(),
                        session_id: row.session_id.clone(),
                        status: row.status.clone(),
                    })
                    .collect(),
                receipts: file
                    .receipts
                    .iter()
                    .map(|receipt| EffectReceipt {
                        execution_id: receipt.execution_id.clone(),
                        result: receipt.result.clone(),
                    })
                    .collect(),
            };
            let result = effect(&context, &operation, &payload)?;
            file.receipts.push(ReceiptRow {
                execution_id: execution_id.to_owned(),
                sequence,
                operation: operation.clone(),
                payload_digest: digest,
                result: result.clone(),
                retired: false,
            });
            let finishing = operation == "execution.finish";
            if let Some(row) = file
                .executions
                .iter_mut()
                .find(|row| row.execution_id == execution_id)
            {
                row.last_sequence = sequence;
                row.status = if finishing { "terminal" } else { "running" }.to_owned();
            }
            if finishing {
                retire_read_receipts(file, execution_id);
                let prefix = format!("{execution_id}/child:");
                let descendants: Vec<String> = file
                    .executions
                    .iter()
                    .filter(|row| {
                        row.execution_id.starts_with(&prefix)
                            && row.session_id == session_id
                            && row.status != "terminal"
                    })
                    .map(|row| row.execution_id.clone())
                    .collect();
                for descendant in descendants {
                    if let Some(row) = file
                        .executions
                        .iter_mut()
                        .find(|row| row.execution_id == descendant)
                    {
                        row.status = "terminal".to_owned();
                    }
                    retire_read_receipts(file, &descendant);
                }
            }
            Ok(result)
        })
    }
}

fn retire_read_receipts(file: &mut RegistryFile, execution_id: &str) {
    for receipt in file
        .receipts
        .iter_mut()
        .filter(|receipt| receipt.execution_id == execution_id)
    {
        if RETIRE_ON_FINISH.contains(&receipt.operation.as_str()) {
            receipt.result = json!({"retired": true});
            receipt.retired = true;
        }
    }
}

// ── gateway handlers ─────────────────────────────────────────────────────────

const SCOPE_KEYS: &[&str] = &[
    "profile_id",
    "session_id",
    "execution_id",
    "generation",
    "pid",
    "birth",
    "secret",
];

struct WorkerClaim {
    session_id: String,
    execution_id: String,
    generation: Option<u64>,
    adoption_digest: String,
    pid: u32,
    birth: f64,
}

fn worker_principal(peer: &Peer) -> String {
    match peer.effect_actor() {
        EffectActor::Operator {
            account: Some(account),
        } => account,
        EffectActor::Operator { account: None } => "local".to_owned(),
        EffectActor::Member { account } if !account.is_empty() => account,
        EffectActor::Member { .. } => "member".to_owned(),
        EffectActor::Scoped { actor } => actor,
        EffectActor::Peer { actor } => actor,
        EffectActor::Producer { class } => class,
    }
}

async fn worker_blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, RpcError> + Send + 'static,
) -> Result<T, RpcError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(RpcError::internal)?
}

impl Shared {
    fn worker_registry(&self) -> Registry {
        Registry::new(self.library.root().to_path_buf())
    }

    /// The producer claim every worker verb proves: exact contract keys, the
    /// serving profile, bounded pid/birth/secret, live-process proof, and the
    /// canonical scope fingerprint over the caller's principal.
    fn worker_claim(
        &self,
        peer: &Peer,
        params: &Value,
        extra: &[&str],
    ) -> Result<WorkerClaim, RpcError> {
        let mut expected: Vec<&str> = SCOPE_KEYS.to_vec();
        expected.extend(extra);
        exact_keys(params, &expected)?;
        if params["profile_id"].as_str() != Some(self.profile_id.as_str()) {
            return Err(refusal(
                "profile_mismatch",
                "Worker profile does not match this authority",
            ));
        }
        let session_id = text_id(params, "session_id")?;
        let execution_id = text_id(params, "execution_id")?;
        let pid = params["pid"]
            .as_u64()
            .filter(|pid| *pid > 0 && *pid <= i32::MAX as u64);
        let birth = params["birth"].as_f64().filter(|birth| birth.is_finite());
        let secret = params["secret"]
            .as_str()
            .filter(|secret| (16..=256).contains(&secret.chars().count()));
        let (Some(pid), Some(birth), Some(secret)) = (pid, birth, secret) else {
            return Err(invalid("Worker pid, birth, or secret is malformed"));
        };
        if pid == std::process::id() as u64 {
            return Err(invalid("Worker pid must name another process"));
        }
        match prove_live(pid as u32, birth) {
            Ok(()) => {}
            Err(LiveRefusal::NotLive) => {
                return Err(refusal("worker_not_live", "Worker process is not live"));
            }
            Err(LiveRefusal::Denied) => {
                return Err(refusal(
                    "permission_denied",
                    "Worker claim does not prove a live same-user process",
                ));
            }
        }
        let digest = adoption_digest(
            &self.profile_id,
            &session_id,
            &execution_id,
            &params["generation"],
            pid,
            birth,
            secret,
            &worker_principal(peer),
        );
        Ok(WorkerClaim {
            session_id,
            execution_id,
            generation: generation_of(params),
            adoption_digest: digest,
            pid: pid as u32,
            birth,
        })
    }

    /// Open the worker's session for its generation and idle snapshot. A
    /// missing catalog row is `not_found`, as upstream's session fence.
    async fn worker_open_session(&self, session_id: &str) -> Result<Arc<LiveSession>, RpcError> {
        if self.library.session(session_id).is_err() {
            return Err(refusal("not_found", "Session not found"));
        }
        self.session(session_id).await
    }

    pub(crate) async fn worker_register(
        self: &Arc<Self>,
        params: &Value,
        peer: &Peer,
    ) -> RpcResult {
        let claim = self.worker_claim(peer, params, &["kind"])?;
        if params["kind"] != json!("compute") {
            return Err(refusal(
                "unsupported_producer",
                "Only compute workers may register",
            ));
        }
        let session = self.worker_open_session(&claim.session_id).await?;
        let registry = self.worker_registry();
        let shared = self.clone();
        let (sid, eid, claim_gen, digest, pid, birth) = (
            claim.session_id.clone(),
            claim.execution_id.clone(),
            claim.generation,
            claim.adoption_digest.clone(),
            claim.pid,
            claim.birth,
        );
        worker_blocking(move || {
            // Snapshot generation/idle and the authority epoch inside the
            // locked section: the handler's awaits above can span a
            // generation bump or a busy transition.
            let (session_generation, busy) = {
                let view = lock(&session.view);
                (
                    view.generation,
                    view.running
                        || view
                            .authority
                            .receipts
                            .iter()
                            .any(|r| r.status != "terminal"),
                )
            };
            registry.register(
                shared.authority_epoch,
                shared.authority_epoch,
                session_generation,
                busy,
                &eid,
                &sid,
                claim_gen,
                "compute",
                &digest,
                pid,
                birth,
            )
        })
        .await
    }

    pub(crate) async fn worker_adopt(self: &Arc<Self>, params: &Value, peer: &Peer) -> RpcResult {
        let claim = self.worker_claim(peer, params, &[])?;
        let session = self.worker_open_session(&claim.session_id).await?;
        let registry = self.worker_registry();
        let shared = self.clone();
        let (sid, eid, claim_gen, digest) = (
            claim.session_id.clone(),
            claim.execution_id.clone(),
            claim.generation,
            claim.adoption_digest.clone(),
        );
        worker_blocking(move || {
            let session_generation = lock(&session.view).generation;
            registry.verify_claim(&eid, &sid, claim_gen, &digest)?;
            registry.adopt(
                shared.authority_epoch,
                shared.authority_epoch,
                session_generation,
                &eid,
                &sid,
                claim_gen,
                &digest,
            )
        })
        .await
    }

    pub(crate) async fn worker_persist(self: &Arc<Self>, params: &Value, peer: &Peer) -> RpcResult {
        let claim =
            self.worker_claim(peer, params, &["epoch", "sequence", "operation", "payload"])?;
        if self.shutdown.is_cancelled() {
            return Err(refusal("stale_epoch", "Authority is no longer serving"));
        }
        let session = self.worker_open_session(&claim.session_id).await?;
        let epoch_param = params["epoch"].as_u64();
        let sequence = params["sequence"].as_u64();
        let operation = params["operation"].as_str().unwrap_or_default().to_owned();
        let payload = params["payload"].clone();
        let library = self.library.clone();
        let sid = claim.session_id.clone();
        let registry = self.worker_registry();
        let shared = self.clone();
        let (eid, claim_gen, digest) = (
            claim.execution_id.clone(),
            claim.generation,
            claim.adoption_digest.clone(),
        );
        let (sid_after, operation_after) = (sid.clone(), operation.clone());
        let registry_session = session.clone();
        let result = worker_blocking(move || {
            // Generation, history snapshot, and epoch are read here, after
            // the handler's awaits: the registry fences must compare live
            // state, not a pre-await snapshot.
            let (session_generation, turns) = {
                let view = lock(&registry_session.view);
                (view.generation, view.history.turns.clone())
            };
            registry.verify_claim(&eid, &sid, claim_gen, &digest)?;
            let mut effect = |ctx: &EffectContext, op: &str, body: &Value| {
                worker_effect(&library, &sid, &turns, ctx, op, body)
            };
            registry.persist(
                epoch_param,
                shared.authority_epoch,
                session_generation,
                &eid,
                &sid,
                claim_gen,
                sequence,
                &operation,
                &payload,
                &mut effect,
            )
        })
        .await?;
        if operation_after == "session.title"
            && let Ok(summary) = self.library.session(&sid_after)
        {
            *lock(&session.summary) = summary;
        }
        Ok(result)
    }
}

// ── persist effects over the real store ──────────────────────────────────────

fn empty_payload(payload: &Value) -> Result<(), RpcError> {
    if payload.as_object().is_some_and(|object| object.is_empty()) {
        Ok(())
    } else {
        Err(invalid("Operation payload must be empty"))
    }
}

/// Apply one supported operation against Mercury's library and the session
/// history snapshot the handler took. Runs inside the registry lock on a
/// blocking thread; refusals here commit no receipt.
fn worker_effect(
    library: &mercury_library::Library,
    session_id: &str,
    turns: &[mercury_engine::Turn],
    context: &EffectContext,
    operation: &str,
    payload: &Value,
) -> Result<Value, RpcError> {
    match operation {
        "execution.finish" => {
            empty_payload(payload)?;
            Ok(json!({"status": "terminal"}))
        }
        "session.title" => worker_title_effect(library, session_id, payload),
        "session.next_title" => worker_next_title_effect(library, session_id, context, payload),
        "session.lifecycle" => {
            empty_payload(payload)?;
            Ok(json!({"value": lifecycle_value(turns)}))
        }
        "session.tail_role" => {
            empty_payload(payload)?;
            Ok(json!({"value": tail_role_value(turns)}))
        }
        _ => Err(invalid("Unsupported operation")),
    }
}

/// `session.title {"title", "source"}`: a refused title (missing, empty, or
/// over the catalog bound) is the receipt `value: false` with its candidate,
/// upstream's title-store refusal shape, never an error.
fn worker_title_effect(
    library: &mercury_library::Library,
    session_id: &str,
    payload: &Value,
) -> Result<Value, RpcError> {
    exact_keys(payload, &["title", "source"])?;
    let source = payload["source"].as_str();
    if !matches!(source, Some("user" | "derived" | "llm")) {
        return Err(invalid("Title source is unsupported"));
    }
    let refused = |candidate: &Value| json!({"value": false, "error": "Title unavailable or invalid", "title_candidate": candidate});
    if payload["title"].is_null() {
        return Ok(refused(&Value::Null));
    }
    let Some(title) = payload["title"].as_str() else {
        return Err(invalid("Title must be a string or null"));
    };
    if title.trim().is_empty() || title.chars().count() > 200 {
        return Ok(refused(&json!(title)));
    }
    // A catalog IO failure is not a refused title: surface it as an
    // internal error so no receipt is committed and the write stays
    // retryable after the fault clears.
    library
        .rename_session(session_id, title)
        .map(|_| json!({"value": true}))
        .map_err(RpcError::internal)
}

fn split_numbered(title: &str) -> (String, Option<u64>) {
    match title.rsplit_once(" #") {
        Some((head, digits))
            if !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()) =>
        {
            (head.to_owned(), digits.parse().ok())
        }
        _ => (title.to_owned(), None),
    }
}

/// `session.next_title {"base_title"}`: only the session's own title or a
/// receipted `title_candidate` of a running execution on the session
/// authorizes the dedupe, as upstream.
fn worker_next_title_effect(
    library: &mercury_library::Library,
    session_id: &str,
    context: &EffectContext,
    payload: &Value,
) -> Result<Value, RpcError> {
    exact_keys(payload, &["base_title"])?;
    let base_title = payload["base_title"]
        .as_str()
        .ok_or_else(|| invalid("base_title must be a string"))?;
    let current = library
        .session(session_id)
        .map(|summary| summary.title)
        .map_err(|_| refusal("not_found", "Session not found"))?;
    let attempted = context.receipts.iter().any(|receipt| {
        receipt
            .result
            .get("title_candidate")
            .and_then(Value::as_str)
            == Some(base_title)
            && context.executions.iter().any(|row| {
                row.execution_id == receipt.execution_id
                    && row.session_id == session_id
                    && row.status == "running"
            })
    });
    if base_title != current && !attempted {
        return Err(refusal(
            "permission_denied",
            "Title candidate was not receipted for this session",
        ));
    }
    let (root, _) = split_numbered(base_title);
    let titles: Vec<String> = library
        .sessions(None)
        .map_err(RpcError::internal)?
        .into_iter()
        .map(|summary| summary.title)
        .collect();
    let prefix = format!("{root} #");
    let mut any = false;
    let mut highest: Option<u64> = None;
    for title in &titles {
        if title == &root || title.starts_with(&prefix) {
            any = true;
            let (head, number) = split_numbered(title);
            if head == root
                && let Some(number) = number
            {
                highest = Some(highest.unwrap_or(1).max(number));
            }
        }
    }
    let value = if !any {
        root.to_owned()
    } else {
        match highest.unwrap_or(1).max(1).checked_add(1) {
            Some(next) => format!("{root} #{next}"),
            // A title already at u64::MAX has no successor; keep the root.
            None => root.to_owned(),
        }
    };
    Ok(json!({"value": value}))
}

/// Upstream `classify_session_status` over Mercury's newest row: the last
/// entry of the last turn, or its prompt row when the turn has no entries.
fn lifecycle_value(turns: &[mercury_engine::Turn]) -> &'static str {
    let Some(turn) = turns.last() else {
        return "empty";
    };
    let finish: Option<&str> = match &turn.status {
        mercury_engine::Status::Failed(_) => Some("error"),
        mercury_engine::Status::Interrupted => Some("interrupted"),
        _ => None,
    };
    match finish {
        Some("error") => return "error",
        Some("interrupted") => return "interrupted",
        _ => {}
    }
    let (role, has_tool_calls) = match turn.entries.last() {
        Some(Entry::Assistant { calls, .. }) => ("assistant", !calls.is_empty()),
        Some(Entry::Tool { .. }) => ("tool", false),
        Some(Entry::User { .. }) | None => ("user", false),
    };
    if matches!(role, "user" | "tool") || (role == "assistant" && has_tool_calls) {
        "interrupted"
    } else {
        "complete"
    }
}

/// The newest conversation role excluding system/meta rows, which Mercury
/// history never carries as entries.
fn tail_role_value(turns: &[mercury_engine::Turn]) -> Option<&'static str> {
    let turn = turns.last()?;
    match turn.entries.last() {
        Some(Entry::User { .. }) => Some("user"),
        Some(Entry::Assistant { .. }) => Some("assistant"),
        Some(Entry::Tool { .. }) => Some("tool"),
        None => Some("user"),
    }
}

#[cfg(test)]
mod worker_tests {
    use super::*;

    fn reason(error: &RpcError) -> String {
        error.data["reason"].as_str().unwrap_or_default().to_owned()
    }

    fn digest(secret: &str) -> String {
        adoption_digest(
            "profile-1",
            "session-1",
            "exec-1",
            &json!(0),
            4242,
            100.0,
            secret,
            "local",
        )
    }

    #[test]
    fn claim_fingerprint_binds_every_scope_field() {
        let base = digest("s".repeat(32).as_str());
        assert_eq!(base, digest("s".repeat(32).as_str()));
        assert_ne!(base, digest("t".repeat(32).as_str()));
        // Principal, pid, generation, session, profile, and birth all bind.
        assert_ne!(
            base,
            adoption_digest(
                "profile-1",
                "session-1",
                "exec-1",
                &json!(0),
                4242,
                100.0,
                &"s".repeat(32),
                "other"
            )
        );
        assert_ne!(
            base,
            adoption_digest(
                "profile-1",
                "session-1",
                "exec-1",
                &json!(0),
                4243,
                100.0,
                &"s".repeat(32),
                "local"
            )
        );
        assert_ne!(
            base,
            adoption_digest(
                "profile-1",
                "session-1",
                "exec-1",
                &json!(1),
                4242,
                100.0,
                &"s".repeat(32),
                "local"
            )
        );
        assert_ne!(
            base,
            adoption_digest(
                "profile-1",
                "session-2",
                "exec-1",
                &json!(0),
                4242,
                100.0,
                &"s".repeat(32),
                "local"
            )
        );
        assert_ne!(
            base,
            adoption_digest(
                "profile-2",
                "session-1",
                "exec-1",
                &json!(0),
                4242,
                100.0,
                &"s".repeat(32),
                "local"
            )
        );
        assert_ne!(
            base,
            adoption_digest(
                "profile-1",
                "session-1",
                "exec-1",
                &json!(0),
                4242,
                101.0,
                &"s".repeat(32),
                "local"
            )
        );
        // An integral float birth and its integer form are one claim.
        assert_eq!(
            base,
            adoption_digest(
                "profile-1",
                "session-1",
                "exec-1",
                &json!(0),
                4242,
                100.0,
                &"s".repeat(32),
                "local"
            )
        );
    }

    #[cfg(unix)]
    #[test]
    fn live_proof_accepts_live_and_refuses_dead_zombie_and_wrong_birth() {
        let mut sleeper = std::process::Command::new("sleep")
            .arg("30")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let pid = sleeper.id();
        let birth = live_birth(pid).expect("live child birth");
        assert_eq!(prove_live(pid, birth), Ok(()));
        assert_eq!(prove_live(pid, birth + 3600.0), Err(LiveRefusal::Denied));

        let mut zombie = std::process::Command::new("true")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let zombie_pid = zombie.id();
        let zombie_birth = live_birth(zombie_pid).unwrap_or(0.0);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            if prove_live(zombie_pid, zombie_birth) == Err(LiveRefusal::Denied) {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "child never became a zombie"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        zombie.wait().unwrap();
        assert_eq!(
            prove_live(zombie_pid, zombie_birth),
            Err(LiveRefusal::NotLive)
        );

        sleeper.kill().unwrap();
        sleeper.wait().unwrap();
        assert_eq!(prove_live(pid, birth), Err(LiveRefusal::NotLive));
    }

    fn temp_registry() -> (tempfile::TempDir, Registry) {
        let dir = tempfile::tempdir().unwrap();
        let registry = Registry::new(dir.path().to_path_buf());
        (dir, registry)
    }

    #[cfg(unix)]
    #[test]
    fn register_reaps_a_dead_workers_execution() {
        let (_dir, registry) = temp_registry();
        let secret = digest("s".repeat(32).as_str());
        let mut sleeper = std::process::Command::new("sleep")
            .arg("30")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let pid = sleeper.id();
        let birth = live_birth(pid).expect("live child birth");
        registry
            .register(
                1,
                1,
                0,
                false,
                "exec-dead",
                "session-1",
                Some(0),
                "compute",
                &secret,
                pid,
                birth,
            )
            .unwrap();
        sleeper.kill().unwrap();
        sleeper.wait().unwrap();
        // The dead execution no longer bricks the session: a new worker
        // registers where the stale row previously refused as busy.
        let replacement = registry
            .register(
                1,
                1,
                0,
                false,
                "exec-new",
                "session-1",
                Some(0),
                "compute",
                &secret,
                0,
                0.0,
            )
            .unwrap();
        assert_eq!(replacement["status"], "registered");
    }

    #[test]
    fn empty_registry_file_is_an_error_not_a_fresh_registry() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("workers")).unwrap();
        std::fs::write(dir.path().join("workers").join("executions.json"), "").unwrap();
        let registry = Registry::new(dir.path().to_path_buf());
        let error = registry
            .register(
                1,
                1,
                0,
                false,
                "exec-1",
                "session-1",
                Some(0),
                "compute",
                &digest("s".repeat(32).as_str()),
                0,
                0.0,
            )
            .unwrap_err();
        assert_eq!(error.code, -32603, "{}", error.message);
    }

    #[test]
    fn registry_register_is_idempotent_conflicts_and_requires_idle() {
        let (_dir, registry) = temp_registry();
        let secret = digest("s".repeat(32).as_str());
        let first = registry
            .register(
                1,
                1,
                0,
                false,
                "exec-1",
                "session-1",
                Some(0),
                "compute",
                &secret, 0, 0.0)
            .unwrap();
        assert_eq!(first["status"], "registered");
        assert_eq!(first["last_sequence"], 0);
        assert_eq!(first["owner_epoch"], 1);
        let again = registry
            .register(
                1,
                1,
                0,
                false,
                "exec-1",
                "session-1",
                Some(0),
                "compute",
                &secret, 0, 0.0)
            .unwrap();
        assert_eq!(again, first);
        // A different claim on the same id conflicts.
        let other = digest("t".repeat(32).as_str());
        assert_eq!(
            reason(
                &registry
                    .register(
                        1,
                        1,
                        0,
                        false,
                        "exec-1",
                        "session-1",
                        Some(0),
                        "compute",
                        &other, 0, 0.0)
                    .unwrap_err()
            ),
            "admission_conflict"
        );
        // A second live worker on the session refuses stale_generation.
        assert_eq!(
            reason(
                &registry
                    .register(
                        1,
                        1,
                        0,
                        false,
                        "exec-2",
                        "session-1",
                        Some(0),
                        "compute",
                        &other, 0, 0.0)
                    .unwrap_err()
            ),
            "stale_generation"
        );
        // Epoch and generation fences come first.
        assert_eq!(
            reason(
                &registry
                    .register(
                        2,
                        1,
                        0,
                        false,
                        "exec-9",
                        "session-9",
                        Some(0),
                        "compute",
                        &other, 0, 0.0)
                    .unwrap_err()
            ),
            "stale_epoch"
        );
        assert_eq!(
            reason(
                &registry
                    .register(
                        1,
                        1,
                        0,
                        false,
                        "exec-9",
                        "session-9",
                        Some(1),
                        "compute",
                        &other, 0, 0.0)
                    .unwrap_err()
            ),
            "stale_generation"
        );
        let (_dir2, registry2) = temp_registry();
        assert_eq!(
            reason(
                &registry2
                    .register(
                        1,
                        1,
                        0,
                        true,
                        "exec-1",
                        "session-1",
                        Some(0),
                        "compute",
                        &secret, 0, 0.0)
                    .unwrap_err()
            ),
            "stale_generation"
        );
    }

    #[test]
    fn registry_verify_and_adopt_reown_with_epoch_fences() {
        let (_dir, registry) = temp_registry();
        let secret = digest("s".repeat(32).as_str());
        registry
            .register(
                1,
                1,
                0,
                false,
                "exec-1",
                "session-1",
                Some(0),
                "compute",
                &secret, 0, 0.0)
            .unwrap();
        assert_eq!(
            reason(
                &registry
                    .verify_claim("missing", "session-1", Some(0), &secret)
                    .unwrap_err()
            ),
            "not_found"
        );
        assert_eq!(
            reason(
                &registry
                    .verify_claim("exec-1", "session-2", Some(0), &secret)
                    .unwrap_err()
            ),
            "permission_denied"
        );
        assert_eq!(
            reason(
                &registry
                    .verify_claim("exec-1", "session-1", Some(7), &secret)
                    .unwrap_err()
            ),
            "stale_generation"
        );
        let wrong = digest("t".repeat(32).as_str());
        assert_eq!(
            reason(
                &registry
                    .verify_claim("exec-1", "session-1", Some(0), &wrong)
                    .unwrap_err()
            ),
            "permission_denied"
        );

        let adopted = registry
            .adopt(2, 2, 0, "exec-1", "session-1", Some(0), &secret)
            .unwrap();
        assert_eq!(adopted["status"], "running");
        assert_eq!(adopted["owner_epoch"], 2);
        assert_eq!(
            reason(
                &registry
                    .adopt(2, 2, 0, "exec-1", "session-1", Some(0), &wrong)
                    .unwrap_err()
            ),
            "permission_denied"
        );

        // Admission workers never adopt across an epoch boundary.
        let admission_secret = adoption_digest(
            "profile-1",
            "session-1",
            "admission-worker:abc",
            &json!(0),
            4242,
            100.0,
            &"s".repeat(32),
            "local",
        );
        registry
            .register(
                1,
                1,
                0,
                false,
                "admission-worker:abc",
                "session-1",
                Some(0),
                "compute",
                &admission_secret, 0, 0.0)
            .unwrap_err();
        // (exec-1 is live on session-1, so registration above refused; finish
        // is covered elsewhere. Use a fresh registry for the fence itself.)
        let (_dir2, registry2) = temp_registry();
        registry2
            .register(
                1,
                1,
                0,
                false,
                "admission-worker:abc",
                "session-1",
                Some(0),
                "compute",
                &admission_secret, 0, 0.0)
            .unwrap();
        assert_eq!(
            reason(
                &registry2
                    .adopt(
                        2,
                        2,
                        0,
                        "admission-worker:abc",
                        "session-1",
                        Some(0),
                        &admission_secret
                    )
                    .unwrap_err()
            ),
            "stale_epoch"
        );
        let same_epoch = registry2
            .adopt(
                1,
                1,
                0,
                "admission-worker:abc",
                "session-1",
                Some(0),
                &admission_secret,
            )
            .unwrap();
        assert_eq!(same_epoch["status"], "running");
    }

    #[test]
    fn registry_persist_replays_conflicts_and_retires_reads_on_finish() {
        let (_dir, registry) = temp_registry();
        let secret = digest("s".repeat(32).as_str());
        registry
            .register(
                1,
                1,
                0,
                false,
                "exec-1",
                "session-1",
                Some(0),
                "compute",
                &secret, 0, 0.0)
            .unwrap();
        registry
            .adopt(1, 1, 0, "exec-1", "session-1", Some(0), &secret)
            .unwrap();

        let calls = std::cell::Cell::new(0usize);
        let mut effect = |_ctx: &EffectContext, op: &str, _body: &Value| {
            calls.set(calls.get() + 1);
            Ok(match op {
                "session.lifecycle" => json!({"value": "empty"}),
                "session.tail_role" => json!({"value": null}),
                "execution.finish" => json!({"status": "terminal"}),
                _ => json!({"value": true}),
            })
        };
        let persist = |sequence: u64,
                       op: &str,
                       body: Value,
                       epoch: u64,
                       effect: &mut dyn FnMut(
            &EffectContext,
            &str,
            &Value,
        ) -> Result<Value, RpcError>| {
            registry.persist(
                Some(epoch),
                1,
                0,
                "exec-1",
                "session-1",
                Some(0),
                Some(sequence),
                op,
                &body,
                effect,
            )
        };
        let effect_ref: &mut dyn FnMut(&EffectContext, &str, &Value) -> Result<Value, RpcError> =
            &mut effect;

        let first = persist(1, "session.lifecycle", json!({}), 1, effect_ref).unwrap();
        assert_eq!(first, json!({"value": "empty"}));
        assert_eq!(calls.get(), 1);
        // Exact replay returns the stored result without re-running.
        assert_eq!(
            persist(1, "session.lifecycle", json!({}), 1, effect_ref).unwrap(),
            first
        );
        assert_eq!(calls.get(), 1);
        // Same sequence, different payload: admission_conflict.
        assert_eq!(
            reason(&persist(1, "session.lifecycle", json!({"x": 1}), 1, effect_ref).unwrap_err()),
            "admission_conflict"
        );
        // Skipped sequence and unsupported operations refuse invalid_params.
        assert_eq!(
            reason(&persist(3, "session.lifecycle", json!({}), 1, effect_ref).unwrap_err()),
            "invalid_params"
        );
        assert_eq!(
            reason(
                &persist(
                    2,
                    "transcript.append",
                    json!({"messages": []}),
                    1,
                    effect_ref
                )
                .unwrap_err()
            ),
            "invalid_params"
        );
        assert_eq!(
            reason(&persist(2, "session.lifecycle", json!({}), 9, effect_ref).unwrap_err()),
            "stale_epoch"
        );
        assert_eq!(
            persist(2, "session.tail_role", json!({}), 1, effect_ref).unwrap(),
            json!({"value": null})
        );
        assert_eq!(
            persist(3, "execution.finish", json!({}), 1, effect_ref).unwrap(),
            json!({"status": "terminal"})
        );
        assert_eq!(calls.get(), 3);
        // Read receipts retired at finish; the finish receipt still replays.
        assert_eq!(
            reason(&persist(1, "session.lifecycle", json!({}), 1, effect_ref).unwrap_err()),
            "stale_generation"
        );
        assert_eq!(
            persist(3, "execution.finish", json!({}), 1, effect_ref).unwrap(),
            json!({"status": "terminal"})
        );
        assert_eq!(calls.get(), 3);
        assert_eq!(
            reason(&persist(4, "session.lifecycle", json!({}), 1, effect_ref).unwrap_err()),
            "stale_generation"
        );
        assert_eq!(
            reason(
                &registry
                    .adopt(1, 1, 0, "exec-1", "session-1", Some(0), &secret)
                    .unwrap_err()
            ),
            "stale_generation"
        );
    }

    #[test]
    fn registry_persist_effect_refusal_commits_no_receipt() {
        let (_dir, registry) = temp_registry();
        let secret = digest("s".repeat(32).as_str());
        registry
            .register(
                1,
                1,
                0,
                false,
                "exec-1",
                "session-1",
                Some(0),
                "compute",
                &secret, 0, 0.0)
            .unwrap();
        let fail = std::cell::Cell::new(true);
        let mut effect = |_ctx: &EffectContext, _op: &str, _body: &Value| {
            if fail.get() {
                Err(invalid("refused by effect"))
            } else {
                Ok(json!({"value": "empty"}))
            }
        };
        let effect_ref: &mut dyn FnMut(&EffectContext, &str, &Value) -> Result<Value, RpcError> =
            &mut effect;
        assert_eq!(
            reason(
                &registry
                    .persist(
                        Some(1),
                        1,
                        0,
                        "exec-1",
                        "session-1",
                        Some(0),
                        Some(1),
                        "session.lifecycle",
                        &json!({}),
                        effect_ref
                    )
                    .unwrap_err()
            ),
            "invalid_params"
        );
        fail.set(false);
        let stored = registry
            .persist(
                Some(1),
                1,
                0,
                "exec-1",
                "session-1",
                Some(0),
                Some(1),
                "session.lifecycle",
                &json!({}),
                effect_ref,
            )
            .unwrap();
        assert_eq!(stored, json!({"value": "empty"}));
    }
}
