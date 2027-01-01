//! The display subsystem including window management, text shaping, and GPU drawing.

use std::cmp;
use std::fmt::{self, Formatter};
use std::ops::Range;
use std::time::{Duration, Instant};

use log::info;
use parking_lot::MutexGuard;
use serde::{Deserialize, Serialize};
use unicode_width::UnicodeWidthChar;
use vello::kurbo::{Affine, RoundedRect};
use vello::peniko::{Color, Fill};
use vello::{Glyph, Scene};
use vivid_sdk::vector_renderer::parley;
use winit::dpi::PhysicalSize;
use winit::keyboard::ModifiersState;
use winit::window::CursorIcon;

use crate::terminal::event::{EventListener, OnResize, WindowSize};
use crate::terminal::grid::Dimensions as TermDimensions;
use crate::terminal::index::{Column, Direction, Line, Point};
use crate::terminal::selection::Selection;
use crate::terminal::term::cell::Flags;
use crate::terminal::term::{
    self, LineDamageBounds, MIN_COLUMNS, MIN_SCREEN_LINES, Term, TermDamage, TermMode,
};
use crate::terminal::vvte::ansi::{CursorShape, NamedColor};

use crate::clipboard_prompt::ClipboardPrompt;
use crate::command_palette::{CommandPalette, Entry as PaletteEntry};
use crate::config::UiConfig;
use crate::config::font::{Font, FontSize};
use crate::config::window::Dimensions;
#[cfg(not(windows))]
use crate::config::window::StartupMode;
use crate::display::bell::VisualBell;
use crate::display::color::{List, Rgb};
use crate::display::content::{RenderableCell, RenderableContent, RenderableCursor};
use crate::display::cursor::IntoRects;
use crate::display::damage::{DamageTracker, damage_y_to_viewport_y};
use crate::display::hint::{HintMatch, HintState};
use crate::display::meter::Meter;
use crate::display::progress::{
    BAR_HEIGHT, ProgressBar, ProgressTone, ProgressVisual, SEGMENT_FRACTION, TRACK_ALPHA,
};
use crate::display::rects::{RenderLine, RenderLines, RenderRect, paint_rect, paint_rects};
use crate::display::renderer::{EmbeddedFrame, SceneRenderer};
use crate::display::scrollbar::{ScrollbarModel, ScrollbarState, THUMB_ALPHA, THUMB_COLOR};
use crate::display::text::{TerminalTextStyle, TextMetrics, TextSystem, color_from_rgb};
use crate::display::window::Window;
use crate::event::{Event, EventType, Mouse, SearchState};
use crate::message_bar::{MessageBuffer, MessageType};
use crate::scheduler::{Scheduler, TimerId, Topic};
use crate::string::{ShortenDirection, StrShortener};
use crate::vivid::VividService;

#[cfg(all(target_os = "macos", feature = "test-util"))]
mod animation_profile;
/// Color types and operations.
pub mod color;
/// Content types and operations.
pub mod content;
pub mod cursor;
/// Hint types and operations.
pub mod hint;
/// Rects types and operations.
pub mod rects;
/// Renderer types and operations.
pub mod renderer;
/// Text types and operations.
pub mod text;
pub mod vector;
/// Window types and operations.
pub mod window;
#[cfg(all(windows, feature = "test-util"))]
pub mod windows_profile;

mod bell;
mod corners;
mod damage;
mod kitty;
mod media;
mod meter;
mod overlay;
pub mod progress;
pub mod progress_indicator;
mod scrollbar;
#[cfg(windows)]
mod windows_live_move;

#[cfg(any(unix, windows))]
#[cfg(test)]
pub(crate) use media::CaptureRedaction;
#[cfg(any(unix, windows))]
pub(crate) use renderer::{ScreenshotError, ScreenshotPixels, ScreenshotReadback};

/// Label for the forward terminal search bar.
const FORWARD_SEARCH_LABEL: &str = "Search: ";

/// Label for the backward terminal search bar.
const BACKWARD_SEARCH_LABEL: &str = "Backward Search: ";

/// The character used to shorten the visible text like uri preview or search regex.
const SHORTENER: char = '…';

/// Color which is used to highlight damaged rects when debugging.
const DAMAGE_RECT_COLOR: Rgb = Rgb::new(255, 0, 255);

/// A consecutive slice of prepared terminal cells painted either independently or as one shaped
/// ligature run.
#[derive(Clone, Debug, PartialEq, Eq)]
struct TerminalTextSpan {
    cells: Range<usize>,
    shaped_run: bool,
}

/// Logical text and terminal-grid metadata for one shaped row fragment.
struct TerminalShapingRun {
    text: String,
    styles: Vec<TerminalTextStyle>,
    cells: Vec<TerminalShapingCell>,
    origin_column: usize,
}

struct TerminalShapingCell {
    text: Range<usize>,
    width: usize,
    hidden: bool,
}

#[derive(Debug)]
/// A failure while creating or using this module's display resources.
pub enum Error {
    /// Window state or a window-operation failure.
    Window(window::Error),
    /// Rendering failed or produced a render-related event.
    Render(renderer::Error),
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Window(err) => err.source(),
            Error::Render(err) => err.source(),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Error::Window(err) => err.fmt(f),
            Error::Render(err) => err.fmt(f),
        }
    }
}

impl From<window::Error> for Error {
    fn from(val: window::Error) -> Self {
        Error::Window(val)
    }
}

impl From<renderer::Error> for Error {
    fn from(val: renderer::Error) -> Self {
        Error::Render(val)
    }
}

/// Terminal size info.
#[derive(Serialize, Deserialize, Debug, Copy, Clone, PartialEq, Eq)]
pub struct SizeInfo<T = f32> {
    width: T,
    height: T,
    cell_width: T,
    cell_height: T,
    padding_x: T,
    padding_y: T,
    screen_lines: usize,
    columns: usize,
}

impl From<SizeInfo<f32>> for SizeInfo<u32> {
    fn from(size_info: SizeInfo<f32>) -> Self {
        Self {
            width: size_info.width as u32,
            height: size_info.height as u32,
            cell_width: size_info.cell_width as u32,
            cell_height: size_info.cell_height as u32,
            padding_x: size_info.padding_x as u32,
            padding_y: size_info.padding_y as u32,
            screen_lines: size_info.screen_lines,
            columns: size_info.columns,
        }
    }
}

impl From<SizeInfo<f32>> for WindowSize {
    fn from(size_info: SizeInfo<f32>) -> Self {
        Self {
            num_cols: size_info.columns() as u16,
            num_lines: size_info.screen_lines() as u16,
            cell_width: size_info.cell_width() as u16,
            cell_height: size_info.cell_height() as u16,
        }
    }
}

impl<T: Clone + Copy> SizeInfo<T> {
    #[inline]
    /// Return the width in this geometry's coordinate system.
    pub fn width(&self) -> T {
        self.width
    }

    #[inline]
    /// Return the height in this geometry's coordinate system.
    pub fn height(&self) -> T {
        self.height
    }

    #[inline]
    /// Return one cell's physical-pixel width.
    pub fn cell_width(&self) -> T {
        self.cell_width
    }

    #[inline]
    /// Return one cell's physical-pixel height.
    pub fn cell_height(&self) -> T {
        self.cell_height
    }

    #[inline]
    /// Return horizontal physical-pixel padding.
    pub fn padding_x(&self) -> T {
        self.padding_x
    }

    #[inline]
    /// Return vertical physical-pixel padding.
    pub fn padding_y(&self) -> T {
        self.padding_y
    }
}

impl SizeInfo<f32> {
    /// Compute terminal geometry from window, cell, and padding dimensions.
    pub fn new(
        width: f32,
        height: f32,
        cell_width: f32,
        cell_height: f32,
        mut padding_x: f32,
        mut padding_y: f32,
        dynamic_padding: bool,
    ) -> SizeInfo {
        if dynamic_padding {
            padding_x = Self::dynamic_padding(padding_x.floor(), width, cell_width);
            padding_y = Self::dynamic_padding(padding_y.floor(), height, cell_height);
        }

        let lines = (height - 2. * padding_y) / cell_height;
        let screen_lines = cmp::max(lines as usize, MIN_SCREEN_LINES);

        let columns = (width - 2. * padding_x) / cell_width;
        let columns = cmp::max(columns as usize, MIN_COLUMNS);

        SizeInfo {
            width,
            height,
            cell_width,
            cell_height,
            padding_x: padding_x.floor(),
            padding_y: padding_y.floor(),
            screen_lines,
            columns,
        }
    }

    #[inline]
    /// Reserve viewport lines for UI while preserving the minimum terminal height.
    pub fn reserve_lines(&mut self, count: usize) {
        self.screen_lines = cmp::max(self.screen_lines.saturating_sub(count), MIN_SCREEN_LINES);
    }

    #[inline]
    /// Whether physical-pixel coordinates fall inside terminal text bounds.
    pub fn contains_point(&self, x: usize, y: usize) -> bool {
        x <= (self.padding_x + self.columns as f32 * self.cell_width) as usize
            && x > self.padding_x as usize
            && y <= (self.padding_y + self.screen_lines as f32 * self.cell_height) as usize
            && y > self.padding_y as usize
    }

    #[inline]
    fn dynamic_padding(padding: f32, dimension: f32, cell_dimension: f32) -> f32 {
        padding + ((dimension - 2. * padding) % cell_dimension) / 2.
    }
}

impl TermDimensions for SizeInfo {
    #[inline]
    fn columns(&self) -> usize {
        self.columns
    }

    #[inline]
    fn screen_lines(&self) -> usize {
        self.screen_lines
    }

    #[inline]
    fn total_lines(&self) -> usize {
        self.screen_lines()
    }

    #[inline]
    fn cell_pixels(&self) -> Option<(u16, u16)> {
        Some((self.cell_width() as u16, self.cell_height() as u16))
    }
}

#[derive(Default, Clone, Debug, PartialEq, Eq)]
/// Pending changes to terminal layout and text rendering.
pub struct DisplayUpdate {
    /// Whether this state requires a display update.
    pub dirty: bool,
    dimensions: Option<PhysicalSize<u32>>,
    font: Option<Font>,
}

impl DisplayUpdate {
    /// Return the pending or configured window dimensions, when explicitly set.
    pub fn dimensions(&self) -> Option<PhysicalSize<u32>> {
        self.dimensions
    }

    /// Borrow the pending font change, if any.
    pub fn font(&self) -> Option<&Font> {
        self.font.as_ref()
    }

    /// Queue a display geometry update.
    pub fn set_dimensions(&mut self, dimensions: PhysicalSize<u32>) {
        self.dimensions = Some(dimensions);
        self.dirty = true;
    }

    /// Queue a display font update.
    pub fn set_font(&mut self, font: Font) {
        self.font = Some(font);
        self.dirty = true;
    }

    /// Mark cursor appearance as needing an update.
    pub fn set_cursor_dirty(&mut self) {
        self.dirty = true;
    }
}

/// Window rendering resources and the state needed to compose terminal frames.
pub struct Display {
    /// Native or embedded window resources.
    pub window: Window,
    /// Terminal grid geometry and physical-pixel dimensions.
    pub size_info: SizeInfo,
    /// The cursor a pane overlay asks for, ranked below Vivido's own chrome and above the
    /// terminal's. Refreshed from the service on every update.
    overlay_cursor: Option<CursorIcon>,
    /// The hint currently highlighted by pointer or keyboard input.
    pub highlighted_hint: Option<HintMatch>,
    highlighted_hint_age: usize,
    /// Whether terminal cursor rendering is suppressed.
    pub cursor_hidden: bool,
    /// Current visual-bell animation.
    pub visual_bell: VisualBell,
    /// Scrollbar interaction and presentation state.
    pub scrollbar: ScrollbarState,
    /// OSC 9;4 progress reported by the terminal's programs.
    pub progress: ProgressBar,
    /// The progress visual the cached scene shows.
    drawn_progress: Option<ProgressVisual>,
    /// Resolved terminal palette.
    pub colors: List,
    /// Active keyboard hint selection state.
    pub hint_state: HintState,
    /// The command palette while it is open.
    command_palette: Option<CommandPalette>,
    /// The clipboard request waiting for the user's answer, drawn above the palette.
    clipboard_prompt: Option<ClipboardPrompt>,
    /// Changes awaiting display layout processing.
    pub pending_update: DisplayUpdate,
    /// Changes awaiting native renderer processing.
    pub pending_renderer_update: Option<RendererUpdate>,
    /// Input-method editor state.
    pub ime: Ime,
    /// Frame pacing state.
    pub frame_timer: FrameTimer,
    /// Regions that need repainting.
    pub damage_tracker: DamageTracker,
    /// Current terminal font size.
    pub font_size: FontSize,

    hint_mouse_point: Option<Point>,
    scene_renderer: SceneRenderer,
    /// Kept so a renderer rebuilt after GPU device loss can be re-attached to the same scene.
    vivid_scene: Option<crate::vivid::scene::SharedScene>,
    renderer_unavailable: bool,
    #[cfg(all(feature = "gpu-sharing", target_os = "linux"))]
    renderer_generation: u64,
    renderer_retry_delay: Duration,
    cached_scene: Option<Scene>,
    cached_microphone_label: String,
    cached_media_generation: u64,
    cached_base_color: Color,
    vivid_frame_requested: bool,
    /// Kitty graphics placements of the frame being drawn, in window pixels.
    kitty_frame: kitty::KittyFrame,
    text_scene_builds: u64,
    cached_scene_frames: u64,
    #[cfg(feature = "perf")]
    perf_last_frame: Option<Instant>,
    snapshot_cells: content::SnapshotCells,
    text_blink: TextBlink,
    text_system: TextSystem,
    meter: Meter,
}

const INITIAL_RENDERER_RETRY: Duration = Duration::from_millis(100);
const MAX_RENDERER_RETRY: Duration = Duration::from_secs(5);

impl Display {
    #[cfg(all(feature = "test-util", target_os = "macos"))]
    pub(crate) fn take_overlay_stream_input_for_check(&self) -> Option<u64> {
        self.scene_renderer.take_overlay_stream_input_for_check()
    }

    #[cfg(all(feature = "test-util", target_os = "macos"))]
    pub(crate) fn overlay_stream_for_check(&self) -> serde_json::Value {
        self.scene_renderer.overlay_stream_for_check()
    }

    pub(crate) fn needs_overlay_frame(&self) -> bool {
        self.scene_renderer.needs_overlay_frame()
    }

    pub(crate) fn mark_vivid_frame(&mut self) {
        self.vivid_frame_requested = true;
    }

    pub(crate) fn optimization_metrics(
        &self,
    ) -> (u64, u64, media::SourceUploadMetrics, overlay::OverlayRenderMetrics) {
        (
            self.text_scene_builds,
            self.cached_scene_frames,
            self.scene_renderer.media_metrics(),
            self.scene_renderer.overlay_metrics(),
        )
    }

