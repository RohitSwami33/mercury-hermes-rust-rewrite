use super::*;

const CHAT: &str = "test-chat";

// Reproduce the old projection in tests so changes to any response field stand out.
fn projected(history: &History, authority: &Authority, info: &Value) -> Value {
    let messages = crate::transcript(CHAT, history, Some(authority));
    let mut counts_by_role: std::collections::BTreeMap<&str, usize> =
        std::collections::BTreeMap::new();
    let mut tool_call_count = 0usize;
    let mut first_timestamp: Option<f64> = None;
    let mut last_timestamp: Option<f64> = None;
    for message in &messages {
        if let Some(role) = message["role"].as_str() {
            *counts_by_role.entry(role).or_default() += 1;
        }
        if let Some(calls) = message["tool_calls"].as_array() {
            tool_call_count += calls.len();
        }
        if let Some(timestamp) = message["timestamp"]
            .as_f64()
            .filter(|value| value.is_finite())
        {
            first_timestamp = Some(first_timestamp.map_or(timestamp, |first| first.min(timestamp)));
            last_timestamp = Some(last_timestamp.map_or(timestamp, |last| last.max(timestamp)));
        }
    }
    json!({
        "session_id": CHAT,
        "message_count": messages.len(),
        "counts_by_role": counts_by_role,
        "turn_count": history.turns.len(),
        "tool_call_count": tool_call_count,
        "first_timestamp": first_timestamp,
        "last_timestamp": last_timestamp,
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
        "compression_count": history.active_summary().map_or(0, |s| s.compressions),
        "avg_latency_s": null,
        "tokens_per_s": null,
        "last_turn_tokens": 0,
        "rate_limit": null,
        "active_subagents": 0,
    })
}

fn compare(history: &History, authority: &Authority) -> Value {
    let info = json!({"model":"example-model","provider":"example-provider","started_at":17.5});
    let direct = Counts::read(history, authority).document(CHAT, &info);
    assert_eq!(direct, projected(history, authority, &info));
    direct
}

fn receipt(turn_index: usize, admitted_ns: i64) -> crate::Receipt {
    serde_json::from_value(json!({
        "id":format!("receipt-{turn_index}"), "text":"task", "attachments":[], "model":"m",
        "options":mercury_engine::models::GenerationOptions::default(),
        "sequence":1,"generation":1,"status":"complete","turn_index":turn_index,"admitted_ns":admitted_ns
    })).unwrap()
}

#[test]
fn empty_chats_and_untimed_prompts_omit_absent_roles() {
    let authority = Authority::default();
    let empty = compare(&History::default(), &authority);
    assert_eq!(empty["counts_by_role"], json!({}));
    assert_eq!(empty["message_count"], 0);
    assert!(empty["first_timestamp"].is_null() && empty["last_timestamp"].is_null());
    let history: History = serde_json::from_value(json!({"version":1,"turns":[
        {"prompt":"first","model":"m","entries":[],"status":{"state":"running"},
         "message_times":[-1,51000000000_i64]}
    ]}))
    .unwrap();
    let prompt = compare(&history, &authority);
    assert_eq!(prompt["counts_by_role"], json!({"user":1}));
    assert_eq!(prompt["turn_count"], 1);
    assert!(prompt["first_timestamp"].is_null() && prompt["last_timestamp"].is_null());
}

