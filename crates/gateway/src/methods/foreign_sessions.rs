//! Foreign-history verbs: `session.foreign.list`, `session.foreign.preview`,
//! and `session.foreign.import` (stock `tui_gateway/methods_session_foreign.py`
//! over `hermes_cli/foreign_sessions_browser.py`).
//!
//! A foreign session is a Claude Code (`~/.claude/projects/*/*.jsonl`) or
//! Codex CLI (`~/.codex/sessions/**/rollout-*.jsonl`) transcript on this host.
//! The client never names a path: discovery hands out an opaque handle
//! (`sha256("<source>:<resolved path>")`), and preview/import re-resolve that
//! handle against a fresh confined walk, so a forged or escaping handle
//! cannot reach a file outside the foreign roots. Source files are opened
//! read-only and never written; import copies the parsed turns into this
//! profile as a native stored session, idempotent per origin (the foreign
//! tool's own session id when it has one, else its canonical path — stock
//! `ForeignOrigin` identity).
use super::*;
use mercury_engine::{Entry, History, Status, Turn};
use mercury_library::Library;
use std::path::{Path, PathBuf};

/// Stock `MAX_LOG_BYTES`: a log over this size refuses preview/import.
const MAX_LOG_BYTES: u64 = 32 * 1024 * 1024;
/// Stock preview bound: the last 40 turns, 8000 chars each.
const PREVIEW_TURNS: usize = 40;
const PREVIEW_CHARS: usize = 8000;
/// Safety cap on one walk; stock walks unbounded, but a hostile or broken
/// tree must not make a list request scan forever.
const MAX_WALK_ENTRIES: usize = 200_000;

#[derive(Clone, Copy, PartialEq, Eq)]
struct SourceSpec {
    name: &'static str,
    label: &'static str,
    /// Stock `_SOURCE_DB_NAMES` value stored as the imported session's tool.
    db_name: &'static str,
    recursive: bool,
}

const SOURCES: [SourceSpec; 2] = [
    SourceSpec { name: "claude", label: "Claude Code", db_name: "claude-code", recursive: false },
    SourceSpec { name: "codex", label: "Codex CLI", db_name: "codex-cli", recursive: true },
];

fn home_dir() -> Option<PathBuf> {
    #[allow(deprecated)]
    std::env::home_dir()
}

fn expand_user(path: &str) -> PathBuf {
    if path == "~" {
        return home_dir().unwrap_or_else(|| PathBuf::from(path));
    }
    if let Some(rest) = path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\")) {
        if let Some(home) = home_dir() {
            return home.join(rest);
        }
    }
    PathBuf::from(path)
}

/// The tool's own session root, honoring its relocation env var exactly like
/// stock `_default_root`: a blank override is unset, never a relative path.
fn default_root(source: &str) -> Option<PathBuf> {
    let (parts, env_var, env_subdir) = match source {
        "claude" => (vec![".claude", "projects"], "CLAUDE_CONFIG_DIR", "projects"),
        "codex" => (vec![".codex", "sessions"], "CODEX_HOME", "sessions"),
        _ => return None,
    };
    let override_value = std::env::var(env_var).unwrap_or_default();
    if !override_value.trim().is_empty() {
        return Some(expand_user(override_value.trim()).join(env_subdir));
    }
    home_dir().map(|home| parts.iter().fold(home, |root, part| root.join(part)))
}

struct Candidate {
    source: usize,
    path: PathBuf,
    mtime: f64,
    size: u64,
    handle: String,
}

fn handle_for(source_name: &str, path: &Path) -> String {
    use std::fmt::Write as _;
    let digest = ring::digest::digest(
        &ring::digest::SHA256,
        format!("{source_name}:{}", path.display()).as_bytes(),
    );
    let mut handle = String::with_capacity(64);
    for byte in digest.as_ref() {
        let _ = write!(handle, "{byte:02x}");
    }
    handle
}

fn collect_file(root: &Path, path: &Path, source: usize, out: &mut Vec<Candidate>) {
    let resolved = match path.canonicalize() {
        Ok(resolved) if resolved.starts_with(root) => resolved,
        _ => return,
    };
    let Ok(metadata) = resolved.metadata() else { return };
    if !metadata.is_file() {
        return;
    }
    let mtime = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0.0, |duration| duration.as_secs_f64());
    let spec = &SOURCES[source];
    out.push(Candidate {
        handle: handle_for(spec.name, &resolved),
        source,
        size: metadata.len(),
        mtime,
        path: resolved,
    });
}

