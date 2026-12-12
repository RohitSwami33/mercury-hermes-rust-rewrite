//! Minimal in-profile kanban store backing `kanban.run`.
//!
//! Upstream keeps one SQLite board per slug under a shared kanban home
//! (`<root>/kanban.db` for `default`, `<root>/kanban/boards/<slug>/kanban.db`
//! otherwise) and a dispatcher claims tasks across profiles. Mercury's store is
//! deliberately smaller:
//!
//! - One file per profile, `<profile>/kanban.db`. The board slug is validated
//!   (trim + lowercase, `^[a-z0-9][a-z0-9-_]{0,63}$`, upstream's rule) and stored
//!   on each task, so a task is only visible under its own board, but every board
//!   shares the profile file. An explicit `db` naming any other file is refused.
//! - Only the `tasks` / `task_runs` / `task_events` subset `kanban.run` needs:
//!   no links, comments, attachments, gates or workflow routing.
//! - No dispatcher loop. [`KanbanStore::claim_next_due`] is the claim primitive
//!   (assigned task only, highest priority then oldest, one `BEGIN IMMEDIATE`
//!   transaction, upstream's 15-minute claim TTL). Expired claims are reclaimed
//!   lazily at the start of every claim, and the gateway settles its admitted
//!   claims (see `complete_claim` / `fail_claim`) when their turns end.
//! - Claim expiry is enforced on every validation: a running claim whose
//!   `claim_expires` has passed (either row) is stale, even though upstream's
//!   admission path leaves reclamation to its dispatcher sweep.
//!
//! Errors mirror upstream's `AuthorityRefusal` reasons: a bad slug, an unreadable
//! or missing board file is an invalid claim; a claim that is unknown, not
//! running, superseded, lock-mismatched or expired is a stale claim.
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Upstream's default claim TTL (`DEFAULT_CLAIM_TTL_SECONDS`).
pub const CLAIM_TTL_SECONDS: i64 = 15 * 60;

#[derive(Debug)]
pub enum KanbanError {
    InvalidSlug(String),
    InvalidClaim(String),
    StaleClaim(String),
    /// A store failure (IO, SQLite, corruption), never a claim refusal:
    /// callers must not report these to clients as claim errors.
    Storage(String),
}

impl fmt::Display for KanbanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            KanbanError::InvalidSlug(message)
            | KanbanError::InvalidClaim(message)
            | KanbanError::StaleClaim(message)
            | KanbanError::Storage(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for KanbanError {}

/// Trim + lowercase a board slug and validate it, exactly as upstream's
/// `_normalize_board_slug`: 1-64 chars, `[a-z0-9]` first, then `[a-z0-9-_]`.
pub fn normalize_board_slug(slug: &str) -> Result<String, KanbanError> {
    let normalized = slug.trim().to_lowercase();
    let valid = (1..=64).contains(&normalized.len())
        && normalized.chars().enumerate().all(|(index, c)| {
            if index == 0 {
                c.is_ascii_lowercase() || c.is_ascii_digit()
            } else {
                c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_'
            }
        });
    if !valid {
        return Err(KanbanError::InvalidSlug(format!(
            "invalid board slug {slug:?}: must be 1-64 chars, lowercase alphanumerics / hyphens / underscores, not starting with '-' or '_'"
        )));
    }
    Ok(normalized)
}

/// The durable request identity of one dispatcher attempt, upstream's
/// `kanban:` prefix over the compact JSON `[board, task_id, run_id]` array.
/// Retry of the same attempt reuses it, so the same session and receipt return.
pub fn request_id_for(board: &str, task_id: &str, run_id: i64) -> String {
    format!(
        "kanban:{}",
        serde_json::json!([board, task_id, run_id]).to_string()
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewTask<'a> {
    pub board: &'a str,
    pub title: &'a str,
    pub body: Option<&'a str>,
    pub assignee: Option<&'a str>,
    pub priority: i64,
    pub created_by: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Task {
    pub id: String,
    pub board: String,
    pub title: String,
    pub body: Option<String>,
    pub assignee: Option<String>,
    pub status: String,
    pub priority: i64,
    pub created_at: i64,
    pub claim_lock: Option<String>,
    pub claim_expires: Option<i64>,
    pub current_run_id: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimedTask {
    pub task: Task,
    pub run_id: i64,
    pub claim_lock: String,
    pub claim_expires: i64,
}

/// The validated card a running claim runs: task row plus its current run id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedClaim {
    pub task: Task,
    pub run_id: i64,
}

/// Title/body/assignee of a stored card, for rebuilding the worker prompt on a
/// retry that was recorded but never admitted (no claim checks).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskCard {
    pub title: String,
    pub body: Option<String>,
    pub assignee: Option<String>,
}

/// The `owner_admitted` marker: which session one attempt was admitted to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerAdmission {
    pub session_id: String,
    pub request_id: String,
    pub claim_lock: Option<String>,
    pub db: Option<String>,
}

const SCHEMA: &str = "\
CREATE TABLE IF NOT EXISTS tasks (
    id TEXT PRIMARY KEY,
    board TEXT NOT NULL,
    title TEXT NOT NULL,
    body TEXT,
    assignee TEXT,
    status TEXT NOT NULL,
    priority INTEGER NOT NULL DEFAULT 0,
    created_by TEXT,
    created_at INTEGER NOT NULL,
    started_at INTEGER,
    claim_lock TEXT,
    claim_expires INTEGER,
    current_run_id INTEGER
);
CREATE TABLE IF NOT EXISTS task_runs (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    task_id TEXT NOT NULL,
    status TEXT NOT NULL,
    claim_lock TEXT,
    claim_expires INTEGER,
    started_at INTEGER NOT NULL,
    ended_at INTEGER
);
CREATE TABLE IF NOT EXISTS task_events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    task_id TEXT NOT NULL,
    run_id INTEGER,
    kind TEXT NOT NULL,
    payload TEXT,
    created_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_kanban_tasks_claim
    ON tasks(board, status, assignee, priority DESC, created_at);
CREATE INDEX IF NOT EXISTS idx_kanban_events_task_run_kind
    ON task_events(task_id, run_id, kind, id DESC);";

fn invalid(message: impl Into<String>) -> KanbanError {
    KanbanError::InvalidClaim(message.into())
}

fn storage(message: impl Into<String>) -> KanbanError {
    KanbanError::Storage(message.into())
}

/// A symlinked board file would make this profile read and write another
/// profile's board, so refuse it like the library refuses a symlinked
/// sessions directory.
fn refuse_symlink(path: &Path) -> Result<(), KanbanError> {
    if let Ok(metadata) = std::fs::symlink_metadata(path)
        && metadata.file_type().is_symlink()
    {
        return Err(storage(
            "kanban board file must not be a symbolic link",
        ));
    }
    Ok(())
}

