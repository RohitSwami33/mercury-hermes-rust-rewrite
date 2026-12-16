//! Build saved session documents and render exports from a captured transcript.

use serde_json::{Value, json};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ExportFormat {
    Jsonl,
    Json,
    Markdown,
}

impl ExportFormat {
    fn normalized(self) -> &'static str {
        match self {
            Self::Jsonl => "jsonl",
            Self::Json => "json",
            Self::Markdown => "md",
        }
    }
}

pub(super) fn format(params: &Value) -> Result<ExportFormat, String> {
    match params.get("format") {
        None | Some(Value::Null) => Ok(ExportFormat::Json),
        Some(value) => {
            let raw = value
                .as_str()
                .ok_or_else(|| "format must be a string".to_owned())?;
            match raw.trim().to_ascii_lowercase().as_str() {
                "" | "jsonl" => Ok(if raw.trim().is_empty() { ExportFormat::Json } else { ExportFormat::Jsonl }),
                "json" | "snapshot" => Ok(ExportFormat::Json),
                "md" | "markdown" => Ok(ExportFormat::Markdown),
                token => Err(format!(
                    "Unknown format '{token}' - expected one of: jsonl, json, md"
                )),
            }
        }
    }
}

fn export_filename(session_id: &str, format: ExportFormat) -> String {
    let safe: String = session_id
        .chars()
        .filter(|ch| ch.is_alphanumeric() || *ch == '-' || *ch == '_')
        .collect();
    let safe = if safe.is_empty() { "session".to_owned() } else { safe };
    format!("hermes_session_{safe}.{}", format.normalized())
}

pub(super) fn document(session_id: &str, info: &Value, messages: Vec<Value>) -> Value {
    json!({"id":session_id,"title":info["title"],"source":info["source"],"model":info["model"],
        "started_at":info["started_at"],"message_count":messages.len(),"messages":messages})
}

pub(super) fn render(sid: &str, format: ExportFormat, redact: bool, mut document: Value) -> Value {
    if redact {
        redact_export_document(&mut document);
    }
    let content = match format {
        ExportFormat::Jsonl => {
            format!("{}\n", serde_json::to_string(&document).unwrap_or_default())
        }
        ExportFormat::Json => serde_json::to_string_pretty(&document).unwrap_or_default(),
        ExportFormat::Markdown => render_session_export_markdown(&document),
    };
    let filename = export_filename(sid, format);
    json!({"session_id":sid,"format":format.normalized(),"filename":filename,
        "content":content,"message_count":document["message_count"]})
}

// Keep structured fields, assignments and embedded text in sync.
// ASCII case folding covers camelCase with the unseparated spellings.
const CREDENTIAL_KEYS: &[&str] = &[
    "password", "passwd", "passphrase", "secret", "token", "authorization",
    "credential", "cookie", "access_token", "auth_token",
    "api_key", "api-key", "apikey",
    "access_key", "access-key", "accesskey",
    "private_key", "private-key", "privatekey",
];

fn secret_named_key(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    CREDENTIAL_KEYS.iter().any(|word| key.contains(word))
}

fn is_export_token_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')
}

/// Scrub common credential shapes from one export string: secret-named
/// `key=value` assignments, `<secret keyword> is <value>` prose, Bearer
/// tokens, and known token prefixes (`sk-`, `ghp_`, `AKIA…`). This is a
/// subset of upstream `agent.redact` force mode, applied only when the
/// caller asked for `redact: true`.
fn redact_export_text(text: &str) -> String {
    scrub_secret_keyword_values(&scrub_secret_assignments(text))
}

/// Opening quote of a scrubbed value, allowing JSON-escaped quotes (`\"v\"`).
/// Returns the quote byte and whether it was escape-prefixed.
fn value_quote(bytes: &[u8], at: usize) -> Option<(u8, bool)> {
    match bytes.get(at) {
        Some(q @ (b'"' | b'\'')) => Some((*q, false)),
        Some(b'\\') => match bytes.get(at + 1) {
            Some(q @ (b'"' | b'\'')) => Some((*q, true)),
            _ => None,
        },
        _ => None,
    }
}

