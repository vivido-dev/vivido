#[cfg(all(feature = "test-util", target_os = "macos"))]
mod overlay_stream_check;

use std::borrow::Cow;
use std::cell::RefCell;
use std::rc::{Rc, Weak};
#[cfg(any(unix, windows))]
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Arc, LazyLock};
#[cfg(any(unix, windows))]
use std::time::Instant;

use parking_lot::Mutex;
use pollster::block_on;
use vello::kurbo::{Affine, Rect};
use vello::peniko::{Color, Fill, Gradient};
use vello::util::{RenderContext, RenderSurface};
use vello::{AaConfig, AaSupport, RenderParams, Renderer, RendererOptions, Scene};
use winit::dpi::{PhysicalPosition, PhysicalSize};
#[cfg(windows)]
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

#[cfg(windows)]
use windows::Win32::Graphics::DirectComposition::{
    DCompositionCreateDevice2, IDCompositionDevice, IDCompositionTarget, IDCompositionVisual,
};
#[cfg(windows)]
use windows::core::{IUnknown, Interface};

use crate::display::SizeInfo;
use crate::display::corners::CornerMask;
#[cfg(any(unix, windows))]
use crate::display::media::CaptureRedaction;
use crate::display::media::VividMediaRenderer;
use crate::display::window::RenderSource;

#[derive(Debug)]
/// A failure while creating or using this module's display resources.
pub enum Error {
    /// Native GPU surface creation failed.
    CreateSurface(vello::Error),
    /// GPU renderer initialization failed.
    CreateRenderer(vello::Error),
    /// Rendering failed or produced a render-related event.
    Render(vello::Error),
    /// The native surface configuration was rejected.
    SurfaceValidation,
    /// No compatible offscreen graphics adapter was available.
    NoOffscreenAdapter(String),
    /// No compatible graphics device was available for the window.
    NoWindowDevice,
    /// The graphics device is unavailable or lost.
    GpuUnavailable(String),
    /// Native Windows composition initialization or presentation failed.
    #[cfg(windows)]
    WindowsComposition(windows::core::Error),
}

/// Maximum raw screenshot readback allocation.
#[cfg(any(unix, windows, test))]
const MAX_SCREENSHOT_BYTES: u64 = 256 * 1024 * 1024;

/// Number of bytes in one captured RGBA pixel.
#[cfg(any(unix, windows, test))]
const SCREENSHOT_PIXEL_BYTES: u32 = 4;

#[cfg(any(unix, windows, test))]
#[derive(Debug)]
/// A failure while capturing or reading a rendered frame.
pub enum ScreenshotError {
    #[cfg(any(unix, windows))]
    /// No completed frame is available to capture.
    NoPresentedFrame,
    /// The requested capture exceeds resource limits.
    TooLarge,
    #[cfg(any(unix, windows))]
    /// GPU device operation failed.
    Device(String),
    #[cfg(any(unix, windows))]
    /// GPU frame readback failed.
    Readback(String),
}

#[cfg(any(unix, windows, test))]
impl std::fmt::Display for ScreenshotError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            #[cfg(any(unix, windows))]
            Self::NoPresentedFrame => formatter.write_str("no displayed frame is available"),
            Self::TooLarge => formatter.write_str("screenshot exceeds the 256 MiB readback limit"),
            #[cfg(any(unix, windows))]
            Self::Device(err) => write!(formatter, "screenshot device polling failed: {err}"),
            #[cfg(any(unix, windows))]
            Self::Readback(err) => write!(formatter, "screenshot readback failed: {err}"),
        }
    }
}

#[cfg(any(unix, windows, test))]
impl std::error::Error for ScreenshotError {}

/// A GPU export tied to its original renderer's health.
#[cfg(all(feature = "gpu-sharing", target_os = "macos"))]
pub struct SharedFrame {
    pending: vivid_sdk::gpu_share::Pending,
    health: GpuHealth,
}
#[cfg(all(feature = "gpu-sharing", target_os = "macos"))]
impl std::fmt::Debug for SharedFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedFrame").finish_non_exhaustive()
    }
}
#[cfg(all(feature = "gpu-sharing", target_os = "macos"))]
impl SharedFrame {
    /// Offers the original Metal mapping to a GUI before the producer finishes. The ticket
    /// permits preparing the dependency only. Sampling still requires a successful poll.
    pub fn import_ticket(&self) -> Option<vivid_sdk::gpu_share::PendingImport> {
        self.pending.import_ticket()
    }
    /// Polls its original GPU device and health without waiting for completion.
    ///
    /// # Errors
    /// Returns an error for a failed, consumed or expired export.
    pub fn poll(&mut self) -> Result<Option<Arc<vivid_sdk::gpu_share::Frame>>, ScreenshotError> {
        self.health.check().map_err(|error| ScreenshotError::Readback(error.to_string()))?;
        let frame =
            self.pending.poll().map_err(|error| ScreenshotError::Readback(error.to_string()))?;
        self.health.check().map_err(|error| ScreenshotError::Readback(error.to_string()))?;
        Ok(frame)
    }
    /// Retires submitted work during native worker teardown.
    ///
    /// This waits only on the worker and never grants display authority.
    ///
    /// # Errors
    /// Returns an error for failed/expired work or failed producer health.
    pub fn wait(self) -> Result<Arc<vivid_sdk::gpu_share::Frame>, ScreenshotError> {
        let frame =
            self.pending.wait().map_err(|error| ScreenshotError::Readback(error.to_string()))?;
        self.health.check().map_err(|error| ScreenshotError::Readback(error.to_string()))?;
        Ok(frame)
    }
}

/// Asynchronous GPU screenshot readback.
#[cfg(any(unix, windows))]
pub struct ScreenshotReadback {
    health: GpuHealth,
    receiver: Receiver<Result<Vec<u8>, String>>,
    /// Width in this value's coordinate system.
    pub width: u32,
    /// Height in this value's coordinate system.
    pub height: u32,
    /// GPU readback row stride including alignment padding.
    pub padded_bytes_per_row: u32,
    /// Instant at which this operation began.
    pub started: Instant,
    /// Capture regions that must be redacted before export.
    pub redactions: Vec<CaptureRedaction>,
}

/// Completed screenshot pixels with WebGPU row padding still present.
#[cfg(any(unix, windows))]
#[derive(Debug)]
pub struct ScreenshotPixels {
    /// Payload bytes or the declared payload byte count.
    pub bytes: Vec<u8>,
    /// Width in this value's coordinate system.
    pub width: u32,
    /// Height in this value's coordinate system.
    pub height: u32,
    /// GPU readback row stride including alignment padding.
    pub padded_bytes_per_row: u32,
    /// Capture regions that must be redacted before export.
    pub redactions: Vec<CaptureRedaction>,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::CreateSurface(err) => write!(f, "failed to create render surface: {err}"),
            Self::CreateRenderer(err) => write!(f, "failed to create renderer: {err}"),
            Self::Render(err) => write!(f, "failed to render scene: {err}"),
            Self::SurfaceValidation => write!(f, "surface texture validation failed"),
            Self::NoOffscreenAdapter(err) => write!(f, "{err}"),
            Self::NoWindowDevice => {
                f.write_str("an embedded renderer requires an initialized window renderer")
            },
            Self::GpuUnavailable(error) => write!(f, "GPU is unavailable: {error}"),
            #[cfg(windows)]
            Self::WindowsComposition(err) => {
                write!(f, "failed to initialize Windows composition: {err}")
            },
        }
    }
}

impl std::error::Error for Error {}

#[cfg(all(feature = "gpu-sharing", target_os = "linux"))]
mod linux_export;
#[cfg(all(feature = "test-util", feature = "gpu-sharing", target_os = "linux"))]
pub use linux_export::HeldExport;
#[cfg(all(feature = "gpu-sharing", target_os = "linux"))]
type CachedRenderer = linux_export::DeviceResource<Renderer>;
#[cfg(all(feature = "gpu-sharing", target_os = "linux"))]
type CachedMedia = linux_export::DeviceResource<VividMediaRenderer>;
#[cfg(not(all(feature = "gpu-sharing", target_os = "linux")))]
type CachedMedia = VividMediaRenderer;
#[cfg(not(all(feature = "gpu-sharing", target_os = "linux")))]
use vello::Renderer as CachedRenderer;

struct PaneTarget {
    texture: wgpu::Texture,
    view: wgpu::TextureView,
}

#[cfg(all(feature = "gpu-sharing", target_os = "linux"))]
type OwnedTarget = linux_export::DeviceResource<PaneTarget>;
#[cfg(not(all(feature = "gpu-sharing", target_os = "linux")))]
type OwnedTarget = PaneTarget;

/// GPU resources for rendering window, offscreen, and embedded scenes.
pub struct SceneRenderer {
    /// Owns the wgpu instance and the surface's device. Absent when rendering offscreen.
    context: Option<SharedRenderContext>,
    /// Keeps shared offscreen setup alive until the last offscreen window closes.
    _offscreen_context: Option<Rc<OffscreenContext>>,
    /// Absent when rendering offscreen: there is no windowing-system surface to present to.
    surface: Option<Box<RenderSurface<'static>>>,
    /// Owns the DirectComposition visual tree backing a Windows surface.
    #[cfg(windows)]
    composition: Option<WindowsComposition>,
    renderer: Rc<RefCell<CachedRenderer>>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    gpu_health: GpuHealth,
    /// Whether the render target has a drawable (non-zero) size.
    valid_target: bool,
    max_surface_dimension: u32,
    media: CachedMedia,
    overlays: super::overlay::OverlayRenderer,
    /// Rounds the finished frame's corners. Built only for a window which draws its own frame.
    corners: Option<CornerMask>,
    /// Physical corner radius applied to the finished frame; zero leaves the corners square.
    corner_radius: f32,
    #[cfg(all(feature = "gpu-sharing", target_os = "linux"))]
    queued_source: RefCell<std::sync::Weak<()>>,
    #[cfg(all(any(test, feature = "test-util"), feature = "gpu-sharing", target_os = "linux"))]
    hold_next_export: RefCell<Option<std::sync::mpsc::SyncSender<linux_export::HeldExport>>>,
    render_target: OwnedTarget,
    /// Size of `render_target`, which is also the surface size when there is a surface.
    target_size: PhysicalSize<u32>,
    /// Whether `render_target` holds a frame. Screenshots read that texture, not the swapchain,
    /// so this is set by both the windowed and the offscreen path.
    has_rendered_frame: bool,
    /// Whether the window-sized GPU memory has been handed back while the window is hidden.
    hidden_released: bool,
    #[cfg(all(feature = "test-util", target_os = "macos"))]
    stream_check: RefCell<Option<overlay_stream_check::Probe>>,
}

#[cfg(windows)]
struct WindowsComposition {
    device: IDCompositionDevice,
    _target: IDCompositionTarget,
    visual: IDCompositionVisual,
}

#[cfg(windows)]
impl WindowsComposition {
    fn new(window: &winit::window::Window) -> windows::core::Result<Self> {
        let handle = window.window_handle().expect("Winit window must have a native handle");
        let RawWindowHandle::Win32(handle) = handle.as_raw() else {
            unreachable!("Windows can only create Win32 window handles");
        };
        let hwnd = windows::Win32::Foundation::HWND(handle.hwnd.get() as *mut std::ffi::c_void);
        // SAFETY: this native window was obtained on its owning event-loop thread.
        unsafe { super::windows_live_move::install(hwnd.0) }?;

        // SAFETY: No external device pointer is supplied; the call returns an owned COM interface.
        let device: IDCompositionDevice = unsafe { DCompositionCreateDevice2(None::<&IUnknown>) }?;
        // Put the visual above any HWND client/child content. The HWND itself has no redirection
        // bitmap, so transparent visual pixels reach the desktop compositor directly.
        // SAFETY: The HWND belongs to the live event-loop window and the COM device remains retained.
        let target = unsafe { device.CreateTargetForHwnd(hwnd, true) }?;
        // SAFETY: The retained COM device creates an owned visual interface.
        let visual = unsafe { device.CreateVisual() }?;
        // SAFETY: Both retained COM interfaces are live and remain owned by the composition object.
        unsafe {
            target.SetRoot(&visual)?;
        }

        Ok(Self { device, _target: target, visual })
    }

    fn commit(&self) -> windows::core::Result<()> {
        // SAFETY: The retained composition device is live and this call retains no Rust borrows.
        unsafe { self.device.Commit() }
    }
}

/// Latest GPU frame retained by an embedded Vivido window.
pub struct EmbeddedFrame<'a> {
    texture: &'a wgpu::Texture,
    /// Physical-pixel dimensions.
    pub size: PhysicalSize<u32>,
}

/// Placement of an embedded frame in a window render target.
#[derive(Debug)]
pub struct EmbeddedFramePlacement<'a> {
    /// Borrowed embedded frame resources.
    pub frame: EmbeddedFrame<'a>,
    /// Physical-pixel placement origin.
    pub origin: PhysicalPosition<u32>,
}

/// Main-thread render context shared by every window surface.
///
/// Vello keeps adapters/devices in the context, so reusing it prevents each terminal pane and
/// host chrome surface from allocating another wgpu device. A renderer is cached per compatible
/// device and driven serially by the application's event loop; surfaces and render targets remain
/// window-local.
#[derive(Clone)]
pub struct SharedRenderContext(Rc<RefCell<SharedRenderState>>);

struct SharedRenderState {
    context: RenderContext,
    renderers: Vec<Option<Rc<RefCell<CachedRenderer>>>>,
    device_health: Vec<GpuHealth>,
}

/// Offscreen windows share device and pipeline setup, but keep their own render targets.
struct OffscreenContext {
    device: wgpu::Device,
    queue: wgpu::Queue,
    renderer: Rc<RefCell<CachedRenderer>>,
    health: GpuHealth,
}

/// wgpu reports device loss through a callback, then returns invalid resources from subsequent
/// allocations. Creating a view of such a texture invokes its default panic handler. Retain the
/// first failure instead, so resize and rendering can enter recovery without a modal panic dialog.
#[derive(Clone, Default)]
struct GpuHealth {
    failure: Arc<Mutex<Option<String>>>,
    #[cfg(all(feature = "gpu-sharing", target_os = "linux"))]
    submitter: Arc<std::sync::OnceLock<std::io::Result<linux_export::Submitter>>>,
}

impl GpuHealth {
    fn monitor(device: &wgpu::Device) -> Self {
        let health = Self::default();
        // The Linux submitter owns a queue until shutdown. Device callbacks
        // retain only the failure cell, so the last renderer can close its sender.
        let errors = health.failure.clone();
        device.on_uncaptured_error(Arc::new(move |error| {
            errors.lock().get_or_insert_with(|| error.to_string());
        }));
        let loss = health.failure.clone();
        device.set_device_lost_callback(move |reason, message| {
            loss.lock().get_or_insert_with(|| format!("device lost ({reason:?}): {message}"));
        });
        health
    }

    fn failed(&self) -> bool {
        self.failure.lock().is_some()
    }

    fn check(&self) -> Result<(), Error> {
        match &*self.failure.lock() {
            Some(error) => Err(Error::GpuUnavailable(error.clone())),
            None => Ok(()),
        }
    }
}

impl SharedRenderState {
    fn health_for(&mut self, device_id: usize) -> GpuHealth {
        while self.device_health.len() <= device_id {
            let device = &self.context.devices[self.device_health.len()].device;
            self.device_health.push(GpuHealth::monitor(device));
        }
        self.device_health[device_id].clone()
    }

    fn renderer_for(
        &mut self,
        device_id: usize,
        device: &wgpu::Device,
    ) -> Result<Rc<RefCell<CachedRenderer>>, vello::Error> {
        if self.renderers.len() <= device_id {
            self.renderers.resize_with(device_id + 1, || None);
        }
        if let Some(renderer) = &self.renderers[device_id] {
            return Ok(Rc::clone(renderer));
        }

        let renderer = create_renderer(device)?;
        #[cfg(all(feature = "gpu-sharing", target_os = "linux"))]
        let renderer = CachedRenderer::new(renderer);
        let renderer = Rc::new(RefCell::new(renderer));
        self.renderers[device_id] = Some(Rc::clone(&renderer));
        Ok(renderer)
    }
}

