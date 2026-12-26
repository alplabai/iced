//! Connect a window with a renderer.
use crate::core::backend;
use crate::core::renderer;
use crate::core::{Color, Size};
use crate::graphics::color;
use crate::graphics::compositor;
use crate::graphics::{self, Antialiasing, Shell, Viewport};
use crate::{Engine, Renderer};

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// A window graphics backend for iced powered by `wgpu`.
pub struct Compositor {
    instance: wgpu::Instance,
    adapter: wgpu::Adapter,
    format: wgpu::TextureFormat,
    engine: Engine,
    settings: Settings,
}

/// Tracks whether the `wgpu` device of an [`Engine`] is still usable.
///
/// It is updated from the callbacks `wgpu` invokes when the device is lost
/// (for example after a driver reset) or reports an error that no error scope
/// captured. Shared through an [`Arc`] because those callbacks may run on any
/// thread.
#[derive(Debug, Default)]
pub(crate) struct DeviceHealth {
    lost: AtomicBool,
    uncaptured_errors: AtomicU64,
}

impl DeviceHealth {
    /// Returns `true` once the device has been lost.
    ///
    /// A lost device never recovers: everything created from it must be
    /// recreated, so callers should stop rendering with it.
    pub(crate) fn is_lost(&self) -> bool {
        self.lost.load(Ordering::Acquire)
    }

    /// Returns how many errors the device reported outside of any error scope.
    #[allow(dead_code)] // Only read by tests until an app-facing hook lands.
    pub(crate) fn uncaptured_errors(&self) -> u64 {
        self.uncaptured_errors.load(Ordering::Relaxed)
    }

    fn mark_lost(&self, reason: wgpu::DeviceLostReason, message: &str) {
        log::error!("wgpu device lost ({reason:?}): {message}");

        self.lost.store(true, Ordering::Release);
    }

    fn record_error(&self, error: &wgpu::Error) {
        let count = self.uncaptured_errors.fetch_add(1, Ordering::Relaxed);

        // A broken pipeline can fail every frame, so only the first few
        // errors and then exponentially rarer ones are logged. Counting
        // stays exact.
        if should_log(count) {
            log::error!("wgpu uncaptured error (#{}): {error}", count + 1);
        }

        if panics_on(error) {
            panic!("wgpu validation error: {error}");
        }
    }

    /// Installs the lost and uncaptured error callbacks on the given device.
    ///
    /// Without them, `wgpu` panics on any uncaptured error.
    ///
    /// A loss also requests a redraw from the `shell`, so an idle window
    /// reaches `present`, which reports the loss to the application.
    pub(crate) fn install(self: &Arc<Self>, device: &wgpu::Device, shell: Shell) {
        let health = Arc::clone(self);

        device.set_device_lost_callback(move |reason, message| {
            health.mark_lost(reason, &message);
            shell.request_redraw();
        });

        let health = Arc::clone(self);

        device.on_uncaptured_error(Arc::new(move |error: wgpu::Error| {
            health.record_error(&error);
        }));
    }
}

/// Returns whether the uncaptured error with the given zero-based index is
/// logged: the first few, then exponentially rarer ones.
fn should_log(count: u64) -> bool {
    count < 8 || (count + 1).is_power_of_two()
}

/// Returns whether an uncaptured error must panic.
///
/// A validation error is a bug in the code or data given to `wgpu` (for example
/// a broken custom shader pipeline), so it keeps panicking in debug builds, or
/// when the `ICED_WGPU_PANIC_ON_ERROR` environment variable is set. Out of
/// memory and internal errors are only logged and counted.
fn panics_on(error: &wgpu::Error) -> bool {
    matches!(error, wgpu::Error::Validation { .. })
        && (cfg!(debug_assertions) || std::env::var_os("ICED_WGPU_PANIC_ON_ERROR").is_some())
}

/// A compositor error.
#[derive(Debug, Clone, thiserror::Error)]
pub enum Error {
    /// The surface creation failed.
    #[error("the surface creation failed: {0}")]
    SurfaceCreationFailed(#[from] wgpu::CreateSurfaceError),
    /// The surface is not compatible.
    #[error("the surface is not compatible")]
    IncompatibleSurface,
    /// No adapter was found for the options requested.
    ///
    /// The message lists the options that were tried and, where the platform
    /// can enumerate them, the adapters that were available.
    #[error("no adapter was found for the options requested: {0}")]
    NoAdapterFound(String),
    /// No device request succeeded.
    #[error("no device request succeeded: {0:?}")]
    RequestDeviceFailed(Vec<(wgpu::Limits, wgpu::RequestDeviceError)>),
}

impl From<Error> for backend::Error {
    fn from(error: Error) -> Self {
        Self::GraphicsAdapterNotFound {
            backend: "wgpu",
            reason: backend::Reason::RequestFailed(error.to_string()),
        }
    }
}

impl Compositor {
    /// Returns the [`DeviceHealth`] of the device of this [`Compositor`].
    #[allow(dead_code)] // Only read by tests until an app-facing hook lands.
    pub(crate) fn health(&self) -> &Arc<DeviceHealth> {
        &self.engine.health
    }