/// Walk one foreign root, keeping only regular files whose canonical path
/// stays inside the canonicalized root (stock `_walk`): a symlink escaping
/// the root is skipped, never followed into a preview.
fn walk(source: usize, root: &Path) -> Vec<Candidate> {
    let canonical = match root.canonicalize() {
        Ok(root) if root.is_dir() => root,
        _ => return Vec::new(),
    };
    let spec = &SOURCES[source];
    let mut found = Vec::new();
    let mut scanned = 0usize;
    // Counts one visited file against the walk bound, then collects it.
    macro_rules! visit_file {
        ($path:expr) => {{
            scanned += 1;
            if scanned <= MAX_WALK_ENTRIES {
                collect_file(&canonical, $path, source, &mut found);
            }
        }};
    }
    if spec.recursive {
        // Codex: `rollout-*.jsonl` at any depth.
        let mut stack = vec![canonical.clone()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else { continue };
            for entry in entries.flatten() {
                if scanned > MAX_WALK_ENTRIES {
                    break;
                }
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else if entry.file_name().to_string_lossy().starts_with("rollout-")
                    && path.extension().is_some_and(|ext| ext == "jsonl")
                {
                    visit_file!(&path);
                }
            }
        }
    } else {
        // Claude: `<root>/<project>/*.jsonl`, one level only (stock glob).
        let Ok(projects) = std::fs::read_dir(&canonical) else { return found };
        for project in projects.flatten() {
            if scanned > MAX_WALK_ENTRIES {
                break;
            }
            let Ok(entries) = std::fs::read_dir(project.path()) else { continue };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().is_some_and(|ext| ext == "jsonl") {
                    visit_file!(&path);
                }
            }
        }
    }
    found
}

/// Every candidate across the requested sources (or all), newest first with
/// the handle as the tiebreak — stock `_candidates` ordering.
fn candidates(source_filter: Option<&str>, roots: &dyn Fn(&str) -> Option<PathBuf>) -> Vec<Candidate> {
    let mut rows = Vec::new();
    for (index, spec) in SOURCES.iter().enumerate() {
        if source_filter.is_some_and(|name| name != spec.name) {
            continue;
        }
        if let Some(root) = roots(spec.name) {
            rows.extend(walk(index, &root));
        }
    }
    rows.sort_by(|a, b| b.mtime.total_cmp(&a.mtime).then_with(|| b.handle.cmp(&a.handle)));
    rows
}

// ── Parsing (stock `hermes_cli/foreign_sessions.py`, ported) ──────────────

struct Parsed {
    /// Role-alternating merged turns, always starting with `user`.
    turns: Vec<(String, String)>,
    cwd: Option<String>,
    session_id: Option<String>,
    title_guess: Option<String>,
}

/// Injected-context wrappers stock drops from user text (`_WRAPPER_TAG_RE`).
const WRAPPER_TAGS: &[&str] = &[
    "user_instructions",
    "environment_context",
    "recommended_plugins",
    "skills_instructions",
    "permissions_instructions",
    "permissions-instructions",
    "turn_context",
    "command-name",
    "command-message",
    "local-command-stdout",
    "system-reminder",
];

fn is_wrapper_text(text: &str) -> bool {
    let lowered = text.trim_start().to_lowercase();
    let Some(rest) = lowered.strip_prefix('<') else { return false };
    WRAPPER_TAGS.iter().any(|tag| {
        rest.strip_prefix(tag).is_some_and(|tail| {
            tail.chars().next().is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
        })
    })
}

fn block_text(block: &Value) -> String {
    match block {
        Value::String(text) => text.clone(),
        Value::Object(fields) => match fields.get("type").and_then(Value::as_str) {
            Some("text" | "input_text" | "output_text") => {
                fields.get("text").and_then(Value::as_str).unwrap_or_default().to_owned()
            }
            Some("tool_use") => format!("[ran tool: {}]", fields.get("name").and_then(Value::as_str).unwrap_or("tool")),
            Some("image") => "[image]".to_owned(),
            _ => String::new(),
        },
        _ => String::new(),
    }
}

fn flatten_blocks(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .map(block_text)
            .map(|text| text.trim().to_owned())
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n"),
        _ => String::new(),
    }
}

/// One normalized `(role, text)` turn, or `None` when not importable.
fn message_turn(message: &Value) -> Option<(String, String)> {
    let role = message.get("role")?.as_str()?;
    if !matches!(role, "user" | "assistant") {
        return None;
    }
    let text = flatten_blocks(message.get("content")?);
    if text.trim().is_empty() || (role == "user" && is_wrapper_text(&text)) {
        return None;
    }
    Some((role.to_owned(), text))
}