impl SharedRenderContext {
    /// Create lazily initialized rendering resources shared by embedded panes.
    pub fn new() -> Self {
        Self::from_context(create_window_render_context())
    }

    fn from_context(context: RenderContext) -> Self {
        Self(Rc::new(RefCell::new(SharedRenderState {
            context,
            renderers: Vec::new(),
            device_health: Vec::new(),
        })))
    }
}

impl Default for SharedRenderContext {
    fn default() -> Self {
        Self::new()
    }
}

thread_local! {
    static WINDOW_RENDER_CONTEXT: RefCell<Option<SharedRenderContext>> = const { RefCell::new(None) };
    static OFFSCREEN_RENDER_CONTEXT: RefCell<Weak<OffscreenContext>> = const { RefCell::new(Weak::new()) };
}

fn offscreen_render_context() -> Result<Rc<OffscreenContext>, Error> {
    OFFSCREEN_RENDER_CONTEXT.with(|slot| {
        let mut slot = slot.borrow_mut();
        if let Some(context) = slot.upgrade()
            && !context.health.failed()
        {
            return Ok(context);
        }
        // Existing windows retain a lost device until they rebuild. All recovering and newly
        // created windows share the healthy replacement. The weak cache releases GPU resources
        // with the last window, before platform thread-local teardown.
        let (device, queue) = offscreen_device()?;
        let health = GpuHealth::monitor(&device);
        let renderer = create_renderer(&device).map_err(Error::CreateRenderer)?;
        #[cfg(all(feature = "gpu-sharing", target_os = "linux"))]
        let renderer = CachedRenderer::new(renderer);
        let renderer = Rc::new(RefCell::new(renderer));
        let context = Rc::new(OffscreenContext { device, queue, renderer, health });
        *slot = Rc::downgrade(&context);
        Ok(context)
    })
}

fn window_render_context() -> SharedRenderContext {
    WINDOW_RENDER_CONTEXT.with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot
            .as_ref()
            .is_some_and(|context| context.0.borrow().device_health.iter().any(GpuHealth::failed))
        {
            // Vello reuses any compatible adapter's cached device, including a lost device.
            // Old windows retain their context until they recover; new renderers share this one.
            reset_window_render_context(&mut slot);
        }
        slot.get_or_insert_with(SharedRenderContext::new).clone()
    })
}

#[cfg(not(windows))]
fn create_window_render_context() -> RenderContext {
    RenderContext::new()
}

#[cfg(windows)]
fn create_window_render_context() -> RenderContext {
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
        display: None,
        backends: wgpu::Backends::from_env().unwrap_or(wgpu::Backends::DX12),
        flags: wgpu::InstanceFlags::from_build_config().with_env(),
        memory_budget_thresholds: wgpu::MemoryBudgetThresholds::default(),
        backend_options: wgpu::BackendOptions::from_env_or_default(),
    });
    RenderContext { instance, devices: Vec::new() }
}

/// Drop main-thread render contexts before platform thread-local teardown begins.
pub fn shutdown_window_render_context() {
    WINDOW_RENDER_CONTEXT.with(|slot| {
        slot.borrow_mut().take();
    });
    OFFSCREEN_RENDER_CONTEXT.with(|slot| {
        *slot.borrow_mut() = Weak::new();
    });
}

fn retire_window_render_context(context: &SharedRenderContext) {
    WINDOW_RENDER_CONTEXT.with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot.as_ref().is_some_and(|current| Rc::ptr_eq(&current.0, &context.0)) {
            reset_window_render_context(&mut slot);
        }
    });
}

fn reset_window_render_context(slot: &mut Option<SharedRenderContext>) {
    #[cfg(target_os = "linux")]
    if let Some(current) = slot {
        // Retiring one Vulkan instance can invalidate NVIDIA's Wayland dispatch
        // while another window is still presenting. Replace the device cache on
        // the same instance, which shutdown releases with the final context.
        let instance = current.0.borrow().context.instance.clone();
        *current =
            SharedRenderContext::from_context(RenderContext { instance, devices: Vec::new() });
        return;
    }
    *slot = None;
}

