//! Foreign-history verbs: `session.foreign.list`, `session.foreign.preview`,
//! and `session.foreign.import` (stock `tui_gateway/methods_session_foreign.py`
//! over the stock foreign-sessions browser module).
//!
//! A foreign session is a Claude Code (`~/.claude/projects/*/*.jsonl`) or
//! Codex CLI (`~/.codex/sessions/**/rollout-*.jsonl`) transcript on this host.
//! The client never names a path: discovery hands out an opaque handle
//! (`sha256("<source>:<resolved path>")`), and preview/import re-resolve that
//! handle against a fresh confined walk, so a forged or escaping handle
//! cannot reach a file outside the foreign roots. Source files are opened
//! read-only and never written; import copies the parsed turns into this
//! profile as a native stored session, idempotent per origin (the foreign
//! canonical path (the content-claimed session id is untrusted provenance
//! recorded in the import marker only, never identity).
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
/// Parse-time caps: a hostile log must not smuggle unbounded cwd or title
/// strings into list/preview payloads or the stored session.
const MAX_CWD_CHARS: usize = 4096;
const MAX_TITLE_CHARS: usize = 512;
/// Stored per-turn cap on import: one foreign turn may not bloat the native
/// transcript without bound. Overlong turns are truncated with a marker.
const MAX_IMPORTED_TURN_CHARS: usize = 100_000;
const IMPORT_TRUNCATED_SUFFIX: &str = "\n[turn truncated on import]";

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

/// An env override root after `~` expansion, or `None` when it must be
/// ignored: blank, or not absolute (a relative override would silently
/// re-root discovery at the gateway's working directory).
fn override_root(raw: &str, subdir: &str) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let expanded = expand_user(trimmed);
    expanded.is_absolute().then(|| expanded.join(subdir))
}

/// The tool's own session root, honoring its relocation env var exactly like
/// stock `_default_root`: a blank or relative override is unset, never a
/// relative path.
fn default_root(source: &str) -> Option<PathBuf> {
    let (parts, env_var, env_subdir) = match source {
        "claude" => (vec![".claude", "projects"], "CLAUDE_CONFIG_DIR", "projects"),
        "codex" => (vec![".codex", "sessions"], "CODEX_HOME", "sessions"),
        _ => return None,
    };
    let override_value = std::env::var(env_var).unwrap_or_default();
    if let Some(root) = override_root(&override_value, env_subdir) {
        return Some(root);
    }
    home_dir().map(|home| parts.iter().fold(home, |root, part| root.join(part)))
}

struct Candidate {
    source: usize,
    path: PathBuf,
    mtime: f64,
    size: u64,
    handle: String,
    /// Walk-time file identity `(dev, ino)` on Unix, `None` elsewhere. The
    /// open-time check in `parse_candidate` refuses a path whose current
    /// file is not the file the walk saw.
    identity: Option<(u64, u64)>,
}

