//! The main window's own frame on Linux, where it opens without the desktop's title bar
//! (`window_settings`): Minimize, Maximize and Close in its top right corner, and a grip along
//! each edge to resize by. The shell's header rows move the window, as they do on macOS, and
//! stand in for the title bar: a double click on one maximizes the window (`drag_area`). A finger's
//! pull on one, or its touch on a grip, brings the desktop's frame back, which is what a finger
//! can move and resize the window by.
use crate::i18n::tr;
use super::{Message, portal_shell::roles, ui::quiet_button};
use crate::appearance::text;
use iced::{Element, Event, Fill, Font, Length, Padding, Point, Rectangle, Renderer, Size, Subscription, Task, Theme, Vector, mouse, touch,
    advanced::{Clipboard, Layout, Shell, Widget, layout, overlay, renderer, widget::{Operation, Tree, tree}},
    widget::{button, column, container, mouse_area, row, stack, tooltip, Space}, window};
use std::time::{Duration, Instant};

/// Whether the window draws its own frame in place of the desktop's.
pub(super) const INTEGRATED: bool = cfg!(target_os = "linux");
/// The controls' corner: centred over the portal's developer rail, on the row of the shell's
/// header, which is lower in the portal than in the classic shell.
const CONTROLS_RIGHT: f32 = 6.0;
const PORTAL_TOP: f32 = 18.0;
const CLASSIC_TOP: f32 = 7.0;
const CONTROL: f32 = 20.0;
/// Between a control and its label below it, so the pointer on the control leaves the label readable.
const LABEL_GAP: f32 = 16.0;
/// The room the classic shell's header leaves for the controls after its own.
pub(super) const CLASSIC_HEADER_END: f32 = if INTEGRATED { 60.0 } else { 0.0 };
/// How far a grip reaches in from the window's edge, and along it at a corner.
const GRIP: f32 = 5.0;
const CORNER: f32 = 14.0;
/// How far the pointer may stray from a press that is still a click, not a pull on the window.
const CLICK_SLACK: f32 = 4.0;
/// Two clicks on one spot of a drag area this close together maximize the window, as on a title bar.
const DOUBLE_CLICK: Duration = Duration::from_millis(400);

#[derive(Debug, Clone)]
pub(super) enum Action { Minimize, ToggleMaximize, Resize(window::Direction), Resized(window::Id), Maximized(bool), DesktopFrame }

#[derive(Default)]
pub(super) struct State { maximized: bool, desktop: bool }

pub(super) fn subscription() -> Subscription<Message> {
    window::resize_events().map(|(id, _)| Message::WindowFrame(Action::Resized(id)))
}

impl State {
    /// `main` is the app's window; the HUD and the overlays keep their own.
    pub(super) fn update(&mut self, main: Option<window::Id>, action: Action) -> Task<Message> {
        let Some(main) = main else { return Task::none() };
        match action {
            Action::Minimize => window::minimize(main, true),
            Action::ToggleMaximize => window::toggle_maximize(main),
            Action::Resize(direction) => window::drag_resize(main, direction),
            // The desktop can maximize the window too, so ask after every change of size.
            Action::Resized(id) if id == main => window::is_maximized(main).map(|maximized| Message::WindowFrame(Action::Maximized(maximized))),
            Action::Resized(_) => Task::none(),
            Action::Maximized(maximized) => { self.maximized = maximized; Task::none() }
            Action::DesktopFrame if self.desktop => Task::none(),
            Action::DesktopFrame => { self.desktop = true; window::toggle_decorations(main) }
        }
    }

    /// The frame, for the top of the window's layers: a dialog's scrim never covers it. `portal`
    /// is the shell the window shows.
    pub(super) fn layer<'a>(&self, dark: bool, portal: bool) -> Element<'a, Message> {
        if self.desktop { return Space::new().into(); }
        let (glyph, label) = if self.maximized { ('\u{eabb}', tr("Restore")) } else { ('\u{eab9}', tr("Maximize")) };
        let controls = row![
            control('\u{eaba}', tr("Minimize"), Message::WindowFrame(Action::Minimize), dark),
            control(glyph, label, Message::WindowFrame(Action::ToggleMaximize), dark),
            control('\u{eab8}', tr("Close"), Message::Close, dark),
        ];
        let top = if portal { PORTAL_TOP } else { CLASSIC_TOP };
        let controls = container(controls).width(Fill).align_right(Fill).padding(Padding { top, right: CONTROLS_RIGHT, ..Default::default() });
        let controls = Element::new(Fingers(controls.into()));
        // A maximized window has no edge to pull, and its edges are where the pointer stops. The
        // buttons stay the same layer either way, so they keep what they hold as it changes.
        let edges = if self.maximized { Space::new().width(Fill).height(Fill).into() } else { grips() };
        stack![edges, controls].into()
    }
}

/// What a press is made with: the mouse, or one finger on a touchscreen.
type Pointer = Option<touch::Finger>;

/// The finger a touch event is about, and where it is.
fn finger(event: &Event) -> Option<(touch::Finger, Point)> {
    match *event {
        Event::Touch(touch::Event::FingerPressed { id, position } | touch::Event::FingerMoved { id, position } | touch::Event::FingerLifted { id, position } | touch::Event::FingerLost { id, position }) => Some((id, position)),
        _ => None,
    }
}

/// The pointer for `event`: a touch's is where its finger is. The one Iced hands an update of
/// several queued events is where the last of them left it, which an earlier touch was not at.
fn pointer(event: &Event, cursor: mouse::Cursor) -> mouse::Cursor {
    finger(event).map_or(cursor, |(_, at)| mouse::Cursor::Available(at))
}

/// Where the mouse is, kept from its own moves. The pointer Iced hands an update is the mouse's
/// and every finger's at once, so a click queued with a finger's move is shown where the finger
/// went. The frame is the window's top layer and sees every move; a drag area under a dialog
/// would miss the ones that layer takes, and goes by the window's pointer.
#[derive(Default)]
struct Mouse(Option<Point>);

impl Mouse {
    /// The pointer for `event`: the mouse's own place for the mouse's, and `pointer` for the rest.
    fn pointer(&mut self, event: &Event, cursor: mouse::Cursor) -> mouse::Cursor {
        match *event {
            Event::Mouse(mouse::Event::CursorMoved { position }) => self.0 = Some(position),
            Event::Mouse(mouse::Event::CursorLeft) => self.0 = None,
            _ => {}
        }
        match (event, self.0) {
            (Event::Mouse(_), Some(at)) => mouse::Cursor::Available(at),
            _ => pointer(event, cursor),
        }
    }
}

/// The frame's buttons, which get each event with its own pointer (`Mouse::pointer`): a swipe
/// that ends on Close is no press of it. Iced's buttons do not tell the mouse or one finger from
/// another, so while one of them holds a press on a button, the buttons get no other's presses,
/// releases or touches.
struct Fingers<'a>(Element<'a, Message>);

