use super::*;

fn messages(value: Value) -> Result<Parsed, ApiError> {
    parse_messages(&value)
}

#[test]
fn parses_system_history_and_final_user() {
    let parsed = messages(json!([
        {"role": "system", "content": "Be terse."},
        {"role": "user", "content": "first"},
        {"role": "assistant", "content": "answer one"},
        {"role": "user", "content": "second"},
    ]))
    .unwrap();
    assert_eq!(parsed.system.as_deref(), Some("Be terse."));
    assert_eq!(
        parsed.pairs,
        vec![("first".to_owned(), Vec::new(), "answer one".to_owned())]
    );
    assert_eq!(parsed.prompt_text(), "Be terse.\n\nsecond");
}

#[test]
fn joins_text_parts_and_merges_consecutive_roles() {
    let parsed = messages(json!([
        {"role": "user", "content": [{"type": "text", "text": "a"}, {"type": "text", "text": "b"}]},
        {"role": "user", "content": "c"},
        {"role": "assistant", "content": "reply"},
        {"role": "user", "content": "next"},
    ]))
    .unwrap();
    assert_eq!(
        parsed.pairs,
        vec![("ab\n\nc".to_owned(), Vec::new(), "reply".to_owned())]
    );
    assert_eq!(parsed.prompt, "next");
}

#[test]
fn rejects_missing_or_non_user_tail() {
    for value in [
        json!([]),
        json!([{"role": "system", "content": "only system"}]),
        json!([{"role": "user", "content": "hi"}, {"role": "assistant", "content": "tail"}]),
        json!([{"role": "user", "content": "  "}]),
    ] {
        let error = messages(value).unwrap_err();
        assert_eq!(error.status, StatusCode::BAD_REQUEST);
    }
}

#[test]
fn rejects_unsupported_roles_content_and_tool_history() {
    let tool_role = messages(json!([
        {"role": "tool", "content": "result"},
        {"role": "user", "content": "hi"},
    ]))
    .unwrap_err();
    assert_eq!(tool_role.param.as_deref(), Some("messages[0].role"));

    // A malformed data URL refuses as invalid (never echoed); a
    // remote URL refuses as unsupported instead of being fetched.
    let image = messages(json!([
        {"role": "user", "content": [{"type": "image_url", "image_url": {"url": "data:x"}}]},
    ]))
    .unwrap_err();
    assert_eq!(
        image.param.as_deref(),
        Some("messages[0].content[0].image_url.url")
    );
    assert!(!image.message.contains("data:x"));
    let remote = messages(json!([
        {"role": "user", "content": [{"type": "image_url", "image_url": {"url": "https://example.com/a.png"}}]},
    ]))
    .unwrap_err();
    assert_eq!(remote.code.as_deref(), Some("unsupported_content"));
    assert!(remote.message.contains("data URL"), "{}", remote.message);

    let tool_calls = messages(json!([
        {"role": "assistant", "content": "", "tool_calls": [{"id": "c1"}]},
        {"role": "user", "content": "hi"},
    ]))
    .unwrap_err();
    assert_eq!(tool_calls.code.as_deref(), Some("tool_history_unsupported"));
}

#[test]
fn rejects_unpaired_history() {
    let leading_assistant = messages(json!([
        {"role": "assistant", "content": "opening"},
        {"role": "user", "content": "hi"},
        {"role": "assistant", "content": "answer"},
        {"role": "user", "content": "next"},
    ]))
    .unwrap_err();
    assert_eq!(leading_assistant.status, StatusCode::BAD_REQUEST);
}

#[test]
fn accepts_valid_image_parts_on_user_messages_only() {
    use base64::Engine as _;
    let png = |width: u32, height: u32| {
        let mut data = b"\x89PNG\r\n\x1a\n".to_vec();
        data.extend_from_slice(&13u32.to_be_bytes());
        data.extend_from_slice(b"IHDR");
        data.extend_from_slice(&width.to_be_bytes());
        data.extend_from_slice(&height.to_be_bytes());
        data
    };
    let url = format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(png(2, 3))
    );
    // Text + image on the final user turn stages one honest part.
    let parsed = messages(json!([
        {"role": "user", "content": [
            {"type": "text", "text": "look"},
            {"type": "image_url", "image_url": {"url": url, "detail": "auto"}},
        ]},
    ]))
    .unwrap();
    assert_eq!(parsed.prompt, "look");
    assert_eq!(parsed.prompt_images.len(), 1);
    assert_eq!(parsed.prompt_images[0].name, "image.png");
    assert_eq!(parsed.prompt_images[0].media_type, "image/png");
    assert_eq!(parsed.prompt_images[0].data, png(2, 3));
    // An image-only final message is a message.
    let parsed = messages(json!([
        {"role": "user", "content": [{"type": "image_url", "image_url": {"url": url}}]},
    ]))
    .unwrap();
    assert!(parsed.prompt.is_empty());
    assert_eq!(parsed.prompt_images.len(), 1);
    // History images seed with their user turn.
    let parsed = messages(json!([
        {"role": "user", "content": [
            {"type": "text", "text": "first"},
            {"type": "image_url", "image_url": {"url": url}},
        ]},
        {"role": "assistant", "content": "answer one"},
        {"role": "user", "content": "next"},
    ]))
    .unwrap();
    assert_eq!(parsed.pairs.len(), 1);
    assert_eq!(parsed.pairs[0].0, "first");
    assert_eq!(parsed.pairs[0].1.len(), 1);
    assert_eq!(parsed.pairs[0].1[0].data, png(2, 3));
    assert!(parsed.prompt_images.is_empty());
    // Images on system/assistant messages refuse, never drop.
    for role in ["system", "assistant"] {
        let error = messages(json!([
            {"role": role, "content": [{"type": "image_url", "image_url": {"url": url}}]},
            {"role": "user", "content": "hi"},
        ]))
        .unwrap_err();
        assert_eq!(error.code.as_deref(), Some("unsupported_content"), "{role}");
    }
}