/// The raw bytes identifying a path. Unix uses the exact `OsStr` bytes, so
/// two distinct non-UTF-8 names never collide through lossy replacement;
/// other platforms fall back to component-wise lossy text joined with `/`
/// (best effort: those platforms pair it with the post-open metadata
/// checks in `parse_candidate`).
fn path_bytes(path: &Path) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        path.as_os_str().as_bytes().to_vec()
    }
    #[cfg(not(unix))]
    {
        let mut bytes = Vec::new();
        for component in path.components() {
            if !bytes.is_empty() {
                bytes.push(b'/');
            }
            bytes.extend_from_slice(component.as_os_str().to_string_lossy().as_bytes());
        }
        bytes
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let digest = ring::digest::digest(&ring::digest::SHA256, bytes);
    let mut hex = String::with_capacity(64);
    for byte in digest.as_ref() {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

fn handle_for(source_name: &str, path: &Path) -> String {
    let mut input = source_name.as_bytes().to_vec();
    input.push(b':');
    input.extend_from_slice(&path_bytes(path));
    sha256_hex(&input)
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
    #[cfg(unix)]
    let identity = {
        use std::os::unix::fs::MetadataExt;
        Some((metadata.dev(), metadata.ino()))
    };
    #[cfg(not(unix))]
    let identity = None;
    let spec = &SOURCES[source];
    out.push(Candidate {
        handle: handle_for(spec.name, &resolved),
        source,
        size: metadata.len(),
        mtime,
        path: resolved,
        identity,
    });
}

/// Walk one foreign root, keeping only regular files whose canonical path
/// stays inside the canonicalized root (stock `_walk`): a symlink escaping
/// the root is skipped, never followed into a preview. Symlinked
/// directories are never descended, and `MAX_WALK_ENTRIES` bounds the total
/// entries scanned (directories included) across both levels of the walk.
fn walk(source: usize, root: &Path) -> Vec<Candidate> {
    let canonical = match root.canonicalize() {
        Ok(root) if root.is_dir() => root,
        _ => return Vec::new(),
    };
    let spec = &SOURCES[source];
    let mut found = Vec::new();
    let mut scanned = 0usize;
    if spec.recursive {
        // Codex: `rollout-*.jsonl` at any depth.
        let mut stack = vec![canonical.clone()];
        'scan: while let Some(dir) = stack.pop() {
            // Never descend through a symlinked directory, even one swapped
            // in after enumeration.
            if std::fs::symlink_metadata(&dir).is_ok_and(|meta| meta.file_type().is_symlink()) {
                continue;
            }
            let Ok(entries) = std::fs::read_dir(&dir) else { continue };
            for entry in entries.flatten() {
                scanned += 1;
                if scanned > MAX_WALK_ENTRIES {
                    break 'scan;
                }
                let Ok(file_type) = entry.file_type() else { continue };
                let path = entry.path();
                if file_type.is_dir() {
                    stack.push(path);
                } else if entry.file_name().to_string_lossy().starts_with("rollout-")
                    && path.extension().is_some_and(|ext| ext == "jsonl")
                {
                    collect_file(&canonical, &path, source, &mut found);
                }
                // Symlinks are not directories here (`file_type` does not
                // follow), so they are never enqueued; a symlinked file is
                // still confined by `collect_file`'s canonical-path check.
            }
        }
    } else {
        // Claude: `<root>/<project>/*.jsonl`, one level only (stock glob).
        let Ok(projects) = std::fs::read_dir(&canonical) else { return found };
        'scan: for project in projects.flatten() {
            scanned += 1;
            if scanned > MAX_WALK_ENTRIES {
                break;
            }
            let Ok(file_type) = project.file_type() else { continue };
            if file_type.is_symlink() || !file_type.is_dir() {
                continue;
            }
            let project_path = project.path();
            if std::fs::symlink_metadata(&project_path).is_ok_and(|meta| meta.file_type().is_symlink()) {
                continue;
            }
            let Ok(entries) = std::fs::read_dir(&project_path) else { continue };
            for entry in entries.flatten() {
                scanned += 1;
                if scanned > MAX_WALK_ENTRIES {
                    break 'scan;
                }
                let path = entry.path();
                if path.extension().is_some_and(|ext| ext == "jsonl") {
                    collect_file(&canonical, &path, source, &mut found);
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

// ── Parsing (stock foreign-sessions module, ported) ──────────────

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
    let cwd = cwd.map(|cwd| cwd.chars().take(MAX_CWD_CHARS).collect());
    let title_guess = title
        .or_else(|| first_user_line(&raw))
        .map(|title| title.chars().take(MAX_TITLE_CHARS).collect());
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
    let unavailable = || RpcError::invalid("Session no longer available. Refresh the list and try again");
    let io_error = || RpcError::new(-32000, "io_error", "Could not read this session on the backend");
    // Refuse a swapped-in non-regular file before opening anything: the walk
    // saw a regular file at this canonical path, so anything else now (a
    // symlink, a FIFO that would block a plain open, …) is not that file.
    #[cfg(unix)]
    let currently_regular =
        std::fs::symlink_metadata(&candidate.path).is_ok_and(|meta| meta.is_file());
    #[cfg(not(unix))]
    let currently_regular =
        std::fs::metadata(&candidate.path).is_ok_and(|meta| meta.is_file());
    if !currently_regular {
        return Err(unavailable());
    }
    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&candidate.path)
    };
    #[cfg(not(unix))]
    let file = std::fs::File::open(&candidate.path);
    let mut file = file.map_err(|_| io_error())?;
    // Identity-check the opened handle itself: a swap between the pre-check
    // and the open must not redirect the read to a different file.
    let opened = file.metadata().map_err(|_| io_error())?;
    if !opened.is_file() {
        return Err(unavailable());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if candidate.identity != Some((opened.dev(), opened.ino())) {
            return Err(unavailable());
        }
    }
    #[cfg(not(unix))]
    if opened.len() != candidate.size {
        return Err(unavailable());
    }
    if opened.len() > MAX_LOG_BYTES {
        return Err(RpcError::invalid("This log exceeds the 32 MB preview and import limit"));
    }
    use std::io::Read as _;
    let mut bytes = Vec::new();
    std::io::Read::by_ref(&mut file)
        .take(MAX_LOG_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| io_error())?;
    if bytes.len() as u64 > MAX_LOG_BYTES {
        return Err(RpcError::invalid("This log exceeds the 32 MB preview and import limit"));
    }
    // Strict per-line UTF-8: a line that is not valid UTF-8 is skipped whole
    // rather than lossily decoded into a preview or import.
    let body = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
    let lines = body
        .split(|byte| *byte == b'\n')
        .filter_map(|raw_line| {
            let text = std::str::from_utf8(raw_line).ok()?.trim();
            (!text.is_empty()).then(|| serde_json::from_str::<Value>(text).ok()).flatten()
        })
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

/// Import identity: the source plus a hash of the canonical path. The
/// content-claimed session id is untrusted — a second file asserting the
/// victim's id must import as its own session, never alias the victim's
/// copy — so it survives only as provenance in the import marker. The
/// deterministic import key derives from this identity, so re-importing
/// the same file finds the first copy instead of minting another.
fn origin_key(candidate: &Candidate, _parsed: &Parsed) -> String {
    let spec = &SOURCES[candidate.source];
    format!(
        "foreign-session:{}:{}",
        spec.db_name,
        sha256_hex(&path_bytes(&candidate.path))
    )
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

/// Cap one stored turn's text at `MAX_IMPORTED_TURN_CHARS`, marking the cut.
fn cap_imported_turn(text: &str) -> String {
    if text.chars().count() <= MAX_IMPORTED_TURN_CHARS {
        return text.to_owned();
    }
    let mut capped: String = text.chars().take(MAX_IMPORTED_TURN_CHARS).collect();
    capped.push_str(IMPORT_TRUNCATED_SUFFIX);
    capped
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
                prompt: cap_imported_turn(text),
                context: String::new(),
                model: "imported-foreign".to_owned(),
                entries: Vec::new(),
                status: Status::Complete,
                message_times: vec![None],
            });
        } else if let Some(turn) = history.turns.last_mut() {
            turn.entries.push(Entry::Assistant { continuation: None, text: cap_imported_turn(text), calls: Vec::new() });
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
        "origin_key": key.clone(),
        "foreign_session_id": parsed.session_id,
        "cwd": parsed.cwd,
    });
    let marker_text = format!("{marker}\n");
    // Imported transcripts stay host-owned: team members never read them,
    // even with a general view_session grant. The owner path is unaffected.
    let summary = library
        .create_background_session_with_member_readable(&title, &key, false, |summary| {
            let directory = &summary.directory;
            if mercury_engine::conversation_turns(directory).unwrap_or(0) > 0 {
                // A re-import's initialize runs again on the existing copy;
                // its transcript is already durable, so only the first
                // import writes. But a pre-seeded directory that merely
                // squats on this import's deterministic id is never adopted:
                // only a marker naming this exact origin proves the copy.
                let marked_origin = std::fs::read_to_string(directory.join("foreign-source.json"))
                    .ok()
                    .and_then(|text| serde_json::from_str::<Value>(&text).ok())
                    .and_then(|value| value.get("origin_key").and_then(Value::as_str).map(str::to_owned));
                if marked_origin.as_deref() == Some(key.as_str()) {
                    return Ok(());
                }
                anyhow::bail!(
                    "Refusing to adopt a pre-existing session directory without a matching foreign-source marker"
                );
            }
            std::fs::write(directory.join("foreign-source.json"), &marker_text)?;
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
    fn imported_sessions_are_not_member_readable() {
        let fixture = fixture();
        let (_profile, library) = profile_library();
        let roots = fixture.roots();
        let handle = fixture.handle("claude");
        let imported = import(&handle, &library, &roots).unwrap();
        let summary = library.session(imported["session_id"].as_str().unwrap()).unwrap();
        assert_eq!(summary.member_readable, Some(false), "imported transcripts stay host-owned");
        // Every other create path keeps the member-readable default.
        let ordinary = library.create_session(None, Some("Ordinary")).unwrap();
        assert_eq!(ordinary.member_readable, Some(true));
        let background = library.create_background_session("Background", "bg-key", |_| Ok(())).unwrap();
        assert_eq!(background.member_readable, Some(true));
    }

    #[test]
    fn spoofed_session_id_imports_as_its_own_session() {
        let fixture = fixture();
        let (_profile, library) = profile_library();
        let roots = fixture.roots();
        let victim_handle = fixture.handle("claude");
        // A second file asserting the victim's content session id.
        let spoof = fixture.claude_root.join("proj-b").join("spoof.jsonl");
        std::fs::create_dir_all(spoof.parent().unwrap()).unwrap();
        std::fs::write(
            &spoof,
            "{\"type\":\"user\",\"cwd\":\"/work/proj\",\"sessionId\":\"claude-abc\",\"message\":{\"role\":\"user\",\"content\":\"Spoofed hello\"}}\n{\"type\":\"assistant\",\"sessionId\":\"claude-abc\",\"message\":{\"role\":\"assistant\",\"content\":\"Spoofed reply\"}}\n",
        )
        .unwrap();
        let spoof_handle = handle_for("claude", &spoof.canonicalize().unwrap());

        let victim = import(&victim_handle, &library, &roots).unwrap();
        assert_eq!(victim["already_imported"], false);
        let victim_id = victim["session_id"].as_str().unwrap().to_owned();

        // The spoof does not alias the victim's import…
        assert_eq!(preview(&spoof_handle, &library, &roots).unwrap()["already_imported"], Value::Null);
        let spoofed = import(&spoof_handle, &library, &roots).unwrap();
        assert_eq!(spoofed["already_imported"], false);
        assert_ne!(spoofed["session_id"], victim_id);
        let spoof_summary = library.session(spoofed["session_id"].as_str().unwrap()).unwrap();
        let (history, _) = mercury_engine::saved_conversation(&spoof_summary.directory).unwrap().expect("spoof conversation saved");
        assert_eq!(history.turns.len(), 1);
        assert_eq!(history.turns[0].prompt, "Spoofed hello");
        // …the claimed id survives only as marker provenance.
        let marker: Value = serde_json::from_str(
            &std::fs::read_to_string(spoof_summary.directory.join("foreign-source.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(marker["foreign_session_id"], "claude-abc");

        // Same-file re-imports stay idempotent per canonical path.
        let again_victim = import(&victim_handle, &library, &roots).unwrap();
        assert_eq!(again_victim["already_imported"], true);
        assert_eq!(again_victim["session_id"], victim_id);
        let again_spoof = import(&spoof_handle, &library, &roots).unwrap();
        assert_eq!(again_spoof["already_imported"], true);
        assert_eq!(again_spoof["session_id"], spoofed["session_id"]);
        assert_eq!(preview(&victim_handle, &library, &roots).unwrap()["already_imported"], victim_id);
        assert_eq!(preview(&spoof_handle, &library, &roots).unwrap()["already_imported"], spoofed["session_id"]);
    }

    #[cfg(unix)]
    #[test]
    fn fifo_and_swapped_candidates_are_refused_promptly() {
        use std::os::unix::fs::MetadataExt;
        let fixture = fixture();
        let roots = fixture.roots();
        // A FIFO squatting on a candidate name is excluded by the walk's
        // regular-file check…
        let fifo = fixture.claude_root.join("proj-a").join("pipe.jsonl");
        let status = std::process::Command::new("mkfifo").arg(&fifo).status().unwrap();
        assert!(status.success());
        let page = list_page(Some("claude"), 0, 25, &roots).unwrap();
        assert_eq!(page["sessions"].as_array().unwrap().len(), 1, "{page:?}");
        // …and a hand-built candidate for it refuses before open instead of
        // blocking forever on the FIFO.
        let meta = std::fs::symlink_metadata(&fifo).unwrap();
        assert!(!meta.is_file());
        let fifo_candidate = Candidate {
            source: 0,
            path: fifo,
            mtime: 0.0,
            size: meta.len(),
            handle: String::new(),
            identity: Some((meta.dev(), meta.ino())),
        };
        let err = parse_candidate(&fifo_candidate).err().expect("FIFO candidate must refuse");
        assert!(err.message.contains("no longer available"), "{err:?}");

        // Swap-to-symlink after the walk: what sits at the path is no longer
        // the file the walk saw.
        let candidate = candidates(Some("claude"), &roots)
            .into_iter()
            .find(|candidate| candidate.path == fixture.claude_file.canonicalize().unwrap())
            .expect("walked candidate");
        let outside = fixture._dir.path().join("outside.jsonl");
        std::fs::write(&outside, CLAUDE_JSONL).unwrap();
        std::fs::remove_file(&fixture.claude_file).unwrap();
        std::os::unix::fs::symlink(&outside, &fixture.claude_file).unwrap();
        let err = parse_candidate(&candidate).err().expect("swapped candidate must refuse");
        assert!(err.message.contains("no longer available"), "{err:?}");

        // A different regular file at the path (identity mismatch) refuses too.
        let other = fixture._dir.path().join("other.jsonl");
        std::fs::write(&other, CLAUDE_JSONL).unwrap();
        let mismatched = Candidate {
            source: 0,
            path: other.clone(),
            mtime: 0.0,
            size: std::fs::metadata(&other).unwrap().len(),
            handle: String::new(),
            identity: candidate.identity,
        };
        let err = parse_candidate(&mismatched).err().expect("mismatched candidate must refuse");
        assert!(err.message.contains("no longer available"), "{err:?}");
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_directories_are_never_descended() {
        let fixture = fixture();
        let outside = fixture._dir.path().join("elsewhere");
        std::fs::create_dir_all(outside.join("proj-x")).unwrap();
        std::fs::write(outside.join("proj-x").join("hidden.jsonl"), CLAUDE_JSONL).unwrap();
        std::os::unix::fs::symlink(outside.join("proj-x"), fixture.claude_root.join("linked-proj")).unwrap();
        let codex_outside = fixture._dir.path().join("codex-elsewhere");
        std::fs::create_dir_all(&codex_outside).unwrap();
        std::fs::write(codex_outside.join("rollout-hidden.jsonl"), CODEX_JSONL).unwrap();
        std::os::unix::fs::symlink(&codex_outside, fixture.codex_root.join("linked-dir")).unwrap();

        let roots = fixture.roots();
        let claude = list_page(Some("claude"), 0, 25, &roots).unwrap();
        assert_eq!(claude["sessions"].as_array().unwrap().len(), 1, "{claude:?}");
        let codex = list_page(Some("codex"), 0, 25, &roots).unwrap();
        assert_eq!(codex["sessions"].as_array().unwrap().len(), 1, "{codex:?}");
    }

    #[test]
    fn pre_seeded_directory_without_marker_is_refused() {
        let fixture = fixture();
        let (_profile, library) = profile_library();
        let roots = fixture.roots();
        let handle = fixture.handle("claude");
        let (candidate, parsed) = resolve(&handle, &roots).unwrap();
        let key = origin_key(&candidate, &parsed);
        // Squat on the deterministic import id with a transcript-carrying
        // directory that carries no foreign-source marker.
        let seeded_id = format!("session-create-{}", sha256_hex(key.as_bytes()));
        let seeded_dir = library.root().join("sessions").join(&seeded_id);
        std::fs::create_dir_all(&seeded_dir).unwrap();
        let seeded = build_history(&[
            ("user".to_owned(), "seeded transcript".to_owned()),
            ("assistant".to_owned(), "seeded reply".to_owned()),
        ]);
        mercury_engine::create_conversation(&seeded_dir, &seeded).unwrap();

        let err = import(&handle, &library, &roots).unwrap_err();
        assert!(
            err.message.contains("Refusing to adopt") || format!("{err:?}").contains("Refusing to adopt"),
            "{err:?}"
        );
        assert!(library.session_for_request_key(&key).is_none(), "a refused adoption publishes nothing");
        assert!(library.sessions(None).unwrap().is_empty());
    }

    #[test]
    fn cwd_and_title_guess_are_capped_at_parse() {
        let fixture = fixture();
        let long_cwd = "x".repeat(MAX_CWD_CHARS + 100);
        let long_summary = "y".repeat(MAX_TITLE_CHARS + 100);
        let file = fixture.claude_root.join("proj-a").join("caps.jsonl");
        std::fs::write(
            &file,
            format!(
                "{{\"type\":\"summary\",\"summary\":\"{long_summary}\"}}\n{{\"type\":\"user\",\"cwd\":\"{long_cwd}\",\"sessionId\":\"caps\",\"message\":{{\"role\":\"user\",\"content\":\"hello\"}}}}\n"
            ),
        )
        .unwrap();
        let roots = fixture.roots();
        let candidate = candidates(Some("claude"), &roots)
            .into_iter()
            .find(|candidate| candidate.handle == handle_for("claude", &file.canonicalize().unwrap()))
            .expect("caps candidate");
        let parsed = parse_candidate(&candidate).unwrap();
        assert_eq!(parsed.cwd.as_ref().unwrap().chars().count(), MAX_CWD_CHARS);
        assert_eq!(parsed.title_guess.as_ref().unwrap().chars().count(), MAX_TITLE_CHARS);
    }

    #[test]
    fn invalid_utf8_lines_are_skipped_not_lossily_imported() {
        let fixture = fixture();
        let file = fixture.claude_root.join("proj-a").join("mixed.jsonl");
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"hello\"}}\n");
        bytes.extend_from_slice(b"{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"bad ");
        bytes.push(0xFF);
        bytes.extend_from_slice(b"\"}}\n");
        bytes.extend_from_slice(b"{\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"content\":\"reply\"}}\n");
        std::fs::write(&file, &bytes).unwrap();

        let roots = fixture.roots();
        let handle = handle_for("claude", &file.canonicalize().unwrap());
        let (_profile, library) = profile_library();
        let imported = import(&handle, &library, &roots).unwrap();
        let summary = library.session(imported["session_id"].as_str().unwrap()).unwrap();
        let (history, _) = mercury_engine::saved_conversation(&summary.directory).unwrap().expect("mixed conversation saved");
        assert_eq!(history.turns.len(), 1);
        assert_eq!(history.turns[0].prompt, "hello");
        let texts: Vec<String> = history.turns
            .iter()
            .flat_map(|turn| {
                std::iter::once(turn.prompt.clone()).chain(turn.entries.iter().map(|entry| match entry {
                    Entry::Assistant { text, .. } => text.clone(),
                    _ => String::new(),
                }))
            })
            .collect();
        assert!(
            texts.iter().all(|text| !text.contains('\u{fffd}') && !text.contains("bad")),
            "the invalid line must be skipped whole: {texts:?}"
        );
    }

    #[test]
    fn import_caps_stored_turn_text() {
        let fixture = fixture();
        let long = "z".repeat(MAX_IMPORTED_TURN_CHARS + 10);
        let file = fixture.claude_root.join("proj-a").join("longturn.jsonl");
        std::fs::write(
            &file,
            format!(
                "{{\"type\":\"user\",\"message\":{{\"role\":\"user\",\"content\":\"{long}\"}}}}\n{{\"type\":\"assistant\",\"message\":{{\"role\":\"assistant\",\"content\":\"ok\"}}}}\n"
            ),
        )
        .unwrap();
        let roots = fixture.roots();
        let handle = handle_for("claude", &file.canonicalize().unwrap());
        let (_profile, library) = profile_library();
        let imported = import(&handle, &library, &roots).unwrap();
        let summary = library.session(imported["session_id"].as_str().unwrap()).unwrap();
        let (history, _) = mercury_engine::saved_conversation(&summary.directory).unwrap().expect("long-turn conversation saved");
        assert_eq!(history.turns.len(), 1);
        assert!(history.turns[0].prompt.ends_with(IMPORT_TRUNCATED_SUFFIX), "tail: {:?}", &history.turns[0].prompt[history.turns[0].prompt.len().saturating_sub(40)..]);
        assert_eq!(
            history.turns[0].prompt.chars().count(),
            MAX_IMPORTED_TURN_CHARS + IMPORT_TRUNCATED_SUFFIX.chars().count()
        );
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_paths_get_distinct_handles() {
        use std::os::unix::ffi::OsStringExt;
        // Invalid-UTF-8 file names cannot be created on this host's
        // filesystem (APFS answers EILSEQ), so exercise the derivation on
        // in-memory paths: byte-distinct names that collapse to one lossy
        // display must still mint distinct handles.
        let path = |byte: u8| {
            let mut name = b"/root/proj/a".to_vec();
            name.push(byte);
            name.extend_from_slice(b".jsonl");
            PathBuf::from(std::ffi::OsString::from_vec(name))
        };
        let (first, second) = (path(0xFF), path(0xFE));
        assert_eq!(first.display().to_string(), second.display().to_string());
        assert_ne!(path_bytes(&first), path_bytes(&second));
        assert_ne!(handle_for("claude", &first), handle_for("claude", &second));
    }

    #[test]
    fn relative_env_override_roots_are_ignored() {
        assert_eq!(override_root("relative/path", "projects"), None);
        assert_eq!(override_root("   ", "projects"), None);
        assert_eq!(override_root("", "projects"), None);
        assert_eq!(override_root("/abs/path", "projects"), Some(PathBuf::from("/abs/path/projects")));
        let home_root = override_root("~/somewhere", "projects").expect("expanded home override");
        assert!(home_root.is_absolute(), "{home_root:?}");
        assert!(home_root.ends_with("projects"), "{home_root:?}");
        assert!(home_root.parent().unwrap().ends_with("somewhere"), "{home_root:?}");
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
            // Discovery reads host-local files (cwd/title/excerpts): private
            // local client only, like the import, so canonical non-local
            // peers cannot read them either; members are already refused.
            assert!(PRIVATE.contains(&method), "{method} is PRIVATE-gated");
        }
        let operation = classify("session.foreign.import", &json!({})).unwrap();
        assert_eq!(operation.target, Target::Profile);
        assert_eq!(operation.actions, &["edit_profile"]);
        // The import writes a new stored session into the profile: private
        // local client only, like projects.create; members never reach it.
        assert!(PRIVATE.contains(&"session.foreign.import"));
    }
}
