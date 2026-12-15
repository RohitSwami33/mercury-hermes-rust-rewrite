//! Session statistics use the same rows and timestamps as the transcript.
//! The counter only borrows entries, even for large tool results.
use super::{Authority, Entry, History, transcript_page};
use serde_json::{Value, json};
use std::collections::BTreeMap;

#[derive(Default)]
pub(super) struct Counts {
    counts_by_role: BTreeMap<&'static str, usize>,
    turn_count: usize,
    tool_call_count: usize,
    first_timestamp: Option<f64>,
    last_timestamp: Option<f64>,
    compression_count: u32,
}

impl Counts {
    pub(super) fn read(history: &History, authority: &Authority) -> Self {
        let mut counts = Self {
            turn_count: history.turns.len(),
            compression_count: history.active_summary().map_or(0, |s| s.compressions),
            ..Default::default()
        };
        let receipts = transcript_page::receipts_for(Some(authority), 0..counts.turn_count);
        for (index, turn) in history.turns.iter().enumerate() {
            let receipt = receipts.get(&index).copied();
            let restored = authority.restored_times.get(&index).copied();
            let all = 0..1 + turn.entries.len();
            for (_, entry, timestamp) in transcript_page::entries(turn, receipt, restored, all) {
                let role = match entry {
                    None | Some(Entry::User { .. }) => "user",
                    Some(Entry::Assistant { calls, .. }) => {
                        counts.tool_call_count += calls.len();
                        "assistant"
                    }
                    Some(Entry::Tool { .. }) => "tool",
                };
                *counts.counts_by_role.entry(role).or_default() += 1;
                if let Some(time) = timestamp {
                    counts.first_timestamp =
                        Some(counts.first_timestamp.map_or(time, |t| t.min(time)));
                    counts.last_timestamp =
                        Some(counts.last_timestamp.map_or(time, |t| t.max(time)));
                }
            }
        }
        counts
    }

    /// The gateway does not record per-session provider usage. Preserve the
    /// existing zero counters and null fields until those data are available.
    pub(super) fn document(self, session_id: &str, info: &Value) -> Value {
        json!({
            "session_id": session_id,
            "message_count": self.counts_by_role.values().sum::<usize>(),
            "counts_by_role": self.counts_by_role,
            "turn_count": self.turn_count,
            "tool_call_count": self.tool_call_count,
            "first_timestamp": self.first_timestamp,
            "last_timestamp": self.last_timestamp,
            "started_at": info["started_at"],
            "model": info["model"],
            "provider": info["provider"],
            "input_tokens": 0,
            "output_tokens": 0,
            "cache_read_tokens": 0,
            "cache_write_tokens": 0,
            "prompt_tokens": 0,
            "completion_tokens": 0,
            "total_tokens": 0,
            "reasoning_tokens": 0,
            "api_calls": 0,
            "last_prompt_tokens": 0,
            "context_tokens": 0,
            "context_length": null,
            "config_context_length": null,
            "context_source": null,
            "compression_count": self.compression_count,
            "avg_latency_s": null,
            "tokens_per_s": null,
            "last_turn_tokens": 0,
            "rate_limit": null,
            "active_subagents": 0,
        })
    }
}

#[cfg(test)]
mod tests;