/// Skip the rest of a compound key token (`password` in `password_hash`).
fn skip_key_tail(bytes: &[u8], mut probe: usize) -> usize {
    while probe < bytes.len()
        && (bytes[probe].is_ascii_alphanumeric() || matches!(bytes[probe], b'_' | b'-' | b'.')) {
        probe += 1;
    }
    probe
}

/// Content end and closer-quote index for a quoted value starting just past
/// its opener. Plain openers close at the next unescaped quote, so an
/// interior `\"` stays content. Escaped openers (`\"v\"`, JSON embedded in
/// text) close at an escaped quote followed by a non-word byte (delimiter
/// or end), so an interior `\"bravo` stays content without eating the text
/// after the real closer; absent such a closer, the first escaped quote is
/// the fallback so following text still survives.
fn scan_quoted_value(bytes: &[u8], mut value: usize, quote: u8, escaped_opener: bool) -> (usize, Option<usize>) {
    let mut fallback: Option<usize> = None;
    while value < bytes.len() {
        if bytes[value] == b'\\' {
            if escaped_opener && bytes.get(value + 1) == Some(&quote) {
                let after = bytes.get(value + 2);
                if after.is_none_or(|byte| !byte.is_ascii_alphanumeric() && *byte != b'_') {
                    return (value, Some(value + 1));
                }
                if fallback.is_none() { fallback = Some(value); }
            }
            value += 2;
        } else if bytes[value] == quote {
            return (value, Some(value));
        } else {
            value += 1;
        }
    }
    match fallback {
        Some(at) => (at, Some(at + 1)),
        None => (bytes.len(), None),
    }
}

fn scrub_secret_assignments(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    while let Some(eq_rel) = text[cursor..].find('=') {
        let eq = cursor + eq_rel;
        let mut key_end = eq;
        while key_end > cursor && bytes[key_end - 1].is_ascii_whitespace() { key_end -= 1; }
        let mut key_start = key_end;
        while key_start > cursor && (bytes[key_start - 1].is_ascii_alphanumeric() || matches!(bytes[key_start - 1], b'_' | b'-' | b'.')) {
            key_start -= 1;
        }
        if !secret_named_key(&text[key_start..key_end]) {
            out.push_str(&text[cursor..=eq]);
            cursor = eq + 1;
            continue;
        }
        out.push_str(&text[cursor..=eq]);
        let mut value = eq + 1;
        while value < bytes.len() && bytes[value].is_ascii_whitespace() { value += 1; }
        let (quote, escaped) = match value_quote(bytes, value) {
            Some((quote, escaped)) => (Some(quote), escaped),
            None => (None, false),
        };
        if quote.is_some() { value += if escaped { 2 } else { 1 }; }
        let start = value;
        if let Some(quote) = quote {
            // Quoted values may contain spaces: scan to the matching closer
            // (see scan_quoted_value), so `password="alpha\"bravo secret"`
            // cannot leak its tail and following text survives.
            let (content_end, closer) = scan_quoted_value(bytes, value, quote, escaped);
            value = content_end;
            if closer.is_some() || value > start {
                if escaped { out.push('\\'); }
                out.push(quote as char);
            }
            if value > start {
                out.push_str("***");
            }
            if let Some(quote_at) = closer {
                if escaped { out.push('\\'); }
                out.push(quote as char);
                value = quote_at + 1;
            }
        } else {
            while value < bytes.len() && !bytes[value].is_ascii_whitespace() && !matches!(bytes[value], b'"' | b'\'' | b',' | b'}' | b']') {
                value += 1;
            }
            if value > start {
                out.push_str("***");
            }
        }
        cursor = value.min(bytes.len());
    }
    out.push_str(&text[cursor..]);
    out
}

