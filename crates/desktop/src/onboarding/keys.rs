//! The welcome card gets first refusal. Keep unhandled typing and IME commits out of the draft below it.
use iced::{
    Event, Fill, Length, Rectangle, Renderer, Size, Theme, keyboard, mouse,
    advanced::{Clipboard, Layout, Shell, Widget, layout, renderer, widget::{Tree, tree}},
};

pub(super) struct Keys<F> {
    pub(super) active: bool,
    pub(super) action: F,
}

// Dispatch on release. Repeating Enter must not reach the composer after the card closes.
#[derive(Default)]
struct Held(Option<(keyboard::key::Physical, keyboard::Key)>);

fn pressed(key: &keyboard::Key, modified: &keyboard::Key, modifiers: keyboard::Modifiers) -> Option<keyboard::Key> {
    if modifiers.is_empty() { return Some(key.clone()); }
    // Some layouts need Shift to type the numbered destinations.
    if modifiers == keyboard::Modifiers::SHIFT && matches!(modified, keyboard::Key::Character(_)) {
        return Some(modified.clone());
    }
    None
}

impl<M, F: Fn(&keyboard::Key) -> Option<M>> Widget<M, Theme, Renderer> for Keys<F> {
    fn tag(&self) -> tree::Tag { tree::Tag::of::<Held>() }
    fn state(&self) -> tree::State { tree::State::new(Held::default()) }
    fn size(&self) -> Size<Length> { Size::new(Fill, Fill) }
    fn layout(&mut self, _: &mut Tree, _: &Renderer, limits: &layout::Limits) -> layout::Node {
        layout::atomic(limits, Fill, Fill)
    }
    fn draw(&self, _: &Tree, _: &mut Renderer, _: &Theme, _: &renderer::Style, _: Layout<'_>, _: mouse::Cursor, _: &Rectangle) {}

    fn update(&mut self, tree: &mut Tree, event: &Event, _: Layout<'_>, _: mouse::Cursor, _: &Renderer,
        _: &mut dyn Clipboard, shell: &mut Shell<'_, M>, _: &Rectangle) {
        let held = &mut tree.state.downcast_mut::<Held>().0;
        match event {
            Event::Keyboard(keyboard::Event::KeyPressed { key, modified_key, physical_key, modifiers, repeat, .. }) => {
                shell.capture_event();
                if !repeat {
                    *held = pressed(key, modified_key, *modifiers).filter(|_| self.active).map(|key| (*physical_key, key));
                }
            }
            Event::Keyboard(keyboard::Event::KeyReleased { physical_key, .. }) => {
                shell.capture_event();
                if held.as_ref().is_some_and(|(pressed, _)| pressed == physical_key)
                    && let Some((_, key)) = held.take()
                    && self.active && let Some(message) = (self.action)(&key)
                {
                    shell.publish(message);
                }
            }
            Event::InputMethod(_) => {
                *held = None;
                shell.capture_event();
            }
            Event::Window(iced::window::Event::Unfocused) => *held = None,
            _ => {}
        }
    }
}

#[test]
fn shifted_digit_shortcuts_use_the_character_on_the_active_layout() {
    use keyboard::{Key, Modifiers, key::Named};
    let plain = Key::Character("&".into());
    let digit = Key::Character("1".into());
    assert_eq!(pressed(&plain, &digit, Modifiers::SHIFT), Some(digit.clone()));
    assert_eq!(pressed(&plain, &digit, Modifiers::CTRL | Modifiers::SHIFT), None);
    assert_eq!(pressed(&Key::Named(Named::Enter), &Key::Named(Named::Enter), Modifiers::SHIFT), None);
}

#[cfg(test)]
mod tests {
    use super::*;
    use iced::{
        Element, advanced::{clipboard, renderer::Headless},
        keyboard::{Key, Location, Modifiers, key::{Code, Named, Physical}},
        window,
    };

    fn welcome_keys() -> (Element<'static, ()>, Renderer) {
        let renderer = iced::futures::executor::block_on(
            Renderer::new(crate::appearance::UI_FONT, 14.into(), Some("tiny-skia")),
        ).unwrap();
        let keys = Keys {
            active: true,
            action: |key: &Key| matches!(key, Key::Named(Named::Enter)).then_some(()),
        };
        (Element::new(keys), renderer)
    }

    #[test]
    fn key_layer_fills_the_available_area_after_resize() {
        let (mut keys, renderer) = welcome_keys();
        let mut tree = Tree::new(&keys);
        for size in [Size::new(1200.0, 800.0), Size::new(640.0, 480.0)] {
            let limits = layout::Limits::new(Size::ZERO, size);
            let node = keys.as_widget_mut().layout(&mut tree, &renderer, &limits);
            assert_eq!(node.bounds(), Rectangle::with_size(size));
        }
    }

    #[test]
    fn losing_focus_cancels_held_enter_but_allows_a_fresh_press() {
        let (keys, mut renderer) = welcome_keys();
        let mut ui = iced_runtime::UserInterface::build(
            keys, Size::new(640.0, 480.0), Default::default(), &mut renderer,
        );
        let press = Event::Keyboard(keyboard::Event::KeyPressed {
            key: Key::Named(Named::Enter), modified_key: Key::Named(Named::Enter),
            physical_key: Physical::Code(Code::Enter), location: Location::Standard,
            modifiers: Modifiers::empty(), text: None, repeat: false,
        });
        let release = Event::Keyboard(keyboard::Event::KeyReleased {
            key: Key::Named(Named::Enter), modified_key: Key::Named(Named::Enter),
            physical_key: Physical::Code(Code::Enter), location: Location::Standard,
            modifiers: Modifiers::empty(),
        });
        let events = [
            press.clone(), Event::Window(window::Event::Unfocused),
            Event::Window(window::Event::Focused), release.clone(),
        ];
        let mut messages = Vec::new();
        let _ = ui.update(&events, mouse::Cursor::Unavailable, &mut renderer, &mut clipboard::Null, &mut messages);
        assert!(messages.is_empty(), "a release after focus loss must not close the welcome card");
        let _ = ui.update(&[press, release], mouse::Cursor::Unavailable, &mut renderer, &mut clipboard::Null, &mut messages);
        assert_eq!(messages, [()]);
    }
}
