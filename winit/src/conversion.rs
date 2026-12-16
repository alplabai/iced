//! Convert [`winit`] types into [`iced_runtime`] types, and viceversa.
//!
//! [`winit`]: https://github.com/rust-windowing/winit
//! [`iced_runtime`]: https://github.com/iced-rs/iced/tree/master/runtime

use crate::core::gesture;
use crate::window::centering;
use iced_debug::core::window::MonitorData;
use iced_debug::core::window::MonitorList;

use crate::core::input_method;
use crate::core::keyboard;
use crate::core::mouse;
use crate::core::theme;
use crate::core::touch;
use crate::core::window;
use crate::core::{Event, Point, Size, Vector};

/// Makes `parent` the owner of the window described by `attributes`.
///
/// - Windows: an owner window (`WS_POPUP` with an owner), so the window
///   stays above its owner and has no taskbar entry of its own.
/// - macOS: a child window of the parent, detached while it is dragged (see
///   [`detach_while_dragged`]).
/// - X11 and Wayland: unsupported. No parent is passed (winit would embed
///   the window on X11), and a warning is logged once.
/// - Other platforms: no effect.
///
/// Does nothing when there is no parent or it has no usable native handle.
pub fn with_parent(
    attributes: winit::window::WindowAttributes,
    parent: Option<&winit::window::Window>,
) -> winit::window::WindowAttributes {
    let Some(parent) = parent else {
        return attributes;
    };

    #[cfg(windows)]
    {
        use winit::platform::windows::WindowAttributesExtWindows;
        use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

        if let Ok(handle) = parent.window_handle()
            && let RawWindowHandle::Win32(handle) = handle.as_raw()
        {
            return attributes
                .with_owner_window(handle.hwnd.get() as winit::platform::windows::HWND);
        }
    }

    #[cfg(target_os = "macos")]
    {
        use winit::raw_window_handle::HasWindowHandle;

        if let Ok(handle) = parent.window_handle() {
            // SAFETY: the handle comes from a live `winit` window that the
            // caller keeps alive (it holds an `Arc`) until the child exists.
            #[allow(unsafe_code)]
            return unsafe { attributes.with_parent_window(Some(handle.as_raw())) };
        }
    }

    #[cfg(all(
        unix,
        not(target_os = "macos"),
        not(target_os = "android"),
        not(target_os = "ios"),
        not(target_arch = "wasm32")
    ))]
    {
        use std::sync::Once;

        static WARN: Once = Once::new();

        WARN.call_once(|| {
            log::warn!(
                "`window::Settings::parent` is not supported on X11 and \
                 Wayland; the window is opened without a parent"
            );
        });
    }

    let _ = parent;

    attributes
}

/// Returns the `NSWindow` of a `winit` window.
#[cfg(target_os = "macos")]
fn ns_window(
    window: &winit::window::Window,
) -> Option<objc2::rc::Retained<objc2_app_kit::NSWindow>> {
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

    let RawWindowHandle::AppKit(handle) = window.window_handle().ok()?.as_raw() else {
        return None;
    };

    // SAFETY: the view belongs to a live `winit` window, and `winit` hands
    // out AppKit handles only on the main thread.
    #[allow(unsafe_code)]
    let view: &objc2_app_kit::NSView = unsafe { handle.ns_view.cast().as_ref() };

    view.window()
}

/// Makes `child` a child of `parent` again once no mouse button is down.
///
/// Returns whether the window is attached (or gone) and needs no more work.
#[cfg(target_os = "macos")]
fn reattach_if_released(child: &objc2_app_kit::NSWindow, parent: &objc2_app_kit::NSWindow) -> bool {
    use objc2_app_kit::{NSEvent, NSWindowOrderingMode};

    if child.parentWindow().is_some() {
        return true;
    }

    if NSEvent::pressedMouseButtons() != 0 {
        return false;
    }

    // SAFETY: `child` was a child of `parent` before the drag and has no
    // parent now, so this cannot create a cycle.
    #[allow(unsafe_code)]
    unsafe {
        parent.addChildWindow_ordered(child, NSWindowOrderingMode::Above);
    }

    true
}

/// Re-attaches `child` once the mouse is released, even if the window never
/// moved: `willMove` is posted as soon as the title bar is pressed, but
/// `didMove` only follows a real move. The timer runs in the default run loop
/// mode, so it stays idle during the drag itself.
#[cfg(target_os = "macos")]
fn reattach_when_released(
    child: &objc2::rc::Retained<objc2_app_kit::NSWindow>,
    parent: &objc2::rc::Retained<objc2_app_kit::NSWindow>,
) {
    use block2::RcBlock;
    use objc2::rc::{Retained, Weak};
    use objc2_foundation::NSTimer;
    use std::ptr::NonNull;

    const POLL_INTERVAL_SECONDS: f64 = 0.1;

    let (child, parent) = (Weak::from_retained(child), Weak::from_retained(parent));

    let poll = RcBlock::new(move |timer: NonNull<NSTimer>| {
        let done = match (child.load(), parent.load()) {
            (Some(child), Some(parent)) => reattach_if_released(&child, &parent),
            _ => true,
        };

        if done {
            // SAFETY: AppKit passes the live timer that is firing.
            #[allow(unsafe_code)]
            unsafe {
                timer.as_ref().invalidate();
            }
        }
    });

    // SAFETY: the block only touches AppKit on the main thread, where the
    // current run loop fires it; the run loop retains the timer.
    #[allow(unsafe_code)]
    let _timer: Retained<NSTimer> = unsafe {
        NSTimer::scheduledTimerWithTimeInterval_repeats_block(POLL_INTERVAL_SECONDS, true, &poll)
    };
}

/// Keeps an owned macOS window smooth to drag.
///
/// AppKit drags a child window (see [`with_parent`]) with a visible lag, even
/// in a plain AppKit app, while a top-level window drags smoothly. So the
/// window is detached from its parent on `willMove` (posted when the user
/// presses the title bar, and possibly for a programmatic move too, in which
/// case it stays detached until the next poll tick or mouse release), and
/// attached again once the mouse button is released: the last `didMove` of a
/// drag reports no pressed button, and a short poll covers a title-bar press
/// that never moved the window. Dragging the parent does not detach its
/// children, so they still move with it. The observers remove themselves
/// when the window closes.
#[cfg(target_os = "macos")]
pub fn detach_while_dragged(window: &winit::window::Window, parent: &winit::window::Window) {
    use block2::RcBlock;
    use objc2::rc::{Retained, Weak};
    use objc2::runtime::ProtocolObject;
    use objc2_app_kit::{
        NSWindowDidMoveNotification, NSWindowOrderingMode, NSWindowWillCloseNotification,
        NSWindowWillMoveNotification,
    };
    use objc2_foundation::NSObjectProtocol;
    use objc2_foundation::{NSNotification, NSNotificationCenter};
    use std::cell::RefCell;
    use std::ptr::NonNull;
    use std::rc::Rc;

    let (Some(child), Some(parent)) = (ns_window(window), ns_window(parent)) else {
        return;
    };

    let weak = || (Weak::from_retained(&child), Weak::from_retained(&parent));

    let will_move: RcBlock<dyn Fn(NonNull<NSNotification>)> = {
        let (child, parent) = weak();

        RcBlock::new(move |_| {
            if let (Some(child), Some(parent)) = (child.load(), parent.load())
                && child.parentWindow().is_some()
            {
                parent.removeChildWindow(&child);
                // Detaching drops the window behind its parent; keep it above.
                child.orderWindow_relativeTo(NSWindowOrderingMode::Above, parent.windowNumber());
                reattach_when_released(&child, &parent);
            }
        })
    };

    let did_move: RcBlock<dyn Fn(NonNull<NSNotification>)> = {
        let (child, parent) = weak();

        RcBlock::new(move |_| {
            if let (Some(child), Some(parent)) = (child.load(), parent.load()) {
                let _attached = reattach_if_released(&child, &parent);
            }
        })
    };

    let center = NSNotificationCenter::defaultCenter();
    let tokens: Rc<RefCell<Vec<Retained<ProtocolObject<dyn NSObjectProtocol>>>>> =
        Rc::new(RefCell::new(Vec::new()));

    let will_close: RcBlock<dyn Fn(NonNull<NSNotification>)> = {
        let (center, tokens) = (center.clone(), tokens.clone());

        RcBlock::new(move |_| {
            for token in tokens.borrow_mut().drain(..) {
                // SAFETY: every token was returned by this center.
                #[allow(unsafe_code)]
                unsafe {
                    center.removeObserver(token.as_ref());
                }
            }
        })
    };

    // SAFETY: the notification names are AppKit constants, the observed
    // object is a live window, and the blocks only touch AppKit on the main
    // thread, where AppKit posts these window notifications.
    #[allow(unsafe_code)]
    unsafe {
        for (name, block) in [
            (NSWindowWillMoveNotification, &will_move),
            (NSWindowDidMoveNotification, &did_move),
            (NSWindowWillCloseNotification, &will_close),
        ] {
            let token = center.addObserverForName_object_queue_usingBlock(
                Some(name),
                Some(&child),
                None,
                block,
            );

            tokens.borrow_mut().push(token);
        }
    }
}

