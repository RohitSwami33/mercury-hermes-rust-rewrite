//! The stock gateway saves a prompt and tool rounds before it saves the final reply.
use mercury_engine::{Entry, History, Status, Turn};
use serde_json::Value;

fn row_text(row: &Value) -> &str {
    row["text"]
        .as_str()
        .or_else(|| row["content"].as_str())
        .unwrap_or_default()
}

pub(super) fn submission(row: &Value) -> Option<String> {
    let metadata = &row["display_metadata"];
    let decoded = metadata
        .as_str()
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok());
    decoded.as_ref().unwrap_or(metadata)["submission_id"]
        .as_str()
        .map(str::to_owned)
}

/// Only the current, unfinished send can own this live tail. Two identical
/// prompts can be different sends; a correction is part of its original turn.
pub(super) fn saved_prompt(rows: &[Value], live: &Value) -> Option<usize> {
    let corrections = live["corrections"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let live_id = submission(live);
    let mut following = Vec::new();
    let mut final_reply = false;
    for (index, row) in rows.iter().enumerate().rev() {
        if row["display_kind"] == "hidden" {
            continue;
        }
        match row["role"].as_str() {
            Some("assistant")
                if !row_text(row).trim().is_empty()
                    && row["tool_calls"].as_array().is_none_or(Vec::is_empty) =>
            {
                final_reply = true
            }
            Some("user") => {
                let same = match (live_id.as_ref(), submission(row)) {
                    (Some(live), Some(stored)) => live == &stored,
                    _ => !final_reply && row_text(row).trim() == live["user"].as_str()?.trim(),
                };
                if same
                    && row["display_kind"] != "steer"
                    && following
                        .iter()
                        .rev()
                        .zip(corrections)
                        .all(|(saved, live)| Some(*saved) == live.as_str())
                {
                    return Some(index);
                }
                following.push(row_text(row));
                if following.len() > corrections.len() {
                    return None;
                }
            }
            _ => {}
        }
    }
    None
}

fn intervals<'a>(text: &'a str, offsets: &Value, count: usize) -> Vec<&'a str> {
    if count == 0 {
        return vec![text];
    }
    // Correction offsets count Unicode scalar values in the stock producer.
    let bounds: Vec<_> = text
        .char_indices()
        .map(|(i, _)| i)
        .chain([text.len()])
        .collect();
    let cuts: Option<Vec<_>> = offsets
        .as_array()
        .filter(|v| v.len() == count)
        .and_then(|v| {
            v.iter()
                .map(|p| bounds.get(usize::try_from(p.as_u64()?).ok()?).copied())
                .collect()
        });
    if let Some(cuts) = cuts.filter(|cuts| cuts.is_sorted()) {
        let mut start = 0;
        return cuts
            .into_iter()
            .chain([text.len()])
            .map(|end| {
                let segment = &text[start..end];
                start = end;
                segment
            })
            .collect();
    }
    std::iter::once(text)
        .chain(std::iter::repeat_n("", count))
        .collect()
}