    fn invalidate_cached_scene(&mut self) {
        self.cached_scene = None;
        self.vivid_frame_requested = false;
        self.scrollbar.record_drawn(None);
        self.drawn_progress = None;
    }

    /// Replace the presented Vivid scene and invalidate cached rendering.
    pub fn set_vivid_scene(&mut self, scene: crate::vivid::scene::SharedScene) {
        self.invalidate_cached_scene();
        self.vivid_scene = Some(scene.clone());
        self.scene_renderer.set_vivid_scene(scene);
    }

    /// Borrow the current embedded frame, when available.
    pub fn embedded_frame(&self) -> Option<EmbeddedFrame<'_>> {
        (!self.renderer_unavailable && self.display_window_is_embedded())
            .then(|| self.scene_renderer.embedded_frame())
            .flatten()
    }

    fn display_window_is_embedded(&self) -> bool {
        self.window.is_embedded()
    }

    /// Whether the renderer holds a frame a screenshot could read.
    #[cfg(any(unix, windows))]
    pub fn has_rendered_frame(&self) -> bool {
        !self.renderer_unavailable && self.scene_renderer.has_rendered_frame()
    }

    #[cfg(any(unix, windows))]
    /// Begin asynchronous readback of the most recently rendered frame.
    ///
    /// # Errors
    ///
    /// Returns an error when no readable frame exists or GPU readback cannot start.
    pub fn begin_screenshot(&self) -> Result<ScreenshotReadback, ScreenshotError> {
        if self.renderer_unavailable {
            return Err(ScreenshotError::NoPresentedFrame);
        }
        self.scene_renderer.begin_screenshot()
    }

    /// Exports an immutable GPU frame without mapping its pixels to CPU memory.
    ///
    /// # Errors
    /// Returns an error for unavailable rendering, pool capacity or GPU failure.
    #[cfg(all(feature = "gpu-sharing", target_os = "macos"))]
    pub fn shared_frame(
        &self,
        pool: &vivid_sdk::gpu_share::Pool,
    ) -> Result<std::sync::Arc<vivid_sdk::gpu_share::Frame>, ScreenshotError> {
        if self.renderer_unavailable {
            return Err(ScreenshotError::NoPresentedFrame);
        }
        self.scene_renderer.shared_frame(pool)
    }

    /// Destroys the renderer's logical device for native recovery checks.
    ///
    /// Available to the macOS and Linux GPU-sharing test harnesses and Linux Wayland unit tests.
    /// Returns whether real WGPU loss notification was observed within five seconds.
    /// Call on the native worker; this does not simulate physical GPU removal.
    #[cfg(any(
        all(
            feature = "test-util",
            feature = "gpu-sharing",
            any(target_os = "macos", target_os = "linux")
        ),
        all(test, target_os = "linux", feature = "wayland")
    ))]
    pub fn destroy_gpu_device_for_test(&self) -> bool {
        self.scene_renderer.destroy_gpu_device_for_test()
    }

    /// Sends `held` a handle that keeps the next shared frame's GPU copy from completing.
    #[cfg(all(feature = "test-util", feature = "gpu-sharing", target_os = "linux"))]
    pub fn hold_next_gpu_export_for_test(
        &self,
        held: std::sync::mpsc::SyncSender<renderer::HeldExport>,
    ) {
        self.scene_renderer.hold_next_export_for_test(held);
    }

    /// Identifies the current rendering generation within this terminal's lifetime.
    /// Returns `None` while its device is lost or the backing renderer is unavailable.
    #[cfg(all(feature = "gpu-sharing", target_os = "linux"))]
    pub fn gpu_renderer_generation(&self) -> Option<u64> {
        (!self.renderer_unavailable && !self.scene_renderer.gpu_failed())
            .then_some(self.renderer_generation)
    }

    /// Exports the last rendered terminal frame to a same-adapter Linux Vulkan host.
    ///
    /// A saturated pool yields `None`. Revoke the pool when its terminal generation changes.
    /// `finished` runs once on another thread when a returned frame can be imported or was
    /// cancelled, so an importer need not poll for the producer's fence.
    ///
    /// # Errors
    /// Returns an error when the frame is unavailable or native sharing fails.
    #[cfg(all(feature = "gpu-sharing", target_os = "linux"))]
    pub fn begin_linux_shared_frame(
        &self,
        pool: &vivid_sdk::gpu_share::dmabuf::Pool,
        finished: impl FnOnce() + Send + 'static,
    ) -> Result<
        Option<(vivid_sdk::gpu_share::dmabuf::FrameKey, vivid_sdk::gpu_share::dmabuf::Pending)>,
        ScreenshotError,
    > {
        if self.renderer_unavailable {
            return Err(ScreenshotError::NoPresentedFrame);
        }
        self.scene_renderer.begin_linux_shared_frame(pool, finished)
    }

    /// Starts a private, same-adapter DX12 export from the last rendered terminal frame.
    ///
    /// A saturated pool yields `None`. The host can use `begin_screenshot` if the
    /// adapter or renderer lacks sharing support. Invalidate the pool when its
    /// owner, geometry, visibility or backing renderer changes.
    ///
    /// # Errors
    /// Returns an error for an unavailable renderer or failed native export.
    #[cfg(all(feature = "gpu-sharing", windows))]
    pub fn begin_windows_shared_frame(
        &self,
        pool: &vivid_sdk::gpu_share::Dx12FramePool,
    ) -> Result<Option<vivid_sdk::gpu_share::Dx12PendingFrame>, ScreenshotError> {
        if self.renderer_unavailable {
            return Err(ScreenshotError::NoPresentedFrame);
        }
        self.scene_renderer.begin_windows_shared_frame(pool)
    }

    /// Starts a GPU export without waiting for completion.
    ///
    /// Returns `None` while producer or aggregate capacity is full.
    ///
    /// # Errors
    /// Returns an error for unavailable rendering or GPU failure.
    #[cfg(all(feature = "gpu-sharing", target_os = "macos"))]
    pub fn begin_shared_frame(
        &self,
        pool: &vivid_sdk::gpu_share::Pool,
    ) -> Result<Option<renderer::SharedFrame>, ScreenshotError> {
        if self.renderer_unavailable {
            return Err(ScreenshotError::NoPresentedFrame);
        }
        self.scene_renderer.begin_shared_frame(pool)
    }

    /// Polls a GPU export while preserving the native event pump.
    ///
    /// # Errors
    /// Returns an error for unavailable rendering or a failed/expired export.
    #[cfg(all(feature = "gpu-sharing", target_os = "macos"))]
    pub fn poll_shared_frame(
        &self,
        pending: &mut renderer::SharedFrame,
    ) -> Result<Option<std::sync::Arc<vivid_sdk::gpu_share::Frame>>, ScreenshotError> {
        if self.renderer_unavailable {
            return Err(ScreenshotError::NoPresentedFrame);
        }
        self.scene_renderer.poll_shared_frame(pending)
    }

    #[cfg(any(unix, windows))]
    /// Poll GPU readback and return pixels once the capture completes.
    ///
    /// # Errors
    ///
    /// Returns an error if GPU mapping fails or the captured frame is no longer valid.
    pub fn poll_screenshot(
        &self,
        readback: &ScreenshotReadback,
    ) -> Result<Option<ScreenshotPixels>, ScreenshotError> {
        self.scene_renderer.poll_screenshot(readback)
    }

    #[cfg(any(unix, windows))]
    /// Whether these physical dimensions fit the current graphics-device limits.
    pub fn supports_render_size(&self, width: u32, height: u32) -> bool {
        self.scene_renderer.clamp_render_size(PhysicalSize::new(width, height))
            == PhysicalSize::new(width, height)
    }

    /// Build the renderer for an initially hidden `window`.
    ///
    /// # Errors
    ///
    /// Returns an error if font, renderer, or display initialization fails.
    pub fn new(window: Window, config: &UiConfig) -> Result<Display, Error> {
        #[cfg(target_os = "macos")]
        let mut window = window;
        let scale_factor = window.scale_factor as f32;
        let font_size = config.font.size().scale(scale_factor);
        let font = config.font.clone().with_size(font_size);
        let text_system = TextSystem::new(font);
        let metrics = text_system.metrics();

        let mut viewport_size = window.inner_size();
        if let Some(dimensions) = config.window.dimensions() {
            viewport_size = window_size(
                config,
                dimensions,
                metrics.cell_width,
                metrics.cell_height,
                scale_factor,
            );
            window.request_inner_size(viewport_size);
        }

        let mut scene_renderer = SceneRenderer::new(
            window.render_source(),
            viewport_size,
            config.window_opacity() < 1.0,
        )?;
        let viewport_size = scene_renderer.clamp_render_size(viewport_size);
        // Seed native and embedded panes before mapping them. Waiting for a redraw exposes
        // an empty transparent surface while the PTY and host topology are being initialized.
        let background = config.colors.primary.background;
        #[cfg(target_os = "macos")]
        window.set_titlebar_appearance(background, config.window_opacity(), config.window.theme());
        window.pre_present_notify();
        if scene_renderer.render(
            &Scene::new(),
            Color::from_rgba8(
                background.r,
                background.g,
                background.b,
                (config.window_opacity() * 255.) as u8,
            ),
        )? {
            window.did_present();
        }
        let size_info = scaled_size_info(
            viewport_size,
            metrics.cell_width,
            metrics.cell_height,
            config.window.padding(1.0),
            scale_factor,
            config.window.dynamic_padding && config.window.dimensions().is_none(),
        );

        info!("Cell size: {} x {}", metrics.cell_width, metrics.cell_height);
        info!("Padding: {} x {}", size_info.padding_x(), size_info.padding_y());
        info!("Width: {}, Height: {}", size_info.width(), size_info.height());

        #[cfg(target_os = "macos")]
        window.set_has_shadow(config.window_opacity() >= 1.0);

        if config.window.resize_increments {
            window
                .set_resize_increments(PhysicalSize::new(metrics.cell_width, metrics.cell_height));
        }

        let hint_state = HintState::new(config.hints.alphabet());
        let mut damage_tracker = DamageTracker::new(size_info.screen_lines(), size_info.columns());
        damage_tracker.debug = config.debug.highlight_damage;

        Ok(Self {
            overlay_cursor: None,
            window,
            size_info,
            highlighted_hint: Default::default(),
            highlighted_hint_age: Default::default(),
            cursor_hidden: Default::default(),
            visual_bell: VisualBell::from(&config.bell),
            scrollbar: ScrollbarState::new(),
            progress: ProgressBar::default(),
            drawn_progress: None,
            colors: List::from(&config.colors),
            hint_state,
            command_palette: None,
            clipboard_prompt: None,
            pending_update: Default::default(),
            pending_renderer_update: Default::default(),
            ime: Default::default(),
            frame_timer: FrameTimer::new(),
            damage_tracker,
            font_size,
            hint_mouse_point: Default::default(),
            scene_renderer,
            vivid_scene: None,
            renderer_unavailable: false,
            #[cfg(all(feature = "gpu-sharing", target_os = "linux"))]
            renderer_generation: 0,
            renderer_retry_delay: INITIAL_RENDERER_RETRY,
            cached_scene: None,
            cached_microphone_label: String::new(),
            cached_media_generation: 0,
            cached_base_color: Color::BLACK,
            vivid_frame_requested: false,
            kitty_frame: kitty::KittyFrame::default(),
            text_scene_builds: 0,
            cached_scene_frames: 0,
            #[cfg(feature = "perf")]
            perf_last_frame: None,
            snapshot_cells: content::SnapshotCells::default(),
            text_blink: TextBlink::default(),
            text_system,
            meter: Default::default(),
        })
    }

    /// Map the window after platform accessibility has been attached.
    pub fn map_window(&self, config: &UiConfig, tabbed: bool, no_activate: bool) {
        // The layout owner reveals native panes after placing them in their final rectangles.
        if self.window.is_hosted() {
            return;
        }
        #[cfg(windows)]
        let _ = (config, tabbed);

        #[cfg(target_os = "macos")]
        if no_activate {
            self.window.order_front_without_focus();
        } else {
            self.window.set_visible(true);
            self.window.focus_window();
        }

        #[cfg(not(target_os = "macos"))]
        {
            let _ = no_activate;
            self.window.set_visible(true);
        }

        #[allow(
            clippy::single_match,
            reason = "platform-specific branches share this match with additional arms on other targets"
        )]
        #[cfg(not(windows))]
        if !tabbed {
            match config.window.startup_mode {
                #[cfg(target_os = "macos")]
                StartupMode::SimpleFullscreen => self.window.set_simple_fullscreen(true),
                StartupMode::Maximized => self.window.set_maximized(true),
                _ => (),
            }
        }
    }

    /// Apply pending display, terminal geometry, and font changes.
    pub fn handle_update<T>(
        &mut self,
        terminal: &mut Term<T>,
        vivid_service: &VividService,
        pty_resize_handle: &mut dyn OnResize,
        message_buffer: &MessageBuffer,
        search_state: &mut SearchState,
        config: &UiConfig,
    ) where
        T: EventListener,
    {
        // The environment a producer sees is the same facts this window already has: read them
        // each update and let the host republish only when one actually changed.
        vivid_service
            .set_overlay_appearance(self.window.theme() == Some(winit::window::Theme::Dark));
        vivid_service.set_overlay_refresh_interval(self.window.refresh_millihertz());

        // A pane overlay's cursor can change from a pointer report or from a newly published
        // scene, so it is re-applied whenever it differs rather than only on input.
        let overlay_cursor = vivid_service.overlay_cursor();
        if overlay_cursor != self.overlay_cursor {
            self.overlay_cursor = overlay_cursor;
            let icon = resolve_mouse_cursor(
                None,
                overlay_cursor,
                false,
                terminal.mouse_cursor_icon(),
                terminal.mode().intersects(TermMode::MOUSE_MODE),
            );
            self.window.set_mouse_cursor(icon);
        }
        let pending_update = std::mem::take(&mut self.pending_update);
        let mut metrics = self.text_system.metrics();

        if let Some(font) = pending_update.font().cloned() {
            self.invalidate_cached_scene();
            self.text_system.update_font(font);
            metrics = self.text_system.metrics();
            self.damage_tracker.frame().mark_fully_damaged();
        }

        let (mut width, mut height) = (self.size_info.width(), self.size_info.height());
        if let Some(dimensions) = pending_update.dimensions() {
            let dimensions = self.scene_renderer.clamp_render_size(dimensions);
            width = dimensions.width as f32;
            height = dimensions.height as f32;
        }

        let mut new_size = scaled_size_info(
            PhysicalSize::new(width as u32, height as u32),
            metrics.cell_width,
            metrics.cell_height,
            config.window.padding(1.0),
            self.window.scale_factor as f32,
            config.window.dynamic_padding,
        );

        let search_active = search_state.history_index.is_some();
        let message_bar_lines = message_buffer.message().map_or(0, |m| m.text(&new_size).len());
        let search_lines = usize::from(search_active);
        new_size.reserve_lines(message_bar_lines + search_lines);

        if config.window.resize_increments {
            self.window
                .set_resize_increments(PhysicalSize::new(metrics.cell_width, metrics.cell_height));
        }

        if self.size_info.screen_lines() != new_size.screen_lines
            || self.size_info.columns() != new_size.columns()
        {
            pty_resize_handle.on_resize(new_size.into());
            vivid_service.resize_terminal(terminal, new_size);
            self.damage_tracker.resize(new_size.screen_lines(), new_size.columns());
        }

        let text_area = |size: &SizeInfo| {
            let cell = (size.cell_width() as u32, size.cell_height() as u32);
            (size.screen_lines(), size.columns(), cell)
        };
        if text_area(&self.size_info) != text_area(&new_size) {
            terminal.report_resize();
        }

        if new_size != self.size_info {
            self.invalidate_cached_scene();
            let renderer_update = self.pending_renderer_update.get_or_insert(Default::default());
            renderer_update.resize = true;
            search_state.clear_focused_match();
        }

        self.size_info = new_size;
    }

    /// Apply queued native renderer changes.
    pub fn process_renderer_update(&mut self) {
        let renderer_update = match self.pending_renderer_update.take() {
            Some(update) => update,
            None => return,
        };

        if renderer_update.resize {
            self.invalidate_cached_scene();
            self.scene_renderer.resize(PhysicalSize::new(
                self.size_info.width() as u32,
                self.size_info.height() as u32,
            ));
        }

        info!("Padding: {} x {}", self.size_info.padding_x(), self.size_info.padding_y());
        info!("Width: {}, Height: {}", self.size_info.width(), self.size_info.height());
    }

    /// Compose and present one terminal frame.
    ///
    /// # Panics
    ///
    /// Panics if internal scene-cache invariants are violated.
    pub fn draw<T: EventListener>(
        &mut self,
        mut terminal: MutexGuard<'_, Term<T>>,
        scheduler: &mut Scheduler,
        message_buffer: &MessageBuffer,
        config: &UiConfig,
        search_state: &mut SearchState,
    ) -> bool {
        #[cfg(feature = "perf")]
        let _frame = crate::performance::Timer::new(&crate::performance::FRAME);
        #[cfg(feature = "perf")]
        let snapshot_time = crate::performance::Timer::new(&crate::performance::SNAPSHOT);
        if self.renderer_unavailable {
            return false;
        }
        // A hidden window gives its swapchain back; take it again before anything is painted, so
        // the order the platform reports occlusion in cannot leave a frame aimed at a 1x1 surface.
        self.scene_renderer.restore_after_hidden();
        match terminal.damage() {
            TermDamage::Full => self.damage_tracker.frame().mark_fully_damaged(),
            TermDamage::Partial(damaged_lines) => {
                for damage in damaged_lines {
                    self.damage_tracker.frame().damage_line(damage);
                }
            },
        }
        terminal.reset_damage();

        let size_info = self.size_info;
        let early_display_offset = terminal.grid().display_offset();
        let scrollbar_history = terminal.grid().history_size();
        let scrollbar_model = ScrollbarModel {
            applicable: config.scrolling.scrollbar
                && !terminal.mode().contains(TermMode::ALT_SCREEN)
                && scrollbar_history > 0,
            display_offset: early_display_offset,
            history: scrollbar_history,
            screen_lines: terminal.grid().screen_lines(),
        };
        // Sampled here rather than from any one scroll call site so every display-offset
        // change — wheel, keyboard, search jumps — wakes the scrollbar.
        self.scrollbar.observe(Instant::now(), scrollbar_model);
        let scrollbar_scale = self.window.scale_factor as f32;
        let scrollbar_visual =
            self.scrollbar.visual_at(Instant::now(), &size_info, scrollbar_scale);
        let progress_visual = self.progress.visual_at(Instant::now());
        // An image can change with no text changing at all, a frame of an animation drawn in
        // place being the usual case. Like a Vivid frame, that makes the cached text scene
        // eligible for reuse below when nothing else changed either.
        let grid_changed = !self.damage_tracker.frame().is_empty();
        let kitty_changed =
            self.kitty_frame.update(&terminal, &size_info, early_display_offset, grid_changed);
        let screen_cells = terminal.grid().screen_lines() * terminal.grid().columns();
        let cursor_point = terminal.grid().cursor.point;
        let total_lines = terminal.grid().total_lines();
        let app_cursor_icon = terminal.mouse_cursor_icon();
        let mouse_reporting = terminal.mode().intersects(TermMode::MOUSE_MODE);
        #[cfg(all(target_os = "macos", feature = "test-util"))]
        let marker = animation_profile::sample(&terminal);
        #[cfg(all(windows, feature = "test-util"))]
        let marker = windows_profile::sample(&terminal);
        let snapshot = content::Snapshot::capture(
            &terminal,
            &mut self.snapshot_cells,
            grid_changed,
            search_state,
            &mut self.hint_state,
        );
        drop(terminal);
        #[cfg(feature = "perf")]
        drop(snapshot_time);
        self.update_text_blink(snapshot.blink, scheduler);
        let prepared_media =
            self.scene_renderer.prepare_media(&size_info, early_display_offset, &self.kitty_frame);
        let media_generation = prepared_media.as_ref().map_or(0, |media| media.image_generation);
        let _media_changed = prepared_media.as_ref().is_some_and(|media| media.changed);
        let mic_label =
            self.vivid_scene.as_ref().map(|s| s.microphone().label()).unwrap_or_default();
        let can_reuse_scene = mic_label == self.cached_microphone_label
            && (self.vivid_frame_requested || kitty_changed || self.scene_renderer.needs_overlay_frame())
            && self.cached_scene.is_some()
            && self.cached_media_generation == media_generation
            && self.damage_tracker.frame().is_empty()
            && self.visual_bell.intensity() == 0.
            && !self.hint_state.active()
            && search_state.regex().is_none()
            && self.command_palette.is_none()
            && self.clipboard_prompt.is_none()
            && !self.damage_tracker.debug
            // The cached scene must show exactly the scrollbar visual this frame would.
            && self.scrollbar.drawn_visual() == scrollbar_visual
            && self.drawn_progress == progress_visual;
        if can_reuse_scene {
            self.cached_scene_frames = self.cached_scene_frames.saturating_add(1);
            self.window.pre_present_notify();
            let result = {
                let scene = self.cached_scene.as_ref().expect("cached scene checked above");
                self.scene_renderer.render(scene, self.cached_base_color)
            };
            let presented = match result {
                Ok(presented) => {
                    self.renderer_retry_delay = INITIAL_RENDERER_RETRY;
                    presented
                },
                Err(error) => {
                    self.recover_from_render_error(&error, config, scheduler);
                    false
                },
            };
            if presented {
                #[cfg(feature = "perf")]
                crate::performance::presented(&mut self.perf_last_frame);
                #[cfg(all(target_os = "macos", feature = "test-util"))]
                animation_profile::submitted(marker);
                #[cfg(all(windows, feature = "test-util"))]
                windows_profile::submitted(marker, &size_info, &self.scene_renderer);
                self.window.did_present();
            }
            self.vivid_frame_requested = false;
            self.request_frame(scheduler);
            self.damage_tracker.swap_damage();
            return presented;
        }

        let mut content = RenderableContent::from_snapshot(config, self, snapshot, search_state);
        let mut grid_cells = Vec::with_capacity(screen_cells);
        for cell in &mut content {
            grid_cells.push(cell);
        }

        let selection_range = content.selection_range();
        let foreground_color = content.color(NamedColor::Foreground as usize);
        let background_color = content.color(NamedColor::Background as usize);
        let display_offset = content.display_offset();
        let cursor = content.cursor();

        let metrics = self.text_system.metrics();

        self.validate_hint_highlights(display_offset, app_cursor_icon, mouse_reporting);

        let requires_full_damage = self.visual_bell.intensity() != 0.
            || self.hint_state.active()
            || search_state.regex().is_some()
            || self.command_palette.is_some()
            || self.clipboard_prompt.is_some();
        if requires_full_damage {
            self.damage_tracker.frame().mark_fully_damaged();
            self.damage_tracker.next_frame().mark_fully_damaged();
        }

        self.damage_tracker.damage_selection(selection_range, display_offset);

        let mut lines = RenderLines::new();
        let has_highlighted_hint = self.highlighted_hint.is_some();
        let highlighted_hint = self.highlighted_hint.clone();

        for cell in &mut grid_cells {
            if has_highlighted_hint {
                let point = term::viewport_to_point(display_offset, cell.point);
                let hyperlink = cell.extra.as_ref().and_then(|extra| extra.hyperlink.as_ref());
                let should_highlight = |hint: &Option<HintMatch>| {
                    hint.as_ref().is_some_and(|hint| hint.should_highlight(point, hyperlink))
                };
                if should_highlight(&highlighted_hint) {
                    self.damage_tracker.frame().damage_point(cell.point);
                    cell.flags.insert(Flags::UNDERLINE);
                }
            }

            lines.update(cell);
        }
        let prepared_cells = grid_cells;

        let mut scene = Scene::new();
        self.text_scene_builds = self.text_scene_builds.saturating_add(1);

        let render_start = Instant::now();
        {
            let text_system = &mut self.text_system;

            if let Some(image) = prepared_media.as_ref().and_then(|media| media.layers[0].as_ref())
            {
                scene.draw_image(image, Affine::IDENTITY);
            }
            for cell in &prepared_cells {
                Self::paint_cell_background(&mut scene, cell, size_info);
            }

            if let Some(image) = prepared_media.as_ref().and_then(|media| media.layers[1].as_ref())
            {
                scene.draw_image(image, Affine::IDENTITY);
            }

            for span in
                terminal_text_spans(&prepared_cells, cursor.point(), text_system.ligatures())
            {
                if span.shaped_run {
                    Self::paint_terminal_run(
                        &mut scene,
                        text_system,
                        size_info,
                        &prepared_cells[span.cells],
                    );
                } else {
                    Self::paint_cell_text(
                        &mut scene,
                        text_system,
                        size_info,
                        &prepared_cells[span.cells.start],
                    );
                }
            }

            let mut rects = lines.rects(&metrics, &size_info);

            rects.extend(cursor.rects(&size_info, config.cursor.thickness()));
            paint_rects(&mut scene, std::mem::take(&mut rects));
            if let Some(image) = prepared_media.as_ref().and_then(|media| media.layers[2].as_ref())
            {
                scene.draw_image(image, Affine::IDENTITY);
            }

            // Host UI remains above application media, including the terminal search and IME UI.
            if let Some(image) = prepared_media.as_ref().and_then(|media| media.overlay.as_ref()) {
                scene.draw_image(image, Affine::IDENTITY);
            }
            if search_state.regex().is_some() {
                self.draw_line_indicator(&mut scene, config, total_lines, None, display_offset);
            }

            if let Some((intensity, ..)) = scrollbar_visual {
                self.draw_scrollbar(&mut scene, intensity, scrollbar_scale);
            }

            let visual_bell_intensity = self.visual_bell.intensity();
            if visual_bell_intensity != 0. {
                rects.push(RenderRect::new(
                    0.,
                    0.,
                    size_info.width(),
                    size_info.height(),
                    config.bell.color,
                    visual_bell_intensity as f32,
                ));
            }

            let ime_position = match search_state.regex() {
                Some(regex) => {
                    let search_label = match search_state.direction() {
                        Direction::Right => FORWARD_SEARCH_LABEL,
                        Direction::Left => BACKWARD_SEARCH_LABEL,
                    };
                    let search_text = Self::format_search(regex, search_label, size_info.columns());
                    self.draw_search(&mut scene, config, &search_text);

                    let line = size_info.screen_lines();
                    let column = Column(search_text.chars().count() - 1);
                    if self.ime.preedit().is_none() {
                        let fg = config.colors.footer_bar_foreground();
                        let shape = CursorShape::Underline;
                        let cursor_width = std::num::NonZeroU32::new(1).unwrap();
                        let cursor = RenderableCursor::new(
                            Point::new(line, column),
                            shape,
                            fg,
                            cursor_width,
                        );
                        rects.extend(cursor.rects(&size_info, config.cursor.thickness()));
                    }

                    Some(Point::new(line, column))
                },
                None => {
                    let num_lines = self.size_info.screen_lines();
                    term::point_to_viewport(display_offset, cursor_point)
                        .filter(|point| point.line < num_lines)
                },
            };

            if self.ime.is_enabled()
                && let Some(point) = ime_position
            {
                let (fg, bg) = if search_state.regex().is_some() {
                    (config.colors.footer_bar_foreground(), config.colors.footer_bar_background())
                } else {
                    (foreground_color, background_color)
                };
                self.draw_ime_preview(&mut scene, point, fg, bg, &mut rects, config);
            }

            if let Some(message) = message_buffer.message() {
                let search_offset = usize::from(search_state.regex().is_some());
                let text = message.text(&size_info);
                let start_line = size_info.screen_lines() + search_offset;
                let y = size_info.cell_height().mul_add(start_line as f32, size_info.padding_y());
                let bg = match message.ty() {
                    MessageType::Info => config.colors.normal.blue,
                    MessageType::Error => config.colors.normal.red,
                    MessageType::Warning => config.colors.normal.yellow,
                };
                let x = 0;
                let width = size_info.width() as i32;
                let height = (size_info.height() - y) as i32;
                let message_bar_rect =
                    RenderRect::new(x as f32, y, width as f32, height as f32, bg, 1.);
                rects.push(message_bar_rect);

                self.damage_tracker
                    .frame()
                    .add_viewport_rect(&size_info, x, y as i32, width, height);

                paint_rects(&mut scene, rects);

                let fg = config.colors.primary.background;
                for (i, message_text) in text.iter().enumerate() {
                    let point = Point::new(start_line + i, Column(0));
                    self.paint_string_cells(&mut scene, point, fg, bg, message_text);
                }
            } else {
                paint_rects(&mut scene, rects);
            }

            if !mic_label.is_empty() {
                let label: String = mic_label.chars().take(size_info.columns()).collect();
                self.paint_string_cells(
                    &mut scene,
                    Point::new(0, Column(0)),
                    config.colors.primary.background,
                    config.colors.normal.red,
                    &label,
                );
                self.damage_tracker.frame().mark_fully_damaged();
            }
            if let Some(visual) = progress_visual {
                self.draw_progress(&mut scene, config, visual);
            }
            // The palette is modal, so it draws above every other piece of host UI, and a
            // clipboard prompt, which also takes the keys from the palette, above that.
            self.draw_command_palette(&mut scene, config);
            self.draw_clipboard_prompt(&mut scene, config);
            self.draw_render_timer(&mut scene, config);

            if has_highlighted_hint {
                self.draw_hyperlink_preview(&mut scene, config, Some(cursor_point), display_offset);
            }

            if self.damage_tracker.debug {
                let mut rects = Vec::new();
                self.highlight_damage(&mut rects);
                for rect in rects {
                    paint_rect(&mut scene, &rect);
                }
            }
        }
        self.meter.record(render_start.elapsed());

        // Follow the terminal background, which programs can repaint through OSC 11, so the title
        // bar keeps showing the same color, opacity, and blurred backdrop as the window below it.
        #[cfg(target_os = "macos")]
        self.window.set_titlebar_appearance(
            background_color,
            config.window_opacity(),
            config.window.theme(),
        );

        self.window.pre_present_notify();

        let base_color = Color::from_rgba8(
            background_color.r,
            background_color.g,
            background_color.b,
            (config.window_opacity() * 255.) as u8,
        );
        let (presented, cacheable) = match self.scene_renderer.render(&scene, base_color) {
            Ok(presented) => {
                self.renderer_retry_delay = INITIAL_RENDERER_RETRY;
                (presented, true)
            },
            Err(error) => {
                // The GPU went away. Rebuild and let the next frame paint rather than taking the
                // terminal down: the grid, the PTY, and every Vivid session are all still intact,
                // and track textures re-upload from the scene's retained frames.
                self.recover_from_render_error(&error, config, scheduler);
                (false, false)
            },
        };
        if presented {
            #[cfg(feature = "perf")]
            crate::performance::presented(&mut self.perf_last_frame);
            #[cfg(all(target_os = "macos", feature = "test-util"))]
            animation_profile::submitted(marker);
            #[cfg(all(windows, feature = "test-util"))]
            windows_profile::submitted(marker, &size_info, &self.scene_renderer);
            self.window.did_present();
        }

        if cacheable {
            self.cached_scene = Some(scene);
            self.cached_microphone_label = mic_label;
            self.cached_media_generation = media_generation;
            self.cached_base_color = base_color;
            self.scrollbar.record_drawn(scrollbar_visual);
            self.drawn_progress = progress_visual;
        }
        self.vivid_frame_requested = false;

        self.request_frame(scheduler);
        self.damage_tracker.swap_damage();
        presented
    }

    /// Apply updated terminal appearance settings.
    pub fn update_config(&mut self, config: &UiConfig) {
        self.invalidate_cached_scene();
        self.damage_tracker.debug = config.debug.highlight_damage;
        self.visual_bell.update_config(&config.bell);
        if !config.scrolling.scrollbar {
            self.scrollbar.hide();
        }
        if !config.terminal.progress {
            self.progress.clear();
        }
        self.colors = List::from(&config.colors);
    }

    /// Recompute pointer and keyboard hint highlighting.
    pub fn update_highlighted_hints<T>(
        &mut self,
        term: &Term<T>,
        config: &UiConfig,
        mouse: &Mouse,
        modifiers: ModifiersState,
    ) -> bool {
        let mut dirty = false;

        if !self.window.mouse_visible()
            || !mouse.inside_text_area
            || !term.selection.as_ref().is_none_or(Selection::is_empty)
        {
            if self.highlighted_hint.take().is_some() {
                self.damage_tracker.frame().mark_fully_damaged();
                dirty = true;
            }
            return dirty;
        }

        let point = mouse.point(&self.size_info, term.grid().display_offset());
        let highlighted_hint = hint::highlighted_at(term, config, point, modifiers);

        if highlighted_hint.is_some() {
            dirty = self.hint_mouse_point.is_some_and(|p| p.line != point.line);
            self.hint_mouse_point = Some(point);
            self.window.set_mouse_cursor(CursorIcon::Pointer);
        } else if self.highlighted_hint.is_some() {
            self.hint_mouse_point = None;
            self.window.set_mouse_cursor(resolve_mouse_cursor(
                None,
                self.overlay_cursor,
                false,
                term.mouse_cursor_icon(),
                term.mode().intersects(TermMode::MOUSE_MODE),
            ));
        }

        let mouse_highlight_dirty = self.highlighted_hint != highlighted_hint;
        dirty |= mouse_highlight_dirty;
        self.highlighted_hint = highlighted_hint;
        self.highlighted_hint_age = 0;

        if mouse_highlight_dirty {
            self.damage_tracker.frame().mark_fully_damaged();
        }

        dirty
    }

    fn paint_cell_background(
        scene: &mut Scene,
        cell: &crate::display::content::RenderableCell,
        size: SizeInfo,
    ) {
        if cell.bg_alpha <= 0.0 {
            return;
        }

        let width_cells = if cell.flags.contains(Flags::WIDE_CHAR) { 2.0 } else { 1.0 };
        let rect = RenderRect::new(
            size.padding_x() + cell.point.column.0 as f32 * size.cell_width(),
            size.padding_y() + cell.point.line as f32 * size.cell_height(),
            size.cell_width() * width_cells,
            size.cell_height(),
            cell.bg,
            cell.bg_alpha,
        );
        paint_rect(scene, &rect);
    }

    fn update_text_blink(&mut self, visible: Flags, scheduler: &mut Scheduler) {
        let timer = TimerId::new(Topic::BlinkText, self.window.id());
        if visible.is_empty() && self.text_blink.started.is_none() {
            return;
        }

        let old_hidden = self.text_blink.hidden;
        let rates_changed = self.text_blink.visible != visible;
        let next = self.text_blink.update(visible, Instant::now());
        if old_hidden != self.text_blink.hidden {
            self.damage_tracker.frame().mark_fully_damaged();
        }
        if rates_changed {
            scheduler.unschedule(timer);
        }
        if let Some(delay) = next
            && !scheduler.scheduled(timer)
        {
            scheduler.schedule(
                Event::new(EventType::BlinkText, self.window.id()),
                delay,
                false,
                timer,
            );
        }
    }

    fn paint_cell_text(
        scene: &mut Scene,
        text_system: &mut TextSystem,
        size: SizeInfo,
        cell: &crate::display::content::RenderableCell,
    ) {
        if cell
            .extra
            .as_ref()
            .and_then(|extra| extra.zerowidth.as_ref())
            .is_some_and(|z| !z.is_empty())
        {
            Self::paint_terminal_run(scene, text_system, size, std::slice::from_ref(cell));
            return;
        }
        let Some(layout) = text_system.shape_cell(cell) else {
            return;
        };
        Self::paint_layout(
            scene,
            &layout,
            text_system.metrics(),
            size,
            cell.point.line,
            cell.point.column.0,
            cell.fg,
        );
    }

    fn paint_terminal_run(
        scene: &mut Scene,
        text_system: &mut TextSystem,
        size: SizeInfo,
        cells: &[RenderableCell],
    ) {
        let Some(first) = cells.first() else {
            return;
        };
        let run = terminal_shaping_run(cells);
        let layout =
            text_system.shape_terminal_run(&run.text, &run.styles, text_system.ligatures());
        Self::paint_terminal_run_layout(scene, &layout, &run, text_system, size, first.point.line);
    }

    fn paint_layout(
        scene: &mut Scene,
        layout: &parley::Layout<()>,
        metrics: TextMetrics,
        size: SizeInfo,
        line: usize,
        column: usize,
        fg: Rgb,
    ) {
        let transform = Affine::translate((
            (size.padding_x() + column as f32 * size.cell_width() + metrics.glyph_offset_x) as f64,
            (size.padding_y() + line as f32 * size.cell_height() + metrics.glyph_offset_y) as f64,
        ));
        let brush = vello::peniko::Brush::Solid(color_from_rgb(fg));

        for line in layout.lines() {
            for item in line.items() {
                let parley::layout::PositionedLayoutItem::GlyphRun(glyph_run) = item else {
                    continue;
                };

                let run = glyph_run.run();
                let font = run.font();
                let font_size = run.font_size();
                let mut x = glyph_run.offset();
                let y = glyph_run.baseline();

                scene
                    .draw_glyphs(font)
                    .brush(&brush)
                    .hint(false)
                    .transform(transform)
                    .font_size(font_size)
                    .normalized_coords(bytemuck::cast_slice(run.normalized_coords()))
                    .draw(
                        Fill::NonZero,
                        glyph_run.glyphs().map(|glyph| scene_glyph_from_layout(&mut x, y, glyph)),
                    );
            }
        }
    }

    /// Paint a multi-cell layout while anchoring every shaped cluster to its terminal column.
    ///
    /// Parley represents a ligature as one start cluster followed by continuation clusters. The
    /// start owns the combined glyph, while continuations must not paint it again. Resetting the
    /// horizontal origin for every other cluster prevents proportional fallback glyphs or rounding
    /// from shifting later terminal cells off the fixed grid.
    fn paint_terminal_run_layout(
        scene: &mut Scene,
        layout: &parley::Layout<Rgb>,
        source: &TerminalShapingRun,
        text: &mut TextSystem,
        size: SizeInfo,
        row: usize,
    ) {
        let metrics = text.metrics();
        let column = source.origin_column;
        let transform = Affine::translate((
            (size.padding_x() + column as f32 * size.cell_width() + metrics.glyph_offset_x) as f64,
            (size.padding_y() + row as f32 * size.cell_height() + metrics.glyph_offset_y) as f64,
        ));
        for line in layout.lines() {
            let baseline = line.metrics().baseline;
            let mut visual_column = 0;
            let mut isolated = std::collections::HashSet::new();
            for shaped_run in line.runs() {
                let mut pending_rtl_ligature_x = None;
                let mut fallback_marks = Vec::new();
                let mut glyphs_by_style = vec![Vec::new(); layout.styles().len()];
                for cluster in shaped_run.visual_clusters() {
                    let Some(cell) =
                        terminal_cell_for_byte(&source.cells, cluster.text_range().start)
                    else {
                        continue;
                    };
                    if isolated.contains(&cell.text.start) {
                        continue;
                    }
                    let cluster_x = visual_column as f32 * size.cell_width();
                    let column = visual_column;
                    visual_column += cell.width;

                    // Script itemization can split one grid cell into several runs.
                    // An isolated shape that recovers its complete grapheme owns
                    // this cell's single advance, including later run fragments.
                    let range = cluster.text_range();
                    if !cell.hidden
                        && range.end <= cell.text.end
                        && range != cell.text
                        && !cluster.is_ligature_continuation()
                        && !cluster.is_ligature_start()
                        && let Some(single) = source.isolated_emoji_marks(cell, column)
                    {
                        let layout =
                            text.shape_terminal_run(&single.text, &single.styles, text.ligatures());
                        if layout
                            .lines()
                            .flat_map(|l| l.runs())
                            .flat_map(|r| r.visual_clusters())
                            .map(|c| c.text_range())
                            .eq(std::iter::once(0..single.text.len()))
                        {
                            Self::paint_terminal_run_layout(
                                scene, &layout, &single, text, size, row,
                            );
                            isolated.insert(cell.text.start);
                            continue;
                        }
                    }

                    if cluster.is_ligature_continuation() {
                        pending_rtl_ligature_x.get_or_insert(cluster_x);
                        continue;
                    }
                    if cell.hidden {
                        pending_rtl_ligature_x = None;
                        continue;
                    }

                    let mut x = if shaped_run.is_rtl() {
                        pending_rtl_ligature_x.take().unwrap_or(cluster_x)
                    } else {
                        cluster_x
                    };
                    let style_index = usize::from(cluster.style_index());
                    // Repair only missing glyphs of one complete cell. Keep the base and
                    // all contextual glyphs produced by the original row shaper.
                    let range = cluster.text_range();
                    let mut repaired = false;
                    if range == cell.text && range.len() > 1 {
                        let missing = cluster.glyphs().filter(|g| g.id == 0).count();
                        if missing > 0 {
                            let flags = source.styles
                                [source.styles.partition_point(|s| s.range.end <= range.start)]
                            .flags;
                            if let Some(marks) = text.fallback_marks(
                                &source.text[range],
                                shaped_run.font(),
                                flags,
                                missing,
                            ) {
                                fallback_marks.push((
                                    marks,
                                    x,
                                    cell.width as f32 * size.cell_width(),
                                    style_index,
                                ));
                                repaired = true;
                            }
                        }
                    }
                    for glyph in cluster.glyphs().filter(|glyph| !repaired || glyph.id != 0) {
                        glyphs_by_style[style_index]
                            .push(scene_glyph_from_layout(&mut x, baseline, glyph));
                    }
                }

                for (style, glyphs) in layout.styles().iter().zip(glyphs_by_style) {
                    if glyphs.is_empty() {
                        continue;
                    }
                    let brush = vello::peniko::Brush::Solid(color_from_rgb(style.brush));
                    scene
                        .draw_glyphs(shaped_run.font())
                        .brush(&brush)
                        .hint(false)
                        .transform(transform)
                        .font_size(shaped_run.font_size())
                        .normalized_coords(bytemuck::cast_slice(shaped_run.normalized_coords()))
                        .draw(Fill::NonZero, glyphs.into_iter());
                }
                for (marks, x, width, style) in fallback_marks {
                    for mark in marks {
                        mark.paint(
                            scene,
                            transform,
                            x + width / 2.0,
                            baseline,
                            color_from_rgb(layout.styles()[style].brush),
                        );
                    }
                }
            }
        }
    }

    fn paint_string_cells(
        &mut self,
        scene: &mut Scene,
        point: Point<usize>,
        fg: Rgb,
        bg: Rgb,
        text: &str,
    ) {
        let text_width = text_cell_width(text);
        if text_width == 0 {
            return;
        }

        let size_info = self.size_info;
        let metrics = self.text_system.metrics();
        let mut column = point.column.0;
        let rect = RenderRect::new(
            size_info.padding_x() + column as f32 * size_info.cell_width(),
            size_info.padding_y() + point.line as f32 * size_info.cell_height(),
            size_info.cell_width() * text_width as f32,
            size_info.cell_height(),
            bg,
            1.0,
        );
        paint_rect(scene, &rect);

        for character in text.chars() {
            let width = char_cell_width(character);
            if !character.is_whitespace() {
                let layout = self.text_system.shape_character(character, false, false);
                Self::paint_layout(scene, &layout, metrics, size_info, point.line, column, fg);
            }

            column += width;
        }
    }

    fn draw_ime_preview(
        &mut self,
        scene: &mut Scene,
        point: Point<usize>,
        fg: Rgb,
        bg: Rgb,
        rects: &mut Vec<RenderRect>,
        config: &UiConfig,
    ) {
        let preedit = match self.ime.preedit().cloned() {
            Some(preedit) => preedit,
            None => {
                self.window.update_ime_position(point, &self.size_info);
                return;
            },
        };

        let num_cols = self.size_info.columns();
        let visible_text: String = match (preedit.cursor_byte_offset, preedit.cursor_end_offset) {
            (Some(byte_offset), Some(end_offset)) if end_offset.0 > num_cols => StrShortener::new(
                &preedit.text[byte_offset.0..],
                num_cols,
                ShortenDirection::Right,
                Some(SHORTENER),
            ),
            _ => {
                StrShortener::new(&preedit.text, num_cols, ShortenDirection::Left, Some(SHORTENER))
            },
        }
        .collect();

        let visible_len = text_cell_width(&visible_text);
        let end = cmp::min(point.column.0 + visible_len, num_cols);
        let start = end.saturating_sub(visible_len);

        let start = Point::new(point.line, Column(start));
        let end = Point::new(point.line, Column(end - 1));

        self.paint_string_cells(scene, start, fg, bg, &visible_text);

        if point.line < self.size_info.screen_lines() {
            let damage = LineDamageBounds::new(start.line, 0, num_cols);
            self.damage_tracker.frame().damage_line(damage);
            self.damage_tracker.next_frame().damage_line(damage);
        }

        let underline = RenderLine { start, end, color: fg };
        rects.extend(underline.rects(
            &self.text_system.metrics(),
            &self.size_info,
            Flags::UNDERLINE,
        ));

        let ime_popup_point = match preedit.cursor_end_offset {
            Some(cursor_end_offset) => {
                let (shape, width) = if let Some(width) =
                    std::num::NonZeroU32::new((cursor_end_offset.0 - cursor_end_offset.1) as u32)
                {
                    (CursorShape::HollowBlock, width)
                } else {
                    (CursorShape::Beam, std::num::NonZeroU32::new(1).unwrap())
                };

                let cursor_column = Column(
                    (end.column.0 as isize - cursor_end_offset.0 as isize + 1).max(0) as usize,
                );
                let cursor_point = Point::new(point.line, cursor_column);
                let cursor = RenderableCursor::new(cursor_point, shape, fg, width);
                rects.extend(cursor.rects(&self.size_info, config.cursor.thickness()));
                cursor_point
            },
            _ => end,
        };

        self.window.update_ime_position(ime_popup_point, &self.size_info);
    }

    fn format_search(search_regex: &str, search_label: &str, max_width: usize) -> String {
        let label_len = search_label.len();
        if label_len > max_width {
            return search_label[..max_width].to_owned();
        }

        let mut bar_text = String::from(search_label);
        bar_text.extend(StrShortener::new(
            search_regex,
            max_width.wrapping_sub(label_len + 1),
            ShortenDirection::Left,
            Some(SHORTENER),
        ));
        bar_text.push(' ');
        bar_text
    }

    fn draw_hyperlink_preview(
        &mut self,
        scene: &mut Scene,
        config: &UiConfig,
        cursor_point: Option<Point>,
        display_offset: usize,
    ) {
        let num_cols = self.size_info.columns();
        let uris: Vec<String> = self
            .highlighted_hint
            .iter()
            .filter_map(|hint| hint.hyperlink().map(|hyperlink| hyperlink.uri()))
            .map(|uri| {
                StrShortener::new(uri, num_cols, ShortenDirection::Right, Some(SHORTENER)).collect()
            })
            .collect();

        if uris.is_empty() {
            return;
        }

        let max_protected_lines = uris.len() * 2;
        let mut protected_lines = Vec::with_capacity(max_protected_lines);
        if self.size_info.screen_lines() > max_protected_lines {
            protected_lines.push(self.hint_mouse_point.map(|point| point.line));
            protected_lines.push(cursor_point.map(|point| point.line));
        }

        let viewport_bottom = self.size_info.bottommost_line() - Line(display_offset as i32);
        let viewport_top = viewport_bottom - (self.size_info.screen_lines() - 1);
        let uri_lines = (viewport_top.0..=viewport_bottom.0)
            .rev()
            .map(|line| Some(Line(line)))
            .filter_map(|line| {
                if protected_lines.contains(&line) {
                    None
                } else {
                    protected_lines.push(line);
                    line
                }
            })
            .take(uris.len())
            .flat_map(|line| term::point_to_viewport(display_offset, Point::new(line, Column(0))));

        let fg = config.colors.footer_bar_foreground();
        let bg = config.colors.footer_bar_background();
        for (uri, point) in uris.into_iter().zip(uri_lines) {
            let damage = LineDamageBounds::new(point.line, point.column.0, num_cols);
            self.damage_tracker.frame().damage_line(damage);
            self.damage_tracker.next_frame().damage_line(damage);
            self.paint_string_cells(scene, point, fg, bg, &uri);
        }
    }

    fn draw_search(&mut self, scene: &mut Scene, config: &UiConfig, text: &str) {
        let num_cols = self.size_info.columns();
        let text = format!("{text:<num_cols$}");
        let point = Point::new(self.size_info.screen_lines(), Column(0));
        self.paint_string_cells(
            scene,
            point,
            config.colors.footer_bar_foreground(),
            config.colors.footer_bar_background(),
            &text,
        );
    }

    /// The command palette, if it is open.
    pub(crate) fn command_palette(&self) -> Option<&CommandPalette> {
        self.command_palette.as_ref()
    }

    /// The open command palette, for editing its query or selection.
    pub(crate) fn command_palette_mut(&mut self) -> Option<&mut CommandPalette> {
        self.command_palette.as_mut()
    }

    /// Open the command palette over `entries`, replacing any open one.
    pub(crate) fn open_command_palette(&mut self, entries: Vec<PaletteEntry>) {
        self.command_palette = Some(CommandPalette::new(entries));
        self.invalidate_cached_scene();
        self.damage_tracker.frame().mark_fully_damaged();
    }

    /// Close the command palette, returning whether it was open.
    pub(crate) fn close_command_palette(&mut self) -> bool {
        let was_open = self.command_palette.take().is_some();
        if was_open {
            // The cached scene still shows it.
            self.invalidate_cached_scene();
            self.damage_tracker.frame().mark_fully_damaged();
        }
        was_open
    }

    /// Draw the command palette over the top rows of the grid: the query, then the matches.
    ///
    /// It is drawn in terminal cells with the search bar's colours, centred and at most
    /// [`PALETTE_MAX_COLUMNS`] wide; the highlighted match swaps foreground and background.
    fn draw_command_palette(&mut self, scene: &mut Scene, config: &UiConfig) {
        let Some(palette) = self.command_palette.as_ref() else { return };
        let size_info = self.size_info;
        let columns = size_info.columns();
        let lines = size_info.screen_lines();
        if columns < PALETTE_MIN_COLUMNS || lines < 2 {
            return;
        }
        let width = columns.min(PALETTE_MAX_COLUMNS);
        let left = (columns - width) / 2;
        let fg = config.colors.footer_bar_foreground();
        let bg = config.colors.footer_bar_background();

        // One cell stays free after the query for the caret.
        let prompt = fit_cells_end(&format!("> {}", palette.query()), width - 1);
        let caret_column = left + text_cell_width(&prompt);
        let mut rows = palette
            .visible(lines - 1)
            .map(|(entry, selected)| (palette_row(entry, width), selected))
            .collect::<Vec<_>>();
        if rows.is_empty() {
            rows.push((pad_cells(" No matching commands", width), false));
        }

        self.paint_string_cells(
            scene,
            Point::new(0, Column(left)),
            fg,
            bg,
            &pad_cells(&prompt, width),
        );
        let caret = RenderRect::new(
            size_info.padding_x() + caret_column as f32 * size_info.cell_width(),
            size_info.padding_y(),
            (size_info.cell_width() / 8.).max(1.),
            size_info.cell_height(),
            fg,
            1.,
        );
        paint_rect(scene, &caret);
        for (index, (text, selected)) in rows.iter().enumerate() {
            let (fg, bg) = if *selected { (bg, fg) } else { (fg, bg) };
            self.paint_string_cells(scene, Point::new(index + 1, Column(left)), fg, bg, text);
        }
    }

    /// The clipboard request waiting for an answer, if any.
    pub(crate) fn clipboard_prompt(&self) -> Option<&ClipboardPrompt> {
        self.clipboard_prompt.as_ref()
    }

    /// The open clipboard prompt, for moving its highlight.
    pub(crate) fn clipboard_prompt_mut(&mut self) -> Option<&mut ClipboardPrompt> {
        self.clipboard_prompt.as_mut()
    }

    /// Show `prompt` unless another is still waiting, returning whether it is shown.
    ///
    /// One request waits at a time, so a program repeating OSC 52 cannot queue up prompts.
    pub(crate) fn open_clipboard_prompt(&mut self, prompt: ClipboardPrompt) -> bool {
        if self.clipboard_prompt.is_some() {
            return false;
        }
        self.clipboard_prompt = Some(prompt);
        self.invalidate_cached_scene();
        self.damage_tracker.frame().mark_fully_damaged();
        true
    }

    /// Remove the clipboard prompt, returning its request to be carried out or dropped.
    pub(crate) fn close_clipboard_prompt(&mut self) -> Option<ClipboardPrompt> {
        let prompt = self.clipboard_prompt.take();
        if prompt.is_some() {
            // The cached scene still shows it.
            self.invalidate_cached_scene();
            self.damage_tracker.frame().mark_fully_damaged();
        }
        prompt
    }

    /// Draw the clipboard prompt over the top rows of the grid: the question, why it is asked,
    /// the text in question in the terminal's own colours, and the two choices.
    ///
    /// Short grids drop the text first, then the reason, then the question; the choices always
    /// show. The highlighted choice swaps foreground and background.
    fn draw_clipboard_prompt(&mut self, scene: &mut Scene, config: &UiConfig) {
        let Some(prompt) = self.clipboard_prompt.as_ref() else { return };
        let size_info = self.size_info;
        let columns = size_info.columns();
        let lines = size_info.screen_lines();
        if columns < PALETTE_MIN_COLUMNS || lines == 0 {
            return;
        }
        let width = columns.min(PROMPT_MAX_COLUMNS);
        let left = (columns - width) / 2;
        let fg = config.colors.footer_bar_foreground();
        let bg = config.colors.footer_bar_background();

        let heading = [prompt.title(), prompt.detail()];
        let heading = &heading[..lines.saturating_sub(1).min(2)];
        let mut preview = prompt.preview().to_vec();
        if prompt.hidden_lines() > 0 {
            let hidden = prompt.hidden_lines();
            preview.push(format!("… {hidden} more line{}", if hidden == 1 { "" } else { "s" }));
        }
        preview.truncate(lines.saturating_sub(heading.len() + 1));
        let (confirm, refuse) = prompt.choices();
        let confirm_focused = prompt.confirm_focused();

        let mut line = 0;
        for text in heading {
            let text = pad_cells(&fit_cells_start(&format!(" {text}"), width), width);
            self.paint_string_cells(scene, Point::new(line, Column(left)), fg, bg, &text);
            line += 1;
        }
        // The text sits in a box of the terminal's colours, one cell in from either edge.
        let (text_fg, text_bg) =
            (config.colors.primary.foreground, config.colors.primary.background);
        for text in &preview {
            let text = pad_cells(&fit_cells_start(text, width - 2), width - 2);
            self.paint_string_cells(scene, Point::new(line, Column(left)), fg, bg, " ");
            self.paint_string_cells(
                scene,
                Point::new(line, Column(left + 1)),
                text_fg,
                text_bg,
                &text,
            );
            self.paint_string_cells(scene, Point::new(line, Column(left + width - 1)), fg, bg, " ");
            line += 1;
        }

        let buttons = [(format!("[ {confirm} ]"), true), (format!("[ {refuse} ]"), false)];
        let hint = format!("Tab switches · Esc = {refuse} ");
        let buttons_width =
            buttons.iter().map(|(label, _)| text_cell_width(label) + 1).sum::<usize>() + 1;
        let row = if buttons_width + text_cell_width(&hint) <= width {
            format!("{:>width$}", hint)
        } else {
            String::new()
        };
        self.paint_string_cells(
            scene,
            Point::new(line, Column(left)),
            fg,
            bg,
            &pad_cells(&row, width),
        );
        let mut column = left + 1;
        for (label, confirms) in &buttons {
            if column + text_cell_width(label) > left + width {
                break;
            }
            let (fg, bg) = if *confirms == confirm_focused { (bg, fg) } else { (fg, bg) };
            self.paint_string_cells(scene, Point::new(line, Column(column)), fg, bg, label);
            column += text_cell_width(label) + 1;
        }
    }

    fn draw_render_timer(&mut self, scene: &mut Scene, config: &UiConfig) {
        if !config.debug.render_timer {
            return;
        }

        let timing = format!("{:.3} usec", self.meter.average());
        let point = Point::new(self.size_info.screen_lines().saturating_sub(2), Column(0));
        let damage = LineDamageBounds::new(point.line, point.column.0, timing.len());
        self.damage_tracker.frame().damage_line(damage);
        self.damage_tracker.next_frame().damage_line(damage);
        self.paint_string_cells(
            scene,
            point,
            config.colors.primary.background,
            config.colors.normal.red,
            &timing,
        );
    }

    fn draw_line_indicator(
        &mut self,
        scene: &mut Scene,
        config: &UiConfig,
        total_lines: usize,
        obstructed_column: Option<Column>,
        line: usize,
    ) {
        let columns = self.size_info.columns();
        let text = format!("[{}/{}]", line, total_lines - 1);
        let column = Column(self.size_info.columns().saturating_sub(text.len()));
        let point = Point::new(0, column);
        let damage = LineDamageBounds::new(point.line, point.column.0, columns - 1);
        self.damage_tracker.frame().damage_line(damage);
        self.damage_tracker.next_frame().damage_line(damage);

        let colors = &config.colors;
        let fg = colors.line_indicator.foreground.unwrap_or(colors.primary.background);
        let bg = colors.line_indicator.background.unwrap_or(colors.primary.foreground);

        if obstructed_column.is_none_or(|obstructed_column| obstructed_column < column) {
            self.paint_string_cells(scene, point, fg, bg, &text);
        }
    }

    /// Draw the overlay scrollbar thumb at `intensity` and damage its gutter.
    /// Draw the OSC 9;4 progress bar along the top edge of the grid.
    ///
    /// It sits in the top padding when there is room for it and overlays the first row's top
    /// edge when there is not, so it never shifts terminal content.
    fn draw_progress(&mut self, scene: &mut Scene, config: &UiConfig, visual: ProgressVisual) {
        let size_info = self.size_info;
        let height = (BAR_HEIGHT * self.window.scale_factor as f32).round().max(1.);
        let y = (size_info.padding_y() - height).max(0.);
        let width = size_info.width();
        let accent = config.colors.normal.blue;

        let rects = match visual {
            ProgressVisual::Fill { tone, fraction } => {
                let color = match tone {
                    ProgressTone::Normal => accent,
                    ProgressTone::Paused => config.colors.normal.yellow,
                    ProgressTone::Error => config.colors.normal.red,
                };
                vec![RenderRect::new(0., y, width * fraction.clamp(0., 1.), height, color, 1.)]
            },
            ProgressVisual::Bounce { offset } => vec![
                RenderRect::new(0., y, width, height, accent, TRACK_ALPHA),
                RenderRect::new(width * offset, y, width * SEGMENT_FRACTION, height, accent, 1.),
            ],
        };
        paint_rects(scene, rects);

        // Damage the whole strip: the fill shrinks as well as grows, and the segment moves.
        self.damage_tracker.frame().add_viewport_rect(
            &size_info,
            0,
            y as i32,
            width.ceil() as i32,
            height as i32,
        );
    }

    fn draw_scrollbar(&mut self, scene: &mut Scene, intensity: f32, scale_factor: f32) {
        let geometry = self.scrollbar.geometry(&self.size_info, scale_factor);
        let Some(thumb) = geometry.thumb else {
            return;
        };

        let shape = RoundedRect::new(
            thumb.x as f64,
            thumb.top as f64,
            (thumb.x + thumb.width) as f64,
            (thumb.top + thumb.height) as f64,
            (thumb.width / 2.) as f64,
        );
        let alpha = (THUMB_ALPHA * intensity * 255.) as u8;
        scene.fill(
            Fill::NonZero,
            Affine::IDENTITY,
            Color::from_rgba8(THUMB_COLOR.0, THUMB_COLOR.1, THUMB_COLOR.2, alpha),
            None,
            &shape,
        );

        // The gutter is a few pixels wide; damaging it in full covers thumb moves and fades.
        self.damage_tracker.frame().add_viewport_rect(
            &self.size_info,
            geometry.x as i32,
            geometry.y as i32,
            geometry.width as i32,
            geometry.height as i32,
        );
    }

    fn highlight_damage(&self, render_rects: &mut Vec<RenderRect>) {
        for damage_rect in &self.damage_tracker.shape_frame_damage(self.size_info.into()) {
            let render_rect = RenderRect::new(
                damage_rect.x as f32,
                damage_y_to_viewport_y(&self.size_info, damage_rect) as f32,
                damage_rect.width as f32,
                damage_rect.height as f32,
                DAMAGE_RECT_COLOR,
                0.5,
            );
            render_rects.push(render_rect);
        }
    }

    fn validate_hint_highlights(
        &mut self,
        display_offset: usize,
        app_icon: Option<CursorIcon>,
        mouse_reporting: bool,
    ) {
        let frame = self.damage_tracker.frame();
        let hints = [(&mut self.highlighted_hint, &mut self.highlighted_hint_age, true)];

        let num_lines = self.size_info.screen_lines();
        for (hint, hint_age, reset_mouse) in hints {
            let (start, end) = match hint {
                Some(hint) => (*hint.bounds().start(), *hint.bounds().end()),
                None => continue,
            };

            *hint_age += 1;
            if *hint_age == 1 {
                continue;
            }

            let start = term::point_to_viewport(display_offset, start)
                .filter(|point| point.line < num_lines)
                .unwrap_or_default();
            let end = term::point_to_viewport(display_offset, end)
                .filter(|point| point.line < num_lines)
                .unwrap_or_else(|| Point::new(num_lines - 1, self.size_info.last_column()));

            if frame.intersects(start, end) {
                if reset_mouse {
                    self.window.set_mouse_cursor(resolve_mouse_cursor(
                        None,
                        self.overlay_cursor,
                        false,
                        app_icon,
                        mouse_reporting,
                    ));
                }
                frame.mark_fully_damaged();
                *hint = None;
            }
        }
    }

    fn recover_from_render_error(
        &mut self,
        error: &renderer::Error,
        config: &UiConfig,
        scheduler: &mut Scheduler,
    ) {
        self.invalidate_cached_scene();
        log::warn!("GPU render failed ({error}); rebuilding the renderer");
        if let Err(rebuild) = self.rebuild_renderer(config) {
            log::warn!(
                "GPU renderer remains unavailable ({rebuild}); retrying in {:?}",
                self.renderer_retry_delay
            );
            self.renderer_unavailable = true;
            self.schedule_renderer_retry(scheduler);
        }
    }

    pub(crate) fn retry_renderer(&mut self, config: &UiConfig, scheduler: &mut Scheduler) -> bool {
        if !self.renderer_unavailable {
            return true;
        }
        match self.rebuild_renderer(config) {
            Ok(()) => true,
            Err(error) => {
                log::warn!(
                    "GPU renderer recovery failed ({error}); retrying in {:?}",
                    self.renderer_retry_delay
                );
                self.schedule_renderer_retry(scheduler);
                false
            },
        }
    }

    fn rebuild_renderer(&mut self, config: &UiConfig) -> Result<(), renderer::Error> {
        #[cfg(all(feature = "gpu-sharing", target_os = "linux"))]
        let next_generation = self.renderer_generation.checked_add(1).ok_or_else(|| {
            renderer::Error::GpuUnavailable("renderer generation exhausted".into())
        })?;
        self.scene_renderer.rebuild(
            self.window.render_source(),
            self.window.inner_size(),
            config.window_opacity() < 1.0,
        )?;
        #[cfg(all(feature = "gpu-sharing", target_os = "linux"))]
        {
            self.renderer_generation = next_generation;
        }
        self.renderer_unavailable = false;
        self.invalidate_cached_scene();
        if let Some(scene) = self.vivid_scene.clone() {
            self.scene_renderer.set_vivid_scene(scene);
        }
        // Nothing on the new device has been painted, so the next frame must draw everything.
        self.damage_tracker.frame().mark_fully_damaged();
        self.damage_tracker.next_frame().mark_fully_damaged();
        self.window.request_redraw();
        Ok(())
    }

    /// Hand back the GPU memory this window cannot use while it is hidden.
    ///
    /// The cached scene goes too: it is the encoding of a frame nobody can see, and the next draw
    /// rebuilds it anyway.
    pub fn release_while_hidden(&mut self) {
        self.cached_scene = None;
        self.scene_renderer.release_while_hidden();
    }

    fn schedule_renderer_retry(&mut self, scheduler: &mut Scheduler) {
        let window_id = self.window.id();
        let timer_id = TimerId::new(Topic::RendererRecovery, window_id);
        scheduler.unschedule(timer_id);
        scheduler.schedule(
            Event::new(EventType::RendererRecovery, window_id),
            self.renderer_retry_delay,
            false,
            timer_id,
        );
        self.renderer_retry_delay = next_renderer_retry_delay(self.renderer_retry_delay);
    }

    fn request_frame(&mut self, scheduler: &mut Scheduler) {
        self.window.has_frame = false;

        let window_id = self.window.id();
        let timer_id = TimerId::new(Topic::Frame, window_id);
        // OS redraws can bypass our frame gate. Preserve both the existing deadline and the frame
        // timer's synchronization point when that happens: restarting either on every redraw can
        // starve or jitter frames under continuous wheel input.
        if scheduler.scheduled(timer_id) {
            return;
        }

        let monitor_vblank_interval = 1_000_000.
            / self
                .window
                .current_monitor()
                .and_then(|monitor| monitor.refresh_rate_millihertz())
                .unwrap_or(60_000) as f64;
        let monitor_vblank_interval =
            Duration::from_micros((1000. * monitor_vblank_interval) as u64);

        let swap_timeout = self.frame_timer.compute_timeout(monitor_vblank_interval);
        let event = Event::new(EventType::Frame, window_id);
        scheduler.schedule(event, swap_timeout, false, timer_id);
    }
}

