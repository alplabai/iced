//! Integration tests for the [`UserInterface`].
use std::cell::Cell;
use std::rc::Rc;

use iced_runtime::core;
use iced_runtime::core::layout;
use iced_runtime::core::overlay;
use iced_runtime::core::renderer;
use iced_runtime::core::shell;
use iced_runtime::core::time::Instant;
use iced_runtime::core::widget;
use iced_runtime::core::widget::operation;
use iced_runtime::core::window;
use iced_runtime::core::{Event, Length, Point, Rectangle, Shell, Size, Widget};
use iced_runtime::user_interface::{Cache, State, UserInterface};

type Renderer = ();

struct Root {
    overlay_visible: bool,
}

impl Widget<(), core::Theme, Renderer> for Root {
    fn size(&self) -> Size<Length> {
        Size::new(Length::Shrink, Length::Shrink)
    }

    fn layout(&mut self, tree: &mut widget::Tree, _renderer: &Renderer, _limits: &layout::Limits) {
        tree.size = Size::ZERO;
    }

    fn draw(
        &self,
        _tree: &widget::Tree,
        _renderer: &mut Renderer,
        _theme: &core::Theme,
        _style: &renderer::Style,
        _layout: layout::Layout,
        _cursor: core::mouse::Cursor,
        _viewport: &Rectangle,
    ) {
    }

    fn update(
        &mut self,
        _tree: &mut widget::Tree,
        event: &Event,
        _layout: layout::Layout,
        _cursor: core::mouse::Cursor,
        _renderer: &Renderer,
        shell: &mut Shell<'_, ()>,
        _viewport: &Rectangle,
    ) {
        if matches!(event, Event::Mouse(core::mouse::Event::ButtonReleased(_))) {
            shell.publish(());
        }
    }

    fn overlay<'a>(
        &'a mut self,
        _tree: &'a mut widget::Tree,
        _layout: layout::Layout,
        _renderer: &Renderer,
        _viewport: &Rectangle,
        _translation: core::Vector,
        _window: core::Size,
    ) -> Vec<overlay::Element<'a, (), core::Theme, Renderer>> {
        if self.overlay_visible {
            vec![overlay::Element::new(Box::new(HidingOverlay {
                overlay_visible: &mut self.overlay_visible,
            }))]
        } else {
            Vec::new()
        }
    }
}

impl widget::Meta for Root {}

struct HidingOverlay<'a> {
    overlay_visible: &'a mut bool,
}

impl<'a> overlay::Overlay<(), core::Theme, Renderer> for HidingOverlay<'a> {
    fn draw(
        &self,
        _renderer: &mut Renderer,
        _theme: &core::Theme,
        _style: &renderer::Style,
        _cursor: core::mouse::Cursor,
    ) {
    }

    fn update(
        &mut self,
        event: &Event,
        _cursor: core::mouse::Cursor,
        _renderer: &Renderer,
        shell: &mut Shell<'_, ()>,
    ) {
        if matches!(event, Event::Mouse(core::mouse::Event::ButtonPressed(_))) {
            *self.overlay_visible = false;
            shell.invalidate_layout();
        }
    }
}