/// Where the mouse is, and what holds a press on a button.
#[derive(Default)]
struct Held { mouse: Mouse, by: Option<Pointer> }

impl Widget<Message, Theme, Renderer> for Fingers<'_> {
    fn tag(&self) -> tree::Tag { tree::Tag::of::<Held>() }
    fn state(&self) -> tree::State { tree::State::new(Held::default()) }
    fn children(&self) -> Vec<Tree> { vec![Tree::new(&self.0)] }
    fn diff(&self, tree: &mut Tree) { tree.diff_children(std::slice::from_ref(&self.0)); }
    fn size(&self) -> Size<Length> { self.0.as_widget().size() }
    fn layout(&mut self, tree: &mut Tree, renderer: &Renderer, limits: &layout::Limits) -> layout::Node {
        self.0.as_widget_mut().layout(&mut tree.children[0], renderer, limits)
    }
    fn operate(&mut self, tree: &mut Tree, layout: Layout<'_>, renderer: &Renderer, operation: &mut dyn Operation) {
        self.0.as_widget_mut().operate(&mut tree.children[0], layout, renderer, operation);
    }
    fn update(&mut self, tree: &mut Tree, event: &Event, layout: Layout<'_>, cursor: mouse::Cursor, renderer: &Renderer, clipboard: &mut dyn Clipboard, shell: &mut Shell<'_, Message>, viewport: &Rectangle) {
        // Whose press, release or touch the event is. The rest, the pointer's moves among them, are no one's.
        let by: Option<Pointer> = match event {
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left) | mouse::Event::ButtonReleased(mouse::Button::Left)) => Some(None),
            _ => finger(event).map(|(id, _)| Some(id)),
        };
        let held = tree.state.downcast_mut::<Held>();
        let cursor = held.mouse.pointer(event, cursor);
        if by.is_some() && held.by.is_some() && by != held.by { return; }
        self.0.as_widget_mut().update(&mut tree.children[0], event, layout, cursor, renderer, clipboard, shell, viewport);
        match event {
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) | Event::Touch(touch::Event::FingerPressed { .. }) if shell.is_event_captured() => held.by = by,
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)) | Event::Touch(touch::Event::FingerLifted { .. } | touch::Event::FingerLost { .. }) => held.by = None,
            _ => {}
        }
    }
    fn mouse_interaction(&self, tree: &Tree, layout: Layout<'_>, cursor: mouse::Cursor, viewport: &Rectangle, renderer: &Renderer) -> mouse::Interaction {
        self.0.as_widget().mouse_interaction(&tree.children[0], layout, cursor, viewport, renderer)
    }
    fn draw(&self, tree: &Tree, renderer: &mut Renderer, theme: &Theme, style: &renderer::Style, layout: Layout<'_>, cursor: mouse::Cursor, viewport: &Rectangle) {
        self.0.as_widget().draw(&tree.children[0], renderer, theme, style, layout, cursor, viewport);
    }
    fn overlay<'b>(&'b mut self, tree: &'b mut Tree, layout: Layout<'b>, renderer: &Renderer, viewport: &Rectangle, translation: Vector) -> Option<overlay::Element<'b, Message, Theme, Renderer>> {
        self.0.as_widget_mut().overlay(&mut tree.children[0], layout, renderer, viewport, translation)
    }
}

fn control<'a>(glyph: char, label: &'a str, message: Message, dark: bool) -> Element<'a, Message> {
    let glyph = text(glyph.to_string()).font(Font::with_name("codicon")).size(12).color(roles::ink(dark, 0.4));
    let face = button(container(glyph).center_x(Fill).center_y(Fill)).width(CONTROL).height(CONTROL).padding(0).on_press(message).style(quiet_button);
    tooltip(face, text(label).size(11), tooltip::Position::Bottom).gap(LABEL_GAP).into()
}

/// One of the shell's areas that the window is moved by. With the window's own frame it is the
/// title bar too: a pull moves the window, and a double click maximizes or restores it.
pub(super) fn drag_area<'a>(content: impl Into<Element<'a, Message>>) -> Element<'a, Message> {
    if INTEGRATED { Element::new(DragArea(content.into())) } else { mouse_area(content).on_press(Message::DragWindow).into() }
}

/// The presses on one drag area: the one held down and what holds it, while it has stayed on its
/// spot, and the click a second one would follow.
#[derive(Default)]
struct Presses { held: Option<(Pointer, Point)>, clicked: Option<(Point, Instant)> }

impl Presses {
    fn holds(&self, by: Pointer) -> bool { self.held.is_some_and(|(holder, _)| holder == by) }

    /// A press at `at`. The second click on one spot maximizes or restores the window. A press
    /// beside one that another finger still holds is not the area's.
    fn press(&mut self, by: Pointer, at: Point, now: Instant) -> Option<Message> {
        if self.held.is_some() && !self.holds(by) { return None; }
        let first = std::mem::take(self).clicked;
        if first.is_some_and(|(spot, then)| spot.distance(at) <= CLICK_SLACK && now.duration_since(then) <= DOUBLE_CLICK) {
            return Some(Message::WindowFrame(Action::ToggleMaximize));
        }
        *self = Self { held: Some((by, at)), clicked: Some((at, now)) };
        None
    }

    /// `by` went to `at`, or out of reach. Whether that pulls the window: the press it holds
    /// does once it leaves its spot, and so is no click for a second one to follow.
    fn pointer(&mut self, by: Pointer, at: Option<Point>) -> bool {
        let pulls = self.held.is_some_and(|(holder, spot)| holder == by && at.is_none_or(|at| spot.distance(at) > CLICK_SLACK));
        if pulls { *self = Self::default(); }
        pulls
    }

    fn release(&mut self, by: Pointer) { if self.holds(by) { self.held = None; } }
}

/// Its content keeps the presses it takes itself, a tab's or a button's, and gets each event
/// with its own pointer, as the frame's buttons do (`pointer`).
struct DragArea<'a>(Element<'a, Message>);