impl SceneRenderer {
    /// Create GPU rendering resources for the requested target and dimensions.
    ///
    /// # Errors
    ///
    /// Returns a renderer error if adapter, device, or target initialization fails.
    pub fn new(
        source: RenderSource,
        size: PhysicalSize<u32>,
        transparent: bool,
    ) -> Result<Self, Error> {
        let size = clamp_render_size(size, wgpu::Limits::default().max_texture_dimension_2d);
        let mut offscreen_context = None;
        let valid_target = size.width != 0 && size.height != 0;
        #[cfg(windows)]
        let mut composition = None;

        let (context, surface, device, queue, target_size, renderer, gpu_health) = match source {
            RenderSource::Surface(window) => {
                let context = window_render_context();
                let mut context_ref = context.0.borrow_mut();

                #[cfg(windows)]
                let current_composition =
                    WindowsComposition::new(&window).map_err(Error::WindowsComposition)?;
                #[cfg(windows)]
                // SAFETY: the native window owns these handles and is retained until the GPU surface is dropped.
                let wgpu_surface = unsafe {
                    context_ref.context.instance.create_surface_unsafe(
                        wgpu::SurfaceTargetUnsafe::CompositionVisual(
                            current_composition.visual.as_raw(),
                        ),
                    )
                }
                .map_err(|err| Error::CreateSurface(err.into()))?;

                #[cfg(not(windows))]
                let wgpu_surface = context_ref
                    .context
                    .instance
                    .create_surface(window)
                    .map_err(|err| Error::CreateSurface(err.into()))?;

                // Vello's convenience constructor configures once with Auto alpha before callers
                // can select a mode. DXGI cannot change a swapchain's alpha mode via
                // ResizeBuffers, so construct it here and make PreMultiplied part of the very
                // first configure call.
                let surface = create_window_surface(
                    &mut context_ref,
                    wgpu_surface,
                    size.width.max(1),
                    size.height.max(1),
                    transparent,
                )?;

                #[cfg(windows)]
                {
                    current_composition.commit().map_err(Error::WindowsComposition)?;
                    composition = Some(current_composition);
                }

                let handle = &context_ref.context.devices[surface.dev_id];
                let (device, queue) = (handle.device.clone(), handle.queue.clone());
                let gpu_health = context_ref.health_for(surface.dev_id);
                let renderer = context_ref
                    .renderer_for(surface.dev_id, &device)
                    .map_err(Error::CreateRenderer)?;
                let target_size = PhysicalSize::new(surface.config.width, surface.config.height);
                drop(context_ref);
                (
                    Some(context),
                    Some(Box::new(surface)),
                    device,
                    queue,
                    target_size,
                    renderer,
                    gpu_health,
                )
            },
            RenderSource::Offscreen => {
                let shared = offscreen_render_context()?;
                let device = shared.device.clone();
                let queue = shared.queue.clone();
                let renderer = Rc::clone(&shared.renderer);
                let gpu_health = shared.health.clone();
                offscreen_context = Some(shared);
                // Nothing can refuse an offscreen size, but keep the same minimum-1 clamp so the
                // texture is always creatable.
                let target_size = PhysicalSize::new(size.width.max(1), size.height.max(1));
                (None, None, device, queue, target_size, renderer, gpu_health)
            },
            RenderSource::Embedded => {
                let context = window_render_context();
                let mut context_ref = context.0.borrow_mut();
                let Some(handle) = context_ref.context.devices.first() else {
                    return Err(Error::NoWindowDevice);
                };
                let (device, queue) = (handle.device.clone(), handle.queue.clone());
                let gpu_health = context_ref.health_for(0);
                gpu_health.check()?;
                let renderer =
                    context_ref.renderer_for(0, &device).map_err(Error::CreateRenderer)?;
                let target_size = PhysicalSize::new(size.width.max(1), size.height.max(1));
                drop(context_ref);
                (Some(context), None, device, queue, target_size, renderer, gpu_health)
            },
        };

        let max_surface_dimension = device.limits().max_texture_dimension_2d.min(8192);
        let media = VividMediaRenderer::new(&device);
        #[cfg(all(feature = "gpu-sharing", target_os = "linux"))]
        let media = CachedMedia::new(media);
        let render_target = create_pane_target(&device, target_size);
        gpu_health.check()?;

        let overlay_health = gpu_health.clone();
        let overlays = super::overlay::OverlayRenderer::new(
            vivid_sdk::vector_renderer::compositor::texture::SharedDevice::new(
                &device,
                &queue,
                move || overlay_health.failed(),
            ),
            &device,
            &queue,
        );
        Ok(Self {
            context,
            _offscreen_context: offscreen_context,
            surface,
            #[cfg(windows)]
            composition,
            renderer,
            device,
            queue,
            gpu_health,
            valid_target,
            max_surface_dimension,
            media,
            overlays,
            corners: None,
            corner_radius: 0.0,
            #[cfg(all(feature = "gpu-sharing", target_os = "linux"))]
            queued_source: RefCell::default(),
            #[cfg(all(
                any(test, feature = "test-util"),
                feature = "gpu-sharing",
                target_os = "linux"
            ))]
            hold_next_export: RefCell::default(),
            render_target,
            target_size,
            has_rendered_frame: false,
            hidden_released: false,
            #[cfg(all(feature = "test-util", target_os = "macos"))]
            stream_check: RefCell::new(overlay_stream_check::Probe::from_env()),
        })
    }

    /// Rebuild this renderer from scratch after a fatal GPU error.
    ///
    /// Device loss is ordinary: a DirectX 12 timeout detection and recovery reset, a GPU switch or
    /// display sleep on macOS, `VK_ERROR_DEVICE_LOST` across a Linux suspend. None of them are a
    /// reason to lose the terminal, so the whole GPU side is discarded and built again. The caller
    /// re-attaches the Vivid scene and marks the window fully damaged; track textures re-upload
    /// from the scene's retained frames on the next draw.
    ///
    /// # Errors
    ///
    /// Returns a renderer error when graphics-device or rendering-resource initialization fails.
    pub fn rebuild(
        &mut self,
        source: RenderSource,
        size: PhysicalSize<u32>,
        transparent: bool,
    ) -> Result<(), Error> {
        // Release the old surface before creating another for this window. Retire the shared
        // device cache so the replacement can use a fresh device.
        self.surface = None;
        #[cfg(windows)]
        {
            self.composition = None;
        }
        if let Some(context) = self.context.take() {
            // Another window may already have replaced this shared device. Do not discard its
            // healthy replacement when the next window retires the same old context.
            retire_window_render_context(&context);
        }
        self.media.clear_sources();
        self.has_rendered_frame = false;
        let pool = self.overlays.pool();
        self.overlays.clear(&mut self.renderer.borrow_mut());
        let mut replacement = Self::new(source, size, transparent)?;
        replacement.overlays.set_pool(pool);
        *self = replacement;
        Ok(())
    }

    /// Resize the render target within graphics-device limits.
    pub fn resize(&mut self, size: PhysicalSize<u32>) {
        let size = self.clamp_render_size(size);
        if size.width == 0 || size.height == 0 {
            self.valid_target = false;
            self.has_rendered_frame = false;
            return;
        }

        // Preserve the requested size for recovery, but never allocate from a device which has
        // already failed. Errors racing with this check are retained by the callbacks as well.
        self.target_size = size;
        self.has_rendered_frame = false;
        self.hidden_released = false;
        if self.gpu_health.failed() {
            self.valid_target = false;
            return;
        }

        if let (Some(context), Some(surface)) = (&self.context, &mut self.surface) {
            reconfigure_surface(&context.0.borrow().context, surface, size.width, size.height);
        }
        #[cfg(all(feature = "gpu-sharing", target_os = "linux"))]
        {
            *self.queued_source.get_mut() = std::sync::Weak::new();
        }
        self.render_target = create_pane_target(&self.device, size);
        self.target_size = size;
        self.valid_target = !self.gpu_health.failed();
    }

    /// Hand back the window-sized GPU memory a hidden window cannot use.
    ///
    /// A background tab holds a full swapchain plus the media and overlay compositing targets, all
    /// sized to the window and all unreachable until it is shown again. The swapchain is the
    /// expensive part: three drawables at the window size, 75 MB for a 2920x2184 Retina window.
    /// Shrinking the surface to 1x1 releases them without needing the window handle back, which
    /// `SceneRenderer` does not keep.
    ///
    /// `render_target` deliberately stays: screenshots read that texture rather than the swapchain
    /// (see `begin_screenshot`), so releasing it would make `screenshot` fail for exactly the
    /// background tabs automation tends to ask about.
    pub fn release_while_hidden(&mut self) {
        if self.hidden_released || self.surface.is_none() || self.gpu_health.failed() {
            return;
        }

        {
            let mut renderer = self.renderer.borrow_mut();
            self.media.clear_target(&mut renderer);
            self.overlays.clear(&mut renderer);
        }

        if let (Some(context), Some(surface)) = (&self.context, &mut self.surface) {
            reconfigure_surface(&context.0.borrow().context, surface, 1, 1);
        }

        self.hidden_released = true;
    }

    /// Undo [`Self::release_while_hidden`], restoring the swapchain to the window size.
    ///
    /// Called from the draw path rather than from a reveal event, so a frame can never be painted
    /// against a 1x1 swapchain no matter which order the platform reports occlusion in.
    pub fn restore_after_hidden(&mut self) {
        if !self.hidden_released {
            return;
        }

        self.hidden_released = false;
        // Rebuilds the swapchain at `target_size`; the media and overlay targets are rebuilt
        // lazily by their own `ensure_target` calls on the next frame.
        self.resize(self.target_size);
    }

    /// Clamp physical dimensions to supported render-target limits.
    pub fn clamp_render_size(&self, size: PhysicalSize<u32>) -> PhysicalSize<u32> {
        clamp_render_size(size, self.max_surface_dimension)
    }

    /// Whether the device must be replaced before further GPU work.
    pub fn gpu_failed(&self) -> bool {
        self.gpu_health.failed()
    }

    /// Round the finished frame's corners by `radius` physical pixels.
    ///
    /// A window whose frame the desktop does not draw has to round itself; everything else keeps
    /// the square corners its decorations already cover. The mask pipeline is built on the first
    /// non-zero radius so a terminal pane never pays for one.
    pub fn set_corner_radius(&mut self, radius: f32) {
        let radius = if radius.is_finite() { radius.max(0.0) } else { 0.0 };
        if radius > 0.0 && self.corners.is_none() {
            self.corners = Some(CornerMask::new(&self.device));
        }
        self.corner_radius = radius;
    }

    /// Replace the presented Vivid scene and invalidate cached rendering.
    pub fn set_vivid_scene(&mut self, scene: crate::vivid::scene::SharedScene) {
        self.overlays.clear(&mut self.renderer.borrow_mut());
        self.overlays.scene = Some(scene.clone());
        self.media.set_scene(scene);
    }

    /// Return current media upload counters.
    pub fn media_metrics(&self) -> super::media::SourceUploadMetrics {
        self.media.source_upload_metrics()
    }

    pub(crate) fn overlay_metrics(&self) -> super::overlay::OverlayRenderMetrics {
        self.overlays.metrics()
    }

    #[cfg(test)]
    pub(crate) fn overlay_diagnosing_for_test(&self) -> bool {
        self.overlays.diagnosing_for_test()
    }
    #[cfg(test)]
    pub(crate) fn overlay_diagnostic_stream_for_test(&self) -> (u64, u64) {
        self.overlays.diagnostic_stream_for_test()
    }

    /// Requests actual logical-device loss without waiting on pending GPU work.
    #[cfg(test)]
    pub(crate) fn lose_overlay_device_for_test(&self) {
        self.device.destroy();
    }

    #[cfg(test)]
    pub(crate) fn hold_overlay_for_test(&self, hold: bool) {
        self.overlays.hold_for_test(hold);
    }
    #[cfg(test)]
    pub(crate) fn overlay_held_for_test(&self) -> bool {
        self.overlays.held_for_test()
    }
    #[cfg(test)]
    pub(crate) fn expire_completed_overlay_for_test(&self, expire: bool) {
        self.overlays.expire_completed_for_test(expire);
    }
    #[cfg(test)]
    pub(crate) fn overlay_pool_for_test(
        &self,
    ) -> vivid_sdk::vector_renderer::compositor::texture::TexturePool {
        self.overlays.pool()
    }

    #[cfg(test)]
    pub(crate) fn overlay_allocations_for_test(&self) -> usize {
        self.overlays.allocations_for_test()
    }

    pub(crate) fn needs_overlay_frame(&self) -> bool {
        self.overlays.needs_frame()
    }

    /// Prepare media resources needed by the next terminal frame.
    pub fn prepare_media(
        &mut self,
        size: &SizeInfo,
        display_offset: usize,
        kitty: &super::kitty::KittyFrame,
    ) -> Option<super::media::PreparedMedia> {
        if self.gpu_health.failed() {
            return None;
        }
        let mut renderer = self.renderer.borrow_mut();
        let media =
            self.media.draw(&self.device, &self.queue, &mut renderer, size, display_offset, kitty);
        let (overlay, changed) =
            match self.overlays.draw(&mut renderer, size.width() as u32, size.height() as u32) {
                Ok(result) => result,
                Err(error) => {
                    log::warn!("overlay rendering failed: {error}");
                    return media;
                },
            };
        if media.is_none() && overlay.is_none() {
            return None;
        }
        let mut media = media.unwrap_or(super::media::PreparedMedia {
            layers: [None, None, None],
            overlay: None,
            image_generation: 0,
            changed: false,
        });
        media.overlay = overlay;
        media.changed |= changed;
        media.image_generation = media.image_generation.wrapping_add(self.overlays.generation);
        Some(media)
    }

    /// Render a vector scene and report whether a frame was presented.
    ///
    /// # Errors
    ///
    /// Returns an error when the render target or graphics device cannot complete the frame.
    pub fn render(&mut self, scene: &Scene, base_color: Color) -> Result<bool, Error> {
        self.render_composited(scene, base_color, &[], None)
    }

    /// Paint `scene`, then copy each embedded frame over it, leaving `exclude` untouched.
    ///
    /// An embedded pane is copied on top of the finished scene, so anything the chrome draws in the
    /// pane's rectangle — a dropdown anchored to the tab strip — would be overwritten. Naming that
    /// rectangle here keeps the overlay visible without a second scene pass.
    ///
    /// # Errors
    ///
    /// Returns an error when a composition target or graphics device cannot complete the frame.
    pub fn render_composited(
        &mut self,
        scene: &Scene,
        base_color: Color,
        frames: &[EmbeddedFramePlacement<'_>],
        exclude: Option<(PhysicalPosition<u32>, PhysicalSize<u32>)>,
    ) -> Result<bool, Error> {
        self.gpu_health.check()?;
        if !self.valid_target {
            return Ok(false);
        }

        let PhysicalSize { width, height } = self.target_size;

        // Acquire the swapchain image first: when there is a surface and it is not presentable,
        // there is no point painting the frame at all.
        let surface_texture = match &self.surface {
            Some(surface) => match surface.surface.get_current_texture() {
                wgpu::CurrentSurfaceTexture::Success(texture)
                | wgpu::CurrentSurfaceTexture::Suboptimal(texture) => Some(texture),
                wgpu::CurrentSurfaceTexture::Timeout | wgpu::CurrentSurfaceTexture::Occluded => {
                    return Ok(false);
                },
                wgpu::CurrentSurfaceTexture::Lost | wgpu::CurrentSurfaceTexture::Outdated => {
                    if let (Some(context), Some(surface)) = (&self.context, &mut self.surface) {
                        reconfigure_surface(
                            &context.0.borrow().context,
                            surface,
                            width.max(1),
                            height.max(1),
                        );
                    }
                    return Ok(false);
                },
                wgpu::CurrentSurfaceTexture::Validation => return Err(Error::SurfaceValidation),
            },
            None => None,
        };

        // A deferred native copy may not yet be ordered on our queue. Keep its exact
        // source immutable; Vello repaints the full next target from the new scene.
        #[cfg(all(feature = "gpu-sharing", target_os = "linux"))]
        if self.queued_source.get_mut().strong_count() != 0 {
            self.render_target = create_pane_target(&self.device, self.target_size);
            *self.queued_source.get_mut() = std::sync::Weak::new();
            self.has_rendered_frame = false;
        }
        self.paint_scene(scene, base_color, width, height)?;
        self.gpu_health.check()?;

        if !frames.is_empty() {
            let mut encoder = self.device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("Vivido.vello.embedded_composite"),
            });
            for placement in frames {
                let extent =
                    embedded_copy_extent(placement.frame.size, placement.origin, self.target_size);
                for (source, destination, size) in
                    frame_copy_regions(placement.origin, extent, exclude)
                {
                    encoder.copy_texture_to_texture(
                        wgpu::TexelCopyTextureInfo {
                            texture: placement.frame.texture,
                            mip_level: 0,
                            origin: wgpu::Origin3d { x: source.x, y: source.y, z: 0 },
                            aspect: wgpu::TextureAspect::All,
                        },
                        wgpu::TexelCopyTextureInfo {
                            texture: &self.render_target.texture,
                            mip_level: 0,
                            origin: wgpu::Origin3d { x: destination.x, y: destination.y, z: 0 },
                            aspect: wgpu::TextureAspect::All,
                        },
                        wgpu::Extent3d {
                            width: size.width,
                            height: size.height,
                            depth_or_array_layers: 1,
                        },
                    );
                }
            }
            self.queue.submit([encoder.finish()]);
        }

        // Rounding comes last: the scene and every embedded frame are already in the target, so
        // one pass rounds the whole composited window rather than each layer of it.
        if let Some(corners) = &self.corners {
            corners.apply(
                &self.device,
                &self.queue,
                &self.render_target.view,
                self.target_size,
                self.corner_radius,
            );
        }

        // The offscreen target is the finished image; only a windowed renderer blits and presents.
        if let (Some(surface), Some(surface_texture)) = (&self.surface, surface_texture) {
            let surface_view =
                surface_texture.texture.create_view(&wgpu::TextureViewDescriptor::default());
            let mut encoder = self.device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("Vivido.vello.surface_blit"),
            });
            surface.blitter.copy(
                &self.device,
                &mut encoder,
                &self.render_target.view,
                &surface_view,
            );
            self.queue.submit([encoder.finish()]);
            self.queue.present(surface_texture);
        }

        self.gpu_health.check()?;
        self.has_rendered_frame = true;
        self.overlays.finish_frame(scene, &mut self.renderer.borrow_mut());
        #[cfg(all(feature = "test-util", target_os = "macos"))]
        if self.surface.is_some() {
            self.record_overlay_stream_for_check();
        }
        Ok(true)
    }

    #[cfg(all(windows, feature = "test-util"))]
    pub(super) fn profile_completion(&self, marker: u16) {
        self.queue.on_submitted_work_done(move || {
            super::windows_profile::record("gpu-observed", marker);
        });
        super::windows_profile::poll(&self.device);
    }

    /// Borrow the current embedded frame, when available.
    pub fn embedded_frame(&self) -> Option<EmbeddedFrame<'_>> {
        (self.has_rendered_frame && !self.gpu_health.failed()).then_some(EmbeddedFrame {
            texture: &self.render_target.texture,
            size: self.target_size,
        })
    }

    /// Whether the render target holds a frame a screenshot could read.
    #[cfg(any(unix, windows))]
    pub fn has_rendered_frame(&self) -> bool {
        self.has_rendered_frame
    }

    /// Copies the last frame into an immutable shareable GPU allocation.
    ///
    /// Call on the native worker; this waits for GPU completion without reading
    /// pixels to CPU memory. The pool remains charged through consumer retirement.
    ///
    /// # Errors
    /// Returns an error for absent frames, invalid geometry, capacity or GPU failure.
    #[cfg(all(feature = "gpu-sharing", target_os = "macos"))]
    pub fn shared_frame(
        &self,
        pool: &vivid_sdk::gpu_share::Pool,
    ) -> Result<Arc<vivid_sdk::gpu_share::Frame>, ScreenshotError> {
        if !self.has_rendered_frame {
            return Err(ScreenshotError::NoPresentedFrame);
        }
        self.gpu_health.check().map_err(|error| ScreenshotError::Readback(error.to_string()))?;
        let frame = pool
            .copy(&self.device, &self.queue, &self.render_target.texture)
            .map_err(|error| ScreenshotError::Readback(error.to_string()))?;
        self.gpu_health.check().map_err(|error| ScreenshotError::Readback(error.to_string()))?;
        Ok(frame)
    }

    /// Destroys this logical GPU device for bounded native recovery checks.
    ///
    /// This developer-only hook exercises real WGPU loss notification for all
    /// renderers sharing this logical device. Independent devices are unaffected.
    /// It does not simulate physical device removal.
    /// Call only on the native renderer worker. Returns whether loss was observed.
    #[cfg(any(
        all(
            feature = "test-util",
            feature = "gpu-sharing",
            any(target_os = "macos", target_os = "linux")
        ),
        all(test, target_os = "linux", feature = "wayland")
    ))]
    pub fn destroy_gpu_device_for_test(&self) -> bool {
        self.device.destroy();
        let _ = self.device.poll(wgpu::PollType::Wait {
            submission_index: None,
            timeout: Some(std::time::Duration::from_secs(5)),
        });
        self.gpu_health.failed()
    }

    /// Sends `held` a handle after the next export submits its copy. The copy signals its
    /// consumer, and later work on this renderer's queue runs, when that handle drops.
    #[cfg(all(feature = "test-util", feature = "gpu-sharing", target_os = "linux"))]
    pub(crate) fn hold_next_export_for_test(
        &self,
        held: std::sync::mpsc::SyncSender<linux_export::HeldExport>,
    ) {
        self.hold_next_export.replace(Some(held));
    }

    /// Queues a DX12 copy for a Windows host using a D3D11 consumer device.
    ///
    /// # Errors
    /// Returns an error if there is no source frame or the GPU cannot export it.
    #[cfg(all(feature = "gpu-sharing", windows))]
    pub fn begin_windows_shared_frame(
        &self,
        pool: &vivid_sdk::gpu_share::Dx12FramePool,
    ) -> Result<Option<vivid_sdk::gpu_share::Dx12PendingFrame>, ScreenshotError> {
        if !self.has_rendered_frame {
            return Err(ScreenshotError::NoPresentedFrame);
        }
        self.gpu_health.check().map_err(|error| ScreenshotError::Device(error.to_string()))?;
        match pool.begin_copy(&self.device, &self.queue, &self.render_target.texture) {
            Ok(ticket) => Ok(Some(ticket)),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => Ok(None),
            Err(error) => Err(ScreenshotError::Readback(error.to_string())),
        }
    }

    /// Starts GPU export while allowing the native event pump to continue.
    ///
    /// Returns `None` while producer or aggregate capacity is full.
    ///
    /// # Errors
    /// Returns an error for absent frames or GPU failure.
    #[cfg(all(feature = "gpu-sharing", target_os = "macos"))]
    pub fn begin_shared_frame(
        &self,
        pool: &vivid_sdk::gpu_share::Pool,
    ) -> Result<Option<SharedFrame>, ScreenshotError> {
        if !self.has_rendered_frame {
            return Err(ScreenshotError::NoPresentedFrame);
        }
        self.gpu_health.check().map_err(|error| ScreenshotError::Readback(error.to_string()))?;
        let pending = match pool.begin_importable_copy(
            &self.device,
            &self.queue,
            &self.render_target.texture,
        ) {
            Ok(pending) => pending,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => return Ok(None),
            Err(error) => return Err(ScreenshotError::Readback(error.to_string())),
        };
        self.gpu_health.check().map_err(|error| ScreenshotError::Readback(error.to_string()))?;
        Ok(Some(SharedFrame { pending, health: self.gpu_health.clone() }))
    }

    /// Polls an exported frame without waiting for GPU completion.
    ///
    /// # Errors
    /// Returns an error for failed rendering or a failed/expired export operation.
    #[cfg(all(feature = "gpu-sharing", target_os = "macos"))]
    pub fn poll_shared_frame(
        &self,
        pending: &mut SharedFrame,
    ) -> Result<Option<Arc<vivid_sdk::gpu_share::Frame>>, ScreenshotError> {
        if !Arc::ptr_eq(&self.gpu_health.failure, &pending.health.failure) {
            return Err(ScreenshotError::Readback("GPU export renderer was replaced".into()));
        }
        pending.poll()
    }

    /// Start asynchronously reading the last rendered frame.
    #[cfg(any(unix, windows))]
    ///
    /// # Errors
    ///
    /// Returns an error when no readable frame exists or GPU readback cannot start.
    pub fn begin_screenshot(&self) -> Result<ScreenshotReadback, ScreenshotError> {
        if !self.has_rendered_frame {
            return Err(ScreenshotError::NoPresentedFrame);
        }
        self.gpu_health.check().map_err(|err| ScreenshotError::Device(err.to_string()))?;

        let PhysicalSize { width, height } = self.target_size;
        let (padded_bytes_per_row, buffer_size) = screenshot_layout(width, height)?;

        let device_handle = &self.device;
        let readback = device_handle.create_buffer(&wgpu::BufferDescriptor {
            label: Some("vivido.screenshot.readback"),
            size: buffer_size,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = device_handle.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("vivido.screenshot.copy"),
        });
        encoder.copy_texture_to_buffer(
            self.render_target.texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(padded_bytes_per_row),
                    rows_per_image: Some(height),
                },
            },
            wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
        );
        self.queue.submit([encoder.finish()]);

        let (sender, receiver) = mpsc::channel();
        let callback_buffer = readback.clone();
        readback.slice(..).map_async(wgpu::MapMode::Read, move |result| {
            let result = result.map_err(|err| err.to_string()).and_then(|()| {
                callback_buffer
                    .slice(..)
                    .get_mapped_range()
                    .map(|view| view.to_vec())
                    .map_err(|err| err.to_string())
            });
            callback_buffer.unmap();
            let _ = sender.send(result);
        });

        Ok(ScreenshotReadback {
            health: self.gpu_health.clone(),
            receiver,
            width,
            height,
            padded_bytes_per_row,
            started: Instant::now(),
            redactions: self.media.capture_redactions().to_vec(),
        })
    }

    /// Poll an asynchronous screenshot without blocking the renderer thread.
    #[cfg(any(unix, windows))]
    ///
    /// # Errors
    ///
    /// Returns an error if GPU mapping fails or the captured frame is no longer valid.
    pub fn poll_screenshot(
        &self,
        readback: &ScreenshotReadback,
    ) -> Result<Option<ScreenshotPixels>, ScreenshotError> {
        self.device
            .poll(wgpu::PollType::Poll)
            .map_err(|err| ScreenshotError::Device(err.to_string()))?;

        // Mapping may have completed just before destruction. The original device
        // remains authoritative even when this renderer has already been rebuilt.
        readback.health.check().map_err(|err| ScreenshotError::Device(err.to_string()))?;

        match readback.receiver.try_recv() {
            Ok(Ok(bytes)) => Ok(Some(ScreenshotPixels {
                bytes,
                width: readback.width,
                height: readback.height,
                padded_bytes_per_row: readback.padded_bytes_per_row,
                redactions: readback.redactions.clone(),
            })),
            Ok(Err(err)) => Err(ScreenshotError::Readback(err)),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => {
                Err(ScreenshotError::Readback(String::from("readback channel disconnected")))
            },
        }
    }
}