/// Converts some [`window::Settings`] into some `WindowAttributes` from `winit`.
pub fn window_attributes(
    settings: window::Settings,
    title: &str,
    scale_factor: f32,
    primary_monitor: Option<winit::monitor::MonitorHandle>,
    _id: Option<String>,
) -> winit::window::WindowAttributes {
    let mut attributes = winit::window::WindowAttributes::default();

    let mut buttons = winit::window::WindowButtons::empty();

    if settings.resizable {
        buttons |= winit::window::WindowButtons::MAXIMIZE;
    }

    if settings.closeable {
        buttons |= winit::window::WindowButtons::CLOSE;
    }

    if settings.minimizable {
        buttons |= winit::window::WindowButtons::MINIMIZE;
    }

    attributes = attributes
        .with_title(title)
        .with_inner_size(winit::dpi::LogicalSize {
            width: settings.size.width * scale_factor,
            height: settings.size.height * scale_factor,
        })
        .with_maximized(settings.maximized)
        .with_fullscreen(
            settings
                .fullscreen
                .then_some(winit::window::Fullscreen::Borderless(None)),
        )
        .with_resizable(settings.resizable)
        .with_enabled_buttons(buttons)
        .with_decorations(settings.decorations)
        .with_transparent(settings.transparent)
        .with_blur(settings.blur)
        .with_window_icon(settings.icon.and_then(icon))
        .with_window_level(window_level(settings.level))
        .with_visible(settings.visible);

    // The window is created `scale_factor` times larger than `settings.size`
    // (above), so centre the size it actually has.
    let size = centering::logical_size(settings.size, scale_factor);

    if let Some(position) = position(primary_monitor.as_ref(), size, settings.position) {
        attributes = attributes.with_position(position);
    }

    if let Some(min_size) = settings.min_size {
        attributes = attributes.with_min_inner_size(winit::dpi::LogicalSize {
            width: min_size.width,
            height: min_size.height,
        });
    }

    if let Some(max_size) = settings.max_size {
        attributes = attributes.with_max_inner_size(winit::dpi::LogicalSize {
            width: max_size.width,
            height: max_size.height,
        });
    }

    #[cfg(any(
        target_os = "dragonfly",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd"
    ))]
    {
        use ::winit::platform::wayland::WindowAttributesExtWayland;

        if let Some(id) = _id {
            attributes = attributes.with_name(id.clone(), id);
        }
    }

    #[cfg(target_os = "windows")]
    {
        use window::settings::platform;
        use winit::platform::windows::{
            BackdropType, Color, CornerPreference, WindowAttributesExtWindows,
        };

        attributes = attributes.with_drag_and_drop(settings.platform_specific.drag_and_drop);

        attributes = attributes.with_skip_taskbar(settings.platform_specific.skip_taskbar);

        attributes =
            attributes.with_undecorated_shadow(settings.platform_specific.undecorated_shadow);

        attributes = attributes.with_extend_content_into_title_bar(
            settings.platform_specific.extend_content_into_title_bar,
        );

        attributes =
            attributes.with_corner_preference(match settings.platform_specific.corner_preference {
                platform::CornerPreference::Default => CornerPreference::Default,
                platform::CornerPreference::DoNotRound => CornerPreference::DoNotRound,
                platform::CornerPreference::Round => CornerPreference::Round,
                platform::CornerPreference::RoundSmall => CornerPreference::RoundSmall,
            });

        let colors = &settings.platform_specific;

        if let Some([r, g, b]) = title_color_rgb(colors.title_background_color) {
            attributes = attributes.with_title_background_color(Some(Color::from_rgb(r, g, b)));
        }

        // winit takes a plain colour here, so only call it for `Some`.
        if let Some([r, g, b]) = title_color_rgb(colors.title_text_color) {
            attributes = attributes.with_title_text_color(Color::from_rgb(r, g, b));
        }

        if let Some([r, g, b]) = title_color_rgb(colors.border_color) {
            attributes = attributes.with_border_color(Some(Color::from_rgb(r, g, b)));
        }

        if settings.blur {
            attributes = attributes.with_system_backdrop(BackdropType::TransientWindow);
        }
    }

    #[cfg(target_os = "macos")]
    {
        use winit::platform::macos::WindowAttributesExtMacOS;

        attributes = attributes
            .with_title_hidden(settings.platform_specific.title_hidden)
            .with_titlebar_transparent(settings.platform_specific.titlebar_transparent)
            .with_fullsize_content_view(settings.platform_specific.fullsize_content_view);
    }

    #[cfg(target_os = "linux")]
    {
        #[cfg(feature = "x11")]
        {
            use winit::platform::x11::WindowAttributesExtX11;

            attributes = attributes
                .with_override_redirect(settings.platform_specific.override_redirect)
                .with_name(
                    &settings.platform_specific.application_id,
                    &settings.platform_specific.application_id,
                );
        }
        #[cfg(feature = "wayland")]
        {
            use winit::platform::wayland::WindowAttributesExtWayland;

            attributes = attributes.with_name(
                &settings.platform_specific.application_id,
                &settings.platform_specific.application_id,
            );
        }
    }

    attributes
}

/// What a benchmark of the input is told about `event`.
pub(crate) fn timed_input(event: &winit::event::WindowEvent) -> Option<iced_debug::timing::Input> {
    use iced_debug::timing::Input;
    use winit::event::{ElementState, WindowEvent};

    match event {
        WindowEvent::CursorMoved { position, .. } => Some(Input::Moved(Point::new(
            position.x as f32,
            position.y as f32,
        ))),
        WindowEvent::MouseInput { state, .. } => Some(match state {
            ElementState::Pressed => Input::Pressed,
            ElementState::Released => Input::Released,
        }),
        WindowEvent::MouseWheel { .. } => Some(Input::Scrolled),
        _ => None,
    }
}

/// Converts a winit window event into an iced event.
pub fn window_event(
    event: winit::event::WindowEvent,
    scale_factor: f32,
    modifiers: winit::keyboard::ModifiersState,
) -> Option<Event> {
    use winit::event::Ime;
    use winit::event::WindowEvent;

    match event {
        WindowEvent::Resized(new_size) => {
            let logical_size = new_size.to_logical(f64::from(scale_factor));

            Some(Event::Window(window::Event::Resized(Size {
                width: logical_size.width,
                height: logical_size.height,
            })))
        }
        WindowEvent::CloseRequested => Some(Event::Window(window::Event::CloseRequested)),
        WindowEvent::CursorMoved { position, .. } => {
            let position = position.to_logical::<f64>(f64::from(scale_factor));

            Some(Event::Mouse(mouse::Event::CursorMoved {
                position: Point::new(position.x as f32, position.y as f32),
            }))
        }
        WindowEvent::CursorEntered { .. } => Some(Event::Mouse(mouse::Event::CursorEntered)),
        WindowEvent::CursorLeft { .. } => Some(Event::Mouse(mouse::Event::CursorLeft)),
        WindowEvent::MouseInput { button, state, .. } => {
            let button = mouse_button(button);

            Some(Event::Mouse(match state {
                winit::event::ElementState::Pressed => mouse::Event::ButtonPressed(button),
                winit::event::ElementState::Released => mouse::Event::ButtonReleased(button),
            }))
        }
        WindowEvent::MouseWheel { delta, .. } => match delta {
            winit::event::MouseScrollDelta::LineDelta(delta_x, delta_y) => {
                Some(Event::Mouse(mouse::Event::WheelScrolled {
                    delta: mouse::ScrollDelta::Lines {
                        x: delta_x,
                        y: delta_y,
                    },
                }))
            }
            winit::event::MouseScrollDelta::PixelDelta(position) => {
                Some(Event::Mouse(mouse::Event::WheelScrolled {
                    delta: mouse::ScrollDelta::Pixels {
                        x: position.x as f32,
                        y: position.y as f32,
                    },
                }))
            }
        },
        WindowEvent::PinchGesture { delta, .. } => Some(Event::Mouse(mouse::Event::PinchGesture {
            delta: delta as f32,
        })),
        WindowEvent::PanGesture {
            delta: physical_delta,
            phase: touch_phase,
            ..
        } => {
            let phase = match touch_phase {
                winit::event::TouchPhase::Started => gesture::Phase::Started,
                winit::event::TouchPhase::Moved => gesture::Phase::Moved,
                winit::event::TouchPhase::Ended => gesture::Phase::Ended,
                winit::event::TouchPhase::Cancelled => gesture::Phase::Cancelled,
            };
            let delta = gesture::Delta {
                x: physical_delta.x,
                y: physical_delta.y,
            };
            Some(Event::Gesture(gesture::Event::Pan { delta, phase }))
        }
        WindowEvent::RotationGesture {
            delta,
            phase: touch_phase,
            ..
        } => {
            let phase = match touch_phase {
                winit::event::TouchPhase::Started => gesture::Phase::Started,
                winit::event::TouchPhase::Moved => gesture::Phase::Moved,
                winit::event::TouchPhase::Ended => gesture::Phase::Ended,
                winit::event::TouchPhase::Cancelled => gesture::Phase::Cancelled,
            };
            Some(Event::Gesture(gesture::Event::Rotate { delta, phase }))
        }
        WindowEvent::DoubleTapGesture { .. } => Some(Event::Gesture(gesture::Event::DoubleTap)),
        // Ignore keyboard presses/releases during window focus/unfocus
        WindowEvent::KeyboardInput { is_synthetic, .. } if is_synthetic => None,
        WindowEvent::KeyboardInput { event, .. } => Some(Event::Keyboard({
            let key = {
                #[cfg(not(target_arch = "wasm32"))]
                {
                    use winit::platform::modifier_supplement::KeyEventExtModifierSupplement;
                    event.key_without_modifiers()
                }

                #[cfg(target_arch = "wasm32")]
                {
                    // TODO: Fix inconsistent API on Wasm
                    event.logical_key.clone()
                }
            };

            let text = {
                #[cfg(not(target_arch = "wasm32"))]
                {
                    use crate::core::SmolStr;
                    use winit::platform::modifier_supplement::KeyEventExtModifierSupplement;

                    event.text_with_all_modifiers().map(SmolStr::new)
                }

                #[cfg(target_arch = "wasm32")]
                {
                    // TODO: Fix inconsistent API on Wasm
                    event.text
                }
            }
            .filter(|text| !text.as_str().chars().any(is_private_use));

            let winit::event::KeyEvent {
                state,
                location,
                logical_key,
                physical_key,
                repeat,
                ..
            } = event;

            let key = self::key(key);
            let modified_key = self::key(logical_key);
            let physical_key = self::physical_key(physical_key);
            let modifiers = self::modifiers(modifiers);

            let location = match location {
                winit::keyboard::KeyLocation::Standard => keyboard::Location::Standard,
                winit::keyboard::KeyLocation::Left => keyboard::Location::Left,
                winit::keyboard::KeyLocation::Right => keyboard::Location::Right,
                winit::keyboard::KeyLocation::Numpad => keyboard::Location::Numpad,
            };

            match state {
                winit::event::ElementState::Pressed => keyboard::Event::KeyPressed {
                    key,
                    modified_key,
                    physical_key,
                    modifiers,
                    location,
                    text,
                    repeat,
                },
                winit::event::ElementState::Released => keyboard::Event::KeyReleased {
                    key,
                    modified_key,
                    physical_key,
                    modifiers,
                    location,
                },
            }
        })),
        WindowEvent::ModifiersChanged(new_modifiers) => Some(Event::Keyboard(
            keyboard::Event::ModifiersChanged(self::modifiers(new_modifiers.state())),
        )),
        WindowEvent::Ime(event) => Some(Event::InputMethod(match event {
            Ime::Enabled => input_method::Event::Opened,
            Ime::Preedit(content, size) => {
                input_method::Event::Preedit(content, size.map(|(start, end)| start..end))
            }
            Ime::Commit(content) => input_method::Event::Commit(content),
            Ime::Disabled => input_method::Event::Closed,
        })),
        WindowEvent::Focused(focused) => Some(Event::Window(if focused {
            window::Event::Focused
        } else {
            window::Event::Unfocused
        })),
        WindowEvent::HoveredFile(path) => {
            Some(Event::Window(window::Event::FileHovered(path.clone())))
        }
        WindowEvent::DroppedFile(path) => {
            Some(Event::Window(window::Event::FileDropped(path.clone())))
        }
        WindowEvent::HoveredFileCancelled => Some(Event::Window(window::Event::FilesHoveredLeft)),
        WindowEvent::Touch(touch) => Some(Event::Touch(touch_event(touch, scale_factor))),
        WindowEvent::Moved(position) => {
            let winit::dpi::LogicalPosition { x, y } = position.to_logical(f64::from(scale_factor));

            Some(Event::Window(window::Event::Moved(Point::new(x, y))))
        }
        WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
            Some(Event::Window(window::Event::Rescaled(scale_factor as f32)))
        }
        _ => None,
    }
}

