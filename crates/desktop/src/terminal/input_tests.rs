use super::*;
use iced::{Event, Font, keyboard, mouse};
use iced_core::{
    renderer::Headless,
    widget::{Id, operation},
};
use iced_runtime::{UserInterface, user_interface::Cache};

fn connected_pane() -> (TerminalPane, async_channel::Receiver<Command>) {
    let (commands, input) = async_channel::bounded(8);
    let mut pane = TerminalPane::new();
    let mut tab = Tab {
        name: "Terminal".into(),
        bookmark: PathBuf::new(),
        terminal_id: None,
        generation: 1,
        commands: Some(commands),
        closing: false,
        parser: vt100::Parser::new(24, 80, 1000),
        editor: text_editor::Content::new(),
        expired: false,
        notice: None,
    };
    tab.parser.process(b"ready");
    tab.refresh();
    pane.tabs.insert(1, tab);
    pane.current = Some(1);
    (pane, input)
}

#[test]
fn moving_the_cursor_without_a_selection_keeps_the_requested_position() {
    let (mut pane, _input) = connected_pane();
    let _ = pane.update(Action::Display(text_editor::Action::Move(text_editor::Motion::Left)));
    assert_eq!(pane.tabs[&1].editor.cursor().position.column, 4);
}

#[test]
fn scrolling_up_reveals_older_terminal_output_and_back_down_returns_to_live() {
    let (mut pane, _input) = connected_pane();
    let tab = pane.tabs.get_mut(&1).unwrap();
    tab.parser = vt100::Parser::new(2, 80, 8);
    tab.parser.process(b"first\r\nsecond\r\nlive");
    let _ = pane.update(Action::Display(text_editor::Action::Scroll { lines: -1 }));
    assert!(pane.tabs[&1].editor.text().starts_with("first"));
    let _ = pane.update(Action::Display(text_editor::Action::Scroll { lines: 1 }));
    assert!(pane.tabs[&1].editor.text().starts_with("second"));
}

fn key_press(
    key: Key,
    text: Option<&str>,
    modifiers: keyboard::Modifiers,
    status: text_editor::Status,
) -> text_editor::KeyPress {
    text_editor::KeyPress {
        modified_key: key.clone(),
        key,
        text: text.map(Into::into),
        physical_key: keyboard::key::Physical::Unidentified(
            keyboard::key::NativeCode::Unidentified,
        ),
        modifiers,
        status,
    }
}

fn character_event(value: &str) -> Event {
    Event::Keyboard(keyboard::Event::KeyPressed {
        key: Key::Character(value.into()),
        modified_key: Key::Character(value.into()),
        physical_key: keyboard::key::Physical::Unidentified(
            keyboard::key::NativeCode::Unidentified,
        ),
        location: keyboard::Location::Standard,
        modifiers: keyboard::Modifiers::empty(),
        text: Some(value.into()),
        repeat: false,
    })
}

#[test]
fn unfocused_terminal_keys_leave_input_and_clipboard_to_the_focused_widget() {
    use keyboard::Modifiers;
    for status in [
        text_editor::Status::Active,
        text_editor::Status::Hovered,
        text_editor::Status::Disabled,
    ] {
        for (key, text, modifiers) in [
            (Key::Character("x".into()), Some("x"), Modifiers::empty()),
            (Key::Named(Named::Enter), None, Modifiers::empty()),
            (Key::Named(Named::ArrowUp), None, Modifiers::empty()),
            (Key::Character("c".into()), None, Modifiers::CTRL),
            (Key::Character("c".into()), None, Modifiers::LOGO),
            (Key::Character("v".into()), None, Modifiers::LOGO),
            (Key::Named(Named::Insert), None, Modifiers::SHIFT),
            (Key::Named(Named::Insert), None, Modifiers::CTRL),
        ] {
            assert!(terminal_key(key_press(key, text, modifiers, status), false).is_none());
        }
    }
}

#[tokio::test]
async fn keyboard_events_only_reach_the_focused_editor() {
    #[derive(Debug, Clone)]
    enum Message {
        Composer(text_editor::Action),
        Terminal(Action),
    }

    let (pane, _) = connected_pane();
    let composer = text_editor::Content::new();
    let element: Element<'_, Message> = row![
        text_editor(&composer)
            .id("terminal-test-composer")
            .on_action(Message::Composer)
            .height(Fill),
        pane.view(&crate::shortcuts::Bindings::default(), false)
            .map(Message::Terminal),
    ]
    .into();
    let mut renderer =
        <iced::Renderer as Headless>::new(Font::MONOSPACE, 13.into(), Some("tiny-skia"))
            .await
            .unwrap();
    let mut ui = UserInterface::build(
        element,
        Size::new(800.0, 400.0),
        Cache::new(),
        &mut renderer,
    );
    ui.operate(
        &renderer,
        &mut operation::focusable::focus(Id::new("terminal-test-composer")),
    );
    let mut messages = Vec::new();
    let _ = ui.update(
        &[character_event("x")],
        mouse::Cursor::Unavailable,
        &mut renderer,
        &mut iced_core::clipboard::Null,
        &mut messages,
    );
    assert!(matches!(
        messages.as_slice(),
        [Message::Composer(text_editor::Action::Edit(
            text_editor::Edit::Insert('x')
        ))]
    ));

    ui.operate(
        &renderer,
        &mut operation::focusable::focus(Id::new(EDITOR_ID)),
    );
    messages.clear();
    let _ = ui.update(
        &[character_event("y")],
        mouse::Cursor::Unavailable,
        &mut renderer,
        &mut iced_core::clipboard::Null,
        &mut messages,
    );
    assert!(
        matches!(messages.as_slice(), [Message::Terminal(Action::Input(bytes))] if bytes == b"y")
    );
}

