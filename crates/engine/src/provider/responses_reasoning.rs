//! Responses replay state. Persist opaque reasoning and message phases, and
//! rebuild visible text and tool calls from the transcript.
use super::{MAX_REPLY_BYTES, response_text};
use crate::history::ProviderContinuation;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const REASONING_ORDER: &str = "_responses_reasoning_order";

/// A provider may wrap an incomplete response in response.done. Stop before
/// recording output or releasing calls. Retrying would start another budget.
pub(super) fn check_deadline(event: &Value) -> anyhow::Result<()> {
    const EXPIRED: &str = "reasoning_deadline_exceeded";
    let expired = [&event["response"], event].iter().any(|item| {
        item["incomplete_details"]["reason"] == EXPIRED
            || item["error"]["code"] == EXPIRED || item["code"] == EXPIRED
    });
    anyhow::ensure!(!expired, "The reasoning deadline expired. Start a new turn to continue ({EXPIRED}).");
    Ok(())
}

pub(crate) fn clear_replay(messages: &mut [Value]) {
    for message in messages {
        if let Some(fields) = message.as_object_mut() {
            fields.remove("reasoning_content");
            if let Some(order) = fields.get_mut(REASONING_ORDER).and_then(Value::as_array_mut) {
                order.retain(|part| part["kind"] != "reasoning" && part["kind"] != "checkpoint");
            }
        }
    }
}