/// Converts a winit device event into an iced event, if it maps to one.
///
/// Only raw mouse motion is converted, into [`mouse::Event::RawMotion`].
pub fn device_event(event: &winit::event::DeviceEvent) -> Option<Event> {
    match event {
        winit::event::DeviceEvent::MouseMotion { delta: (x, y) } => {
            Some(Event::Mouse(mouse::Event::RawMotion {
                delta: Vector::new(*x as f32, *y as f32),
            }))
        }
        _ => None,
    }
}

/// Converts a [`window::Level`] into a [`winit`] window level.
///
/// [`winit`]: https://github.com/rust-windowing/winit
pub fn window_level(level: window::Level) -> winit::window::WindowLevel {
    match level {
        window::Level::Normal => winit::window::WindowLevel::Normal,
        window::Level::AlwaysOnBottom => winit::window::WindowLevel::AlwaysOnBottom,
        window::Level::AlwaysOnTop => winit::window::WindowLevel::AlwaysOnTop,
    }
}

/// Converts a [`window::CursorGrab`] into its [`winit`] equivalent.
///
/// [`winit`]: https://github.com/rust-windowing/winit
pub fn cursor_grab(grab: window::CursorGrab) -> winit::window::CursorGrabMode {
    match grab {
        window::CursorGrab::None => winit::window::CursorGrabMode::None,
        window::CursorGrab::Confined => winit::window::CursorGrabMode::Confined,
        window::CursorGrab::Locked => winit::window::CursorGrabMode::Locked,
    }
}

/// Converts an [`iced::Point`] into a [`winit`] logical position for a given monitor.
///
/// [`winit`]: https://github.com/rust-windowing/winit
pub fn position_on_monitor(
    monitor: Option<&winit::monitor::MonitorHandle>,
    position: Point,
) -> winit::dpi::Position {
    let position = winit::dpi::Position::Logical(winit::dpi::LogicalPosition {
        x: f64::from(position.x),
        y: f64::from(position.y),
    });

    if let Some(monitor) = monitor {
        let start = monitor.position();
        let position: winit::dpi::PhysicalPosition<i32> =
            position.to_physical(monitor.scale_factor());

        winit::dpi::Position::Physical(winit::dpi::PhysicalPosition {
            x: position.x + start.x,
            y: position.y + start.y,
        })
    } else {
        position
    }
}

/// Converts a [`window::Position`] into a [`winit`] logical position for a given monitor.
///
/// [`winit`]: https://github.com/rust-windowing/winit
pub fn position(
    monitor: Option<&winit::monitor::MonitorHandle>,
    size: Size,
    position: window::Position,
) -> Option<winit::dpi::Position> {
    match position {
        window::Position::Default => None,
        // The requested monitor index has already been fetched from the event loop and placed in `monitor`.
        // So there is no use for the monitor index here.
        window::Position::Specific(position) => {
            Some(position_on_monitor(monitor, position.position))
        }
        window::Position::Centered => {
            if let Some(monitor) = monitor {
                let (start, resolution) = (monitor.position(), monitor.size());

                let centered = centering::centered_on_monitor(
                    crate::core::Rectangle {
                        x: f64::from(start.x),
                        y: f64::from(start.y),
                        width: f64::from(resolution.width),
                        height: f64::from(resolution.height),
                    },
                    centering::physical_size(size, monitor.scale_factor()),
                );

                Some(winit::dpi::Position::Physical(
                    winit::dpi::PhysicalPosition {
                        x: centered.x.round() as i32,
                        y: centered.y.round() as i32,
                    },
                ))
            } else {
                None
            }
        }
    }
}

/// Converts a [`window::Mode`] into a [`winit`] fullscreen mode.
///
/// [`winit`]: https://github.com/rust-windowing/winit
pub fn fullscreen(
    monitor: Option<winit::monitor::MonitorHandle>,
    mode: window::Mode,
) -> Option<winit::window::Fullscreen> {
    match mode {
        window::Mode::Windowed | window::Mode::Hidden => None,
        window::Mode::Fullscreen => Some(winit::window::Fullscreen::Borderless(monitor)),
    }
}

/// Converts a [`window::Mode`] into a visibility flag.
pub fn visible(mode: window::Mode) -> bool {
    match mode {
        window::Mode::Windowed | window::Mode::Fullscreen => true,
        window::Mode::Hidden => false,
    }
}

/// Converts a [`winit`] fullscreen mode into a [`window::Mode`].
///
/// [`winit`]: https://github.com/rust-windowing/winit
pub fn mode(mode: Option<winit::window::Fullscreen>) -> window::Mode {
    match mode {
        None => window::Mode::Windowed,
        Some(_) => window::Mode::Fullscreen,
    }
}

/// Converts a [`winit`] window theme into a [`theme::Mode`].
///
/// [`winit`]: https://github.com/rust-windowing/winit
pub fn theme_mode(theme: winit::window::Theme) -> theme::Mode {
    match theme {
        winit::window::Theme::Light => theme::Mode::Light,
        winit::window::Theme::Dark => theme::Mode::Dark,
    }
}

/// Converts an optional title bar colour into sRGB bytes; alpha is ignored.
///
/// `None` stays `None`: the system default.
pub fn title_color_rgb(color: Option<crate::core::Color>) -> Option<[u8; 3]> {
    color.map(|color| {
        let [r, g, b, _] = color.into_rgba8();
        [r, g, b]
    })
}

/// Converts a [`theme::Mode`] into a window theme.
///
/// [`winit`]: https://github.com/rust-windowing/winit
pub fn window_theme(mode: theme::Mode) -> Option<winit::window::Theme> {
    match mode {
        theme::Mode::None => None,
        theme::Mode::Light => Some(winit::window::Theme::Light),
        theme::Mode::Dark => Some(winit::window::Theme::Dark),
    }
}

/// Converts an iterator of  [`winit`] monitor handles and the primary monitor handle into a [`window::MonitorList`].
///
/// [`winit`]: https://github.com/rust-windowing/winit
pub fn monitor_list(
    handles: impl Iterator<Item = winit::monitor::MonitorHandle>,
    primary_monitor: Option<winit::monitor::MonitorHandle>,
) -> window::MonitorList {
    build_monitor_list(handles, primary_monitor.as_ref(), monitor)
}

/// Builds a [`window::MonitorList`], flagging the handle equal to `primary_monitor`.
fn build_monitor_list<T: PartialEq>(
    handles: impl Iterator<Item = T>,
    primary_monitor: Option<&T>,
    mut convert: impl FnMut(T) -> MonitorData,
) -> window::MonitorList {
    let mut list = MonitorList::empty();
    for handle in handles {
        let is_primary = is_primary_monitor(&handle, primary_monitor);

        list.add_monitor(is_primary, convert(handle));
    }
    list
}