/// Skip whitespace and JSON key quoting (`"key"`, `'key'`, `\"key\"`) between
/// a secret keyword and its separator.
fn skip_spaces_and_key_quotes(bytes: &[u8], mut probe: usize) -> usize {
    loop {
        while probe < bytes.len() && bytes[probe].is_ascii_whitespace() { probe += 1; }
        match bytes.get(probe) {
            Some(b'"' | b'\'') => probe += 1,
            Some(b'\\') if matches!(bytes.get(probe + 1), Some(b'"' | b'\'')) => probe += 2,
            _ => break,
        }
    }
    probe
}

fn scrub_secret_keyword_values(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    while cursor < bytes.len() {
        let mut matched: Option<(usize, usize)> = None;
        for &keyword in CREDENTIAL_KEYS {
            let mut search = cursor;
            while let Some(rel) = lower[search..].find(keyword) {
                let start = search + rel;
                // Segment boundaries count: `_`, camelCase humps, and
                // non-alphanumerics all separate a credential keyword from
                // surrounding compound key text (`refresh_token`, `accessToken`).
                let before_ok = start == 0 || bytes[start - 1] == b'_'
                    || (!bytes[start - 1].is_ascii_alphanumeric() && bytes[start - 1] != b'_')
                    || (bytes[start - 1].is_ascii_lowercase() && bytes[start].is_ascii_uppercase());
                let after = start + keyword.len();
                let after_ok = bytes.get(after).is_none_or(|byte| *byte == b'_'
                    || (!byte.is_ascii_alphanumeric() && *byte != b'_')
                    || (byte.is_ascii_uppercase() && bytes[after - 1].is_ascii_lowercase()));
                // A bare keyword (no value separator) is prose, not a credential.
                // A JSON key adds its closing quote before the colon.
                let probe = skip_spaces_and_key_quotes(bytes, skip_key_tail(bytes, after));
                let has_separator = bytes.get(probe).is_some_and(|byte| matches!(byte, b':' | b'='))
                    || lower[probe..].starts_with("is")
                        && bytes.get(probe + 2).is_none_or(|byte| !byte.is_ascii_alphanumeric());
                if before_ok && after_ok && has_separator {
                    if matched.is_none_or(|(best, _)| start < best) {
                        matched = Some((start, after));
                    }
                    break;
                }
                search = start + keyword.len();
            }
        }
        let Some((_start, after)) = matched else { break };
        let mut probe = skip_spaces_and_key_quotes(bytes, skip_key_tail(bytes, after));
        if lower[probe..].starts_with("is") {
            probe += 2;
            while probe < bytes.len() && bytes[probe].is_ascii_whitespace() { probe += 1; }
        }
        if matches!(bytes.get(probe), Some(b':' | b'=')) {
            probe += 1;
            while probe < bytes.len() && bytes[probe].is_ascii_whitespace() { probe += 1; }
        }
        let (quote, escaped) = match value_quote(bytes, probe) {
            Some((quote, escaped)) => (Some(quote), escaped),
            None => (None, false),
        };
        if quote.is_some() { probe += if escaped { 2 } else { 1 }; }
        let value_start = probe;
        let mut closer: Option<usize> = None;
        if let Some(quote) = quote {
            // Quoted values may contain spaces: scan to the matching closer
            // (see scan_quoted_value), so `{"password":"alpha\"bravo
            // secret"}` cannot leak its tail and following text survives.
            let (content_end, found) = scan_quoted_value(bytes, probe, quote, escaped);
            probe = content_end;
            closer = found;
        } else {
            while probe < bytes.len() && !bytes[probe].is_ascii_whitespace() && !matches!(bytes[probe], b'"' | b'\'' | b',' | b'}' | b']') {
                probe += 1;
            }
        }
        if probe == value_start {
            out.push_str(&text[cursor..after]);
            cursor = after;
            continue;
        }
        out.push_str(&text[cursor..value_start]);
        out.push_str("***");
        if let Some(quote) = quote
            && let Some(quote_at) = closer
        {
            if escaped { out.push('\\'); }
            out.push(quote as char);
            probe = quote_at + 1;
        }
        cursor = probe.min(bytes.len());
    }
    out.push_str(&text[cursor..]);
    scrub_bearer_and_known_tokens(&out)
}