pub(super) fn clear_for_other_protocols(messages: &mut [Value]) {
    for message in messages {
        if message.get(REASONING_ORDER).is_some()
            && let Some(parts) = message["content"].as_array()
        {
            let text: String = parts.iter().filter_map(|part| part["text"].as_str()).collect();
            message["content"] = json!(text);
        }
        if let Some(fields) = message.as_object_mut() {
            fields.remove(REASONING_ORDER);
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum Part {
    // Older saved continuations represented all visible text with one marker.
    Text,
    Message {
        bytes: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        phase: Option<String>,
    },
    Call { id: String },
    Reasoning { item: Value },
    Checkpoint { item: Value },
}

pub(super) fn capture(scope: &str, output: Vec<Value>) -> Option<ProviderContinuation> {
    let mut parts = Vec::new();
    let mut bytes = 0;
    let mut has_phase = false;
    let mut checkpoint = None;
    for item in output {
        match item["type"].as_str() {
            Some("compaction") => {
                if let Some(item) = super::checkpoints::validated(&item) {
                    if let Some(index) = checkpoint {
                        parts.remove(index);
                    }
                    checkpoint = Some(parts.len());
                    parts.push(Part::Checkpoint { item });
                }
            }
            Some("reasoning") => {
                if let Some(size) = reasoning_bytes(&item)
                    && size <= MAX_REPLY_BYTES - bytes
                {
                    bytes += size;
                    parts.push(Part::Reasoning { item });
                }
            }
            Some("message") => {
                let bytes = item["content"].as_array().into_iter().flatten()
                    .filter_map(response_text).map(str::len).sum();
                if bytes > 0 {
                    let phase = message_phase(&item).map(str::to_owned);
                    has_phase |= phase.is_some();
                    parts.push(Part::Message { bytes, phase });
                }
            }
            Some("function_call") => {
                if let Some(id) = item["call_id"].as_str() {
                    parts.push(Part::Call { id: id.to_owned() });
                }
            }
            _ => {}
        }
    }
    (bytes > 0 || has_phase || checkpoint.is_some()).then(|| ProviderContinuation {
        route: scope.to_owned(),
        reasoning_content: String::new(),
        parts,
    })
}

pub(super) fn attach(message: &mut Value, parts: &[Part], include_reasoning: bool) {
    let parts: Vec<_> = parts.iter().filter(|part| include_reasoning || !matches!(part, Part::Reasoning { .. } | Part::Checkpoint { .. })).collect();
    if !parts.is_empty() {
        // Split before request redaction so each message's text can change length
        // without invalidating the saved phase boundaries.
        if let Some(text) = message["content"].as_str() {
            let split = || -> Option<Vec<Value>> {
                let mut content = Vec::new();
                let mut start = 0usize;
                for part in &parts {
                    if let Part::Message { bytes, phase } = part {
                        let end = start.checked_add(*bytes)?;
                        let text = text.get(start..end)?;
                        let mut part = json!({"type":"text","text":text});
                        if let Some(phase) = phase { part["phase"] = json!(phase); }
                        content.push(part);
                        start = end;
                    }
                }
                if !content.is_empty() && start < text.len() {
                    content.push(json!({"type":"text","text":text.get(start..)?}));
                }
                (!content.is_empty()).then_some(content)
            };
            if let Some(content) = split() { message["content"] = json!(content); }
        }
        message[REASONING_ORDER] = json!(parts);
    }
}

/// A proxy can change the upstream account behind the same client key. Retry
/// only a pre-stream rejection of the opaque items, keeping every text and tool item.
pub(super) fn discard_rejected_items(error: &anyhow::Error, body: &mut Value) -> bool {
    let message = error.to_string().to_ascii_lowercase();
    if !message.starts_with("provider http 400")
        || !(message.contains("encrypted content") || message.contains("encrypted_content"))
        || ![
            "could not be verified",
            "could not decrypt",
            "did not match",
            "invalid encrypted",
        ]
        .iter()
        .any(|reason| message.contains(reason))
    {
        return false;
    }
    let Some(input) = body["input"].as_array_mut() else {
        return false;
    };
    let count = input.len();
    input.retain(|item| item["type"] != "reasoning");
    input.len() != count
}

fn reasoning_bytes(item: &Value) -> Option<usize> {
    let sealed = item["encrypted_content"].as_str()?;
    if item["type"] != "reasoning" || sealed.is_empty() || sealed.len() > MAX_REPLY_BYTES {
        return None;
    }
    Some(serde_json::to_vec(item).ok()?.len())
}

fn message_phase(item: &Value) -> Option<&str> {
    item["phase"].as_str().filter(|phase| matches!(*phase, "commentary" | "final_answer"))
}

pub(super) fn append_assistant(input: &mut Vec<Value>, message: &Value) {
    let texts: Vec<Value> = match &message["content"] {
        Value::String(text) => vec![json!({"text":text})],
        Value::Array(parts) => parts.clone(),
        _ => Vec::new(),
    };
    let mut text = texts.iter().filter_map(|part| {
        let text = part["text"].as_str().filter(|text| !text.is_empty())?;
        let mut item = json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":text}]});
        if let Some(phase) = message_phase(part) { item["phase"] = json!(phase); }
        Some(item)
    });
    let calls = message["tool_calls"].as_array().into_iter().flatten().map(|call| {
        json!({"type":"function_call","call_id":call["id"],"name":call["function"]["name"],"arguments":call["function"]["arguments"]})
    });
    let Some(order) = message[REASONING_ORDER].as_array() else {
        input.extend(text);
        input.extend(calls);
        return;
    };
    let mut calls = calls.collect::<Vec<_>>();
    let mut bytes = 0;
    for part in order {
        match part["kind"].as_str() {
            Some("text" | "message") => input.extend(text.next()),
            Some("checkpoint") => input.extend(super::checkpoints::validated(&part["item"])),
            Some("call") => {
                if let Some(index) = calls.iter().position(|call| call["call_id"] == part["id"]) {
                    input.push(calls.remove(index));
                }
            }
            Some("reasoning") => {
                let item = &part["item"];
                if let Some(size) = reasoning_bytes(item)
                    && size <= MAX_REPLY_BYTES - bytes
                {
                    bytes += size;
                    input.push(item.clone());
                }
            }
            _ => {}
        }
    }
    input.extend(text);
    input.extend(calls);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn output_message(phase: &str, text: &str) -> Value {
        json!({"type":"message","role":"assistant","phase":phase,
            "content":[{"type":"output_text","text":text}]})
    }

    #[test]
    fn capture_requires_sealed_reasoning_or_a_nonempty_phased_message() {
        let empty = output_message("commentary", "");
        let plain = output_message("unknown", "Answer");
        assert!(capture("route", vec![empty.clone(), plain.clone()]).is_none());
        let sealed = json!({"type":"reasoning","encrypted_content":"state"});
        let saved = capture("route", vec![empty, sealed.clone(), plain]).unwrap();
        assert_eq!(
            saved.parts,
            [
                Part::Reasoning { item: sealed },
                Part::Message {
                    bytes: 6,
                    phase: None
                },
            ]
        );
    }

    #[test]
    fn attach_keeps_the_unmarked_suffix_and_leaves_legacy_text_intact() {
        let marker = Part::Message {
            bytes: 2,
            phase: Some("commentary".into()),
        };
        for (text, parts, expected) in [
            (
                "é!",
                vec![marker.clone()],
                json!([
                    {"type":"text","text":"é","phase":"commentary"}, {"type":"text","text":"!"}
                ]),
            ),
            (
                "é",
                vec![marker.clone()],
                json!([{"type":"text","text":"é","phase":"commentary"}]),
            ),
            ("xé", vec![marker], json!("xé")),
            ("legacy", vec![Part::Text], json!("legacy")),
        ] {
            let mut message = json!({"content":text});
            attach(&mut message, &parts, true);
            assert_eq!(message["content"], expected);
        }
    }

    #[test]
    fn message_phases_survive_without_encrypted_reasoning() {
        for reasoning in [None, Some(json!({"type":"reasoning","summary":[]}))] {
            let mut output: Vec<Value> = reasoning.into_iter().collect();
            output.extend([
                output_message("commentary", "Checking. "),
                output_message("final_answer", "Done."),
            ]);
            let saved = capture("route", output).unwrap();
            let saved: ProviderContinuation = serde_json::from_value(json!(saved)).unwrap();
            let mut message = json!({"role":"assistant","content":"Checking. Done."});
            attach(&mut message, &saved.parts, true);
            let mut replay = Vec::new();
            append_assistant(&mut replay, &message);
            assert_eq!(replay, [
                output_message("commentary", "Checking. "),
                output_message("final_answer", "Done."),
            ]);
        }
    }

    #[test]
    fn message_phases_keep_reasoning_and_calls_in_their_original_order() {
        let reasoning = json!({"type":"reasoning","encrypted_content":"sealed-state"});
        let call = json!({"type":"function_call","call_id":"c1","name":"read_file","arguments":"{}"});
        let saved = capture("route", vec![
            reasoning.clone(), output_message("commentary", "Checking."), call.clone(),
        ]).unwrap();
        let mut message = json!({"role":"assistant","content":"Checking.","tool_calls":[{
            "id":"c1","function":{"name":"read_file","arguments":"{}"}
        }]});
        attach(&mut message, &saved.parts, true);
        let mut replay = Vec::new();
        append_assistant(&mut replay, &message);
        assert_eq!(replay, [reasoning, output_message("commentary", "Checking."), call.clone()]);
        clear_replay(std::slice::from_mut(&mut message));
        let mut public_replay = Vec::new();
        append_assistant(&mut public_replay, &message);
        assert_eq!(public_replay, [output_message("commentary", "Checking."), call]);
    }

    #[test]
    fn older_saved_text_markers_remain_readable() {
        let history: crate::History = serde_json::from_value(json!({
            "version":1,"turns":[{"prompt":"Question","model":"model","status":{"state":"complete"},
                "entries":[{"role":"assistant","text":"Earlier answer","calls":[],
                    "response_reasoning":{"scope":"route","parts":[
                        {"kind":"reasoning","item":{"type":"reasoning","encrypted_content":"older-state"}},
                        {"kind":"text"}
                    ]}}]}]
        })).unwrap();
        let messages = crate::provider::conversation_messages(&history, std::path::Path::new("."), Some("route")).unwrap();
        let body = crate::provider::responses_body_aliased("model", messages, &[], false);
        assert_eq!(body["input"][1], json!({"type":"reasoning","encrypted_content":"older-state"}));
        assert_eq!(body["input"][2]["content"][0]["text"], "Earlier answer");
        assert!(body["input"][2].get("phase").is_none());
    }

    #[test]
    fn public_message_phases_survive_route_changes_and_rewind() {
        let saved = capture("old-route", vec![
            json!({"type":"reasoning","encrypted_content":"private-state"}),
            output_message("final_answer", "Earlier answer"),
        ]).unwrap();
        let mut history: crate::History = serde_json::from_value(json!({
            "version":1,"turns":[
                {"prompt":"Question","model":"model","status":{"state":"complete"},
                    "entries":[{"role":"assistant","text":"Earlier answer","calls":[],"continuation":saved}]},
                {"prompt":"Later question","model":"model","status":{"state":"complete"},"entries":[]}
            ]
        })).unwrap();
        let replay = |history: &crate::History| {
            let messages = crate::provider::conversation_messages(history, std::path::Path::new("."), Some("new-route")).unwrap();
            crate::provider::responses_body_aliased("model", messages, &[], false)
        };
        assert_eq!(replay(&history)["input"][1], output_message("final_answer", "Earlier answer"));
        history.rewind(1);
        let body = replay(&history);
        assert_eq!(body["input"].as_array().unwrap().len(), 2);
        assert_eq!(body["input"][1], output_message("final_answer", "Earlier answer"));
        if let crate::Entry::Assistant { continuation: Some(saved), .. } = &history.turns[0].entries[0] {
            assert!(saved.parts.iter().all(|part| !matches!(part, Part::Reasoning { .. })));
        } else { panic!("message phase was cleared with private reasoning"); }
    }

    #[test]
    fn redaction_and_replay_removal_keep_all_message_text() {
        let saved = capture("route", vec![
            output_message("commentary", "private-value "),
            output_message("final_answer", "完成"),
        ]).unwrap();
        let mut messages = vec![json!({"role":"assistant","content":"private-value 完成"})];
        attach(&mut messages[0], &saved.parts, true);
        crate::privacy::redact_known_credentials(&mut messages, &["private-value"]);
        let mut replay = Vec::new();
        append_assistant(&mut replay, &messages[0]);
        assert_eq!(replay[0]["phase"], "commentary");
        assert!(!replay[0]["content"][0]["text"].as_str().unwrap().contains("private-value"));
        assert_eq!(replay[1], output_message("final_answer", "完成"));
        let visible: String = replay.iter().map(|item| item["content"][0]["text"].as_str().unwrap()).collect();
        clear_replay(&mut messages);
        let mut public_replay = Vec::new();
        append_assistant(&mut public_replay, &messages[0]);
        assert_eq!(public_replay, replay);
        clear_for_other_protocols(&mut messages);
        assert_eq!(messages[0]["content"], visible);
        assert!(messages[0].get(REASONING_ORDER).is_none());
    }
}
