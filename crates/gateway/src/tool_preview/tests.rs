use super::*;

fn bound_all(rows: &mut [Value], limit: usize) {
    let end = rows.len();
    bound(rows, 0..end, limit);
}

fn tool(name: &str, content: &str) -> Value {
    json!({"role":"tool","tool_name":name,"name":name,"content":content,"text":content})
}

fn assistant(text: &str) -> Value {
    json!({"role":"assistant","content":text,"text":text})
}

fn user(text: &str) -> Value {
    json!({"role":"user","content":text,"text":text})
}

#[test]
fn a_long_tool_result_is_cut_to_the_requested_characters() {
    let mut rows = vec![tool("terminal", &"é".repeat(10))];
    bound_all(&mut rows, 4);
    // Characters, not bytes: widening a cut through a two-byte character would produce invalid text.
    assert_eq!(rows[0]["content"], json!("éééé"));
    assert_eq!(rows[0]["text"], json!("éééé"));
    assert_eq!(rows[0]["content_truncated"], json!(true));
    assert_eq!(rows[0]["content_chars"], json!(10));
    assert_eq!(rows[0]["content_bytes"], json!(20));
}

#[test]
fn a_result_within_the_limit_is_served_whole() {
    let mut rows = vec![tool("terminal", "1234"), tool("read_file", "12")];
    bound_all(&mut rows, 4);
    assert_eq!(rows[0]["content"], json!("1234"));
    assert!(rows[0].get("content_truncated").is_none());
    assert!(rows[0].get("content_chars").is_none());
    assert!(rows[1].get("content_truncated").is_none());
}

#[test]
fn prompts_answers_and_structured_content_are_never_cut() {
    let mut rows = vec![
        user(&"u".repeat(20)),
        assistant(&"a".repeat(20)),
        json!({"role":"tool","tool_name":"terminal","content":{"stdout":"s".repeat(40)},"text":"x"}),
    ];
    bound_all(&mut rows, 4);
    assert_eq!(rows[0]["content"], json!("u".repeat(20)));
    assert_eq!(rows[1]["content"], json!("a".repeat(20)));
    assert_eq!(rows[2]["content"]["stdout"], json!("s".repeat(40)));
    assert!(rows[2].get("content_truncated").is_none());
}

#[test]
fn a_structured_card_an_unnamed_row_and_a_media_result_stay_whole() {
    let media = format!("{}MEDIA:/tmp/shot.png", "m".repeat(40));
    let mut rows = vec![
        tool("write_file", &"w".repeat(40)),
        json!({"role":"tool","content":"n".repeat(40),"text":"n"}),
        tool("image_generate", &media),
        tool("terminal", "\0json:structured"),
    ];
    bound_all(&mut rows, 4);
    assert_eq!(rows[0]["content"], json!("w".repeat(40)));
    assert_eq!(rows[1]["content"], json!("n".repeat(40)));
    assert_eq!(rows[2]["content"], json!(media));
    assert_eq!(rows[3]["content"], "\0json:structured");
    for row in &rows {
        assert!(row.get("content_truncated").is_none());
    }
}

#[test]
fn a_result_whose_turn_renders_an_attachment_stays_whole() {
    let mut rows = vec![
        tool("sample__draw", &"t".repeat(40)),
        assistant(&format!("{}MEDIA:/tmp/shot.png", "a".repeat(10))),
    ];
    bound_all(&mut rows, 4);
    assert_eq!(rows[0]["content"], json!("t".repeat(40)));
    assert!(rows[0].get("content_truncated").is_none());
}

#[test]
fn an_attachment_in_a_later_turn_does_not_keep_this_result_whole() {
    let mut rows = vec![
        tool("sample__draw", &"t".repeat(40)),
        user("next prompt"),
        assistant("MEDIA:/tmp/later.png"),
    ];
    bound_all(&mut rows, 4);
    assert_eq!(rows[0]["content"], json!("tttt"));
    assert_eq!(rows[0]["content_truncated"], json!(true));
}

