//! Bounded previews of stored tool output.
//!
//! A stock desktop client reads a long chat 120 rows at a time and passes `tool_preview_chars`
//! (2048 in the shipped client) so a multi-megabyte `terminal` result does not cross the wire on
//! every page. A row that was cut says so with `content_truncated`, `content_chars` and
//! `content_bytes`, which is how the client tells a genuinely short result from a bounded one.
//!
//! Structured cards and plugin results used by a media reply need the full result.
//! Some tools store a JSON object as text. Preview the body inside that object so
//! readers can still parse the exit status, error and file metadata.
use serde_json::{json, Value};

/// Tool names whose results structured desktop cards read whole.
pub(crate) const WHOLE_TOOLS: &[&str] = &[
    "edit_file",
    "patch",
    "write_file",
    "clarify",
    "todo",
    "todo_list",
    "image_generate",
    "delegate_task",
    "manage_connections",
    "setup_mcp",
    "manage_catalog",
    "set_theme",
    "setup_beat",
    "tool_call",
    "message_agent",
    "text_to_speech",
    "browser_take_screenshot",
    "vision_analyze",
    "web_search",
];

/// The tool name a row carries. The page projection writes `tool_name`; the stored row is `name`.
fn tool_name(row: &Value) -> &str {
    row["tool_name"]
        .as_str()
        .or_else(|| row["name"].as_str())
        .unwrap_or_default()
}

fn assistant_media(row: &Value) -> bool {
    row["role"] == "assistant" && row["content"].as_str().is_some_and(|text| text.contains("MEDIA:"))
}

/// Plugin renderers use the producing result. Ordinary text tools still get previews
/// when an unrelated plugin in the same turn renders an attachment.
fn generic_text(name: &str) -> bool {
    matches!(
        name,
        "terminal" | "execute_code" | "read_file" | "search_files" | "list_files" | "web_extract"
            | "browser_exec" | "browser_snapshot" | "skill_view" | "session_search"
    )
}

/// The desktop renders agent-to-agent replies from the full result of the
/// issuing terminal command. Other commands in the same batch remain bounded.
fn delivery(previous: &[Value], row: &Value) -> bool {
    let Some(id) = row["tool_call_id"].as_str() else { return false };
    let Some(calls) = previous.iter().rev().find(|row| row["role"] == "assistant")
        .and_then(|issuer| issuer["tool_calls"].as_array()) else { return false };
    calls.iter().any(|call| {
        // Imported calls may bridge provider IDs as call_id|response_item_id.
        let paired = ["id", "call_id", "response_item_id"].iter()
            .filter_map(|key| call[*key].as_str())
            .flat_map(|key| key.split('|'))
            .any(|key| !key.is_empty() && id.split('|').any(|part| part == key));
        if !paired {
            return false;
        }
        let Some(args) = call["function"]["arguments"].as_str() else { return false };
        let args = args.to_ascii_lowercase();
        args.split_once("-p ")
            .and_then(|(_, tail)| tail.split_once("chat"))
            .and_then(|(_, tail)| tail.split_once("-q "))
            .is_some_and(|(_, tail)| tail.contains("message from"))
    })
}

/// Preserve the fields the stock client uses for status badges and pagination. Never
/// copy an arbitrary nested value or an unbounded metadata string into the preview.
fn envelope(name: &str, text: &str, limit: usize) -> Option<String> {
    let (bodies, metadata): (&[&str], &[&str]) = match name {
        "terminal" | "execute_code" => (
            &["output", "stdout", "stderr"],
            &["exit_code", "success", "ok", "status", "duration_s", "duration_seconds", "session_id"],
        ),
        "read_file" => (
            &["content"],
            &["total_lines", "file_size", "path", "truncated", "next_offset", "is_binary"],
        ),
        "search_files" | "browser_snapshot" => (
            &["matches_text", "snapshot"],
            &["total_count", "count", "truncated", "url", "title"],
        ),
        _ => return None,
    };
    if !text.trim_start_matches(' ').starts_with('{') {
        return None;
    }
    let result: Value = serde_json::from_str(text).ok()?;
    let split = result["stdout"].is_string() && result["stderr"].is_string();
    let mut preview = serde_json::Map::new();
    for &key in bodies {
        if let Some(body) = result[key].as_str() {
            let cap = if split && matches!(key, "stdout" | "stderr") {
                (limit / 2).max(1)
            } else {
                limit
            };
            preview.insert(key.into(), Value::String(body.chars().take(cap).collect()));
        }
    }
    // Native search results use a matches array. Keep the raw text prefix for
    // unfamiliar bodies instead of reducing them to a status flag.
    if preview.is_empty() {
        return None;
    }
    for &key in metadata.iter().chain(["error"].iter()) {
        match &result[key] {
            Value::String(value) => {
                let cap = if key == "error" { limit } else { 256 };
                preview.insert(key.into(), Value::String(value.chars().take(cap).collect()));
            }
            value @ (Value::Bool(_) | Value::Number(_)) => {
                preview.insert(key.into(), value.clone());
            }
            _ => {}
        }
    }
    Some(Value::Object(preview).to_string())
}