#[test]
fn compacted_chats_count_calls_followups_and_large_tool_results() {
    let mut history: History = serde_json::from_value(json!({
        "version":1, "summary":{"through":1,"text":"summary","compressions":4},
        "turns":[
            {"prompt":"first","model":"m","entries":[],"status":{"state":"complete"}},
            {"prompt":"second","model":"m","status":{"state":"complete"},
             "message_times":[null,6250000000_i64,null,0,999000000000_i64],
             "entries":[
                {"role":"assistant","text":"calling","calls":[
                    {"id":"x","name":"one","arguments":"{}"},
                    {"id":"y","name":"two","arguments":"{}"}
                ]},
                {"role":"tool","id":"x","name":"one","result":"large payload".repeat(100_000),"approved":true},
                {"role":"user","text":"follow-up"}
             ]},
            {"prompt":"third","model":"m","entries":[],"status":{"state":"running"}}
        ]
    })).unwrap();
    let mut authority = Authority::default();
    authority
        .restored_times
        .extend([(0, 4_000_000_000), (1, 500_000_000), (2, 3_000_000_000)]);
    authority.receipts.extend([
        receipt(0, 0),
        receipt(1, 1_000_000_000),
        receipt(1, 2_500_000_000),
    ]);
    let stats = compare(&history, &authority);
    assert_eq!(
        stats["counts_by_role"],
        json!({"user":4, "assistant":1, "tool":1})
    );
    assert_eq!(stats["message_count"], 6);
    assert_eq!(stats["tool_call_count"], 2);
    assert_eq!(stats["compression_count"], 4);
    assert_eq!(stats["first_timestamp"], 2.5);
    assert_eq!(stats["last_timestamp"], 6.25);
    history.rewind(0);
    assert_eq!(compare(&history, &authority)["compression_count"], 0);
}

#[test]
fn original_times_override_admission_then_restoration_even_when_out_of_order() {
    let mut history: History = serde_json::from_value(json!({"version":1,"turns":[
        {"prompt":"one","model":"m","entries":[{"role":"assistant","text":"reply","calls":[]}],
         "status":{"state":"complete"}}
    ]}))
    .unwrap();
    let mut authority = Authority::default();
    authority.restored_times.insert(0, 9_000_000_001);
    authority.receipts.push_back(receipt(0, -1));
    let restored = compare(&history, &authority);
    assert_eq!(restored["first_timestamp"], 9.000000001);
    assert_eq!(restored["first_timestamp"], restored["last_timestamp"]);
    authority.receipts.push_back(receipt(0, 8_000_000_000));
    history.turns[0].message_times = vec![None, Some(1_234_567_890)];
    let partial = compare(&history, &authority);
    let first_ns = (partial["first_timestamp"].as_f64().unwrap() * 1_000_000_000.0).round();
    assert_eq!(first_ns, 1_234_567_890.0);
    assert_eq!(partial["last_timestamp"], 8.0);
    history.turns[0].message_times[0] = Some(2_500_000_000);
    assert_eq!(compare(&history, &authority)["last_timestamp"], 2.5);
}

#[test]
#[ignore = "manual in-memory session statistics benchmark"]
fn compare_session_stats() {
    use std::hint::black_box;
    use std::time::Instant;
    let mut history = History::default();
    let turn = serde_json::from_value(json!({
        "prompt":"question","model":"fixture","status":{"state":"complete"},
        "message_times":[null,3250000000_i64,null],
        "entries":[
            {"role":"assistant","text":"checking","calls":[{"id":"x","name":"test","arguments":"{}"}]},
            {"role":"tool","id":"x","name":"test","result":"x".repeat(1024),"approved":true}
        ]
    })).unwrap();
    history.turns.resize(10_000, turn);
    let mut authority = Authority::default();
    authority
        .receipts
        .extend((0..history.turns.len()).map(|i| receipt(i, 1_000_000_000 + i as i64)));
    let info = json!({"model":"fixture","provider":"test","started_at":1.0});
    let full = || projected(&history, &authority, &info);
    let direct = || Counts::read(&history, &authority).document(CHAT, &info);
    assert_eq!(full(), direct());
    let measure = |run: &dyn Fn() -> Value| {
        let start = Instant::now();
        drop(black_box(run()));
        start.elapsed()
    };
    let mut timings = (Vec::new(), Vec::new());
    for sample in 0..9 {
        if sample % 2 == 0 {
            timings.0.push(measure(&full));
            timings.1.push(measure(&direct));
        } else {
            timings.1.push(measure(&direct));
            timings.0.push(measure(&full));
        }
    }
    timings.0.sort_unstable();
    timings.1.sort_unstable();
    eprintln!(
        "30,000 rows, 10,000 receipts, median of 9 runs. Projected {:?}, direct {:?}",
        timings.0[4], timings.1[4]
    );
}
