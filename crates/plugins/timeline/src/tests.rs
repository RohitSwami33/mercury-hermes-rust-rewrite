use super::*;
use serde_json::from_value;

#[test]
fn mixed_sources_are_ordered_without_guessing_creation_times_or_repeating_private_fields() {
    let graph = from_value(json!({"skills":[
        {"source":"managed","id":"guide","name":"Guide","revision":"4","protected":true,"archived":false,
         "revisions":[{"revision":"3","origin":"refined","action":"update","changed_ms":120,
            "reason":"private reason","session_id":"private chat"}],
         "usage":[{"revision":"4","read_count":2,"first_used_ms":135,"last_used_ms":160}],
         "next_history_offset":1},
        {"source":"installed","id":"installed","name":"Starter","revision":"2","revisions":[],"usage":[]},
        {"source":"external","id":"recipe","name":"Recipe","revision":"5","revisions":[],
         "usage":[{"revision":"5","read_count":1,"first_used_ms":100,"last_used_ms":140}]}
    ],"next_offset":3})).unwrap();
    let user = from_value(json!({"active":true,"target":"user","modified_ms":140,
    "revision":"notes-v2","next_offset":2,"entries":[
        {"id":"u1","text":"First","editable":true},{"id":"u2","text":"Second","editable":false}
    ]}))
    .unwrap();
    let off = from_value(json!({"active":false,"target":"memory","modified_ms":199,
        "entries":[{"id":"private","text":"private memory","editable":true}]}))
    .unwrap();
    let result = timeline(graph, [user, off]);
    assert!(!result.to_string().contains("private"));
    assert_eq!(result["next_skill_offset"], 3);
    assert_eq!(
        result["history"],
        json!([{"source":"managed","id":"guide","name":"Guide","next_history_offset":1}])
    );
    assert_eq!(
        result["note_stores"],
        json!([{"target":"user","active":true,"next_offset":2},{"target":"memory","active":false}])
    );
    let frames = result["frames"].as_array().unwrap();
    assert_eq!(frames.len(), 6);
    assert_eq!(
        frames
            .iter()
            .map(|item| item["id"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["guide", "u1", "u2", "recipe", "guide", "installed"]
    );
    assert_eq!(frames[0]["kind"], "skill_usage");
    assert_eq!(frames[0]["read_count"], 2);
    assert_eq!(frames[0]["first_used_ms"], 135);
    assert_eq!(frames[0]["at_ms"], 160);
    assert_eq!(frames[0]["protected"], true);
    assert_eq!(
        frames[1],
        json!({"kind":"note_snapshot","source":"user","id":"u1","text":"First","editable":true,"revision":"notes-v2","at_ms":140})
    );
    assert_eq!(frames[2]["editable"], false);
    assert_eq!(frames[3]["source"], "external");
    assert_eq!(frames[4]["kind"], "skill_revision");
    assert_eq!(frames[4]["origin"], "refined");
    assert_eq!(frames[4]["action"], "update");
    assert_eq!(frames[4]["revision"], "3");
    assert_eq!(frames[4]["current_revision"], "4");
    assert_eq!(frames[4]["archived"], false);
    assert_eq!(frames[5]["kind"], "skill_snapshot");
    assert!(frames[5]["at_ms"].is_null());
}

#[test]
fn empty_pages_and_disabled_stores_have_no_frames() {
    let graph = from_value(json!({"skills":[]})).unwrap();
    let pages = ["user", "memory"]
        .map(|target| from_value(json!({"target":target,"active":false,"entries":[]})).unwrap());
    let view = timeline(graph, pages);
    assert_eq!(view["frames"], json!([]));
    assert_eq!(view["history"], json!([]));
    assert!(view["next_skill_offset"].is_null());
    assert_eq!(view["note_stores"][0]["target"], "user");
}
