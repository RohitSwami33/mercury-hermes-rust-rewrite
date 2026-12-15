use super::*;

#[test]
fn only_the_text_channel_uses_the_plain_mercury_prompt() {
    let root = tempfile::tempdir().unwrap();
    let session = Session::open_text_only(root.path(), None, root.path()).unwrap();
    let text = session.system_instructions(SessionInput::TextOnly, "");
    assert!(text.starts_with("You are Mercury, a helpful conversation assistant. Reply with plain text."));
    assert!(session.system_instructions(SessionInput::Native, "").starts_with(provider::SYSTEM_PROMPT));
    for input in [SessionInput::Native, SessionInput::TextOnly] {
        let instructions = session.system_instructions(input, "");
        assert!(instructions.contains("same script (Simplified or Traditional)"));
        assert!(instructions.contains("unless they request another language or script"));
    }
}

#[test]
fn only_a_go_route_without_a_protocol_recovers_the_saved_route() {
    let go = Config { kind: ProviderKind::OpenCodeGo, ..Default::default() };
    assert!(needs_saved_native_route(&models::GenerationOptions::default(), &go));
    assert!(!needs_saved_native_route(&models::GenerationOptions {
        api_protocol: Some("responses".into()),
        ..Default::default()
    }, &go));
    assert!(!needs_saved_native_route(&models::GenerationOptions::default(), &Config::default()));
}

#[test]
fn the_active_provider_route_keeps_the_selected_route() {
    let provider = Provider::new_with_options(Config {
        kind: ProviderKind::OpenCodeGo,
        base_url: OPENCODE_GO.into(),
        model: "kimi-k3".into(),
        api_key: "go-fixture-key".into(),
        ..Default::default()
    }, models::GenerationOptions {
        provider_group: Some("team".into()),
        api_protocol: Some("responses".into()),
        api_base_url: Some("https://opencode.ai/inference/go/openai/v1".into()),
        session_id: "ses_fixture".into(),
        ..Default::default()
    }).unwrap();
    let route = active_provider_route(&provider);
    assert_eq!(route.group.as_deref(), Some("team"));
    assert_eq!(route.native.protocol.as_deref(), Some("responses"));
    assert_eq!(route.native.base_url.as_deref(), Some("https://opencode.ai/inference/go/openai/v1"));
    assert_eq!(route.session_id, "ses_fixture");
}