#[test]
fn every_eligible_row_on_the_page_is_cut() {
    let mut rows = vec![
        tool("terminal", &"a".repeat(8)),
        tool("read_file", &"b".repeat(8)),
    ];
    bound_all(&mut rows, 2);
    assert_eq!(rows[0]["content"], json!("aa"));
    assert_eq!(rows[1]["content"], json!("bb"));
    assert_eq!(rows[1]["content_chars"], json!(8));
    assert_eq!(rows[1]["content_bytes"], json!(8));
}

#[test]
fn a_row_is_recognized_by_its_stored_name_too() {
    let mut rows = vec![json!({"role":"tool","name":"terminal","content":"x".repeat(9)})];
    bound_all(&mut rows, 3);
    assert_eq!(rows[0]["content"], json!("xxx"));
    assert_eq!(rows[0]["content_truncated"], json!(true));
}

#[test]
fn json_bodies_are_shortened_without_losing_status_or_paging_fields() {
    let terminal = json!({
        "stdout":"é".repeat(10), "stderr":"warning", "exit_code":7, "ok":false, "status":"exited",
        "error":"broken command", "session_id":"proc_42", "duration_s":1.5, "extra":["large"]
    });
    let mut rows = vec![
        tool("terminal", &terminal.to_string()),
        tool("read_file", &json!({"content":"abcdefgh", "next_offset":30, "truncated":true, "path":"p".repeat(300)}).to_string()),
        tool("search_files", &json!({"matches_text":"abcdefghi", "total_count":3}).to_string()),
        tool("browser_snapshot", &json!({"snapshot":"abcdefghi", "title":"Example"}).to_string()),
        tool("execute_code", &json!({"stdout":"abcdefgh", "success":true, "error":{"detail":"large"}}).to_string()),
        tool("terminal", "{bad json"),
    ];
    bound_all(&mut rows, 6);
    let parsed = |i: usize| serde_json::from_str::<Value>(rows[i]["content"].as_str().unwrap()).unwrap();
    assert_eq!(parsed(0), json!({
        "stdout":"ééé", "stderr":"war", "exit_code":7, "ok":false, "status":"exited",
        "error":"broken", "session_id":"proc_42", "duration_s":1.5
    }));
    assert_eq!(rows[0]["content_bytes"], terminal.to_string().len());
    assert_eq!(rows[0]["content_chars"], terminal.to_string().chars().count());
    assert_eq!(parsed(1), json!({"content":"abcdef", "next_offset":30, "truncated":true, "path":"p".repeat(256)}));
    assert_eq!(parsed(2), json!({"matches_text":"abcdef", "total_count":3}));
    assert_eq!(parsed(3), json!({"snapshot":"abcdef", "title":"Example"}));
    assert_eq!(parsed(4), json!({"stdout":"abcdef", "success":true}));
    assert_eq!(rows[5]["content"], "{bad j");
    let mut tiny = [tool("terminal", r#"{"stdout":"abc","stderr":"xyz"}"#)];
    bound_all(&mut tiny, 1);
    let parsed: Value = serde_json::from_str(tiny[0]["content"].as_str().unwrap()).unwrap();
    assert_eq!(parsed, json!({"stdout":"a","stderr":"x"}));
    for row in rows {
        assert_eq!(row["content_truncated"], true);
        assert_eq!(row["text"], row["content"]);
    }
}

#[test]
fn only_an_assistant_attachment_in_this_turn_protects_a_plugin_result() {
    let mut rows = vec![
        tool("plugin", "earlier"),
        tool("another", "MEDIA:other"),
        user("next"),
        tool("terminal", "generic"),
        tool("plugin", "producer"),
    ];
    rows.extend([assistant("reply"), assistant("MEDIA:chart")]);
    bound(&mut rows, 0..5, 3);
    assert_eq!(rows[0]["content"], "ear");
    assert_eq!(rows[1]["content"], "MEDIA:other");
    assert_eq!(rows[3]["content"], "gen");
    assert_eq!(rows[4]["content"], "producer");
    rows[5] = user("next");
    bound(&mut rows, 0..5, 3);
    assert_eq!(rows[4]["content"], "pro");
}

#[test]
fn only_the_matching_terminal_delivery_stays_whole_across_pages() {
    let mut rows = vec![
        json!({"role":"assistant", "tool_calls":[
            {"id":"call_10|response","function":{"name":"terminal","arguments":json!({
                "command":"mercury -p scribe chat -q \"Message from Robot: hello\""
            }).to_string()}},
            {"id":"call_1","function":{"name":"terminal","arguments":"{}"}}
        ]}),
        tool("terminal", "delivery"),
        tool("terminal", "listing"),
        tool("terminal", "another"),
        assistant("ordinary"),
        tool("terminal", "subsequent"),
    ];
    rows[1]["tool_call_id"] = json!("response");
    rows[2]["tool_call_id"] = json!("call_1");
    rows[3]["tool_call_id"] = json!("call_10|other");
    rows[5]["tool_call_id"] = json!("response");
    bound(&mut rows, 1..6, 3);
    assert_eq!(rows[1]["content"], "delivery");
    assert_eq!(rows[2]["content"], "lis");
    assert_eq!(rows[3]["content"], "another");
    assert_eq!(rows[5]["content"], "sub");
}

#[test]
fn unrecognized_bodies_keep_the_text_preview_instead_of_metadata_alone() {
    let matches = json!({"matches":[{"path":"a","line":1,"text":"x".repeat(200)}],"truncated":false}).to_string();
    let mut rows = vec![
        tool("search_files", &matches),
        tool("read_file", &json!({"content":[1,2], "total_lines":2}).to_string()),
        tool("terminal", "\n{\"output\":\"example\"}"),
        tool("plugin", "ordinary"),
        assistant("plain answer"),
        tool("plugin", "ordinary"),
        tool("other", "MEDIA:photo"),
    ];
    bound(&mut rows, 0..1, 80);
    assert_eq!(rows[0]["content"], matches.chars().take(80).collect::<String>());
    bound(&mut rows, 1..6, 3);
    assert_eq!(rows[1]["content"], "{\"c");
    assert_eq!(rows[2]["content"], "\n{\"");
    assert_eq!(rows[3]["content"], "ord");
    assert_eq!(rows[5]["content"], "ord");
}

#[test]
fn a_one_row_page_keeps_delivery_and_media_context_without_leaking_neighbor_rows() {
    let history: crate::History = serde_json::from_value(json!({
        "version":1,
        "turns":[
            {"prompt":"first","model":"m","status":{"state":"complete"},"entries":[
                {"role":"assistant","text":"","calls":[{"id":"send","name":"terminal",
                    "arguments":"mercury -p scribe chat -q Message from Robot"}]},
                {"role":"tool","id":"send","name":"terminal","result":"delivery","approved":true},
                {"role":"tool","id":"show","name":"plugin","result":"producer","approved":true},
                {"role":"assistant","text":"MEDIA:chart","calls":[]}
            ]},
            {"prompt":"second","model":"m","status":{"state":"complete"},"entries":[
                {"role":"tool","id":"send","name":"terminal","result":"listing","approved":true},
                {"role":"tool","id":"show","name":"plugin","result":"plain","approved":true}
            ]}
        ]
    })).unwrap();
    for (offset, expected) in [(2, "delivery"), (3, "producer"), (6, "lis"), (7, "pla")] {
        let mut page = crate::transcript_page::project("chat", &history, None, offset..offset + 1);
        bound_page(&history, offset, &mut page, 3);
        assert_eq!(page.len(), 1);
        assert_eq!(page[0]["content"], expected);
        assert_eq!(page[0]["row_id"], offset + 1);
    }
    let (left, right) = boundary(&history, 0);
    assert!(left.is_empty() && right.is_empty());
    let (left, right) = boundary(&history, 8);
    assert!(left.is_empty() && right.is_empty());
}
