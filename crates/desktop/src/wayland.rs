//! Desktop workarounds for KWin's text-input path.
use iced::advanced::{
    Clipboard, Layout, Shell, Widget, layout, mouse, renderer,
    text::highlighter::PlainText,
    widget::{Operation, Tree, tree},
};
use iced::{Element, Event, Length, Rectangle, Renderer, Size, Theme, widget::TextEditor};

type Editor<'a, M> = TextEditor<'a, PlainText, M>;

fn plasma_wayland() -> bool {
    cfg!(target_os = "linux")
        && (std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
            || std::env::var_os("WAYLAND_SOCKET").is_some_and(|v| !v.is_empty()))
        && std::env::var("XDG_CURRENT_DESKTOP")
            .unwrap_or_default()
            .split(':')
            .any(|name| name.eq_ignore_ascii_case("KDE"))
}

fn direct_input(
    plasma: bool,
    preference: Option<&str>,
    configured_ime: impl FnOnce() -> bool,
) -> bool {
    plasma
        && match preference {
            Some("0") => true,
            Some("1") => false,
            _ => !configured_ime(),
        }
}

fn configured_ime() -> bool {
    let explicit_module = ["GTK_IM_MODULE", "QT_IM_MODULE", "XMODIFIERS"]
        .iter()
        .filter_map(std::env::var_os)
        .any(|value| {
            !matches!(
                value.to_string_lossy().trim_start_matches("@im="),
                "" | "none" | "simple" | "wayland"
            )
        });
    if explicit_module {
        return true;
    }
    // KWin can start a native input method without setting any toolkit variables.
    let configuration = std::process::Command::new("kreadconfig6")
        .args([
            "--file",
            "kwinrc",
            "--group",
            "Wayland",
            "--key",
            "InputMethod",
        ])
        .output();
    // Keep native composition if the desktop settings cannot be read.
    !configuration
        .is_ok_and(|output| output.status.success() && output.stdout.trim_ascii().is_empty())
}

pub(super) fn composer_input<'a, M: Clone + 'a>(editor: Editor<'a, M>) -> Element<'a, M> {
    static DIRECT: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        direct_input(
            plasma_wayland(),
            mercury_engine::environment::var("MERCURY_WAYLAND_IME").ok().flatten().as_deref(),
            configured_ime,
        )
    });
    if *DIRECT {
        Element::new(DirectInput(editor))
    } else {
        editor.into()
    }
}

// The editor remains Iced's normal focusable text editor. Only its request to
// start a Wayland IME session on redraw is suppressed. Sibling requests survive.
struct DirectInput<'a, M>(Editor<'a, M>);

impl<M: Clone> Widget<M, Theme, Renderer> for DirectInput<'_, M> {
    fn tag(&self) -> tree::Tag {
        self.0.tag()
    }
    fn state(&self) -> tree::State {
        self.0.state()
    }
    fn size(&self) -> Size<Length> {
        Widget::size(&self.0)
    }
    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        self.0.layout(tree, renderer, limits)
    }
    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        self.0.operate(tree, layout, renderer, operation);
    }
    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, M>,
        viewport: &Rectangle,
    ) {
        let previously_enabled = shell.input_method().is_enabled();
        self.0.update(
            tree, event, layout, cursor, renderer, clipboard, shell, viewport,
        );
        if !previously_enabled {
            *shell.input_method_mut() = iced::advanced::InputMethod::Disabled;
        }
    }
    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        self.0
            .mouse_interaction(tree, layout, cursor, viewport, renderer)
    }
    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        self.0
            .draw(tree, renderer, theme, style, layout, cursor, viewport);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plasma_uses_direct_keys_without_a_configured_ime_and_honors_overrides() {
        assert!(direct_input(true, None, || false));
        assert!(!direct_input(true, None, || true));
        assert!(!direct_input(true, Some("1"), || false));
        assert!(direct_input(true, Some("0"), || true));
        assert!(!direct_input(false, Some("0"), || false));
    }

    #[tokio::test]
    async fn direct_editor_keeps_focus_and_delivers_backslash_and_backspace() {
        use iced::advanced::{clipboard, renderer::Headless, widget::operation::Focusable};
        use iced::keyboard::{
            self, Key,
            key::{Code, Named, Physical},
        };
        use iced::widget::text_editor::{self, Action, Edit};

        let renderer = Renderer::new(iced::Font::default(), iced::Pixels(14.0), Some("tiny-skia"))
            .await
            .unwrap();
        let content = text_editor::Content::new();
        let mut editor = Element::new(DirectInput(
            iced::widget::text_editor(&content).on_action(|action| action),
        ));
        let mut tree = Tree::new(editor.as_widget());
        tree.state
            .downcast_mut::<text_editor::State<PlainText>>()
            .focus();
        let bounds = Rectangle::new(iced::Point::ORIGIN, Size::new(300.0, 40.0));
        let node = editor.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, bounds.size()),
        );
        let mut messages = Vec::new();
        let mut shell = Shell::new(&mut messages);
        let mut dispatch = |event, shell: &mut Shell<'_, Action>| {
            editor.as_widget_mut().update(
                &mut tree,
                &event,
                Layout::new(&node),
                mouse::Cursor::Unavailable,
                &renderer,
                &mut clipboard::Null,
                shell,
                &bounds,
            );
        };
        dispatch(
            Event::Window(iced::window::Event::RedrawRequested(
                iced::time::Instant::now(),
            )),
            &mut shell,
        );
        assert!(!shell.input_method().is_enabled());
        for (key, code, text) in [
            (
                Key::Character("\\".into()),
                Code::Backslash,
                Some("\\".into()),
            ),
            (Key::Named(Named::Backspace), Code::Backspace, None),
        ] {
            dispatch(
                Event::Keyboard(keyboard::Event::KeyPressed {
                    modified_key: key.clone(),
                    key,
                    physical_key: Physical::Code(code),
                    location: keyboard::Location::Standard,
                    modifiers: keyboard::Modifiers::empty(),
                    text,
                    repeat: false,
                }),
                &mut shell,
            );
        }
        assert!(matches!(
            messages.as_slice(),
            [
                Action::Edit(Edit::Insert('\\')),
                Action::Edit(Edit::Backspace)
            ]
        ));
        assert!(
            tree.state
                .downcast_ref::<text_editor::State<PlainText>>()
                .is_focused()
        );
    }
}
