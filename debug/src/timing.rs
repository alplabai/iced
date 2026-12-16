//! What a running application does and when, for a benchmark of the time from
//! the input to the screen.
//!
//! The spans of this crate go to the debugger and are empty without the
//! `enable` feature. This is always there, so that a release build can be
//! measured as it is. Nothing is measured before [`listen`] is called.
use crate::core::Point;
use crate::core::time::{Duration, Instant};

use std::sync::OnceLock;

/// Something that happened in the event loop.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Moment {
    /// The windowing system handed over an input event.
    Arrived(Input),
    /// Every input that had arrived has been handled: the widgets have seen
    /// it, and the state it changed is in the next frame.
    Handled {
        /// There is a next frame. Without one the input changed nothing.
        redraws: bool,
    },
    /// The event loop worked for this long, until now.
    Worked(Stage, Duration),
    /// A frame was given to the windowing system.
    Presented,
}

/// An input event of a window.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Input {
    /// The cursor is here, in physical pixels of the window.
    Moved(Point),
    /// A mouse button went down.
    Pressed,
    /// A mouse button went up.
    Released,
    /// The wheel turned.
    Scrolled,
}

/// A part of the work of the event loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    /// The messages, and the subscriptions after them.
    Update,
    /// Building the widgets.
    View,
    /// Laying them out.
    Layout,
    /// The widgets handling events.
    Interact,
    /// The widgets drawing.
    Draw,
    /// The renderer drawing and handing over the frame, with any wait for
    /// the screen.
    Present,
}

static LISTENER: OnceLock<fn(Instant, Moment)> = OnceLock::new();

/// Tells `listener` every [`Moment`] from now on, on the thread of the event
/// loop. Only the first call counts.
pub fn listen(listener: fn(Instant, Moment)) {
    let _ = LISTENER.set(listener);
}

/// Whether somebody listens: a caller with work to do before it can tell asks
/// this first.
pub fn is_listening() -> bool {
    LISTENER.get().is_some()
}

/// Tells the listener, if there is one.
pub fn tell(moment: impl FnOnce() -> Moment) {
    if let Some(listener) = LISTENER.get() {
        listener(Instant::now(), moment());
    }
}

/// When `stage` began, if somebody listens.
#[derive(Debug)]
#[must_use]
pub struct Watch(Option<(Stage, Instant)>);

impl Watch {
    /// Begins `stage`.
    pub fn start(stage: Stage) -> Self {
        Self(LISTENER.get().map(|_| (stage, Instant::now())))
    }

    /// Ends it.
    pub fn stop(self) {
        if let Some((stage, began)) = self.0 {
            tell(|| Moment::Worked(stage, began.elapsed()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    static TOLD: Mutex<Vec<Moment>> = Mutex::new(Vec::new());

    #[test]
    fn nothing_is_told_before_somebody_listens() {
        assert!(!is_listening());
        Watch::start(Stage::Draw).stop();
        tell(|| unreachable!("nobody listens"));

        listen(|_, moment| TOLD.lock().unwrap().push(moment));
        assert!(is_listening());

        tell(|| Moment::Arrived(Input::Pressed));
        Watch::start(Stage::Update).stop();
        tell(|| Moment::Presented);

        let told = TOLD.lock().unwrap();
        assert_eq!(told[0], Moment::Arrived(Input::Pressed));
        assert!(matches!(told[1], Moment::Worked(Stage::Update, _)));
        assert_eq!(told[2..], [Moment::Presented]);
    }
}
