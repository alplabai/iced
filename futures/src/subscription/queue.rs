//! The events on their way to one subscription.
use crate::core;
use crate::core::{keyboard, mouse, touch, window};
use crate::subscription::Event;

use futures::stream::Stream;
use futures::task::{self, AtomicWaker};

use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::atomic::{self, AtomicBool};
use std::sync::{Arc, Mutex, PoisonError};

/// Past so many entries, events of the kinds that repeat get no new one.
const MANY: usize = 10_000;

/// Creates a queue, and the stream that takes from it.
///
/// Neither end waits for the other, and no event that stands for itself is
/// ever lost: an application that misses a button going up believes it is
/// held for good. Events that a busy application would only catch up with are
/// merged while they wait, so the queue stays as short as what the user and
/// the system do one at a time.
pub(super) fn queue() -> (Sender, Receiver) {
    let shared = Arc::new(Shared::default());

    (Sender(shared.clone()), Receiver(shared))
}

#[derive(Debug, Default)]
struct Shared {
    events: Mutex<VecDeque<Event>>,
    waker: AtomicWaker,
    is_closed: AtomicBool,
    is_warned: AtomicBool,
}

/// The end of the event loop.
#[derive(Debug)]
pub(super) struct Sender(Arc<Shared>);

/// The end of the subscription. It ends once the [`Sender`] is gone and every
/// event was taken.
#[derive(Debug)]
pub(super) struct Receiver(Arc<Shared>);

impl Sender {
    /// Whether nobody takes events anymore.
    pub fn is_closed(&self) -> bool {
        self.0.is_closed.load(atomic::Ordering::Acquire)
    }

    pub fn send(&self, event: Event) {
        if self.is_closed() {
            return;
        }

        {
            let mut events = self.0.events.lock().unwrap_or_else(PoisonError::into_inner);

            let event = match events.back_mut() {
                Some(last) => match merge(last, event) {
                    Some(event) => event,
                    None => return,
                },
                None => event,
            };

            if events.len() >= MANY {
                if !self.0.is_warned.swap(true, atomic::Ordering::Relaxed) {
                    log::warn!("A subscription is {MANY} events behind");
                }

                if repeats(&event) {
                    return;
                }
            }

            events.push_back(event);
        }

        self.0.waker.wake();
    }
}

impl Drop for Sender {
    fn drop(&mut self) {
        self.0.is_closed.store(true, atomic::Ordering::Release);
        self.0.waker.wake();
    }
}

impl Drop for Receiver {
    fn drop(&mut self) {
        self.0.is_closed.store(true, atomic::Ordering::Release);
    }
}

impl Stream for Receiver {
    type Item = Event;

    fn poll_next(
        self: Pin<&mut Self>,
        context: &mut task::Context<'_>,
    ) -> task::Poll<Option<Self::Item>> {
        let take = || {
            let mut events = self.0.events.lock().unwrap_or_else(PoisonError::into_inner);
            let event = events.pop_front();

            // Caught up: the next time it falls behind is told again.
            if events.is_empty() {
                self.0.is_warned.store(false, atomic::Ordering::Relaxed);
            }

            event
        };

        if let Some(event) = take() {
            return task::Poll::Ready(Some(event));
        }

        self.0.waker.register(context.waker());

        // One may have come, or the last one gone, before the waker was there.
        let is_closed = self.0.is_closed.load(atomic::Ordering::Acquire);

        match take() {
            Some(event) => task::Poll::Ready(Some(event)),
            None if is_closed => task::Poll::Ready(None),
            None => task::Poll::Pending,
        }
    }
}