/// Resolve the visible mouse cursor from interaction state.
///
/// Precedence: message bar and highlighted hints are Vivido UI affordances; then the shape the
/// application requested with OSC 22; then the arrow while the application reports mouse
/// events; otherwise the text caret. Callers without modifier state pass mouse reporting
/// without the shift exemption, matching the historical behavior of the display-side restores.
pub(crate) fn resolve_mouse_cursor(
    ui_icon: Option<CursorIcon>,
    overlay_icon: Option<CursorIcon>,
    hint_highlighted: bool,
    app_icon: Option<CursorIcon>,
    mouse_reporting: bool,
) -> CursorIcon {
    if let Some(icon) = ui_icon {
        icon
    } else if let Some(icon) = overlay_icon {
        // A pane overlay is drawn above the terminal and below Vivido's own chrome, and its
        // cursor ranks the same way.
        icon
    } else if hint_highlighted {
        CursorIcon::Pointer
    } else if let Some(icon) = app_icon {
        icon
    } else if mouse_reporting {
        CursorIcon::Default
    } else {
        CursorIcon::Text
    }
}

fn next_renderer_retry_delay(current: Duration) -> Duration {
    current.saturating_mul(2).min(MAX_RENDERER_RETRY)
}

fn scene_glyph_from_layout(
    cursor_x: &mut f32,
    baseline: f32,
    glyph: parley::layout::Glyph,
) -> Glyph {
    let positioned = Glyph { id: glyph.id, x: *cursor_x + glyph.x, y: baseline - glyph.y };
    *cursor_x += glyph.advance;
    positioned
}