/// Returns whether `handle` is the primary monitor, if there is one.
fn is_primary_monitor<T: PartialEq>(handle: &T, primary_monitor: Option<&T>) -> bool {
    primary_monitor == Some(handle)
}

/// Converts a [`winit`] monitor handle into a [`window::MonitorData`] by reading all relevant monitor properties.
///
/// [`winit`]: https://github.com/rust-windowing/winit
pub fn monitor(handle: winit::monitor::MonitorHandle) -> MonitorData {
    let physical_size = handle.size();
    let physical_size = Size {
        width: physical_size.width,
        height: physical_size.height,
    };
    let scale_factor = handle.scale_factor();
    let name = handle.name();
    let refresh_rate_millihertz = handle.refresh_rate_millihertz();

    MonitorData::new(physical_size, scale_factor, name, refresh_rate_millihertz)
}

/// Converts a [`mouse::Interaction`] into a [`winit`] cursor icon.
///
/// Returns `None` for [`mouse::Interaction::Hidden`], meaning the cursor is
/// hidden, and for [`mouse::Interaction::Custom`], whose cursor only the
/// runner that created it can set.
///
/// [`winit`]: https://github.com/rust-windowing/winit
pub fn mouse_interaction(interaction: mouse::Interaction) -> Option<winit::window::CursorIcon> {
    use mouse::Interaction;

    let icon = match interaction {
        Interaction::Hidden => {
            return None;
        }
        Interaction::None | Interaction::Idle => winit::window::CursorIcon::Default,
        Interaction::ContextMenu => winit::window::CursorIcon::ContextMenu,
        Interaction::Help => winit::window::CursorIcon::Help,
        Interaction::Pointer => winit::window::CursorIcon::Pointer,
        Interaction::Progress => winit::window::CursorIcon::Progress,
        Interaction::Wait => winit::window::CursorIcon::Wait,
        Interaction::Cell => winit::window::CursorIcon::Cell,
        Interaction::Crosshair => winit::window::CursorIcon::Crosshair,
        Interaction::Text => winit::window::CursorIcon::Text,
        Interaction::Alias => winit::window::CursorIcon::Alias,
        Interaction::Copy => winit::window::CursorIcon::Copy,
        Interaction::Move => winit::window::CursorIcon::Move,
        Interaction::NoDrop => winit::window::CursorIcon::NoDrop,
        Interaction::NotAllowed => winit::window::CursorIcon::NotAllowed,
        Interaction::Grab => winit::window::CursorIcon::Grab,
        Interaction::Grabbing => winit::window::CursorIcon::Grabbing,
        Interaction::ResizingHorizontally => winit::window::CursorIcon::EwResize,
        Interaction::ResizingVertically => winit::window::CursorIcon::NsResize,
        Interaction::ResizingDiagonallyUp => winit::window::CursorIcon::NeswResize,
        Interaction::ResizingDiagonallyDown => winit::window::CursorIcon::NwseResize,
        Interaction::ResizingColumn => winit::window::CursorIcon::ColResize,
        Interaction::ResizingRow => winit::window::CursorIcon::RowResize,
        Interaction::AllScroll => winit::window::CursorIcon::AllScroll,
        Interaction::ZoomIn => winit::window::CursorIcon::ZoomIn,
        Interaction::ZoomOut => winit::window::CursorIcon::ZoomOut,
        Interaction::Custom(_) => return None,
    };

    Some(icon)
}

/// Converts a `MouseButton` from [`winit`] to an [`iced`] mouse button.
///
/// [`winit`]: https://github.com/rust-windowing/winit
/// [`iced`]: https://github.com/iced-rs/iced/tree/0.12
pub fn mouse_button(mouse_button: winit::event::MouseButton) -> mouse::Button {
    match mouse_button {
        winit::event::MouseButton::Left => mouse::Button::Left,
        winit::event::MouseButton::Right => mouse::Button::Right,
        winit::event::MouseButton::Middle => mouse::Button::Middle,
        winit::event::MouseButton::Back => mouse::Button::Back,
        winit::event::MouseButton::Forward => mouse::Button::Forward,
        winit::event::MouseButton::Other(other) => mouse::Button::Other(other),
    }
}

/// Converts some `ModifiersState` from [`winit`] to an [`iced`] modifiers
/// state.
///
/// [`winit`]: https://github.com/rust-windowing/winit
/// [`iced`]: https://github.com/iced-rs/iced/tree/0.12
pub fn modifiers(modifiers: winit::keyboard::ModifiersState) -> keyboard::Modifiers {
    let mut result = keyboard::Modifiers::empty();

    result.set(keyboard::Modifiers::SHIFT, modifiers.shift_key());
    result.set(keyboard::Modifiers::CTRL, modifiers.control_key());
    result.set(keyboard::Modifiers::ALT, modifiers.alt_key());
    result.set(keyboard::Modifiers::LOGO, modifiers.super_key());

    result
}

/// Converts a physical cursor position into a logical `Point`.
pub fn cursor_position(position: winit::dpi::PhysicalPosition<f64>, scale_factor: f32) -> Point {
    let logical_position = position.to_logical(f64::from(scale_factor));

    Point::new(logical_position.x, logical_position.y)
}

/// Converts a `Touch` from [`winit`] to an [`iced`] touch event.
///
/// [`winit`]: https://github.com/rust-windowing/winit
/// [`iced`]: https://github.com/iced-rs/iced/tree/0.12
pub fn touch_event(touch: winit::event::Touch, scale_factor: f32) -> touch::Event {
    let id = touch::Finger(touch.id);
    let position = {
        let location = touch.location.to_logical::<f64>(f64::from(scale_factor));

        Point::new(location.x as f32, location.y as f32)
    };

    match touch.phase {
        winit::event::TouchPhase::Started => touch::Event::FingerPressed { id, position },
        winit::event::TouchPhase::Moved => touch::Event::FingerMoved { id, position },
        winit::event::TouchPhase::Ended => touch::Event::FingerLifted { id, position },
        winit::event::TouchPhase::Cancelled => touch::Event::FingerLost { id, position },
    }
}

