#[cfg(any(not(target_os = "windows"), test))]
mod caption;
pub mod centering;
mod enablement;
mod mode_flags;
mod state;

pub use enablement::{Opening, is_press, passes_when_disabled};

use enablement::Disabled;
use mode_flags::ModeFlags;
use state::State;

pub use crate::core::window::{CursorGrab, Event, Id, RedrawRequest, Settings, cursor};

use crate::Proxy;
use crate::conversion;
use crate::core;
use crate::core::alignment;
use crate::core::input_method;
use crate::core::mouse;
use crate::core::renderer;
use crate::core::shell;
use crate::core::text;
use crate::core::theme;
use crate::core::time::{Duration, Instant};
use crate::core::{Color, InputMethod, Padding, Point, Rectangle, Renderer, Size, Text, Vector};
use crate::graphics::Compositor;
use crate::program::{self, Program};

use winit::dpi::{LogicalPosition, LogicalSize};
use winit::monitor::MonitorHandle;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

pub struct Manager<P, C>
where
    P: Program,
    C: Compositor<Renderer = P::Renderer>,
    P::Theme: theme::Base,
{
    aliases: BTreeMap<winit::window::WindowId, Id>,
    entries: BTreeMap<Id, Window<P, C>>,
    family: Family,
    disabled: Disabled,
    stranded_check_at: Option<Instant>,
    /// Windows being destroyed, and the disabled owner to disable again then.
    owner_to_restore: BTreeMap<winit::window::WindowId, Id>,
}

/// How long after a close the runtime waits for the application to enable
/// another window before it does so itself.
const STRANDED_CHECK_DELAY: Duration = Duration::from_millis(100);

/// What [`Manager::set_enabled`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnabledChange {
    /// No such window is open (yet).
    NotOpen,
    /// The window already was in the requested state.
    Unchanged,
    /// The state changed.
    Changed,
    /// The window was disabled, but it is the last enabled one, so it was not
    /// disabled natively.
    ChangedLast,
}

/// The owner relation between windows.
#[derive(Debug, Default)]
struct Family {
    parents: BTreeMap<Id, Id>,
    /// Windows whose creation was requested but whose owner closed before
    /// they were created.
    cancelled: BTreeSet<Id>,
}

impl Family {
    fn set_parent(&mut self, id: Id, parent: Id) {
        let _ = self.parents.insert(id, parent);
    }

    fn cancel(&mut self, id: Id) {
        let _ = self.cancelled.insert(id);
        self.forget(id);
    }

    /// Cancels the ids in `ids` that have a parent and are not `is_open`.
    fn cancel_pending(&mut self, ids: &[Id], is_open: impl Fn(Id) -> bool) -> Vec<Id> {
        let pending: Vec<Id> = ids
            .iter()
            .copied()
            .filter(|id| self.parents.contains_key(id) && !is_open(*id))
            .collect();

        for &id in &pending {
            self.cancel(id);
        }

        pending
    }

    /// Returns whether the creation of `id` was cancelled, and clears it.
    fn take_cancelled(&mut self, id: Id) -> bool {
        self.cancelled.remove(&id)
    }

    fn forget(&mut self, id: Id) {
        let _ = self.parents.remove(&id);
    }

    /// Returns every window owned by `id`, directly or not, children
    /// before their own parents.
    fn descendants(&self, id: Id) -> Vec<Id> {
        let mut result = Vec::new();

        for (&child, &parent) in &self.parents {
            if parent == id {
                result.extend(self.descendants(child));
                result.push(child);
            }
        }

        result
    }

    /// Returns the owner of `id`, if any.
    fn parent(&self, id: Id) -> Option<Id> {
        self.parents.get(&id).copied()
    }

    /// Returns the window that should take the focus away from the disabled
    /// window `id`: the most recently opened enabled descendant that holds a
    /// lock (its own owner is disabled), else the most recently opened enabled
    /// descendant. Returns `None` if `id` is enabled or has no enabled
    /// descendant, so a disabled window is never a target and two windows
    /// never pass focus back and forth.
    fn focus_redirect(&self, id: Id, is_enabled: impl Fn(Id) -> bool) -> Option<Id> {
        if is_enabled(id) {
            return None;
        }

        // Ids grow with every window opened. If `id` has an enabled
        // descendant, the topmost enabled one in its chain has a disabled
        // owner, so a lock holder always exists and no fallback is needed.
        self.descendants(id)
            .into_iter()
            .filter(|id| is_enabled(*id))
            .filter(|id| self.parent(*id).is_some_and(|owner| !is_enabled(owner)))
            .max()
    }
}

