//! Bounded previews of stored tool output.
//!
//! A stock desktop client reads a long chat 120 rows at a time and passes `tool_preview_chars`
//! (2048 in the shipped client) so a multi-megabyte `terminal` result does not cross the wire on
//! every page. A row that was cut says so with `content_truncated`, `content_chars` and
//! `content_bytes`, which is how the client tells a genuinely short result from a bounded one.
//!
//! Two kinds of tool row stay whole. A structured card (`write_file`, `patch`, `web_search`, ...)
//! renders from the result itself, so cutting it would break the card. A row whose turn renders an
//! attachment through a `MEDIA:` reply also stays whole, because the plugin media renderer finds
//! the producing call from that result.
//!
//! Mercury stores a tool result as plain text (`Entry::Tool.result`), so the JSON-envelope slicing
//! the stock SQL projection does for `terminal`/`read_file` envelopes has no counterpart here: an
//! eligible row is cut as text.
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

/// The bounded copy of one tool result and the sizes the client reports for it.
struct Preview {
    text: String,
    chars: usize,
    bytes: usize,
}

/// The tool name a row carries. The page projection writes `tool_name`; the stored row is `name`.
fn tool_name(row: &Value) -> &str {
    row["tool_name"]
        .as_str()
        .or_else(|| row["name"].as_str())
        .unwrap_or_default()
}

/// Whether an assistant reply between this row and the next prompt renders an attachment, which
/// keeps the producing result whole.
fn media_follows(rows: &[Value], index: usize) -> bool {
    rows[index + 1..]
        .iter()
        .take_while(|row| row["role"] != "user")
        .any(|row| {
            row["content"]
                .as_str()
                .is_some_and(|text| text.contains("MEDIA:"))
        })
}

/// The first `limit` characters of `text`, with the full sizes kept for the client.
fn bounded(text: &str, limit: usize) -> Preview {
    Preview {
        text: text.chars().take(limit).collect(),
        chars: text.chars().count(),
        bytes: text.len(),
    }
}

/// Whether the row at `index` is a tool result the page may cut.
fn eligible(rows: &[Value], index: usize, limit: usize) -> bool {
    let row = &rows[index];
    if row["role"] != "tool" {
        return false;
    }
    let Some(text) = row["content"].as_str() else {
        return false;
    };
    if text.chars().count() <= limit {
        return false;
    }
    let name = tool_name(row);
    if name.is_empty() || WHOLE_TOOLS.contains(&name) || text.contains("MEDIA:") {
        return false;
    }
    !media_follows(rows, index)
}

/// Cut every eligible tool result in `rows` to `limit` characters.
pub(crate) fn bound(rows: &mut [Value], limit: usize) {
    for index in 0..rows.len() {
        if !eligible(rows, index, limit) {
            continue;
        }
        let preview = bounded(rows[index]["content"].as_str().unwrap_or_default(), limit);
        let row = &mut rows[index];
        row["content"] = json!(preview.text);
        // The desktop renders `text`; leaving it whole would undo the bound on the wire.
        row["text"] = json!(preview.text);
        row["content_truncated"] = json!(true);
        row["content_chars"] = json!(preview.chars);
        row["content_bytes"] = json!(preview.bytes);
    }
}

#[cfg(test)]
mod tests;