/// Converts a `Key` from [`winit`] to an [`iced`] key.
///
/// [`winit`]: https://github.com/rust-windowing/winit
/// [`iced`]: https://github.com/iced-rs/iced/tree/0.12
pub fn key(key: winit::keyboard::Key) -> keyboard::Key {
    use keyboard::key::Named;
    use winit::keyboard::NamedKey;

    match key {
        winit::keyboard::Key::Character(c) => keyboard::Key::Character(c),
        winit::keyboard::Key::Named(named_key) => keyboard::Key::Named(match named_key {
            NamedKey::Alt => Named::Alt,
            NamedKey::AltGraph => Named::AltGraph,
            NamedKey::CapsLock => Named::CapsLock,
            NamedKey::Control => Named::Control,
            NamedKey::Fn => Named::Fn,
            NamedKey::FnLock => Named::FnLock,
            NamedKey::NumLock => Named::NumLock,
            NamedKey::ScrollLock => Named::ScrollLock,
            NamedKey::Shift => Named::Shift,
            NamedKey::Symbol => Named::Symbol,
            NamedKey::SymbolLock => Named::SymbolLock,
            NamedKey::Meta => Named::Meta,
            NamedKey::Hyper => Named::Hyper,
            NamedKey::Super => Named::Super,
            NamedKey::Enter => Named::Enter,
            NamedKey::Tab => Named::Tab,
            NamedKey::Space => Named::Space,
            NamedKey::ArrowDown => Named::ArrowDown,
            NamedKey::ArrowLeft => Named::ArrowLeft,
            NamedKey::ArrowRight => Named::ArrowRight,
            NamedKey::ArrowUp => Named::ArrowUp,
            NamedKey::End => Named::End,
            NamedKey::Home => Named::Home,
            NamedKey::PageDown => Named::PageDown,
            NamedKey::PageUp => Named::PageUp,
            NamedKey::Backspace => Named::Backspace,
            NamedKey::Clear => Named::Clear,
            NamedKey::Copy => Named::Copy,
            NamedKey::CrSel => Named::CrSel,
            NamedKey::Cut => Named::Cut,
            NamedKey::Delete => Named::Delete,
            NamedKey::EraseEof => Named::EraseEof,
            NamedKey::ExSel => Named::ExSel,
            NamedKey::Insert => Named::Insert,
            NamedKey::Paste => Named::Paste,
            NamedKey::Redo => Named::Redo,
            NamedKey::Undo => Named::Undo,
            NamedKey::Accept => Named::Accept,
            NamedKey::Again => Named::Again,
            NamedKey::Attn => Named::Attn,
            NamedKey::Cancel => Named::Cancel,
            NamedKey::ContextMenu => Named::ContextMenu,
            NamedKey::Escape => Named::Escape,
            NamedKey::Execute => Named::Execute,
            NamedKey::Find => Named::Find,
            NamedKey::Help => Named::Help,
            NamedKey::Pause => Named::Pause,
            NamedKey::Play => Named::Play,
            NamedKey::Props => Named::Props,
            NamedKey::Select => Named::Select,
            NamedKey::ZoomIn => Named::ZoomIn,
            NamedKey::ZoomOut => Named::ZoomOut,
            NamedKey::BrightnessDown => Named::BrightnessDown,
            NamedKey::BrightnessUp => Named::BrightnessUp,
            NamedKey::Eject => Named::Eject,
            NamedKey::LogOff => Named::LogOff,
            NamedKey::Power => Named::Power,
            NamedKey::PowerOff => Named::PowerOff,
            NamedKey::PrintScreen => Named::PrintScreen,
            NamedKey::Hibernate => Named::Hibernate,
            NamedKey::Standby => Named::Standby,
            NamedKey::WakeUp => Named::WakeUp,
            NamedKey::AllCandidates => Named::AllCandidates,
            NamedKey::Alphanumeric => Named::Alphanumeric,
            NamedKey::CodeInput => Named::CodeInput,
            NamedKey::Compose => Named::Compose,
            NamedKey::Convert => Named::Convert,
            NamedKey::FinalMode => Named::FinalMode,
            NamedKey::GroupFirst => Named::GroupFirst,
            NamedKey::GroupLast => Named::GroupLast,
            NamedKey::GroupNext => Named::GroupNext,
            NamedKey::GroupPrevious => Named::GroupPrevious,
            NamedKey::ModeChange => Named::ModeChange,
            NamedKey::NextCandidate => Named::NextCandidate,
            NamedKey::NonConvert => Named::NonConvert,
            NamedKey::PreviousCandidate => Named::PreviousCandidate,
            NamedKey::Process => Named::Process,
            NamedKey::SingleCandidate => Named::SingleCandidate,
            NamedKey::HangulMode => Named::HangulMode,
            NamedKey::HanjaMode => Named::HanjaMode,
            NamedKey::JunjaMode => Named::JunjaMode,
            NamedKey::Eisu => Named::Eisu,
            NamedKey::Hankaku => Named::Hankaku,
            NamedKey::Hiragana => Named::Hiragana,
            NamedKey::HiraganaKatakana => Named::HiraganaKatakana,
            NamedKey::KanaMode => Named::KanaMode,
            NamedKey::KanjiMode => Named::KanjiMode,
            NamedKey::Katakana => Named::Katakana,
            NamedKey::Romaji => Named::Romaji,
            NamedKey::Zenkaku => Named::Zenkaku,
            NamedKey::ZenkakuHankaku => Named::ZenkakuHankaku,
            NamedKey::Soft1 => Named::Soft1,
            NamedKey::Soft2 => Named::Soft2,
            NamedKey::Soft3 => Named::Soft3,
            NamedKey::Soft4 => Named::Soft4,
            NamedKey::ChannelDown => Named::ChannelDown,
            NamedKey::ChannelUp => Named::ChannelUp,
            NamedKey::Close => Named::Close,
            NamedKey::MailForward => Named::MailForward,
            NamedKey::MailReply => Named::MailReply,
            NamedKey::MailSend => Named::MailSend,
            NamedKey::MediaClose => Named::MediaClose,
            NamedKey::MediaFastForward => Named::MediaFastForward,
            NamedKey::MediaPause => Named::MediaPause,
            NamedKey::MediaPlay => Named::MediaPlay,
            NamedKey::MediaPlayPause => Named::MediaPlayPause,
            NamedKey::MediaRecord => Named::MediaRecord,
            NamedKey::MediaRewind => Named::MediaRewind,
            NamedKey::MediaStop => Named::MediaStop,
            NamedKey::MediaTrackNext => Named::MediaTrackNext,
            NamedKey::MediaTrackPrevious => Named::MediaTrackPrevious,
            NamedKey::New => Named::New,
            NamedKey::Open => Named::Open,
            NamedKey::Print => Named::Print,
            NamedKey::Save => Named::Save,
            NamedKey::SpellCheck => Named::SpellCheck,
            NamedKey::Key11 => Named::Key11,
            NamedKey::Key12 => Named::Key12,
            NamedKey::AudioBalanceLeft => Named::AudioBalanceLeft,
            NamedKey::AudioBalanceRight => Named::AudioBalanceRight,
            NamedKey::AudioBassBoostDown => Named::AudioBassBoostDown,
            NamedKey::AudioBassBoostToggle => Named::AudioBassBoostToggle,
            NamedKey::AudioBassBoostUp => Named::AudioBassBoostUp,
            NamedKey::AudioFaderFront => Named::AudioFaderFront,
            NamedKey::AudioFaderRear => Named::AudioFaderRear,
            NamedKey::AudioSurroundModeNext => Named::AudioSurroundModeNext,
            NamedKey::AudioTrebleDown => Named::AudioTrebleDown,
            NamedKey::AudioTrebleUp => Named::AudioTrebleUp,
            NamedKey::AudioVolumeDown => Named::AudioVolumeDown,
            NamedKey::AudioVolumeUp => Named::AudioVolumeUp,
            NamedKey::AudioVolumeMute => Named::AudioVolumeMute,
            NamedKey::MicrophoneToggle => Named::MicrophoneToggle,
            NamedKey::MicrophoneVolumeDown => Named::MicrophoneVolumeDown,
            NamedKey::MicrophoneVolumeUp => Named::MicrophoneVolumeUp,
            NamedKey::MicrophoneVolumeMute => Named::MicrophoneVolumeMute,
            NamedKey::SpeechCorrectionList => Named::SpeechCorrectionList,
            NamedKey::SpeechInputToggle => Named::SpeechInputToggle,
            NamedKey::LaunchApplication1 => Named::LaunchApplication1,
            NamedKey::LaunchApplication2 => Named::LaunchApplication2,
            NamedKey::LaunchCalendar => Named::LaunchCalendar,
            NamedKey::LaunchContacts => Named::LaunchContacts,
            NamedKey::LaunchMail => Named::LaunchMail,
            NamedKey::LaunchMediaPlayer => Named::LaunchMediaPlayer,
            NamedKey::LaunchMusicPlayer => Named::LaunchMusicPlayer,
            NamedKey::LaunchPhone => Named::LaunchPhone,
            NamedKey::LaunchScreenSaver => Named::LaunchScreenSaver,
            NamedKey::LaunchSpreadsheet => Named::LaunchSpreadsheet,
            NamedKey::LaunchWebBrowser => Named::LaunchWebBrowser,
            NamedKey::LaunchWebCam => Named::LaunchWebCam,
            NamedKey::LaunchWordProcessor => Named::LaunchWordProcessor,
            NamedKey::BrowserBack => Named::BrowserBack,
            NamedKey::BrowserFavorites => Named::BrowserFavorites,
            NamedKey::BrowserForward => Named::BrowserForward,
            NamedKey::BrowserHome => Named::BrowserHome,
            NamedKey::BrowserRefresh => Named::BrowserRefresh,
            NamedKey::BrowserSearch => Named::BrowserSearch,
            NamedKey::BrowserStop => Named::BrowserStop,
            NamedKey::AppSwitch => Named::AppSwitch,
            NamedKey::Call => Named::Call,
            NamedKey::Camera => Named::Camera,
            NamedKey::CameraFocus => Named::CameraFocus,
            NamedKey::EndCall => Named::EndCall,
            NamedKey::GoBack => Named::GoBack,
            NamedKey::GoHome => Named::GoHome,
            NamedKey::HeadsetHook => Named::HeadsetHook,
            NamedKey::LastNumberRedial => Named::LastNumberRedial,
            NamedKey::Notification => Named::Notification,
            NamedKey::MannerMode => Named::MannerMode,
            NamedKey::VoiceDial => Named::VoiceDial,
            NamedKey::TV => Named::TV,
            NamedKey::TV3DMode => Named::TV3DMode,
            NamedKey::TVAntennaCable => Named::TVAntennaCable,
            NamedKey::TVAudioDescription => Named::TVAudioDescription,
            NamedKey::TVAudioDescriptionMixDown => Named::TVAudioDescriptionMixDown,
            NamedKey::TVAudioDescriptionMixUp => Named::TVAudioDescriptionMixUp,
            NamedKey::TVContentsMenu => Named::TVContentsMenu,
            NamedKey::TVDataService => Named::TVDataService,
            NamedKey::TVInput => Named::TVInput,
            NamedKey::TVInputComponent1 => Named::TVInputComponent1,
            NamedKey::TVInputComponent2 => Named::TVInputComponent2,
            NamedKey::TVInputComposite1 => Named::TVInputComposite1,
            NamedKey::TVInputComposite2 => Named::TVInputComposite2,
            NamedKey::TVInputHDMI1 => Named::TVInputHDMI1,
            NamedKey::TVInputHDMI2 => Named::TVInputHDMI2,
            NamedKey::TVInputHDMI3 => Named::TVInputHDMI3,
            NamedKey::TVInputHDMI4 => Named::TVInputHDMI4,
            NamedKey::TVInputVGA1 => Named::TVInputVGA1,
            NamedKey::TVMediaContext => Named::TVMediaContext,
            NamedKey::TVNetwork => Named::TVNetwork,
            NamedKey::TVNumberEntry => Named::TVNumberEntry,
            NamedKey::TVPower => Named::TVPower,
            NamedKey::TVRadioService => Named::TVRadioService,
            NamedKey::TVSatellite => Named::TVSatellite,
            NamedKey::TVSatelliteBS => Named::TVSatelliteBS,
            NamedKey::TVSatelliteCS => Named::TVSatelliteCS,
            NamedKey::TVSatelliteToggle => Named::TVSatelliteToggle,
            NamedKey::TVTerrestrialAnalog => Named::TVTerrestrialAnalog,
            NamedKey::TVTerrestrialDigital => Named::TVTerrestrialDigital,
            NamedKey::TVTimer => Named::TVTimer,
            NamedKey::AVRInput => Named::AVRInput,
            NamedKey::AVRPower => Named::AVRPower,
            NamedKey::ColorF0Red => Named::ColorF0Red,
            NamedKey::ColorF1Green => Named::ColorF1Green,
            NamedKey::ColorF2Yellow => Named::ColorF2Yellow,
            NamedKey::ColorF3Blue => Named::ColorF3Blue,
            NamedKey::ColorF4Grey => Named::ColorF4Grey,
            NamedKey::ColorF5Brown => Named::ColorF5Brown,
            NamedKey::ClosedCaptionToggle => Named::ClosedCaptionToggle,
            NamedKey::Dimmer => Named::Dimmer,
            NamedKey::DisplaySwap => Named::DisplaySwap,
            NamedKey::DVR => Named::DVR,
            NamedKey::Exit => Named::Exit,
            NamedKey::FavoriteClear0 => Named::FavoriteClear0,
            NamedKey::FavoriteClear1 => Named::FavoriteClear1,
            NamedKey::FavoriteClear2 => Named::FavoriteClear2,
            NamedKey::FavoriteClear3 => Named::FavoriteClear3,
            NamedKey::FavoriteRecall0 => Named::FavoriteRecall0,
            NamedKey::FavoriteRecall1 => Named::FavoriteRecall1,
            NamedKey::FavoriteRecall2 => Named::FavoriteRecall2,
            NamedKey::FavoriteRecall3 => Named::FavoriteRecall3,
            NamedKey::FavoriteStore0 => Named::FavoriteStore0,
            NamedKey::FavoriteStore1 => Named::FavoriteStore1,
            NamedKey::FavoriteStore2 => Named::FavoriteStore2,
            NamedKey::FavoriteStore3 => Named::FavoriteStore3,
            NamedKey::Guide => Named::Guide,
            NamedKey::GuideNextDay => Named::GuideNextDay,
            NamedKey::GuidePreviousDay => Named::GuidePreviousDay,
            NamedKey::Info => Named::Info,
            NamedKey::InstantReplay => Named::InstantReplay,
            NamedKey::Link => Named::Link,
            NamedKey::ListProgram => Named::ListProgram,
            NamedKey::LiveContent => Named::LiveContent,
            NamedKey::Lock => Named::Lock,
            NamedKey::MediaApps => Named::MediaApps,
            NamedKey::MediaAudioTrack => Named::MediaAudioTrack,
            NamedKey::MediaLast => Named::MediaLast,
            NamedKey::MediaSkipBackward => Named::MediaSkipBackward,
            NamedKey::MediaSkipForward => Named::MediaSkipForward,
            NamedKey::MediaStepBackward => Named::MediaStepBackward,
            NamedKey::MediaStepForward => Named::MediaStepForward,
            NamedKey::MediaTopMenu => Named::MediaTopMenu,
            NamedKey::NavigateIn => Named::NavigateIn,
            NamedKey::NavigateNext => Named::NavigateNext,
            NamedKey::NavigateOut => Named::NavigateOut,
            NamedKey::NavigatePrevious => Named::NavigatePrevious,
            NamedKey::NextFavoriteChannel => Named::NextFavoriteChannel,
            NamedKey::NextUserProfile => Named::NextUserProfile,
            NamedKey::OnDemand => Named::OnDemand,
            NamedKey::Pairing => Named::Pairing,
            NamedKey::PinPDown => Named::PinPDown,
            NamedKey::PinPMove => Named::PinPMove,
            NamedKey::PinPToggle => Named::PinPToggle,
            NamedKey::PinPUp => Named::PinPUp,
            NamedKey::PlaySpeedDown => Named::PlaySpeedDown,
            NamedKey::PlaySpeedReset => Named::PlaySpeedReset,
            NamedKey::PlaySpeedUp => Named::PlaySpeedUp,
            NamedKey::RandomToggle => Named::RandomToggle,
            NamedKey::RcLowBattery => Named::RcLowBattery,
            NamedKey::RecordSpeedNext => Named::RecordSpeedNext,
            NamedKey::RfBypass => Named::RfBypass,
            NamedKey::ScanChannelsToggle => Named::ScanChannelsToggle,
            NamedKey::ScreenModeNext => Named::ScreenModeNext,
            NamedKey::Settings => Named::Settings,
            NamedKey::SplitScreenToggle => Named::SplitScreenToggle,
            NamedKey::STBInput => Named::STBInput,
            NamedKey::STBPower => Named::STBPower,
            NamedKey::Subtitle => Named::Subtitle,
            NamedKey::Teletext => Named::Teletext,
            NamedKey::VideoModeNext => Named::VideoModeNext,
            NamedKey::Wink => Named::Wink,
            NamedKey::ZoomToggle => Named::ZoomToggle,
            NamedKey::F1 => Named::F1,
            NamedKey::F2 => Named::F2,
            NamedKey::F3 => Named::F3,
            NamedKey::F4 => Named::F4,
            NamedKey::F5 => Named::F5,
            NamedKey::F6 => Named::F6,
            NamedKey::F7 => Named::F7,
            NamedKey::F8 => Named::F8,
            NamedKey::F9 => Named::F9,
            NamedKey::F10 => Named::F10,
            NamedKey::F11 => Named::F11,
            NamedKey::F12 => Named::F12,
            NamedKey::F13 => Named::F13,
            NamedKey::F14 => Named::F14,
            NamedKey::F15 => Named::F15,
            NamedKey::F16 => Named::F16,
            NamedKey::F17 => Named::F17,
            NamedKey::F18 => Named::F18,
            NamedKey::F19 => Named::F19,
            NamedKey::F20 => Named::F20,
            NamedKey::F21 => Named::F21,
            NamedKey::F22 => Named::F22,
            NamedKey::F23 => Named::F23,
            NamedKey::F24 => Named::F24,
            NamedKey::F25 => Named::F25,
            NamedKey::F26 => Named::F26,
            NamedKey::F27 => Named::F27,
            NamedKey::F28 => Named::F28,
            NamedKey::F29 => Named::F29,
            NamedKey::F30 => Named::F30,
            NamedKey::F31 => Named::F31,
            NamedKey::F32 => Named::F32,
            NamedKey::F33 => Named::F33,
            NamedKey::F34 => Named::F34,
            NamedKey::F35 => Named::F35,
            _ => return keyboard::Key::Unidentified,
        }),
        _ => keyboard::Key::Unidentified,
    }
}

