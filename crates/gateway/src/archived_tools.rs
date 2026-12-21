//! References point into the durable transcript. A summary never owns a
//! second copy of the output, and replacing a turn invalidates stale references.
use super::*;
use ring::digest::{Context as Hasher, SHA256};

const CHUNK: usize = 64 * 1024;
const LIMIT: usize = 100;

fn reference(
    gaps: &std::collections::BTreeMap<usize, usize>,
    profile: &str,
    sid: &str,
    turn: usize,
    index: usize,
    id: &str,
    name: &str,
    result: &str,
) -> String {
    let mut digest = Hasher::new(&SHA256);
    // Only rewinds at or before this turn retire its row identity. Rewinding
    // a later turn leaves references into the surviving prefix usable.
    let retired: usize = gaps.range(..=turn).map(|(_, count)| count).sum();
    digest.update(&(retired as u64).to_be_bytes());
    for field in [profile, sid, id, name, result] {
        digest.update(&(field.len() as u64).to_be_bytes());
        digest.update(field.as_bytes());
    }
    let hash = digest
        .finish()
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    format!("tool-v1.{turn}.{index}.{hash}")
}

pub(super) fn unsigned(params: &Value, key: &str, default: usize) -> std::result::Result<usize, RpcError> {
    match params.get(key) {
        None => Ok(default),
        Some(value) => value
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(|| RpcError::invalid(format!("{key} must be a nonnegative integer"))),
    }
}

pub(super) fn page(
    profile: &str,
    sid: &str,
    history: &History,
    gaps: &std::collections::BTreeMap<usize, usize>,
    params: &Value,
) -> RpcResult {
    let through = history
        .active_summary()
        .map_or(0, |summary| summary.through);
    if let Some(value) = params.get("tool_result_ref") {
        let missing = || {
            RpcError::new(
                4404,
                "not_found",
                "Archived tool result not found in this conversation",
            )
        };
        let key = value
            .as_str()
            .filter(|key| key.len() <= 128)
            .ok_or_else(missing)?;
        let mut parts = key.split('.');
        if parts.next() != Some("tool-v1") {
            return Err(missing());
        }
        let turn = parts
            .next()
            .and_then(|s| s.parse::<usize>().ok())
            .filter(|t| *t < through)
            .ok_or_else(missing)?;
        let index = parts
            .next()
            .and_then(|s| s.parse::<usize>().ok())
            .ok_or_else(missing)?;
        let Some(Entry::Tool {
            id, name, result, ..
        }) = history.turns.get(turn).and_then(|t| t.entries.get(index))
        else {
            return Err(missing());
        };
        if reference(gaps, profile, sid, turn, index, id, name, result) != key {
            return Err(missing());
        }
        let start = unsigned(params, "byte_offset", 0)?;
        if !result.is_char_boundary(start) {
            return Err(RpcError::invalid("Use a returned byte offset"));
        }
        let end = result.floor_char_boundary(start.saturating_add(CHUNK).min(result.len()));
        return Ok(
            json!({"session_id":sid, "tool_result_ref":key, "name":name, "result":&result[start..end],
            "bytes":result.len(), "next_byte_offset":(end < result.len()).then_some(end)}),
        );
    }
    let offset = unsigned(params, "offset", 0)?;
    let limit = unsigned(params, "limit", 25)?;
    if !(1..=LIMIT).contains(&limit) {
        return Err(RpcError::invalid("limit must be between 1 and 100"));
    }
    let mut tools = history
        .turns
        .iter()
        .take(through)
        .enumerate()
        .flat_map(|(turn, t)| {
            t.entries
                .iter()
                .enumerate()
                .filter_map(move |(index, entry)| match entry {
                    Entry::Tool {
                        id, name, result, ..
                    } => Some((turn, index, id, name, result)),
                    _ => None,
                })
        })
        .skip(offset);
    let rows = tools
        .by_ref()
        .take(limit)
        .map(|(turn, index, id, name, result)| {
            json!({"turn":turn, "name":name, "bytes":result.len(),
            "tool_result_ref":reference(gaps, profile, sid, turn, index, id, name, result)})
        })
        .collect::<Vec<_>>();
    let next = tools
        .next()
        .is_some()
        .then(|| offset.saturating_add(rows.len()));
    Ok(
        json!({"session_id":sid,"archived_tools":rows,"next_offset":next,"summarized_turns":through}),
    )
}