/// Widest the command palette gets, in cells.
const PALETTE_MAX_COLUMNS: usize = 72;
/// Narrowest grid the command palette draws in; below it there is no room for a title.
const PALETTE_MIN_COLUMNS: usize = 12;
/// Widest the clipboard prompt gets, in cells; wider than the palette to show more of the text.
const PROMPT_MAX_COLUMNS: usize = 80;

/// One palette row: the title on the left and its shortcut on the right, exactly `width` cells.
///
/// A title too long for the row is cut short with `…`; a shortcut that leaves no room for a
/// title is dropped.
fn palette_row(entry: &PaletteEntry, width: usize) -> String {
    let shortcut =
        entry.shortcut.as_deref().map(|shortcut| format!("{shortcut} ")).unwrap_or_default();
    let shortcut_width = text_cell_width(&shortcut);
    // A leading space, then the title, then at least one space before the shortcut.
    let (shortcut, shortcut_width) =
        if shortcut_width + 8 <= width { (shortcut, shortcut_width) } else { (String::new(), 0) };
    let title = fit_cells_start(&entry.title, width.saturating_sub(shortcut_width + 2));
    let gap = width.saturating_sub(1 + text_cell_width(&title) + shortcut_width);
    format!(" {title}{:gap$}{shortcut}", "")
}