/// Puts `event` into `last`, the newest one waiting, if together they say as
/// much as one; otherwise gives it back.
///
/// Only neighbors are merged, so the order against any other event stays.
fn merge(last: &mut Event, event: Event) -> Option<Event> {
    let (
        Event::Interaction {
            window,
            event: waiting,
            status,
        },
        Event::Interaction {
            window: new_window,
            event: new,
            status: new_status,
        },
    ) = (&mut *last, &event)
    else {
        return Some(event);
    };

    if window != new_window || status != new_status {
        return Some(event);
    }

    match (waiting, new) {
        // Each is a distance, so both count.
        (
            core::Event::Mouse(mouse::Event::RawMotion { delta }),
            core::Event::Mouse(mouse::Event::RawMotion { delta: more }),
        ) => {
            *delta += *more;

            None
        }
        // Steps of one kind add up: after a busy moment the view goes as
        // far as the wheel went, in one step.
        (
            core::Event::Mouse(mouse::Event::WheelScrolled { delta }),
            core::Event::Mouse(mouse::Event::WheelScrolled { delta: more }),
        ) if same_unit(delta, more) => {
            add_scroll(delta, more);

            None
        }
        // A key held down repeats by itself: the newest repeat of the same
        // key stands for those before it. A first press is never merged.
        (waiting, new) if repeats_key(waiting, new) => {
            *waiting = new.clone();

            None
        }
        // The same finger: where it is now counts.
        (
            core::Event::Touch(touch::Event::FingerMoved { id, position }),
            core::Event::Touch(touch::Event::FingerMoved {
                id: new_id,
                position: now,
            }),
        ) if id == new_id => {
            *position = *now;

            None
        }
        // Each is a state, so the newest counts.
        (waiting, new) if is_state(new) && same_kind(waiting, new) => {
            *waiting = new.clone();

            None
        }
        _ => Some(event),
    }
}

/// Whether two wheel steps are both in lines or both in pixels.
fn same_unit(a: &mouse::ScrollDelta, b: &mouse::ScrollDelta) -> bool {
    matches!(
        (a, b),
        (
            mouse::ScrollDelta::Lines { .. },
            mouse::ScrollDelta::Lines { .. }
        ) | (
            mouse::ScrollDelta::Pixels { .. },
            mouse::ScrollDelta::Pixels { .. }
        )
    )
}

/// Adds the wheel step `more` to `delta`, of the same unit.
fn add_scroll(delta: &mut mouse::ScrollDelta, more: &mouse::ScrollDelta) {
    let (mouse::ScrollDelta::Lines { x, y } | mouse::ScrollDelta::Pixels { x, y }) = delta;
    let (mouse::ScrollDelta::Lines {
        x: more_x,
        y: more_y,
    }
    | mouse::ScrollDelta::Pixels {
        x: more_x,
        y: more_y,
    }) = more;

    *x += *more_x;
    *y += *more_y;
}

/// Whether `new` is a repeat of the key whose repeat `waiting` is, with the
/// same modifiers held.
fn repeats_key(waiting: &core::Event, new: &core::Event) -> bool {
    match (waiting, new) {
        (
            core::Event::Keyboard(keyboard::Event::KeyPressed {
                key,
                physical_key,
                location,
                modifiers,
                repeat: true,
                ..
            }),
            core::Event::Keyboard(keyboard::Event::KeyPressed {
                key: new_key,
                physical_key: new_physical_key,
                location: new_location,
                modifiers: new_modifiers,
                repeat: true,
                ..
            }),
        ) => {
            key == new_key
                && physical_key == new_physical_key
                && location == new_location
                && modifiers == new_modifiers
        }
        _ => false,
    }
}

/// Redraws are not merged: some subscriptions count them.
fn is_state(event: &core::Event) -> bool {
    matches!(
        event,
        core::Event::Mouse(mouse::Event::CursorMoved { .. })
            | core::Event::Window(window::Event::Moved(_) | window::Event::Resized(_))
    )
}

fn same_kind(a: &core::Event, b: &core::Event) -> bool {
    use std::mem::discriminant;

    match (a, b) {
        (core::Event::Mouse(a), core::Event::Mouse(b)) => discriminant(a) == discriminant(b),
        (core::Event::Window(a), core::Event::Window(b)) => discriminant(a) == discriminant(b),
        _ => false,
    }
}

