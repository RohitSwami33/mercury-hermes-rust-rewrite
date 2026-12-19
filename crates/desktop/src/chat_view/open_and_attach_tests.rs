use super::*;
use crate::interaction_tests::isolated_ui_test;

#[test]
fn only_an_upload_that_staged_something_is_attached_to_the_admission() {
    let mut params = json!({"text":"Summarize"});
    set_staged_attachments(&mut params, vec![]);
    assert!(params.get("attachments").is_none(), "a message with no staged image carries no key");

    set_staged_attachments(&mut params, vec![json!({"path":"/tmp/a.png","mime":"image/png"})]);
    assert_eq!(params["attachments"], json!([{"path":"/tmp/a.png","mime":"image/png"}]));
}

#[test]
fn a_staged_image_needs_a_path() {
    assert_eq!(staged_image_path(&json!({"path":"/tmp/a.png","mime":"image/png"})).unwrap(), "/tmp/a.png");
    assert!(staged_image_path(&json!({"path":""})).is_err(), "an empty path is no path");
    assert!(staged_image_path(&json!({"mime":"image/png"})).is_err(), "a missing path is no path");
}

#[test]
fn a_canonical_gateway_takes_images_and_clips_and_names_any_other_file() {
    for image in ["image/png", "image/jpeg", "image/gif", "image/webp"] {
        assert_eq!(canonical_upload(image), Some("image.attach_bytes"), "{image} is an image");
    }
    for clip in ["audio/wav", "audio/mpeg"] {
        assert_eq!(canonical_upload(clip), Some("media.attach_bytes"), "{clip} is a clip");
    }
    for other in ["text/plain", "application/pdf", "image", "audio", ""] {
        assert_eq!(canonical_upload(other), None, "{other} is not one this gateway stages");
    }
}

#[test]
fn a_polled_attachment_lands_in_the_prompt_text() {
    let mut params = json!({"text":"Summarize"});
    append_polled_attachment(&mut params, &json!({"ref_text":"@file:one.png"}), "one.png");
    assert_eq!(params["text"], "Summarize\n@file:one.png", "the gateway's own reference is used");

    let mut bare = json!({"text":"Summarize"});
    append_polled_attachment(&mut bare, &json!({"attached":true}), "two.png");
    assert_eq!(bare["text"], "Summarize\n@file:two.png",
        "an upload the gateway only acknowledges still names the file in the prompt");

    let mut empty = json!({"text":"Summarize"});
    append_polled_attachment(&mut empty, &json!({"ref_text":""}), "three.png");
    assert_eq!(empty["text"], "Summarize\n@file:three.png", "an empty reference falls back to the name");
}

fn reasoning_frame(text: &str) -> serde_json::Value {
    json!({"payload": {"text": text}})
}

#[test]
fn reasoning_lands_only_on_the_running_reply() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let turn = mercury_engine::Turn {
            attachments: vec![], message_times: vec![], prompt: "p".into(), context: String::new(),
            model: "m".into(), entries: vec![], status: mercury_engine::Status::Running,
        };
        app.history.turns.push(turn);
        app.rendered.push(vec![]);

        app.append_streamed_thinking(&reasoning_frame("planning the answer"));
        assert_eq!(app.chat.thinking.get(&(0, 0)).map(String::as_str), Some("planning the answer"),
            "a running reply keeps its reasoning");
        assert_eq!(app.rendered[0].len(), 1, "the reply gets a slot for the text that follows");

        app.history.turns[0].status = mercury_engine::Status::Complete;
        app.append_streamed_thinking(&reasoning_frame("too late"));
        assert_eq!(app.chat.thinking.get(&(0, 0)).map(String::as_str), Some("planning the answer"),
            "a finished turn takes no more reasoning");

        app.history.turns.clear();
        app.append_streamed_thinking(&reasoning_frame("nowhere to land"));
        assert!(app.chat.thinking.get(&(0, 0)).map(String::as_str) == Some("planning the answer"),
            "a frame with no turn changes nothing");
    });
}

#[test]
fn renaming_the_open_chat_keeps_its_thinking() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let chat = app.library.as_ref().unwrap().create_session(None, Some("First")).unwrap();
        app.open_gateway_chat(chat.clone());
        app.chat.ready = true;
        app.chat.thinking.insert((0, 0), "pondering the first turn".into());

        // A rename re-opens the chat already on screen: nothing about it changes.
        app.open_gateway_chat(chat.clone());
        assert_eq!(app.chat.thinking.get(&(0, 0)).map(String::as_str), Some("pondering the first turn"),
            "the open chat's thinking survives a rename");

        let other = app.library.as_ref().unwrap().create_session(None, Some("Second")).unwrap();
        app.open_gateway_chat(other);
        assert!(app.chat.thinking.is_empty(), "another chat starts without the last one's thinking");
    });
}