    /// Requests a new [`Compositor`] with the given [`Settings`].
    ///
    /// Returns `None` if no compatible graphics adapter could be found.
    pub async fn request(
        settings: Settings,
        display: impl compositor::Display,
        compatible_window: impl compositor::Window,
        shell: Shell,
    ) -> Result<Self, Error> {
        let instance = wgpu::util::new_instance_with_webgpu_detection(wgpu::InstanceDescriptor {
            backends: settings.backends,
            flags: if cfg!(feature = "strict-assertions") {
                wgpu::InstanceFlags::debugging()
            } else {
                wgpu::InstanceFlags::empty()
            },
            ..wgpu::InstanceDescriptor::new_with_display_handle(Box::new(display))
        })
        .await;

        log::info!("{settings:#?}");

        #[cfg(not(target_arch = "wasm32"))]
        if log::max_level() >= log::LevelFilter::Info {
            let available_adapters: Vec<_> = instance
                .enumerate_adapters(settings.backends)
                .await
                .iter()
                .map(wgpu::Adapter::get_info)
                .collect();
            log::info!("Available adapters: {available_adapters:#?}");
        }

        #[allow(unsafe_code)]
        let compatible_surface = instance
            .create_surface(wgpu::SurfaceTarget::Window(Box::new(compatible_window)))
            .ok();

        let power_preference = match settings.power_preference {
            backend::PowerPreference::None => wgpu::PowerPreference::None,
            backend::PowerPreference::LowPower => wgpu::PowerPreference::LowPower,
            backend::PowerPreference::HighPerformance => wgpu::PowerPreference::HighPerformance,
        };

        let adapter_options = wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::from_env().unwrap_or(power_preference),
            compatible_surface: compatible_surface.as_ref(),
            force_fallback_adapter: settings.software_fallback.force_fallback_adapter(),
            apply_limit_buckets: false,
        };

        let adapter = match instance.request_adapter(&adapter_options).await {
            Ok(adapter) => adapter,
            Err(error) => {
                log::warn!("Adapter request failed: {error}");

                #[cfg(not(target_arch = "wasm32"))]
                let available: Vec<_> = instance
                    .enumerate_adapters(settings.backends)
                    .await
                    .iter()
                    .map(wgpu::Adapter::get_info)
                    .collect();

                #[cfg(target_arch = "wasm32")]
                let available = Vec::new();

                return Err(Error::NoAdapterFound(adapter_report(
                    settings.backends,
                    &adapter_options,
                    &available,
                )));
            }
        };

        if let Some(warning) =
            degraded_warning(settings.software_fallback, adapter.get_info().device_type)
        {
            log::warn!("{warning}");
        }

        log::info!("Selected: {:#?}", adapter.get_info());

        let format = compatible_surface
            .as_ref()
            .and_then(|surface| {
                let capabilities = surface.get_capabilities(&adapter);

                let formats = capabilities.formats.iter().copied();

                log::info!("Available formats: {formats:#?}");

                const BLACKLIST: &[wgpu::TextureFormat] = &[
                    wgpu::TextureFormat::Rgb10a2Unorm,
                    wgpu::TextureFormat::Rgb10a2Uint,
                    wgpu::TextureFormat::Rgba16Float,
                ];

                let mut formats = formats.filter(|format| {
                    format.required_features() == wgpu::Features::empty()
                        && !BLACKLIST.contains(format)
                });

                let format = if color::GAMMA_CORRECTION {
                    formats.find(wgpu::TextureFormat::is_srgb)
                } else {
                    formats.find(|format| !wgpu::TextureFormat::is_srgb(format))
                };

                let format = format.or_else(|| {
                    log::warn!("No format found!");

                    capabilities.formats.first().copied()
                });

                log::info!("Available alpha modes: {:#?}", capabilities.alpha_modes);

                format
            })
            .ok_or(Error::IncompatibleSurface)?;

        log::info!("Selected format: {format:?}");

        #[cfg(target_arch = "wasm32")]
        let limits = [wgpu::Limits::downlevel_webgl2_defaults().using_resolution(adapter.limits())];

        #[cfg(not(target_arch = "wasm32"))]
        let limits = [
            wgpu::Limits::default().using_resolution(adapter.limits()),
            wgpu::Limits::downlevel_defaults().using_resolution(adapter.limits()),
        ];

        let limits = limits.into_iter().map(|limits| wgpu::Limits {
            max_non_sampler_bindings: 2048,
            ..limits
        });

        // Request optional features only when supported by the adapter (e.g., not available in WebGL2).
        let required_features = adapter.features()
            & (wgpu::Features::SHADER_F16
                | wgpu::Features::TEXTURE_FORMAT_16BIT_NORM
                | wgpu::Features::TEXTURE_FORMAT_NV12
                | wgpu::Features::TEXTURE_FORMAT_P010
                | wgpu::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF
                | wgpu::Features::VULKAN_EXTERNAL_MEMORY_FD
                | wgpu::Features::VULKAN_EXTERNAL_MEMORY_WIN32);

        let mut errors = Vec::new();

        for required_limits in limits {
            let result = adapter
                .request_device(&wgpu::DeviceDescriptor {
                    label: Some("iced_wgpu::window::compositor device descriptor"),
                    required_features,
                    required_limits: required_limits.clone(),
                    memory_hints: wgpu::MemoryHints::MemoryUsage,
                    trace: wgpu::Trace::Off,
                    experimental_features: wgpu::ExperimentalFeatures::disabled(),
                })
                .await;

            match result {
                Ok((device, queue)) => {
                    let engine = Engine::new(
                        &adapter,
                        device,
                        queue,
                        format,
                        settings.antialiasing,
                        shell,
                    );

                    return Ok(Compositor {
                        instance,
                        adapter,
                        format,
                        engine,
                        settings,
                    });
                }
                Err(error) => {
                    errors.push((required_limits, error));
                }
            }
        }