#[tokio::test]
async fn ime_commit_sends_utf8_without_editing_the_terminal_projection() {
    let (mut pane, input) = connected_pane();
    let tab = pane.current_mut().unwrap();
    tab.parser.process(b"\x1b[?2004h");
    tab.editor.move_to(text_editor::Cursor {
        position: text_editor::Position { line: 0, column: 5 },
        selection: Some(text_editor::Position { line: 0, column: 0 }),
    });
    let selected = tab.editor.selection();
    let contents = tab.editor.text();
    let mut renderer =
        <iced::Renderer as Headless>::new(Font::MONOSPACE, 13.into(), Some("tiny-skia"))
            .await
            .unwrap();
    let mut ui = UserInterface::build(
        pane.view(&crate::shortcuts::Bindings::default(), false),
        Size::new(400.0, 300.0),
        Cache::new(),
        &mut renderer,
    );
    ui.operate(
        &renderer,
        &mut operation::focusable::focus(Id::new(EDITOR_ID)),
    );
    let mut messages = Vec::new();
    use iced_core::input_method::Event as Ime;
    let _ = ui.update(
        &[
            Event::InputMethod(Ime::Opened),
            Event::InputMethod(Ime::Preedit("zhongwen".into(), Some(0..8))),
            character_event("1"),
            Event::InputMethod(Ime::Preedit(String::new(), None)),
            Event::InputMethod(Ime::Commit("简体中文／繁體中文／日本".into())),
        ],
        mouse::Cursor::Unavailable,
        &mut renderer,
        &mut iced_core::clipboard::Null,
        &mut messages,
    );
    drop(ui);
    for action in messages {
        let _ = pane.update(action);
    }
    assert!(matches!(input.try_recv(), Ok(Command::Input(bytes)) if bytes == "简体中文／繁體中文／日本".as_bytes()));
    assert!(input.try_recv().is_err());
    let tab = pane.current_mut().unwrap();
    assert_eq!(tab.editor.text(), contents);
    assert_eq!(tab.editor.selection(), selected);
    assert_eq!(tab.parser.screen().contents(), "ready");
}

#[test]
fn focused_keyboard_and_clipboard_bindings_keep_their_terminal_behavior() {
    use keyboard::Modifiers;
    use text_editor::Binding;
    let focused = text_editor::Status::Focused { is_hovered: false };
    for (key, text, modifiers, expected) in [
        (
            Key::Character("é".into()),
            Some("é"),
            Modifiers::empty(),
            "é",
        ),
        (Key::Named(Named::Enter), None, Modifiers::empty(), "\r"),
        (Key::Character("c".into()), None, Modifiers::CTRL, "\x03"),
    ] {
        assert!(
            matches!(terminal_key(key_press(key, text, modifiers, focused), false),
            Some(Binding::Custom(Action::Input(bytes))) if bytes == expected.as_bytes())
        );
    }
    assert!(matches!(
        terminal_key(
            key_press(Key::Named(Named::Insert), None, Modifiers::SHIFT, focused),
            false
        ),
        Some(Binding::Custom(Action::Paste))
    ));
    assert!(matches!(
        terminal_key(
            key_press(Key::Named(Named::Insert), None, Modifiers::CTRL, focused),
            false
        ),
        Some(Binding::Copy)
    ));
    assert!(matches!(
        terminal_key(
            key_press(Key::Character("c".into()), None, Modifiers::LOGO, focused),
            false
        ),
        Some(Binding::Copy)
    ));
    assert!(matches!(
        terminal_key(
            key_press(Key::Character("a".into()), None, Modifiers::LOGO, focused),
            false
        ),
        Some(Binding::SelectAll)
    ));

    for bracketed in [false, true] {
        let (mut pane, input) = connected_pane();
        if bracketed {
            pane.current_mut().unwrap().parser.process(b"\x1b[?2004h");
        }
        let _ = pane.update(Action::Pasted(Some("first\nsecond".into())));
        let expected = if bracketed {
            "\x1b[200~first\nsecond\x1b[201~"
        } else {
            "first\nsecond"
        };
        assert!(
            matches!(input.try_recv(), Ok(Command::Input(bytes)) if bytes == expected.as_bytes())
        );
        assert!(input.try_recv().is_err());
    }
}

#[test]
fn only_a_local_gateway_can_run_a_provider_sign_in() {
    let root = PathBuf::from("/srv/profile");
    let mut pane = TerminalPane::new();
    assert!(!pane.local(), "no selected gateway is not local");
    pane.bind(Some(Target {
        root: root.clone(),
        scope: Scope { route: "local".into(), workspace: None },
        access: Access::Local { root: root.clone(), provider: mercury_engine::Config::default() },
    }));
    assert!(pane.local(), "a local gateway hosts the provider CLI");
    pane.bind(Some(Target {
        root: root.clone(),
        scope: Scope { route: "remote".into(), workspace: None },
        access: Access::Remote {
            root, url: "https://example.invalid".into(), auth_origin: "https://example.invalid".into(),
            token: "fixture-token".into(), profile: None, tls_ca: None, tls_pin: None,
        },
    }));
    assert!(!pane.local(), "a remote viewer must not run (or inherit) a local sign-in");
    let _ = pane.account_shell("provider-fixture".into());
    assert!(pane.tabs.is_empty());
    assert_eq!(pane.error.as_deref(), Some(tr("Select the local gateway to sign in to a local provider CLI.")));
}