impl Widget<Message, Theme, Renderer> for DragArea<'_> {
    fn tag(&self) -> tree::Tag { tree::Tag::of::<Presses>() }
    fn state(&self) -> tree::State { tree::State::new(Presses::default()) }
    fn children(&self) -> Vec<Tree> { vec![Tree::new(&self.0)] }
    fn diff(&self, tree: &mut Tree) { tree.diff_children(std::slice::from_ref(&self.0)); }
    fn size(&self) -> Size<Length> { self.0.as_widget().size() }
    fn layout(&mut self, tree: &mut Tree, renderer: &Renderer, limits: &layout::Limits) -> layout::Node {
        self.0.as_widget_mut().layout(&mut tree.children[0], renderer, limits)
    }
    fn operate(&mut self, tree: &mut Tree, layout: Layout<'_>, renderer: &Renderer, operation: &mut dyn Operation) {
        self.0.as_widget_mut().operate(&mut tree.children[0], layout, renderer, operation);
    }
    fn update(&mut self, tree: &mut Tree, event: &Event, layout: Layout<'_>, cursor: mouse::Cursor, renderer: &Renderer, clipboard: &mut dyn Clipboard, shell: &mut Shell<'_, Message>, viewport: &Rectangle) {
        let cursor = pointer(event, cursor);
        self.0.as_widget_mut().update(&mut tree.children[0], event, layout, cursor, renderer, clipboard, shell, viewport);
        let presses = tree.state.downcast_mut::<Presses>();
        let by = finger(event).map(|(id, _)| id);
        let sent = match event {
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) | Event::Touch(touch::Event::FingerPressed { .. }) if !shell.is_event_captured() => {
                let Some(at) = cursor.position_over(layout.bounds()) else { return };
                shell.capture_event();
                presses.press(by, at, Instant::now())
            }
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)) | Event::Touch(touch::Event::FingerLifted { .. }) => { presses.release(by); None }
            // A touch the desktop took away was no tap for a second one to follow.
            Event::Touch(touch::Event::FingerLost { .. }) if presses.holds(by) => { *presses = Presses::default(); None }
            Event::Mouse(mouse::Event::CursorMoved { .. } | mouse::Event::CursorLeft) => presses.pointer(by, cursor.position()).then_some(Message::DragWindow),
            // On Wayland a window's move starts from a mouse press only (winit's `drag_window`),
            // so a finger gets the desktop's title bar to move the window by.
            Event::Touch(touch::Event::FingerMoved { .. }) => presses.pointer(by, cursor.position()).then_some(Message::WindowFrame(Action::DesktopFrame)),
            _ => None,
        };
        if let Some(message) = sent { shell.publish(message); }
    }
    fn mouse_interaction(&self, tree: &Tree, layout: Layout<'_>, cursor: mouse::Cursor, viewport: &Rectangle, renderer: &Renderer) -> mouse::Interaction {
        self.0.as_widget().mouse_interaction(&tree.children[0], layout, cursor, viewport, renderer)
    }
    fn draw(&self, tree: &Tree, renderer: &mut Renderer, theme: &Theme, style: &renderer::Style, layout: Layout<'_>, cursor: mouse::Cursor, viewport: &Rectangle) {
        self.0.as_widget().draw(&tree.children[0], renderer, theme, style, layout, cursor, viewport);
    }
    fn overlay<'b>(&'b mut self, tree: &'b mut Tree, layout: Layout<'b>, renderer: &Renderer, viewport: &Rectangle, translation: Vector) -> Option<overlay::Element<'b, Message, Theme, Renderer>> {
        self.0.as_widget_mut().overlay(&mut tree.children[0], layout, renderer, viewport, translation)
    }
}

/// The eight grips around the window's edge. The middle is empty, so the shell under it is used
/// as before. They lie under the buttons and outside `Fingers`: a press on one is over at once,
/// since the desktop takes the resize from there and no release follows.
fn grips<'a>() -> Element<'a, Message> {
    use window::Direction::{East, North, NorthEast, NorthWest, South, SouthEast, SouthWest, West};
    column![
        row![grip(NorthWest, CORNER.into(), GRIP.into()), grip(North, Fill, GRIP.into()), grip(NorthEast, CORNER.into(), GRIP.into())],
        row![grip(West, GRIP.into(), Fill), Space::new().width(Fill).height(Fill), grip(East, GRIP.into(), Fill)].height(Fill),
        row![grip(SouthWest, CORNER.into(), GRIP.into()), grip(South, Fill, GRIP.into()), grip(SouthEast, CORNER.into(), GRIP.into())],
    ].into()
}

fn grip<'a>(direction: window::Direction, width: Length, height: Length) -> Element<'a, Message> {
    use window::Direction::{East, North, NorthEast, NorthWest, South, SouthEast, SouthWest, West};
    let pointer = match direction {
        North | South => mouse::Interaction::ResizingVertically,
        East | West => mouse::Interaction::ResizingHorizontally,
        NorthEast | SouthWest => mouse::Interaction::ResizingDiagonallyUp,
        NorthWest | SouthEast => mouse::Interaction::ResizingDiagonallyDown,
    };
    Element::new(Grip { direction, pointer, width, height })
}

/// The mouse resizes the window by it. A finger cannot on Wayland, where a resize starts from a
/// mouse press only (winit's `drag_resize_window`), so its touch brings back the desktop's frame,
/// whose edges it can pull.
struct Grip { direction: window::Direction, pointer: mouse::Interaction, width: Length, height: Length }