fn scrub_bearer_and_known_tokens(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    while cursor < bytes.len() {
        // Bearer tokens first: keep the scheme word, replace the credential.
        // Any whitespace run (or a colon) may separate scheme and token.
        if lower[cursor..].starts_with("bearer")
            && (cursor == 0 || !(bytes[cursor - 1].is_ascii_alphanumeric() || bytes[cursor - 1] == b'_'))
        {
            let mut value = cursor + "bearer".len();
            let mut separated = false;
            while value < bytes.len() && bytes[value].is_ascii_whitespace() { value += 1; separated = true; }
            if bytes.get(value) == Some(&b':') {
                value += 1;
                while value < bytes.len() && bytes[value].is_ascii_whitespace() { value += 1; }
                separated = true;
            }
            let start = value;
            while value < bytes.len() && (bytes[value].is_ascii_alphanumeric() || matches!(bytes[value], b'_' | b'-' | b'.' | b'~' | b'+' | b'/' | b'=')) {
                value += 1;
            }
            if separated && value >= start + 8 {
                out.push_str(&text[cursor..start]);
                out.push_str("***");
                cursor = value;
                continue;
            }
        }
        if is_export_token_char(bytes[cursor]) {
            let mut end = cursor;
            while end < bytes.len() && (is_export_token_char(bytes[end]) || matches!(bytes[end], b'.' | b'+' | b'/' | b'=')) { end += 1; }
            let run = &text[cursor..end];
            let known = run.len() >= 16 && (run.starts_with("sk-") || run.starts_with("sk-proj-") || run.starts_with("sk_live_") || run.starts_with("SK-")
                || run.starts_with("ghp_") || run.starts_with("gho_") || run.starts_with("ghs_") || run.starts_with("github_pat_")
                || run.starts_with("xoxb-") || run.starts_with("xoxp-") || run.starts_with("xoxa-")
                || run.starts_with("xoxr-") || run.starts_with("AKIA") || run.starts_with("ASIA") || run.starts_with("AIza")
                || (run.starts_with("eyJ") && run.contains('.')));
            if known {
                out.push_str("***");
            } else {
                out.push_str(run);
            }
            cursor = end;
            continue;
        }
        let next = text[cursor..].chars().next().unwrap_or_default();
        out.push(next);
        cursor += next.len_utf8();
    }
    out
}

/// Scrub every string (and object key) in an export document, mirroring
/// upstream `redact_session_data`: secret-named string values are replaced
/// wholesale, keys that mask to the same text gain a numeric suffix.
fn redact_export_document(document: &mut Value) {
    match document {
        Value::String(text) => *text = redact_export_text(text),
        Value::Array(items) => {
            for item in items {
                redact_export_document(item);
            }
        }
        Value::Object(fields) => {
            let mut cleaned = serde_json::Map::new();
            for (key, mut value) in std::mem::take(fields) {
                if secret_named_key(&key) && !value.is_null() {
                    value = json!("***");
                } else {
                    redact_export_document(&mut value);
                }
                let base = redact_export_text(&key);
                let mut unique = base.clone();
                let mut suffix = 2;
                while cleaned.contains_key(&unique) {
                    unique = format!("{base}#{suffix}");
                    suffix += 1;
                }
                cleaned.insert(unique, value);
            }
            *fields = cleaned;
        }
        _ => {}
    }
}

