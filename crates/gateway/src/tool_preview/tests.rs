use super::*;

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
    bound(&mut rows, 4);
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
    bound(&mut rows, 4);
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
    bound(&mut rows, 4);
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
    ];
    bound(&mut rows, 4);
    assert_eq!(rows[0]["content"], json!("w".repeat(40)));
    assert_eq!(rows[1]["content"], json!("n".repeat(40)));
    assert_eq!(rows[2]["content"], json!(media));
    for row in &rows {
        assert!(row.get("content_truncated").is_none());
    }
}

#[test]
fn a_result_whose_turn_renders_an_attachment_stays_whole() {
    let mut rows = vec![
        tool("terminal", &"t".repeat(40)),
        assistant(&format!("{}MEDIA:/tmp/shot.png", "a".repeat(10))),
    ];
    bound(&mut rows, 4);
    assert_eq!(rows[0]["content"], json!("t".repeat(40)));
    assert!(rows[0].get("content_truncated").is_none());
}

#[test]
fn an_attachment_in_a_later_turn_does_not_keep_this_result_whole() {
    let mut rows = vec![
        tool("terminal", &"t".repeat(40)),
        user("next prompt"),
        assistant("MEDIA:/tmp/later.png"),
    ];
    bound(&mut rows, 4);
    assert_eq!(rows[0]["content"], json!("tttt"));
    assert_eq!(rows[0]["content_truncated"], json!(true));
}

#[test]
fn every_eligible_row_on_the_page_is_cut() {
    let mut rows = vec![
        tool("terminal", &"a".repeat(8)),
        tool("read_file", &"b".repeat(8)),
    ];
    bound(&mut rows, 2);
    assert_eq!(rows[0]["content"], json!("aa"));
    assert_eq!(rows[1]["content"], json!("bb"));
    assert_eq!(rows[1]["content_chars"], json!(8));
    assert_eq!(rows[1]["content_bytes"], json!(8));
}

#[test]
fn a_row_is_recognized_by_its_stored_name_too() {
    let mut rows = vec![json!({"role":"tool","name":"terminal","content":"x".repeat(9)})];
    bound(&mut rows, 3);
    assert_eq!(rows[0]["content"], json!("xxx"));
    assert_eq!(rows[0]["content_truncated"], json!(true));
}