/// Merge consecutive same-role turns; guarantee strict alternation with a
/// leading user stub when the log window starts mid-conversation.
fn merge_turns(raw: Vec<(String, String)>) -> Vec<(String, String)> {
    let mut merged: Vec<(String, String)> = Vec::new();
    for (role, text) in raw {
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        match merged.last_mut() {
            Some((last_role, last_text)) if *last_role == role => {
                last_text.push_str("\n\n");
                last_text.push_str(text);
            }
            _ => merged.push((role, text.to_owned())),
        }
    }
    if merged.first().is_some_and(|(role, _)| role == "assistant") {
        merged.insert(0, ("user".to_owned(), "(imported conversation begins with an assistant reply)".to_owned()));
    }
    merged
}

fn first_user_line(raw: &[(String, String)]) -> Option<String> {
    raw.iter()
        .filter(|(role, _)| role == "user")
        .find_map(|(_, text)| text.trim().lines().next().map(str::trim).filter(|line| !line.is_empty()))
        .map(|line| line.chars().take(120).collect())
}

fn parsed(raw: Vec<(String, String)>, cwd: Option<String>, session_id: Option<String>, title: Option<String>) -> Parsed {
    let title_guess = title.or_else(|| first_user_line(&raw));
    Parsed { turns: merge_turns(raw), cwd, session_id, title_guess }
}

fn parse_claude(lines: impl Iterator<Item = Value>) -> Parsed {
    let mut raw = Vec::new();
    let (mut cwd, mut session_id, mut summary) = (None, None, None);
    for obj in lines {
        match obj.get("type").and_then(Value::as_str) {
            Some("summary") => {
                if let Some(text) = obj.get("summary").and_then(Value::as_str).map(str::trim).filter(|t| !t.is_empty()) {
                    summary = Some(text.to_owned());
                }
            }
            Some("user" | "assistant")
                if obj.get("isSidechain") != Some(&Value::Bool(true))
                    && obj.get("isMeta") != Some(&Value::Bool(true)) =>
            {
                if cwd.is_none() {
                    cwd = obj.get("cwd").and_then(Value::as_str).map(str::to_owned);
                }
                if session_id.is_none() {
                    session_id = obj.get("sessionId").and_then(Value::as_str).map(str::to_owned);
                }
                if let Some(message) = obj.get("message") {
                    if let Some(turn) = message_turn(message) {
                        raw.push(turn);
                    }
                }
            }
            _ => {}
        }
    }
    parsed(raw, cwd, session_id, summary)
}

fn parse_codex(lines: impl Iterator<Item = Value>) -> Parsed {
    let mut raw = Vec::new();
    let (mut cwd, mut session_id) = (None, None);
    for obj in lines {
        let Some(payload) = obj.get("payload").filter(|p| p.is_object()) else { continue };
        match obj.get("type").and_then(Value::as_str) {
            Some("session_meta") => {
                if cwd.is_none() {
                    cwd = payload.get("cwd").and_then(Value::as_str).map(str::to_owned);
                }
                if session_id.is_none() {
                    session_id = payload
                        .get("session_id")
                        .or_else(|| payload.get("id"))
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                }
            }
            Some("response_item") => match payload.get("type").and_then(Value::as_str) {
                Some("message") => {
                    if let Some(turn) = message_turn(payload) {
                        raw.push(turn);
                    }
                }
                Some("custom_tool_call" | "function_call" | "local_shell_call") => {
                    let name = payload
                        .get("name")
                        .or_else(|| payload.get("tool"))
                        .and_then(Value::as_str)
                        .unwrap_or("tool");
                    raw.push(("assistant".to_owned(), format!("[ran tool: {name}]")));
                }
                _ => {}
            },
            _ => {}
        }
    }
    parsed(raw, cwd, session_id, None)
}

/// Read and parse one confined candidate. The file is only ever opened for
/// reading; unparseable lines are skipped like stock, an oversized log and
/// a log with no conversation turns refuse cleanly.
fn parse_candidate(candidate: &Candidate) -> Result<Parsed, RpcError> {
    if candidate.size > MAX_LOG_BYTES {
        return Err(RpcError::invalid("This log exceeds the 32 MB preview and import limit"));
    }
    let bytes = std::fs::read(&candidate.path)
        .map_err(|_| RpcError::new(-32000, "io_error", "Could not read this session on the backend"))?;
    if bytes.len() as u64 > MAX_LOG_BYTES {
        return Err(RpcError::invalid("This log exceeds the 32 MB preview and import limit"));
    }
    let text = String::from_utf8_lossy(&bytes);
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let lines = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|value| value.is_object());
    let parsed = if SOURCES[candidate.source].name == "codex" {
        parse_codex(lines)
    } else {
        parse_claude(lines)
    };
    if parsed.turns.is_empty() {
        return Err(RpcError::invalid("This session has no readable conversation messages"));
    }
    Ok(parsed)
}