        Err(Error::RequestDeviceFailed(errors))
    }
}

/// Creates a [`Compositor`] with the given [`Settings`] and window.
pub async fn new(
    settings: Settings,
    display: impl compositor::Display,
    compatible_window: impl compositor::Window,
    shell: Shell,
) -> Result<Compositor, Error> {
    Compositor::request(settings, display, compatible_window, shell).await
}

/// Keeps the last frame unscaled while the window resizes (#132). The Metal
/// layer's default gravity stretches it to the new size until the next frame
/// is presented, which looks like a zoom during maximize and restore.
#[cfg(all(target_os = "macos", feature = "metal"))]
#[allow(unsafe_code)]
fn keep_contents_unscaled(surface: &wgpu::Surface<'_>) {
    // SAFETY: only a property of the layer changes; the surface is neither
    // destroyed nor used by the GPU here.
    let Some(surface) = (unsafe { surface.as_hal::<wgpu::hal::api::Metal>() }) else {
        return;
    };

    let layer = surface.render_layer().lock();

    // winit's view is flipped, so the layer's `contentsAreFlipped` is YES and
    // `Bottom` aligns the content to the window's top edge on screen.
    // SAFETY: `kCAGravityBottomLeft` is a constant string provided by QuartzCore.
    layer.setContentsGravity(unsafe { objc2_quartz_core::kCAGravityBottomLeft });
}

/// Chooses the alpha mode for a surface out of the ones it supports now.
fn alpha_mode(supported: &[wgpu::CompositeAlphaMode]) -> wgpu::CompositeAlphaMode {
    if supported.contains(&wgpu::CompositeAlphaMode::PreMultiplied) {
        wgpu::CompositeAlphaMode::PreMultiplied
    } else {
        wgpu::CompositeAlphaMode::Auto
    }
}

/// Presents the given primitives with the given [`Compositor`].
pub fn present(
    renderer: &mut Renderer,
    surface: &mut wgpu::Surface<'static>,
    viewport: &Viewport,
    background_color: Color,
    on_pre_present: impl FnOnce(),
) -> Result<(), compositor::SurfaceError> {
    let size = viewport.physical_size();

    if size.width == 0 || size.height == 0 {
        return Err(compositor::SurfaceError::Outdated);
    }

    let (frame, is_suboptimal) = match surface.get_current_texture() {
        wgpu::CurrentSurfaceTexture::Success(frame) => (frame, false),
        // pop-os/iced dfcd989: show the frame, then reconfigure, instead of dropping it
        wgpu::CurrentSurfaceTexture::Suboptimal(frame) => (frame, true),
        wgpu::CurrentSurfaceTexture::Outdated => return Err(compositor::SurfaceError::Outdated),
        wgpu::CurrentSurfaceTexture::Timeout => return Err(compositor::SurfaceError::Timeout),
        wgpu::CurrentSurfaceTexture::Occluded => return Err(compositor::SurfaceError::Occluded),
        wgpu::CurrentSurfaceTexture::Lost => return Err(compositor::SurfaceError::Lost),
        wgpu::CurrentSurfaceTexture::Validation => return Err(compositor::SurfaceError::Other),
    };

    // `configure_surface` clamps the surface to the same limit, so the viewport
    // must match it (pop-os/iced 6522bf6).
    let viewport = &Viewport::with_physical_size(
        clamp_surface_size(
            size,
            renderer.engine.device.limits().max_texture_dimension_2d,
        ),
        viewport.scale(),
    );

    let view = &frame
        .texture
        .create_view(&wgpu::TextureViewDescriptor::default());

    let _submission = renderer.present(
        Some(background_color),
        frame.texture.format(),
        view,
        viewport,
    );

    // Present the frame
    on_pre_present();
    renderer.engine.queue.present(frame);

    if is_suboptimal {
        return Err(compositor::SurfaceError::Outdated);
    }

    Ok(())
}

/// Clamps a surface size to the largest texture the device accepts; a larger
/// surface is a validation error.
fn clamp_surface_size(size: Size<u32>, max_dimension: u32) -> Size<u32> {
    Size::new(
        size.width.min(max_dimension),
        size.height.min(max_dimension),
    )
}

/// Returns the graphics API of the given backend, unless it draws nothing.
fn graphics_api(backend: wgpu::Backend) -> Option<backend::Api> {
    match backend {
        wgpu::Backend::Noop => None,
        wgpu::Backend::Vulkan => Some(backend::Api::Vulkan),
        wgpu::Backend::Metal => Some(backend::Api::Metal),
        wgpu::Backend::Dx12 => Some(backend::Api::DirectX12),
        wgpu::Backend::Gl => Some(backend::Api::OpenGL),
        wgpu::Backend::BrowserWebGpu => Some(backend::Api::WebGPU),
    }
}

/// Returns the name of the given backend, for display.
fn renderer_name(backend: wgpu::Backend) -> String {
    graphics_api(backend).map_or_else(|| format!("{backend:?}"), |api| api.to_string())
}

