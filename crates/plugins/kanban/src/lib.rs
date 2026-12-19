//! The optional Kanban worker queue. One immediate transaction covers the
//! board, its claims and its event history. No database is opened at startup.
mod board;
mod evidence;
#[cfg(any(test, feature = "github-checks"))]
mod github;
#[cfg(test)]
mod tests;

use anyhow::{Context, Result, ensure};
use board::{Board, Command};
use mercury_gateway_core::stock_plugins::{WorkerAction, WorkerPlugin, WorkerReport};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use serde_json::Value;
use std::{fs, path::Path, time::Duration};

pub const PLUGIN: WorkerPlugin = WorkerPlugin {
    enabled,
    methods: &[
        "kanban.board.create",
        "kanban.card.create",
        "kanban.list",
        "kanban.claim",
        "kanban.run",
        "kanban.cancel",
        "kanban.retry",
        "kanban.verify",
    ],
    pending,
    command,
    bind,
    record,
};

fn enabled(root: &Path) -> bool {
    let plugins = root.join("plugin-data");
    let home = plugins.join("kanban");
    let marker = home.join("enabled");
    fs::symlink_metadata(plugins).is_ok_and(|m| m.is_dir())
        && fs::symlink_metadata(home).is_ok_and(|m| m.is_dir())
        && fs::symlink_metadata(marker).is_ok_and(|m| m.is_file())
}

fn transaction<T>(
    root: &Path,
    name: &str,
    create: Option<Board>,
    change: impl FnOnce(&mut Board) -> Result<T>,
) -> Result<T> {
    ensure!(enabled(root), "Kanban is disabled for this profile");
    // Resolve the profile root (including the system temporary directory alias)
    // while keeping every plugin-owned component subject to NOFOLLOW.
    let path = root
        .canonicalize()?
        .join("plugin-data/kanban/boards.sqlite3");
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE.union(OpenFlags::SQLITE_OPEN_NOFOLLOW);
    let mut connection = Connection::open_with_flags(
        &path,
        if create.is_some() {
            flags.union(OpenFlags::SQLITE_OPEN_CREATE)
        } else {
            flags
        },
    )
    .context("Open a Kanban board in this profile first")?;
    connection.busy_timeout(Duration::from_secs(2))?;
    let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if create.is_some() {
        tx.execute(
            "CREATE TABLE IF NOT EXISTS boards(name TEXT PRIMARY KEY, data BLOB NOT NULL)",
            [],
        )?;
    }
    let saved: Option<Vec<u8>> = tx
        .query_row("SELECT data FROM boards WHERE name=?1", [name], |row| {
            row.get(0)
        })
        .optional()?;
    let mut board = match &saved {
        Some(data) => serde_json::from_slice::<Board>(data)?,
        None => create.context("No such board in this profile")?,
    };
    ensure!(board.name == name, "Board identity changed");
    let result = change(&mut board)?;
    let data = serde_json::to_vec(&board)?;
    ensure!(
        data.len() <= 16 * 1024 * 1024,
        "Board storage limit reached"
    );
    if saved.as_deref() != Some(data.as_slice()) {
        tx.execute(
            "INSERT INTO boards VALUES(?1,?2) ON CONFLICT(name) DO UPDATE SET data=excluded.data",
            params![name, data],
        )?;
    }
    tx.commit()?;
    Ok(result)
}

fn pending(
    root: &Path,
    profile: &str,
    method: &str,
    params: &Value,
) -> Result<Vec<(String, String)>> {
    if !matches!(method, "kanban.list" | "kanban.claim") {
        return Ok(Vec::new());
    }
    let name = params["board"].as_str().context("Supply a board")?;
    board::validate_name(name)?;
    transaction(root, name, None, |board| {
        ensure!(
            board.profile == profile,
            "This board belongs to a different profile"
        );
        Ok(board.pending())
    })
}

fn command(root: &Path, profile: &str, method: &str, mut params: Value) -> Result<WorkerAction> {
    let fields = params
        .as_object_mut()
        .context("Expected a Kanban request")?;
    // The native dispatcher already checked these routing fields.
    fields.remove("profile");
    fields.remove("profile_id");
    let name = fields
        .remove("board")
        .and_then(|v| v.as_str().map(str::to_owned))
        .context("Supply a board")?;
    board::validate_name(&name)?;
    if method == "kanban.verify" {
        return verify(
            root,
            profile,
            &name,
            serde_json::from_value(params)?,
            lookup,
        );
    }
    let request = Command::parse(method, params)?;
    let create = request.new_board(&name, profile)?;
    transaction(root, &name, create, |board| {
        ensure!(
            board.profile == profile,
            "This board belongs to a different profile"
        );
        board.handle(request)
    })
}

fn lookup(requirement: &evidence::Requirement) -> Result<evidence::Review> {
    requirement.validate()?;
    #[cfg(not(feature = "github-checks"))]
    anyhow::bail!("GitHub check integration is not installed");
    #[cfg(feature = "github-checks")]
    {
        use std::time::Duration;
        let client = reqwest::blocking::Client::builder()
            .user_agent("mercury-kanban")
            .timeout(Duration::from_secs(6))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        github::fetch(requirement, |path| {
            let response = client
                .get(format!("https://api.github.com/repos/{path}"))
                .header("accept", "application/vnd.github+json")
                .send()?;
            ensure!(response.status().is_success(), "Check lookup unavailable");
            github::read_json(response)
        })
    }
}

fn verify(
    root: &Path,
    profile: &str,
    name: &str,
    request: board::Verification,
    fetch: impl FnOnce(&evidence::Requirement) -> Result<evidence::Review>,
) -> Result<WorkerAction> {
    let snapshot = transaction(root, name, None, |board| {
        ensure!(
            board.profile == profile,
            "This board belongs to a different profile"
        );
        board.verification(&request)
    })?;
    // Release the database before performing network I/O. Recheck the exact
    // run, requirement and prior observations before accepting the response.
    let review = fetch(&snapshot.requirement);
    transaction(root, name, None, |board| {
        ensure!(
            board.profile == profile,
            "This board belongs to a different profile"
        );
        board
            .apply(&request, snapshot, review)
            .map(WorkerAction::Reply)
    })
}

fn board_name(key: &str) -> Result<&str> {
    let (name, _) = key
        .strip_prefix("kanban:")
        .and_then(|key| key.split_once(':'))
        .context("Invalid worker identity")?;
    board::validate_name(name)?;
    Ok(name)
}

fn bind(root: &Path, key: &str, session: &str) -> Result<bool> {
    transaction(root, board_name(key)?, None, |board| {
        board.bind(key, session)
    })
}

fn record(root: &Path, key: &str, report: WorkerReport) -> Result<Value> {
    transaction(root, board_name(key)?, None, |board| {
        board.record(key, report)
    })
}
