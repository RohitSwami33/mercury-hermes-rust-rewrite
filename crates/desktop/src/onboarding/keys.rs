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