/// Walk backwards once. The first prompt after the page bounds the only turn
/// that can have an attachment on a later page.
pub(crate) fn bound(rows: &mut [Value], page: std::ops::Range<usize>, limit: usize) {
    let mut media = rows[page.end..].iter().take_while(|row| row["role"] != "user").any(assistant_media);
    for index in page.rev() {
        let (previous, rest) = rows.split_at_mut(index);
        let row = &mut rest[0];
        match row["role"].as_str() {
            Some("user") => media = false,
            Some("assistant") => media |= assistant_media(row),
            Some("tool") => {
                let name = tool_name(row);
                if name.is_empty() || WHOLE_TOOLS.contains(&name) || (media && !generic_text(name)) {
                    continue;
                }
                let Some(text) = row["content"].as_str() else { continue };
                let chars = text.chars().count();
                if chars <= limit || text.contains("MEDIA:") || text.starts_with("\0json:")
                    || (name == "terminal" && delivery(previous, row))
                {
                    continue;
                }
                let bytes = text.len();
                let preview = envelope(name, text, limit)
                    .unwrap_or_else(|| text.chars().take(limit).collect());
                row["content"] = Value::String(preview.clone());
                row["text"] = Value::String(preview);
                row["content_truncated"] = json!(true);
                row["content_chars"] = json!(chars);
                row["content_bytes"] = json!(bytes);
            }
            _ => {}
        }
    }
}

/// Entries on the two sides of a physical page boundary within a turn.
/// A prompt is a hard boundary for both delivery calls and attachments.
fn boundary(history: &super::History, mut offset: usize) -> (&[super::Entry], &[super::Entry]) {
    for turn in &history.turns {
        if offset == 0 {
            break;
        }
        if offset <= turn.entries.len() {
            return turn.entries.split_at(offset - 1);
        }
        offset -= 1 + turn.entries.len();
    }
    (&[], &[])
}

/// Supply only the call metadata and media flag from outside the page.
/// Never copy an adjacent tool result or include the hints in the response.
pub(super) fn bound_page(history: &super::History, start: usize, rows: &mut Vec<Value>, limit: usize) {
    use super::Entry;
    if !rows.iter().any(|row| row["role"] == "tool") {
        return;
    }
    let count = rows.len();
    let (before, _) = boundary(history, start);
    let (_, after) = boundary(history, start + count);
    let media = after.iter().take_while(|entry| !matches!(entry, Entry::User { .. }))
        .any(|entry| matches!(entry, Entry::Assistant { text, .. } if text.contains("MEDIA:")));
    let issuer = before.iter().rev().find(|entry| !matches!(entry, Entry::Tool { .. }));
    let first = if let Some(Entry::Assistant { calls, .. }) = issuer {
        let calls: Vec<_> = calls.iter().map(|call| {
            json!({"id":call.id,"function":{"arguments":call.arguments}})
        }).collect();
        rows.insert(0, json!({"role":"assistant","tool_calls":calls}));
        1
    } else {
        0
    };
    if media {
        rows.push(json!({"role":"assistant","content":"MEDIA:"}));
    }
    bound(rows, first..first + count, limit);
    rows.truncate(first + count);
    if first != 0 {
        rows.remove(0);
    }
}

#[cfg(test)]
mod tests;