/// Stock `_display_title`: a Codex attachment envelope's real request after
/// a `My request:` header wins; otherwise the title guess, capped at 180.
fn display_title(parsed: &Parsed, source: &str) -> String {
    let first_user = parsed
        .turns
        .iter()
        .find(|(role, _)| role == "user")
        .map(|(_, content)| content.as_str())
        .unwrap_or_default();
    let request_tail = {
        let mut tail = None;
        for (index, line) in first_user.lines().enumerate() {
            let header = line.trim_start().trim_start_matches('#');
            let header = header.trim_start();
            if header.strip_prefix("My request:").is_some_and(|rest| rest.trim().is_empty())
                && line.trim_start().starts_with('#')
            {
                tail = Some(index);
            }
        }
        tail.and_then(|index| {
            first_user
                .lines()
                .skip(index + 1)
                .next()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(str::to_owned)
        })
    };
    let title = request_tail.or_else(|| parsed.title_guess.clone());
    let title = title.filter(|t| !t.trim().is_empty()).unwrap_or_else(|| SOURCES.iter().find(|s| s.name == source).map_or(source, |s| s.label).to_owned());
    title.trim_start_matches(|c| c == '#' || c == ' ').chars().take(180).collect()
}

fn resolve(handle: &str, roots: &dyn Fn(&str) -> Option<PathBuf>) -> Result<(Candidate, Parsed), RpcError> {
    if handle.len() != 64 {
        return Err(RpcError::invalid("Unknown session. Refresh the list and try again"));
    }
    let Some(candidate) = candidates(None, roots).into_iter().find(|c| c.handle == handle) else {
        return Err(RpcError::invalid("Session no longer available. Refresh the list and try again"));
    };
    let parsed = parse_candidate(&candidate)?;
    Ok((candidate, parsed))
}

/// Stock `ForeignOrigin` identity: the foreign tool's own session id when
/// present, else the snapshot path. The deterministic import key derives
/// from it, so a re-import finds the first copy instead of minting another.
fn origin_key(candidate: &Candidate, parsed: &Parsed) -> String {
    let spec = &SOURCES[candidate.source];
    let identity = parsed
        .session_id
        .as_deref()
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| candidate.path.display().to_string());
    format!("foreign-session:{}:{}", spec.db_name, identity)
}

fn hostname() -> String {
    for var in ["HOSTNAME", "COMPUTERNAME"] {
        if let Ok(value) = std::env::var(var) {
            if !value.trim().is_empty() {
                return value;
            }
        }
    }
    "unknown".to_owned()
}

// ── Core operations (root-injected so tests never touch the real homes) ───

fn list_page(
    source: Option<&str>,
    offset: usize,
    limit: usize,
    roots: &dyn Fn(&str) -> Option<PathBuf>,
) -> Result<Value, RpcError> {
    if source.is_some_and(|name| !SOURCES.iter().any(|spec| spec.name == name)) {
        return Err(RpcError::invalid("Unknown session source"));
    }
    if !(1..=50).contains(&limit) || offset > usize::MAX / 2 {
        return Err(RpcError::invalid("Invalid session page"));
    }
    let all = candidates(source, roots);
    let total = all.len();
    let mut rows = Vec::new();
    let mut unreadable = 0usize;
    for candidate in all.into_iter().skip(offset).take(limit) {
        let spec = &SOURCES[candidate.source];
        match parse_candidate(&candidate) {
            Ok(parsed) => rows.push(json!({
                "id": candidate.handle,
                "source": spec.name,
                "label": spec.label,
                "title": display_title(&parsed, spec.name),
                "cwd": parsed.cwd,
                "mtime": candidate.mtime,
                "turn_count": parsed.turns.len(),
                "excerpt": parsed.turns.first().map(|(_, content)| content.chars().take(200).collect::<String>()).unwrap_or_default(),
            })),
            Err(_) => unreadable += 1,
        }
    }
    let next_offset = offset + limit;
    Ok(json!({
        "sessions": rows,
        "next_offset": (next_offset < total).then_some(next_offset),
        "host": hostname(),
        "unreadable": unreadable,
    }))
}

