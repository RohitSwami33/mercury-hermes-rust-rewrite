use crate::interaction_tests::{click_label, isolated_ui_test};
use crate::*;
use mercury_engine::{ProviderKind, models::Model};

fn reasoning_model(id: &str) -> Model {
    Model { id: id.into(), name: format!("Model {id}"), supported_parameters: vec!["reasoning".into()], reasoning_efforts: vec!["low".into(), "high".into()], ..Default::default() }
}

fn chat_with_two_models() -> Mercury {
    let (mut app, _boot) = Mercury::new();
    app.config.kind = ProviderKind::Auto;
    app.config.base_url = "http://127.0.0.1:1/v1".into();
    app.config.model = "first".into();
    app.models.catalog = vec![reasoning_model("first"), reasoning_model("second")];
    app.screen = Screen::Chat;
    app
}

#[test]
fn the_model_and_reasoning_menus_open_during_a_reply() {
    isolated_ui_test(|| {
        let mut app = chat_with_two_models();
        app.running = true;
        let model = app.models.model_label(&app.composer_config()).to_owned();
        let opens_models = click_label(app.composer_view(), &model);
        assert!(opens_models.iter().any(|message| matches!(message, Message::Models(models::Action::Open))), "{model}");
        let effort = reasoning::label(&app);
        let opens_reasoning = click_label(app.composer_view(), effort);
        assert!(opens_reasoning.iter().any(|message| matches!(message, Message::Reasoning(reasoning::Action::Open))), "{effort}");
    });
}

#[test]
fn a_model_picked_during_a_reply_waits_for_the_next_message() {
    isolated_ui_test(|| {
        let mut app = chat_with_two_models();
        app.running = true;
        let _ = app.update(Message::Models(models::Action::Select("second".into(), None)));
        assert_eq!(app.config.model, "second", "the choice is kept");
        assert!(app.chat.held.local, "the running turn keeps its model; the next message applies the new one");
        assert!(!app.chat.held.provider, "local selections do not push provider settings");
        assert!(!app.offers_queue(true), "the next prompt waits until the reply finishes");

        // Nothing is released while the reply continues.
        let _ = app.apply_held_settings();
        assert!(app.chat.held.local);

        // The turn ends: the next submission applies the choice, so nothing is left waiting.
        app.running = false;
        assert!(iced_runtime::task::into_stream(app.apply_held_settings()).is_none(), "local selection does not refresh a remote chat");
        assert!(!app.chat.held.local);
        assert_eq!(app.config.model, "second");
    });
}

#[test]
fn a_model_pick_during_a_reply_stages_a_provider_update_only_for_remote_connections() {
    isolated_ui_test(|| {
        for (mode, expected) in [
            (connections::Mode::Remote, true),
            (connections::Mode::Ssh, true),
            (connections::Mode::Cloud, false),
        ] {
            let mut app = chat_with_two_models();
            app.connections.config.mode = mode;
            app.running = true;
            let _ = app.update(Message::Models(models::Action::Select("second".into(), None)));
            assert_eq!(app.config.model, "second");
            assert_eq!(app.chat.held.provider, expected);
        }
    });
}

#[test]
fn remote_changes_wait_for_the_turn_and_the_latest_pick_wins() {
    isolated_ui_test(|| {
        let mut app = chat_with_two_models();
        app.running = true;
        let pick = |level: &str| serde_json::json!({"reasoning_effort": level}).as_object().cloned().unwrap();
        let _ = app.hold_remote_settings(pick("low"));
        let _ = app.hold_remote_settings(pick("high"));
        assert_eq!(app.chat.held.changes["reasoning_effort"], "high");

        // Opening another chat replaces the view, so a held change never reaches it.
        app.chat = chat_view::View::default();
        assert!(app.chat.held.is_empty());
    });
}