#[cfg(test)]
#[test]
fn redact_export_text_covers_compound_quoted_and_whitespace_forms() {
    let cases = [
        ("{\"refresh_token\":\"refreshsecretvalue\"}", "refreshsecretvalue"),
        ("{\"accessToken\":\"tokvalue123456\"}", "tokvalue123456"),
        ("{\"password_hash\":\"hashvalue123456\"}", "hashvalue123456"),
        ("password:\nnewlinevalsecret", "newlinevalsecret"),
        ("password\t=\ttabeqsecret", "tabeqsecret"),
        ("password\tis\ttabsecretvalue", "tabsecretvalue"),
        ("{'password':'sqkeydqval'}", "sqkeydqval"),
        ("{\\\"password\\\":\\\"deepsecretvalue\\\"}", "deepsecretvalue"),
        ("Authorization: opaqueheadervalue123", "opaqueheadervalue123"),
        ("custom credential: credvalue123456", "credvalue123456"),
        ("Bearer  abcdefgh12345678", "abcdefgh12345678"),
        ("Bearer\tabcdefgh12345678", "abcdefgh12345678"),
        ("Bearer: abcdefgh12345678", "abcdefgh12345678"),
        ("{\"password\":\"alpha\\\"bravotail secret\"}", "bravotail secret"),
        ("password=\"alpha\\\"bravotail secret\"", "bravotail secret"),
        ("{\\\"password\\\":\\\"alpha\\\"bravotail secret\\\"}", "bravotail secret"),
    ];
    for (index, (input, secret)) in cases.iter().enumerate() {
        let out = redact_export_text(input);
        assert!(!out.contains(secret), "redaction must hide the secret (case {index})");
        assert!(out.contains("***"), "redaction must mark the scrub (case {index})");
    }
    // Text after an escaped-JSON password must survive the scrub.
    let preserved = redact_export_text("{\\\"password\\\":\\\"hunter2secret\\\"} keep this tail text");
    assert!(!preserved.contains("hunter2secret"), "escaped-JSON password must be scrubbed");
    assert!(preserved.contains("keep this tail text"), "following text must survive the scrub");
    let preserved = redact_export_text("{\"password\":\"alpha\\\"bravotail secret\"} and schema note");
    assert!(!preserved.contains("bravotail"), "escaped-quote tail must be scrubbed");
    assert!(preserved.contains("and schema note"), "following text must survive the scrub");
    let mut document = json!({"token": 123456789012u64, "cookie": "session=cookvalue123",
        "nested": {"password_hash": "$2b$10$abcdefvalue"}});
    redact_export_document(&mut document);
    let rendered = document.to_string();
    assert!(!rendered.contains("123456789012"), "numeric secret field must be scrubbed");
    assert!(!rendered.contains("cookvalue123"), "cookie secret must be scrubbed");
    assert!(!rendered.contains("abcdefvalue"), "nested password hash must be scrubbed");
}

fn export_heading_text(value: &str) -> String {
    let text = value.lines().collect::<Vec<_>>().join(" ").trim().to_owned();
    if text.is_empty() { "unknown".to_owned() } else { text }
}

fn export_html_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#x27;")
}

fn export_fenced_text(text: &str) -> String {
    let mut fence = "```".to_owned();
    while text.contains(&fence) {
        fence.push('`');
    }
    format!("{fence}text\n{text}\n{fence}")
}