fn embedded_copy_extent(
    source: PhysicalSize<u32>,
    origin: PhysicalPosition<u32>,
    target: PhysicalSize<u32>,
) -> PhysicalSize<u32> {
    PhysicalSize::new(
        source.width.min(target.width.saturating_sub(origin.x)),
        source.height.min(target.height.saturating_sub(origin.y)),
    )
}

/// Split one embedded-frame copy into the regions which survive an excluded rectangle.
///
/// Coordinates are physical pixels: `origin`/`size` place the frame in the render target, `exclude`
/// is in the same target space, and each returned triple is `(source, destination, size)` with the
/// source in frame-local coordinates. At most four regions come back — above, below, left, and
/// right of the cut.
fn frame_copy_regions(
    origin: PhysicalPosition<u32>,
    size: PhysicalSize<u32>,
    exclude: Option<(PhysicalPosition<u32>, PhysicalSize<u32>)>,
) -> Vec<(PhysicalPosition<u32>, PhysicalPosition<u32>, PhysicalSize<u32>)> {
    let mut regions = Vec::new();
    if size.width == 0 || size.height == 0 {
        return regions;
    }

    let left = origin.x;
    let top = origin.y;
    let right = left.saturating_add(size.width);
    let bottom = top.saturating_add(size.height);

    let cut = exclude.map(|(cut_origin, cut_size)| {
        (
            cut_origin.x.clamp(left, right),
            cut_origin.y.clamp(top, bottom),
            cut_origin.x.saturating_add(cut_size.width).clamp(left, right),
            cut_origin.y.saturating_add(cut_size.height).clamp(top, bottom),
        )
    });
    let Some((cut_left, cut_top, cut_right, cut_bottom)) =
        cut.filter(|(l, t, r, b)| l < r && t < b)
    else {
        regions.push((PhysicalPosition::new(0, 0), origin, size));
        return regions;
    };

    let mut push = |x: u32, y: u32, width: u32, height: u32| {
        if width == 0 || height == 0 {
            return;
        }
        regions.push((
            PhysicalPosition::new(x.saturating_sub(left), y.saturating_sub(top)),
            PhysicalPosition::new(x, y),
            PhysicalSize::new(width, height),
        ));
    };
    push(left, top, size.width, cut_top.saturating_sub(top));
    push(left, cut_bottom, size.width, bottom.saturating_sub(cut_bottom));
    push(left, cut_top, cut_left.saturating_sub(left), cut_bottom.saturating_sub(cut_top));
    push(cut_right, cut_top, right.saturating_sub(cut_right), cut_bottom.saturating_sub(cut_top));
    regions
}

impl SceneRenderer {
    /// Rasterize `scene` into the render target.
    ///
    /// Normally this is Vello's synchronous path. Under `vello-bump-probe` it takes the async path
    /// instead, which is the only one that reads the bump allocators back, and records the result.
    fn paint_scene(
        &mut self,
        scene: &Scene,
        base_color: Color,
        width: u32,
        height: u32,
    ) -> Result<(), Error> {
        let params =
            RenderParams { base_color, width, height, antialiasing_method: AaConfig::Msaa8 };
        let scene = &*keep_shared_atlas(scene);

        #[cfg(not(feature = "vello-bump-probe"))]
        {
            self.renderer
                .borrow_mut()
                .render_to_texture(
                    &self.device,
                    &self.queue,
                    scene,
                    &self.render_target.view,
                    &params,
                )
                .map_err(Error::Render)
        }

        #[cfg(feature = "vello-bump-probe")]
        {
            // `block_on` alone deadlocks here: the readback's `map_async` only completes while the
            // device is polled, which is what Vello's own helper does between polls of the future.
            #[expect(deprecated, reason = "the only path that reads the bump allocators back")]
            let bump = vello::util::block_on_wgpu(
                &self.device.clone(),
                self.renderer.borrow_mut().render_to_texture_async(
                    &self.device,
                    &self.queue,
                    scene,
                    &self.render_target.view,
                    &params,
                    vello::low_level::DebugLayers::none(),
                ),
            )
            .map_err(Error::Render)?;
            match bump {
                Some(bump) => bump_probe::record(&bump),
                None => log::info!(target: "vivido", "bump probe: render returned no allocators"),
            }
            Ok(())
        }
    }
}

impl Drop for SceneRenderer {
    fn drop(&mut self) {
        self.media.clear_target(&mut self.renderer.borrow_mut());
        self.overlays.clear(&mut self.renderer.borrow_mut());
    }
}

/// Peak bump-allocator usage observed across every frame this process has painted.
///
/// Vello sizes its bump buffers from constants, not from the scene, so the only way to know what a
/// terminal actually needs is to read the allocators back and watch the high-water mark. Recorded
/// only under `vello-bump-probe`; see `vendor/vello_encoding/src/config.rs` for what the numbers
/// are used for.
#[cfg(feature = "vello-bump-probe")]
pub mod bump_probe {
    use std::sync::Mutex;

    use vello::low_level::vello_encoding::BumpAllocators;

    /// The per-buffer maxima, in elements, as `BumpAllocators` reports them.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct Peak {
        /// Number of measured frames.
        pub frames: u64,
        /// Union of allocator-overflow stage flags.
        pub failed: u32,
        /// Peak binning allocation, in elements.
        pub binning: u32,
        /// Peak per-tile command allocation, in elements.
        pub ptcl: u32,
        /// Peak tile allocation, in elements.
        pub tile: u32,
        /// Peak segment-count allocation, in elements.
        pub seg_counts: u32,
        /// Peak path-segment allocation, in elements.
        pub segments: u32,
        /// Peak blend-stack allocation, in elements.
        pub blend: u32,
        /// Peak flattened-line allocation, in elements.
        pub lines: u32,
    }

    static PEAK: Mutex<Peak> = Mutex::new(Peak {
        frames: 0,
        failed: 0,
        binning: 0,
        ptcl: 0,
        tile: 0,
        seg_counts: 0,
        segments: 0,
        blend: 0,
        lines: 0,
    });

    pub(super) fn record(bump: &BumpAllocators) {
        let Ok(mut peak) = PEAK.lock() else { return };
        peak.frames += 1;
        // `failed` is a bitfield: keep every stage that ever ran out.
        peak.failed |= bump.failed;
        peak.binning = peak.binning.max(bump.binning);
        peak.ptcl = peak.ptcl.max(bump.ptcl);
        peak.tile = peak.tile.max(bump.tile);
        peak.seg_counts = peak.seg_counts.max(bump.seg_counts);
        peak.segments = peak.segments.max(bump.segments);
        peak.blend = peak.blend.max(bump.blend);
        peak.lines = peak.lines.max(bump.lines);

        // Reported periodically so a measurement run does not have to end cleanly to yield data.
        if peak.frames.is_multiple_of(30) {
            log::info!(
                target: "vivido",
                "peak after {} frames: failed={:#x} lines={} segments={} seg_counts={} tile={} \
                 ptcl={} binning={} blend={}",
                peak.frames,
                peak.failed,
                peak.lines,
                peak.segments,
                peak.seg_counts,
                peak.tile,
                peak.ptcl,
                peak.binning,
                peak.blend,
            );
        }
    }

    /// The high-water mark so far. Never resets, so a caller can sample it at any point.
    pub fn peak() -> Peak {
        PEAK.lock().map(|peak| *peak).unwrap_or_default()
    }
}

fn create_renderer(device: &wgpu::Device) -> Result<Renderer, vello::Error> {
    Renderer::new(
        device,
        RendererOptions {
            antialiasing_support: [AaConfig::Msaa8].into_iter().collect::<AaSupport>(),
            ..RendererOptions::default()
        },
    )
}

/// Chooses how a window hands frames to the desktop.
///
/// FIFO makes the next acquire wait until a Wayland desktop releases an older image. That
/// wait runs on the event loop, and GNOME can hold an image for over a second, which stalls
/// input and IPC. The frame timer already paces drawing, and mailbox does not tear.
fn window_present_mode(supported: &[wgpu::PresentMode]) -> wgpu::PresentMode {
    if cfg!(target_os = "linux") && supported.contains(&wgpu::PresentMode::Mailbox) {
        wgpu::PresentMode::Mailbox
    } else {
        wgpu::PresentMode::AutoVsync
    }
}

fn create_window_surface(
    state: &mut SharedRenderState,
    surface: wgpu::Surface<'static>,
    width: u32,
    height: u32,
    transparent: bool,
) -> Result<RenderSurface<'static>, Error> {
    let dev_id = block_on(state.context.device(Some(&surface)))
        .ok_or(Error::CreateSurface(vello::Error::NoCompatibleDevice))?;
    let health = state.health_for(dev_id);
    health.check()?;
    let context = &state.context;
    let handle = &context.devices[dev_id];
    let capabilities = surface.get_capabilities(handle.adapter());
    let format = capabilities
        .formats
        .iter()
        .copied()
        .find(|format| {
            matches!(format, wgpu::TextureFormat::Rgba8Unorm | wgpu::TextureFormat::Bgra8Unorm)
        })
        .ok_or(Error::CreateSurface(vello::Error::UnsupportedSurfaceFormat))?;
    let alpha_mode = surface_alpha_mode(&capabilities.alpha_modes);
    let config = wgpu::SurfaceConfiguration {
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        format,
        color_space: wgpu::SurfaceColorSpace::Auto,
        width,
        height,
        present_mode: window_present_mode(&capabilities.present_modes),
        desired_maximum_frame_latency: 2,
        alpha_mode,
        view_formats: Vec::new(),
    };
    // Vello's `RenderSurface` carries an intermediate texture for callers that let it own the
    // render target. Vivido does not: it paints into `SceneRenderer::render_target`, which also
    // carries COPY_SRC, COPY_DST and RENDER_ATTACHMENT so screenshots and embedded panes can read
    // and write it, none of which Vello's texture has. Vello's copy was never read, yet it was
    // allocated at full window size and reallocated on every resize — a second full-window RGBA8
    // texture per window, 25 MB at 2920x2184. A 1x1 stand-in keeps the field satisfied.
    let (target_texture, target_view) = create_render_target(&handle.device, 1, 1);
    let blitter = if alpha_mode == wgpu::CompositeAlphaMode::PreMultiplied {
        wgpu::util::TextureBlitterBuilder::new(&handle.device, format)
            .blend_state(premultiply_blend_state())
            .build()
    } else {
        wgpu::util::TextureBlitter::new(&handle.device, format)
    };
    let surface =
        RenderSurface { surface, config, dev_id, format, target_texture, target_view, blitter };

    // This must be the swapchain's first configure; DXGI AlphaMode is immutable afterwards.
    context.configure_surface(&surface);
    health.check()?;

    if matches!(
        alpha_mode,
        wgpu::CompositeAlphaMode::PreMultiplied | wgpu::CompositeAlphaMode::PostMultiplied
    ) {
        log::info!("Surface alpha mode: {alpha_mode:?}");
    } else if transparent {
        log::warn!(
            "Window transparency is unavailable; the render surface does not support a \
             compatible alpha mode (supported modes: {:?})",
            capabilities.alpha_modes
        );
    }

    Ok(surface)
}

#[cfg(all(feature = "gpu-sharing", target_os = "linux"))]
fn shareable_offscreen_device(
    adapter: &wgpu::Adapter,
    descriptor: &wgpu::DeviceDescriptor<'_>,
) -> Option<(wgpu::Device, wgpu::Queue)> {
    use vivid_sdk::gpu_share::dmabuf::required_extensions;
    use wgpu::hal::api::Vulkan;

    // SAFETY: borrow the adapter for capability inspection and creation of a child device.
    let native = unsafe { adapter.as_hal::<Vulkan>() }?;
    let caps = native.physical_device_capabilities();
    let version =
        native.shared_instance().instance_api_version().min(caps.properties().api_version);
    let extensions = required_extensions(version)?;
    if !extensions.iter().all(|ext| caps.supports_extension(ext)) {
        return None;
    }
    // SAFETY: extend WGPU's device configuration only with advertised extensions.
    // Features, limits, queue families and the rest of its creation chain stay intact.
    let opened = unsafe {
        native.open_with_callback(
            descriptor.required_features,
            &descriptor.required_limits,
            &descriptor.memory_hints,
            Some(Box::new(move |args| {
                for &name in extensions {
                    if !args.extensions.contains(&name) {
                        args.extensions.push(name);
                    }
                }
            })),
        )
    }
    .ok()?;
    drop(native);
    // SAFETY: the HAL device comes from this adapter and the exact descriptor above.
    unsafe { adapter.create_device_from_hal::<Vulkan>(opened, descriptor) }.ok()
}

/// Create a wgpu device with no surface behind it.
///
/// Tries a real GPU first, then falls back to a software adapter (lavapipe on Linux, WARP on
/// Windows) so a headless terminal still renders on a machine with no display hardware at all.
///
/// The instance is created once per process. Creating a Vulkan instance loads every installed ICD,
/// and some (NVIDIA's) open `$DISPLAY` while doing so; a stale forwarded X display costs seconds
/// per attempt. Adapters are still requested afresh, so device-loss recovery gets a new device.
fn offscreen_device() -> Result<(wgpu::Device, wgpu::Queue), Error> {
    // Embedded Windows panes need the same DX12 default as native windows when sharing
    // is enabled. Explicit backend overrides still allow the embedder's readback path.
    #[cfg(all(windows, feature = "gpu-sharing"))]
    static INSTANCE: LazyLock<wgpu::Instance> =
        LazyLock::new(|| create_window_render_context().instance);
    #[cfg(target_os = "linux")]
    static INSTANCE: LazyLock<wgpu::Instance> = LazyLock::new(|| {
        let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
        descriptor.backends = descriptor.backends.with_env();
        wgpu::Instance::new(descriptor)
    });
    #[cfg(not(any(target_os = "linux", all(windows, feature = "gpu-sharing"))))]
    static INSTANCE: LazyLock<wgpu::Instance> = LazyLock::new(wgpu::Instance::default);
    // Concurrent Vulkan adapter inspection and logical-device creation can crash
    // the proprietary NVIDIA driver. Serialize setup without sharing pane devices.
    #[cfg(target_os = "linux")]
    static DEVICE_SETUP: parking_lot::Mutex<()> = parking_lot::Mutex::new(());
    #[cfg(target_os = "linux")]
    let _setup = DEVICE_SETUP.lock();
    let instance = &*INSTANCE;

    let mut attempts = Vec::new();
    for (power, fallback) in [
        (wgpu::PowerPreference::HighPerformance, false),
        (wgpu::PowerPreference::LowPower, false),
        (wgpu::PowerPreference::LowPower, true),
    ] {
        let options = wgpu::RequestAdapterOptions {
            power_preference: power,
            force_fallback_adapter: fallback,
            compatible_surface: None,
            apply_limit_buckets: false,
        };
        match block_on(instance.request_adapter(&options)) {
            Ok(adapter) => {
                let info = adapter.get_info();
                log::info!(
                    "Headless adapter: {} ({:?}, {:?}) via {:?}",
                    info.name,
                    info.device_type,
                    info.backend,
                    power
                );
                if info.device_type == wgpu::DeviceType::Cpu {
                    log::warn!("Using a software renderer; frames will be slow to produce");
                }

                let descriptor =
                    wgpu::DeviceDescriptor { label: Some("vivido.headless"), ..Default::default() };
                #[cfg(all(feature = "gpu-sharing", target_os = "linux"))]
                if let Some(pair) = shareable_offscreen_device(&adapter, &descriptor) {
                    return Ok(pair);
                }
                return block_on(adapter.request_device(&descriptor))
                    .map_err(|err| Error::NoOffscreenAdapter(err.to_string()));
            },
            Err(err) => attempts
                .push(format!("{power:?}{}: {err}", if fallback { " (fallback)" } else { "" })),
        }
    }

    Err(Error::NoOffscreenAdapter(format!(
        "no wgpu adapter is available for offscreen rendering. Install a Vulkan driver, or a \
         software implementation such as Mesa's lavapipe (mesa-vulkan-drivers), to run headless \
         on a machine with no GPU. Attempts: {}",
        attempts.join("; ")
    )))
}