/// `text` cut to at most `width` cells from its start, ending in `…` when cut.
fn fit_cells_start(text: &str, width: usize) -> String {
    if text_cell_width(text) <= width {
        return text.to_owned();
    }
    let mut fitted = String::new();
    let mut used = 0;
    for character in text.chars() {
        let cells = char_cell_width(character);
        if used + cells + 1 > width {
            break;
        }
        fitted.push(character);
        used += cells;
    }
    fitted.push('…');
    fitted
}

/// `text` cut to at most `width` cells from its end, starting with `…` when cut, so the part
/// being typed stays visible.
fn fit_cells_end(text: &str, width: usize) -> String {
    if text_cell_width(text) <= width {
        return text.to_owned();
    }
    let mut kept = Vec::new();
    let mut used = 0;
    for character in text.chars().rev() {
        let cells = char_cell_width(character);
        if used + cells + 1 > width {
            break;
        }
        kept.push(character);
        used += cells;
    }
    std::iter::once('…').chain(kept.into_iter().rev()).collect()
}

/// `text` padded with spaces to exactly `width` cells; callers pass text that already fits.
fn pad_cells(text: &str, width: usize) -> String {
    let padding = width.saturating_sub(text_cell_width(text));
    format!("{text}{:padding$}", "")
}

fn char_cell_width(character: char) -> usize {
    character.width().unwrap_or(1).max(1)
}