#[test]
fn events_after_an_overlay_disappears_reach_the_base_widget() {
    let mut renderer = ();

    let mut user_interface = UserInterface::build(
        Root {
            overlay_visible: true,
        },
        window::Settings::default().size,
        Cache::default(),
        &mut renderer,
    );

    let mut messages = shell::Bus::new();

    let events = [
        Event::Mouse(core::mouse::Event::ButtonPressed(core::mouse::Button::Left)),
        Event::Mouse(core::mouse::Event::ButtonReleased(
            core::mouse::Button::Left,
        )),
    ];

    let (_state, statuses) = user_interface.update(
        &window::Headless,
        &shell::Waker::noop(),
        &events,
        core::mouse::Cursor::Unavailable,
        &mut renderer,
        &mut messages,
    );

    assert_eq!(statuses.len(), 2);
    assert_eq!(messages.len(), 1);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OverlayMessage {
    Top,
    Bottom,
    Nested,
}

struct MultiOverlayRoot;

impl widget::Widget<OverlayMessage, core::Theme, Renderer> for MultiOverlayRoot {
    fn size(&self) -> Size<Length> {
        Size::new(Length::Fill, Length::Fill)
    }

    fn layout(&mut self, tree: &mut widget::Tree, _renderer: &Renderer, _limits: &layout::Limits) {
        tree.size = Size::new(100.0, 100.0);
    }

    fn draw(
        &self,
        _tree: &widget::Tree,
        _renderer: &mut Renderer,
        _theme: &core::Theme,
        _style: &renderer::Style,
        _layout: layout::Layout,
        _cursor: core::mouse::Cursor,
        _viewport: &Rectangle,
    ) {
    }

    fn update(
        &mut self,
        _tree: &mut widget::Tree,
        _event: &Event,
        _layout: layout::Layout,
        _cursor: core::mouse::Cursor,
        _renderer: &Renderer,
        _shell: &mut Shell<'_, OverlayMessage>,
        _viewport: &Rectangle,
    ) {
    }

    fn overlay<'a>(
        &'a mut self,
        _tree: &'a mut widget::Tree,
        _layout: layout::Layout,
        _renderer: &Renderer,
        _viewport: &Rectangle,
        _translation: core::Vector,
        _window: core::Size,
    ) -> Vec<overlay::Element<'a, OverlayMessage, core::Theme, Renderer>> {
        vec![
            overlay::Element::new(Box::new(TopOverlay)),
            overlay::Element::new(Box::new(BottomOverlay)),
        ]
    }
}

impl widget::Meta for MultiOverlayRoot {}

/// The topmost overlay, covering `(60..80, 0..20)`.
struct TopOverlay;

impl TopOverlay {
    const BOUNDS: Rectangle = Rectangle::new(core::Point::new(60.0, 0.0), Size::new(20.0, 20.0));
}

impl overlay::Overlay<OverlayMessage, core::Theme, Renderer> for TopOverlay {
    fn draw(
        &self,
        _renderer: &mut Renderer,
        _theme: &core::Theme,
        _style: &renderer::Style,
        _cursor: core::mouse::Cursor,
    ) {
    }

    fn update(
        &mut self,
        event: &Event,
        cursor: core::mouse::Cursor,
        _renderer: &Renderer,
        shell: &mut Shell<'_, OverlayMessage>,
    ) {
        if matches!(event, Event::Mouse(core::mouse::Event::ButtonPressed(_)))
            && cursor.position_over(Self::BOUNDS).is_some()
        {
            shell.publish(OverlayMessage::Top);
            shell.capture_event();
        }
    }

    fn index(&self) -> f32 {
        1.0
    }
}

/// The bottom overlay, covering `(0..40, 0..40)`, with a nested overlay
/// covering `(0..20, 0..20)`.
struct BottomOverlay;

impl BottomOverlay {
    const BOUNDS: Rectangle = Rectangle::new(core::Point::ORIGIN, Size::new(40.0, 40.0));
}

impl overlay::Overlay<OverlayMessage, core::Theme, Renderer> for BottomOverlay {
    fn draw(
        &self,
        _renderer: &mut Renderer,
        _theme: &core::Theme,
        _style: &renderer::Style,
        _cursor: core::mouse::Cursor,
    ) {
    }

    fn update(
        &mut self,
        event: &Event,
        cursor: core::mouse::Cursor,
        _renderer: &Renderer,
        shell: &mut Shell<'_, OverlayMessage>,
    ) {
        if matches!(event, Event::Mouse(core::mouse::Event::ButtonPressed(_)))
            && cursor.position_over(Self::BOUNDS).is_some()
        {
            shell.publish(OverlayMessage::Bottom);
            shell.capture_event();
        }
    }

    fn index(&self) -> f32 {
        0.5
    }