/// Converts a `PhysicalKey` from [`winit`] to an [`iced`] physical key.
///
/// [`winit`]: https://github.com/rust-windowing/winit
/// [`iced`]: https://github.com/iced-rs/iced/tree/0.12
pub fn physical_key(physical_key: winit::keyboard::PhysicalKey) -> keyboard::key::Physical {
    match physical_key {
        winit::keyboard::PhysicalKey::Code(code) => {
            key_code(code).map(keyboard::key::Physical::Code).unwrap_or(
                keyboard::key::Physical::Unidentified(keyboard::key::NativeCode::Unidentified),
            )
        }
        winit::keyboard::PhysicalKey::Unidentified(code) => {
            keyboard::key::Physical::Unidentified(native_key_code(code))
        }
    }
}

/// Converts a `KeyCode` from [`winit`] to an [`iced`] key code.
///
/// [`winit`]: https://github.com/rust-windowing/winit
/// [`iced`]: https://github.com/iced-rs/iced/tree/0.12
pub fn key_code(key_code: winit::keyboard::KeyCode) -> Option<keyboard::key::Code> {
    use winit::keyboard::KeyCode;

    Some(match key_code {
        KeyCode::Backquote => keyboard::key::Code::Backquote,
        KeyCode::Backslash => keyboard::key::Code::Backslash,
        KeyCode::BracketLeft => keyboard::key::Code::BracketLeft,
        KeyCode::BracketRight => keyboard::key::Code::BracketRight,
        KeyCode::Comma => keyboard::key::Code::Comma,
        KeyCode::Digit0 => keyboard::key::Code::Digit0,
        KeyCode::Digit1 => keyboard::key::Code::Digit1,
        KeyCode::Digit2 => keyboard::key::Code::Digit2,
        KeyCode::Digit3 => keyboard::key::Code::Digit3,
        KeyCode::Digit4 => keyboard::key::Code::Digit4,
        KeyCode::Digit5 => keyboard::key::Code::Digit5,
        KeyCode::Digit6 => keyboard::key::Code::Digit6,
        KeyCode::Digit7 => keyboard::key::Code::Digit7,
        KeyCode::Digit8 => keyboard::key::Code::Digit8,
        KeyCode::Digit9 => keyboard::key::Code::Digit9,
        KeyCode::Equal => keyboard::key::Code::Equal,
        KeyCode::IntlBackslash => keyboard::key::Code::IntlBackslash,
        KeyCode::IntlRo => keyboard::key::Code::IntlRo,
        KeyCode::IntlYen => keyboard::key::Code::IntlYen,
        KeyCode::KeyA => keyboard::key::Code::KeyA,
        KeyCode::KeyB => keyboard::key::Code::KeyB,
        KeyCode::KeyC => keyboard::key::Code::KeyC,
        KeyCode::KeyD => keyboard::key::Code::KeyD,
        KeyCode::KeyE => keyboard::key::Code::KeyE,
        KeyCode::KeyF => keyboard::key::Code::KeyF,
        KeyCode::KeyG => keyboard::key::Code::KeyG,
        KeyCode::KeyH => keyboard::key::Code::KeyH,
        KeyCode::KeyI => keyboard::key::Code::KeyI,
        KeyCode::KeyJ => keyboard::key::Code::KeyJ,
        KeyCode::KeyK => keyboard::key::Code::KeyK,
        KeyCode::KeyL => keyboard::key::Code::KeyL,
        KeyCode::KeyM => keyboard::key::Code::KeyM,
        KeyCode::KeyN => keyboard::key::Code::KeyN,
        KeyCode::KeyO => keyboard::key::Code::KeyO,
        KeyCode::KeyP => keyboard::key::Code::KeyP,
        KeyCode::KeyQ => keyboard::key::Code::KeyQ,
        KeyCode::KeyR => keyboard::key::Code::KeyR,
        KeyCode::KeyS => keyboard::key::Code::KeyS,
        KeyCode::KeyT => keyboard::key::Code::KeyT,
        KeyCode::KeyU => keyboard::key::Code::KeyU,
        KeyCode::KeyV => keyboard::key::Code::KeyV,
        KeyCode::KeyW => keyboard::key::Code::KeyW,
        KeyCode::KeyX => keyboard::key::Code::KeyX,
        KeyCode::KeyY => keyboard::key::Code::KeyY,
        KeyCode::KeyZ => keyboard::key::Code::KeyZ,
        KeyCode::Minus => keyboard::key::Code::Minus,
        KeyCode::Period => keyboard::key::Code::Period,
        KeyCode::Quote => keyboard::key::Code::Quote,
        KeyCode::Semicolon => keyboard::key::Code::Semicolon,
        KeyCode::Slash => keyboard::key::Code::Slash,
        KeyCode::AltLeft => keyboard::key::Code::AltLeft,
        KeyCode::AltRight => keyboard::key::Code::AltRight,
        KeyCode::Backspace => keyboard::key::Code::Backspace,
        KeyCode::CapsLock => keyboard::key::Code::CapsLock,
        KeyCode::ContextMenu => keyboard::key::Code::ContextMenu,
        KeyCode::ControlLeft => keyboard::key::Code::ControlLeft,
        KeyCode::ControlRight => keyboard::key::Code::ControlRight,
        KeyCode::Enter => keyboard::key::Code::Enter,
        KeyCode::SuperLeft => keyboard::key::Code::SuperLeft,
        KeyCode::SuperRight => keyboard::key::Code::SuperRight,
        KeyCode::ShiftLeft => keyboard::key::Code::ShiftLeft,
        KeyCode::ShiftRight => keyboard::key::Code::ShiftRight,
        KeyCode::Space => keyboard::key::Code::Space,
        KeyCode::Tab => keyboard::key::Code::Tab,
        KeyCode::Convert => keyboard::key::Code::Convert,
        KeyCode::KanaMode => keyboard::key::Code::KanaMode,
        KeyCode::Lang1 => keyboard::key::Code::Lang1,
        KeyCode::Lang2 => keyboard::key::Code::Lang2,
        KeyCode::Lang3 => keyboard::key::Code::Lang3,
        KeyCode::Lang4 => keyboard::key::Code::Lang4,
        KeyCode::Lang5 => keyboard::key::Code::Lang5,
        KeyCode::NonConvert => keyboard::key::Code::NonConvert,
        KeyCode::Delete => keyboard::key::Code::Delete,
        KeyCode::End => keyboard::key::Code::End,
        KeyCode::Help => keyboard::key::Code::Help,
        KeyCode::Home => keyboard::key::Code::Home,
        KeyCode::Insert => keyboard::key::Code::Insert,
        KeyCode::PageDown => keyboard::key::Code::PageDown,
        KeyCode::PageUp => keyboard::key::Code::PageUp,
        KeyCode::ArrowDown => keyboard::key::Code::ArrowDown,
        KeyCode::ArrowLeft => keyboard::key::Code::ArrowLeft,
        KeyCode::ArrowRight => keyboard::key::Code::ArrowRight,
        KeyCode::ArrowUp => keyboard::key::Code::ArrowUp,
        KeyCode::NumLock => keyboard::key::Code::NumLock,
        KeyCode::Numpad0 => keyboard::key::Code::Numpad0,
        KeyCode::Numpad1 => keyboard::key::Code::Numpad1,
        KeyCode::Numpad2 => keyboard::key::Code::Numpad2,
        KeyCode::Numpad3 => keyboard::key::Code::Numpad3,
        KeyCode::Numpad4 => keyboard::key::Code::Numpad4,
        KeyCode::Numpad5 => keyboard::key::Code::Numpad5,
        KeyCode::Numpad6 => keyboard::key::Code::Numpad6,
        KeyCode::Numpad7 => keyboard::key::Code::Numpad7,
        KeyCode::Numpad8 => keyboard::key::Code::Numpad8,
        KeyCode::Numpad9 => keyboard::key::Code::Numpad9,
        KeyCode::NumpadAdd => keyboard::key::Code::NumpadAdd,
        KeyCode::NumpadBackspace => keyboard::key::Code::NumpadBackspace,
        KeyCode::NumpadClear => keyboard::key::Code::NumpadClear,
        KeyCode::NumpadClearEntry => keyboard::key::Code::NumpadClearEntry,
        KeyCode::NumpadComma => keyboard::key::Code::NumpadComma,
        KeyCode::NumpadDecimal => keyboard::key::Code::NumpadDecimal,
        KeyCode::NumpadDivide => keyboard::key::Code::NumpadDivide,
        KeyCode::NumpadEnter => keyboard::key::Code::NumpadEnter,
        KeyCode::NumpadEqual => keyboard::key::Code::NumpadEqual,
        KeyCode::NumpadHash => keyboard::key::Code::NumpadHash,
        KeyCode::NumpadMemoryAdd => keyboard::key::Code::NumpadMemoryAdd,
        KeyCode::NumpadMemoryClear => keyboard::key::Code::NumpadMemoryClear,
        KeyCode::NumpadMemoryRecall => keyboard::key::Code::NumpadMemoryRecall,
        KeyCode::NumpadMemoryStore => keyboard::key::Code::NumpadMemoryStore,
        KeyCode::NumpadMemorySubtract => keyboard::key::Code::NumpadMemorySubtract,
        KeyCode::NumpadMultiply => keyboard::key::Code::NumpadMultiply,
        KeyCode::NumpadParenLeft => keyboard::key::Code::NumpadParenLeft,
        KeyCode::NumpadParenRight => keyboard::key::Code::NumpadParenRight,
        KeyCode::NumpadStar => keyboard::key::Code::NumpadStar,
        KeyCode::NumpadSubtract => keyboard::key::Code::NumpadSubtract,
        KeyCode::Escape => keyboard::key::Code::Escape,
        KeyCode::Fn => keyboard::key::Code::Fn,
        KeyCode::FnLock => keyboard::key::Code::FnLock,
        KeyCode::PrintScreen => keyboard::key::Code::PrintScreen,
        KeyCode::ScrollLock => keyboard::key::Code::ScrollLock,
        KeyCode::Pause => keyboard::key::Code::Pause,
        KeyCode::BrowserBack => keyboard::key::Code::BrowserBack,
        KeyCode::BrowserFavorites => keyboard::key::Code::BrowserFavorites,
        KeyCode::BrowserForward => keyboard::key::Code::BrowserForward,
        KeyCode::BrowserHome => keyboard::key::Code::BrowserHome,
        KeyCode::BrowserRefresh => keyboard::key::Code::BrowserRefresh,
        KeyCode::BrowserSearch => keyboard::key::Code::BrowserSearch,
        KeyCode::BrowserStop => keyboard::key::Code::BrowserStop,
        KeyCode::Eject => keyboard::key::Code::Eject,
        KeyCode::LaunchApp1 => keyboard::key::Code::LaunchApp1,
        KeyCode::LaunchApp2 => keyboard::key::Code::LaunchApp2,
        KeyCode::LaunchMail => keyboard::key::Code::LaunchMail,
        KeyCode::MediaPlayPause => keyboard::key::Code::MediaPlayPause,
        KeyCode::MediaSelect => keyboard::key::Code::MediaSelect,
        KeyCode::MediaStop => keyboard::key::Code::MediaStop,
        KeyCode::MediaTrackNext => keyboard::key::Code::MediaTrackNext,
        KeyCode::MediaTrackPrevious => keyboard::key::Code::MediaTrackPrevious,
        KeyCode::Power => keyboard::key::Code::Power,
        KeyCode::Sleep => keyboard::key::Code::Sleep,
        KeyCode::AudioVolumeDown => keyboard::key::Code::AudioVolumeDown,
        KeyCode::AudioVolumeMute => keyboard::key::Code::AudioVolumeMute,
        KeyCode::AudioVolumeUp => keyboard::key::Code::AudioVolumeUp,
        KeyCode::WakeUp => keyboard::key::Code::WakeUp,
        KeyCode::Meta => keyboard::key::Code::Meta,
        KeyCode::Hyper => keyboard::key::Code::Hyper,
        KeyCode::Turbo => keyboard::key::Code::Turbo,
        KeyCode::Abort => keyboard::key::Code::Abort,
        KeyCode::Resume => keyboard::key::Code::Resume,
        KeyCode::Suspend => keyboard::key::Code::Suspend,
        KeyCode::Again => keyboard::key::Code::Again,
        KeyCode::Copy => keyboard::key::Code::Copy,
        KeyCode::Cut => keyboard::key::Code::Cut,
        KeyCode::Find => keyboard::key::Code::Find,
        KeyCode::Open => keyboard::key::Code::Open,
        KeyCode::Paste => keyboard::key::Code::Paste,
        KeyCode::Props => keyboard::key::Code::Props,
        KeyCode::Select => keyboard::key::Code::Select,
        KeyCode::Undo => keyboard::key::Code::Undo,
        KeyCode::Hiragana => keyboard::key::Code::Hiragana,
        KeyCode::Katakana => keyboard::key::Code::Katakana,
        KeyCode::F1 => keyboard::key::Code::F1,
        KeyCode::F2 => keyboard::key::Code::F2,
        KeyCode::F3 => keyboard::key::Code::F3,
        KeyCode::F4 => keyboard::key::Code::F4,
        KeyCode::F5 => keyboard::key::Code::F5,
        KeyCode::F6 => keyboard::key::Code::F6,
        KeyCode::F7 => keyboard::key::Code::F7,
        KeyCode::F8 => keyboard::key::Code::F8,
        KeyCode::F9 => keyboard::key::Code::F9,
        KeyCode::F10 => keyboard::key::Code::F10,
        KeyCode::F11 => keyboard::key::Code::F11,
        KeyCode::F12 => keyboard::key::Code::F12,
        KeyCode::F13 => keyboard::key::Code::F13,
        KeyCode::F14 => keyboard::key::Code::F14,
        KeyCode::F15 => keyboard::key::Code::F15,
        KeyCode::F16 => keyboard::key::Code::F16,
        KeyCode::F17 => keyboard::key::Code::F17,
        KeyCode::F18 => keyboard::key::Code::F18,
        KeyCode::F19 => keyboard::key::Code::F19,
        KeyCode::F20 => keyboard::key::Code::F20,
        KeyCode::F21 => keyboard::key::Code::F21,
        KeyCode::F22 => keyboard::key::Code::F22,
        KeyCode::F23 => keyboard::key::Code::F23,
        KeyCode::F24 => keyboard::key::Code::F24,
        KeyCode::F25 => keyboard::key::Code::F25,
        KeyCode::F26 => keyboard::key::Code::F26,
        KeyCode::F27 => keyboard::key::Code::F27,
        KeyCode::F28 => keyboard::key::Code::F28,
        KeyCode::F29 => keyboard::key::Code::F29,
        KeyCode::F30 => keyboard::key::Code::F30,
        KeyCode::F31 => keyboard::key::Code::F31,
        KeyCode::F32 => keyboard::key::Code::F32,
        KeyCode::F33 => keyboard::key::Code::F33,
        KeyCode::F34 => keyboard::key::Code::F34,
        KeyCode::F35 => keyboard::key::Code::F35,
        _ => None?,
    })
}

