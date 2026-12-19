//! Replay a stopped tool batch in request order without inventing stored receipts.
use super::{ToolCall, Value, json};

pub(super) fn complete_message(text: &str, calls: &[ToolCall]) -> bool {
    (!text.trim().is_empty() || !calls.is_empty())
        && calls.iter().all(|call| {
            serde_json::from_str::<serde_json::Map<String, Value>>(&call.arguments).is_ok()
        })
}

#[derive(Default)]
pub(super) struct Batch<'a> {
    calls: Vec<(&'a str, Option<Value>)>,
}

impl<'a> Batch<'a> {
    pub(super) fn begin(&mut self, calls: &'a [ToolCall]) {
        self.calls
            .extend(calls.iter().map(|call| (call.id.as_str(), None)));
    }

    // Ignore duplicate or orphan results before trying to load their media.
    pub(super) fn slot(&mut self, id: &str) -> Option<&mut Option<Value>> {
        self.calls
            .iter_mut()
            .find(|(call, saved)| *call == id && saved.is_none())
            .map(|(_, slot)| slot)
    }

    pub(super) fn finish(&mut self, messages: &mut Vec<Value>) {
        for (id, result) in self.calls.drain(..) {
            messages.push(result.unwrap_or_else(|| {
                let warning = json!({"error":"The tool outcome is unconfirmed. It may have run. Verify its effects before retrying."});
                json!({"role":"tool","tool_call_id":id,"content":warning.to_string()})
            }));
        }
    }
}