/// Whether more of the same follow by themselves.
fn repeats(event: &Event) -> bool {
    match event {
        Event::Interaction { event, .. } => {
            is_state(event)
                || matches!(
                    event,
                    core::Event::Mouse(mouse::Event::RawMotion { .. })
                        | core::Event::Touch(touch::Event::FingerMoved { .. })
                        | core::Event::Window(window::Event::RedrawRequested(_))
                        | core::Event::Keyboard(keyboard::Event::KeyPressed { repeat: true, .. })
                )
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::event::Status;
    use crate::core::keyboard;
    use crate::core::time::{Duration, Instant};
    use crate::core::{Point, Size, Vector};

    use futures::FutureExt;
    use futures::stream::StreamExt;

    fn interaction(window: window::Id, event: impl Into<core::Event>) -> Event {
        Event::Interaction {
            window,
            event: event.into(),
            status: Status::Ignored,
        }
    }

    fn moved(x: f32) -> core::Event {
        core::Event::Mouse(mouse::Event::CursorMoved {
            position: Point::new(x, 0.0),
        })
    }

    fn released() -> core::Event {
        core::Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left))
    }

    fn pressed() -> core::Event {
        core::Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left))
    }

    fn scrolled() -> core::Event {
        core::Event::Mouse(mouse::Event::WheelScrolled {
            delta: mouse::ScrollDelta::Lines { x: 0.0, y: 1.0 },
        })
    }

    /// Sleeps until `future` is done, as an executor does.
    fn block_on<T>(future: impl Future<Output = T>) -> T {
        struct Unpark(std::thread::Thread);

        impl std::task::Wake for Unpark {
            fn wake(self: Arc<Self>) {
                self.0.unpark();
            }
        }

        let waker = Arc::new(Unpark(std::thread::current())).into();
        let mut context = task::Context::from_waker(&waker);
        let mut future = std::pin::pin!(future);

        loop {
            match future.as_mut().poll(&mut context) {
                task::Poll::Ready(value) => return value,
                task::Poll::Pending => std::thread::park(),
            }
        }
    }

    /// What waits in `receiver`.
    fn taken(receiver: &mut Receiver) -> Vec<core::Event> {
        std::iter::from_fn(|| receiver.next().now_or_never().flatten())
            .map(|event| match event {
                Event::Interaction { event, .. } => event,
                other => panic!("{other:?}"),
            })
            .collect()
    }

    #[test]
    fn a_release_after_many_events_arrives() {
        let window = window::Id::unique();
        let (sender, mut receiver) = queue();

        sender.send(interaction(window, pressed()));

        for n in 0..249 {
            sender.send(interaction(window, moved(n as f32)));
            sender.send(interaction(window, scrolled()));
        }

        sender.send(interaction(window, released()));

        let events = taken(&mut receiver);

        assert_eq!(events.len(), 500);
        assert_eq!(events[0], pressed());
        assert_eq!(events[499], released());
        assert_eq!(events[1..3], [moved(0.0), scrolled()]);
        assert_eq!(events[497..499], [moved(248.0), scrolled()]);
    }

    #[test]
    fn moves_in_a_row_are_one_and_the_order_stays() {
        let window = window::Id::unique();
        let (sender, mut receiver) = queue();

        for event in [
            moved(1.0),
            moved(2.0),
            pressed(),
            moved(3.0),
            moved(4.0),
            released(),
            moved(5.0),
        ] {
            sender.send(interaction(window, event));
        }

        assert_eq!(
            taken(&mut receiver),
            [moved(2.0), pressed(), moved(4.0), released(), moved(5.0)]
        );
    }

    fn finger(id: u64, x: f32) -> core::Event {
        core::Event::Touch(touch::Event::FingerMoved {
            id: touch::Finger(id),
            position: Point::new(x, 0.0),
        })
    }

    #[test]
    fn a_finger_is_merged_with_itself_only() {
        let window = window::Id::unique();
        let (sender, mut receiver) = queue();

        for event in [
            finger(1, 1.0),
            finger(1, 2.0),
            finger(2, 3.0),
            finger(2, 4.0),
        ] {
            sender.send(interaction(window, event));
        }

        assert_eq!(taken(&mut receiver), [finger(1, 2.0), finger(2, 4.0)]);
    }

    #[test]
    fn a_queue_that_caught_up_warns_again() {
        let window = window::Id::unique();
        let (sender, mut receiver) = queue();

        sender.0.is_warned.store(true, atomic::Ordering::Relaxed);
        sender.send(interaction(window, pressed()));
        let _ = taken(&mut receiver);

        assert!(!sender.0.is_warned.load(atomic::Ordering::Relaxed));
    }

    #[test]
    fn the_order_holds_between_windows() {
        let (one, other) = (window::Id::unique(), window::Id::unique());
        let (sender, mut receiver) = queue();

        for (window, event) in [
            (one, moved(1.0)),
            (other, moved(2.0)),
            (one, moved(3.0)),
            (one, moved(4.0)),
            (other, pressed()),
            (one, moved(5.0)),
            (other, released()),
        ] {
            sender.send(interaction(window, event));
        }

        let windows: Vec<_> = std::iter::from_fn(|| receiver.next().now_or_never().flatten())
            .map(|event| match event {
                Event::Interaction { window, event, .. } => (window == one, event),
                other => panic!("{other:?}"),
            })
            .collect();

        assert_eq!(
            windows,
            [
                (true, moved(1.0)),
                (false, moved(2.0)),
                (true, moved(4.0)),
                (false, pressed()),
                (true, moved(5.0)),
                (false, released()),
            ]
        );
    }

    #[test]
    fn what_differs_is_not_merged() {
        let (one, other) = (window::Id::unique(), window::Id::unique());
        let (sender, mut receiver) = queue();

        sender.send(interaction(one, moved(1.0)));
        sender.send(interaction(other, moved(2.0)));
        sender.send(Event::Interaction {
            window: other,
            event: moved(3.0),
            status: Status::Captured,
        });
        // Every press counts; wheel steps in a row add up.
        sender.send(interaction(other, scrolled()));
        sender.send(interaction(other, scrolled()));
        sender.send(interaction(other, pressed()));
        sender.send(interaction(other, pressed()));

        assert_eq!(
            taken(&mut receiver),
            [
                moved(1.0),
                moved(2.0),
                moved(3.0),
                scrolled_by(mouse::ScrollDelta::Lines { x: 0.0, y: 2.0 }),
                pressed(),
                pressed()
            ]
        );
    }

    #[test]
    fn states_are_replaced_and_distances_added() {
        let window = window::Id::unique();
        let (sender, mut receiver) = queue();
        let resized = |width| core::Event::Window(window::Event::Resized(Size::new(width, 1.0)));
        let motion = |x| {
            core::Event::Mouse(mouse::Event::RawMotion {
                delta: Vector::new(x, 1.0),
            })
        };
        let now = Instant::now();
        let redraw = |after| {
            core::Event::Window(window::Event::RedrawRequested(
                now + Duration::from_millis(after),
            ))
        };

        for event in [
            resized(1.0),
            resized(2.0),
            motion(3.0),
            motion(4.0),
            redraw(0),
            redraw(16),
        ] {
            sender.send(interaction(window, event));
        }

        assert_eq!(
            taken(&mut receiver),
            [
                resized(2.0),
                core::Event::Mouse(mouse::Event::RawMotion {
                    delta: Vector::new(7.0, 2.0)
                }),
                // Frames are counted, with the time of each.
                redraw(0),
                redraw(16),
            ]
        );
    }

    #[test]
    fn far_behind_only_what_repeats_is_dropped() {
        let window = window::Id::unique();
        let (sender, mut receiver) = queue();

        // Wheel steps in lines and in pixels by turns: none adds up.
        for n in 0..MANY {
            let step = if n % 2 == 0 {
                scrolled()
            } else {
                scrolled_by(mouse::ScrollDelta::Pixels { x: 0.0, y: 1.0 })
            };
            sender.send(interaction(window, step));
        }

        sender.send(interaction(window, moved(1.0)));
        sender.send(interaction(window, released()));
        sender.send(interaction(
            window,
            core::Event::Keyboard(keyboard::Event::ModifiersChanged(
                keyboard::Modifiers::default(),
            )),
        ));
        // A key repeat is dropped like a move; a first press is kept.
        sender.send(interaction(window, key("a", true)));
        sender.send(interaction(window, key("a", false)));

        let events = taken(&mut receiver);

        assert_eq!(events.len(), MANY + 3);
        assert_eq!(events[MANY], released());
        assert_eq!(events[MANY + 2], key("a", false));
    }

    #[test]
    fn it_ends_after_the_last_event() {
        let (sender, receiver) = queue();

        sender.send(interaction(window::Id::unique(), released()));
        drop(sender);

        let events = receiver.collect::<Vec<_>>().now_or_never();
        assert_eq!(events.expect("over").len(), 1);
    }

    /// The subscription ends, or the application quits, while events wait.
    #[test]
    fn either_end_may_go_first() {
        let window = window::Id::unique();

        let (sender, receiver) = queue();
        sender.send(interaction(window, pressed()));
        assert!(!sender.is_closed());
        drop(receiver);
        assert!(sender.is_closed());
        sender.send(interaction(window, released()));
        drop(sender);

        let (sender, receiver) = queue();
        sender.send(interaction(window, pressed()));
        drop(sender);
        drop(receiver);

        // A reader that sleeps is woken by the end.
        let (sender, receiver) = queue();
        let reader = std::thread::spawn(move || block_on(receiver.collect::<Vec<_>>()).len());
        std::thread::sleep(std::time::Duration::from_millis(20));
        drop(sender);
        assert_eq!(reader.join().expect("the reader"), 0);
    }

    fn scrolled_by(delta: mouse::ScrollDelta) -> core::Event {
        core::Event::Mouse(mouse::Event::WheelScrolled { delta })
    }

    fn key(name: &str, repeat: bool) -> core::Event {
        let key = keyboard::Key::Character(name.into());
        core::Event::Keyboard(keyboard::Event::KeyPressed {
            key: key.clone(),
            modified_key: key,
            physical_key: keyboard::key::Physical::Unidentified(
                keyboard::key::NativeCode::Unidentified,
            ),
            location: keyboard::Location::Standard,
            modifiers: keyboard::Modifiers::default(),
            text: None,
            repeat,
        })
    }

    #[test]
    fn wheel_steps_of_one_kind_add_up() {
        let window = window::Id::unique();
        let (sender, mut receiver) = queue();
        let lines = |y| scrolled_by(mouse::ScrollDelta::Lines { x: 0.5, y });
        let pixels = |y| scrolled_by(mouse::ScrollDelta::Pixels { x: 0.0, y });

        for event in [
            lines(1.0),
            lines(2.0),
            lines(-1.0),
            pixels(10.0),
            pixels(5.0),
        ] {
            sender.send(interaction(window, event));
        }
        sender.send(Event::Interaction {
            window,
            event: pixels(1.0),
            status: Status::Captured,
        });

        assert_eq!(
            taken(&mut receiver),
            [
                scrolled_by(mouse::ScrollDelta::Lines { x: 1.5, y: 2.0 }),
                pixels(15.0),
                pixels(1.0)
            ]
        );
    }

    #[test]
    fn a_held_key_repeats_once_while_waiting() {
        let window = window::Id::unique();
        let (sender, mut receiver) = queue();

        for event in [
            key("a", false),
            key("a", true),
            key("a", true),
            key("a", true),
            key("b", true),
            key("b", true),
            key("b", false),
            key("b", false),
        ] {
            sender.send(interaction(window, event));
        }

        assert_eq!(
            taken(&mut receiver),
            [
                key("a", false),
                key("a", true),
                key("b", true),
                key("b", false),
                key("b", false)
            ]
        );
    }

    #[test]
    fn presses_and_releases_stay_apart() {
        let window = window::Id::unique();
        let (sender, mut receiver) = queue();

        for event in [pressed(), pressed(), released(), released()] {
            sender.send(interaction(window, event));
        }

        assert_eq!(
            taken(&mut receiver),
            [pressed(), pressed(), released(), released()]
        );
    }

    /// The reader sleeps on another thread and is woken by each event.
    #[test]
    fn the_reader_is_woken() {
        let (sender, receiver) = queue();
        let reader = std::thread::spawn(move || block_on(receiver.collect::<Vec<_>>()).len());

        for _ in 0..200 {
            sender.send(interaction(window::Id::unique(), released()));
            std::thread::yield_now();
        }

        drop(sender);
        assert_eq!(reader.join().expect("the reader"), 200);
    }
}