fn clamp_render_size(size: PhysicalSize<u32>, max_dimension: u32) -> PhysicalSize<u32> {
    PhysicalSize::new(size.width.min(max_dimension), size.height.min(max_dimension))
}

/// Resize the swapchain without disturbing Vello's unused intermediate texture.
///
/// `RenderContext::resize_surface` would also reallocate `RenderSurface::target_texture` at the new
/// size. Vivido never renders to it (see `create_window_surface`), so letting Vello resize it means
/// a full-window RGBA8 texture allocated and thrown away on every resize.
fn reconfigure_surface(
    context: &RenderContext,
    surface: &mut RenderSurface<'static>,
    width: u32,
    height: u32,
) {
    surface.config.width = width;
    surface.config.height = height;
    context.configure_surface(surface);
}

fn create_pane_target(device: &wgpu::Device, size: PhysicalSize<u32>) -> OwnedTarget {
    let (texture, view) = create_render_target(device, size.width, size.height);
    let target = PaneTarget { texture, view };
    #[cfg(all(feature = "gpu-sharing", target_os = "linux"))]
    let target = OwnedTarget::new(target);
    target
}

fn create_render_target(
    device: &wgpu::Device,
    width: u32,
    height: u32,
) -> (wgpu::Texture, wgpu::TextureView) {
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("vivido.vello.render_target"),
        size: wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::STORAGE_BINDING
            | wgpu::TextureUsages::TEXTURE_BINDING
            | wgpu::TextureUsages::RENDER_ATTACHMENT
            | wgpu::TextureUsages::COPY_SRC
            | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    (texture, view)
}

#[cfg(any(unix, windows, test))]
fn screenshot_layout(width: u32, height: u32) -> Result<(u32, u64), ScreenshotError> {
    let unpadded_bytes_per_row =
        width.checked_mul(SCREENSHOT_PIXEL_BYTES).ok_or(ScreenshotError::TooLarge)?;
    let alignment = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
    let padded_bytes_per_row = unpadded_bytes_per_row
        .checked_add(alignment - 1)
        .map(|bytes| bytes / alignment * alignment)
        .ok_or(ScreenshotError::TooLarge)?;
    let buffer_size = u64::from(padded_bytes_per_row)
        .checked_mul(u64::from(height))
        .filter(|size| *size <= MAX_SCREENSHOT_BYTES)
        .ok_or(ScreenshotError::TooLarge)?;
    Ok((padded_bytes_per_row, buffer_size))
}

fn surface_alpha_mode(alpha_modes: &[wgpu::CompositeAlphaMode]) -> wgpu::CompositeAlphaMode {
    // Both transparent modes work; only the preferred one differs. DirectComposition reliably
    // consumes premultiplied swapchains, while other window systems can consume Vello's
    // straight-alpha output directly. Wayland and X11 compositors commonly offer only
    // PreMultiplied, so accept it there too and let the blit premultiply on the way out.
    #[cfg(windows)]
    let preferences =
        [wgpu::CompositeAlphaMode::PreMultiplied, wgpu::CompositeAlphaMode::PostMultiplied];
    #[cfg(not(windows))]
    let preferences =
        [wgpu::CompositeAlphaMode::PostMultiplied, wgpu::CompositeAlphaMode::PreMultiplied];
    preferences
        .into_iter()
        .find(|mode| alpha_modes.contains(mode))
        .unwrap_or(wgpu::CompositeAlphaMode::Auto)
}

/// Keep the image atlas that windows share through a scene that needs nothing from it.
///
/// For a scene without text, images, or gradients, Vello 0.12 reports an empty atlas and replaces
/// the shared texture with it, yet still counts every cached image as uploaded. Other windows would
/// then lose their images for good. A gradient outside of the target makes it report the real one.
fn keep_shared_atlas(scene: &Scene) -> Cow<'_, Scene> {
    if !scene.encoding().resources.patches.is_empty() {
        return Cow::Borrowed(scene);
    }
    let mut scene = scene.clone();
    scene.fill(
        Fill::NonZero,
        Affine::IDENTITY,
        &Gradient::new_linear((-2.0, 0.0), (-1.0, 0.0)).with_stops([Color::BLACK, Color::WHITE]),
        None,
        &Rect::new(-2.0, -2.0, -1.0, -1.0),
    );
    Cow::Owned(scene)
}

/// Convert Vello's straight-alpha surface blit into the premultiplied form that
/// DirectComposition and premultiplied-only Wayland/X11 surfaces expect.
fn premultiply_blend_state() -> wgpu::BlendState {
    wgpu::BlendState {
        color: wgpu::BlendComponent {
            src_factor: wgpu::BlendFactor::SrcAlpha,
            dst_factor: wgpu::BlendFactor::Zero,
            operation: wgpu::BlendOperation::Add,
        },
        alpha: wgpu::BlendComponent::REPLACE,
    }
}

/// Keep native GPU initialization, rendering, and teardown serialized across test modules.
/// Some drivers fault when separate tests create devices concurrently in one process.
#[cfg(test)]
pub(crate) fn gpu_test_lock() -> std::sync::MutexGuard<'static, ()> {
    static GPU: std::sync::Mutex<()> = std::sync::Mutex::new(());
    GPU.lock().unwrap_or_else(|err| err.into_inner())
}

// Debug omits user content and native resources, and never acquires application locks.
impl std::fmt::Debug for ScreenshotReadback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScreenshotReadback").finish_non_exhaustive()
    }
}

// Debug omits user content and native resources, and never acquires application locks.
impl std::fmt::Debug for SceneRenderer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SceneRenderer").finish_non_exhaustive()
    }
}

// Debug omits user content and native resources, and never acquires application locks.
impl std::fmt::Debug for EmbeddedFrame<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EmbeddedFrame").finish_non_exhaustive()
    }
}

