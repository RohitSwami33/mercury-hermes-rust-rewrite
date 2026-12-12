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
    if !text.trim_start().starts_with('{') {
        return None;
    }
    let result: Value = serde_json::from_str(text).ok()?;
    let split = result["stdout"].is_string() && result["stderr"].is_string();
    let mut preview = json!({});
    for &key in bodies {
        if let Some(body) = result[key].as_str() {
            let cap = if split && matches!(key, "stdout" | "stderr") {
                (limit / 2).max(1)
            } else {
                limit
            };
            preview[key] = Value::String(body.chars().take(cap).collect());
        }
    }
    for &key in metadata.iter().chain(["error"].iter()) {
        match &result[key] {
            Value::String(value) => {
                let cap = if key == "error" { limit } else { 256 };
                preview[key] = Value::String(value.chars().take(cap).collect());
            }
            value @ (Value::Bool(_) | Value::Number(_)) => preview[key] = value.clone(),
            _ => {}
        }
    }
    (preview != json!({})).then(|| preview.to_string())
}

/// Walk backwards once. The first prompt after the page bounds the only turn
/// that can have an attachment on a later page.
pub(crate) fn bound(rows: &mut [Value], following: &[Value], limit: usize) {
    let mut media = following.iter().take_while(|row| row["role"] != "user").any(assistant_media);
    for row in rows.iter_mut().rev() {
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
                if chars <= limit || text.contains("MEDIA:") {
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

#[cfg(test)]
mod tests;