fn graphics_device(device_type: wgpu::DeviceType) -> backend::GraphicsDevice {
    match device_type {
        wgpu::DeviceType::DiscreteGpu => backend::GraphicsDevice::Discrete,
        wgpu::DeviceType::IntegratedGpu => backend::GraphicsDevice::Integrated,
        wgpu::DeviceType::VirtualGpu => backend::GraphicsDevice::Virtual,
        wgpu::DeviceType::Cpu => backend::GraphicsDevice::Software,
        wgpu::DeviceType::Other => backend::GraphicsDevice::Unknown,
    }
}

impl graphics::Compositor for Compositor {
    type Renderer = Renderer;
    type Surface = wgpu::Surface<'static>;

    async fn new(
        settings: backend::Settings,
        display: impl compositor::Display,
        compatible_window: impl compositor::Window,
        shell: Shell,
    ) -> Result<Self, backend::Error> {
        if settings.backend.hardware().is_none() && !settings.backend.matches("wgpu") {
            return Err(backend::Error::GraphicsAdapterNotFound {
                backend: "wgpu",
                reason: backend::Reason::DidNotMatch {
                    preferred_backend: settings.backend,
                },
            });
        }

        let mut settings = Settings::from(settings);

        if let Some(backends) = wgpu::Backends::from_env() {
            settings.backends = backends;
        }

        if let Some(software_fallback) = SoftwareFallback::from_env() {
            settings.software_fallback = software_fallback;
        }

        if let Some(present_mode) = present_mode_from_env() {
            settings.present_mode = present_mode;
        }

        Ok(new(settings, display, compatible_window, shell).await?)
    }

    fn create_renderer(&self, settings: renderer::Settings) -> Self::Renderer {
        Renderer::new(self.engine.clone(), settings)
    }

    fn create_surface(&mut self, window: impl compositor::Window) -> Self::Surface {
        self.instance
            .create_surface(wgpu::SurfaceTarget::Window(Box::new(window)))
            .expect("Create surface")
    }

    fn configure_surface(&mut self, surface: &mut Self::Surface, width: u32, height: u32) {
        if width == 0 || height == 0 || self.engine.health.is_lost() {
            return;
        }

        let capabilities = surface.get_capabilities(&self.adapter);
        let has_copy_src = capabilities.usages.contains(wgpu::TextureUsages::COPY_SRC);
        let usage = if has_copy_src {
            wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC
        } else {
            wgpu::TextureUsages::RENDER_ATTACHMENT
        };

        // Upstream #3532: the alpha modes a surface supports can change during
        // its lifetime (some Vulkan drivers on Windows stop offering
        // `PreMultiplied` after a resize or restore), so pick one each time.
        let alpha_mode = alpha_mode(&capabilities.alpha_modes);

        // A window past the device limit (several 4K monitors, a high scale)
        // renders clipped instead of failing validation (pop-os/iced 6522bf6).
        let Size { width, height } = clamp_surface_size(
            Size::new(width, height),
            self.engine.device.limits().max_texture_dimension_2d,
        );

        log::debug!("Configuring surface ({width}x{height}) with alpha mode: {alpha_mode:?}");

        surface.configure(
            &self.engine.device,
            &wgpu::SurfaceConfiguration {
                usage,
                format: self.format,
                present_mode: self.settings.present_mode,
                width,
                height,
                alpha_mode,
                view_formats: vec![],
                desired_maximum_frame_latency: 1,
                color_space: wgpu::SurfaceColorSpace::Auto,
            },
        );

        // After every configure: a wgpu with a surface scaling mode may reset
        // the gravity there (gfx-rs/wgpu#10196).
        #[cfg(all(target_os = "macos", feature = "metal"))]
        keep_contents_unscaled(surface);
    }

    fn information(&self) -> compositor::Information {
        let information = self.adapter.get_info();

        compositor::Information {
            adapter: information.name,
            backend: format!("{:?}", information.backend),
            renderer: renderer_name(information.backend),
            api: graphics_api(information.backend),
            device: graphics_device(information.device_type),
            fallback: None,
        }
    }

    fn present(
        &mut self,
        renderer: &mut Self::Renderer,
        surface: &mut Self::Surface,
        viewport: &Viewport,
        background_color: Color,
        on_pre_present: impl FnOnce(),
    ) -> Result<(), compositor::SurfaceError> {
        if self.engine.health.is_lost() {
            return Err(compositor::SurfaceError::DeviceLost);
        }

        present(
            renderer,
            surface,
            viewport,
            background_color,
            on_pre_present,
        )
    }

    fn screenshot(
        &mut self,
        renderer: &mut Self::Renderer,
        viewport: &Viewport,
        background_color: Color,
    ) -> Vec<u8> {
        if self.engine.health.is_lost() {
            return Vec::new();
        }

        renderer.screenshot(viewport, background_color)
    }
}