fn preview(handle: &str, library: &Library, roots: &dyn Fn(&str) -> Option<PathBuf>) -> Result<Value, RpcError> {
    let (candidate, parsed) = resolve(handle, roots)?;
    let already_imported = library
        .session_for_request_key(&origin_key(&candidate, &parsed))
        .map(|summary| summary.id);
    let total = parsed.turns.len();
    let tail: Vec<&(String, String)> = parsed.turns.iter().skip(total.saturating_sub(PREVIEW_TURNS)).collect();
    let truncated = total > PREVIEW_TURNS
        || tail.iter().any(|(_, content)| content.chars().count() > PREVIEW_CHARS);
    let messages: Vec<Value> = tail
        .iter()
        .map(|(role, content)| json!({"role": role, "content": content.chars().take(PREVIEW_CHARS).collect::<String>()}))
        .collect();
    Ok(json!({
        "messages": messages,
        "total": total,
        "truncated": truncated,
        "already_imported": already_imported,
        "cwd": parsed.cwd,
    }))
}

/// Merged role-alternating turns become native turns: each user turn opens
/// one, each assistant turn appends its entry. Import never executes tools;
/// foreign tool calls survive only as the parser's `[ran tool: …]` text.
fn build_history(turns: &[(String, String)]) -> History {
    let mut history = History::default();
    for (role, text) in turns {
        if role == "user" {
            history.turns.push(Turn {
                attachments: Vec::new(),
                prompt: text.clone(),
                context: String::new(),
                model: "imported-foreign".to_owned(),
                entries: Vec::new(),
                status: Status::Complete,
                message_times: vec![None],
            });
        } else if let Some(turn) = history.turns.last_mut() {
            turn.entries.push(Entry::Assistant { continuation: None, text: text.clone(), calls: Vec::new() });
            turn.message_times.push(None);
        }
    }
    history
}

fn import(handle: &str, library: &Library, roots: &dyn Fn(&str) -> Option<PathBuf>) -> Result<Value, RpcError> {
    let (candidate, parsed) = resolve(handle, roots)?;
    let spec = &SOURCES[candidate.source];
    let key = origin_key(&candidate, &parsed);
    let already_imported = library.session_for_request_key(&key).is_some();
    let title = display_title(&parsed, spec.name);
    let history = build_history(&parsed.turns);
    let marker = json!({
        "tool": spec.db_name,
        "path": candidate.path.display().to_string(),
        "foreign_session_id": parsed.session_id,
        "cwd": parsed.cwd,
    });
    let summary = library
        .create_background_session(&title, &key, |summary| {
            let directory = &summary.directory;
            // A re-import's initialize runs again on the existing copy; its
            // transcript is already durable, so only the first import writes.
            if mercury_engine::conversation_turns(directory).unwrap_or(0) > 0 {
                return Ok(());
            }
            std::fs::write(directory.join("foreign-source.json"), format!("{marker}\n"))?;
            mercury_engine::create_conversation(directory, &history)
        })
        .map_err(RpcError::internal)?;
    Ok(json!({"session_id": summary.id, "already_imported": already_imported}))
}

fn page_params(params: &Value) -> Result<(Option<String>, usize, usize), RpcError> {
    let source = optional_string(params, "source")?.map(str::to_owned);
    let number = |name: &str, default: usize| -> Result<usize, RpcError> {
        match params.get(name) {
            None | Some(Value::Null) => Ok(default),
            Some(value) => value
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .ok_or_else(|| RpcError::invalid("Invalid session page")),
        }
    };
    Ok((source, number("offset", 0)?, number("limit", 25)?))
}

impl Shared {
    /// `session.foreign.list`: one page of Claude Code / Codex sessions
    /// found on this host. Read-only; parses only the requested page.
    pub(super) async fn session_foreign_list(self: &Arc<Self>, params: &Value) -> RpcResult {
        let (source, offset, limit) = page_params(params)?;
        tokio::task::spawn_blocking(move || list_page(source.as_deref(), offset, limit, &|name| default_root(name)))
            .await
            .map_err(RpcError::internal)?
    }

    /// `session.foreign.preview`: the bounded tail of one foreign session,
    /// plus the local id when it was already imported. No writes.
    pub(super) async fn session_foreign_preview(self: &Arc<Self>, params: &Value) -> RpcResult {
        let handle = required_string(params, "id")?.to_owned();
        let library = self.library.clone();
        tokio::task::spawn_blocking(move || preview(&handle, &library, &|name| default_root(name)))
            .await
            .map_err(RpcError::internal)?
    }