// Debug omits user content and native resources, and never acquires application locks.
impl std::fmt::Debug for SharedRenderContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedRenderContext").finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Error, RenderSource, SceneRenderer, SharedRenderContext, clamp_render_size,
        embedded_copy_extent, frame_copy_regions, gpu_test_lock as gpu_lock, offscreen_device,
        premultiply_blend_state, retire_window_render_context, screenshot_layout,
        shutdown_window_render_context, surface_alpha_mode, window_present_mode,
        window_render_context,
    };
    use std::rc::Rc;

    use pollster::block_on;
    use vello::peniko::Color;
    use vello::wgpu::CompositeAlphaMode;
    use vello::{Scene, kurbo};
    use winit::dpi::{PhysicalPosition, PhysicalSize};

    #[test]
    fn a_linux_window_never_waits_for_the_desktop_to_release_an_image() {
        use vello::wgpu::PresentMode::{AutoVsync, Fifo, Immediate, Mailbox};
        let preferred = if cfg!(target_os = "linux") { Mailbox } else { AutoVsync };
        assert_eq!(window_present_mode(&[Fifo, Immediate, Mailbox]), preferred);
        // Tearing is not an acceptable substitute where mailbox is missing.
        assert_eq!(window_present_mode(&[Fifo, Immediate]), AutoVsync);
    }

    /// Measure what a full-screen terminal actually asks of Vello's bump allocators.
    ///
    /// Vello sizes those buffers from constants, so the only way to justify changing them is to
    /// read the allocators back on a scene at least as heavy as anything a terminal can draw. This
    /// renders a completely full grid at the largest window size we support on this display class:
    /// every cell carries a distinct glyph and its own background rect, which is denser than real
    /// terminal output ever is.
    ///
    /// Requires the `vello-bump-probe` feature, which is the only way Vello reports the counts:
    ///
    /// ```sh
    /// cargo test --release --features vello-bump-probe -- --ignored --nocapture bump
    /// ```
    #[test]
    #[ignore = "needs a wgpu adapter and the vello-bump-probe feature"]
    #[cfg(feature = "vello-bump-probe")]
    fn a_full_terminal_grid_fits_the_bump_buffers() {
        use crate::config::font::Font;
        use crate::display::color::Rgb;
        use crate::display::text::TextSystem;

        let _guard = gpu_lock();

        // A 2920x2184 surface with a 7x17 cell is 417 columns by 128 rows: the densest grid a
        // Retina window of this size can hold. Override with `VIVIDO_BUMP_SIZE=WIDTHxHEIGHT` to
        // check a larger display, which is what decides whether the buffers are big enough.
        let size = std::env::var("VIVIDO_BUMP_SIZE")
            .ok()
            .and_then(|spec| {
                let (width, height) = spec.split_once('x')?;
                Some(PhysicalSize::new(width.parse().ok()?, height.parse().ok()?))
            })
            .unwrap_or(PhysicalSize::new(2920, 2184));
        let (cell_width, cell_height) = (7.0_f32, 17.0_f32);
        let columns = (size.width as f32 / cell_width) as usize;
        let rows = (size.height as f32 / cell_height) as usize;

        let mut renderer =
            SceneRenderer::new(RenderSource::Offscreen, size, false).expect("offscreen renderer");
        let mut text = TextSystem::new(Font::default());
        let mut scene = Scene::new();

        for row in 0..rows {
            let y = row as f32 * cell_height;
            // One background rect per cell, which is the worst case: a real frame merges runs of
            // equal background into far fewer rects. `VIVIDO_BUMP_NO_RECTS=1` drops them, which
            // brackets how much of the cost is glyph outlines alone.
            for column in 0..columns {
                if std::env::var_os("VIVIDO_BUMP_NO_RECTS").is_some() {
                    break;
                }
                scene.fill(
                    vello::peniko::Fill::NonZero,
                    kurbo::Affine::IDENTITY,
                    Color::from_rgb8(20, 20, 30),
                    None,
                    &kurbo::Rect::new(
                        f64::from(column as f32 * cell_width),
                        f64::from(y),
                        f64::from((column + 1) as f32 * cell_width),
                        f64::from(y + cell_height),
                    ),
                );
            }
            // Printable ASCII cycled so neighbouring rows never share a shaped run.
            let line: String = (0..columns)
                .map(|column| char::from(33 + ((row * columns + column) % 94) as u8))
                .collect();
            text.paint_text(&mut scene, &line, (0.0, y), Rgb::new(200, 200, 200), false);
        }

        renderer.render(&scene, Color::BLACK).expect("render");

        let peak = super::bump_probe::peak();
        println!(
            "bump peak over {} frame(s) at {}x{} ({columns}x{rows} cells): failed={:#x} \
             lines={} segments={} seg_counts={} tile={} ptcl={} binning={} blend={}",
            peak.frames,
            size.width,
            size.height,
            peak.failed,
            peak.lines,
            peak.segments,
            peak.seg_counts,
            peak.tile,
            peak.ptcl,
            peak.binning,
            peak.blend,
        );

        assert!(peak.frames > 0, "the probe saw no frames, so the numbers mean nothing");
        assert_eq!(peak.failed, 0, "a full terminal grid overran Vello's bump buffers: {peak:?}",);
    }

    #[test]
    fn a_renderer_without_a_swapchain_ignores_the_hidden_release() {
        // Offscreen and embedded renderers have no swapchain to hand back, and they keep
        // rendering while their window is hidden — vvbox panes and headless capture both rely on
        // that. The release path must be inert for them rather than tearing down a live target.
        let _gpu = gpu_lock();
        if offscreen_device().is_err() {
            eprintln!("Skipping hidden-release test: no wgpu adapter");
            return;
        }

        let size = PhysicalSize::new(64, 32);
        let mut renderer =
            SceneRenderer::new(RenderSource::Offscreen, size, false).expect("offscreen renderer");
        renderer.render(&Scene::new(), Color::BLACK).expect("first render");
        assert!(renderer.has_rendered_frame());

        renderer.release_while_hidden();
        // `render_target` must survive: `begin_screenshot` reads it, so a background pane would
        // otherwise start answering `screenshot` with NoPresentedFrame.
        assert!(
            renderer.has_rendered_frame(),
            "releasing a hidden window must not discard the frame screenshots read",
        );

        renderer.restore_after_hidden();
        renderer.render(&Scene::new(), Color::BLACK).expect("render after release and restore");
        assert!(renderer.has_rendered_frame());
    }

    #[test]
    fn resizing_clears_the_hidden_release_state() {
        // `restore_after_hidden` routes through `resize`, so a resize arriving first must leave the
        // renderer in the restored state rather than waiting for a restore that never comes.
        let _gpu = gpu_lock();
        if offscreen_device().is_err() {
            eprintln!("Skipping hidden-release resize test: no wgpu adapter");
            return;
        }

        let mut renderer =
            SceneRenderer::new(RenderSource::Offscreen, PhysicalSize::new(32, 16), false)
                .expect("offscreen renderer");
        renderer.hidden_released = true;
        renderer.resize(PhysicalSize::new(48, 24));

        assert!(!renderer.hidden_released, "a resize leaves the window ready to paint");
        renderer.render(&Scene::new(), Color::BLACK).expect("render after resize");
    }

    #[test]
    fn device_loss_during_resize_returns_an_error_and_a_rebuild_renders_again() {
        let _gpu = gpu_lock();
        if offscreen_device().is_err() {
            eprintln!("Skipping device-loss test: no wgpu adapter");
            return;
        }
        let mut renderer =
            SceneRenderer::new(RenderSource::Offscreen, PhysicalSize::new(32, 16), false)
                .expect("offscreen renderer");
        renderer.render(&Scene::new(), Color::BLACK).expect("first frame");
        #[cfg(any(unix, windows))]
        let capture = {
            let capture = renderer.begin_screenshot().expect("start readback");
            renderer.device.poll(wgpu::PollType::wait_indefinitely()).expect("complete mapping");
            capture
        };
        renderer.device.destroy();
        // `destroy` reports the loss only once the queue drains, and the first frame may still be
        // in flight; wait so the loss is known before the resize, as with a real device loss.
        let _ = renderer.device.poll(wgpu::PollType::wait_indefinitely());
        #[cfg(any(unix, windows))]
        {
            assert!(renderer.begin_screenshot().is_err());
            assert!(renderer.poll_screenshot(&capture).is_err());
        }

        // This was the Windows crash: resizing used the lost device's invalid texture and
        // panicked in Texture::create_view before Display could enter renderer recovery.
        renderer.resize(PhysicalSize::new(48, 24));
        assert!(renderer.gpu_failed());
        assert!(!renderer.has_rendered_frame());
        assert!(matches!(
            renderer.render(&Scene::new(), Color::BLACK),
            Err(Error::GpuUnavailable(_))
        ));
        renderer
            .rebuild(RenderSource::Offscreen, PhysicalSize::new(48, 24), false)
            .expect("replace lost device");
        assert!(renderer.render(&Scene::new(), Color::BLACK).expect("recovered frame"));
        assert!(!renderer.gpu_failed());
        #[cfg(any(unix, windows))]
        assert!(renderer.poll_screenshot(&capture).is_err());
    }

    #[cfg(all(feature = "test-util", feature = "gpu-sharing", target_os = "macos"))]
    #[test]
    #[ignore = "requires native Metal; run explicitly with gpu-sharing,test-util"]
    fn gpu_exports_reject_a_destroyed_device_and_a_rebuilt_renderer_exports_again() {
        let _gpu = gpu_lock();
        shutdown_window_render_context();
        let size = PhysicalSize::new(32, 16);
        let mut renderer =
            SceneRenderer::new(RenderSource::Offscreen, size, false).expect("native renderer");
        renderer.render(&Scene::new(), Color::BLACK).expect("first frame");
        let pool = vivid_sdk::gpu_share::Pool::new(2).unwrap();
        let first = renderer.shared_frame(&pool).expect("first export");
        let serial = first.id();
        let mut pending = renderer.begin_shared_frame(&pool).unwrap().unwrap();
        assert!(renderer.destroy_gpu_device_for_test());
        assert!(renderer.poll_shared_frame(&mut pending).is_err());
        assert!(pending.poll().is_err());
        assert!(pending.wait().is_err());
        assert!(renderer.shared_frame(&pool).is_err());
        pool.clear_cache();
        assert_eq!((pool.retained(), pool.allocated()), (1, 1));
        drop(first);
        assert_eq!((pool.retained(), pool.allocated()), (0, 0));
        renderer.rebuild(RenderSource::Offscreen, size, false).expect("rebuild renderer");
        renderer.render(&Scene::new(), Color::BLACK).expect("recovered frame");
        let recovered = renderer.shared_frame(&pool).expect("recovered export");
        assert!(recovered.id() > serial);
        drop(recovered);
        pool.clear_cache();
        assert_eq!((pool.retained(), pool.allocated()), (0, 0));
        shutdown_window_render_context();
    }

    #[test]
    fn a_failed_shared_device_is_replaced_once_for_all_recovering_windows() {
        let _gpu = gpu_lock();
        shutdown_window_render_context();
        let old = window_render_context();
        let health = {
            let mut state = old.0.borrow_mut();
            let Some(id) = block_on(state.context.device(None)) else {
                eprintln!("Skipping shared device-loss test: no wgpu adapter");
                shutdown_window_render_context();
                return;
            };
            let health = state.health_for(id);
            state.context.devices[id].device.destroy();
            let _ = state.context.devices[id].device.poll(vello::wgpu::PollType::Poll);
            health
        };
        assert!(health.failed());
        let recovered = window_render_context();
        assert!(!Rc::ptr_eq(&old.0, &recovered.0), "a lost cached device must not be reused");
        #[cfg(target_os = "linux")]
        assert_eq!(old.0.borrow().context.instance, recovered.0.borrow().context.instance);
        retire_window_render_context(&old);
        let second_window = window_render_context();
        assert!(Rc::ptr_eq(&recovered.0, &second_window.0), "recovery still shares one context");
        shutdown_window_render_context();
    }

    #[test]
    fn window_renderers_reuse_the_thread_render_context() {
        let _gpu = gpu_lock();
        let first = window_render_context();
        let second = window_render_context();
        assert!(Rc::ptr_eq(&first.0, &second.0));
        retire_window_render_context(&first);
        let replacement = window_render_context();
        assert!(!Rc::ptr_eq(&first.0, &replacement.0));
        #[cfg(target_os = "linux")]
        assert_eq!(first.0.borrow().context.instance, replacement.0.borrow().context.instance);
        shutdown_window_render_context();
    }

    #[test]
    fn shutting_down_window_render_context_allows_clean_recreation() {
        let _gpu = gpu_lock();
        let first = window_render_context();
        shutdown_window_render_context();
        let second = window_render_context();
        assert!(!Rc::ptr_eq(&first.0, &second.0));
        shutdown_window_render_context();
    }

    #[test]
    fn shared_context_reuses_one_renderer_per_device() {
        let _gpu = gpu_lock();
        let Ok((device, _)) = offscreen_device() else {
            eprintln!("Skipping shared renderer test: no wgpu adapter");
            return;
        };
        let context = SharedRenderContext::new();
        let first = context.0.borrow_mut().renderer_for(0, &device).expect("first renderer");
        let second = context.0.borrow_mut().renderer_for(0, &device).expect("shared renderer");
        assert!(Rc::ptr_eq(&first, &second));
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn offscreen_windows_share_setup_keep_pixels_separate_and_recover_together() {
        let _gpu = gpu_lock();
        shutdown_window_render_context();
        let size = PhysicalSize::new(32, 16);
        let Ok(mut first) = SceneRenderer::new(RenderSource::Offscreen, size, false) else {
            eprintln!("Skipping offscreen sharing test: no wgpu adapter");
            return;
        };
        let mut second = SceneRenderer::new(RenderSource::Offscreen, size, false).expect("second");
        assert!(Rc::ptr_eq(&first.renderer, &second.renderer));
        first.render(&Scene::new(), Color::from_rgb8(255, 0, 0)).expect("red frame");
        second.render(&Scene::new(), Color::from_rgb8(0, 0, 255)).expect("blue frame");
        for (renderer, expected) in [(&first, [255, 0, 0, 255]), (&second, [0, 0, 255, 255])] {
            let readback = renderer.begin_screenshot().expect("screenshot");
            let pixels = loop {
                if let Some(pixels) = renderer.poll_screenshot(&readback).expect("readback") {
                    break pixels;
                }
            };
            assert_eq!(&pixels.bytes[..4], &expected);
        }

        let old_renderer = Rc::clone(&first.renderer);
        first.device.destroy();
        let _ = first.device.poll(wgpu::PollType::wait_indefinitely());
        assert!(first.gpu_failed());
        assert!(second.gpu_failed());
        first.rebuild(RenderSource::Offscreen, size, false).expect("first recovery");
        second.rebuild(RenderSource::Offscreen, size, false).expect("second recovery");
        assert!(!Rc::ptr_eq(&old_renderer, &first.renderer));
        assert!(Rc::ptr_eq(&first.renderer, &second.renderer));
        assert!(first.render(&Scene::new(), Color::BLACK).expect("first recovered frame"));
        assert!(second.render(&Scene::new(), Color::BLACK).expect("second recovered frame"));
        shutdown_window_render_context();
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn a_window_without_images_leaves_those_of_other_windows_in_the_shared_atlas() {
        let _gpu = gpu_lock();
        let size = PhysicalSize::new(32, 16);
        let Ok(mut pictured) = SceneRenderer::new(RenderSource::Offscreen, size, false) else {
            eprintln!("Skipping shared atlas test: no wgpu adapter");
            return;
        };
        let mut plain = SceneRenderer::new(RenderSource::Offscreen, size, false).expect("plain");
        assert!(Rc::ptr_eq(&pictured.renderer, &plain.renderer));

        let mut picture = Scene::new();
        picture.draw_image(
            &vello::peniko::ImageData {
                data: [0, 255, 0, 255].repeat(32 * 16).into(),
                format: vello::peniko::ImageFormat::Rgba8,
                alpha_type: vello::peniko::ImageAlphaType::Alpha,
                width: size.width,
                height: size.height,
            },
            kurbo::Affine::IDENTITY,
        );
        let mut shape = Scene::new();
        shape.fill(
            vello::peniko::Fill::NonZero,
            kurbo::Affine::IDENTITY,
            Color::WHITE,
            None,
            &kurbo::Rect::new(0.0, 0.0, 8.0, 8.0),
        );
        for other in [Scene::new(), shape] {
            pictured.render(&picture, Color::BLACK).expect("picture");
            plain.render(&other, Color::BLACK).expect("plain frame");
            pictured.render(&picture, Color::BLACK).expect("picture again");
            let readback = pictured.begin_screenshot().expect("screenshot");
            let pixels = loop {
                if let Some(pixels) = pictured.poll_screenshot(&readback).expect("readback") {
                    break pixels;
                }
            };
            let center = (8 * 32 + 16) * 4;
            assert_eq!(&pixels.bytes[center..center + 4], &[0, 255, 0, 255]);
        }
    }

    /// Render a solid frame with no windowing system and read the pixels back.
    ///
    /// This is the whole basis of headless `msg screenshot`: the offscreen target *is* the
    /// finished image, so a frame is readable without any surface ever being presented.
    #[cfg(any(unix, windows))]
    #[test]
    fn offscreen_renderer_produces_a_readable_frame() {
        let _gpu = gpu_lock();
        if offscreen_device().is_err() {
            eprintln!("Skipping offscreen renderer test: no wgpu adapter");
            return;
        }

        let size = PhysicalSize::new(64, 32);
        let mut renderer =
            SceneRenderer::new(RenderSource::Offscreen, size, false).expect("offscreen renderer");

        // Nothing has been rendered, so a screenshot must be refused rather than return garbage.
        assert!(renderer.begin_screenshot().is_err(), "screenshot before the first frame");

        let mut scene = Scene::new();
        scene.fill(
            vello::peniko::Fill::NonZero,
            kurbo::Affine::IDENTITY,
            Color::from_rgb8(0, 0, 255),
            None,
            &kurbo::Rect::new(0., 0., 64., 32.),
        );
        assert!(renderer.render(&scene, Color::from_rgb8(0, 0, 255)).expect("render"));

        let readback = renderer.begin_screenshot().expect("screenshot after a frame");
        assert_eq!((readback.width, readback.height), (64, 32));

        let pixels = loop {
            if let Some(pixels) = renderer.poll_screenshot(&readback).expect("poll") {
                break pixels;
            }
        };

        // Every row is padded to a 256-byte alignment; check the first pixel of each row.
        for row in 0..pixels.height as usize {
            let offset = row * pixels.padded_bytes_per_row as usize;
            assert_eq!(
                &pixels.bytes[offset..offset + 4],
                &[0, 0, 255, 255],
                "row {row} was not the rendered colour"
            );
        }
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn media_text_layers_have_separate_gpu_targets() {
        use std::io::Write;
        use std::sync::Arc;

        use base64::Engine;
        use flate2::{Compression, write::ZlibEncoder};

        use crate::display::kitty::KittyFrame;
        use crate::terminal::event::VoidListener;
        use crate::terminal::term::{Config, Term};
        use crate::terminal::vvte::ansi;
        use crate::vivid::scene::{Frame, RgbaBuffer, SharedScene};
        use vivid_protocol::{
            cbor::Value,
            identity::{PresenterInstanceId, SessionIdentity},
            messages::LaneClass,
            revision::{ChannelGeneration, SurfaceRevision, TargetGeneration},
            scene::{Fit, SceneNode},
            surface::{CoordinateModel, SurfaceDefinition, SurfaceDescriptor},
            track::{MILESTONE_OUTPUT_READY, TrackMode},
        };
        let _gpu = gpu_lock();
        if offscreen_device().is_err() {
            eprintln!("Skipping layer rendering test: no wgpu adapter");
            return;
        }
        let shared = SharedScene::for_test();
        let owner = SessionIdentity::new(PresenterInstanceId([77; 16]), 1).unwrap();
        let context = owner.context(1).unwrap();
        shared.register_session(owner, TargetGeneration::ONE).unwrap();
        for layer in 0..3_u64 {
            let surface = context.surface(layer + 1).unwrap();
            let track = surface.track(1).unwrap();
            shared
                .create_surface(
                    surface,
                    SurfaceDefinition {
                        context_id: 1,
                        surface_id: layer + 1,
                        semantic_profile: vivid_protocol::registry::TERMINAL_CONTENT.into(),
                        coordinate_model: CoordinateModel::TerminalContentCells,
                        logical_width: 2,
                        logical_height: 2,
                        scale_numerator: 1,
                        scale_denominator: 1,
                        rotation: 0,
                        descriptor: SurfaceDescriptor {
                            role: vivid_protocol::surface::SurfaceRole::Figure,
                            title: String::new(),
                            semantic_content_revision: 0,
                            semantic_availability: 0,
                            locator_hint: String::new(),
                        },
                        policy: 0,
                        profile_parameters: vec![],
                    },
                )
                .unwrap();
            let config = vivid_sdk::TrackBuilder::detached(
                1,
                layer + 1,
                3,
                TrackMode::Live,
                LaneClass::Bulk,
            )
            .raster(1, 1)
            .unwrap()
            .build(
                &vivid_protocol::resource::ResourceContract::new(
                    [u64::MAX; vivid_protocol::resource::RESOURCE_COUNT],
                ),
                1,
            )
            .unwrap();
            shared.create_track(track, config).unwrap();
            shared.accept_channel(track, ChannelGeneration::ONE, 4096, 8).unwrap();
            shared
                .publish_frame(
                    track,
                    ChannelGeneration::ONE,
                    80,
                    1,
                    1,
                    true,
                    2,
                    Frame {
                        frame_id: 1,
                        pts_us: 0,
                        width: 1,
                        height: 1,
                        sar_num: 1,
                        sar_den: 1,
                        alpha_mode: 1,
                        rgba: Arc::new(RgbaBuffer::new(vec![255, 0, 0, 255])),
                        damage: None,
                    },
                )
                .unwrap();
            shared
                .activate_tracks(
                    surface,
                    SurfaceRevision::ONE,
                    &[(3, 1, ChannelGeneration::ONE, MILESTONE_OUTPUT_READY)],
                )
                .unwrap();
            shared.begin_transaction(context, layer + 1).unwrap();
            shared
                .queue_node_create(
                    context,
                    layer + 1,
                    SceneNode {
                        owning_context_id: 1,
                        node_id: layer + 1,
                        surface_context_id: 1,
                        surface_id: layer + 1,
                        geometry: vec![
                            (0, Value::Unsigned(1)),
                            (1, Value::Unsigned((layer * 2) << 32)),
                            (2, Value::Unsigned(0)),
                            (3, Value::Unsigned(2 << 32)),
                            (4, Value::Unsigned(2 << 32)),
                            (5, Value::Unsigned(layer)),
                        ],
                        fit: Fit::Contain,
                        linear_sampling: false,
                        z_index: 0,
                        visible: true,
                        opacity: u16::MAX,
                        clip: None,
                    },
                )
                .unwrap();
            shared.commit_transaction(context, layer + 1, TargetGeneration::ONE, None).unwrap();
        }
        let mut renderer =
            SceneRenderer::new(RenderSource::Offscreen, PhysicalSize::new(64, 32), false).unwrap();
        renderer.set_vivid_scene(shared.clone());
        let size = crate::display::SizeInfo::new(64., 32., 8., 8., 0., 0., false);
        let no_images = crate::display::kitty::KittyFrame::default();
        let media = renderer.prepare_media(&size, 0, &no_images).unwrap();
        assert!(media.layers.iter().all(Option::is_some));
        let mut scene = Scene::new();
        scene.draw_image(media.layers[0].as_ref().unwrap(), kurbo::Affine::IDENTITY);
        scene.fill(
            vello::peniko::Fill::NonZero,
            kurbo::Affine::IDENTITY,
            Color::from_rgb8(0, 0, 255),
            None,
            &kurbo::Rect::new(0., 0., 64., 32.),
        );
        scene.draw_image(media.layers[1].as_ref().unwrap(), kurbo::Affine::IDENTITY);
        // Opaque glyph/cursor coverage between normal and above-text media.
        for x in [4., 20., 36.] {
            scene.fill(
                vello::peniko::Fill::NonZero,
                kurbo::Affine::IDENTITY,
                Color::from_rgb8(0, 255, 0),
                None,
                &kurbo::Rect::new(x, 4., x + 8., 12.),
            );
        }
        scene.draw_image(media.layers[2].as_ref().unwrap(), kurbo::Affine::IDENTITY);
        renderer.render(&scene, Color::BLACK).unwrap();
        let readback = renderer.begin_screenshot().unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let pixels = loop {
            if let Some(pixels) = renderer.poll_screenshot(&readback).unwrap() {
                break pixels;
            }
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        };
        let pixel = |x: usize, y: usize| {
            let offset = y * pixels.padded_bytes_per_row as usize + x * 4;
            &pixels.bytes[offset..offset + 4]
        };
        assert_eq!(pixel(1, 1), [0, 0, 255, 255], "layer zero belongs below cell backgrounds");
        assert_eq!(pixel(17, 1), [255, 0, 0, 255], "layer one belongs above cell backgrounds");
        assert_eq!(pixel(24, 8), [0, 255, 0, 255], "layer one belongs below glyph/cursor coverage");
        assert_eq!(pixel(40, 8), [255, 0, 0, 255], "layer two belongs above glyph/cursor coverage");
        let uploads = renderer.media_metrics().uploaded_pixels;
        assert!(!renderer.prepare_media(&size, 0, &no_images).unwrap().changed);
        assert_eq!(renderer.media_metrics().uploaded_pixels, uploads);

        // A pending Kitty replacement retains only the Kitty frame. Vivid frames in every text
        // layer must keep advancing through the shared compositor, without re-uploading Kitty.
        let mut term = Term::new(Config::default(), &size, VoidListener);
        let mut parser = ansi::Processor::new();
        let data = base64::engine::general_purpose::STANDARD.encode([240; 8 * 8 * 3]);
        term.advance(
            &mut parser,
            format!("\x1b[?1049h\x1b[1;8H\x1b_Ga=T,f=24,s=8,v=8,C=1,q=2;{data}\x1b\\").as_bytes(),
        );
        let mut kitty = KittyFrame::default();
        assert!(kitty.update(&term, &size, 0, true));
        assert!(renderer.prepare_media(&size, 0, &kitty).unwrap().changed);
        let kitty_generation = kitty.generation();
        let uploads = renderer.media_metrics().uploaded_pixels;

        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::fast());
        encoder.write_all(&[90; 8 * 8 * 3]).unwrap();
        let data = base64::engine::general_purpose::STANDARD.encode(encoder.finish().unwrap());
        term.set_deferred_graphics_decode(true);
        term.advance(
            &mut parser,
            format!(
                "\x1b[?2026h\x1b[2J\x1b[1;8H\x1b_Ga=T,f=24,o=z,s=8,v=8,C=1,q=2;{data}\x1b\\\x1b[?2026l"
            )
            .as_bytes(),
        );
        let jobs = term.take_graphics_jobs();
        assert_eq!(jobs.len(), 1);

        for (frame_id, rgba) in [(2, [0, 0, 255, 255]), (3, [0, 255, 255, 255])] {
            assert!(!kitty.update(&term, &size, 0, true));
            assert_eq!(kitty.generation(), kitty_generation);
            for layer in 0..3 {
                shared
                    .publish_frame(
                        context.surface(layer + 1).unwrap().track(1).unwrap(),
                        ChannelGeneration::ONE,
                        80,
                        1,
                        frame_id,
                        true,
                        frame_id + 1,
                        Frame {
                            frame_id,
                            pts_us: frame_id as i64,
                            width: 1,
                            height: 1,
                            sar_num: 1,
                            sar_den: 1,
                            alpha_mode: 1,
                            rgba: Arc::new(RgbaBuffer::new(rgba.to_vec())),
                            damage: None,
                        },
                    )
                    .unwrap();
            }
            let media = renderer.prepare_media(&size, 0, &kitty).unwrap();
            assert!(media.changed, "a retained Kitty frame must not suppress Vivid updates");
            let mut scene = Scene::new();
            for layer in media.layers.iter().flatten() {
                scene.draw_image(layer, kurbo::Affine::IDENTITY);
            }
            renderer.render(&scene, Color::BLACK).unwrap();
            let readback = renderer.begin_screenshot().unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            let pixels = loop {
                if let Some(pixels) = renderer.poll_screenshot(&readback).unwrap() {
                    break pixels;
                }
                assert!(std::time::Instant::now() < deadline);
                std::thread::yield_now();
            };
            let pixel = |x: usize| {
                let offset = pixels.padded_bytes_per_row as usize + x * 4;
                &pixels.bytes[offset..offset + 4]
            };
            for x in [1, 17, 33] {
                assert_eq!(pixel(x), rgba, "Vivid frame {frame_id}, column {x}");
            }
            assert_eq!(pixel(57), [240, 240, 240, 255], "Kitty keeps its previous pixels");
        }
        assert_eq!(renderer.media_metrics().uploaded_pixels, uploads + 6);
        term.finish_graphics_jobs(jobs.into_iter().map(|job| job.run()).collect());
        assert!(kitty.update(&term, &size, 0, true));
        assert!(renderer.prepare_media(&size, 0, &kitty).unwrap().changed);
        assert_eq!(renderer.media_metrics().uploaded_pixels, uploads + 6 + 8 * 8);
    }

    /// Kitty images share the three media targets, selected by z-index: far-negative under cell
    /// backgrounds, negative under text, the rest over it. No Vivid scene is attached here, so
    /// this also covers the compositor drawing images on its own.
    #[cfg(any(unix, windows))]
    #[test]
    fn kitty_images_composite_into_the_layer_their_z_index_names() {
        use base64::Engine;

        use crate::display::kitty::KittyFrame;
        use crate::terminal::event::VoidListener;
        use crate::terminal::term::{Config, Term};
        use crate::terminal::vvte::ansi;

        let _gpu = gpu_lock();
        if offscreen_device().is_err() {
            eprintln!("Skipping Kitty layer rendering test: no wgpu adapter");
            return;
        }
        // Eight columns by four lines of 8x8 cells.
        let size = crate::display::SizeInfo::new(64., 32., 8., 8., 0., 0., false);
        let mut term = Term::new(Config::default(), &size, VoidListener);
        let mut parser = ansi::Processor::new();
        let mut image = |id: u32, rgba: [u8; 4], placements: &str| {
            let data = base64::engine::general_purpose::STANDARD.encode(rgba.repeat(64));
            let bytes = format!("\x1b_Ga=t,i={id},s=8,v=8,q=2;{data}\x1b\\{placements}");
            term.advance(&mut parser, bytes.as_bytes());
        };
        // Red under the backgrounds, at column 0 and again at column 5.
        image(
            1,
            [255, 0, 0, 255],
            "\x1b[1;1H\x1b_Ga=p,i=1,C=1,z=-1073741825,q=2\x1b\\\x1b[1;6H\x1b_Ga=p,i=1,C=1,\
             z=-1073741825,p=2,q=2\x1b\\",
        );
        // Yellow under the text at column 1, white over it at column 2.
        image(2, [255, 255, 0, 255], "\x1b[1;2H\x1b_Ga=p,i=2,C=1,z=-1,q=2\x1b\\");
        image(3, [255, 255, 255, 255], "\x1b[1;3H\x1b_Ga=p,i=3,C=1,q=2\x1b\\");
        // Half-transparent red at column 6, line 2.
        image(4, [255, 0, 0, 128], "\x1b[3;7H\x1b_Ga=p,i=4,C=1,q=2\x1b\\");

        let mut frame = KittyFrame::default();
        assert!(frame.update(&term, &size, 0, true));
        assert_eq!(frame.quads().len(), 5);

        let mut renderer =
            SceneRenderer::new(RenderSource::Offscreen, PhysicalSize::new(64, 32), false).unwrap();
        let media = renderer.prepare_media(&size, 0, &frame).unwrap();
        assert!(media.changed);
        assert!(media.layers.iter().all(Option::is_some));
        let fill = |scene: &mut Scene, color: Color, rect: kurbo::Rect| {
            scene.fill(vello::peniko::Fill::NonZero, kurbo::Affine::IDENTITY, color, None, &rect);
        };
        let mut scene = Scene::new();
        scene.draw_image(media.layers[0].as_ref().unwrap(), kurbo::Affine::IDENTITY);
        // Cell backgrounds over the left half only.
        fill(&mut scene, Color::from_rgb8(0, 0, 255), kurbo::Rect::new(0., 0., 32., 32.));
        scene.draw_image(media.layers[1].as_ref().unwrap(), kurbo::Affine::IDENTITY);
        // Glyph coverage across the lower half of the yellow and the white image.
        fill(&mut scene, Color::from_rgb8(0, 255, 0), kurbo::Rect::new(8., 4., 24., 8.));
        scene.draw_image(media.layers[2].as_ref().unwrap(), kurbo::Affine::IDENTITY);
        renderer.render(&scene, Color::BLACK).unwrap();

        let readback = renderer.begin_screenshot().unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let pixels = loop {
            if let Some(pixels) = renderer.poll_screenshot(&readback).unwrap() {
                break pixels;
            }
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        };
        let pixel = |x: usize, y: usize| {
            let offset = y * pixels.padded_bytes_per_row as usize + x * 4;
            &pixels.bytes[offset..offset + 4]
        };
        assert_eq!(pixel(4, 4), [0, 0, 255, 255], "far-negative z is hidden by a cell background");
        assert_eq!(pixel(44, 4), [255, 0, 0, 255], "and shows where there is none");
        assert_eq!(pixel(12, 2), [255, 255, 0, 255], "negative z is above cell backgrounds");
        assert_eq!(pixel(12, 6), [0, 255, 0, 255], "and below glyph coverage");
        assert_eq!(pixel(20, 6), [255, 255, 255, 255], "zero z is above glyph coverage");
        assert_eq!(pixel(28, 4), [0, 0, 255, 255], "nothing is drawn where nothing was placed");
        let blended = pixel(52, 20);
        assert!(
            blended[0].abs_diff(128) <= 2 && blended[1] == 0 && blended[2] == 0,
            "straight alpha is premultiplied on the way in: {blended:?}"
        );

        // Image 1 is placed twice and uploaded once; a frame that did not change uploads nothing.
        let uploads = renderer.media_metrics();
        assert_eq!((uploads.frames, uploads.uploaded_pixels), (4, 4 * 64));
        assert!(!renderer.prepare_media(&size, 0, &frame).unwrap().changed);
        assert_eq!(renderer.media_metrics().uploaded_pixels, uploads.uploaded_pixels);

        // Replacing an image with another of its size is one more upload, and deleting them all
        // empties the layers without any.
        term.advance(&mut parser, b"\x1b[1;3H");
        let data = base64::engine::general_purpose::STANDARD.encode([0, 255, 255, 255].repeat(64));
        term.advance(&mut parser, format!("\x1b_Ga=T,i=3,s=8,v=8,C=1,q=2;{data}\x1b\\").as_bytes());
        assert!(frame.update(&term, &size, 0, false));
        assert!(renderer.prepare_media(&size, 0, &frame).unwrap().changed);
        assert_eq!(renderer.media_metrics().frames, 5);
        term.advance(&mut parser, b"\x1b_Ga=d,d=A\x1b\\");
        assert!(frame.update(&term, &size, 0, false));
        assert!(renderer.prepare_media(&size, 0, &frame).unwrap().changed);
        assert_eq!(renderer.media_metrics().frames, 5);
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn portable_vector_scene_renders_and_hit_tests_the_same_transform_and_clip() {
        use std::collections::BTreeMap;
        use vivid_protocol::vector::{
            Brush, Canvas, Color as WireColor, Command, GradientStop, HitRole, Path, Point, Rect,
            Transform,
        };

        let _gpu = gpu_lock();
        if offscreen_device().is_err() {
            eprintln!("Skipping vector rendering test: no wgpu adapter");
            return;
        }
        let mut renderer =
            SceneRenderer::new(RenderSource::Offscreen, PhysicalSize::new(64, 64), false).unwrap();
        let mut canvas = Canvas::new();
        canvas.push(Command::Save).unwrap();
        canvas.push(Command::Transform(Transform::new([1., 0., 0., 1., 8., 8.]).unwrap())).unwrap();
        let clip = Path::rectangle(Rect::new(0., 0., 32., 32.).unwrap()).unwrap();
        canvas.push(Command::Clip(clip.clone())).unwrap();
        canvas
            .fill(
                Path::rectangle(Rect::new(0., 0., 48., 48.).unwrap()).unwrap(),
                Brush::Linear {
                    start: Point::new(0., 0.).unwrap(),
                    end: Point::new(32., 0.).unwrap(),
                    stops: vec![
                        GradientStop { offset: 0, color: WireColor(0xff0000ff) },
                        GradientStop { offset: 65535, color: WireColor(0x0000ffff) },
                    ],
                    color_space: vivid_protocol::vector::ColorSpace::Srgb,
                },
            )
            .unwrap();
        canvas
            .push(Command::Hit {
                id: u64::MAX,
                path: clip,
                role: HitRole::Drag,
                cursor: Some(vivid_protocol::vector::CursorShape::Move),
            })
            .unwrap();
        canvas
            .push(Command::Hit {
                id: 2,
                path: Path::ellipse(Rect::new(12., 12., 8., 8.).unwrap()).unwrap(),
                role: HitRole::Transparent,
                cursor: None,
            })
            .unwrap();
        canvas.push(Command::Restore).unwrap();
        let mut text = crate::display::text::TextSystem::new(crate::config::font::Font::default());
        let compiled =
            crate::display::vector::compile(&canvas, &mut text, &BTreeMap::new()).unwrap();
        // The compiled region carries the cursor its command declared.
        assert_eq!(
            compiled.hit(Point::new(10., 10.).unwrap()),
            Some(vivid_protocol::vector::HitRegion {
                id: u64::MAX,
                role: HitRole::Drag,
                cursor: Some(vivid_protocol::vector::CursorShape::Move),
            })
        );
        assert_eq!(compiled.hit(Point::new(24., 24.).unwrap()), None);
        assert_eq!(compiled.hit(Point::new(41., 10.).unwrap()), None);
        renderer.render(&compiled.scene, Color::from_rgb8(255, 255, 255)).unwrap();
        let readback = renderer.begin_screenshot().unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let pixels = loop {
            if let Some(pixels) = renderer.poll_screenshot(&readback).unwrap() {
                break pixels;
            }
            assert!(std::time::Instant::now() < deadline, "GPU readback timed out");
            std::thread::yield_now();
        };
        let pixel = |x: usize, y: usize| {
            let offset = y * pixels.padded_bytes_per_row as usize + x * 4;
            &pixels.bytes[offset..offset + 4]
        };
        assert_eq!(pixel(4, 4), [255, 255, 255, 255]);
        assert_eq!(pixel(41, 10), [255, 255, 255, 255]);
        assert!(pixel(10, 10)[0] > pixel(10, 10)[2]);
        assert!(pixel(37, 10)[2] > pixel(37, 10)[0]);
        // Moving/rescaling a cached scene does not require compilation or text shaping.
        let mut moved = Scene::new();
        moved.append(&compiled.scene, Some(kurbo::Affine::scale(0.5)));
        assert!(renderer.render(&moved, Color::from_rgb8(255, 255, 255)).unwrap());
    }

    #[cfg(any(unix, windows))]
    #[test]
    #[ignore = "requires a real GPU or software Vulkan; run explicitly for shared SDK composition"]
    fn sdk_overlay_compositor_renders_caches_and_retires_only_the_selected_owner() {
        use std::{
            collections::BTreeMap,
            sync::Arc,
            time::{Duration, Instant},
        };
        use vivid_protocol::{
            identity::{PresenterInstanceId, SessionIdentity},
            overlay::wire::{Submission, WindowAddress},
            vector::{Brush, Canvas, Color as WireColor, Path, Rect},
        };
        use vivid_sdk::vector_renderer::{
            self,
            compositor::{
                Drawing,
                texture::{Completed, SharedDevice, Texture, TexturePool, TextureRenderer},
            },
        };

        let _gpu = gpu_lock();
        let mut renderer =
            SceneRenderer::new(RenderSource::Offscreen, PhysicalSize::new(32, 16), true)
                .expect("shared SDK composition requires a working GPU adapter");
        let mut text = crate::display::text::TextSystem::new(crate::config::font::Font::default());
        let mut drawings = Vec::new();
        for (owner, x, width, color) in [(1, 0., 16., 0xff0000ff), (2, 24., 8., 0x0000ffff)] {
            let mut canvas = Canvas::new();
            // Content overflows its window; composition must clip that overflow.
            canvas
                .fill(
                    Path::rectangle(Rect::new(0., 0., 24., 16.).unwrap()).unwrap(),
                    Brush::Solid(WireColor(color)),
                )
                .unwrap();
            let compiled = vector_renderer::compile(&canvas, &mut text, &BTreeMap::new()).unwrap();
            drawings.push(Drawing {
                window: SessionIdentity::new(PresenterInstanceId([1; 16]), owner)
                    .unwrap()
                    .context(1)
                    .unwrap()
                    .surface(1)
                    .unwrap(),
                window_revision: 1,
                bounds: Rect::new(x, 0., width, 16.).unwrap(),
                scale: 1.,
                compiled: Arc::new(compiled),
                submission: Submission {
                    address: WindowAddress { context_id: 1, surface_id: 1, generation: 1 },
                    track_id: 1,
                    channel_generation: 1,
                    epoch: 1,
                    revision: 1,
                },
            });
        }
        fn compose(
            gpu: &mut TextureRenderer,
            drawings: &[Drawing],
            width: u32,
            height: u32,
        ) -> Completed {
            let job = gpu.start(drawings, &[], width, height).unwrap();
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                if let Some(completed) = gpu.poll().unwrap() {
                    assert_eq!(completed.job, job);
                    return completed;
                }
                assert!(Instant::now() < deadline, "checked SDK composition timed out");
                std::thread::yield_now();
            }
        }
        fn retire(renderer: &SceneRenderer, pool: &TexturePool) {
            let deadline = Instant::now() + Duration::from_secs(3);
            while pool.reserved() != 0 {
                renderer.device.poll(wgpu::PollType::Poll).unwrap();
                assert!(Instant::now() < deadline, "SDK texture charge failed to retire");
                std::thread::yield_now();
            }
        }
        let health = renderer.gpu_health.clone();
        let shared = SharedDevice::new(&renderer.device, &renderer.queue, move || health.failed());
        let pool = TexturePool::default();
        let mut gpu = TextureRenderer::new(&shared, &pool).unwrap();
        let capture = |renderer: &mut SceneRenderer, texture: &Texture| {
            let import = texture.register(&mut renderer.renderer.borrow_mut());
            let mut scene = Scene::new();
            scene.draw_image(import.image().unwrap(), kurbo::Affine::IDENTITY);
            renderer.render(&scene, Color::WHITE).unwrap();
            let readback = renderer.begin_screenshot().unwrap();
            let deadline = Instant::now() + Duration::from_secs(10);
            let pixels = loop {
                if let Some(pixels) = renderer.poll_screenshot(&readback).unwrap() {
                    break pixels;
                }
                assert!(Instant::now() < deadline, "shared SDK composition readback timed out");
                std::thread::yield_now();
            };
            assert!(import.unregister(&mut renderer.renderer.borrow_mut()));
            pixels
        };
        let completed = compose(&mut gpu, &drawings, 32, 16);
        assert!(completed.redrawn);
        assert_eq!(completed.texture.dimensions(), (32, 16));
        let first_job = completed.job.clone();
        let pixels = capture(&mut renderer, &completed.texture);
        drop(completed);
        retire(&renderer, &pool);
        let pixel = |pixels: &super::ScreenshotPixels, x: usize| {
            let offset = 8 * pixels.padded_bytes_per_row as usize + x * 4;
            pixels.bytes[offset..offset + 4].to_vec()
        };
        assert_eq!(pixel(&pixels, 8), [255, 0, 0, 255]);
        assert_eq!(pixel(&pixels, 20), [255, 255, 255, 255]);
        assert_eq!(pixel(&pixels, 28), [0, 0, 255, 255]);
        let completed = compose(&mut gpu, &drawings, 32, 16);
        assert!(!completed.redrawn);
        assert_ne!(completed.job, first_job);
        assert_eq!(gpu.metrics().render_passes, 1);
        assert_eq!(gpu.metrics().skipped_passes, 1);
        drop(completed);
        retire(&renderer, &pool);
        drawings.remove(0);
        let completed = compose(&mut gpu, &drawings, 32, 16);
        assert!(completed.redrawn);
        let pixels = capture(&mut renderer, &completed.texture);
        assert_eq!(pixel(&pixels, 8), [255, 255, 255, 255]);
        assert_eq!(pixel(&pixels, 20), [255, 255, 255, 255]);
        assert_eq!(pixel(&pixels, 28), [0, 0, 255, 255]);
        drop(completed);
        retire(&renderer, &pool);
        let completed = compose(&mut gpu, &drawings, 64, 32);
        assert!(completed.redrawn);
        assert_eq!(completed.texture.dimensions(), (64, 32));
        assert_ne!(completed.job, first_job);
        assert_eq!(gpu.metrics().target_allocations, 2);
        drop(completed);
        retire(&renderer, &pool);
        let metrics = gpu.metrics();
        drawings[0].scale = f64::NAN;
        assert!(gpu.start(&drawings, &[], 64, 32).is_err());
        assert_eq!(gpu.metrics(), metrics);
        assert!(!gpu.is_busy());
        assert_eq!(pool.reserved(), 0);

        // Independent SDK font services produce drawable retained glyphs without
        // a terminal TextSystem. The compiled scene owns those font resources.
        use vivid_protocol::overlay::wire::text::styled::{StyledText, TextStyle};
        let mut native_fonts = vector_renderer::text::FontSystem::new("").unwrap();
        let paragraph = StyledText::new(
            "Wi",
            TextStyle {
                size: vivid_protocol::vector::Scalar::new(12.).unwrap(),
                color: WireColor(0x000000ff),
                ..TextStyle::default()
            },
        );
        let (_, painted) =
            vector_renderer::text::measure_styled(&mut native_fonts, &paragraph, true).unwrap();
        let layouts = BTreeMap::from([(1, Arc::new(painted.unwrap()))]);
        let mut canvas = Canvas::new();
        canvas
            .push(vivid_protocol::vector::Command::TextLayout {
                layout: 1,
                origin: vivid_protocol::vector::Point::new(0., 0.).unwrap(),
            })
            .unwrap();
        let compiled = vector_renderer::compile_with_layouts(
            &canvas,
            &mut native_fonts,
            &BTreeMap::new(),
            &layouts,
        )
        .unwrap();
        assert_eq!(compiled.retained_resource_count(), 1);
        drop(layouts);
        drop(native_fonts);
        drawings[0].compiled = Arc::new(compiled);
        drawings[0].scale = 1.;
        drawings[0].bounds = Rect::new(4., 0., 24., 16.).unwrap();
        drawings[0].submission.revision = 2;
        let completed = compose(&mut gpu, &drawings, 32, 16);
        assert!(completed.redrawn);
        let pixels = capture(&mut renderer, &completed.texture);
        let mut ink = 0;
        for y in 0..16 {
            for x in 0..32 {
                let offset = y * pixels.padded_bytes_per_row as usize + x * 4;
                let pixel = &pixels.bytes[offset..offset + 4];
                if !(4..28).contains(&x) {
                    assert_eq!(pixel, [255, 255, 255, 255]);
                } else if pixel[0] < 240 {
                    ink += 1;
                }
            }
        }
        assert!(ink > 10, "native SDK glyphs must produce visible pixels");
        drop(completed);
        retire(&renderer, &pool);
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn offscreen_renderer_preserves_straight_alpha() {
        let _gpu = gpu_lock();
        if offscreen_device().is_err() {
            eprintln!("Skipping offscreen alpha test: no wgpu adapter");
            return;
        }

        let mut renderer =
            SceneRenderer::new(RenderSource::Offscreen, PhysicalSize::new(8, 8), true)
                .expect("offscreen renderer");
        renderer
            .render(&Scene::new(), Color::from_rgba8(200, 100, 50, 128))
            .expect("render transparent frame");

        let readback = renderer.begin_screenshot().expect("transparent screenshot");
        let pixels = loop {
            if let Some(pixels) = renderer.poll_screenshot(&readback).expect("poll") {
                break pixels;
            }
        };

        assert_eq!(&pixels.bytes[..4], &[199, 100, 50, 128]);
    }

    /// The corner mask must clear alpha in the corners and leave every other pixel untouched.
    #[cfg(any(unix, windows))]
    #[test]
    fn a_corner_radius_rounds_only_the_corners() {
        let _gpu = gpu_lock();
        if offscreen_device().is_err() {
            eprintln!("Skipping corner radius test: no wgpu adapter");
            return;
        }

        let size = PhysicalSize::new(64, 64);
        let mut renderer =
            SceneRenderer::new(RenderSource::Offscreen, size, true).expect("offscreen renderer");
        renderer.set_corner_radius(12.0);
        renderer.render(&Scene::new(), Color::from_rgb8(10, 20, 30)).expect("render");

        let readback = renderer.begin_screenshot().expect("rounded screenshot");
        let pixels = loop {
            if let Some(pixels) = renderer.poll_screenshot(&readback).expect("poll") {
                break pixels;
            }
        };
        let pixel = |x: usize, y: usize| {
            let offset = y * pixels.padded_bytes_per_row as usize + x * 4;
            <[u8; 4]>::try_from(&pixels.bytes[offset..offset + 4]).expect("pixel")
        };

        for (x, y) in [(0, 0), (63, 0), (0, 63), (63, 63)] {
            assert_eq!(pixel(x, y)[3], 0, "corner ({x}, {y}) kept its alpha");
        }
        // The colour under the cleared alpha is left alone, and the interior is untouched.
        assert_eq!(pixel(0, 0)[..3], pixel(32, 32)[..3]);
        for (x, y) in [(32, 0), (32, 63), (0, 32), (63, 32), (32, 32)] {
            assert_eq!(pixel(x, y)[3], 255, "pixel ({x}, {y}) lost its alpha");
        }
    }

    /// Resizing an offscreen renderer must retarget without a surface to reconfigure.
    #[cfg(any(unix, windows))]
    #[test]
    fn offscreen_renderer_resizes() {
        let _gpu = gpu_lock();
        if offscreen_device().is_err() {
            eprintln!("Skipping offscreen resize test: no wgpu adapter");
            return;
        }

        let mut renderer =
            SceneRenderer::new(RenderSource::Offscreen, PhysicalSize::new(32, 16), false)
                .expect("offscreen renderer");
        renderer.render(&Scene::new(), Color::BLACK).expect("render");
        assert!(renderer.begin_screenshot().is_ok());

        renderer.resize(PhysicalSize::new(80, 48));
        // A resize invalidates the retained frame, exactly as it does for a windowed renderer.
        assert!(renderer.begin_screenshot().is_err(), "resize must drop the retained frame");

        renderer.render(&Scene::new(), Color::BLACK).expect("render");
        let readback = renderer.begin_screenshot().expect("screenshot after resize");
        assert_eq!((readback.width, readback.height), (80, 48));
    }

    #[test]
    fn render_size_preserves_zero_and_clamps_each_axis() {
        assert_eq!(
            clamp_render_size(PhysicalSize::new(0, 10_000), 8192),
            PhysicalSize::new(0, 8192)
        );
        assert_eq!(
            clamp_render_size(PhysicalSize::new(640, 480), 8192),
            PhysicalSize::new(640, 480)
        );
    }

    #[test]
    fn embedded_copy_extent_clips_at_target_edges() {
        assert_eq!(
            embedded_copy_extent(
                PhysicalSize::new(320, 200),
                PhysicalPosition::new(900, 550),
                PhysicalSize::new(1000, 600),
            ),
            PhysicalSize::new(100, 50),
        );
        assert_eq!(
            embedded_copy_extent(
                PhysicalSize::new(10, 10),
                PhysicalPosition::new(1001, 601),
                PhysicalSize::new(1000, 600),
            ),
            PhysicalSize::new(0, 0),
        );
    }

    #[test]
    fn a_frame_without_an_exclusion_copies_in_one_region() {
        assert_eq!(
            frame_copy_regions(PhysicalPosition::new(0, 35), PhysicalSize::new(800, 565), None),
            vec![(
                PhysicalPosition::new(0, 0),
                PhysicalPosition::new(0, 35),
                PhysicalSize::new(800, 565)
            )],
        );
    }

    #[test]
    fn an_interior_exclusion_leaves_four_regions_around_it() {
        let regions = frame_copy_regions(
            PhysicalPosition::new(0, 35),
            PhysicalSize::new(800, 565),
            Some((PhysicalPosition::new(600, 135), PhysicalSize::new(160, 60))),
        );

        assert_eq!(
            regions,
            vec![
                // Above, below, then the two flanks of the cut.
                (
                    PhysicalPosition::new(0, 0),
                    PhysicalPosition::new(0, 35),
                    PhysicalSize::new(800, 100)
                ),
                (
                    PhysicalPosition::new(0, 160),
                    PhysicalPosition::new(0, 195),
                    PhysicalSize::new(800, 405)
                ),
                (
                    PhysicalPosition::new(0, 100),
                    PhysicalPosition::new(0, 135),
                    PhysicalSize::new(600, 60)
                ),
                (
                    PhysicalPosition::new(760, 100),
                    PhysicalPosition::new(760, 135),
                    PhysicalSize::new(40, 60)
                ),
            ]
        );
    }

    #[test]
    fn an_exclusion_on_an_edge_drops_the_empty_regions() {
        let regions = frame_copy_regions(
            PhysicalPosition::new(0, 35),
            PhysicalSize::new(800, 565),
            Some((PhysicalPosition::new(700, 0), PhysicalSize::new(200, 100))),
        );

        // The cut reaches past the top and right edges, so only "below" and "left" survive.
        assert_eq!(
            regions,
            vec![
                (
                    PhysicalPosition::new(0, 65),
                    PhysicalPosition::new(0, 100),
                    PhysicalSize::new(800, 500)
                ),
                (
                    PhysicalPosition::new(0, 0),
                    PhysicalPosition::new(0, 35),
                    PhysicalSize::new(700, 65)
                ),
            ]
        );
    }

    #[test]
    fn a_disjoint_exclusion_copies_the_whole_frame() {
        assert_eq!(
            frame_copy_regions(
                PhysicalPosition::new(0, 35),
                PhysicalSize::new(800, 565),
                Some((PhysicalPosition::new(0, 0), PhysicalSize::new(800, 35))),
            ),
            vec![(
                PhysicalPosition::new(0, 0),
                PhysicalPosition::new(0, 35),
                PhysicalSize::new(800, 565)
            )],
        );
    }

    #[test]
    fn a_covering_exclusion_or_an_empty_frame_copies_nothing() {
        assert!(
            frame_copy_regions(
                PhysicalPosition::new(0, 35),
                PhysicalSize::new(800, 565),
                Some((PhysicalPosition::new(0, 0), PhysicalSize::new(1000, 1000))),
            )
            .is_empty()
        );
        assert!(
            frame_copy_regions(PhysicalPosition::new(0, 35), PhysicalSize::new(0, 565), None)
                .is_empty()
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_surface_prefers_premultiplied_transparency() {
        let modes = [CompositeAlphaMode::Opaque, CompositeAlphaMode::PreMultiplied];

        assert_eq!(surface_alpha_mode(&modes), CompositeAlphaMode::PreMultiplied);
    }

    #[cfg(windows)]
    #[test]
    fn windows_surface_falls_back_to_straight_alpha() {
        let modes = [CompositeAlphaMode::Opaque, CompositeAlphaMode::PostMultiplied];

        assert_eq!(surface_alpha_mode(&modes), CompositeAlphaMode::PostMultiplied);
    }

    #[cfg(not(windows))]
    #[test]
    fn non_windows_surface_prefers_straight_alpha() {
        let modes = [CompositeAlphaMode::Opaque, CompositeAlphaMode::PostMultiplied];

        assert_eq!(surface_alpha_mode(&modes), CompositeAlphaMode::PostMultiplied);
    }

    #[cfg(not(windows))]
    #[test]
    fn non_windows_surface_accepts_premultiplied_alpha() {
        // Wayland and X11 surfaces routinely advertise only this transparent mode.
        let modes = [CompositeAlphaMode::Opaque, CompositeAlphaMode::PreMultiplied];

        assert_eq!(surface_alpha_mode(&modes), CompositeAlphaMode::PreMultiplied);
    }

    #[test]
    fn opaque_only_surface_uses_auto() {
        let modes = [CompositeAlphaMode::Opaque];

        assert_eq!(surface_alpha_mode(&modes), CompositeAlphaMode::Auto);
    }

    #[test]
    fn premultiplied_blit_premultiplies_rgb_and_preserves_alpha() {
        let blend = premultiply_blend_state();
        assert_eq!(blend.color.src_factor, wgpu::BlendFactor::SrcAlpha);
        assert_eq!(blend.color.dst_factor, wgpu::BlendFactor::Zero);
        assert_eq!(blend.alpha, wgpu::BlendComponent::REPLACE);
    }

    #[test]
    fn screenshot_layout_aligns_and_bounds_readback() {
        assert_eq!(screenshot_layout(1, 2).unwrap(), (256, 512));
        assert_eq!(screenshot_layout(8192, 8192).unwrap(), (32768, 256 * 1024 * 1024));
        assert!(screenshot_layout(u32::MAX, 1).is_err());
    }
}