#[test]
fn accepts_double_padding_and_enforces_the_image_count_per_message() {
    // One-pixel GIF, small enough that only the image count can reach its limit.
    let url = "data:image/gif;base64,R0lGODlhAQABAIAAAAAAAP///ywAAAAAAQABAAACAUwAOw==";
    let image = json!({"type": "image_url", "image_url": {"url": url}});
    let submit = |count| messages(json!([{"role": "user", "content": vec![image.clone(); count]}]));
    let accepted = submit(MAX_ATTACHMENTS).unwrap();
    assert_eq!(accepted.prompt_images.len(), MAX_ATTACHMENTS);
    assert_eq!(accepted.prompt_images[0].media_type, "image/gif");
    let refused = submit(MAX_ATTACHMENTS + 1).unwrap_err();
    assert_eq!(refused.code.as_deref(), Some("too_many_images"));
}

#[test]
fn refuses_oversize_unsupported_and_mismatched_image_parts() {
    use base64::Engine as _;
    let encode = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);
    let mut oversize = b"\x89PNG\r\n\x1a\n".to_vec();
    oversize.resize(MAX_ATTACHMENT_BYTES as usize + 1, 0);
    let oversize_url = format!("data:image/png;base64,{}", encode(&oversize));
    let error = messages(json!([
        {"role": "user", "content": [{"type": "image_url", "image_url": {"url": oversize_url}}]},
    ]))
    .unwrap_err();
    assert_eq!(error.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(error.code.as_deref(), Some("image_too_large"));
    assert!(
        !error
            .message
            .contains(&oversize_url[..64.min(oversize_url.len())])
    );

    let error = messages(json!([
        {"role": "user", "content": [{"type": "image_url", "image_url": {"url": "data:text/plain;base64,aGVsbG8="}}]},
    ]))
    .unwrap_err();
    assert_eq!(error.code.as_deref(), Some("unsupported_content"));

    // JPEG bytes declared as PNG refuse on the mismatch.
    let jpeg = [0xff, 0xd8, 0xff, 0xe0, 0, 16, 74, 70, 73, 70, 0];
    let url = format!("data:image/png;base64,{}", encode(&jpeg));
    let error = messages(json!([
        {"role": "user", "content": [{"type": "image_url", "image_url": {"url": url}}]},
    ]))
    .unwrap_err();
    assert_eq!(error.code.as_deref(), Some("unsupported_content"));
    assert!(
        error.message.contains("does not match"),
        "{}",
        error.message
    );

    // More than MAX_ATTACHMENTS parts in one message refuse.
    let tiny = {
        let mut data = b"\x89PNG\r\n\x1a\n".to_vec();
        data.extend_from_slice(&13u32.to_be_bytes());
        data.extend_from_slice(b"IHDR");
        data.extend_from_slice(&1u32.to_be_bytes());
        data.extend_from_slice(&1u32.to_be_bytes());
        format!("data:image/png;base64,{}", encode(&data))
    };
    let part = json!({"type": "image_url", "image_url": {"url": tiny}});
    let parts: Vec<Value> = (0..MAX_ATTACHMENTS + 1).map(|_| part.clone()).collect();
    let error = messages(json!([
        {"role": "user", "content": parts},
    ]))
    .unwrap_err();
    assert_eq!(error.code.as_deref(), Some("too_many_images"));
}

#[test]
fn validates_continuation_header() {
    let headers = |value: &str| {
        let mut headers = HeaderMap::new();
        headers.insert(SESSION_HEADER, value.parse().unwrap());
        headers
    };
    assert_eq!(
        continuation_session(&headers("abc123")).unwrap().as_deref(),
        Some("abc123")
    );
    assert_eq!(continuation_session(&HeaderMap::new()).unwrap(), None);
    let limit = "s".repeat(256);
    assert!(
        continuation_session(&headers(&limit))
            .unwrap()
            .is_some_and(|id| id == limit)
    );
    for bad in ["../escape", "a/b", "a\\b", ".", "..", &"s".repeat(257)] {
        let error = continuation_session(&headers(bad))
            .err()
            .expect("invalid session");
        assert_eq!(error.status, StatusCode::BAD_REQUEST);
    }
}