/// Converts a `NativeKeyCode` from [`winit`] to an [`iced`] native key code.
///
/// [`winit`]: https://github.com/rust-windowing/winit
/// [`iced`]: https://github.com/iced-rs/iced/tree/0.12
pub fn native_key_code(
    native_key_code: winit::keyboard::NativeKeyCode,
) -> keyboard::key::NativeCode {
    use winit::keyboard::NativeKeyCode;

    match native_key_code {
        NativeKeyCode::Unidentified => keyboard::key::NativeCode::Unidentified,
        NativeKeyCode::Android(code) => keyboard::key::NativeCode::Android(code),
        NativeKeyCode::MacOS(code) => keyboard::key::NativeCode::MacOS(code),
        NativeKeyCode::Windows(code) => keyboard::key::NativeCode::Windows(code),
        NativeKeyCode::Xkb(code) => keyboard::key::NativeCode::Xkb(code),
    }
}

/// Converts some [`UserAttention`] into its `winit` counterpart.
///
/// [`UserAttention`]: window::UserAttention
pub fn user_attention(user_attention: window::UserAttention) -> winit::window::UserAttentionType {
    match user_attention {
        window::UserAttention::Critical => winit::window::UserAttentionType::Critical,
        window::UserAttention::Informational => winit::window::UserAttentionType::Informational,
    }
}