impl Widget<Message, Theme, Renderer> for Grip {
    fn tag(&self) -> tree::Tag { tree::Tag::of::<Mouse>() }
    fn state(&self) -> tree::State { tree::State::new(Mouse::default()) }
    fn size(&self) -> Size<Length> { Size::new(self.width, self.height) }
    fn layout(&mut self, _tree: &mut Tree, _renderer: &Renderer, limits: &layout::Limits) -> layout::Node {
        layout::atomic(limits, self.width, self.height)
    }
    fn update(&mut self, tree: &mut Tree, event: &Event, layout: Layout<'_>, cursor: mouse::Cursor, _renderer: &Renderer, _clipboard: &mut dyn Clipboard, shell: &mut Shell<'_, Message>, _viewport: &Rectangle) {
        let cursor = tree.state.downcast_mut::<Mouse>().pointer(event, cursor);
        let action = match event {
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) => Action::Resize(self.direction),
            Event::Touch(touch::Event::FingerPressed { .. }) => Action::DesktopFrame,
            _ => return,
        };
        if cursor.is_over(layout.bounds()) {
            shell.capture_event();
            shell.publish(Message::WindowFrame(action));
        }
    }
    fn mouse_interaction(&self, _tree: &Tree, layout: Layout<'_>, cursor: mouse::Cursor, _viewport: &Rectangle, _renderer: &Renderer) -> mouse::Interaction {
        if cursor.is_over(layout.bounds()) { self.pointer } else { mouse::Interaction::None }
    }
    fn draw(&self, _tree: &Tree, _renderer: &mut Renderer, _theme: &Theme, _style: &renderer::Style, _layout: Layout<'_>, _cursor: mouse::Cursor, _viewport: &Rectangle) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use iced::{Point, Size, futures::{FutureExt, StreamExt}};
    use iced_core::{Event, clipboard, renderer::Headless};
    use iced_runtime::{Action as Effect, UserInterface, user_interface};

    const WINDOW: Size = Size::new(1220.0, 800.0);

    /// What a press at `at` sends, and the pointer shown there.
    fn press(element: Element<'_, Message>, at: Point) -> (Vec<Message>, mouse::Interaction) { sent(element, &[DOWN, UP], at) }

    /// What a finger's touch at `at` sends.
    fn touched(element: Element<'_, Message>, at: Point) -> Vec<Message> {
        sent(element, &[Event::Touch(touch::Event::FingerPressed { id: touch::Finger(0), position: at })], at).0
    }

    fn sent(element: Element<'_, Message>, events: &[Event], at: Point) -> (Vec<Message>, mouse::Interaction) {
        let mut renderer = iced::futures::executor::block_on(<iced::Renderer as Headless>::new(Font::DEFAULT, 16.into(), Some("tiny-skia"))).unwrap();
        let mut ui = UserInterface::build(element, WINDOW, user_interface::Cache::new(), &mut renderer);
        let mut messages = Vec::new();
        let (state, _) = ui.update(events, mouse::Cursor::Available(at), &mut renderer, &mut clipboard::Null, &mut messages);
        let user_interface::State::Updated { mouse_interaction, .. } = state else { panic!("the frame never goes out of date") };
        (messages, mouse_interaction)
    }

    /// The window effect a task starts with, if it starts with one.
    fn effect(task: Task<Message>) -> Option<window::Action> {
        let first = iced_runtime::task::into_stream(task)?.next().now_or_never()??;
        if let Effect::Window(effect) = first { Some(effect) } else { None }
    }

    #[test]
    fn the_controls_close_minimize_and_maximize_the_window() {
        let frame = State::default();
        // From the window's right edge: Close, Maximize, Minimize, then the shell.
        let sent = |from_right, y, portal| press(frame.layer(true, portal), Point::new(WINDOW.width - from_right, y)).0;
        for (y, portal) in [(20.0, true), (36.0, true), (9.0, false), (25.0, false)] {
            assert!(matches!(sent(16.0, y, portal).as_slice(), [Message::Close]));
            assert!(matches!(sent(36.0, y, portal).as_slice(), [Message::WindowFrame(Action::ToggleMaximize)]));
            assert!(matches!(sent(56.0, y, portal).as_slice(), [Message::WindowFrame(Action::Minimize)]));
            assert!(sent(76.0, y, portal).is_empty(), "the shell under the frame keeps the rest of the window");
        }
        assert!(sent(16.0, 9.0, true).is_empty() && sent(16.0, 36.0, false).is_empty(), "each shell has the controls on its own header's row");
        assert!(matches!(sent(3.0, 28.0, true).as_slice(), [Message::WindowFrame(Action::Resize(_))]), "the edge beside Close still resizes");
    }

    #[test]
    fn a_controls_label_is_shown_below_the_pointer_and_inside_the_window() {
        let close = Point::new(WINDOW.width - 16.0, 28.0);
        let label = crate::interaction_tests::label_shown(State::default().layer(true, true), WINDOW, close);
        assert_eq!(label.y, PORTAL_TOP + CONTROL + LABEL_GAP);
        assert!(label.x < close.x && close.x < label.x + label.width && label.x + label.width <= WINDOW.width);
    }

    #[test]
    fn the_frame_lies_over_an_open_dialog_and_clear_of_the_developer_rail() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = crate::Mercury::new();
            assert!(app.onboarding.open, "a first launch opens on the welcome dialog");
            let closes = matches!(press(app.view(), Point::new(WINDOW.width - 16.0, 28.0)).0.as_slice(), [Message::Close]);
            assert_eq!(closes, INTEGRATED);
            // The developer rail's first pane, clear of the controls above it.
            let _ = app.update(Message::Onboarding(crate::onboarding::Action::Close));
            let files = if INTEGRATED { Point::new(WINDOW.width - 36.0, 85.0) } else { Point::new(WINDOW.width - 23.0, 43.0) };
            assert!(matches!(press(app.view(), files).0.as_slice(), [Message::Navigate(crate::Screen::Files)]));
        });
    }

    #[test]
    fn every_edge_and_corner_resizes_the_window_in_its_direction() {
        use mouse::Interaction::{ResizingDiagonallyDown, ResizingDiagonallyUp, ResizingHorizontally, ResizingVertically};
        let frame = State::default();
        let (right, bottom) = (WINDOW.width - 2.0, WINDOW.height - 2.0);
        for (x, y, pointer, direction) in [
            (2.0, 2.0, ResizingDiagonallyDown, "NorthWest"), (600.0, 2.0, ResizingVertically, "North"), (right, 2.0, ResizingDiagonallyUp, "NorthEast"),
            (2.0, 400.0, ResizingHorizontally, "West"), (right, 400.0, ResizingHorizontally, "East"),
            (2.0, bottom, ResizingDiagonallyUp, "SouthWest"), (600.0, bottom, ResizingVertically, "South"), (right, bottom, ResizingDiagonallyDown, "SouthEast"),
        ] {
            let (sent, shown) = press(frame.layer(false, true), Point::new(x, y));
            let [Message::WindowFrame(Action::Resize(pulled))] = sent.as_slice() else { panic!("no grip at {x},{y}") };
            assert_eq!(format!("{pulled:?}"), direction);
            assert_eq!(shown, pointer, "{direction}");
            // Each grip names itself to the desktop.
            let dragged = effect(State::default().update(Some(window::Id::unique()), Action::Resize(*pulled)));
            assert!(matches!(dragged, Some(window::Action::DragResize(_, towards)) if format!("{towards:?}") == direction));
            assert!(matches!(touched(frame.layer(false, true), Point::new(x, y)).as_slice(), [Message::WindowFrame(Action::DesktopFrame)]), "a finger gets the desktop's edges");
        }
        let (sent, shown) = press(frame.layer(false, true), Point::new(600.0, 400.0));
        assert!(sent.is_empty() && shown == mouse::Interaction::None, "the grips leave the middle of the window alone");
        assert!(touched(frame.layer(false, true), Point::new(600.0, 400.0)).is_empty());
    }

    #[test]
    fn a_maximized_window_has_no_grips_and_offers_to_restore() {
        let main = window::Id::unique();
        let mut frame = State::default();
        assert!(effect(frame.update(Some(main), Action::Maximized(true))).is_none());
        let (sent, shown) = press(frame.layer(true, true), Point::new(2.0, 400.0));
        assert!(sent.is_empty() && shown == mouse::Interaction::None);
        assert!(matches!(press(frame.layer(true, true), Point::new(WINDOW.width - 36.0, 28.0)).0.as_slice(), [Message::WindowFrame(Action::ToggleMaximize)]));
        let _ = frame.update(Some(main), Action::Maximized(false));
        assert!(!press(frame.layer(true, true), Point::new(2.0, 400.0)).0.is_empty(), "restored, it can be resized again");
    }

    #[test]
    fn the_controls_act_on_the_main_window() {
        let main = window::Id::unique();
        let mut frame = State::default();
        assert!(matches!(effect(frame.update(Some(main), Action::Minimize)), Some(window::Action::Minimize(id, true)) if id == main));
        assert!(matches!(effect(frame.update(Some(main), Action::ToggleMaximize)), Some(window::Action::ToggleMaximize(id)) if id == main));
        assert!(effect(frame.update(None, Action::Minimize)).is_none(), "nothing to act on before the window opens");
    }

    #[test]
    fn a_resize_of_the_main_window_asks_whether_it_is_now_maximized() {
        let main = window::Id::unique();
        let mut frame = State::default();
        assert!(effect(frame.update(Some(main), Action::Resized(window::Id::unique()))).is_none(), "another window's size is its own");
        let mut asked = iced_runtime::task::into_stream(frame.update(Some(main), Action::Resized(main))).unwrap();
        let Some(Some(Effect::Window(window::Action::GetMaximized(id, answer)))) = asked.next().now_or_never() else { panic!("the window is not asked") };
        assert_eq!(id, main);
        answer.send(true).unwrap();
        let answered = iced::futures::executor::block_on(asked.next());
        assert!(matches!(answered, Some(Effect::Output(Message::WindowFrame(Action::Maximized(true))))));
    }

    /// What a drag area sends for `steps`, each with the pointer at its point. The area's left
    /// half is empty and its right half a button.
    fn pulled(steps: &[(Event, Point)]) -> Vec<Message> {
        batched(&steps.iter().map(|(step, at)| (std::slice::from_ref(step), *at)).collect::<Vec<_>>())
    }

    /// The same for updates of several events each, as the window hands over the ones that
    /// queued up: all of an update's events see the pointer where its last one left it.
    fn batched(updates: &[(&[Event], Point)]) -> Vec<Message> {
        let content = row![Space::new().width(Fill).height(Fill), button(Space::new().width(Fill).height(Fill)).on_press(Message::Close)];
        updated(Element::new(DragArea(content.into())), updates)
    }

    /// What `element` sends over `updates`, each with the pointer at its point.
    fn updated(element: Element<'_, Message>, updates: &[(&[Event], Point)]) -> Vec<Message> {
        let mut renderer = iced::futures::executor::block_on(<iced::Renderer as Headless>::new(Font::DEFAULT, 16.into(), Some("tiny-skia"))).unwrap();
        let mut ui = UserInterface::build(element, WINDOW, user_interface::Cache::new(), &mut renderer);
        let mut messages = Vec::new();
        for (events, at) in updates {
            // As the window does, which has no pointer once it has left.
            let cursor = if events.last() == Some(&Event::Mouse(mouse::Event::CursorLeft)) { mouse::Cursor::Unavailable } else { mouse::Cursor::Available(*at) };
            let _ = ui.update(events, cursor, &mut renderer, &mut clipboard::Null, &mut messages);
        }
        messages
    }
    const DOWN: Event = Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left));
    const UP: Event = Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left));
    fn to(position: Point) -> (Event, Point) { (Event::Mouse(mouse::Event::CursorMoved { position }), position) }

    #[test]
    fn a_double_click_on_one_spot_of_a_drag_area_maximizes_the_window() {
        let spot = Point::new(200.0, 20.0);
        assert!(pulled(&[(DOWN, spot), (UP, spot)]).is_empty(), "one click does nothing");
        assert!(matches!(pulled(&[(DOWN, spot), (UP, spot), (DOWN, spot)]).as_slice(), [Message::WindowFrame(Action::ToggleMaximize)]));
        let elsewhere = Point::new(520.0, 400.0);
        assert!(pulled(&[(DOWN, spot), (UP, spot), (DOWN, elsewhere), (UP, elsewhere)]).is_empty(), "quick clicks on two spots are two clicks");
        let third = pulled(&[(DOWN, spot), (UP, spot), (DOWN, spot), (UP, spot), (DOWN, spot), (UP, spot)]);
        assert_eq!(third.len(), 1, "a third click starts over");
    }

    #[test]
    fn a_pull_on_a_drag_area_moves_the_window_and_is_no_click() {
        let (spot, away) = (Point::new(200.0, 20.0), Point::new(230.0, 24.0));
        assert!(matches!(pulled(&[(DOWN, spot), to(away)]).as_slice(), [Message::DragWindow]));
        assert!(matches!(pulled(&[(DOWN, spot), to(away), to(Point::new(260.0, 30.0))]).as_slice(), [Message::DragWindow]), "the desktop moves it from there");
        // The desktop moves the window under the pointer, which is then on the same spot of it.
        assert!(matches!(pulled(&[(DOWN, spot), to(away), (UP, spot), (DOWN, spot), (UP, spot)]).as_slice(), [Message::DragWindow]), "a press after a pull is a first click");
        assert!(matches!(pulled(&[(DOWN, spot), (Event::Mouse(mouse::Event::CursorLeft), spot)]).as_slice(), [Message::DragWindow]), "pulled out of the window");
        assert!(pulled(&[(DOWN, spot), (UP, spot), to(away)]).is_empty(), "the pointer moves freely once the button is up");
        assert!(pulled(&[to(spot), to(away)]).is_empty());
    }

    #[test]
    fn a_finger_double_taps_a_drag_area_as_the_mouse_does_and_pulls_for_the_desktops_title_bar() {
        let finger = touch::Finger(0);
        let down = |position| (Event::Touch(touch::Event::FingerPressed { id: finger, position }), position);
        let moved = |position| (Event::Touch(touch::Event::FingerMoved { id: finger, position }), position);
        let up = |position| (Event::Touch(touch::Event::FingerLifted { id: finger, position }), position);
        let lost = |position| (Event::Touch(touch::Event::FingerLost { id: finger, position }), position);
        let (spot, away, on_button) = (Point::new(200.0, 20.0), Point::new(230.0, 24.0), Point::new(900.0, 20.0));
        assert!(pulled(&[down(spot), up(spot)]).is_empty(), "one tap does nothing");
        assert!(matches!(pulled(&[down(spot), up(spot), down(spot)]).as_slice(), [Message::WindowFrame(Action::ToggleMaximize)]));
        assert!(matches!(pulled(&[down(spot), moved(away), moved(on_button)]).as_slice(), [Message::WindowFrame(Action::DesktopFrame)]));
        assert!(pulled(&[down(spot), up(spot), moved(away)]).is_empty() && pulled(&[down(spot), lost(spot), moved(away)]).is_empty(), "a lifted finger pulls nothing");
        assert!(pulled(&[down(spot), lost(spot), down(spot), up(spot)]).is_empty(), "a touch the desktop took away was no tap");
        assert!(matches!(pulled(&[down(on_button), up(on_button), moved(spot)]).as_slice(), [Message::Close]), "a tap on a button in it is the button's");
    }

    #[test]
    fn a_drag_areas_press_stays_with_the_finger_that_made_it() {
        let step = |event: fn(touch::Finger, Point) -> touch::Event, finger, position| (Event::Touch(event(touch::Finger(finger), position)), position);
        let down = |finger, position| step(|id, position| touch::Event::FingerPressed { id, position }, finger, position);
        let moved = |finger, position| step(|id, position| touch::Event::FingerMoved { id, position }, finger, position);
        let up = |finger, position| step(|id, position| touch::Event::FingerLifted { id, position }, finger, position);
        let lost = |finger, position| step(|id, position| touch::Event::FingerLost { id, position }, finger, position);
        let (spot, away, on_button) = (Point::new(200.0, 20.0), Point::new(230.0, 24.0), Point::new(900.0, 20.0));
        let pulls = |sent: Vec<Message>| matches!(sent.as_slice(), [Message::WindowFrame(Action::DesktopFrame)]);
        // One finger rests on the area while another uses the button in it.
        assert!(pulled(&[down(0, spot), down(1, on_button), moved(1, Point::new(900.0, 60.0))]).is_empty(), "the other finger's move pulls nothing");
        assert!(pulls(pulled(&[down(0, spot), down(1, on_button), moved(1, Point::new(900.0, 60.0)), moved(0, away)])));
        assert!(matches!(pulled(&[down(0, spot), down(1, on_button), up(1, on_button), moved(0, away)]).as_slice(), [Message::Close, Message::WindowFrame(Action::DesktopFrame)]));
        assert!(pulls(pulled(&[down(0, spot), down(1, on_button), lost(1, on_button), moved(0, away)])));
        // A second finger on the area itself.
        assert!(pulled(&[down(0, spot), down(1, spot)]).is_empty(), "two fingers on one spot are no double tap");
        assert!(pulls(pulled(&[down(0, spot), down(1, away), up(1, away), moved(0, Point::new(260.0, 30.0))])));
        assert!(matches!(pulled(&[(DOWN, spot), moved(0, away), to(away)]).as_slice(), [Message::DragWindow]), "the mouse's press is the mouse's to pull");
    }

    #[test]
    fn a_finger_is_where_its_own_event_says_when_several_arrive_at_once() {
        let pressed = |finger, position| Event::Touch(touch::Event::FingerPressed { id: touch::Finger(finger), position });
        let moved = |finger, position| Event::Touch(touch::Event::FingerMoved { id: touch::Finger(finger), position });
        let lifted = |finger, position| Event::Touch(touch::Event::FingerLifted { id: touch::Finger(finger), position });
        let (spot, away, elsewhere) = (Point::new(200.0, 20.0), Point::new(230.0, 24.0), Point::new(520.0, 400.0));
        let asks_for_the_desktops = |sent: Vec<Message>| matches!(sent.as_slice(), [Message::WindowFrame(Action::DesktopFrame)]);
        assert!(asks_for_the_desktops(batched(&[(&[pressed(0, spot), moved(0, away)], away)])), "the press was on its spot, not where the pull went");
        let rests = batched(&[(&[pressed(0, spot)], spot), (&[moved(0, Point::new(spot.x + 1.0, spot.y)), pressed(1, elsewhere)], elsewhere)]);
        assert!(rests.is_empty(), "a resting finger is not where another one comes down");
        let taps = [pressed(0, spot), lifted(0, spot), pressed(0, spot), lifted(0, spot)];
        assert!(matches!(batched(&[(&taps, elsewhere)]).as_slice(), [Message::WindowFrame(Action::ToggleMaximize)]), "a double tap, wherever the pointer is");
        assert!(batched(&[(&[pressed(0, Point::new(200.0, WINDOW.height + 10.0))], spot)]).is_empty(), "a press off the area is not the area's");
        // The frame's grips, at the window's right edge.
        let (edge, inside) = (Point::new(WINDOW.width - 2.0, 400.0), Point::new(600.0, 400.0));
        let layer = || State::default().layer(false, true);
        assert!(asks_for_the_desktops(sent(layer(), &[pressed(0, edge), moved(0, inside)], inside).0), "pressed on the edge and pulled in");
        assert!(sent(layer(), &[pressed(0, inside), moved(0, edge)], edge).0.is_empty(), "pressed inside and pulled to the edge");
        assert!(sent(layer(), &[DOWN, UP], Point::new(600.0, 400.0)).0.is_empty() && matches!(sent(layer(), &[DOWN], edge).0.as_slice(), [Message::WindowFrame(Action::Resize(_))]), "the mouse is where the pointer is");
        // The frame's buttons: Close, and the shell beside Minimize.
        let (close, beside) = (Point::new(WINDOW.width - 16.0, 28.0), Point::new(WINDOW.width - 74.0, 28.0));
        assert!(sent(layer(), &[pressed(0, beside), moved(0, close), lifted(0, close)], close).0.is_empty(), "a swipe that ends on Close is no press of it");
        assert!(matches!(sent(layer(), &[pressed(0, close), lifted(0, close)], inside).0.as_slice(), [Message::Close]), "a tap on Close is one, wherever the pointer is");
        // The button in a drag area, which is the area's right half.
        let (beside, on_button) = (Point::new(595.0, 20.0), Point::new(635.0, 20.0));
        assert!(asks_for_the_desktops(batched(&[(&[pressed(0, beside), moved(0, on_button)], on_button)])), "a pull across the button began beside it");
        assert!(matches!(batched(&[(&[pressed(0, on_button), lifted(0, on_button)], beside)]).as_slice(), [Message::Close]), "a tap on the button is the button's");
    }

    #[test]
    fn a_press_on_the_frame_stays_with_the_finger_that_made_it() {
        let pressed = |finger, position| Event::Touch(touch::Event::FingerPressed { id: touch::Finger(finger), position });
        let moved = |finger, position| Event::Touch(touch::Event::FingerMoved { id: touch::Finger(finger), position });
        let lifted = |finger, position| Event::Touch(touch::Event::FingerLifted { id: touch::Finger(finger), position });
        let lost = |finger, position| Event::Touch(touch::Event::FingerLost { id: touch::Finger(finger), position });
        let (close, maximize, inside) = (Point::new(WINDOW.width - 16.0, 28.0), Point::new(WINDOW.width - 36.0, 28.0), Point::new(600.0, 400.0));
        let sent = |events: &[Event]| sent(State::default().layer(true, true), events, close).0;
        // One finger holds Close while another swipes onto it from the middle of the window.
        let swipe = [pressed(0, close), pressed(1, inside), moved(1, close), lifted(1, close)];
        assert!(sent(&swipe).is_empty(), "the other finger's lift is no press of Close");
        assert!(matches!(sent(&[swipe.as_slice(), &[lifted(0, close)]].concat()).as_slice(), [Message::Close]), "the first finger's still is");
        assert!(matches!(sent(&[pressed(0, close), pressed(1, inside), lost(1, inside), lifted(0, close)]).as_slice(), [Message::Close]), "the other finger's lost touch takes nothing from it");
        // The frame is the next finger's once the press is over, and was never a finger's that pressed nothing of it.
        let then_close = |over: Event| sent(&[pressed(0, maximize), over, pressed(1, close), lifted(1, close)]);
        assert!(matches!(then_close(lifted(0, maximize)).as_slice(), [Message::WindowFrame(Action::ToggleMaximize), Message::Close]));
        assert!(matches!(then_close(lost(0, maximize)).as_slice(), [Message::Close]));
        assert!(matches!(sent(&[pressed(1, inside), pressed(0, close), lifted(0, close)]).as_slice(), [Message::Close]), "a finger resting on the shell holds nothing of the frame");
    }

    #[test]
    fn a_press_on_the_frame_is_the_mouses_or_a_fingers_and_not_both() {
        let pressed = |position| Event::Touch(touch::Event::FingerPressed { id: touch::Finger(0), position });
        let moved = |position| Event::Touch(touch::Event::FingerMoved { id: touch::Finger(0), position });
        let lifted = |position| Event::Touch(touch::Event::FingerLifted { id: touch::Finger(0), position });
        let (close, maximize, inside) = (Point::new(WINDOW.width - 16.0, 28.0), Point::new(WINDOW.width - 36.0, 28.0), Point::new(600.0, 400.0));
        // Each step is an update of its own, with the mouse's pointer where the step has it.
        let sent = |steps: &[(Event, Point)]| updated(State::default().layer(true, true), &steps.iter().map(|(step, at)| (std::slice::from_ref(step), *at)).collect::<Vec<_>>());
        // The mouse holds Close while a finger swipes onto it from the shell.
        let swipe = [(DOWN, close), (pressed(inside), close), (moved(close), close), (lifted(close), close)];
        assert!(sent(&swipe).is_empty(), "the finger's lift is no press of Close");
        assert!(matches!(sent(&[swipe.as_slice(), &[(UP, close)]].concat()).as_slice(), [Message::Close]), "the mouse's still is");
        // The mouse is held on the shell while a finger presses Close and slides off it.
        let slide = [(DOWN, inside), (pressed(close), inside), (moved(inside), inside), to(close), (UP, close)];
        assert!(sent(&slide).is_empty(), "the mouse's release is no press of Close");
        assert!(sent(&[slide.as_slice(), &[(lifted(inside), close)]].concat()).is_empty());
        // The frame is the other's once the press is over, and was never the mouse's that pressed nothing of it.
        let click_then_tap = [(DOWN, maximize), (UP, maximize), (pressed(close), maximize), (lifted(close), maximize)];
        assert!(matches!(sent(&click_then_tap).as_slice(), [Message::WindowFrame(Action::ToggleMaximize), Message::Close]));
        let tap_then_click = [(pressed(maximize), close), (lifted(maximize), close), (DOWN, close), (UP, close)];
        assert!(matches!(sent(&tap_then_click).as_slice(), [Message::WindowFrame(Action::ToggleMaximize), Message::Close]));
        assert!(matches!(sent(&[(DOWN, inside), (pressed(close), inside), (lifted(close), inside)]).as_slice(), [Message::Close]), "a mouse held on the shell holds nothing of the frame");
        // Another of the mouse's buttons neither takes the frame nor gives it up.
        let (other_down, other_up) = (Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Right)), Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Right)));
        let between = [(DOWN, close), (other_down, close), (other_up, close), (pressed(inside), close), (moved(close), close), (lifted(close), close)];
        assert!(sent(&between).is_empty());
        // The desktop takes a resize over from the press on a grip, and its release never comes.
        let edge = Point::new(2.0, 400.0);
        let resized = sent(&[(DOWN, edge), (Event::Mouse(mouse::Event::CursorLeft), edge), (pressed(close), edge), (lifted(close), edge)]);
        assert!(matches!(resized.as_slice(), [Message::WindowFrame(Action::Resize(_)), Message::Close]), "a grip holds nothing of the buttons");
        let touched = sent(&[(pressed(edge), inside), (DOWN, close), (UP, close)]);
        assert!(matches!(touched.as_slice(), [Message::WindowFrame(Action::DesktopFrame), Message::Close]), "nor does a finger still down on one");
    }

    #[test]
    fn the_mouse_is_where_it_last_moved_to_whatever_a_finger_does_meanwhile() {
        let moved = |position| Event::Touch(touch::Event::FingerMoved { id: touch::Finger(0), position });
        let (close, maximize, inside, edge) = (Point::new(WINDOW.width - 16.0, 28.0), Point::new(WINDOW.width - 36.0, 28.0), Point::new(600.0, 400.0), Point::new(2.0, 400.0));
        let sent = |updates: &[(&[Event], Point)]| updated(State::default().layer(true, true), updates);
        let maximizes = |sent: Vec<Message>| matches!(sent.as_slice(), [Message::WindowFrame(Action::ToggleMaximize)]);
        // One update, which shows the pointer where the finger left it.
        assert!(maximizes(sent(&[(&[to(maximize).0, DOWN, UP, moved(close)], close)])), "a click on Maximize, with a finger moving over Close");
        assert!(matches!(sent(&[(&[to(edge).0, DOWN, moved(inside)], inside)]).as_slice(), [Message::WindowFrame(Action::Resize(_))]), "a press on a grip");
        assert!(sent(&[(&[to(inside).0, DOWN, UP, moved(edge), moved(close)], close)]).is_empty(), "a click on the shell");
        // The window's pointer stays where a finger was until the mouse moves again.
        assert!(maximizes(sent(&[(&[to(maximize).0], maximize), (&[moved(close)], close), (&[DOWN, UP], close)])));
        // A mouse that left the window is where the window's pointer next has it.
        let back = sent(&[(&[to(maximize).0, Event::Mouse(mouse::Event::CursorLeft)], maximize), (&[DOWN, UP], close)]);
        assert!(matches!(back.as_slice(), [Message::Close]));
        // The window is maximized, or restored, under a mouse that stays on the button it clicked.
        let mut maximized = State::default();
        let _ = maximized.update(Some(window::Id::unique()), Action::Maximized(true));
        for (from, into) in [(State::default(), &maximized), (State { maximized: true, ..Default::default() }, &State::default())] {
            let mut renderer = iced::futures::executor::block_on(<iced::Renderer as Headless>::new(Font::DEFAULT, 16.into(), Some("tiny-skia"))).unwrap();
            let mut messages = Vec::new();
            let mut ui = UserInterface::build(from.layer(true, true), WINDOW, user_interface::Cache::new(), &mut renderer);
            let _ = ui.update(&[to(maximize).0], mouse::Cursor::Available(maximize), &mut renderer, &mut clipboard::Null, &mut messages);
            let mut ui = UserInterface::build(into.layer(true, true), WINDOW, ui.into_cache(), &mut renderer);
            let _ = ui.update(&[DOWN, UP, moved(close)], mouse::Cursor::Available(close), &mut renderer, &mut clipboard::Null, &mut messages);
            assert!(maximizes(messages), "the next view's buttons know where the mouse is");
        }
    }

    #[test]
    fn the_frames_buttons_are_themselves_to_the_rest_of_the_window() {
        let close = Point::new(WINDOW.width - 16.0, 28.0);
        let texts = crate::interaction_tests::element_texts(State::default().layer(true, true));
        assert!(texts.contains(&'\u{eab8}'.to_string()), "what the window looks up in its widgets is found in it");
        assert_eq!(press(State::default().layer(true, true), close).1, mouse::Interaction::Pointer, "the pointer over a button is the button's");
        // A view in which a button takes the place of something else in the last one.
        let held = |content: Element<'static, Message>| -> Element<'static, Message> { Element::new(Fingers(content)) };
        let mut renderer = iced::futures::executor::block_on(<iced::Renderer as Headless>::new(Font::DEFAULT, 16.into(), Some("tiny-skia"))).unwrap();
        let before = UserInterface::build(held(Space::new().width(Fill).height(Fill).into()), WINDOW, user_interface::Cache::new(), &mut renderer).into_cache();
        let mut ui = UserInterface::build(held(button(text("Close")).width(Fill).height(Fill).on_press(Message::Close).into()), WINDOW, before, &mut renderer);
        let mut messages = Vec::new();
        let _ = ui.update(&[DOWN, UP], mouse::Cursor::Available(close), &mut renderer, &mut clipboard::Null, &mut messages);
        assert!(matches!(messages.as_slice(), [Message::Close]));
        // Close under the pointer is filled, in its corner clear of the glyph.
        let mut ui = UserInterface::build(State::default().layer(true, true), WINDOW, user_interface::Cache::new(), &mut renderer);
        let redraw = Event::Window(window::Event::RedrawRequested(Instant::now()));
        let _ = ui.update(&[redraw], mouse::Cursor::Available(close), &mut renderer, &mut clipboard::Null, &mut messages);
        ui.draw(&mut renderer, &Theme::Dark, &renderer::Style { text_color: iced::Color::WHITE }, mouse::Cursor::Available(close));
        let pixels = renderer.screenshot(Size::new(WINDOW.width as u32, WINDOW.height as u32), 1.0, iced::Color::BLACK);
        let pixel = |x: usize, y: usize| pixels[(y * WINDOW.width as usize + x) * 4..][..3].to_vec();
        assert_ne!(pixel(WINDOW.width as usize - 23, 21), [0, 0, 0]);
        assert_eq!(pixel(600, 400), [0, 0, 0], "the frame draws nothing over the shell");
    }

    #[test]
    fn the_desktops_title_bar_takes_the_frames_place_once() {
        let main = window::Id::unique();
        let mut frame = State::default();
        assert!(effect(frame.update(None, Action::DesktopFrame)).is_none() && !frame.desktop, "nothing to act on before the window opens");
        assert!(matches!(effect(frame.update(Some(main), Action::DesktopFrame)), Some(window::Action::ToggleDecorations(id)) if id == main));
        assert!(effect(frame.update(Some(main), Action::DesktopFrame)).is_none(), "asked again, the desktop would take it away");
        let sent = |at| press(frame.layer(true, true), at).0;
        assert!(sent(Point::new(WINDOW.width - 16.0, 28.0)).is_empty() && sent(Point::new(2.0, 400.0)).is_empty(), "the buttons and the edges are the desktop's now");
    }

    #[test]
    fn a_drag_area_leaves_its_contents_presses_to_them() {
        let (on_button, off_area) = (Point::new(900.0, 20.0), Point::new(200.0, WINDOW.height + 10.0));
        let twice = pulled(&[(DOWN, on_button), (UP, on_button), (DOWN, on_button), (UP, on_button)]);
        assert!(matches!(twice.as_slice(), [Message::Close, Message::Close]), "a double click on a button is two presses of it");
        assert!(pulled(&[(DOWN, on_button), to(Point::new(200.0, 20.0))]).is_empty(), "a press the button took pulls nothing");
        assert!(pulled(&[(DOWN, off_area), (UP, off_area), (DOWN, off_area)]).is_empty());
    }

    #[test]
    fn a_drag_area_is_its_content_to_the_rest_of_the_window() {
        let area = |content: Element<'static, Message>| -> Element<'static, Message> { Element::new(DragArea(content)) };
        let close = || button(text("Close")).width(Fill).height(Fill).on_press(Message::Close).into();
        let over = Point::new(200.0, 20.0);
        assert_eq!(press(area(close()), over).1, mouse::Interaction::Pointer, "the pointer over a button in it is the button's");
        assert_eq!(crate::interaction_tests::element_texts(area(close())), ["Close"], "what the window looks up in its widgets is found in it");
        // A view whose area holds something other than the last view's did.
        let mut renderer = iced::futures::executor::block_on(<iced::Renderer as Headless>::new(Font::DEFAULT, 16.into(), Some("tiny-skia"))).unwrap();
        let before = UserInterface::build(area(Space::new().width(Fill).height(Fill).into()), WINDOW, user_interface::Cache::new(), &mut renderer).into_cache();
        let mut ui = UserInterface::build(area(close()), WINDOW, before, &mut renderer);
        let mut messages = Vec::new();
        let _ = ui.update(&[DOWN, UP], mouse::Cursor::Available(over), &mut renderer, &mut clipboard::Null, &mut messages);
        assert!(matches!(messages.as_slice(), [Message::Close]));
    }

    #[test]
    fn a_second_click_counts_only_soon_after_the_first_and_on_its_spot() {
        let (spot, start) = (Point::new(200.0, 20.0), Instant::now());
        let second = |at, after| {
            let mut presses = Presses::default();
            assert!(presses.press(None, spot, start).is_none());
            presses.release(None);
            presses.press(None, at, start + after).is_some()
        };
        assert!(second(spot, DOUBLE_CLICK) && !second(spot, DOUBLE_CLICK + Duration::from_millis(1)), "two slow clicks are two clicks");
        let soon = Duration::from_millis(100);
        assert!(second(Point::new(spot.x + CLICK_SLACK, spot.y), soon) && !second(Point::new(spot.x + CLICK_SLACK + 0.5, spot.y), soon));
        assert!(!second(Point::new(spot.x + 300.0, spot.y), DOUBLE_CLICK + Duration::from_millis(1)));
        let mut unreleased = Presses::default();
        assert!(unreleased.press(None, spot, start).is_none() && unreleased.press(None, spot, start + soon).is_some(), "a press whose release never came holds no later one back");
    }

    #[test]
    fn a_held_press_pulls_the_window_once_the_pointer_leaves_its_spot() {
        let spot = Point::new(200.0, 20.0);
        let mut presses = Presses::default();
        let _ = presses.press(None, spot, Instant::now());
        assert!(!presses.pointer(None, Some(Point::new(spot.x, spot.y - CLICK_SLACK))), "a hand is never quite still");
        assert!(presses.pointer(None, Some(Point::new(spot.x, spot.y - CLICK_SLACK - 0.5))));
        assert!(!presses.pointer(None, None) && presses.clicked.is_none());
    }

    #[test]
    fn a_drag_area_is_the_title_bar_only_where_the_window_has_its_own_frame() {
        let spot = Point::new(200.0, 20.0);
        let (sent, _) = press(drag_area(Space::new().width(Fill).height(Fill)), spot);
        if INTEGRATED { assert!(sent.is_empty()); } else { assert!(matches!(sent.as_slice(), [Message::DragWindow]), "elsewhere a press moves the window, as before"); }
    }
}