#[test]
fn idempotency_keys_are_trimmed_and_bounded_graphic_ascii() {
    let parse = |value: &str| {
        let mut headers = HeaderMap::new();
        headers.insert("idempotency-key", value.parse().unwrap());
        completion_request_key(&headers)
    };
    let limit = "k".repeat(128);
    assert!(
        parse(&format!(" {limit} "))
            .unwrap()
            .is_some_and(|key| key == limit)
    );
    for invalid in ["", "   ", "a b", "a\tb", &"k".repeat(129)] {
        let error = parse(invalid).err().expect("invalid key");
        assert_eq!(error.status, StatusCode::BAD_REQUEST);
        assert_eq!(error.param.as_deref(), Some("Idempotency-Key"));
    }
}

#[test]
fn model_creation_time_uses_unix_seconds() {
    use std::time::{SystemTime, UNIX_EPOCH};
    let seconds = || {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
    };
    let before = seconds();
    let created = model_object("local")["created"].as_u64().unwrap();
    assert!((before..=seconds()).contains(&created));
}

#[tokio::test]
async fn json_extraction_preserves_size_media_type_and_syntax_errors() {
    use axum::{body::Body, extract::FromRequest, http::Request};
    let json = "application/json";
    // A valid object with trailing whitespace just beyond Axum's default 2 MiB limit.
    let large = format!("{{}}{}", " ".repeat(2 * 1024 * 1024));
    for (media, body, status, code) in [
        (json, large, StatusCode::PAYLOAD_TOO_LARGE, "body_too_large"),
        (
            "text/plain",
            "{}".into(),
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported_media_type",
        ),
        (json, "{".into(), StatusCode::BAD_REQUEST, "invalid_json"),
    ] {
        let request = Request::post("/v1/chat/completions")
            .header(header::CONTENT_TYPE, media)
            .body(Body::from(body))
            .unwrap();
        let extracted = Json::<Value>::from_request(request, &()).await;
        let error = completion_body(extracted).err().expect("rejected body");
        assert_eq!(error.status, status);
        assert_eq!(error.err_type, "invalid_request_error");
        assert_eq!(error.code.as_deref(), Some(code));
    }
}

#[test]
fn submission_errors_keep_status_code_and_actionable_parameter() {
    for (status, code, kind, param) in [
        (
            StatusCode::SERVICE_UNAVAILABLE,
            "gateway_shutting_down",
            "server_error",
            None,
        ),
        (
            StatusCode::FORBIDDEN,
            "session_not_continuable",
            "permission_error",
            Some("session_id"),
        ),
        (
            StatusCode::NOT_FOUND,
            "session_not_found",
            "invalid_request_error",
            Some("session_id"),
        ),
        (
            StatusCode::NOT_FOUND,
            "model_not_found",
            "invalid_request_error",
            Some("model"),
        ),
        (
            StatusCode::CONFLICT,
            "admission_conflict",
            "invalid_request_error",
            Some("Idempotency-Key"),
        ),
    ] {
        let error = ApiError::from(Failure {
            status,
            code: code.into(),
            message: String::new(),
        });
        assert_eq!(error.status, status);
        assert_eq!(error.code.as_deref(), Some(code));
        assert_eq!(error.err_type, kind);
        assert_eq!(error.param.as_deref(), param);
    }
}

#[test]
fn user_suffix_is_one_prompt_with_or_without_history() {
    for prior in [false, true] {
        let mut rows = Vec::new();
        if prior {
            rows.push(json!({"role":"user","content":"earlier"}));
            rows.push(json!({"role":"assistant","content":"answer"}));
        }
        rows.push(json!({"role":"user","content":"one"}));
        rows.push(json!({"role":"user","content":"two"}));
        let parsed = messages(Value::Array(rows)).unwrap();
        assert_eq!(parsed.prompt_text(), "one\n\ntwo");
        assert_eq!(parsed.pairs.len(), usize::from(prior));
    }
}

#[test]
fn routing_headers_must_be_unambiguous() {
    let mut headers = HeaderMap::new();
    assert!(continuation_session(&headers).unwrap().is_none());
    headers.insert(SESSION_HEADER, header::HeaderValue::from_static(""));
    assert!(continuation_session(&headers).is_err());
    headers.clear();
    for name in [SESSION_HEADER, "idempotency-key"] {
        headers.append(name, header::HeaderValue::from_static("one"));
        headers.append(name, header::HeaderValue::from_static("two"));
    }
    assert!(continuation_session(&headers).is_err());
    assert!(completion_request_key(&headers).is_err());
}