/// Converts some [`window::Direction`] into a [`winit::window::ResizeDirection`].
pub fn resize_direction(resize_direction: window::Direction) -> winit::window::ResizeDirection {
    match resize_direction {
        window::Direction::North => winit::window::ResizeDirection::North,
        window::Direction::South => winit::window::ResizeDirection::South,
        window::Direction::East => winit::window::ResizeDirection::East,
        window::Direction::West => winit::window::ResizeDirection::West,
        window::Direction::NorthEast => winit::window::ResizeDirection::NorthEast,
        window::Direction::NorthWest => winit::window::ResizeDirection::NorthWest,
        window::Direction::SouthEast => winit::window::ResizeDirection::SouthEast,
        window::Direction::SouthWest => winit::window::ResizeDirection::SouthWest,
    }
}

/// Converts some [`window::Icon`] into its `winit` counterpart.
///
/// Returns `None` if there is an error during the conversion.
pub fn icon(icon: window::Icon) -> Option<winit::window::Icon> {
    let (pixels, size) = icon.into_raw();

    winit::window::Icon::from_rgba(pixels, size.width, size.height).ok()
}

/// Converts some [`input_method::Purpose`] into its `winit` counterpart.
pub fn ime_purpose(purpose: input_method::Purpose) -> winit::window::ImePurpose {
    match purpose {
        input_method::Purpose::Normal => winit::window::ImePurpose::Normal,
        input_method::Purpose::Secure => winit::window::ImePurpose::Password,
        input_method::Purpose::Terminal => winit::window::ImePurpose::Terminal,
    }
}

// See: https://en.wikipedia.org/wiki/Private_Use_Areas
fn is_private_use(c: char) -> bool {
    ('\u{E000}'..='\u{F8FF}').contains(&c)
}

/// Converts a logical title bar region to physical client pixels. Edges are
/// rounded, not the size, so adjacent regions stay adjacent.
#[cfg(any(target_os = "windows", test))]
pub(crate) fn physical_region(
    bounds: crate::core::Rectangle,
    scale_factor: f32,
) -> (
    winit::dpi::PhysicalPosition<i32>,
    winit::dpi::PhysicalSize<u32>,
) {
    let left = (bounds.x * scale_factor).round() as i32;
    let top = (bounds.y * scale_factor).round() as i32;
    let right = ((bounds.x + bounds.width) * scale_factor).round() as i32;
    let bottom = ((bounds.y + bounds.height) * scale_factor).round() as i32;

    (
        winit::dpi::PhysicalPosition::new(left, top),
        winit::dpi::PhysicalSize::new(
            right.saturating_sub(left).max(0) as u32,
            bottom.saturating_sub(top).max(0) as u32,
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::{
        build_monitor_list, device_event, is_primary_monitor, physical_region, title_color_rgb,
        window_theme,
    };
    use crate::core::window::MonitorData;
    use crate::core::{Color, Rectangle, Size, theme};

    #[test]
    fn title_bar_regions_round_edges_to_physical_pixels() {
        let region = |x, y, width, height, scale| {
            let (origin, size) = physical_region(
                Rectangle {
                    x,
                    y,
                    width,
                    height,
                },
                scale,
            );
            (origin.x, origin.y, size.width, size.height)
        };

        assert_eq!(region(40.0, 0.0, 300.0, 32.0, 1.0), (40, 0, 300, 32));
        // 1.25: 0.0..33.0 -> 0..41 (41.25 rounds down), 33.0..133.0 -> 41..166.
        assert_eq!(region(0.0, 0.0, 33.0, 32.0, 1.25), (0, 0, 41, 40));
        assert_eq!(region(33.0, 0.0, 100.0, 32.0, 1.25), (41, 0, 125, 40));
        assert_eq!(region(10.0, 5.0, 0.0, 0.0, 2.0), (20, 10, 0, 0));
    }

    #[test]
    fn title_colors_convert_to_rgb_and_ignore_alpha() {
        assert_eq!(title_color_rgb(None), None);
        assert_eq!(
            title_color_rgb(Some(Color::from_rgba(1.0, 0.0, 0.5, 0.2))),
            Some([255, 0, 128])
        );
    }

    #[test]
    fn theme_mode_maps_to_window_theme_and_system_stays_none() {
        use winit::window::Theme;

        assert_eq!(window_theme(theme::Mode::None), None);
        assert_eq!(window_theme(theme::Mode::Light), Some(Theme::Light));
        assert_eq!(window_theme(theme::Mode::Dark), Some(Theme::Dark));
    }

    #[test]
    fn raw_mouse_motion_converts_to_raw_motion() {
        use crate::core::{Event, Vector, mouse};

        let event = winit::event::DeviceEvent::MouseMotion { delta: (1.5, -2.0) };

        assert_eq!(
            device_event(&event),
            Some(Event::Mouse(mouse::Event::RawMotion {
                delta: Vector::new(1.5, -2.0),
            }))
        );
    }

    #[test]
    fn other_device_events_are_ignored() {
        let event = winit::event::DeviceEvent::Motion {
            axis: 0,
            value: 1.0,
        };

        assert_eq!(device_event(&event), None);
    }

    fn named(id: u32) -> MonitorData {
        MonitorData::new(Size::new(1, 1), 1.0, Some(id.to_string()), None)
    }

    #[test]
    fn monitor_list_flags_only_the_primary_handle() {
        let list = build_monitor_list([10, 20, 30].into_iter(), Some(&20), named);

        let flags: Vec<bool> = list.iter().map(|monitor| monitor.is_primary()).collect();
        assert_eq!(flags, [false, true, false]);
        assert_eq!(
            list.primary().and_then(|m| m.name().map(String::from)),
            Some("20".into())
        );
    }

    #[test]
    fn monitor_list_has_no_primary_without_a_primary_handle() {
        let list = build_monitor_list([10, 20].into_iter(), None, named);

        assert!(list.primary().is_none());
    }

    #[test]
    fn only_the_handle_equal_to_the_primary_one_is_primary() {
        let handles = [10, 20, 30];

        let flags: Vec<bool> = handles
            .iter()
            .map(|handle| is_primary_monitor(handle, Some(&20)))
            .collect();

        assert_eq!(flags, [false, true, false]);
    }

    #[test]
    fn no_handle_is_primary_when_there_is_no_primary_monitor() {
        assert!(
            ![10, 20, 30]
                .iter()
                .any(|handle| is_primary_monitor(handle, None))
        );
    }

    #[test]
    fn a_primary_monitor_that_is_not_in_the_list_flags_nothing() {
        assert!(
            ![10, 20, 30]
                .iter()
                .any(|handle| is_primary_monitor(handle, Some(&99)))
        );
    }
}