    fn overlay<'b>(
        &'b mut self,
        _renderer: &Renderer,
    ) -> Vec<overlay::Element<'b, OverlayMessage, core::Theme, Renderer>> {
        vec![overlay::Element::new(Box::new(NestedOverlay))]
    }
}

/// The nested overlay of [`BottomOverlay`], covering `(0..20, 0..20)`.
struct NestedOverlay;

impl NestedOverlay {
    const BOUNDS: Rectangle = Rectangle::new(core::Point::ORIGIN, Size::new(20.0, 20.0));
}

impl overlay::Overlay<OverlayMessage, core::Theme, Renderer> for NestedOverlay {
    fn draw(
        &self,
        _renderer: &mut Renderer,
        _theme: &core::Theme,
        _style: &renderer::Style,
        _cursor: core::mouse::Cursor,
    ) {
    }

    fn update(
        &mut self,
        event: &Event,
        cursor: core::mouse::Cursor,
        _renderer: &Renderer,
        shell: &mut Shell<'_, OverlayMessage>,
    ) {
        if matches!(event, Event::Mouse(core::mouse::Event::ButtonPressed(_)))
            && cursor.position_over(Self::BOUNDS).is_some()
        {
            shell.publish(OverlayMessage::Nested);
            shell.capture_event();
        }
    }
}

#[test]
fn multiple_overlays_are_handled_by_index_order_and_nested_overlays_capture_events() {
    let mut renderer = ();

    let mut user_interface = UserInterface::build(
        MultiOverlayRoot,
        Size::new(100.0, 100.0),
        Cache::default(),
        &mut renderer,
    );

    let mut messages = shell::Bus::new();
    let events = [Event::Mouse(core::mouse::Event::ButtonPressed(
        core::mouse::Button::Left,
    ))];

    // The nested overlay (index 0.9) captures events over `(0..20, 0..20)`
    let (_state, statuses) = user_interface.update(
        &window::Headless,
        &shell::Waker::noop(),
        &events,
        core::mouse::Cursor::Available(core::Point::new(10.0, 10.0)),
        &mut renderer,
        &mut messages,
    );
    assert_eq!(statuses, [core::event::Status::Captured]);
    assert_eq!(messages.len(), 1);

    // The bottom overlay (index 0.5) captures events outside its nested overlay
    let (_state, statuses) = user_interface.update(
        &window::Headless,
        &shell::Waker::noop(),
        &events,
        core::mouse::Cursor::Available(core::Point::new(30.0, 30.0)),
        &mut renderer,
        &mut messages,
    );
    assert_eq!(statuses, [core::event::Status::Captured]);
    assert_eq!(messages.len(), 2);

    // The top overlay (index 1.0) captures events over `(60..80, 0..20)`,
    // skipping the bottom overlay
    let (_state, statuses) = user_interface.update(
        &window::Headless,
        &shell::Waker::noop(),
        &events,
        core::mouse::Cursor::Available(core::Point::new(70.0, 10.0)),
        &mut renderer,
        &mut messages,
    );
    assert_eq!(statuses, [core::event::Status::Captured]);
    assert_eq!(messages.len(), 3);

    // Events not covered by any overlay reach the base widget
    let (_state, statuses) = user_interface.update(
        &window::Headless,
        &shell::Waker::noop(),
        &events,
        core::mouse::Cursor::Available(core::Point::new(90.0, 90.0)),
        &mut renderer,
        &mut messages,
    );
    assert_eq!(statuses, [core::event::Status::Ignored]);
    assert_eq!(messages.len(), 3);

    // The overlays can be drawn
    user_interface.draw(
        &mut renderer,
        &core::Theme::Light,
        &renderer::Style::default(),
        core::mouse::Cursor::Available(core::Point::new(10.0, 10.0)),
    );

    let published = messages
        .drain()
        .map(|(message, _)| message)
        .collect::<Vec<_>>();

    assert_eq!(
        published,
        [
            OverlayMessage::Nested,
            OverlayMessage::Bottom,
            OverlayMessage::Top,
        ]
    );
}