/// The settings of a [`Compositor`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Settings {
    /// The present mode of the [`Renderer`].
    ///
    /// [`Renderer`]: crate::Renderer
    pub present_mode: wgpu::PresentMode,

    /// The graphics backends to use.
    ///
    /// On Windows the default is DirectX 12, then OpenGL; Vulkan is not
    /// tried unless asked for (`WGPU_BACKEND=vulkan` or an explicit
    /// [`backend::Api::Vulkan`]). Elsewhere it is every backend.
    pub backends: wgpu::Backends,

    /// The power-usage preference for graphics adapters.
    ///
    /// By default, it is [`backend::PowerPreference::None`].
    pub power_preference: backend::PowerPreference,

    /// The antialiasing strategy that will be used for triangle primitives.
    ///
    /// By default, it is `None`.
    pub antialiasing: Option<Antialiasing>,

    /// Whether only software (CPU) adapters may be used.
    ///
    /// By default, it is [`SoftwareFallback::Allow`].
    ///
    /// Apps started through `iced::application` build their [`Settings`] from
    /// [`backend::Settings`], which does not carry this policy; for them it can
    /// only be set with the `ICED_SOFTWARE_FALLBACK` environment variable.
    pub software_fallback: SoftwareFallback,
}

/// The policy for using a software (CPU) graphics adapter, such as `llvmpipe`
/// or WARP.
///
/// It can be overridden with the `ICED_SOFTWARE_FALLBACK` environment variable
/// (`allow` or `always`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SoftwareFallback {
    /// Do not restrict the adapter selection.
    ///
    /// `wgpu` ranks software adapters last, so one is still picked when it is
    /// the only candidate; [`Compositor`] then logs a warning.
    #[default]
    Allow,
    /// Only consider software (CPU) adapters, even if hardware adapters are
    /// available.
    Always,
}

impl SoftwareFallback {
    /// Parses a policy from the value of `ICED_SOFTWARE_FALLBACK`.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "allow" | "auto" | "0" | "false" => Some(Self::Allow),
            "always" | "1" | "true" => Some(Self::Always),
            _ => None,
        }
    }

    /// Reads the policy from the `ICED_SOFTWARE_FALLBACK` environment variable.
    pub fn from_env() -> Option<Self> {
        Self::parse(&std::env::var("ICED_SOFTWARE_FALLBACK").ok()?)
    }

    /// The value of `force_fallback_adapter` for the adapter request.
    fn force_fallback_adapter(self) -> bool {
        matches!(self, Self::Always)
    }
}

/// The warning to log for the selected adapter, if it is running in degraded
/// mode (a software adapter).
fn degraded_warning(
    policy: SoftwareFallback,
    device_type: wgpu::DeviceType,
) -> Option<&'static str> {
    if device_type != wgpu::DeviceType::Cpu {
        return None;
    }

    Some(match policy {
        SoftwareFallback::Always => {
            "Using a software adapter as requested \
             (ICED_SOFTWARE_FALLBACK=always). Rendering will be slow."
        }
        SoftwareFallback::Allow => {
            "No hardware adapter available; using a software adapter. \
             Rendering will be slow."
        }
    })
}

/// Describes a failed adapter selection, listing the backends and options
/// requested and the adapters that were available.
fn adapter_report(
    backends: wgpu::Backends,
    options: &wgpu::RequestAdapterOptions<'_, '_>,
    available: &[wgpu::AdapterInfo],
) -> String {
    let available = if available.is_empty() {
        "none".to_owned()
    } else {
        available
            .iter()
            .map(|info| format!("{} ({:?}, {:?})", info.name, info.backend, info.device_type))
            .collect::<Vec<_>>()
            .join(", ")
    };

    format!(
        "backends: {backends:?}; power preference: {:?}; force fallback adapter: {}; \
         surface given: {}; available adapters: {available}. Set WGPU_BACKEND=gl to try the \
         OpenGL backend, or install a Vulkan driver such as Mesa lavapipe{}",
        options.power_preference,
        options.force_fallback_adapter,
        options.compatible_surface.is_some(),
        if cfg!(target_os = "windows") {
            " (on Windows, Vulkan is only tried with WGPU_BACKEND=vulkan)"
        } else {
            ""
        },
    )
}

/// Picks the default backend set: DirectX 12 and OpenGL on Windows, where
/// some Vulkan drivers crash during device creation, `other` elsewhere.
pub(crate) fn default_backends_for(is_windows: bool, other: wgpu::Backends) -> wgpu::Backends {
    if is_windows {
        wgpu::Backends::DX12 | wgpu::Backends::GL
    } else {
        other
    }
}

/// The default backend set of this platform.
pub(crate) fn default_backends() -> wgpu::Backends {
    default_backends_for(cfg!(target_os = "windows"), wgpu::Backends::all())
}

/// The backend set for the headless renderer.
pub(crate) fn default_headless_backends() -> wgpu::Backends {
    default_backends_for(cfg!(target_os = "windows"), wgpu::Backends::PRIMARY)
}

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            present_mode: wgpu::PresentMode::AutoVsync,
            backends: default_backends(),
            power_preference: backend::PowerPreference::None,
            antialiasing: None,
            software_fallback: SoftwareFallback::default(),
        }
    }
}

impl From<backend::Settings> for Settings {
    fn from(settings: backend::Settings) -> Self {
        let backends = settings
            .backend
            .hardware()
            .map(|api| match api {
                backend::Api::Best => default_backends(),
                backend::Api::Vulkan => wgpu::Backends::VULKAN,
                backend::Api::Metal => wgpu::Backends::METAL,
                backend::Api::DirectX12 => wgpu::Backends::DX12,
                backend::Api::OpenGL => wgpu::Backends::GL,
                backend::Api::WebGPU => wgpu::Backends::BROWSER_WEBGPU,
            })
            .unwrap_or_else(default_backends);

        Self {
            present_mode: if settings.vsync {
                wgpu::PresentMode::AutoVsync
            } else {
                wgpu::PresentMode::AutoNoVsync
            },
            antialiasing: settings.antialiasing.then_some(Antialiasing::MSAAx4),
            backends,
            power_preference: settings.power_preference,
            software_fallback: SoftwareFallback::default(),
        }
    }
}