    /// `session.foreign.import`: copy one foreign session into this
    /// profile as a native stored session. Idempotent per origin; the
    /// source file is never mutated or deleted.
    pub(super) async fn session_foreign_import(self: &Arc<Self>, params: &Value) -> RpcResult {
        let handle = required_string(params, "id")?.to_owned();
        let library = self.library.clone();
        tokio::task::spawn_blocking(move || import(&handle, &library, &|name| default_root(name)))
            .await
            .map_err(RpcError::internal)?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLAUDE_JSONL: &str = concat!(
        "{\"type\":\"user\",\"cwd\":\"/work/proj\",\"sessionId\":\"claude-abc\",\"message\":{\"role\":\"user\",\"content\":\"Fix the bug\"}}\n",
        "{\"type\":\"assistant\",\"sessionId\":\"claude-abc\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"Looking\"},{\"type\":\"tool_use\",\"name\":\"grep\"}]}}\n",
        "{\"type\":\"user\",\"isSidechain\":true,\"message\":{\"role\":\"user\",\"content\":\"sidechain noise\"}}\n",
        "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"<system-reminder>ignore me</system-reminder>\"}}\n",
        "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"And the tests\"}}\n",
        "{\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"content\":\"All green\"}}\n",
    );
    const CODEX_JSONL: &str = concat!(
        "{\"type\":\"session_meta\",\"payload\":{\"cwd\":\"/work/codex\",\"session_id\":\"codex-1\"}}\n",
        "{\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":[{\"type\":\"input_text\",\"text\":\"# Attached files\\n\\n## My request:\\nBuild the thing\"}]}}\n",
        "{\"type\":\"response_item\",\"payload\":{\"type\":\"function_call\",\"name\":\"shell\"}}\n",
        "{\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"Built\"}]}}\n",
    );

    struct Fixture {
        _dir: tempfile::TempDir,
        claude_root: PathBuf,
        codex_root: PathBuf,
        claude_file: PathBuf,
        codex_file: PathBuf,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("foreign");
        let claude_root = base.join("claude-projects");
        let codex_root = base.join("codex-sessions");
        let claude_file = claude_root.join("proj-a").join("session1.jsonl");
        let codex_file = codex_root.join("2026").join("01").join("rollout-1.jsonl");
        std::fs::create_dir_all(claude_file.parent().unwrap()).unwrap();
        std::fs::create_dir_all(codex_file.parent().unwrap()).unwrap();
        std::fs::write(&claude_file, CLAUDE_JSONL).unwrap();
        std::fs::write(&codex_file, CODEX_JSONL).unwrap();
        Fixture { _dir: dir, claude_root, codex_root, claude_file, codex_file }
    }

    impl Fixture {
        fn roots(&self) -> impl Fn(&str) -> Option<PathBuf> {
            let claude = self.claude_root.clone();
            let codex = self.codex_root.clone();
            move |name| match name {
                "claude" => Some(claude.clone()),
                "codex" => Some(codex.clone()),
                _ => None,
            }
        }
        fn handle(&self, source: &str) -> String {
            let page = list_page(Some(source), 0, 25, &self.roots()).unwrap();
            page["sessions"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["source"] == source)
                .expect("fixture session listed")[ "id"]
                .as_str()
                .unwrap()
                .to_owned()
        }
    }

    fn profile_library() -> (tempfile::TempDir, Library) {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path()).unwrap();
        (dir, library)
    }

    #[test]
    fn list_pages_parses_and_filters_foreign_sessions() {
        let fixture = fixture();
        let page = list_page(None, 0, 25, &fixture.roots()).unwrap();
        let rows = page["sessions"].as_array().unwrap();
        assert_eq!(rows.len(), 2, "{page:?}");
        assert_eq!(page["unreadable"], 0);
        assert_eq!(page["next_offset"], Value::Null);
        let claude = rows.iter().find(|row| row["source"] == "claude").unwrap();
        assert_eq!(claude["label"], "Claude Code");
        assert_eq!(claude["title"], "Fix the bug");
        assert_eq!(claude["cwd"], "/work/proj");
        assert_eq!(claude["turn_count"], 4);
        assert_eq!(claude["excerpt"], "Fix the bug");
        assert_eq!(claude["id"].as_str().unwrap().len(), 64);
        let codex = rows.iter().find(|row| row["source"] == "codex").unwrap();
        assert_eq!(codex["label"], "Codex CLI");
        assert_eq!(codex["title"], "Build the thing");
        // User, then the tool call and reply merged into one assistant turn.
        assert_eq!(codex["turn_count"], 2);
        // Source filter, paging, and page validation.
        let only = list_page(Some("codex"), 0, 25, &fixture.roots()).unwrap();
        assert_eq!(only["sessions"].as_array().unwrap().len(), 1);
        let first = list_page(None, 0, 1, &fixture.roots()).unwrap();
        assert_eq!(first["next_offset"], 1);
        assert_eq!(first["sessions"].as_array().unwrap().len(), 1);
        let err = list_page(Some("vim"), 0, 25, &fixture.roots()).unwrap_err();
        assert!(err.message.contains("Unknown session source"), "{err:?}");
        let err = list_page(None, 0, 51, &fixture.roots()).unwrap_err();
        assert!(err.message.contains("Invalid session page"), "{err:?}");
        let err = list_page(None, 0, 0, &fixture.roots()).unwrap_err();
        assert!(err.message.contains("Invalid session page"), "{err:?}");
    }

    #[test]
    fn preview_is_bounded_and_reports_already_imported() {
        let fixture = fixture();
        let (_profile, library) = profile_library();
        let roots = fixture.roots();
        let handle = fixture.handle("claude");
        let seen = preview(&handle, &library, &roots).unwrap();
        assert_eq!(seen["total"], 4);
        assert_eq!(seen["truncated"], false);
        assert_eq!(seen["already_imported"], Value::Null);
        assert_eq!(seen["cwd"], "/work/proj");
        let contents: Vec<&str> = seen["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|turn| turn["content"].as_str().unwrap())
            .collect();
        // Sidechain and wrapper user lines dropped; assistant blocks merged.
        assert_eq!(contents, ["Fix the bug", "Looking\n\n[ran tool: grep]", "And the tests", "All green"]);

        // A long log previews only its bounded tail.
        let long_file = fixture.claude_root.join("proj-a").join("long.jsonl");
        let mut lines = String::new();
        for index in 0..50 {
            lines.push_str(&format!(
                "{{\"type\":\"user\",\"message\":{{\"role\":\"user\",\"content\":\"turn {index} \"}}}}\n",
            ));
            lines.push_str(&format!(
                "{{\"type\":\"assistant\",\"message\":{{\"role\":\"assistant\",\"content\":\"reply {index}\"}}}}\n",
            ));
        }
        std::fs::write(&long_file, lines).unwrap();
        let long_handle = handle_for("claude", &long_file.canonicalize().unwrap());
        let tail = preview(&long_handle, &library, &roots).unwrap();
        assert_eq!(tail["total"], 100);
        assert_eq!(tail["truncated"], true);
        assert_eq!(tail["messages"].as_array().unwrap().len(), 40);
        assert_eq!(tail["messages"][0]["content"], "turn 30");
    }

    #[test]
    fn import_round_trips_and_is_idempotent_per_origin() {
        let fixture = fixture();
        let (_profile, library) = profile_library();
        let roots = fixture.roots();
        let before = std::fs::read(&fixture.claude_file).unwrap();
        let handle = fixture.handle("claude");

        let first = import(&handle, &library, &roots).unwrap();
        assert_eq!(first["already_imported"], false);
        let session_id = first["session_id"].as_str().unwrap().to_owned();
        let summary = library.session(&session_id).unwrap();
        assert_eq!(summary.title, "Fix the bug");
        let (history, _) = mercury_engine::saved_conversation(&summary.directory).unwrap().expect("imported conversation saved");
        assert_eq!(history.turns.len(), 2);
        assert_eq!(history.turns[0].prompt, "Fix the bug");
        assert_eq!(history.turns[1].prompt, "And the tests");
        let marker: Value = serde_json::from_str(
            &std::fs::read_to_string(summary.directory.join("foreign-source.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(marker["tool"], "claude-code");
        assert_eq!(marker["foreign_session_id"], "claude-abc");

        let second = import(&handle, &library, &roots).unwrap();
        assert_eq!(second["already_imported"], true);
        assert_eq!(second["session_id"], session_id);
        assert_eq!(
            library.sessions(None).unwrap().iter().filter(|s| s.id == session_id).count(),
            1,
            "a re-import must not mint a second copy"
        );
        let seen = preview(&handle, &library, &roots).unwrap();
        assert_eq!(seen["already_imported"], session_id);

        // The source file is only ever read.
        assert_eq!(std::fs::read(&fixture.claude_file).unwrap(), before);
    }

    #[test]
    fn import_preserves_codex_tool_markers_and_request_title() {
        let fixture = fixture();
        let (_profile, library) = profile_library();
        let roots = fixture.roots();
        let before = std::fs::read(&fixture.codex_file).unwrap();
        let handle = fixture.handle("codex");
        let imported = import(&handle, &library, &roots).unwrap();
        assert_eq!(std::fs::read(&fixture.codex_file).unwrap(), before);
        let summary = library.session(imported["session_id"].as_str().unwrap()).unwrap();
        assert_eq!(summary.title, "Build the thing");
        let (history, _) = mercury_engine::saved_conversation(&summary.directory).unwrap().expect("imported conversation saved");
        assert_eq!(history.turns.len(), 1);
        let entries: Vec<String> = history.turns[0]
            .entries
            .iter()
            .map(|entry| match entry {
                Entry::Assistant { text, .. } => text.clone(),
                _ => String::new(),
            })
            .collect();
        // Consecutive assistant turns (tool call, then reply) merge.
        assert_eq!(entries, ["[ran tool: shell]\n\nBuilt"]);
    }

    #[test]
    fn escaping_symlink_and_forged_handles_are_refused() {
        let fixture = fixture();
        let outside = fixture._dir.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let secret = outside.join("secret.jsonl");
        std::fs::write(&secret, CLAUDE_JSONL).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&secret, fixture.claude_root.join("proj-a").join("escape.jsonl")).unwrap();

        let roots = fixture.roots();
        let page = list_page(Some("claude"), 0, 25, &roots).unwrap();
        let ids: Vec<&str> = page["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids.len(), 1, "the escaping symlink must not be listed: {page:?}");
        let (_profile, library) = profile_library();
        // A handle minted for the outside path resolves to nothing: the
        // caller can never name a path, and the walk excludes the escape.
        let forged = handle_for("claude", &secret.canonicalize().unwrap());
        let err = preview(&forged, &library, &roots).unwrap_err();
        assert!(err.message.contains("no longer available"), "{err:?}");
        let err = preview("../../etc/passwd", &library, &roots).unwrap_err();
        assert!(err.message.contains("Unknown session"), "{err:?}");
        let err = preview(&"a".repeat(64), &library, &roots).unwrap_err();
        assert!(err.message.contains("no longer available"), "{err:?}");
    }

    #[test]
    fn corrupt_and_oversized_logs_refuse_cleanly() {
        let fixture = fixture();
        let garbage = fixture.claude_root.join("proj-a").join("garbage.jsonl");
        std::fs::write(&garbage, b"\x00\x01 not json\n{\"type\":\"user\"}\n".as_slice()).unwrap();
        let oversized = fixture.claude_root.join("proj-a").join("oversized.jsonl");
        let file = std::fs::File::create(&oversized).unwrap();
        file.set_len(MAX_LOG_BYTES + 1).unwrap();
        drop(file);

        let roots = fixture.roots();
        let page = list_page(Some("claude"), 0, 25, &roots).unwrap();
        assert_eq!(page["sessions"].as_array().unwrap().len(), 1);
        assert_eq!(page["unreadable"], 2, "{page:?}");

        let (_profile, library) = profile_library();
        let garbage_handle = handle_for("claude", &garbage.canonicalize().unwrap());
        let err = preview(&garbage_handle, &library, &roots).unwrap_err();
        assert!(err.message.contains("no readable conversation"), "{err:?}");
        let oversized_handle = handle_for("claude", &oversized.canonicalize().unwrap());
        let err = import(&oversized_handle, &library, &roots).unwrap_err();
        assert!(err.message.contains("32 MB"), "{err:?}");
        assert!(library.sessions(None).unwrap().is_empty(), "a refused import writes nothing");
    }

    #[test]
    fn classification_is_profile_read_for_reads_and_profile_edit_private_for_import() {
        use crate::teams::actions::{Target, classify};
        assert!(METHODS.contains(&"session.foreign.list"));
        assert!(METHODS.contains(&"session.foreign.preview"));
        assert!(METHODS.contains(&"session.foreign.import"));
        for method in ["session.foreign.list", "session.foreign.preview"] {
            let operation = classify(method, &json!({})).unwrap();
            assert_eq!(operation.target, Target::Profile, "{method}");
            assert_eq!(operation.actions, &["view_profile"], "{method}");
            assert!(!PRIVATE.contains(&method), "{method} stays a read");
        }
        let operation = classify("session.foreign.import", &json!({})).unwrap();
        assert_eq!(operation.target, Target::Profile);
        assert_eq!(operation.actions, &["edit_profile"]);
        // The import writes a new stored session into the profile: private
        // local client only, like projects.create; members never reach it.
        assert!(PRIVATE.contains(&"session.foreign.import"));
    }
}