impl<P, C> Manager<P, C>
where
    P: Program,
    C: Compositor<Renderer = P::Renderer>,
    P::Theme: theme::Base,
{
    pub fn new() -> Self {
        Self {
            aliases: BTreeMap::new(),
            entries: BTreeMap::new(),
            family: Family::default(),
            disabled: Disabled::default(),
            stranded_check_at: None,
            owner_to_restore: BTreeMap::new(),
        }
    }

    /// Returns whether the window `id` accepts user input.
    pub fn is_enabled(&self, id: Id) -> bool {
        self.disabled.is_enabled(id)
    }

    /// Returns whether the window with the winit id `id` is disabled.
    pub fn is_disabled_alias(&self, id: winit::window::WindowId) -> bool {
        self.aliases
            .get(&id)
            .is_some_and(|id| !self.disabled.is_enabled(*id))
    }

    /// Enables or disables the window `id`; `pending` tells whether a window
    /// is being created.
    ///
    /// Disabling the last enabled window while none is being created would
    /// leave the user unable to close or save: on Windows a natively disabled
    /// window ignores even its caption close button and Alt+F4. So that window
    /// is disabled for the runtime filter only, and never natively.
    pub fn set_enabled(&mut self, id: Id, enabled: bool, pending: bool) -> EnabledChange {
        if !self.entries.contains_key(&id) {
            return EnabledChange::NotOpen;
        }

        let last = !enabled && self.disabled.would_strand(id, &self.open_ids(), pending);

        if !self.disabled.set_enabled(id, enabled) {
            return EnabledChange::Unchanged;
        }

        self.sync_enabled(id);

        if last {
            EnabledChange::ChangedLast
        } else {
            self.set_native_enabled(id, enabled);
            EnabledChange::Changed
        }
    }

    fn open_ids(&self) -> Vec<Id> {
        self.entries.keys().copied().collect()
    }

    /// Mirrors the flag of `id` onto its entry, which draws without a cursor
    /// while disabled.
    fn sync_enabled(&mut self, id: Id) {
        let enabled = self.disabled.is_enabled(id);

        if let Some(window) = self.entries.get_mut(&id) {
            window.enabled = enabled;
        }
    }

    /// Sets only the native enabled state of `id`, leaving the runtime flag
    /// alone. Only Windows has one.
    pub fn set_native_enabled(&self, id: Id, enabled: bool) {
        #[cfg(target_os = "windows")]
        if let Some(window) = self.entries.get(&id) {
            use winit::platform::windows::WindowExtWindows;

            window.raw.set_enable(enabled);
        }

        #[cfg(not(target_os = "windows"))]
        let _ = (id, enabled);
    }

    /// Returns the disabled owner of `id`, if it has one.
    pub fn disabled_owner(&self, id: Id) -> Option<Id> {
        self.family
            .parent(id)
            .filter(|owner| !self.disabled.is_enabled(*owner))
    }

    /// Returns the enabled window that should take the focus from the
    /// disabled window `id`, if any.
    pub fn focus_redirect(&self, id: Id) -> Option<Id> {
        self.family
            .focus_redirect(id, |id| self.disabled.is_enabled(id))
    }

    /// Asks for a check that some window is still enabled, a moment from
    /// `now`: the application first gets to react to the `Closed` event.
    pub fn schedule_stranded_check(&mut self, now: Instant) {
        self.stranded_check_at = Some(now + STRANDED_CHECK_DELAY);
    }

    /// Runs the scheduled check once it is due: enables every open window if
    /// all of them are disabled and none is being created (`pending`), and
    /// returns them. While a window is being created the check is postponed.
    pub fn reenable_stranded(&mut self, now: Instant, pending: bool) -> Vec<Id> {
        match self.stranded_check_at {
            Some(at) if at <= now => {}
            _ => return Vec::new(),
        }

        if pending {
            self.stranded_check_at = Some(now + STRANDED_CHECK_DELAY);
            return Vec::new();
        }

        self.stranded_check_at = None;

        let stranded = self.disabled.reenable_stranded(&self.open_ids(), false);

        for id in &stranded {
            self.sync_enabled(*id);
            self.set_native_enabled(*id, true);
        }

        stranded
    }

    /// Re-enables the native state of the disabled owner of the window `id`,
    /// which is about to be destroyed, and remembers to disable it again once
    /// the window is gone. Windows activates another application if a window
    /// is destroyed while its owner is disabled. The destruction is posted by
    /// winit when the window is dropped, so it has not happened yet by then.
    pub fn enable_owner_for_destroy(&mut self, id: Id) {
        let Some(owner) = self.disabled_owner(id) else {
            return;
        };

        if let Some(window) = self.entries.get(&id) {
            self.set_native_enabled(owner, true);
            let _ = self.owner_to_restore.insert(window.raw.id(), owner);
        }
    }

    /// Called when winit reports a window destroyed: disables the owner
    /// natively again if the application still wants it disabled and another
    /// window can take input.
    pub fn window_destroyed(&mut self, window: winit::window::WindowId, pending: bool) {
        let Some(owner) = self.owner_to_restore.remove(&window) else {
            return;
        };

        if !self.disabled.is_enabled(owner)
            && !self.disabled.would_strand(owner, &self.open_ids(), pending)
        {
            self.set_native_enabled(owner, false);
        }
    }

    /// Disables natively every runtime-disabled window that was left natively
    /// enabled because it was the last enabled one, now that another window
    /// is enabled or being created. Windows about to be restored by
    /// [`Manager::window_destroyed`] are left alone.
    pub fn disable_natively(&self, pending: bool) {
        for id in self
            .disabled
            .natively_disableable(&self.open_ids(), pending)
        {
            if !self.owner_to_restore.values().any(|owner| *owner == id) {
                self.set_native_enabled(id, false);
            }
        }
    }

    /// Records that `parent` owns the window `id`.
    pub fn set_parent(&mut self, id: Id, parent: Id) {
        self.family.set_parent(id, parent);
    }

    /// Returns the windows owned by `id`, directly or not, children first.
    pub fn descendants(&self, id: Id) -> Vec<Id> {
        self.family.descendants(id)
    }

    /// Cancels the creation of every window in `ids` that is owned by a
    /// window but is not open yet, and returns the cancelled ids.
    ///
    /// Only ids with a recorded parent are considered, so closing an
    /// unrelated or already closed id records nothing.
    pub fn cancel_pending(&mut self, ids: &[Id]) -> Vec<Id> {
        self.family
            .cancel_pending(ids, |id| self.entries.contains_key(&id))
    }

    /// Returns whether the creation of `id` was cancelled by
    /// [`Manager::cancel_pending`]. A cancelled id is reported once.
    pub fn take_cancelled(&mut self, id: Id) -> bool {
        self.family.take_cancelled(id)
    }

    pub fn insert(
        &mut self,
        id: Id,
        window: Arc<winit::window::Window>,
        program: &program::Instance<P>,
        compositor: &mut C,
        proxy: Proxy<P::Message>,
        renderer_settings: renderer::Settings,
        exit_on_close_request: bool,
        system_theme: theme::Mode,
    ) -> &mut Window<P, C> {
        let state = State::new(program, id, &window, system_theme);
        let mut surface = compositor.create_surface(window.clone());
        let surface_size = state.physical_size();
        let surface_version = state.surface_version();

        compositor.configure_surface(&mut surface, surface_size.width, surface_size.height);

        let renderer = compositor.create_renderer(renderer_settings);

        let waker = shell::Waker::new(move || {
            proxy.send_action(iced_runtime::Action::Event {
                window: id,
                event: core::Event::Waken,
            });
        });

        let _ = self.aliases.insert(window.id(), id);

        let _ = self.entries.insert(
            id,
            Window {
                raw: window,
                waker,
                state,
                exit_on_close_request,
                enabled: true,
                surface,
                surface_version,
                surface_error_at: None,
                is_device_lost: false,
                renderer,
                mouse_interaction: mouse::Interaction::None,
                cursor_grab: CursorGrab::None,
                release_grab_on_escape: false,
                redraw_at: None,
                frame_clock: FrameClock {
                    anchor: Instant::now(),
                    period: None,
                },
                preedit: None,
                ime_state: None,
                #[cfg(target_os = "windows")]
                title_bar_caption: Vec::new(),
                #[cfg(target_os = "windows")]
                title_bar_maximize: None,
                #[cfg(not(target_os = "windows"))]
                title_bar_regions: core::window::TitleBar::default(),
                #[cfg(not(target_os = "windows"))]
                caption_click: None,
                last_frame: None,
                frame_burst: 0,
            },
        );

        self.entries
            .get_mut(&id)
            .expect("Get window that was just inserted")
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn is_idle(&self) -> bool {
        self.entries
            .values()
            .all(|window| window.redraw_at.is_none())
    }

    pub fn redraw_at(&self) -> Option<Instant> {
        self.entries
            .values()
            .filter_map(|window| window.redraw_at)
            .chain(self.stranded_check_at)
            .min()
    }

    pub fn first(&self) -> Option<&Window<P, C>> {
        self.entries.first_key_value().map(|(_id, window)| window)
    }

    pub fn iter_mut(&mut self) -> impl Iterator<Item = (Id, &mut Window<P, C>)> {
        self.entries.iter_mut().map(|(k, v)| (*k, v))
    }

    pub fn get(&self, id: Id) -> Option<&Window<P, C>> {
        self.entries.get(&id)
    }

    pub fn get_mut(&mut self, id: Id) -> Option<&mut Window<P, C>> {
        self.entries.get_mut(&id)
    }

    pub fn get_mut_alias(
        &mut self,
        id: winit::window::WindowId,
    ) -> Option<(Id, &mut Window<P, C>)> {
        let id = self.aliases.get(&id).copied()?;

        Some((id, self.get_mut(id)?))
    }

    pub fn last_monitor(&self) -> Option<MonitorHandle> {
        self.entries.values().last()?.raw.current_monitor()
    }

    pub fn remove(&mut self, id: Id) -> Option<Window<P, C>> {
        // Forget the parent link only for a window that existed: a pending owned
        // window keeps it, so closing its owner later still closes it.
        let window = self.entries.remove(&id)?;
        self.family.forget(id);
        self.disabled.forget(id);
        let _ = self.aliases.remove(&window.raw.id());

        Some(window)
    }

    pub fn replace_with(&mut self, mut f: impl FnMut(Window<P, C>) -> Window<P, C>) {
        self.entries = std::mem::take(&mut self.entries)
            .into_iter()
            .map(|(id, window)| (id, f(window)))
            .collect();
    }
}

impl<P, C> Default for Manager<P, C>
where
    P: Program,
    C: Compositor<Renderer = P::Renderer>,
    P::Theme: theme::Base,
{
    fn default() -> Self {
        Self::new()
    }
}

pub struct Window<P, C>
where
    P: Program,
    C: Compositor<Renderer = P::Renderer>,
    P::Theme: theme::Base,
{
    pub raw: Arc<winit::window::Window>,
    pub waker: shell::Waker,
    pub state: State<P>,
    pub exit_on_close_request: bool,
    /// Mirrors the [`Manager`]'s disabled set; see `window::set_enabled`.
    enabled: bool,
    pub mouse_interaction: mouse::Interaction,
    cursor_grab: CursorGrab,
    release_grab_on_escape: bool,
    pub surface: C::Surface,
    pub surface_version: u64,
    pub surface_error_at: Option<Instant>,
    /// Whether `window::Event::GraphicsDeviceLost` was already emitted.
    pub is_device_lost: bool,
    pub renderer: P::Renderer,
    pub redraw_at: Option<Instant>,
    frame_clock: FrameClock,
    preedit: Option<Preedit<P::Renderer>>,
    ime_state: Option<(Rectangle, input_method::Purpose)>,
    /// Caption regions last handed to winit, in physical client pixels.
    #[cfg(target_os = "windows")]
    title_bar_caption: Vec<(
        winit::dpi::PhysicalPosition<i32>,
        winit::dpi::PhysicalSize<u32>,
    )>,
    /// Maximize region last handed to winit, in physical client pixels.
    #[cfg(target_os = "windows")]
    title_bar_maximize: Option<(
        winit::dpi::PhysicalPosition<i32>,
        winit::dpi::PhysicalSize<u32>,
    )>,
    /// Title bar regions in UI coordinates, acted on by
    /// [`Window::caption_press`].
    #[cfg(not(target_os = "windows"))]
    title_bar_regions: core::window::TitleBar,
    /// The last press handled in a caption region, to detect double clicks.
    #[cfg(not(target_os = "windows"))]
    caption_click: Option<mouse::Click>,
    last_frame: Option<Instant>,
    frame_burst: usize,
}

struct FrameClock {
    anchor: Instant,
    period: Option<Duration>,
}

impl FrameClock {
    fn reanchor(&mut self, now: Instant, period: Duration) {
        if self.period != Some(period) {
            log::info!("Frame clock period: {:?} -> {period:?}", self.period);
        }

        self.period = Some(period);
        self.anchor = now - period / 2;
    }

    /// Snaps the given time to the frame grid, rounding up to the next
    /// point of the grid.
    ///
    /// The event loop wakes up slightly after a `WaitUntil` deadline, so
    /// rounding down could stamp the frame before the redraw was requested,
    /// scheduling the next redraw (e.g. a cursor blink) in the past and
    /// making the loop draw redundant frames.
    fn quantize(&self, now: Instant) -> Instant {
        let Some(period) = self.period else {
            return now;
        };

        let elapsed = now.saturating_duration_since(self.anchor);
        let steps = elapsed.as_nanos().div_ceil(period.as_nanos());
        let snapped = Duration::from_nanos_u128(steps * period.as_nanos());

        self.anchor + snapped
    }
}

impl<P, C> Window<P, C>
where
    P: Program,
    C: Compositor<Renderer = P::Renderer>,
    P::Theme: theme::Base,
{
    pub fn tick(&mut self, now: Instant) -> Instant {
        let mut next = self.frame_clock.quantize(now);

        if let Some(period) = self.frame_clock.period
            && let Some(last) = self.last_frame
        {
            let frame_time = next.saturating_duration_since(last);

            if frame_time > period && self.frame_burst > 1 {
                log::debug!("Frame dropped! (target={period:?}, took={frame_time:?})");

                self.frame_clock.reanchor(now, period);
                next = self.frame_clock.quantize(now);
            }
        }

        self.last_frame = Some(next);
        next
    }

    pub fn reanchor(&mut self, now: Instant) {
        let period = self
            .raw
            .current_monitor()
            .and_then(|monitor| monitor.refresh_rate_millihertz())
            .map(|millihertz| {
                Duration::from_nanos(1_000_000_000_000 / u64::from(millihertz.max(1)))
            });

        if let Some(period) = period {
            self.frame_clock.reanchor(now, period);
        }
    }

    /// Returns the cursor the widgets see: none while the window is disabled,
    /// so nothing in it shows a hover.
    pub fn cursor(&self) -> mouse::Cursor {
        if self.enabled {
            self.state.cursor()
        } else {
            mouse::Cursor::Unavailable
        }
    }

    pub fn position(&self) -> Option<Point> {
        self.raw
            .outer_position()
            .ok()
            .map(|position| position.to_logical(self.raw.scale_factor()))
            .map(|position| Point {
                x: position.x,
                y: position.y,
            })
    }

    pub fn configure_surface(&mut self, compositor: &mut C) {
        let physical_size = self.state.physical_size();

        if physical_size.width == 0 || physical_size.height == 0 {
            return;
        }

        compositor.configure_surface(&mut self.surface, physical_size.width, physical_size.height);

        self.renderer.hint(self.state.scale());
        self.surface_version = self.state.surface_version();
    }

    pub fn request_redraw(&mut self, redraw_request: RedrawRequest) {
        match redraw_request {
            RedrawRequest::NextFrame => {
                self.raw.request_redraw();
                self.redraw_at = None;
                self.frame_burst += 1;
            }
            RedrawRequest::At(at) => {
                self.redraw_at = Some(at);
                self.frame_burst = 0;
            }
            RedrawRequest::Wait => {
                self.frame_burst = 0;
            }
        }
    }

    /// Hands the title bar regions reported by the widgets to the platform.
    /// On Windows only windows that extend into the title bar use them; on
    /// other platforms [`Window::caption_press`] acts on the caption regions.
    /// A disabled window reports none, so a click cannot move it.
    pub fn request_title_bar(&mut self, title_bar: core::window::TitleBar) {
        #[cfg(target_os = "windows")]
        {
            use winit::platform::windows::WindowExtWindows;

            let scale = self.state.scale_factor();
            let caption: Vec<_> = if self.enabled {
                title_bar
                    .caption
                    .iter()
                    .map(|bounds| conversion::physical_region(*bounds, scale))
                    .collect()
            } else {
                Vec::new()
            };

            if caption != self.title_bar_caption {
                self.raw.set_title_bar_caption(&caption);
                self.title_bar_caption = caption;
            }

            let maximize = title_bar
                .maximize
                .filter(|_| self.enabled)
                .map(|bounds| conversion::physical_region(bounds, scale));

            if maximize != self.title_bar_maximize {
                self.raw.set_title_bar_maximize(maximize);
                self.title_bar_maximize = maximize;
            }
        }

        #[cfg(not(target_os = "windows"))]
        {
            self.title_bar_regions = if self.enabled {
                title_bar
            } else {
                core::window::TitleBar::default()
            };
        }
    }

    /// On Linux, the BSDs and macOS, handles a mouse press inside a caption
    /// region the way the native caption would: a left press drags the
    /// window, a double click toggles maximization and a right press opens
    /// the window menu. Returns whether it handled the event, which then does
    /// not reach the widgets. Always `false` on Windows, where the system
    /// handles caption regions, and on platforms that cannot move a window
    /// (web, Android, iOS), where the press reaches the widgets as before.
    pub fn caption_press(&mut self, event: &winit::event::WindowEvent) -> bool {
        #[cfg(not(target_os = "windows"))]
        {
            if !cfg!(any(
                target_os = "linux",
                target_os = "freebsd",
                target_os = "dragonfly",
                target_os = "netbsd",
                target_os = "openbsd",
                target_os = "macos",
            )) {
                return false;
            }

            let winit::event::WindowEvent::MouseInput {
                state: winit::event::ElementState::Pressed,
                button,
                ..
            } = event
            else {
                return false;
            };

            let mouse::Cursor::Available(position) = self.state.cursor() else {
                return false;
            };

            let button = conversion::mouse_button(*button);

            if button == mouse::Button::Left
                && let Some(direction) = self.resize_band(position)
            {
                // The press stays the band's even if the request fails.
                let _ = self
                    .raw
                    .drag_resize_window(conversion::resize_direction(direction));

                return true;
            }

            let click = mouse::Click::new(position, button, self.caption_click);

            let Some(action) = caption::action(
                &self.title_bar_regions.caption,
                self.title_bar_regions.maximize,
                position,
                button,
                click.kind(),
            ) else {
                return false;
            };

            self.caption_click = Some(click);

            match action {
                caption::Action::Drag => {
                    // The press stays the caption's even if the request
                    // fails, as on Windows.
                    let _ = self.raw.drag_window();
                }
                caption::Action::ToggleMaximize => {
                    self.raw.set_maximized(!self.raw.is_maximized());
                }
                caption::Action::ShowMenu => {
                    // `position` is in UI coordinates, which include the
                    // application's scale on top of the window's.
                    let scale = f64::from(self.state.scale_factor());

                    self.raw.show_window_menu(winit::dpi::PhysicalPosition {
                        x: f64::from(position.x) * scale,
                        y: f64::from(position.y) * scale,
                    });
                }
            }

            true
        }

        #[cfg(target_os = "windows")]
        {
            let _ = event;
            false
        }
    }

    /// The resize band under `position`, if any. On Linux and the BSDs an
    /// undecorated, resizable, restored window that draws its own title bar
    /// (it reports caption regions) has no resize borders from the system, so
    /// a thin band along its edges resizes it; it wins over a caption region.
    #[cfg(not(target_os = "windows"))]
    fn resize_band(&self, position: Point) -> Option<core::window::Direction> {
        if !cfg!(any(
            target_os = "linux",
            target_os = "freebsd",
            target_os = "dragonfly",
            target_os = "netbsd",
            target_os = "openbsd",
        )) || self.title_bar_regions.caption.is_empty()
        {
            return None;
        }

        let direction = caption::resize_direction(self.state.logical_size(), position)?;

        let restored = self.raw.is_resizable()
            && !self.raw.is_decorated()
            && !self.raw.is_maximized()
            && self.raw.fullscreen().is_none();

        restored.then_some(direction)
    }

    pub fn request_input_method(&mut self, input_method: InputMethod) {
        match input_method {
            InputMethod::Disabled => {
                self.disable_ime();
            }
            InputMethod::Enabled {
                cursor,
                purpose,
                preedit,
            } => {
                self.enable_ime(cursor, purpose);

                if let Some(preedit) = preedit {
                    if preedit.content.is_empty() {
                        self.preedit = None;
                    } else {
                        let mut overlay = self.preedit.take().unwrap_or_else(Preedit::new);

                        overlay.update(
                            cursor,
                            &preedit,
                            self.state.background_color(),
                            &self.renderer,
                        );

                        self.preedit = Some(overlay);
                    }
                } else {
                    self.preedit = None;
                }
            }
        }
    }

    /// Returns the cursor grab currently in effect.
    pub fn cursor_grab(&self) -> CursorGrab {
        self.cursor_grab
    }

    /// Chooses whether Escape releases the cursor grab. Off by default.
    pub fn set_release_grab_on_escape(&mut self, enabled: bool) {
        self.release_grab_on_escape = enabled;
    }

    /// Returns `true` if the runtime should release the cursor grab because
    /// of the given window event.
    pub fn releases_grab(&self, event: &winit::event::WindowEvent) -> bool {
        self.cursor_grab.is_grabbed()
            && releases_grab(
                event,
                ReleasePolicy {
                    on_blur: RELEASE_GRAB_ON_BLUR,
                    on_escape: self.release_grab_on_escape,
                },
            )
    }

    /// Requests a cursor grab, falling back to weaker modes the platform
    /// accepts, and returns the mode that was actually applied. A locked
    /// cursor is hidden (except on the web, where the browser hides it);
    /// releasing it restores visibility unless the current interaction hides
    /// it.
    pub fn set_cursor_grab(&mut self, grab: CursorGrab) -> CursorGrab {
        let applied = apply_cursor_grab(grab, |candidate| {
            self.raw.set_cursor_grab(conversion::cursor_grab(candidate))
        });

        let was_locked = self.cursor_grab == CursorGrab::Locked;
        self.cursor_grab = applied;

        if let Some(visible) = cursor_visibility_after_grab(
            was_locked,
            applied,
            self.mouse_interaction == mouse::Interaction::Hidden,
            HIDE_CURSOR_ON_LOCK,
        ) {
            self.raw.set_cursor_visible(visible);
        }

        applied
    }

    pub fn update_mouse(&mut self, cursors: &Cursors, interaction: mouse::Interaction) {
        #[cfg(not(target_os = "windows"))]
        let interaction = match self.state.cursor() {
            mouse::Cursor::Available(position) => self
                .resize_band(position)
                .map_or(interaction, caption::resize_interaction),
            _ => interaction,
        };

        if interaction != self.mouse_interaction {
            if let Some(cursor) = cursor_for(cursors, interaction) {
                self.raw.set_cursor(cursor);

                if shows_cursor_on_interaction_change(
                    self.mouse_interaction == mouse::Interaction::Hidden,
                    self.cursor_grab,
                    HIDE_CURSOR_ON_LOCK,
                ) {
                    self.raw.set_cursor_visible(true);
                }
            } else {
                self.raw.set_cursor_visible(false);
            }

            self.mouse_interaction = interaction;
        }
    }

    pub fn draw_preedit(&mut self) {
        if let Some(preedit) = &self.preedit {
            preedit.draw(
                &mut self.renderer,
                self.state.text_color(),
                self.state.background_color(),
                &Rectangle::new(Point::ORIGIN, self.state.viewport().logical_size()),
            );
        }
    }

    fn enable_ime(&mut self, cursor: Rectangle, purpose: input_method::Purpose) {
        if self.ime_state.is_none() {
            self.raw.set_ime_allowed(true);
        }

        if self.ime_state != Some((cursor, purpose)) {
            self.raw.set_ime_cursor_area(
                LogicalPosition::new(cursor.x, cursor.y),
                LogicalSize::new(cursor.width, cursor.height),
            );
            self.raw.set_ime_purpose(conversion::ime_purpose(purpose));

            self.ime_state = Some((cursor, purpose));
        }
    }

    fn disable_ime(&mut self) {
        if self.ime_state.is_some() {
            self.raw.set_ime_allowed(false);
            self.ime_state = None;
        }

        self.preedit = None;
    }
}

struct Preedit<Renderer>
where
    Renderer: text::Renderer,
{
    position: Point,
    content: Renderer::Paragraph,
    spans: Vec<text::Span<'static, ()>>,
}

impl<Renderer> Preedit<Renderer>
where
    Renderer: text::Renderer,
{
    fn new() -> Self {
        Self {
            position: Point::ORIGIN,
            spans: Vec::new(),
            content: Renderer::Paragraph::default(),
        }
    }

    fn update(
        &mut self,
        cursor: Rectangle,
        preedit: &input_method::Preedit,
        background: Color,
        renderer: &Renderer,
    ) {
        self.position = cursor.position() + Vector::new(0.0, cursor.height);

        let background = Color {
            a: 1.0,
            ..background
        };

        let spans = match &preedit.selection {
            Some(selection) => match (
                preedit.content.get(..selection.start),
                preedit.content.get(selection.start..selection.end),
                preedit.content.get(selection.end..),
            ) {
                (Some(prefix), Some(selected), Some(suffix)) => vec![
                    text::Span::new(prefix),
                    text::Span::new(if selection.start == selection.end {
                        "\u{200A}"
                    } else {
                        selected
                    })
                    .color(background),
                    text::Span::new(suffix),
                ],
                _ => vec![text::Span::new(&preedit.content)],
            },
            None => vec![text::Span::new(&preedit.content)],
        };

        if spans != self.spans.as_slice() {
            use text::Paragraph as _;

            self.content = Renderer::Paragraph::with_spans(Text {
                content: &spans,
                bounds: Size::INFINITE,
                size: preedit.text_size.unwrap_or_else(|| renderer.text_size()),
                line_height: renderer.line_height(),
                font: renderer.font(),
                align_x: text::Alignment::Default,
                align_y: alignment::Vertical::Top,
                shaping: text::Shaping::Advanced,
                wrapping: text::Wrapping::None,
                ellipsis: text::Ellipsis::None,
                hint_factor: renderer.hint_factor(),
            });

            self.spans.clear();
            self.spans
                .extend(spans.into_iter().map(text::Span::to_static));
        }
    }

    fn draw(&self, renderer: &mut Renderer, color: Color, background: Color, viewport: &Rectangle) {
        use text::Paragraph as _;

        if self.content.min_width() < 1.0 {
            return;
        }

        let mut bounds = Rectangle::new(
            self.position - Vector::new(0.0, self.content.min_height()),
            self.content.min_bounds(),
        );

        bounds.x = bounds
            .x
            .max(viewport.x)
            .min(viewport.x + viewport.width - bounds.width);

        bounds.y = bounds
            .y
            .max(viewport.y)
            .min(viewport.y + viewport.height - bounds.height);

        renderer.with_layer(bounds, |renderer| {
            let background = Color {
                a: 1.0,
                ..background
            };

            renderer.fill_quad(
                renderer::Quad {
                    bounds,
                    ..Default::default()
                },
                background,
            );

            renderer.fill_paragraph(&self.content, bounds.position(), color, bounds);

            const UNDERLINE: f32 = 2.0;

            renderer.fill_quad(
                renderer::Quad {
                    bounds: bounds.shrink(Padding {
                        top: bounds.height - UNDERLINE,
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                color,
            );

            for span_bounds in self.content.span_bounds(1) {
                renderer.fill_quad(
                    renderer::Quad {
                        bounds: span_bounds + (bounds.position() - Point::ORIGIN),
                        ..Default::default()
                    },
                    color,
                );
            }
        });
    }
}

/// Whether the runtime releases the grab when the window loses focus.
///
/// Only macOS: there the lock is global to the system
/// (`CGAssociateMouseAndMouseCursorPosition`) and would outlive the focus.
/// Windows and Wayland re-apply the grab when focus returns, so winit's own
/// handling is left alone.
const RELEASE_GRAB_ON_BLUR: bool = cfg!(target_os = "macos");

/// Whether the runtime hides the cursor itself while it is locked. On the
/// web the browser hides it during pointer lock, and the lock may be refused.
const HIDE_CURSOR_ON_LOCK: bool = !cfg!(target_arch = "wasm32");

/// Whether a change away from `Hidden` makes the cursor visible again. While
/// the runtime itself keeps the cursor hidden for a lock it must stay hidden;
/// where it does not hide on lock (web) nothing else keeps it hidden.
fn shows_cursor_on_interaction_change(
    was_hidden: bool,
    grab: CursorGrab,
    hide_on_lock: bool,
) -> bool {
    was_hidden && !(hide_on_lock && grab == CursorGrab::Locked)
}

/// The custom cursors created with `window::create_cursor`, shared by every
/// window of the application.
pub type Cursors = std::collections::BTreeMap<cursor::Id, winit::window::CustomCursor>;

/// The winit cursor for `interaction`, or `None` to hide the cursor.
///
/// A custom cursor that is not (or no longer) known falls back to the default
/// arrow instead of hiding the cursor.
fn cursor_for(cursors: &Cursors, interaction: mouse::Interaction) -> Option<winit::window::Cursor> {
    match interaction {
        mouse::Interaction::Custom(id) => Some(cursors.get(&id).map_or_else(
            || winit::window::CursorIcon::Default.into(),
            |cursor| cursor.clone().into(),
        )),
        _ => conversion::mouse_interaction(interaction).map(Into::into),
    }
}

/// Whether raw device motion is forwarded to a window. The cheap grab check
/// comes first so windows without a grab never query focus.
pub fn forwards_raw_motion(grab: CursorGrab, has_focus: impl FnOnce() -> bool) -> bool {
    grab.is_grabbed() && has_focus()
}

/// Which window events make the runtime release a cursor grab.
#[derive(Debug, Clone, Copy)]
struct ReleasePolicy {
    on_blur: bool,
    on_escape: bool,
}

fn releases_grab(event: &winit::event::WindowEvent, policy: ReleasePolicy) -> bool {
    use winit::event::WindowEvent;

    match event {
        WindowEvent::Focused(false) => policy.on_blur,
        WindowEvent::KeyboardInput {
            event,
            is_synthetic,
            ..
        } => {
            policy.on_escape
                && is_escape_press(event.state.is_pressed(), &event.logical_key, *is_synthetic)
        }
        _ => false,
    }
}

fn is_escape_press(pressed: bool, key: &winit::keyboard::Key, is_synthetic: bool) -> bool {
    pressed
        && !is_synthetic
        && *key == winit::keyboard::Key::Named(winit::keyboard::NamedKey::Escape)
}

/// Tries `requested` and then each weaker mode until `set` accepts one, and
/// returns the mode that was applied. If even [`CursorGrab::None`] is
/// refused, nothing was applied and [`CursorGrab::None`] is returned.
fn apply_cursor_grab<E>(
    requested: CursorGrab,
    mut set: impl FnMut(CursorGrab) -> Result<(), E>,
) -> CursorGrab {
    let mut mode = Some(requested);

    while let Some(candidate) = mode {
        if set(candidate).is_ok() {
            return candidate;
        }

        mode = candidate.fallback();
    }

    CursorGrab::None
}

/// Returns the cursor visibility to set after a grab change, if any.
fn cursor_visibility_after_grab(
    was_locked: bool,
    applied: CursorGrab,
    interaction_hidden: bool,
    hide_on_lock: bool,
) -> Option<bool> {
    if applied == CursorGrab::Locked {
        hide_on_lock.then_some(false)
    } else if was_locked && !interaction_hidden {
        Some(true)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use winit::keyboard::{Key, NamedKey};

    #[test]
    fn an_unknown_custom_cursor_falls_back_to_the_default_arrow() {
        let cursors = Cursors::new();

        assert_eq!(
            cursor_for(&cursors, mouse::Interaction::Custom(cursor::Id::unique())),
            Some(winit::window::CursorIcon::Default.into())
        );
        assert_eq!(
            cursor_for(&cursors, mouse::Interaction::Pointer),
            Some(winit::window::CursorIcon::Pointer.into())
        );
        assert_eq!(cursor_for(&cursors, mouse::Interaction::Hidden), None);
    }

    fn policy(on_blur: bool, on_escape: bool) -> ReleasePolicy {
        ReleasePolicy { on_blur, on_escape }
    }

    #[test]
    fn raw_motion_needs_a_grab_and_skips_focus_query_without_one() {
        let none = forwards_raw_motion(CursorGrab::None, || {
            panic!("focus must not be queried without a grab")
        });
        assert!(!none);
        assert!(forwards_raw_motion(CursorGrab::Locked, || true));
        assert!(forwards_raw_motion(CursorGrab::Confined, || true));
        assert!(!forwards_raw_motion(CursorGrab::Locked, || false));
    }

    #[test]
    fn interaction_change_shows_cursor_unless_lock_hides_it() {
        // Native: the lock hides the cursor, keep it hidden.
        assert!(!shows_cursor_on_interaction_change(
            true,
            CursorGrab::Locked,
            true
        ));
        assert!(shows_cursor_on_interaction_change(
            true,
            CursorGrab::Confined,
            true
        ));
        // Web: the runtime did not hide it, so it must be shown again.
        assert!(shows_cursor_on_interaction_change(
            true,
            CursorGrab::Locked,
            false
        ));
        assert!(!shows_cursor_on_interaction_change(
            false,
            CursorGrab::None,
            true
        ));
    }

    #[test]
    fn blur_releases_only_when_enabled() {
        let blur = winit::event::WindowEvent::Focused(false);
        let focus = winit::event::WindowEvent::Focused(true);

        assert!(releases_grab(&blur, policy(true, false)));
        assert!(!releases_grab(&blur, policy(false, true)));
        assert!(!releases_grab(&focus, policy(true, true)));
        assert!(!releases_grab(
            &winit::event::WindowEvent::CursorEntered {
                device_id: winit::event::DeviceId::dummy()
            },
            policy(true, true)
        ));
    }

    #[test]
    fn escape_press_is_a_release_unless_synthetic_or_a_release_event() {
        let escape = Key::Named(NamedKey::Escape);

        assert!(is_escape_press(true, &escape, false));
        assert!(!is_escape_press(true, &escape, true));
        assert!(!is_escape_press(false, &escape, false));
        assert!(!is_escape_press(true, &Key::Named(NamedKey::Enter), false));
    }

    #[test]
    fn fallback_loop_applies_first_accepted_mode() {
        let mut tried = Vec::new();

        let applied = apply_cursor_grab(CursorGrab::Locked, |mode| {
            tried.push(mode);

            if mode == CursorGrab::Locked {
                Err(())
            } else {
                Ok(())
            }
        });

        assert_eq!(applied, CursorGrab::Confined);
        assert_eq!(tried, [CursorGrab::Locked, CursorGrab::Confined]);
    }

    #[test]
    fn fallback_loop_chain_ends_at_none() {
        let mut tried = Vec::new();

        let applied = apply_cursor_grab(CursorGrab::Locked, |mode| {
            tried.push(mode);

            if mode == CursorGrab::None {
                Ok(())
            } else {
                Err(())
            }
        });

        assert_eq!(applied, CursorGrab::None);
        assert_eq!(
            tried,
            [CursorGrab::Locked, CursorGrab::Confined, CursorGrab::None]
        );
    }

    #[test]
    fn fallback_loop_reports_none_when_nothing_applies() {
        let mut calls = 0;

        let applied = apply_cursor_grab(CursorGrab::Confined, |_| {
            calls += 1;
            Err::<(), _>(())
        });

        assert_eq!(applied, CursorGrab::None);
        assert_eq!(calls, 2);
    }

    #[test]
    fn fallback_loop_stops_at_requested_mode_when_accepted() {
        let mut calls = 0;

        let applied = apply_cursor_grab(CursorGrab::Confined, |_| {
            calls += 1;
            Ok::<(), ()>(())
        });

        assert_eq!(applied, CursorGrab::Confined);
        assert_eq!(calls, 1);
    }

    #[test]
    fn locking_hides_the_cursor_unless_the_platform_does() {
        assert_eq!(
            cursor_visibility_after_grab(false, CursorGrab::Locked, false, true),
            Some(false)
        );
        assert_eq!(
            cursor_visibility_after_grab(false, CursorGrab::Locked, false, false),
            None
        );
    }

    #[test]
    fn leaving_a_lock_shows_the_cursor_unless_the_interaction_hides_it() {
        // Locked then degraded to Confined, or released.
        for applied in [CursorGrab::Confined, CursorGrab::None] {
            assert_eq!(
                cursor_visibility_after_grab(true, applied, false, true),
                Some(true)
            );
            assert_eq!(
                cursor_visibility_after_grab(true, applied, true, true),
                None
            );
        }
    }

    #[test]
    fn grab_changes_that_never_locked_leave_visibility_alone() {
        assert_eq!(
            cursor_visibility_after_grab(false, CursorGrab::Confined, false, true),
            None
        );
        assert_eq!(
            cursor_visibility_after_grab(false, CursorGrab::None, false, true),
            None
        );
    }

    #[test]
    fn descendants_are_children_first_and_exclude_unrelated_windows() {
        let (root, child, grandchild, other) =
            (Id::unique(), Id::unique(), Id::unique(), Id::unique());

        let mut family = Family::default();
        family.set_parent(child, root);
        family.set_parent(grandchild, child);

        assert_eq!(family.descendants(root), [grandchild, child]);
        assert_eq!(family.descendants(child), [grandchild]);
        assert!(family.descendants(other).is_empty());
    }

    #[test]
    fn cancelled_windows_are_reported_once_and_forgotten() {
        let (root, child) = (Id::unique(), Id::unique());

        let mut family = Family::default();
        family.set_parent(child, root);
        family.cancel(child);

        assert!(family.descendants(root).is_empty());
        assert!(family.take_cancelled(child));
        assert!(!family.take_cancelled(child));
        assert!(!family.take_cancelled(root));
    }

    #[test]
    fn only_pending_owned_windows_are_cancelled() {
        let (root, open, pending, stray) = (Id::unique(), Id::unique(), Id::unique(), Id::unique());

        let mut family = Family::default();
        family.set_parent(open, root);
        family.set_parent(pending, root);

        let cancelled = family.cancel_pending(&[open, pending, stray, root], |id| id == open);

        assert_eq!(cancelled, [pending]);
        assert!(family.take_cancelled(pending));
        assert!(!family.take_cancelled(stray));
        assert!(!family.take_cancelled(root));
        assert!(!family.take_cancelled(open));
    }

    #[test]
    fn pending_owned_window_is_found_and_cancelled_by_its_owner() {
        let (root, pending) = (Id::unique(), Id::unique());

        let mut family = Family::default();
        family.set_parent(pending, root);

        // While no `forget` ran, the owner still lists the pending window.
        // (`Manager::remove` is not covered: it needs a live window.)
        let descendants = family.descendants(root);
        assert_eq!(descendants, [pending]);

        let cancelled = family.cancel_pending(&descendants, |_| false);

        assert_eq!(cancelled, [pending]);
        assert!(family.take_cancelled(pending));
    }

    #[test]
    fn forgotten_windows_are_no_longer_descendants() {
        let (root, child) = (Id::unique(), Id::unique());

        let mut family = Family::default();
        family.set_parent(child, root);
        family.forget(child);

        assert!(family.descendants(root).is_empty());
    }
}

#[cfg(test)]
mod redirect_tests {
    use super::*;

    #[test]
    fn focus_redirect_prefers_the_window_that_holds_the_lock() {
        let (root, dialog, popup) = (Id::unique(), Id::unique(), Id::unique());

        let mut family = Family::default();
        family.set_parent(dialog, root);
        family.set_parent(popup, dialog);

        // `popup` is newer, but `dialog` is the one whose owner is disabled.
        assert_eq!(family.focus_redirect(root, |id| id != root), Some(dialog));
    }

    #[test]
    fn focus_redirect_prefers_latest_lock_holder() {
        let (root, first, second, third) = (Id::unique(), Id::unique(), Id::unique(), Id::unique());

        let mut family = Family::default();
        family.set_parent(first, root);
        family.set_parent(second, first);
        family.set_parent(third, root);

        // `root` is disabled by its dialogs, which are enabled.
        assert_eq!(family.focus_redirect(root, |id| id != root), Some(third));
        // `second` is newer than `first`, but only `first` holds the lock.
        assert_eq!(
            family.focus_redirect(root, |id| id != root && id != third),
            Some(first)
        );
    }

    #[test]
    fn focus_redirect_none_when_descendants_all_disabled() {
        let (root, child) = (Id::unique(), Id::unique());

        let mut family = Family::default();
        family.set_parent(child, root);

        assert_eq!(family.focus_redirect(root, |_| false), None);
    }

    #[test]
    fn focus_redirect_none_for_enabled_window() {
        let (root, child) = (Id::unique(), Id::unique());

        let mut family = Family::default();
        family.set_parent(child, root);

        // An enabled window keeps its focus.
        assert_eq!(family.focus_redirect(root, |_| true), None);
    }
}

#[cfg(test)]
mod frame_clock_tests {
    use super::FrameClock;
    use crate::core::time::{Duration, Instant};

    /// The period of a 60 Hz frame clock, as derived by `Window::reanchor`
    /// from a monitor with a 60 000 mHz refresh rate.
    const PERIOD: Duration = Duration::from_nanos(1_000_000_000_000 / 60_000);

    /// The interval of the text editor's blinking cursor
    /// (`core::text::editor::Focus::CURSOR_BLINK_INTERVAL_MILLIS`).
    const BLINK: u128 = 500;

    fn clock(anchor: Instant) -> FrameClock {
        FrameClock {
            anchor,
            period: Some(PERIOD),
        }
    }

    /// The next blink boundary after the given stamped time, as computed by
    /// `core::text::editor::Focus` when handling a `RedrawRequested` event.
    fn next_blink(updated_at: Instant, stamped_now: Instant) -> Instant {
        let elapsed = stamped_now.saturating_duration_since(updated_at);
        let millis_until = BLINK - (elapsed.as_millis() % BLINK);

        stamped_now + Duration::from_millis(millis_until as u64)
    }

    /// Simulates the event loop settling around a scheduled redraw (a cursor
    /// blink): the loop waits until the deadline, wakes up `wakeup` late,
    /// draws a frame (costing `frame_cost`), stamps it with the frame clock,
    /// and schedules the next redraw from the stamp. A deadline in the past
    /// is processed immediately, as the real event loop does: a
    /// `ControlFlow::WaitUntil` of a past deadline wakes up without waiting,
    /// and the loop draws again until the next deadline is in the future.
    ///
    /// Returns the stamps of the frames drawn while settling.
    fn settle(
        clock: &FrameClock,
        updated_at: Instant,
        deadline: Instant,
        wakeup: Duration,
        frame_cost: Duration,
    ) -> Vec<Instant> {
        let mut stamps = Vec::new();
        let mut now = deadline + wakeup;

        loop {
            let stamp = clock.quantize(now);
            stamps.push(stamp);

            let next = next_blink(updated_at, stamp);
            now += frame_cost;

            if next > now {
                // The event loop can wait until the next deadline
                break;
            }

            // Past deadline: the event loop wakes up immediately
            now += wakeup;
        }

        stamps
    }

    #[test]
    fn quantize_is_identity_without_a_period() {
        let now = Instant::now();
        let clock = FrameClock {
            anchor: now,
            period: None,
        };
        let later = now + Duration::from_millis(10);

        assert_eq!(clock.quantize(later), later);
    }

    #[test]
    fn quantize_keeps_a_point_on_the_grid() {
        let anchor = Instant::now();
        let clock = clock(anchor);

        for step in [0, 1, 42] {
            let now = anchor + PERIOD * step;

            assert_eq!(clock.quantize(now), now);
        }
    }

    #[test]
    fn quantize_rounds_up_to_the_next_point_of_the_grid() {
        let anchor = Instant::now();
        let clock = clock(anchor);

        // A moment after a grid point snaps to the next point
        let just_after = anchor + PERIOD + Duration::from_nanos(1);
        assert_eq!(clock.quantize(just_after), anchor + PERIOD * 2);

        // A moment before a grid point snaps to that point
        let just_before = anchor + PERIOD * 4 - Duration::from_nanos(1);
        assert_eq!(clock.quantize(just_before), anchor + PERIOD * 4);
    }

    /// A text input's cursor blink schedules a redraw exactly on a blink
    /// boundary, and the event loop wakes up a little after that deadline.
    ///
    /// The frame drawn there must be stamped with a time not before the
    /// boundary, so that:
    ///
    /// - the cursor is drawn with the new phase, and
    /// - the next blink, scheduled from the stamp, is in the future, so the
    ///   event loop can keep waiting instead of drawing redundant frames
    ///   until the wall clock passes the boundary (the window "flashing"
    ///   once per blink).
    #[test]
    fn blink_redraw_is_not_stamped_or_scheduled_in_the_past() {
        let updated_at = Instant::now() + Duration::from_secs(10);
        let boundary = updated_at + Duration::from_millis(BLINK as u64 * 2);

        // Place a grid point 10 ms before the boundary, so the frame drawn
        // at the boundary (plus wakeup latency) falls between grid points
        let anchor = boundary - Duration::from_millis(10) - PERIOD;
        let clock = clock(anchor);

        let wake = boundary + Duration::from_millis(1);
        let stamp = clock.quantize(wake);

        assert!(
            stamp >= boundary,
            "the frame is stamped before the blink boundary"
        );
        assert_eq!(stamp, boundary - Duration::from_millis(10) + PERIOD);

        let next = next_blink(updated_at, stamp);
        assert!(
            next > wake,
            "the next redraw ({next:?}) is scheduled in the past (wake: {wake:?})"
        );

        // With the previous round-down, the frame was stamped 10 ms before
        // the boundary and the next blink was scheduled right at it, i.e.
        // before the event loop even woke up
        let elapsed = (wake - anchor).as_nanos();
        let steps = elapsed / PERIOD.as_nanos();
        let floor_stamp = anchor + Duration::from_nanos_u128(steps * PERIOD.as_nanos());

        assert!(floor_stamp < boundary);
        assert!(next_blink(updated_at, floor_stamp) <= wake);
    }

    /// Settle the event loop around a cursor blink: with a round-up stamp
    /// the loop draws a single frame and can wait again; a round-down stamp
    /// schedules the next redraw in the past, so the loop settles only after
    /// several redundant frames.
    #[test]
    fn blink_settles_in_a_single_frame() {
        let updated_at = Instant::now() + Duration::from_secs(10);
        let boundary = updated_at + Duration::from_millis(BLINK as u64 * 2);

        let anchor = boundary - Duration::from_millis(10) - PERIOD;
        let clock = clock(anchor);

        let wakeup = Duration::from_millis(1);
        let frame_cost = Duration::from_millis(4);

        let stamps = settle(&clock, updated_at, boundary, wakeup, frame_cost);

        assert_eq!(stamps.len(), 1, "a blink should settle in a single frame");
        assert!(
            stamps[0] >= boundary,
            "the frame is stamped before the blink boundary"
        );
    }
}