fn stale(message: impl Into<String>) -> KanbanError {
    KanbanError::StaleClaim(message.into())
}

fn unique_suffix() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!(
        "{nanos:x}-{:x}-{:x}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

fn configure(conn: &Connection) -> Result<(), KanbanError> {
    conn.busy_timeout(std::time::Duration::from_secs(5))
        .map_err(|error| storage(error.to_string()))?;
    Ok(())
}

fn open_write(path: &Path) -> Result<Connection, KanbanError> {
    refuse_symlink(path)?;
    let conn = Connection::open(path).map_err(|error| storage(error.to_string()))?;
    configure(&conn)?;
    conn.pragma_update(None, "journal_mode", "WAL")
        .map_err(|error| storage(error.to_string()))?;
    conn.execute_batch(SCHEMA)
        .map_err(|error| storage(error.to_string()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(conn)
}

/// Read-only validation never creates the board file: upstream opens the board
/// read-only and a missing file is an invalid claim, not an empty board.
fn open_read(path: &Path) -> Result<Connection, KanbanError> {
    if !path.is_file() {
        return Err(invalid("kanban board file does not exist"));
    }
    refuse_symlink(path)?;
    let conn = Connection::open(path).map_err(|error| storage(error.to_string()))?;
    configure(&conn)?;
    Ok(conn)
}

fn task_from_row(row: &rusqlite::Row<'_>) -> Result<Task, rusqlite::Error> {
    Ok(Task {
        id: row.get("id")?,
        board: row.get("board")?,
        title: row.get("title")?,
        body: row.get("body")?,
        assignee: row.get("assignee")?,
        status: row.get("status")?,
        priority: row.get("priority")?,
        created_at: row.get("created_at")?,
        claim_lock: row.get("claim_lock")?,
        claim_expires: row.get("claim_expires")?,
        current_run_id: row.get("current_run_id")?,
    })
}

const TASK_COLUMNS: &str =
    "id, board, title, body, assignee, status, priority, created_at, claim_lock, claim_expires, current_run_id";

fn append_event(
    conn: &Connection,
    task_id: &str,
    run_id: Option<i64>,
    kind: &str,
    payload: &serde_json::Value,
    now: i64,
) -> Result<(), KanbanError> {
    conn.execute(
        "INSERT INTO task_events(task_id, run_id, kind, payload, created_at) VALUES (?, ?, ?, ?, ?)",
        params![task_id, run_id, kind, payload.to_string(), now],
    )
    .map_err(|error| storage(error.to_string()))?;
    Ok(())
}

fn parse_admission(payload: Option<String>) -> Result<Option<OwnerAdmission>, KanbanError> {
    let Some(payload) = payload else { return Ok(None) };
    let value: serde_json::Value =
        serde_json::from_str(&payload).map_err(|_| invalid("owner_admitted payload is unreadable"))?;
    let text = |key: &str| value[key].as_str().map(str::to_owned);
    let (Some(session_id), Some(request_id)) = (text("session_id"), text("request_id")) else {
        return Err(invalid("owner_admitted payload is incomplete"));
    };
    Ok(Some(OwnerAdmission {
        session_id,
        request_id,
        claim_lock: text("claim_lock"),
        db: text("db"),
    }))
}

fn latest_admission(

    conn: &Connection,
    task_id: &str,
    run_id: i64,
) -> Result<Option<OwnerAdmission>, KanbanError> {
    let payload: Option<String> = conn
        .query_row(
            "SELECT payload FROM task_events WHERE task_id = ? AND run_id = ? AND kind = 'owner_admitted' ORDER BY id DESC LIMIT 1",
            params![task_id, run_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| storage(error.to_string()))?;
    parse_admission(payload)
}

/// The current-claim checks shared by validation and by recording an admission
/// inside its write transaction: task and run both `running`, the run is the
/// task's current run, both claim locks agree with the caller's, neither claim
/// has expired, and any saved `owner_admitted` marker names this exact attempt
/// (`kanban:[board,task_id,run_id]`). Unknown rows fail as stale, like upstream's
/// `get_task`/run lookup miss; an unreadable marker payload is an invalid claim.
fn check_running_claim(
    conn: &Connection,
    board: &str,
    task_id: &str,
    run_id: i64,
    claim_lock: &str,
    now: i64,
) -> Result<Task, KanbanError> {
    let task: Option<Task> = conn
        .query_row(
            &format!("SELECT {TASK_COLUMNS} FROM tasks WHERE id = ?"),
            params![task_id],
            task_from_row,
        )
        .optional()
        .map_err(|error| storage(error.to_string()))?;
    let Some(task) = task else {
        return Err(stale("kanban task does not exist on this board"));
    };
    if task.board != board {
        return Err(stale("kanban task does not exist on this board"));
    }
    let run: Option<(String, String, Option<String>)> = conn
        .query_row(
            "SELECT task_id, status, claim_lock FROM task_runs WHERE id = ?",
            params![run_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(|error| storage(error.to_string()))?;
    let Some((run_task_id, run_status, run_lock)) = run else {
        return Err(stale("kanban run does not exist"));
    };
    if task.status != "running"
        || run_status != "running"
        || task.current_run_id != Some(run_id)
        || run_task_id != task.id
        || task.claim_lock.as_deref() != Some(claim_lock)
        || run_lock.as_deref() != task.claim_lock.as_deref()
    {
        return Err(stale("kanban claim is no longer current"));
    }
    // Expiry is part of currency: upstream's dispatcher reclaims expired claims
    // on its sweep, but an admission must never bind to one that has lapsed.
    let run_expires: Option<i64> = conn
        .query_row(
            "SELECT claim_expires FROM task_runs WHERE id = ?",
            params![run_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| storage(error.to_string()))?
        .flatten();
    if task.claim_expires.is_none_or(|expires| expires <= now)
        || run_expires.is_none_or(|expires| expires <= now)
    {
        return Err(stale("kanban claim has expired"));
    }
    if let Some(saved) = latest_admission(conn, task_id, run_id)? {
        if saved.request_id != request_id_for(board, task_id, run_id) {
            return Err(stale("kanban claim was admitted under a different attempt"));
        }
    }
    Ok(task)
}

/// One profile's board file. Clones are not needed: every operation opens its
/// own connection, so concurrent callers serialize on SQLite locks.
#[derive(Debug, Clone)]
pub struct KanbanStore {
    path: PathBuf,
    root: PathBuf,
}

/// Insert one `ready` task plus its `created` event in one immediate
/// transaction. `Ok(false)` means the generated id collided with an existing
/// row (UNIQUE constraint), so the caller retries with a fresh id.
fn try_insert_task(
    conn: &mut Connection,
    id: &str,
    board: &str,
    title: &str,
    body: Option<&str>,
    assignee: Option<&str>,
    priority: i64,
    created_by: Option<&str>,
    now: i64,
) -> Result<bool, KanbanError> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| storage(error.to_string()))?;
    match tx.execute(
        "INSERT INTO tasks(id, board, title, body, assignee, status, priority, created_by, created_at) VALUES (?, ?, ?, ?, ?, 'ready', ?, ?, ?)",
        params![id, board, title, body, assignee, priority, created_by, now],
    ) {
        Ok(_) => {
            append_event(
                &tx,
                id,
                None,
                "created",
                &serde_json::json!({"assignee": assignee, "status": "ready"}),
                now,
            )?;
            tx.commit().map_err(|error| storage(error.to_string()))?;
            Ok(true)
        }
        Err(error) if error.to_string().contains("UNIQUE constraint failed") => Ok(false),
        Err(error) => Err(storage(error.to_string())),
    }
}

impl KanbanStore {
    /// A store over an explicit file (tests, and the profile constructor below).
    pub fn new(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let root = path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        Self { path, root }
    }

    /// The store for one profile: `<root>/kanban.db`. An explicit `db` is only
    /// accepted when it resolves to that exact file; naming any other file is
    /// refused, because Mercury serves one board file per profile, never the
    /// cross-profile bus upstream dispatches over.
    pub fn for_profile(root: &Path, db: Option<&str>) -> Result<Self, KanbanError> {
        let root = std::fs::canonicalize(root)
            .map_err(|error| invalid(format!("profile directory is unavailable: {error}")))?;
        let path = root.join("kanban.db");
        if let Some(db) = db {
            let named = std::fs::canonicalize(db)
                .map_err(|_| invalid("kanban db path does not exist"))?;
            let expected = std::fs::canonicalize(&path)
                .map_err(|_| invalid("kanban db path does not exist"))?;
            if named != expected {
                return Err(invalid("kanban db names a file outside this profile"));
            }
        }
        Ok(Self { path, root })
    }

    pub fn db_path(&self) -> &Path {
        &self.path
    }

    /// Create a `ready` task on a board and record its `created` event.
    /// `now` is epoch seconds, supplied by the caller so claim expiry is
    /// deterministic in tests.
    pub fn create_task(&self, new: &NewTask<'_>, now: i64) -> Result<Task, KanbanError> {
        let board = normalize_board_slug(new.board)?;
        let title = new.title.trim();
        if title.is_empty() {
            return Err(invalid("title is required"));
        }
        let assignee = new.assignee.map(str::trim).filter(|value| !value.is_empty());
        let body = new.body.map(str::to_owned);
        let mut conn = open_write(&self.path)?;
        // Retry once on the unlikely id collision, like upstream.
        for _ in 0..2 {
            let id = format!("t-{}", unique_suffix());
            if try_insert_task(
                &mut conn,
                &id,
                &board,
                title,
                body.as_deref(),
                assignee,
                new.priority,
                new.created_by,
                now,
            )? {
                return Ok(Task {
                    id,
                    board,
                    title: title.to_owned(),
                    body,
                    assignee: assignee.map(str::to_owned),
                    status: "ready".to_owned(),
                    priority: new.priority,
                    created_at: now,
                    claim_lock: None,
                    claim_expires: None,
                    current_run_id: None,
                });
            }
        }
        Err(invalid("could not allocate a task id"))
    }

    /// Claim the next due task for one assignee on one board: highest priority,
    /// then oldest. Only `ready` tasks assigned to `assignee` are eligible, and
    /// the pick, the run row and the task update share one write transaction,
    /// so a task is claimed exactly once. Returns `None` when nothing is due.
    /// Expired `running` claims on the board are reclaimed to `ready` first
    /// (see [`KanbanStore::reclaim_expired`]), so a lapsed claim is due again
    /// here instead of sticking in `running` forever.
    pub fn claim_next_due(
        &self,
        board: &str,
        assignee: &str,
        now: i64,
    ) -> Result<Option<ClaimedTask>, KanbanError> {
        let board = normalize_board_slug(board)?;
        let assignee = assignee.trim();
        self.reclaim_expired(&board, now)?;
        let mut conn = open_write(&self.path)?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| storage(error.to_string()))?;
        let task_id: Option<String> = tx
            .query_row(
                "SELECT id FROM tasks WHERE board = ? AND status = 'ready' AND assignee = ? \
                 ORDER BY priority DESC, created_at ASC, id ASC LIMIT 1",
                params![board, assignee],
                |row| row.get(0),
            )
            .optional()
            .map_err(|error| storage(error.to_string()))?;
        let Some(task_id) = task_id else {
            return Ok(None);
        };
        let claim_lock = format!("claim-{}", unique_suffix());
        let expires = now + CLAIM_TTL_SECONDS;
        tx.execute(
            "INSERT INTO task_runs(task_id, status, claim_lock, claim_expires, started_at) \
             VALUES (?, 'running', ?, ?, ?)",
            params![task_id, claim_lock, expires, now],
        )
        .map_err(|error| storage(error.to_string()))?;
        let run_id = tx.last_insert_rowid();
        let updated = tx
            .execute(
                "UPDATE tasks SET status = 'running', claim_lock = ?, claim_expires = ?, \
                 current_run_id = ?, started_at = ? WHERE id = ? AND status = 'ready'",
                params![claim_lock, expires, run_id, now, task_id],
            )
            .map_err(|error| storage(error.to_string()))?;
        if updated != 1 {
            // Lost the race inside the transaction: roll back by dropping `tx`.
            return Ok(None);
        }
        append_event(
            &tx,
            &task_id,
            Some(run_id),
            "claimed",
            &serde_json::json!({"claim_lock": claim_lock, "expires": expires}),
            now,
        )?;
        let task = tx
            .query_row(
                &format!("SELECT {TASK_COLUMNS} FROM tasks WHERE id = ?"),
                params![task_id],
                task_from_row,
            )
            .map_err(|error| storage(error.to_string()))?;
        tx.commit().map_err(|error| storage(error.to_string()))?;
        Ok(Some(ClaimedTask {
            task,
            run_id,
            claim_lock,
            claim_expires: expires,
        }))
    }

    /// Validate one dispatcher's claim without writing: the task and run are
    /// running and current, both claim locks match, neither expiry has passed,
    /// and any saved admission marker names this exact attempt.
    pub fn validate_running_claim(
        &self,
        board: &str,
        task_id: &str,
        run_id: i64,
        claim_lock: &str,
        now: i64,
    ) -> Result<ValidatedClaim, KanbanError> {
        let board = normalize_board_slug(board)?;
        let mut conn = open_read(&self.path)?;
        // One read snapshot for the whole check: task, run, and expiry must
        // be read as of the same instant, not torn across separate queries.
        let tx = conn
            .transaction()
            .map_err(|error| storage(error.to_string()))?;
        let task = check_running_claim(&tx, &board, task_id, run_id, claim_lock, now)?;
        Ok(ValidatedClaim { task, run_id })
    }

    /// The stored card for prompt rebuilding on a recorded-but-unadmitted retry.
    pub fn get_task_card(&self, task_id: &str) -> Result<Option<TaskCard>, KanbanError> {
        let conn = open_read(&self.path)?;
        let card: Option<TaskCard> = conn
            .query_row(
                "SELECT title, body, assignee FROM tasks WHERE id = ?",
                params![task_id],
                |row| {
                    Ok(TaskCard {
                        title: row.get(0)?,
                        body: row.get(1)?,
                        assignee: row.get(2)?,
                    })
                },
            )
            .optional()
            .map_err(|error| storage(error.to_string()))?;
        Ok(card)
    }

    /// The latest `owner_admitted` marker for one attempt, if it was recorded.
    pub fn owner_admission(
        &self,
        task_id: &str,
        run_id: i64,
    ) -> Result<Option<OwnerAdmission>, KanbanError> {
        let conn = open_read(&self.path)?;
        latest_admission(&conn, task_id, run_id)
    }

    /// Record that the gateway owner admitted this attempt into `session_id`.
    /// The claim is revalidated inside the same write transaction that appends
    /// the marker, so a claim reclaimed or expired after validation never
    /// reaches admission. Recording the same attempt into the same session is
    /// idempotent; a marker for another session is a stale claim.
    pub fn record_owner_admitted(
        &self,
        board: &str,
        task_id: &str,
        run_id: i64,
        claim_lock: &str,
        session_id: &str,
        request_id: &str,
        now: i64,
    ) -> Result<(), KanbanError> {
        let board = normalize_board_slug(board)?;
        let mut conn = open_write(&self.path)?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| storage(error.to_string()))?;
        check_running_claim(&tx, &board, task_id, run_id, claim_lock, now)?;
        if let Some(saved) = latest_admission(&tx, task_id, run_id)? {
            if saved.session_id != session_id || saved.request_id != request_id {
                return Err(stale("kanban claim was admitted to a different session"));
            }
            return Ok(());
        }
        append_event(
            &tx,
            task_id,
            Some(run_id),
            "owner_admitted",
            &serde_json::json!({
                "db": self.root.to_string_lossy(),
                "session_id": session_id,
                "request_id": request_id,
                "claim_lock": claim_lock,
                "pid": std::process::id(),
            }),
            now,
        )?;
        tx.commit().map_err(|error| storage(error.to_string()))?;
        Ok(())
    }

    /// Settle one running claim inside a single `BEGIN IMMEDIATE` transaction,
    /// guarded by the same checks as validation (task and run `running`, the
    /// run is current, both claim locks match the caller's, neither expiry
    /// has passed). The winner ends the run, moves the task to `task_status`
    /// with its claim fields cleared, and records the settle event; the loser
    /// of a settle race — already settled, reclaimed, or expired — gets
    /// `StaleClaim` and changes nothing.
    fn settle_claim(
        &self,
        board: &str,
        task_id: &str,
        run_id: i64,
        claim_lock: &str,
        task_status: &str,
        run_status: &str,
        event_kind: &str,
        payload: serde_json::Value,
        now: i64,
    ) -> Result<(), KanbanError> {
        let board = normalize_board_slug(board)?;
        let mut conn = open_write(&self.path)?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| storage(error.to_string()))?;
        check_running_claim(&tx, &board, task_id, run_id, claim_lock, now)?;
        let ended_run = tx
            .execute(
                "UPDATE task_runs SET status = ?, ended_at = ? \
                 WHERE id = ? AND status = 'running' AND claim_lock = ?",
                params![run_status, now, run_id, claim_lock],
            )
            .map_err(|error| storage(error.to_string()))?;
        let updated_task = tx
            .execute(
                "UPDATE tasks SET status = ?, claim_lock = NULL, claim_expires = NULL, \
                 current_run_id = NULL \
                 WHERE id = ? AND status = 'running' AND claim_lock = ? AND current_run_id = ?",
                params![task_status, task_id, claim_lock, run_id],
            )
            .map_err(|error| storage(error.to_string()))?;
        // Separate guards (not one `||`) so each refused update is
        // pinned by its own stale-claim refusal even though the
        // currency check above makes a partial miss unreachable today.
        if ended_run != 1 {
            return Err(stale("kanban claim is no longer current"));
        }
        if updated_task != 1 {
            return Err(stale("kanban claim is no longer current"));
        }
        append_event(&tx, task_id, Some(run_id), event_kind, &payload, now)?;
        tx.commit().map_err(|error| storage(error.to_string()))?;
        Ok(())
    }

    /// Complete a running claim: the task becomes `done`, its run ends as
    /// `completed`, and `result` is recorded in the `completed` event payload
    /// (the schema has no result column). A stale lock, run, or expired claim
    /// refuses as `StaleClaim`, like validation.
    pub fn complete_claim(
        &self,
        board: &str,
        task_id: &str,
        run_id: i64,
        claim_lock: &str,
        result: &serde_json::Value,
        now: i64,
    ) -> Result<(), KanbanError> {
        self.settle_claim(
            board,
            task_id,
            run_id,
            claim_lock,
            "done",
            "completed",
            "completed",
            serde_json::json!({"result": result}),
            now,
        )
    }

    /// Fail a running claim: the task becomes `blocked` (never back to
    /// `ready`, so a failing task cannot hot-loop through the dispatcher),
    /// its run ends as `failed`, and `error` is recorded in the `failed`
    /// event payload. A stale lock, run, or expired claim refuses as
    /// `StaleClaim`, like validation.
    pub fn fail_claim(
        &self,
        board: &str,
        task_id: &str,
        run_id: i64,
        claim_lock: &str,
        error: &str,
        now: i64,
    ) -> Result<(), KanbanError> {
        self.settle_claim(
            board,
            task_id,
            run_id,
            claim_lock,
            "blocked",
            "failed",
            "failed",
            serde_json::json!({"error": error}),
            now,
        )
    }

    /// Reclaim every expired `running` claim on one board: the task returns
    /// to `ready` with its claim fields cleared, its run ends as `reclaimed`,
    /// and a `reclaimed` event is recorded. A claim is expired when either
    /// row's `claim_expires` has passed (or is missing), mirroring validation.
    /// Returns how many tasks were reclaimed. `claim_next_due` calls this
    /// first, so expiry alone makes a stuck task due again; it is also safe
    /// to call on its own. Settled tasks (`done` / `blocked`) are untouched.
    pub fn reclaim_expired(&self, board: &str, now: i64) -> Result<usize, KanbanError> {
        let board = normalize_board_slug(board)?;
        let mut conn = open_write(&self.path)?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| storage(error.to_string()))?;
        let running: Vec<(String, Option<i64>, Option<i64>)> = {
            let mut stmt = tx
                .prepare(
                    "SELECT id, claim_expires, current_run_id FROM tasks \
                     WHERE board = ? AND status = 'running'",
                )
                .map_err(|error| storage(error.to_string()))?;
            let rows = stmt
                .query_map(params![board], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })
                .map_err(|error| storage(error.to_string()))?;
            let mut collected = Vec::new();
            for row in rows {
                collected.push(row.map_err(|error| storage(error.to_string()))?);
            }
            collected
        };
        let mut reclaimed = 0;
        for (task_id, task_expires, current_run_id) in running {
            let run_expires: Option<i64> = match current_run_id {
                Some(run_id) => tx
                    .query_row(
                        "SELECT claim_expires FROM task_runs WHERE id = ?",
                        params![run_id],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(|error| storage(error.to_string()))?
                    .flatten(),
                None => None,
            };
            let run_expired =
                current_run_id.is_some() && run_expires.is_none_or(|expires| expires <= now);
            if !task_expires.is_none_or(|expires| expires <= now) && !run_expired {
                continue;
            }
            if let Some(run_id) = current_run_id {
                tx.execute(
                    "UPDATE task_runs SET status = 'reclaimed', ended_at = ? \
                     WHERE id = ? AND status = 'running'",
                    params![now, run_id],
                )
                .map_err(|error| storage(error.to_string()))?;
            }
            let updated = tx
                .execute(
                    "UPDATE tasks SET status = 'ready', claim_lock = NULL, \
                     claim_expires = NULL, current_run_id = NULL \
                     WHERE id = ? AND status = 'running'",
                    params![task_id],
                )
                .map_err(|error| storage(error.to_string()))?;
            if updated != 1 {
                continue;
            }
            append_event(
                &tx,
                &task_id,
                current_run_id,
                "reclaimed",
                &serde_json::json!({"reason": "claim_expired"}),
                now,
            )?;
            reclaimed += 1;
        }
        tx.commit().map_err(|error| storage(error.to_string()))?;
        Ok(reclaimed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_store() -> (tempfile::TempDir, KanbanStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = KanbanStore::new(dir.path().join("kanban.db"));
        (dir, store)
    }

    fn task<'a>(board: &'a str, title: &'a str, assignee: Option<&'a str>, priority: i64) -> NewTask<'a> {
        NewTask {
            board,
            title,
            body: Some("body text"),
            assignee,
            priority,
            created_by: None,
        }
    }

    #[test]
    fn slug_normalizes_like_upstream_and_refuses_escapes() {
        assert_eq!(normalize_board_slug("default").unwrap(), "default");
        assert_eq!(normalize_board_slug("  Work-Board_1 ").unwrap(), "work-board_1");
        assert_eq!(normalize_board_slug(&"a".repeat(64)).unwrap().len(), 64);
        let too_long = "a".repeat(65);
        for slug in [
            "",
            "   ",
            "../evil",
            "..",
            "a/b",
            "a\\b",
            "-leading",
            "_leading",
            "has space",
            "has.dot",
            "unicodé",
            too_long.as_str(),
        ] {
            assert!(
                matches!(normalize_board_slug(slug), Err(KanbanError::InvalidSlug(_))),
                "{slug:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_board_file_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.db");
        std::fs::write(&real, b"").unwrap();
        let link = dir.path().join("kanban.db");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let store = KanbanStore::new(&link);
        let error = store
            .create_task(&task("default", "x", Some("worker"), 0), 100)
            .unwrap_err();
        assert!(matches!(error, KanbanError::Storage(_)), "{error}");
        assert!(error.to_string().contains("symbolic link"), "{error}");
    }

    #[test]
    fn claim_picks_priority_then_oldest_assigned_only_and_only_once() {
        let (_dir, store) = temp_store();
        let low = store.create_task(&task("default", "low", Some("worker"), 0), 100).unwrap();
        let first = store.create_task(&task("default", "first", Some("worker"), 5), 110).unwrap();
        let second = store.create_task(&task("default", "second", Some("worker"), 5), 120).unwrap();
        let other = store.create_task(&task("default", "other", Some("someone-else"), 99), 90).unwrap();
        let unassigned = store
            .create_task(&NewTask { body: None, assignee: None, ..task("default", "free", None, 99) }, 80)
            .unwrap();

        let claimed = store.claim_next_due("default", "worker", 1_000).unwrap().unwrap();
        assert_eq!(claimed.task.id, first.id, "highest priority, oldest first");
        assert_eq!(claimed.claim_expires, 1_000 + CLAIM_TTL_SECONDS);
        assert_eq!(claimed.task.status, "running");
        assert_eq!(claimed.task.current_run_id, Some(claimed.run_id));

        let next = store.claim_next_due("default", "worker", 1_001).unwrap().unwrap();
        assert_eq!(next.task.id, second.id, "a claimed task is never claimed twice");
        assert_ne!(next.claim_lock, claimed.claim_lock);

        let last = store.claim_next_due("default", "worker", 1_002).unwrap().unwrap();
        assert_eq!(last.task.id, low.id);
        assert!(
            store.claim_next_due("default", "worker", 1_003).unwrap().is_none(),
            "other profiles' and unassigned tasks stay unclaimed"
        );
        // The skipped tasks are still there for their own assignee.
        assert_eq!(
            store.claim_next_due("default", "someone-else", 1_004).unwrap().unwrap().task.id,
            other.id
        );
        assert_eq!(unassigned.status, "ready");
        assert!(
            store.claim_next_due("other-board", "worker", 1_005).unwrap().is_none(),
            "boards do not share due tasks"
        );
    }

    #[test]
    fn validate_enforces_running_locks_board_and_expiry() {
        let (_dir, store) = temp_store();
        let created = store.create_task(&task("default", "card", Some("worker"), 0), 100).unwrap();
        let claimed = store.claim_next_due("default", "worker", 1_000).unwrap().unwrap();
        let expires = claimed.claim_expires;

        let valid = store
            .validate_running_claim("default", &created.id, claimed.run_id, &claimed.claim_lock, expires - 1)
            .unwrap();
        assert_eq!(valid.task.title, "card");
        assert_eq!(valid.task.body.as_deref(), Some("body text"));

        // Slug spelling normalizes before lookup, like upstream.
        assert!(store
            .validate_running_claim(" Default ", &created.id, claimed.run_id, &claimed.claim_lock, expires - 1)
            .is_ok());

        for (label, board, task_id, run_id, lock) in [
            ("wrong lock", "default", created.id.as_str(), claimed.run_id, "nope"),
            ("wrong run", "default", created.id.as_str(), claimed.run_id + 1, claimed.claim_lock.as_str()),
            ("unknown task", "default", "t-missing", claimed.run_id, claimed.claim_lock.as_str()),
            ("other board", "other", created.id.as_str(), claimed.run_id, claimed.claim_lock.as_str()),
        ] {
            let error = store
                .validate_running_claim(board, task_id, run_id, lock, expires - 1)
                .unwrap_err();
            assert!(
                matches!(error, KanbanError::StaleClaim(_)),
                "{label}: {error}"
            );
        }

        // Expiry is enforced: at claim_expires the claim has lapsed.
        let error = store
            .validate_running_claim("default", &created.id, claimed.run_id, &claimed.claim_lock, expires)
            .unwrap_err();
        assert!(matches!(error, KanbanError::StaleClaim(_)), "{error}");
        let error = store
            .validate_running_claim("default", &created.id, claimed.run_id, &claimed.claim_lock, expires + 60)
            .unwrap_err();
        assert!(matches!(error, KanbanError::StaleClaim(_)), "{error}");
    }

    #[test]
    fn record_owner_admitted_is_idempotent_and_revalidates() {
        let (_dir, store) = temp_store();
        let created = store.create_task(&task("default", "card", Some("worker"), 0), 100).unwrap();
        let claimed = store.claim_next_due("default", "worker", 1_000).unwrap().unwrap();
        let request_id = request_id_for("default", &created.id, claimed.run_id);
        assert_eq!(
            request_id,
            format!("kanban:[\"default\",\"{}\",{}]", created.id, claimed.run_id)
        );
        let now = 1_100;

        assert!(store.owner_admission(&created.id, claimed.run_id).unwrap().is_none());
        store
            .record_owner_admitted("default", &created.id, claimed.run_id, &claimed.claim_lock, "session-1", &request_id, now)
            .unwrap();
        let saved = store.owner_admission(&created.id, claimed.run_id).unwrap().unwrap();
        assert_eq!(saved.session_id, "session-1");
        assert_eq!(saved.request_id, request_id);
        assert_eq!(saved.claim_lock.as_deref(), Some(claimed.claim_lock.as_str()));

        // Same attempt, same session: idempotent. Another session: stale.
        store
            .record_owner_admitted("default", &created.id, claimed.run_id, &claimed.claim_lock, "session-1", &request_id, now)
            .unwrap();
        let error = store
            .record_owner_admitted("default", &created.id, claimed.run_id, &claimed.claim_lock, "session-2", &request_id, now)
            .unwrap_err();
        assert!(matches!(error, KanbanError::StaleClaim(_)), "{error}");

        // Validation still passes for the exact saved attempt...
        assert!(store
            .validate_running_claim("default", &created.id, claimed.run_id, &claimed.claim_lock, now)
            .is_ok());
        // ...but recording after expiry revalidates and refuses.
        let error = store
            .record_owner_admitted(
                "default",
                &created.id,
                claimed.run_id,
                &claimed.claim_lock,
                "session-1",
                &request_id,
                claimed.claim_expires,
            )
            .unwrap_err();
        assert!(matches!(error, KanbanError::StaleClaim(_)), "{error}");
    }

    #[test]
    fn a_marker_for_a_different_attempt_makes_the_claim_stale() {
        let (_dir, store) = temp_store();
        let created = store.create_task(&task("default", "card", Some("worker"), 0), 100).unwrap();
        let claimed = store.claim_next_due("default", "worker", 1_000).unwrap().unwrap();
        // A marker naming another request identity (upstream refuses this as a
        // stale claim): record it directly, then validation must refuse.
        store
            .record_owner_admitted(
                "default",
                &created.id,
                claimed.run_id,
                &claimed.claim_lock,
                "session-1",
                "kanban:[\"default\",\"other\",1]",
                1_100,
            )
            .unwrap();
        let error = store
            .validate_running_claim("default", &created.id, claimed.run_id, &claimed.claim_lock, 1_100)
            .unwrap_err();
        assert!(matches!(error, KanbanError::StaleClaim(_)), "{error}");
    }

    #[test]
    fn missing_board_file_is_an_invalid_claim_and_profile_db_is_pinned() {
        let dir = tempfile::tempdir().unwrap();
        let store = KanbanStore::for_profile(dir.path(), None).unwrap();
        assert_eq!(
            store.db_path(),
            std::fs::canonicalize(dir.path()).unwrap().join("kanban.db")
        );
        let error = store.validate_running_claim("default", "t-1", 1, "lock", 100).unwrap_err();
        assert!(matches!(error, KanbanError::InvalidClaim(_)), "{error}");
        assert!(!dir.path().join("kanban.db").exists(), "validation creates nothing");

        std::fs::write(dir.path().join("kanban.db"), []).unwrap();
        let other = dir.path().join("other.db");
        std::fs::write(&other, []).unwrap();
        let refused = KanbanStore::for_profile(dir.path(), Some(other.to_str().unwrap())).unwrap_err();
        assert!(matches!(refused, KanbanError::InvalidClaim(_)), "{refused}");
        let exact = dir.path().join("kanban.db");
        assert!(KanbanStore::for_profile(dir.path(), Some(exact.to_str().unwrap())).is_ok());
        let missing = dir.path().join("missing.db");
        let refused = KanbanStore::for_profile(dir.path(), Some(missing.to_str().unwrap())).unwrap_err();
        assert!(matches!(refused, KanbanError::InvalidClaim(_)), "{refused}");
    }

    fn task_row(
        store: &KanbanStore,
        task_id: &str,
    ) -> (String, Option<String>, Option<i64>, Option<i64>) {
        let conn = Connection::open(store.db_path()).unwrap();
        conn.query_row(
            "SELECT status, claim_lock, claim_expires, current_run_id FROM tasks WHERE id = ?",
            params![task_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap()
    }

    fn run_row(store: &KanbanStore, run_id: i64) -> (String, Option<i64>) {
        let conn = Connection::open(store.db_path()).unwrap();
        conn.query_row(
            "SELECT status, ended_at FROM task_runs WHERE id = ?",
            params![run_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap()
    }

    fn event_rows(store: &KanbanStore, task_id: &str) -> Vec<(i64, String, String)> {
        let conn = Connection::open(store.db_path()).unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT COALESCE(run_id, -1), kind, COALESCE(payload, '') \
                 FROM task_events WHERE task_id = ? ORDER BY id",
            )
            .unwrap();
        let rows = stmt
            .query_map(params![task_id], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .unwrap();
        rows.map(|row| row.unwrap()).collect()
    }

    #[test]
    fn complete_and_fail_settle_the_claim_exactly_once() {
        let (_dir, store) = temp_store();
        let created = store.create_task(&task("default", "card", Some("worker"), 0), 100).unwrap();
        let claimed = store.claim_next_due("default", "worker", 1_000).unwrap().unwrap();
        let now = 1_100;

        store
            .complete_claim(
                "default",
                &created.id,
                claimed.run_id,
                &claimed.claim_lock,
                &serde_json::json!({"text": "shipped"}),
                now,
            )
            .unwrap();
        assert_eq!(
            task_row(&store, &created.id),
            ("done".to_owned(), None, None, None),
            "completion clears the claim"
        );
        assert_eq!(run_row(&store, claimed.run_id), ("completed".to_owned(), Some(now)));
        let events = event_rows(&store, &created.id);
        let completed = events
            .iter()
            .find(|(_, kind, _)| kind == "completed")
            .unwrap();
        assert_eq!(completed.0, claimed.run_id);
        assert_eq!(completed.2, r#"{"result":{"text":"shipped"}}"#);

        // The loser of a double settle is stale, whichever way it tries.
        for error in [
            store
                .complete_claim("default", &created.id, claimed.run_id, &claimed.claim_lock, &serde_json::json!({}), now)
                .unwrap_err(),
            store
                .fail_claim("default", &created.id, claimed.run_id, &claimed.claim_lock, "late failure", now)
                .unwrap_err(),
        ] {
            assert!(matches!(error, KanbanError::StaleClaim(_)), "{error}");
        }
        // A settled task is never reclaimed and never due again.
        assert_eq!(store.reclaim_expired("default", claimed.claim_expires + 60).unwrap(), 0);
        assert_eq!(task_row(&store, &created.id).0, "done");
        assert!(store.claim_next_due("default", "worker", now).unwrap().is_none());

        // Failure blocks the task instead of returning it to `ready`.
        let created2 = store.create_task(&task("default", "fragile", Some("worker"), 0), 200).unwrap();
        let claimed2 = store.claim_next_due("default", "worker", 2_000).unwrap().unwrap();
        assert_eq!(claimed2.task.id, created2.id);
        store
            .fail_claim("default", &created2.id, claimed2.run_id, &claimed2.claim_lock, "boom", 2_100)
            .unwrap();
        assert_eq!(
            task_row(&store, &created2.id),
            ("blocked".to_owned(), None, None, None)
        );
        assert_eq!(run_row(&store, claimed2.run_id), ("failed".to_owned(), Some(2_100)));
        let failed = event_rows(&store, &created2.id)
            .into_iter()
            .find(|(_, kind, _)| kind == "failed")
            .unwrap();
        assert_eq!(failed.0, claimed2.run_id);
        assert_eq!(failed.2, r#"{"error":"boom"}"#);
        let error = store
            .fail_claim("default", &created2.id, claimed2.run_id, &claimed2.claim_lock, "again", 2_200)
            .unwrap_err();
        assert!(matches!(error, KanbanError::StaleClaim(_)), "{error}");
        assert!(
            store.claim_next_due("default", "worker", 2_200).unwrap().is_none(),
            "a blocked task does not hot-loop back to ready"
        );
    }

    #[test]
    fn settle_refuses_stale_lock_run_board_and_expired_claims() {
        let (_dir, store) = temp_store();
        let created = store.create_task(&task("default", "card", Some("worker"), 0), 100).unwrap();
        let claimed = store.claim_next_due("default", "worker", 1_000).unwrap().unwrap();
        let now = 1_100;

        for (label, board, task_id, run_id, lock) in [
            ("wrong lock", "default", created.id.as_str(), claimed.run_id, "nope"),
            ("wrong run", "default", created.id.as_str(), claimed.run_id + 1, claimed.claim_lock.as_str()),
            ("unknown task", "default", "t-missing", claimed.run_id, claimed.claim_lock.as_str()),
            ("other board", "other", created.id.as_str(), claimed.run_id, claimed.claim_lock.as_str()),
        ] {
            let error = store
                .complete_claim(board, task_id, run_id, lock, &serde_json::json!({}), now)
                .unwrap_err();
            assert!(matches!(error, KanbanError::StaleClaim(_)), "{label}: {error}");
            let error = store.fail_claim(board, task_id, run_id, lock, "boom", now).unwrap_err();
            assert!(matches!(error, KanbanError::StaleClaim(_)), "{label}: {error}");
        }
        // Refusals changed nothing: still running under the original claim.
        assert_eq!(task_row(&store, &created.id).0, "running");
        assert_eq!(run_row(&store, claimed.run_id), ("running".to_owned(), None));

        // Expiry is part of currency for settling too.
        for error in [
            store
                .complete_claim("default", &created.id, claimed.run_id, &claimed.claim_lock, &serde_json::json!({}), claimed.claim_expires)
                .unwrap_err(),
            store
                .fail_claim("default", &created.id, claimed.run_id, &claimed.claim_lock, "boom", claimed.claim_expires + 1)
                .unwrap_err(),
        ] {
            assert!(matches!(error, KanbanError::StaleClaim(_)), "{error}");
        }
        assert_eq!(task_row(&store, &created.id).0, "running");
    }

    #[test]
    fn reclaim_expired_returns_lapsed_claims_to_ready() {
        let (_dir, store) = temp_store();
        let created = store.create_task(&task("default", "card", Some("worker"), 0), 100).unwrap();
        let claimed = store.claim_next_due("default", "worker", 1_000).unwrap().unwrap();
        let expires = claimed.claim_expires;

        assert_eq!(store.reclaim_expired("default", expires - 1).unwrap(), 0);
        assert_eq!(task_row(&store, &created.id).0, "running");

        assert_eq!(store.reclaim_expired("default", expires).unwrap(), 1);
        assert_eq!(
            task_row(&store, &created.id),
            ("ready".to_owned(), None, None, None)
        );
        assert_eq!(run_row(&store, claimed.run_id), ("reclaimed".to_owned(), Some(expires)));
        let reclaimed = event_rows(&store, &created.id)
            .into_iter()
            .find(|(_, kind, _)| kind == "reclaimed")
            .unwrap();
        assert_eq!(reclaimed.0, claimed.run_id);
        assert_eq!(reclaimed.2, r#"{"reason":"claim_expired"}"#);
        // Reclaiming again finds nothing, and the old claim can no longer settle.
        assert_eq!(store.reclaim_expired("default", expires + 60).unwrap(), 0);
        let error = store
            .complete_claim("default", &created.id, claimed.run_id, &claimed.claim_lock, &serde_json::json!({}), expires - 1)
            .unwrap_err();
        assert!(matches!(error, KanbanError::StaleClaim(_)), "{error}");

        // The task is due again under a fresh run and lock.
        let again = store.claim_next_due("default", "worker", expires + 1).unwrap().unwrap();
        assert_eq!(again.task.id, created.id);
        assert_ne!(again.run_id, claimed.run_id);
        assert_ne!(again.claim_lock, claimed.claim_lock);
        assert_eq!(again.claim_expires, expires + 1 + CLAIM_TTL_SECONDS);

        // Lazy reclaim: letting this claim lapse is enough for the next claim
        // to pick the same task up, ending the lapsed run as reclaimed.
        let third = store
            .claim_next_due("default", "worker", again.claim_expires + 1)
            .unwrap()
            .unwrap();
        assert_eq!(third.task.id, created.id);
        assert_ne!(third.run_id, again.run_id);
        assert_eq!(run_row(&store, again.run_id).0, "reclaimed");
    }

    #[test]
    fn reclaim_expired_uses_either_expiry_clock() {
        // Task expiry lapsed, run expiry still future: reclaim fires on
        // the task clock alone.
        let (_dir, store, created, claimed) = claimed_store();
        tamper(
            &store,
            &format!(
                "UPDATE task_runs SET claim_expires = {} WHERE id = {}",
                claimed.claim_expires + 3600,
                claimed.run_id
            ),
        );
        assert_eq!(store.reclaim_expired("default", claimed.claim_expires).unwrap(), 1);
        assert_eq!(task_row(&store, &created.id).0, "ready");

        // Run expiry lapsed, task expiry still future: reclaim fires on
        // the run clock alone.
        let (_dir, store, created, claimed) = claimed_store();
        tamper(
            &store,
            &format!(
                "UPDATE tasks SET claim_expires = {} WHERE id = '{}'",
                claimed.claim_expires + 3600,
                created.id
            ),
        );
        assert_eq!(store.reclaim_expired("default", claimed.claim_expires).unwrap(), 1);
        assert_eq!(task_row(&store, &created.id).0, "ready");
        assert_eq!(run_row(&store, claimed.run_id).0, "reclaimed");
    }

    fn claimed_store() -> (tempfile::TempDir, KanbanStore, Task, ClaimedTask) {
        let (dir, store) = temp_store();
        let created = store.create_task(&task("default", "card", Some("worker"), 0), 100).unwrap();
        let claimed = store.claim_next_due("default", "worker", 1_000).unwrap().unwrap();
        (dir, store, created, claimed)
    }

    fn tamper(store: &KanbanStore, sql: &str) {
        Connection::open(&store.path).unwrap().execute_batch(sql).unwrap();
    }

    fn assert_stale(store: &KanbanStore, created: &Task, claimed: &ClaimedTask, now: i64) {
        let error = store
            .validate_running_claim("default", &created.id, claimed.run_id, &claimed.claim_lock, now)
            .unwrap_err();
        assert!(matches!(error, KanbanError::StaleClaim(_)), "{error}");
    }

    #[test]
    fn configure_sets_the_busy_timeout() {
        let conn = Connection::open_in_memory().unwrap();
        // rusqlite itself defaults busy_timeout to 5s on open; zero it first
        // so this assertion can only pass if configure() sets it.
        conn.busy_timeout(std::time::Duration::ZERO).unwrap();
        configure(&conn).unwrap();
        let timeout: i64 = conn.query_row("PRAGMA busy_timeout", [], |row| row.get(0)).unwrap();
        assert_eq!(timeout, 5_000);
    }

    #[test]
    fn get_task_card_reads_the_stored_card_and_misses_unknown_ids() {
        let (_dir, store) = temp_store();
        let created = store.create_task(&task("default", "card", Some("worker"), 0), 100).unwrap();
        let card = store.get_task_card(&created.id).unwrap().unwrap();
        assert_eq!(card.title, "card");
        assert_eq!(card.body.as_deref(), Some("body text"));
        assert_eq!(card.assignee.as_deref(), Some("worker"));
        assert!(store.get_task_card("t-missing").unwrap().is_none());
    }

    #[test]
    fn validate_rejects_each_single_broken_claim_condition() {
        // Untouched claim validates.
        let (_dir, store, created, claimed) = claimed_store();
        assert!(store
            .validate_running_claim("default", &created.id, claimed.run_id, &claimed.claim_lock, 1_100)
            .is_ok());

        // Only the task is no longer running.
        let (_dir, store, created, claimed) = claimed_store();
        tamper(&store, &format!("UPDATE tasks SET status = 'ready' WHERE id = '{}'", created.id));
        assert_stale(&store, &created, &claimed, 1_100);

        // Only the run is no longer running.
        let (_dir, store, created, claimed) = claimed_store();
        tamper(&store, &format!("UPDATE task_runs SET status = 'done' WHERE id = {}", claimed.run_id));
        assert_stale(&store, &created, &claimed, 1_100);

        // Only the task's current-run pointer moved.
        let (_dir, store, created, claimed) = claimed_store();
        tamper(&store, &format!("UPDATE tasks SET current_run_id = 999999 WHERE id = '{}'", created.id));
        assert_stale(&store, &created, &claimed, 1_100);

        // Only the run row names a different task.
        let (_dir, store, created, claimed) = claimed_store();
        tamper(&store, &format!("UPDATE task_runs SET task_id = 't-other' WHERE id = {}", claimed.run_id));
        assert_stale(&store, &created, &claimed, 1_100);

        // Only the run's claim lock differs from the task's.
        let (_dir, store, created, claimed) = claimed_store();
        tamper(&store, &format!("UPDATE task_runs SET claim_lock = 'other-lock' WHERE id = {}", claimed.run_id));
        assert_stale(&store, &created, &claimed, 1_100);

        // Only the task expiry has passed.
        let (_dir, store, created, claimed) = claimed_store();
        tamper(&store, &format!("UPDATE tasks SET claim_expires = 1099 WHERE id = '{}'", created.id));
        assert_stale(&store, &created, &claimed, 1_100);

        // Only the run expiry has passed.
        let (_dir, store, created, claimed) = claimed_store();
        tamper(&store, &format!("UPDATE task_runs SET claim_expires = 1099 WHERE id = {}", claimed.run_id));
        assert_stale(&store, &created, &claimed, 1_100);
    }

    #[test]
    fn try_insert_task_reports_id_collision_without_error() {
        let (_dir, store) = temp_store();
        let created = store.create_task(&task("default", "card", Some("worker"), 0), 100).unwrap();
        let mut conn = open_write(&store.path).unwrap();
        let collision = try_insert_task(&mut conn, &created.id, "default", "dup", None, None, 0, None, 200);
        assert_eq!(collision.unwrap(), false);
        let inserted = try_insert_task(&mut conn, "t-manual-1", "default", "manual", Some("body"), Some("worker"), 3, None, 200);
        assert_eq!(inserted.unwrap(), true);
        let card = store.get_task_card("t-manual-1").unwrap().unwrap();
        assert_eq!(card.title, "manual");

        // A non-UNIQUE failure is a storage error, never a silent collision.
        let mut broken = Connection::open_in_memory().unwrap();
        broken.execute_batch(SCHEMA).unwrap();
        broken.execute_batch("DROP TABLE tasks").unwrap();
        let error = try_insert_task(&mut broken, "t-x", "default", "x", None, None, 0, None, 200).unwrap_err();
        assert!(matches!(error, KanbanError::Storage(_)), "{error}");
    }
}
