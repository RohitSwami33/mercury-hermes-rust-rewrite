use super::*;
use base64::engine::general_purpose::STANDARD;

fn image(media: &str, bytes: &[u8]) -> Value {
    let url = format!("data:image/{media};base64,{}", STANDARD.encode(bytes));
    json!({"type": "image_url", "image_url": {"url": url}})
}

fn check_error(error: ApiError, status: StatusCode, code: Option<&str>, param: &str) {
    assert_eq!(error.status, status);
    assert_eq!(error.err_type, "invalid_request_error");
    assert_eq!(error.code.as_deref(), code);
    assert_eq!(error.param.as_deref(), Some(param));
}

#[test]
fn image_parts_preserve_format_and_bytes_and_validate_detail() {
    for (media, name, bytes, detail) in [
        ("jpeg", "image.jpg", &b"\xff\xd8\xff\xe0"[..], json!("high")),
        ("gif", "image.gif", b"GIF89a", json!("low")),
        ("webp", "image.webp", b"RIFF\0\0\0\0WEBP", json!("original")),
        ("png", "image.png", b"\x89PNG\r\n\x1a\n", Value::Null),
    ] {
        let mut part = image(media, bytes);
        part["image_url"]["detail"] = detail;
        let parsed = image_url_part(&part, 2, 1).unwrap();
        assert_eq!(parsed.name, name);
        assert_eq!(parsed.media_type, format!("image/{media}"));
        assert_eq!(parsed.data, bytes);
    }
    let mut part = image("gif", b"GIF87a");
    part["image_url"]["detail"] = json!("unknown");
    check_error(
        image_url_part(&part, 2, 1).unwrap_err(),
        StatusCode::BAD_REQUEST,
        None,
        "messages[2].content[1].image_url.detail",
    );
}

#[test]
fn empty_and_overpadded_image_payloads_report_the_url_field() {
    for payload in ["", "====", "R0lGODlh==="] {
        let url = format!("data:image/gif;base64,{payload}");
        let part = json!({"type":"image_url", "image_url":{"url":url}});
        let error = image_url_part(&part, 1, 0).unwrap_err();
        assert_eq!(error.message, "image_url must carry a base64 data URL");
        check_error(
            error,
            StatusCode::BAD_REQUEST,
            None,
            "messages[1].content[0].image_url.url",
        );
    }
}

#[test]
fn image_byte_limits_apply_before_and_after_merging_user_messages() {
    let gif = |size| {
        let mut bytes = b"GIF89a".to_vec();
        bytes.resize(size, 0);
        image("gif", &bytes)
    };
    // Exactly 4 MiB also fills the encoded limit with two padding characters.
    let cap = 4 * 1024 * 1024;
    let full = gif(cap);
    let nearly_full = gif(cap - 6);
    for split in [false, true] {
        let messages = |tail| {
            if split {
                json!([
                    {"role":"user", "content":[full]},
                    {"role":"user", "content":[nearly_full, gif(tail)]}
                ])
            } else {
                json!([{"role":"user", "content":[full, nearly_full, gif(tail)]}])
            }
        };
        let parsed = parse_messages(&messages(6)).unwrap();
        let sizes: Vec<_> = parsed
            .prompt_images
            .iter()
            .map(|image| image.data.len())
            .collect();
        assert_eq!(sizes, [cap, cap - 6, 6]);
        let error = parse_messages(&messages(7)).unwrap_err();
        assert_eq!(error.message, "Image parts exceed the 8 MiB combined limit");
        check_error(
            error,
            StatusCode::PAYLOAD_TOO_LARGE,
            Some("image_too_large"),
            if split {
                "messages[1].content"
            } else {
                "messages[0].content"
            },
        );
    }
}

#[test]
fn merged_image_count_refers_to_the_later_source_message() {
    let part = image("gif", b"GIF89a");
    let messages = |count| {
        json!([
            {"role":"user", "content":[part]},
            {"role":"developer", "content":"keep the order"},
            {"role":"user", "content":vec![part.clone(); count]},
            {"role":"assistant", "content":"done"},
            {"role":"user", "content":"next"}
        ])
    };
    let parsed = parse_messages(&messages(7)).unwrap();
    assert_eq!(parsed.pairs[0].1.len(), 8);
    assert!(parsed.prompt_images.is_empty());
    check_error(
        parse_messages(&messages(8)).unwrap_err(),
        StatusCode::BAD_REQUEST,
        Some("too_many_images"),
        "messages[2].content",
    );
}

#[test]
fn instructions_preserve_role_order_without_an_empty_prompt_prefix() {
    let mut parsed = parse_messages(&json!([
        {"role":"system", "content":"first"},
        {"role":"user", "content":"ask"},
        {"role":"assistant", "content":"part one"},
        {"role":"developer", "content":"second"},
        {"role":"assistant", "content":"part two"},
        {"role":"user", "content":"continue"}
    ]))
    .unwrap();
    assert_eq!(
        parsed.pairs,
        [("ask".into(), vec![], "part one\n\npart two".into())]
    );
    assert_eq!(parsed.prompt_text(), "first\n\nsecond\n\ncontinue");
    parsed.system = Some(String::new());
    assert_eq!(parsed.prompt_text(), "continue");

    let error = parse_messages(&json!([
        {"role":"developer", "content":"instructions"},
        {"role":"assistant", "content":"no question"},
        {"role":"user", "content":"hi"}
    ]))
    .unwrap_err();
    assert_eq!(
        error.message,
        "Conversation history must start with a user message"
    );
    check_error(error, StatusCode::BAD_REQUEST, None, "messages");
}

#[test]
fn completion_options_distinguish_disabled_unsupported_and_malformed_values() {
    let validate = |body: Value| validate_completion_options(body.as_object().unwrap());
    for stream in [json!(false), json!("FaLsE"), Value::Null] {
        validate(json!({"stream":stream, "tools":[], "tool_choice":null, "n":1})).unwrap();
    }
    validate(json!({"tools":null, "n":null})).unwrap();
    for (body, code, param) in [
        (
            json!({"stream":"TrUe"}),
            Some("streaming_unsupported"),
            "stream",
        ),
        (json!({"stream":"sometimes"}), None, "stream"),
        (json!({"tools":[{}]}), Some("tools_unsupported"), "tools"),
        (
            json!({"tool_choice":"auto"}),
            Some("tools_unsupported"),
            "tools",
        ),
        (json!({"n":2}), Some("unsupported_parameter"), "n"),
    ] {
        check_error(
            validate(body).unwrap_err(),
            StatusCode::BAD_REQUEST,
            code,
            param,
        );
    }
}