pub(super) fn restore(
    history: &mut History,
    live: &Value,
    prompt: &str,
    matched: bool,
    model: &str,
) {
    if !matched {
        history.turns.push(Turn {
            prompt: prompt.into(),
            model: model.into(),
            context: String::new(),
            attachments: vec![],
            message_times: vec![],
            entries: vec![],
            status: Status::Running,
        });
    }
    let turn = history.turns.last_mut().expect("live prompt selected");
    let corrections = live["corrections"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let text = live["assistant"].as_str().unwrap_or_default();
    let mut saved = std::mem::take(&mut turn.entries).into_iter().peekable();
    for (segment, live_text) in intervals(text, &live["correction_offsets"], corrections.len())
        .into_iter()
        .enumerate()
    {
        // After a correction the producer opens the next round with a paragraph separator, which
        // the saved rounds do not have.
        let live_text = if segment > 0 { live_text.strip_prefix("\n\n").unwrap_or(live_text) } else { live_text };
        let start = turn.entries.len();
        while let Some(entry) = saved.next_if(|e| !matches!(e, Entry::User { .. })) {
            turn.entries.push(entry);
        }
        let stored = turn.entries[start..]
            .iter()
            .filter_map(|e| match e {
                Entry::Assistant { text, .. } if !text.trim().is_empty() => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n\n");
        let remainder = if stored.is_empty() {
            live_text
        } else if let Some(suffix) = live_text.strip_prefix(&stored) {
            // Between sealed tool rounds the producer inserts a paragraph separator.
            if matches!(turn.entries.last(), Some(Entry::Tool { .. })) {
                suffix.strip_prefix("\n\n").unwrap_or(suffix)
            } else {
                suffix
            }
        } else if stored.starts_with(live_text) {
            ""
        } else {
            live_text
        };
        if !remainder.is_empty() {
            if let Some(Entry::Assistant { text, calls, .. }) =
                turn.entries.last_mut().filter(|_| !stored.is_empty())
                && calls.is_empty()
                && live_text.starts_with(&stored)
            {
                text.push_str(remainder);
            } else {
                turn.entries.push(Entry::Assistant {
                    text: remainder.into(),
                    calls: vec![],
                    continuation: None,
                });
            }
        }
        if let Some(correction) = corrections.get(segment).and_then(Value::as_str) {
            let entry = saved
                .next_if(|e| matches!(e, Entry::User { .. }))
                .unwrap_or_else(|| Entry::User {
                    text: correction.into(),
                });
            turn.entries.push(entry);
        }
    }
    turn.entries.extend(saved);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn untagged_prompts_match_only_the_unfinished_submission() {
        let live = json!({"user":"  repeat "});
        let user = json!({"role":"user","text":"repeat"});
        let check = |reply: Value| saved_prompt(&[user.clone(), reply], &live);
        assert_eq!(
            check(json!({"role":"assistant","text":"finished","tool_calls":[]})),
            None
        );
        assert_eq!(check(json!({"role":"assistant","text":"  "})), Some(0));
        assert_eq!(
            check(json!({"role":"assistant","text":"working","tool_calls":[{"id":"t"}]})),
            Some(0)
        );
        assert_eq!(
            saved_prompt(&[json!({"role":"user","text":"different"})], &live),
            None
        );
        assert_eq!(
            saved_prompt(
                &[user.clone(), json!({"role":"user","text":"other"})],
                &live
            ),
            None
        );
        let corrected = json!({"user":"repeat","corrections":["first","pending"]});
        assert_eq!(
            saved_prompt(
                &[
                    user,
                    json!({"role":"user","text":"first","display_kind":"steer"})
                ],
                &corrected
            ),
            Some(0)
        );
    }

    #[test]
    fn invisible_or_empty_live_prompts_cannot_reassign_saved_corrections() {
        for (kind, prompt) in [("hidden", "first"), ("normal", "")] {
            let history = super::super::history(&json!({"running":true,
                "messages":[{"role":"user","text":prompt},{"role":"user","text":"second","display_kind":"steer"}],
                "inflight":{"user":prompt,"display_kind":kind,"assistant":"live only","corrections":["second"]}})).unwrap();
            assert_eq!(history.turns.len(), 2);
            assert!(history.turns.iter().all(|turn| turn.entries.is_empty()));
        }
    }

    #[test]
    fn a_saved_tool_round_after_a_correction_is_not_replayed() {
        let history = super::super::history(&json!({"running":true,
            "messages":[{"role":"user","text":"hello","display_metadata":{"submission_id":"id"}},
                {"role":"assistant","text":"First"},
                {"role":"user","text":"redirect","display_kind":"steer"},
                {"role":"assistant","text":"Checking","tool_calls":[{"id":"t","function":{"name":"time","arguments":"{}"}}]},
                {"role":"tool","tool_call_id":"t","content":"ok"}],
            "inflight":{"user":"hello","display_metadata":{"submission_id":"id"},
                "assistant":"First\n\nChecking\n\nResult","corrections":["redirect"],"correction_offsets":[5]}})).unwrap();
        assert_eq!(history.turns.len(), 1);
        let texts: Vec<&str> = history.turns[0].entries.iter().map(|entry| match entry {
            Entry::Assistant { text, .. } | Entry::User { text } => text.as_str(),
            Entry::Tool { .. } => "<tool>",
        }).collect();
        assert_eq!(texts, ["First", "redirect", "Checking", "<tool>", "Result"], "the saved round is not drawn again under itself");
    }

    #[test]
    fn the_first_live_round_keeps_its_leading_paragraph_break() {
        let history = super::super::history(&json!({"running":true, "messages":[],
            "inflight":{"user":"hello","assistant":"\n\nFirst"}})).unwrap();
        assert!(matches!(history.turns[0].entries.as_slice(),
            [Entry::Assistant { text, .. }] if text == "\n\nFirst"));
    }

    #[test]
    fn a_live_suffix_extends_the_last_saved_reply_past_blank_rounds() {
        let history = super::super::history(&json!({"running":true,
            "messages":[{"role":"user","text":"hello","display_metadata":{"submission_id":"id"}},
                {"role":"assistant","text":"   "},{"role":"assistant","text":"Hello"}],
            "inflight":{"user":"hello","display_metadata":{"submission_id":"id"},"assistant":"Hello again"}})).unwrap();
        assert_eq!(history.turns.len(), 1);
        assert!(matches!(&history.turns[0].entries[..], [
            Entry::Assistant {text: blank, ..}, Entry::Assistant {text: reply, ..}
        ] if blank == "   " && reply == "Hello again"));
    }
}