pub(super) fn waiting_for_engine(view: &View, initial: u64, before: usize) -> bool {
    let mut pending = view
        .authority
        .receipts
        .iter()
        .filter(|r| r.status != "terminal");
    let Some(first) = pending.next() else {
        return false;
    };
    let waiting = if view.running {
        first.status == "started"
            && first.turn_index == Some(before)
            && view.current_admission.as_deref() == Some(first.id.as_str())
            && first.generation == view.generation
            && initial.checked_add(1) == Some(view.generation)
    } else {
        first.status == "queued" && view.generation == initial
    };
    waiting && pending.all(|receipt| receipt.status == "queued")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archived_pages_are_bounded_and_stale_references_cannot_read_replacements() {
        let result = format!("{}🧭tail", "a".repeat(CHUNK - 1));
        let tool = |text: &str| json!({"role":"tool","id":"call","name":"clock","approved":true,"result":text});
        let mut history:History=serde_json::from_value(json!({"version":1,
            "summary":{"through":1,"text":"prior steps","compressions":1},
            "turns":[
                {"prompt":"old","model":"m","entries":[tool(&result),tool("second")],"status":{"state":"complete"}},
                {"prompt":"live","model":"m","entries":[tool("private")],"status":{"state":"complete"}}
            ]})).unwrap();
        let page = |profile: &str, sid: &str, history: &History, params: &Value| {
            super::page(profile, sid, history, &Default::default(), params)
        };
        let first = page("home", "sid", &history, &json!({"limit":1})).unwrap();
        assert_eq!(first["next_offset"], 1);
        let second = page("home", "sid", &history, &json!({"offset":1})).unwrap();
        assert_eq!(second["archived_tools"].as_array().unwrap().len(), 1);
        assert!(second["next_offset"].is_null());
        let mut read = json!({"tool_result_ref":first["archived_tools"][0]["tool_result_ref"]});
        let start = page("home", "sid", &history, &read).unwrap();
        assert_eq!(start["next_byte_offset"], CHUNK - 1);
        read["byte_offset"] = json!(CHUNK);
        assert!(page("home", "sid", &history, &read).is_err());
        read["byte_offset"] = start["next_byte_offset"].clone();
        let last = page("home", "sid", &history, &read).unwrap();
        assert_eq!(last["result"], "🧭tail");
        assert!(last["next_byte_offset"].is_null());
        read["byte_offset"] = json!(0);
        for (profile, sid) in [("work", "sid"), ("home", "elsewhere")] {
            assert!(page(profile, sid, &history, &read).is_err());
        }
        let later = std::collections::BTreeMap::from([(1, 3)]);
        assert!(super::page("home", "sid", &history, &later, &read).is_ok());
        let mut replayed = history.clone();
        replayed.rewind(0);
        replayed.turns = history.turns.clone();
        let mut saved = serde_json::to_value(&replayed).unwrap();
        saved["summary"] = serde_json::to_value(history.active_summary().unwrap()).unwrap();
        let replayed: History = serde_json::from_value(saved).unwrap();
        let gaps = std::collections::BTreeMap::from([(0, 6)]);
        assert!(super::page("home", "sid", &replayed, &gaps, &read).is_err());
        let fresh = super::page("home", "sid", &replayed, &gaps, &json!({})).unwrap();
        let new_key = &fresh["archived_tools"][0]["tool_result_ref"];
        assert_ne!(new_key, &read["tool_result_ref"]);
        let lookup = json!({"tool_result_ref":new_key});
        let new_page = super::page("home", "sid", &replayed, &gaps, &lookup).unwrap();
        assert_eq!(new_page, {
            let mut expected = start.clone();
            expected["tool_result_ref"] = new_key.clone();
            expected
        });
        if let Entry::Tool { result, .. } = &mut history.turns[0].entries[0] {
            *result = "replacement".into();
        }
        assert!(page("home", "sid", &history, &read).is_err());
        history.rewind(0);
        assert!(page("home", "sid", &history, &read).is_err());
    }
}