fn text_cell_width(text: &str) -> usize {
    text.chars().map(char_cell_width).sum()
}

impl TerminalShapingRun {
    fn isolated_emoji_marks(
        &self,
        cell: &TerminalShapingCell,
        visual_column: usize,
    ) -> Option<Self> {
        use icu_properties::props::{ExtendedPictographic, GeneralCategory};
        use icu_properties::{CodePointMapData, CodePointSetData};

        if self.cells.len() == 1 {
            return None;
        }
        let value = &self.text[cell.text.clone()];
        let mut chars = value.chars();
        if !CodePointSetData::new::<ExtendedPictographic>().contains(chars.next()?)
            || chars.as_str().is_empty()
            || !chars.all(|ch| {
                matches!(
                    CodePointMapData::<GeneralCategory>::new().get(ch),
                    GeneralCategory::NonspacingMark | GeneralCategory::EnclosingMark
                )
            })
        {
            return None;
        }
        let style = &self.styles[self.styles.partition_point(|s| s.range.end <= cell.text.start)];
        Some(Self {
            origin_column: self.origin_column + visual_column,
            text: value.to_owned(),
            styles: vec![TerminalTextStyle {
                range: 0..value.len(),
                flags: style.flags,
                color: style.color,
            }],
            cells: vec![TerminalShapingCell {
                text: 0..value.len(),
                width: cell.width,
                hidden: false,
            }],
        })
    }
}

fn terminal_shaping_run(cells: &[RenderableCell]) -> TerminalShapingRun {
    let first = cells.first().expect("terminal shaping runs are non-empty");
    let mut run = TerminalShapingRun {
        text: String::new(),
        styles: Vec::new(),
        cells: Vec::new(),
        origin_column: first.point.column.0,
    };
    let mut next_column = run.origin_column;

    for cell in cells {
        debug_assert_eq!(cell.point.line, first.point.line);
        while next_column < cell.point.column.0 {
            push_terminal_shaping_cell(&mut run, ' ', None, 1, false, Flags::empty(), first.fg);
            next_column += 1;
        }

        if cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
            next_column = next_column.max(cell.point.column.0.saturating_add(1));
            continue;
        }

        let hidden = cell.flags.contains(Flags::HIDDEN);
        let ch = if cell.character == '\t' || hidden { ' ' } else { cell.character };
        let zerowidth = if hidden {
            None
        } else {
            cell.extra.as_ref().and_then(|extra| extra.zerowidth.as_ref()).map(|zw| zw.as_slice())
        };
        let width =
            if cell.flags.contains(Flags::WIDE_CHAR) { 2 } else { char_cell_width(cell.character) };
        push_terminal_shaping_cell(&mut run, ch, zerowidth, width, hidden, cell.flags, cell.fg);
        next_column = cell.point.column.0.saturating_add(width);
    }

    run
}

fn push_terminal_shaping_cell(
    run: &mut TerminalShapingRun,
    character: char,
    zerowidth: Option<&[char]>,
    width: usize,
    hidden: bool,
    flags: Flags,
    color: Rgb,
) {
    let start = run.text.len();
    run.text.push(character);
    if let Some(zerowidth) = zerowidth {
        for &zw in zerowidth {
            run.text.push(zw);
        }
    }
    let end = run.text.len();
    run.cells.push(TerminalShapingCell { text: start..end, width, hidden });

    if let Some(previous) = run.styles.last_mut()
        && previous.range.end == start
        && terminal_font_variant(previous.flags) == terminal_font_variant(flags)
        && previous.color == color
    {
        previous.range.end = end;
    } else {
        run.styles.push(TerminalTextStyle { range: start..end, flags, color });
    }
}