fn export_epoch_text(seconds: f64) -> Option<String> {
    chrono::DateTime::from_timestamp(seconds.floor() as i64, 0)
        .map(|dt| dt.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
}

fn export_value_timestamp(value: &Value) -> Option<String> {
    if let Some(seconds) = value.as_f64() {
        export_epoch_text(seconds)
    } else {
        value.as_str().filter(|text| !text.is_empty()).map(str::to_owned)
    }
}

fn export_message_text(message: &Value) -> String {
    if let Some(parts) = message["content"].as_array() {
        return parts
            .iter()
            .filter_map(|part| {
                part.as_str()
                    .or_else(|| part["text"].as_str())
                    .or_else(|| part["content"].as_str())
                    .filter(|text| !text.is_empty())
                    .map(str::to_owned)
            })
            .collect::<Vec<_>>()
            .join("\n");
    }
    if let Some(text) = message["content"].as_str().or_else(|| message["text"].as_str()) {
        return text.to_owned();
    }
    match message.get("content") {
        Some(value) if !value.is_null() => serde_json::to_string(value).unwrap_or_default(),
        _ => String::new(),
    }
}

fn export_role_label(role: &str) -> String {
    match role {
        "user" => "User".to_owned(),
        "assistant" => "Assistant".to_owned(),
        _ => {
            let mut chars = role.chars();
            match chars.next() {
                Some(first) => {
                    first.to_uppercase().collect::<String>() + &chars.as_str().to_ascii_lowercase()
                }
                None => "Unknown".to_owned(),
            }
        }
    }
}

fn render_session_export_markdown(session: &Value) -> String {
    let session_id = session["id"].as_str().filter(|id| !id.is_empty()).unwrap_or("unknown");
    let title = session["title"]
        .as_str()
        .map(str::trim)
        .filter(|title| !title.is_empty())
        .unwrap_or(session_id);
    let mut lines = vec![format!("# Session: {}", export_heading_text(title))];
    lines.push(format!("- Session ID: `{session_id}`"));
    for (key, label) in [("source", "Source"), ("model", "Model")] {
        if let Some(value) = session[key].as_str().filter(|value| !value.is_empty()) {
            lines.push(format!("- {label}: `{value}`"));
        }
    }
    if let Some(title) = session["title"]
        .as_str()
        .map(|title| title.lines().collect::<Vec<_>>().join(" ").trim().to_owned())
        .filter(|title| !title.is_empty())
    {
        lines.push(format!("- Title: {title}"));
    }
    if let Some(started) = session["started_at"]
        .as_f64()
        .filter(|seconds| *seconds > 0.0)
        .and_then(export_epoch_text)
    {
        lines.push(format!("- Started: {started}"));
    }
    if let Some(count) = session["message_count"].as_u64() {
        lines.push(format!("- Messages: {count}"));
    }
    lines.push(String::new());
    let visible: Vec<&Value> = session["messages"]
        .as_array()
        .map(|messages| {
            messages
                .iter()
                .filter(|message| message["role"].as_str() != Some("system"))
                .collect()
        })
        .unwrap_or_default();
    if visible.is_empty() {
        lines.push("_No messages found._".to_owned());
        lines.push(String::new());
    }
    for message in visible {
        let role = message["role"].as_str().unwrap_or("unknown");
        let suffix = export_value_timestamp(&message["timestamp"])
            .map(|timestamp| format!(" - {timestamp}"))
            .unwrap_or_default();
        let text = export_message_text(message);
        if role == "tool" {
            let tool_name = message["tool_name"]
                .as_str()
                .or_else(|| message["name"].as_str())
                .filter(|name| !name.is_empty())
                .unwrap_or("tool");
            lines.push(format!("## Tool: {}{suffix}", export_heading_text(tool_name)));
            lines.push(String::new());
            lines.push(format!("<details><summary>{}</summary>", export_html_escape(tool_name)));
            lines.push(String::new());
            lines.push(export_fenced_text(&text));
            lines.push(String::new());
            lines.push("</details>".to_owned());
            lines.push(String::new());
        } else {
            lines.push(format!("## {}{suffix}", export_role_label(role)));
            lines.push(String::new());
            lines.push(text);
            lines.push(String::new());
        }
    }
    while lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }
    lines.join("\n") + "\n"
}

#[test]
fn export_credential_spellings_are_consistent_across_formats() {
    for key in ["privateKey", "PRIVATE-KEY", "private_key", "accessKey", "Access-Key", "access_key"] {
        let message = json!({
            "role": "user",
            "content": format!(r#"{key}=exampleA and {{"{key}":"exampleB"}} keep-this"#),
            "metadata": [{(key): "exampleC", "publicKey": "visible"}]
        });
        let doc = document("sample", &json!({}), vec![message]);
        for format in [ExportFormat::Json, ExportFormat::Jsonl, ExportFormat::Markdown] {
            let output = render("sample", format, true, doc.clone());
            let text = output["content"].as_str().unwrap();
            assert!(!text.contains("example"), "{key} in {}", format.normalized());
            assert!(text.contains("keep-this"));
            if !matches!(format, ExportFormat::Markdown) {
                let parsed: Value = serde_json::from_str(text).unwrap();
                let fields = &parsed["messages"][0]["metadata"][0];
                assert_eq!(fields[key], "***");
                assert_eq!(fields["publicKey"], "visible");
            }
            let original = render("sample", format, false, doc.clone());
            assert!(original["content"].as_str().unwrap().contains("exampleA"));
        }
    }
}