/// Some text that counts how often it is told what is selected, and keeps the
/// end of it.
struct Words(Rc<Cell<(usize, Point)>>);

impl operation::Text for Words {
    fn text(&self) -> core::text::Fragment<'_> {
        "words".into()
    }

    fn select(&mut self, _start: Point, end: Point, _target: core::text::Target) {
        self.0.set((self.0.get().0 + 1, end));
    }

    fn select_all(&mut self) {}

    fn deselect(&mut self) {}

    fn copy(&mut self) -> Option<String> {
        None
    }
}

impl Widget<(), core::Theme, Renderer> for Words {
    fn size(&self) -> Size<Length> {
        Size::new(Length::Fill, Length::Fill)
    }

    fn layout(&mut self, tree: &mut widget::Tree, _renderer: &Renderer, limits: &layout::Limits) {
        tree.size = limits.max;
    }

    fn operate(
        &mut self,
        _tree: &mut widget::Tree,
        layout: layout::Layout,
        _viewport: &Rectangle,
        _renderer: &Renderer,
        operation: &mut dyn widget::Operation,
    ) {
        operation.text(None, layout.bounds(), self);
    }

    fn draw(
        &self,
        _tree: &widget::Tree,
        _renderer: &mut Renderer,
        _theme: &core::Theme,
        _style: &renderer::Style,
        _layout: layout::Layout,
        _cursor: core::mouse::Cursor,
        _viewport: &Rectangle,
    ) {
    }
}

impl widget::Meta for Words {}

/// A held button draws nothing new after the first frames. Each redraw still
/// selects again, since the text may have scrolled under the pointer.
#[test]
fn a_held_button_does_not_redraw_without_end() {
    let mut renderer = ();
    let selected = Rc::new(Cell::new((0, Point::ORIGIN)));
    let mut user_interface = UserInterface::build(
        Words(selected.clone()),
        Size::new(100.0, 100.0),
        Cache::default(),
        &mut renderer,
    );
    let mut messages = shell::Bus::new();
    let mut send = |event: Event, at: Point| {
        let (state, _) = user_interface.update(
            &window::Headless,
            &shell::Waker::noop(),
            &[event],
            core::mouse::Cursor::Available(at),
            &mut renderer,
            &mut messages,
        );
        match state {
            State::Updated { redraw_request, .. } => redraw_request,
            State::Outdated => panic!("the interface is outdated"),
        }
    };
    let redraw = || Event::Window(window::Event::RedrawRequested(Instant::now()));
    let left = core::mouse::Button::Left;
    let moved = |position| Event::Mouse(core::mouse::Event::CursorMoved { position });
    let (first, second) = (Point::new(10.0, 10.0), Point::new(50.0, 10.0));

    let pressed = Event::Mouse(core::mouse::Event::ButtonPressed(left));
    assert_eq!(send(pressed, first), window::RedrawRequest::NextFrame);

    for _ in 0..5 {
        let (before, _) = selected.get();
        assert_eq!(send(redraw(), first), window::RedrawRequest::Wait);
        assert_eq!(selected.get(), (before + 1, first));
    }

    // Each move selects more, and that has to be drawn, once.
    for at in [second, Point::new(70.0, 30.0), second] {
        assert_eq!(send(moved(at), at), window::RedrawRequest::NextFrame);
        assert_eq!(selected.get().1, at);
        assert_eq!(send(redraw(), at), window::RedrawRequest::Wait);
    }

    let released = Event::Mouse(core::mouse::Event::ButtonReleased(left));
    let before = selected.get();
    assert_eq!(send(released, second), window::RedrawRequest::Wait);
    assert_eq!(send(redraw(), second), window::RedrawRequest::Wait);
    assert_eq!(send(moved(first), first), window::RedrawRequest::Wait);
    assert_eq!(selected.get(), before);
}