fn terminal_cell_for_byte(
    cells: &[TerminalShapingCell],
    byte_index: usize,
) -> Option<&TerminalShapingCell> {
    let index = cells.partition_point(|cell| cell.text.end <= byte_index);
    cells.get(index).filter(|cell| cell.text.contains(&byte_index))
}

/// Blink timing shared by all visible text cells in one pane.
#[derive(Default)]
struct TextBlink {
    started: Option<Instant>,
    visible: Flags,
    hidden: Flags,
}

impl TextBlink {
    fn update(&mut self, visible: Flags, now: Instant) -> Option<Duration> {
        // Two half-periods make one blink cycle: 60 slow or 187.5 rapid cycles per minute.
        const SLOW_HALF_MS: u128 = 500;
        const RAPID_HALF_MS: u128 = 160;
        self.visible = visible;
        self.hidden = Flags::empty();
        if visible.is_empty() {
            self.started = None;
            return None;
        }

        let elapsed = now.duration_since(*self.started.get_or_insert(now));
        let elapsed_ms = elapsed.as_millis();
        let mut next = u128::MAX;
        for (flag, half_ms) in
            [(Flags::BLINK_SLOW, SLOW_HALF_MS), (Flags::BLINK_RAPID, RAPID_HALF_MS)]
        {
            if visible.contains(flag) {
                self.hidden.set(flag, !(elapsed_ms / half_ms).is_multiple_of(2));
                next = next.min(half_ms - elapsed_ms % half_ms);
            }
        }
        u64::try_from(next).ok().map(Duration::from_millis)
    }
}

#[test]
fn text_blink_has_distinct_rates_and_stops_with_an_empty_viewport() {
    let mut blink = TextBlink::default();
    let start = Instant::now();
    assert_eq!(blink.update(Flags::BLINK, start), Some(Duration::from_millis(160)));
    assert_eq!(blink.hidden, Flags::empty());
    blink.update(Flags::BLINK, start + Duration::from_millis(170));
    assert_eq!(blink.hidden, Flags::BLINK_RAPID);
    blink.update(Flags::BLINK, start + Duration::from_millis(370));
    assert_eq!(blink.hidden, Flags::empty());
    blink.update(Flags::BLINK, start + Duration::from_millis(510));
    assert_eq!(blink.hidden, Flags::BLINK);
    assert_eq!(blink.update(Flags::empty(), start + Duration::from_secs(1)), None);
    assert_eq!(blink.hidden, Flags::empty());
}

/// Split prepared terminal cells into independent cells and compatible multi-cell shaping runs.
fn terminal_text_spans(
    cells: &[RenderableCell],
    cursor: Point<usize>,
    ligatures: bool,
) -> Vec<TerminalTextSpan> {
    let mut spans = Vec::with_capacity(cells.len());
    let mut start = 0;

    while start < cells.len() {
        let line = cells[start].point.line;
        let line_end = cells[start..]
            .iter()
            .position(|cell| cell.point.line != line)
            .map_or(cells.len(), |offset| start + offset);
        if cells[start..line_end].iter().any(cell_needs_complex_shaping) {
            let content_start = (start..line_end)
                .find(|index| cell_has_shaping_content(&cells[*index]))
                .expect("a complex row contains shaping content");
            let content_end = (start..line_end)
                .rfind(|index| cell_has_shaping_content(&cells[*index]))
                .map(|index| index + 1)
                .expect("a complex row contains shaping content");

            spans.extend(
                (start..content_start)
                    .map(|index| TerminalTextSpan { cells: index..index + 1, shaped_run: false }),
            );

            let mut segment_start = content_start;
            for (offset, cell) in cells[content_start..content_end].iter().enumerate() {
                if cell.point != cursor {
                    continue;
                }
                let index = content_start + offset;
                if segment_start < index {
                    spans.push(TerminalTextSpan { cells: segment_start..index, shaped_run: true });
                }
                spans.push(TerminalTextSpan { cells: index..index + 1, shaped_run: false });
                segment_start = index + 1;
            }
            if segment_start < content_end {
                spans
                    .push(TerminalTextSpan { cells: segment_start..content_end, shaped_run: true });
            }
            spans.extend(
                (content_end..line_end)
                    .map(|index| TerminalTextSpan { cells: index..index + 1, shaped_run: false }),
            );
            start = line_end;
            continue;
        }

        if !ligatures || !ligature_cell_is_eligible(&cells[start], cursor) {
            spans.push(TerminalTextSpan { cells: start..start + 1, shaped_run: false });
            start += 1;
            continue;
        }

        let mut end = start + 1;
        while end < cells.len()
            && ligature_cell_is_eligible(&cells[end], cursor)
            && ligature_cells_are_compatible(&cells[end - 1], &cells[end])
        {
            end += 1;
        }

        let shaped_run = end - start > 1;
        spans.push(TerminalTextSpan {
            cells: start..if shaped_run { end } else { start + 1 },
            shaped_run,
        });
        start = if shaped_run { end } else { start + 1 };
    }

    spans
}

fn cell_needs_complex_shaping(cell: &RenderableCell) -> bool {
    !cell.flags.contains(Flags::HIDDEN)
        && (!cell.character.is_ascii()
            || cell.extra.as_ref().is_some_and(|extra| {
                extra.zerowidth.as_ref().is_some_and(|characters| {
                    characters.iter().any(|character| !character.is_ascii())
                })
            }))
}

fn cell_has_shaping_content(cell: &RenderableCell) -> bool {
    !cell.flags.contains(Flags::HIDDEN)
        && (cell.character != ' '
            || cell
                .extra
                .as_ref()
                .and_then(|extra| extra.zerowidth.as_ref())
                .is_some_and(|characters| !characters.is_empty()))
}

fn ligature_cell_is_eligible(cell: &RenderableCell, cursor: Point<usize>) -> bool {
    cell.point != cursor
        && cell.character.is_ascii_graphic()
        && !cell.flags.intersects(Flags::HIDDEN | Flags::WIDE_CHAR | Flags::WIDE_CHAR_SPACER)
        && cell
            .extra
            .as_ref()
            .is_none_or(|extra| extra.zerowidth.as_ref().is_none_or(|chars| chars.is_empty()))
}

fn ligature_cells_are_compatible(left: &RenderableCell, right: &RenderableCell) -> bool {
    left.point.line == right.point.line
        && left.point.column.0.checked_add(1) == Some(right.point.column.0)
        && terminal_font_variant(left.flags) == terminal_font_variant(right.flags)
        && left.fg == right.fg
        && left.bg == right.bg
        && left.bg_alpha == right.bg_alpha
}

fn terminal_font_variant(flags: Flags) -> (bool, bool) {
    (flags.intersects(Flags::BOLD | Flags::DIM_BOLD), flags.contains(Flags::ITALIC))
}

