//! Full settings pages leave the floating chat, while its model picker stays local.
use super::*;
use iced::futures::{StreamExt, stream::SelectAll};
use iced_runtime::{Action, window::Action as WindowAction};
use std::time::Duration;

fn key(character: &str, modifiers: keyboard::Modifiers) -> Message {
    let key = keyboard::Key::Character(character.into());
    Message::GlobalKey(
        keyboard::Event::KeyPressed {
            key: key.clone(),
            modified_key: key,
            physical_key: keyboard::key::Physical::Unidentified(
                keyboard::key::NativeCode::Unidentified,
            ),
            location: keyboard::Location::Standard,
            modifiers,
            text: None,
            repeat: false,
        },
        iced::event::Status::Captured,
    )
}

fn floating_chat(app: &mut Mercury) -> (iced::window::Id, iced::window::Id) {
    let main = app.webview.window.unwrap();
    let hud = iced::window::Id::unique();
    app.hud.on = true;
    app.hud.window = Some(hud);
    app.screen = Screen::Chat;
    app.onboarding.open = false;
    app.composer = text_editor::Content::with_text("Keep this unfinished draft");
    app.chat.tasks.clear();
    (main, hud)
}

async fn settings_are_visible(
    app: &mut Mercury,
    task: Task<Message>,
    main: iced::window::Id,
    hud: iced::window::Id,
    view: settings::View,
) {
    assert!(
        !app.hud.on && app.hud.window.is_none(),
        "the floating chat must close"
    );
    let mut pending = SelectAll::new();
    if let Some(stream) = iced_runtime::task::into_stream(task) {
        pending.push(stream);
    }
    let (mut closed, mut shown, mut focused) = (false, false, false);
    tokio::time::timeout(Duration::from_secs(3), async {
        while let Some(action) = pending.next().await {
            match action {
                Action::Window(WindowAction::Close(id)) if id == hud => closed = true,
                Action::Window(WindowAction::SetMode(id, iced::window::Mode::Windowed))
                    if id == main =>
                {
                    shown = true
                }
                Action::Window(WindowAction::GainFocus(id)) if id == main => focused = true,
                Action::Output(message) => {
                    if let Some(stream) = iced_runtime::task::into_stream(app.update(message)) {
                        pending.push(stream);
                    }
                }
                _ => {}
            }
            if closed
                && shown
                && focused
                && app.screen == Screen::Provider
                && app.settings_view == view
            {
                break;
            }
        }
    })
    .await
    .expect("the requested settings page must become visible");
    assert!(
        closed && shown && focused,
        "close the HUD, show the app window and focus it"
    );
    assert_eq!((app.screen, app.settings_view), (Screen::Provider, view));
    assert_eq!(app.composer.text(), "Keep this unfinished draft");
}

#[tokio::test]
async fn keyboard_shortcuts_from_hud_restore_the_main_window() {
    if !interaction_tests::in_isolated_profile() {
        return;
    }
    let (mut app, boot) = Mercury::new();
    drop(boot);
    let (main, hud) = floating_chat(&mut app);
    let task = app.update(key("/", keyboard::Modifiers::COMMAND));
    settings_are_visible(&mut app, task, main, hud, settings::View::Shortcuts).await;
}

#[tokio::test]
async fn palette_settings_from_hud_restore_the_requested_page() {
    if !interaction_tests::in_isolated_profile() {
        return;
    }
    let (mut app, boot) = Mercury::new();
    drop(boot);
    // Catalog loading is independent of selecting which window shows the Model page.
    app.models.loading = true;
    for (command, view) in [
        (commands::Command::Shortcuts, settings::View::Shortcuts),
        (commands::Command::Models, settings::View::Models),
        (commands::Command::Accounts, settings::View::Accounts),
        (commands::Command::About, settings::View::About),
    ] {
        let (main, hud) = floating_chat(&mut app);
        let _ = app.update(key("k", keyboard::Modifiers::COMMAND));
        assert!(app.commands.is_open());
        let task = app.update(Message::Commands(commands::Message::Choose(command)));
        assert!(!app.commands.is_open());
        settings_are_visible(&mut app, task, main, hud, view).await;
    }
}

#[test]
fn the_composer_model_picker_stays_in_hud() {
    interaction_tests::isolated_ui_test(|| {
        let (mut app, boot) = Mercury::new();
        drop(boot);
        let (_, hud) = floating_chat(&mut app);
        let _ = app.update(key(
            "m",
            keyboard::Modifiers::COMMAND | keyboard::Modifiers::SHIFT,
        ));
        assert!(app.models.picker);
        assert!(app.hud.on && app.hud.window == Some(hud));
        assert_eq!(app.screen, Screen::Chat);
    });
}

#[test]
fn settings_from_the_app_window_leave_the_floating_chat_closed() {
    interaction_tests::isolated_ui_test(|| {
        let (mut app, boot) = Mercury::new();
        drop(boot);
        app.onboarding.open = false;
        assert!(!app.hud.on);
        let _ = app.update(Message::SettingsView(settings::View::Shortcuts));
        assert!(!app.hud.on && app.hud.window.is_none(), "only an open HUD is left for settings");
        assert_eq!(app.settings_view, settings::View::Shortcuts);
    });
}