/// Obtains a [`wgpu::PresentMode`] from the current environment
/// configuration, if set.
///
/// The value returned by this function can be changed by setting
/// the `ICED_PRESENT_MODE` env variable. The possible values are:
///
/// - `vsync` → [`wgpu::PresentMode::AutoVsync`]
/// - `no_vsync` → [`wgpu::PresentMode::AutoNoVsync`]
/// - `immediate` → [`wgpu::PresentMode::Immediate`]
/// - `fifo` → [`wgpu::PresentMode::Fifo`]
/// - `fifo_relaxed` → [`wgpu::PresentMode::FifoRelaxed`]
/// - `mailbox` → [`wgpu::PresentMode::Mailbox`]
pub fn present_mode_from_env() -> Option<wgpu::PresentMode> {
    let present_mode = std::env::var("ICED_PRESENT_MODE").ok()?;

    match present_mode.to_lowercase().as_str() {
        "vsync" => Some(wgpu::PresentMode::AutoVsync),
        "no_vsync" => Some(wgpu::PresentMode::AutoNoVsync),
        "immediate" => Some(wgpu::PresentMode::Immediate),
        "fifo" => Some(wgpu::PresentMode::Fifo),
        "fifo_relaxed" => Some(wgpu::PresentMode::FifoRelaxed),
        "mailbox" => Some(wgpu::PresentMode::Mailbox),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_backend_reports_its_api_and_name() {
        use backend::Api;

        for (backend, api, name) in [
            (wgpu::Backend::Vulkan, Some(Api::Vulkan), "Vulkan"),
            (wgpu::Backend::Metal, Some(Api::Metal), "Metal"),
            (wgpu::Backend::Dx12, Some(Api::DirectX12), "DirectX 12"),
            (wgpu::Backend::Gl, Some(Api::OpenGL), "OpenGL"),
            (wgpu::Backend::BrowserWebGpu, Some(Api::WebGPU), "WebGPU"),
            (wgpu::Backend::Noop, None, "Noop"),
        ] {
            assert_eq!(graphics_api(backend), api);
            assert_eq!(renderer_name(backend), name);
        }
    }

    #[test]
    fn a_cpu_adapter_is_a_software_device() {
        use backend::GraphicsDevice::{Discrete, Integrated, Software, Unknown, Virtual};
        use wgpu::DeviceType;

        assert_eq!(graphics_device(DeviceType::Cpu), Software);
        assert_eq!(graphics_device(DeviceType::DiscreteGpu), Discrete);
        assert_eq!(graphics_device(DeviceType::IntegratedGpu), Integrated);
        assert_eq!(graphics_device(DeviceType::VirtualGpu), Virtual);
        assert_eq!(graphics_device(DeviceType::Other), Unknown);
    }

    #[test]
    fn alpha_mode_prefers_premultiplied_and_falls_back_to_auto() {
        use wgpu::CompositeAlphaMode::{Auto, Opaque, PostMultiplied, PreMultiplied};

        assert_eq!(alpha_mode(&[Opaque, PreMultiplied]), PreMultiplied);
        // Upstream #3532: a surface that stopped offering `PreMultiplied`
        // after a resize must not be configured with it.
        assert_eq!(alpha_mode(&[Opaque, PostMultiplied]), Auto);
        assert_eq!(alpha_mode(&[]), Auto);
    }

    #[test]
    fn surface_size_is_clamped_to_the_device_limit() {
        assert_eq!(
            clamp_surface_size(Size::new(800, 600), 8192),
            Size::new(800, 600)
        );
        assert_eq!(
            clamp_surface_size(Size::new(15360, 600), 8192),
            Size::new(8192, 600)
        );
        assert_eq!(
            clamp_surface_size(Size::new(600, 20000), 16384),
            Size::new(600, 16384)
        );
        assert_eq!(
            clamp_surface_size(Size::new(8192, 8192), 8192),
            Size::new(8192, 8192)
        );
    }

    #[test]
    fn windows_defaults_to_dx12_then_gl_without_vulkan() {
        let windows = default_backends_for(true, wgpu::Backends::all());

        assert_eq!(windows, wgpu::Backends::DX12 | wgpu::Backends::GL);
        assert!(!windows.contains(wgpu::Backends::VULKAN));
    }

    #[test]
    fn other_platforms_keep_their_default_backends() {
        assert_eq!(
            default_backends_for(false, wgpu::Backends::all()),
            wgpu::Backends::all()
        );
        assert_eq!(
            default_backends_for(false, wgpu::Backends::PRIMARY),
            wgpu::Backends::PRIMARY
        );
    }

    #[test]
    fn best_maps_to_default_and_explicit_apis_map_exactly() {
        let settings = |api| {
            Settings::from(backend::Settings {
                backend: backend::Backend::Hardware(api),
                ..backend::Settings::default()
            })
            .backends
        };

        assert_eq!(settings(backend::Api::Best), default_backends());
        assert_eq!(settings(backend::Api::Vulkan), wgpu::Backends::VULKAN);
        assert_eq!(settings(backend::Api::DirectX12), wgpu::Backends::DX12);
        assert_eq!(settings(backend::Api::OpenGL), wgpu::Backends::GL);
    }

    /// An instance with the backends the compositor uses by default, so the
    /// tests never create a device on a backend apps would not use (Intel's
    /// Vulkan driver crashes in `vkCreateDescriptorPool` on Windows).
    fn test_instance() -> wgpu::Instance {
        wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: default_backends(),
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        })
    }

    /// Creates a device with an adapter, if the machine has one.
    fn device() -> Option<(wgpu::Device, wgpu::Queue)> {
        futures::executor::block_on(async {
            let instance = test_instance();

            let adapter = instance
                .request_adapter(&wgpu::RequestAdapterOptions {
                    force_fallback_adapter: false,
                    ..wgpu::RequestAdapterOptions::default()
                })
                .await
                .ok()?;

            adapter
                .request_device(&wgpu::DeviceDescriptor::default())
                .await
                .ok()
        })
    }

    /// Fails when `ICED_REQUIRE_GPU_TESTS` is set, so CI cannot skip silently.
    fn skip_gpu_test(reason: &str) {
        assert!(
            std::env::var_os("ICED_REQUIRE_GPU_TESTS").is_none(),
            "ICED_REQUIRE_GPU_TESTS is set but: {reason}"
        );

        eprintln!("{reason}; skipping");
    }

    #[test]
    fn starts_healthy() {
        let health = DeviceHealth::default();

        assert!(!health.is_lost());
        assert_eq!(health.uncaptured_errors(), 0);
    }

    #[test]
    fn lost_device_is_flagged() {
        let health = DeviceHealth::default();

        health.mark_lost(wgpu::DeviceLostReason::Unknown, "driver reset");

        assert!(health.is_lost());
    }

    #[test]
    fn destroying_the_device_marks_it_lost() {
        let Some((device, _queue)) = device() else {
            skip_gpu_test("no graphics adapter available");
            return;
        };

        struct Redraws(Arc<AtomicU64>);

        impl graphics::shell::Notifier for Redraws {
            fn tick(&self) {}
            fn request_redraw(&self) {
                let _ = self.0.fetch_add(1, Ordering::Relaxed);
            }
            fn invalidate_layout(&self) {}
        }

        let redraws = Arc::new(AtomicU64::new(0));

        let health = Arc::new(DeviceHealth::default());
        health.install(&device, Shell::new(Redraws(Arc::clone(&redraws))));

        assert!(!health.is_lost());

        device.destroy();
        let _ = device.poll(wgpu::PollType::wait_indefinitely());

        assert!(health.is_lost());
        assert_eq!(redraws.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn screenshot_returns_early_on_a_lost_device() {
        let (instance, adapter) = futures::executor::block_on(async {
            let instance = test_instance();
            let adapter = instance
                .request_adapter(&wgpu::RequestAdapterOptions::default())
                .await
                .ok();

            (instance, adapter)
        });

        let _instance = instance;

        let Some(adapter) = adapter else {
            skip_gpu_test("no graphics adapter available");
            return;
        };

        let Ok((device, queue)) =
            futures::executor::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default()))
        else {
            skip_gpu_test("the adapter could not provide a device");
            return;
        };

        let engine = Engine::new(
            &adapter,
            device,
            queue,
            wgpu::TextureFormat::Rgba8Unorm,
            None,
            Shell::headless(),
        );

        let mut renderer =
            Renderer::new(engine.clone(), crate::core::renderer::Settings::default());
        let viewport = Viewport::with_physical_size(
            crate::core::Size::new(8, 8),
            crate::core::renderer::Scale::default(),
        );

        assert!(!renderer.screenshot(&viewport, Color::BLACK).is_empty());

        engine
            .health
            .mark_lost(wgpu::DeviceLostReason::Unknown, "test");

        assert!(renderer.screenshot(&viewport, Color::BLACK).is_empty());

        #[cfg(feature = "image")]
        {
            use crate::core::image::Renderer as _;

            assert!(
                renderer
                    .load_image(&crate::core::image::Handle::from_rgba(1, 1, vec![0; 4]))
                    .is_err()
            );
        }
    }

    #[cfg(all(feature = "image", not(target_arch = "wasm32")))]
    #[test]
    fn allocate_image_resolves_with_an_error_on_a_lost_device() {
        use crate::graphics::shell::Notifier;
        use std::sync::atomic::AtomicUsize;
        use std::time::{Duration, Instant};

        struct Counter(Arc<AtomicUsize>);

        impl Notifier for Counter {
            fn tick(&self) {
                let _ = self.0.fetch_add(1, Ordering::SeqCst);
            }
            fn request_redraw(&self) {}
            fn invalidate_layout(&self) {}
        }

        let (instance, adapter) = futures::executor::block_on(async {
            let instance = test_instance();
            let adapter = instance
                .request_adapter(&wgpu::RequestAdapterOptions::default())
                .await
                .ok();

            (instance, adapter)
        });

        let _instance = instance;

        let Some(adapter) = adapter else {
            skip_gpu_test("no graphics adapter available");
            return;
        };

        let Ok((device, queue)) =
            futures::executor::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default()))
        else {
            skip_gpu_test("the adapter could not provide a device");
            return;
        };

        let ticks = Arc::new(AtomicUsize::new(0));

        let engine = Engine::new(
            &adapter,
            device,
            queue,
            wgpu::TextureFormat::Rgba8Unorm,
            None,
            Shell::new(Counter(Arc::clone(&ticks))),
        );

        let mut renderer =
            Renderer::new(engine.clone(), crate::core::renderer::Settings::default());

        engine
            .health
            .mark_lost(wgpu::DeviceLostReason::Unknown, "test");

        let (sender, receiver) = std::sync::mpsc::channel();

        use crate::core::Renderer as _;

        renderer.allocate_image(
            &crate::core::image::Handle::from_rgba(1, 1, vec![0; 4]),
            move |result| {
                let _ = sender.send(result);
            },
        );

        let deadline = Instant::now() + Duration::from_secs(10);

        while ticks.load(Ordering::SeqCst) == 0 {
            assert!(Instant::now() < deadline, "the shell was never ticked");
            std::thread::sleep(Duration::from_millis(5));
        }

        renderer.tick();

        assert!(
            receiver
                .try_recv()
                .expect("callback should have fired")
                .is_err()
        );
    }

    fn error_source() -> wgpu::ErrorSource {
        "test".into()
    }

    #[test]
    fn out_of_memory_and_internal_errors_are_counted_without_panicking() {
        let health = DeviceHealth::default();

        health.record_error(&wgpu::Error::OutOfMemory {
            source: error_source(),
        });
        health.record_error(&wgpu::Error::Internal {
            source: error_source(),
            description: "internal".to_owned(),
        });

        assert_eq!(health.uncaptured_errors(), 2);
        assert!(!health.is_lost());
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "wgpu validation error")]
    fn validation_errors_panic_in_debug_builds() {
        let health = DeviceHealth::default();

        health.record_error(&wgpu::Error::Validation {
            source: error_source(),
            description: "broken pipeline".to_owned(),
        });
    }

    #[test]
    fn error_logging_is_rate_limited() {
        let logged = (0..1000).filter(|&n| should_log(n)).count();

        assert!(should_log(0) && should_log(7));
        assert!(!should_log(8) && !should_log(100));
        assert!(logged < 20, "logged {logged} of 1000");
    }

    #[test]
    fn only_validation_errors_may_panic() {
        assert!(!panics_on(&wgpu::Error::OutOfMemory {
            source: error_source(),
        }));
        assert!(!panics_on(&wgpu::Error::Internal {
            source: error_source(),
            description: String::new(),
        }));
    }

    #[test]
    fn warning_follows_adapter_and_policy() {
        use wgpu::DeviceType;

        for policy in [SoftwareFallback::Allow, SoftwareFallback::Always] {
            assert_eq!(degraded_warning(policy, DeviceType::DiscreteGpu), None);
            assert_eq!(degraded_warning(policy, DeviceType::IntegratedGpu), None);
        }

        let allow = degraded_warning(SoftwareFallback::Allow, DeviceType::Cpu).unwrap();
        let always = degraded_warning(SoftwareFallback::Always, DeviceType::Cpu).unwrap();

        assert!(allow.contains("No hardware adapter"));
        assert!(always.contains("as requested"));
        assert!(!always.contains("No hardware adapter"));
        assert_eq!(SoftwareFallback::default(), SoftwareFallback::Allow);
        assert!(!SoftwareFallback::Allow.force_fallback_adapter());
        assert!(SoftwareFallback::Always.force_fallback_adapter());
    }

    #[test]
    fn parses_policy() {
        assert_eq!(
            SoftwareFallback::parse("allow"),
            Some(SoftwareFallback::Allow)
        );
        assert_eq!(
            SoftwareFallback::parse(" Allow "),
            Some(SoftwareFallback::Allow)
        );
        assert_eq!(
            SoftwareFallback::parse("ALWAYS"),
            Some(SoftwareFallback::Always)
        );
        assert_eq!(SoftwareFallback::parse("1"), Some(SoftwareFallback::Always));
        assert_eq!(SoftwareFallback::parse("0"), Some(SoftwareFallback::Allow));
        assert_eq!(
            SoftwareFallback::parse("auto"),
            Some(SoftwareFallback::Allow)
        );
        assert_eq!(SoftwareFallback::parse("never"), None);
        assert_eq!(SoftwareFallback::parse("sometimes"), None);
    }

    #[test]
    fn report_lists_adapters() {
        let options = wgpu::RequestAdapterOptions::default();

        let empty = adapter_report(wgpu::Backends::VULKAN, &options, &[]);
        assert!(empty.starts_with("backends: "));
        assert!(empty.contains("VULKAN"));
        assert!(empty.contains("WGPU_BACKEND=gl"));
        assert!(!empty.contains("ICED_SOFTWARE_FALLBACK"));
        assert!(empty.contains("force fallback adapter: false"));
        assert!(empty.contains("surface given: false"));
        assert!(empty.contains("available adapters: none"));
        assert!(!empty.contains("Surface"));

        let mut info = wgpu::AdapterInfo::new(wgpu::DeviceType::Cpu, wgpu::Backend::Vulkan);
        info.name = "llvmpipe".to_owned();
        let report = adapter_report(wgpu::Backends::all(), &options, &[info]);
        assert!(report.contains("llvmpipe (Vulkan, Cpu)"));
    }
}