// Debug omits user content and native resources, and never acquires application locks.
impl std::fmt::Debug for Display {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Display").finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        INITIAL_RENDERER_RETRY, MAX_RENDERER_RETRY, TerminalTextSpan, next_renderer_retry_delay,
        rescale_font_size, resolve_mouse_cursor, scale_padding, scaled_size_info,
        scene_glyph_from_layout, terminal_shaping_run, terminal_text_spans, text_cell_width,
    };
    use crate::config::font::FontSize;
    use crate::display::color::Rgb;
    use crate::display::content::RenderableCell;
    use crate::terminal::grid::Dimensions as _;
    use crate::terminal::index::{Column, Point};
    use crate::terminal::term::cell::Flags;
    use vivid_sdk::vector_renderer::parley;
    use winit::dpi::PhysicalSize;
    use winit::window::CursorIcon;

    #[cfg(any(unix, windows))]
    #[test]
    fn a_new_display_has_the_configured_background_before_terminal_output() {
        let _gpu = super::renderer::gpu_test_lock();
        for (opacity, expected) in [("1.0", [200, 100, 50, 255]), ("0.5", [200, 100, 50, 127])] {
            let config: crate::config::UiConfig = toml::from_str(&format!(
                "[window]\nopacity = {opacity}\n[colors.primary]\nbackground = '#c86432'\n"
            ))
            .unwrap();
            let window = super::Window::headless(
                &config,
                &config.window.identity,
                &crate::cli::WindowOptions::default(),
                PhysicalSize::new(32, 32),
                1.,
            );
            let display = match super::Display::new(window, &config) {
                Ok(display) => display,
                Err(super::Error::Render(super::renderer::Error::NoOffscreenAdapter(error))) => {
                    eprintln!("Skipping initial background test: {error}");
                    return;
                },
                Err(error) => panic!("initial display: {error}"),
            };
            let readback = display.begin_screenshot().expect("initial background frame");
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            let pixels = loop {
                if let Some(pixels) = display.poll_screenshot(&readback).unwrap() {
                    break pixels;
                }
                assert!(std::time::Instant::now() < deadline, "GPU readback timed out");
                std::thread::yield_now();
            };
            for y in 0..pixels.height as usize {
                for x in 0..pixels.width as usize {
                    let offset = y * pixels.padded_bytes_per_row as usize + x * 4;
                    let pixel = &pixels.bytes[offset..offset + 4];
                    assert_eq!(pixel[3], expected[3]);
                    // Premultiplying into an 8-bit render target and unpremultiplying for
                    // capture can round a translucent RGB channel by one.
                    let tolerance = u8::from(expected[3] < 255);
                    for channel in 0..3 {
                        assert!(pixel[channel].abs_diff(expected[channel]) <= tolerance);
                    }
                }
            }
        }
    }

    fn renderable_cell(line: usize, column: usize, character: char) -> RenderableCell {
        RenderableCell {
            character,
            point: Point::new(line, Column(column)),
            fg: Rgb::new(220, 220, 220),
            bg: Rgb::new(10, 10, 10),
            bg_alpha: 0.0,
            underline: Rgb::new(220, 220, 220),
            flags: Flags::empty(),
            extra: None,
        }
    }

    #[test]
    fn mouse_cursor_resolution_precedence() {
        // Each layer outranks the one below it.
        assert_eq!(
            resolve_mouse_cursor(
                Some(CursorIcon::Crosshair),
                None,
                true,
                Some(CursorIcon::Progress),
                true
            ),
            CursorIcon::Crosshair
        );
        // An overlay region outranks the hint highlight and the terminal's own cursor.
        assert_eq!(
            resolve_mouse_cursor(
                None,
                Some(CursorIcon::Text),
                true,
                Some(CursorIcon::Progress),
                true
            ),
            CursorIcon::Text
        );
        // Vivido's own chrome still outranks an overlay.
        assert_eq!(
            resolve_mouse_cursor(
                Some(CursorIcon::Grab),
                Some(CursorIcon::Text),
                false,
                None,
                false
            ),
            CursorIcon::Grab
        );
        assert_eq!(
            resolve_mouse_cursor(None, None, true, Some(CursorIcon::Progress), true),
            CursorIcon::Pointer
        );
        // An application shape outranks the mouse-reporting arrow.
        assert_eq!(
            resolve_mouse_cursor(None, None, false, Some(CursorIcon::Progress), true),
            CursorIcon::Progress
        );
        assert_eq!(resolve_mouse_cursor(None, None, false, None, true), CursorIcon::Default);
        assert_eq!(resolve_mouse_cursor(None, None, false, None, false), CursorIcon::Text);
    }

    #[test]
    fn every_cursor_shape_maps_to_a_distinct_platform_icon() {
        use vivid_protocol::vector::CursorShape;
        let shapes = [
            CursorShape::Default,
            CursorShape::Pointer,
            CursorShape::Text,
            CursorShape::Move,
            CursorShape::Crosshair,
            CursorShape::NotAllowed,
            CursorShape::Grab,
            CursorShape::Grabbing,
            CursorShape::Wait,
            CursorShape::Progress,
            CursorShape::ResizeLeft,
            CursorShape::ResizeRight,
            CursorShape::ResizeUp,
            CursorShape::ResizeDown,
            CursorShape::ResizeUpLeft,
            CursorShape::ResizeUpRight,
            CursorShape::ResizeDownLeft,
            CursorShape::ResizeDownRight,
            CursorShape::ResizeLeftRight,
            CursorShape::ResizeUpDown,
        ];
        let mut seen = Vec::new();
        for shape in shapes {
            let icon = crate::vivid::overlay::cursor_icon(shape);
            assert!(!seen.contains(&icon), "{shape:?} collides with an earlier shape on one icon");
            seen.push(icon);
        }
    }

    #[test]
    fn scale_math_handles_integer_fractional_and_repeated_factor_changes() {
        let base = FontSize::new(12.0);
        assert_eq!(rescale_font_size(base, 1.0, 2.0).as_pt(), 24.0);
        assert_eq!(rescale_font_size(base, 1.0, 1.5).as_pt(), 18.0);
        assert_eq!(rescale_font_size(base, 1.5, 1.5), base);
        assert_eq!(scale_padding((3.0, 5.0), 1.5), (4.0, 7.0));
    }

    #[test]
    fn proportionally_scaled_viewport_metrics_and_padding_preserve_the_grid() {
        let one = scaled_size_info(PhysicalSize::new(800, 600), 10.0, 20.0, (4.0, 6.0), 1.0, false);
        let two =
            scaled_size_info(PhysicalSize::new(1600, 1200), 20.0, 40.0, (4.0, 6.0), 2.0, false);
        assert_eq!(one.columns(), two.columns());
        assert_eq!(one.screen_lines(), two.screen_lines());
        assert_eq!(two.padding_x(), one.padding_x() * 2.0);
        assert_eq!(two.padding_y(), one.padding_y() * 2.0);
    }

    #[test]
    fn scene_glyphs_use_baseline_relative_y_coordinates() {
        let mut cursor_x = 10.0;
        let glyph = parley::layout::Glyph { id: 42, x: 1.5, y: 2.0, advance: 8.0 };

        let positioned = scene_glyph_from_layout(&mut cursor_x, 20.0, glyph);

        assert_eq!(positioned.id, 42);
        assert_eq!(positioned.x, 11.5);
        assert_eq!(positioned.y, 18.0);
        assert_eq!(cursor_x, 18.0);
    }

    #[test]
    fn terminal_glyphs_preserve_cluster_colors_and_grid_positions() {
        let mut text = super::TextSystem::new(crate::config::font::Font::default());
        let colors = [Rgb::new(255, 0, 0), Rgb::new(0, 255, 0)];
        for content in ["ab", "بب"] {
            let cells = content
                .chars()
                .enumerate()
                .map(|(column, character)| RenderableCell {
                    fg: colors[column],
                    ..renderable_cell(0, column, character)
                })
                .collect::<Vec<_>>();
            let run = terminal_shaping_run(&cells);
            let layout = text.shape_terminal_run(&run.text, &run.styles, true);
            let mut scene = vello::Scene::new();
            let size = super::SizeInfo::new(100.0, 40.0, 20.0, 40.0, 0.0, 0.0, false);

            super::Display::paint_terminal_run_layout(
                &mut scene, &layout, &run, &mut text, size, 0,
            );

            let encoding = scene.encoding();
            let glyph_runs = &encoding.resources.glyph_runs;
            assert_eq!(glyph_runs.len(), 2, "each color must have its own glyph run");
            let expected_x = if layout.is_rtl() { [20.0, 0.0] } else { [0.0, 20.0] };
            let mut expected_colors = vello::Scene::new();
            for ((run, color), x) in glyph_runs.iter().zip(colors).zip(expected_x) {
                let glyphs = &encoding.resources.glyphs[run.glyphs.clone()];
                assert_eq!(glyphs.len(), 1);
                assert_eq!(glyphs[0].x, x);
                expected_colors.encoding_mut().encode_brush(super::color_from_rgb(color), 1.0);
            }
            assert_eq!(encoding.draw_data, expected_colors.encoding().draw_data);
        }
    }

    #[test]
    fn text_cell_width_counts_terminal_columns() {
        assert_eq!(text_cell_width("abc"), 3);
        assert_eq!(text_cell_width("今a"), 3);
        assert_eq!(text_cell_width(""), 0);
    }

    #[test]
    fn compatible_ascii_cells_form_a_ligature_run() {
        let cells = [renderable_cell(0, 3, '='), renderable_cell(0, 4, '>')];

        assert_eq!(
            terminal_text_spans(&cells, Point::new(0, Column(0)), true),
            vec![TerminalTextSpan { cells: 0..2, shaped_run: true }]
        );
    }

    #[test]
    fn disabling_ligatures_restores_independent_cells() {
        let cells = [renderable_cell(0, 3, '='), renderable_cell(0, 4, '>')];

        assert_eq!(
            terminal_text_spans(&cells, Point::new(0, Column(0)), false),
            vec![
                TerminalTextSpan { cells: 0..1, shaped_run: false },
                TerminalTextSpan { cells: 1..2, shaped_run: false },
            ]
        );
    }

    #[test]
    fn cursor_and_presentation_boundaries_split_ligature_runs() {
        let base =
            [renderable_cell(0, 3, '='), renderable_cell(0, 4, '>'), renderable_cell(0, 5, '>')];
        let spans = terminal_text_spans(&base, Point::new(0, Column(4)), true);
        assert!(spans.iter().all(|span| !span.shaped_run));

        let mut cases = Vec::new();

        let mut gap = base.clone();
        gap[1].point.column = Column(6);
        cases.push(gap);

        let mut next_line = base.clone();
        next_line[1].point.line = 1;
        cases.push(next_line);

        let mut foreground = base.clone();
        foreground[1].fg = Rgb::new(255, 0, 0);
        cases.push(foreground);

        let mut background = base.clone();
        background[1].bg = Rgb::new(0, 0, 255);
        cases.push(background);

        let mut alpha = base.clone();
        alpha[1].bg_alpha = 1.0;
        cases.push(alpha);

        let mut style = base.clone();
        style[1].flags.insert(Flags::ITALIC);
        cases.push(style);

        for cells in cases {
            let spans = terminal_text_spans(&cells, Point::new(9, Column(9)), true);
            assert!(!spans[0].shaped_run, "unexpected run for {cells:?}");
        }
    }

    #[test]
    fn ineligible_cells_are_never_shaped_into_ligature_runs() {
        for (character, flags) in [
            ('\t', Flags::empty()),
            (' ', Flags::empty()),
            ('=', Flags::HIDDEN),
            ('=', Flags::WIDE_CHAR),
        ] {
            let cells = [
                renderable_cell(0, 0, '='),
                RenderableCell { character, flags, ..renderable_cell(0, 1, character) },
            ];
            assert!(
                terminal_text_spans(&cells, Point::new(9, Column(9)), true)
                    .iter()
                    .all(|span| !span.shaped_run),
                "unexpected run for {character:?} with {flags:?}"
            );
        }
    }

    #[test]
    fn complex_text_is_shaped_as_a_row_even_when_ligatures_are_disabled() {
        let cells = [
            renderable_cell(0, 3, 'a'),
            renderable_cell(0, 4, ' '),
            renderable_cell(0, 5, 'م'),
            renderable_cell(0, 6, 'ر'),
        ];

        assert_eq!(
            terminal_text_spans(&cells, Point::new(9, Column(9)), false),
            vec![TerminalTextSpan { cells: 0..4, shaped_run: true }]
        );
    }

    #[test]
    fn cursor_cell_does_not_extend_or_shift_an_rtl_shaping_run() {
        let cells =
            [renderable_cell(0, 0, 'م'), renderable_cell(0, 1, 'ر'), renderable_cell(0, 20, ' ')];

        assert_eq!(
            terminal_text_spans(&cells, Point::new(0, Column(20)), true),
            vec![
                TerminalTextSpan { cells: 0..2, shaped_run: true },
                TerminalTextSpan { cells: 2..3, shaped_run: false },
            ]
        );
        assert_eq!(terminal_shaping_run(&cells[..2]).text, "مر");
    }

    #[test]
    fn presentation_only_edge_spaces_do_not_extend_an_rtl_shaping_run() {
        let cells = [
            renderable_cell(0, 0, ' '),
            renderable_cell(0, 3, 'م'),
            renderable_cell(0, 4, 'ر'),
            renderable_cell(0, 10, ' '),
        ];

        assert_eq!(
            terminal_text_spans(&cells, Point::new(9, Column(9)), true),
            vec![
                TerminalTextSpan { cells: 0..1, shaped_run: false },
                TerminalTextSpan { cells: 1..3, shaped_run: true },
                TerminalTextSpan { cells: 3..4, shaped_run: false },
            ]
        );
        let run = terminal_shaping_run(&cells[1..3]);
        assert_eq!(run.origin_column, 3);
        assert_eq!(run.text, "مر");
    }

    #[cfg(any(target_os = "macos", windows))]
    #[test]
    fn terminal_paints_missing_emoji_marks_in_the_original_cell() {
        check_emoji_marks(crate::config::font::Font::default());
        #[cfg(windows)]
        check_emoji_marks(toml::from_str("[normal]\nfamily = 'Cascadia Mono'").unwrap());
    }

    #[cfg(any(target_os = "macos", windows))]
    fn check_emoji_marks(font: crate::config::font::Font) {
        let mut text = super::TextSystem::new(font);
        let size = super::SizeInfo::new(200.0, 60.0, 20.0, 40.0, 0.0, 0.0, false);
        for marks in [
            vec!['\u{301}'],
            vec!['\u{301}', '\u{302}'],
            vec!['\u{fe0f}', '\u{301}'],
            vec!['\u{301}', '\u{93c}'],
        ] {
            let mut base = renderable_cell(0, 0, '🦇');
            base.flags.insert(Flags::WIDE_CHAR);
            base.extra = Some(Box::new(crate::display::content::RenderableCellExtra {
                zerowidth: Some(marks.clone()),
                hyperlink: None,
            }));
            let mut cursor = vello::Scene::new();
            super::Display::paint_cell_text(&mut cursor, &mut text, size, &base);
            let mut row = vello::Scene::new();
            super::Display::paint_terminal_run(
                &mut row,
                &mut text,
                size,
                &[base, renderable_cell(0, 2, 'X')],
            );
            assert!(
                row.encoding().resources.glyphs.iter().any(|g| g.x == 40.0),
                "following X shifted for {marks:?}"
            );
            for scene in [cursor, row] {
                let resources = &scene.encoding().resources;
                assert!(!resources.glyphs.is_empty());
                assert!(
                    resources.glyphs.iter().all(|g| g.id != 0),
                    "missing glyph in painted scene: {:?}",
                    resources.glyphs
                );
                if marks.contains(&'\u{93c}') {
                    // The acute and Devanagari nukta need separate secondary faces
                    // here. Check both are actually painted over the emoji.
                    let faces: Vec<_> = resources
                        .glyph_runs
                        .iter()
                        .filter(|run| {
                            resources.glyphs[run.glyphs.clone()]
                                .iter()
                                .any(|g| g.x > 0. && g.x < 40.)
                        })
                        .map(|run| &run.font)
                        .collect();
                    assert!(faces.iter().any(|face| Some(face) != faces.first()));
                }
                // Vello encodes the color emoji separately. The accents must still
                // contribute ink-bearing glyphs inside the first two grid columns.
                assert!(
                    resources.glyphs.iter().filter(|g| g.x > 0.0 && g.x < 40.0).count()
                        >= marks.iter().filter(|ch| **ch != '\u{fe0f}').count(),
                    "{:?}",
                    resources.glyphs
                );
            }
        }
    }

    #[test]
    fn terminal_row_run_preserves_blank_columns_and_combining_marks() {
        let mut first = renderable_cell(0, 2, 'ب');
        first.extra = Some(Box::new(crate::display::content::RenderableCellExtra {
            zerowidth: Some(vec!['َ']),
            hyperlink: None,
        }));
        let second = renderable_cell(0, 5, 'ت');

        let run = terminal_shaping_run(&[first, second]);

        assert_eq!(run.origin_column, 2);
        assert_eq!(run.text, "بَ  ت");
        assert_eq!(run.cells.iter().map(|cell| cell.width).collect::<Vec<_>>(), [1, 1, 1, 1]);
        assert_eq!(run.cells[0].text, 0..4);
    }

    #[test]
    fn renderer_recovery_backoff_is_bounded() {
        let mut delay = INITIAL_RENDERER_RETRY;
        for _ in 0..16 {
            delay = next_renderer_retry_delay(delay);
        }
        assert_eq!(delay, MAX_RENDERER_RETRY);
        assert_eq!(next_renderer_retry_delay(delay), MAX_RENDERER_RETRY);
    }
}

#[derive(Debug, Default)]
/// Input-method editor state for terminal text entry.
pub struct Ime {
    enabled: bool,
    preedit: Option<Preedit>,
}

impl Ime {
    #[inline]
    /// Enable or disable input-method composition.
    pub fn set_enabled(&mut self, is_enabled: bool) {
        if is_enabled {
            self.enabled = is_enabled
        } else {
            *self = Default::default();
        }
    }

    #[inline]
    /// Whether input-method composition is enabled.
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    #[inline]
    /// Replace the input-method composition text.
    pub fn set_preedit(&mut self, preedit: Option<Preedit>) {
        self.preedit = preedit;
    }

    #[inline]
    /// Borrow the current input-method composition, if any.
    pub fn preedit(&self) -> Option<&Preedit> {
        self.preedit.as_ref()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
/// Uncommitted input-method text and its cursor range.
pub struct Preedit {
    text: String,
    cursor_byte_offset: Option<(usize, usize)>,
    cursor_end_offset: Option<(usize, usize)>,
}

impl Preedit {
    /// Store composition text and its optional byte-index cursor range.
    pub fn new(text: String, cursor_byte_offset: Option<(usize, usize)>) -> Self {
        let cursor_end_offset = if let Some(byte_offset) = cursor_byte_offset {
            let start_to_end_offset =
                text[byte_offset.0..].chars().fold(0, |acc, ch| acc + ch.width().unwrap_or(1));
            let end_to_end_offset =
                text[byte_offset.1..].chars().fold(0, |acc, ch| acc + ch.width().unwrap_or(1));
            Some((start_to_end_offset, end_to_end_offset))
        } else {
            None
        };

        Self { text, cursor_byte_offset, cursor_end_offset }
    }
}

#[derive(Debug, Default, Copy, Clone)]
/// Pending native-surface or renderer changes.
pub struct RendererUpdate {
    resize: bool,
}

#[derive(Debug)]
/// Frame pacing against the current display refresh interval.
pub struct FrameTimer {
    base: Instant,
    last_synced_timestamp: Instant,
    refresh_interval: Duration,
}

impl Default for FrameTimer {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameTimer {
    /// Start a frame timer at the current monotonic instant.
    pub fn new() -> Self {
        let now = Instant::now();
        Self { base: now, last_synced_timestamp: now, refresh_interval: Duration::ZERO }
    }

    /// Compute the wait until the next refresh-aligned frame.
    pub fn compute_timeout(&mut self, refresh_interval: Duration) -> Duration {
        let now = Instant::now();

        if self.refresh_interval != refresh_interval {
            self.base = now;
            self.last_synced_timestamp = now;
            self.refresh_interval = refresh_interval;
            return refresh_interval;
        }

        let next_frame = self.last_synced_timestamp + self.refresh_interval;
        if next_frame < now {
            let elapsed_micros = (now - self.base).as_micros() as u64;
            let refresh_micros = self.refresh_interval.as_micros() as u64;
            self.last_synced_timestamp =
                now - Duration::from_micros(elapsed_micros % refresh_micros);
            Duration::ZERO
        } else {
            self.last_synced_timestamp = next_frame;
            next_frame - now
        }
    }
}

fn window_size(
    config: &UiConfig,
    dimensions: Dimensions,
    cell_width: f32,
    cell_height: f32,
    scale_factor: f32,
) -> PhysicalSize<u32> {
    let padding = scale_padding(config.window.padding(1.0), scale_factor);
    let grid_width = cell_width * dimensions.columns.max(MIN_COLUMNS) as f32;
    let grid_height = cell_height * dimensions.lines.max(MIN_SCREEN_LINES) as f32;
    let width = padding.0.mul_add(2., grid_width).floor();
    let height = padding.1.mul_add(2., grid_height).floor();
    PhysicalSize::new(width as u32, height as u32)
}

pub(crate) fn rescale_font_size(
    font_size: crate::config::font::FontSize,
    old_factor: f64,
    new_factor: f64,
) -> crate::config::font::FontSize {
    if old_factor <= 0.0 || new_factor <= 0.0 || old_factor == new_factor {
        return font_size;
    }
    font_size.scale((new_factor / old_factor) as f32)
}

fn scale_padding(logical: (f32, f32), scale_factor: f32) -> (f32, f32) {
    ((logical.0 * scale_factor).floor(), (logical.1 * scale_factor).floor())
}

fn scaled_size_info(
    viewport: PhysicalSize<u32>,
    cell_width: f32,
    cell_height: f32,
    logical_padding: (f32, f32),
    scale_factor: f32,
    dynamic_padding: bool,
) -> SizeInfo {
    let padding = scale_padding(logical_padding, scale_factor);
    SizeInfo::new(
        viewport.width as f32,
        viewport.height as f32,
        cell_width,
        cell_height,
        padding.0,
        padding.1,
        dynamic_padding,
    )
}
