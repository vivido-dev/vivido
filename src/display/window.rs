#[cfg(not(any(target_os = "macos", windows)))]
use winit::platform::startup_notify::{
    self, EventLoopExtStartupNotify, WindowAttributesExtStartupNotify,
};
#[cfg(not(any(target_os = "macos", windows)))]
use winit::window::ActivationToken;

#[cfg(not(any(target_os = "macos", windows)))]
use winit::platform::wayland::WindowAttributesExtWayland;

use std::cell::Cell;
use std::fmt::{self, Display, Formatter};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(target_os = "macos")]
use {
    objc2::{MainThreadMarker, rc::Retained},
    objc2_app_kit::{
        NSBox, NSBoxType, NSColor, NSColorSpace, NSLayoutConstraint, NSTextField, NSTitlePosition,
        NSView, NSWindow, NSWindowOrderingMode, NSWindowStyleMask,
    },
    objc2_foundation::{NSArray, NSString},
    winit::platform::macos::{OptionAsAlt, WindowAttributesExtMacOS, WindowExtMacOS},
};

use bitflags::bitflags;
use winit::dpi::{PhysicalPosition, PhysicalSize};
use winit::event_loop::ActiveEventLoop;
use winit::monitor::MonitorHandle;
#[cfg(windows)]
use winit::platform::windows::{IconExtWindows, WindowAttributesExtWindows};
#[cfg(any(target_os = "macos", windows))]
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::{
    CursorIcon, Fullscreen, ImePurpose, Theme, UserAttentionType, Window as WinitWindow,
    WindowAttributes, WindowId, WindowLevel,
};

use crate::terminal::index::Point;

use crate::cli::WindowOptions;
use crate::config::UiConfig;
use crate::config::window::{Decorations, Identity, WindowConfig};
use crate::display::SizeInfo;
#[cfg(target_os = "macos")]
use crate::display::color::Rgb;

/// This should match the definition of IDI_ICON from `Vivido.rc`.
#[cfg(windows)]
const IDI_ICON: u16 = 0x101;

/// Window errors.
#[derive(Debug)]
pub enum Error {
    /// Error creating the window.
    WindowCreation(winit::error::OsError),
}

/// Result of fallible operations concerning a Window.
type Result<T> = std::result::Result<T, Error>;

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::WindowCreation(err) => err.source(),
        }
    }
}

impl Display for Error {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Error::WindowCreation(err) => write!(f, "Error creating window; {err}"),
        }
    }
}

impl From<winit::error::OsError> for Error {
    fn from(val: winit::error::OsError) -> Self {
        Error::WindowCreation(val)
    }
}

/// Source the renderer should present into.
///
/// A windowed [`Window`] presents through a windowing-system surface; a headless one has no
/// surface at all and the renderer keeps its offscreen target as the final image.
pub enum RenderSource {
    /// Render to a retained native window surface.
    Surface(Arc<WinitWindow>),
    /// Render without a native window.
    Offscreen,
    /// Render inside a host-owned pane.
    Embedded,
}

#[derive(Clone, Copy, Debug)]
/// Cursor and input-method state requested by an embedded terminal pane.
pub struct EmbeddedInputState {
    /// Cursor appearance or current cursor state.
    pub cursor: CursorIcon,
    /// Whether the host should display the pointer cursor.
    pub cursor_visible: bool,
    /// Whether input-method composition is enabled.
    pub ime_allowed: bool,
    /// Physical-pixel rectangle used to position the input-method candidate window.
    pub ime_cursor_area: Option<(PhysicalPosition<f64>, PhysicalSize<f64>)>,
}

/// Input-method rectangle a host last gave its native window.
///
/// A Wayland desktop answers every update with an event. A host that sends an unchanged
/// rectangle after each event therefore never goes idle.
#[derive(Debug, Default)]
pub struct HostImeArea(Cell<Option<(PhysicalPosition<f64>, PhysicalSize<f64>)>>);

impl HostImeArea {
    /// Records the rectangle and returns whether the native window needs it.
    #[must_use]
    pub fn update(&self, position: PhysicalPosition<f64>, size: PhysicalSize<f64>) -> bool {
        let area = Some((position, size));
        self.0.replace(area) != area
    }

    /// Forgets the rectangle. Call this on `Ime::Enabled`, when the desktop has none.
    pub fn reset(&self) {
        self.0.set(None);
    }
}

/// Next identifier handed to a headless window.
///
/// The counter starts with the high bit set so a synthesized id can never collide with one minted
/// by a windowing system, which allocates from the bottom.
static NEXT_HEADLESS_ID: AtomicU64 = AtomicU64::new(1 << 63);

/// State a windowing system would otherwise own on our behalf.
///
/// Geometry and visibility use [`Cell`] to mirror the native setters that take `&self`.
struct HeadlessWindow {
    id: WindowId,
    size: Cell<PhysicalSize<u32>>,
    position: Cell<PhysicalPosition<i32>>,
    visible: Cell<bool>,
    maximized: Cell<bool>,
    fullscreen: Cell<bool>,
    theme: Cell<Option<Theme>>,
    embedded: bool,
}

impl HeadlessWindow {
    fn new(size: PhysicalSize<u32>, theme: Option<Theme>, embedded: bool) -> Self {
        let id = WindowId::from(NEXT_HEADLESS_ID.fetch_add(1, Ordering::Relaxed));
        Self {
            id,
            size: Cell::new(size),
            position: Cell::new(PhysicalPosition::new(0, 0)),
            visible: Cell::new(true),
            maximized: Cell::new(false),
            fullscreen: Cell::new(false),
            theme: Cell::new(theme),
            embedded,
        }
    }
}

/// Where a [`Window`]'s frames go.
enum Backend {
    Winit(Arc<WinitWindow>),
    Headless(HeadlessWindow),
}

impl Backend {
    fn id(&self) -> WindowId {
        match self {
            Self::Winit(window) => window.id(),
            Self::Headless(headless) => headless.id,
        }
    }

    fn inner_size(&self) -> PhysicalSize<u32> {
        match self {
            Self::Winit(window) => window.inner_size(),
            Self::Headless(headless) => headless.size.get(),
        }
    }

    fn outer_position(&self) -> Option<PhysicalPosition<i32>> {
        match self {
            Self::Winit(window) => window.outer_position().ok(),
            Self::Headless(headless) => Some(headless.position.get()),
        }
    }

    fn is_maximized(&self) -> bool {
        match self {
            Self::Winit(window) => window.is_maximized(),
            Self::Headless(headless) => headless.maximized.get(),
        }
    }

    fn is_fullscreen(&self) -> bool {
        match self {
            Self::Winit(window) => window.fullscreen().is_some(),
            Self::Headless(headless) => headless.fullscreen.get(),
        }
    }

    fn winit(&self) -> Option<&Arc<WinitWindow>> {
        match self {
            Self::Winit(window) => Some(window),
            Self::Headless(_) => None,
        }
    }
}

/// A window which can be used for displaying the terminal.
///
/// Wraps the underlying windowing library to provide a stable API in Vivido. A window is either
/// backed by the windowing system or, in headless mode, by nothing at all: it owns its geometry
/// directly. A hosted pane can request attention through its owning toplevel.
pub struct Window {
    /// Flag tracking that we have a frame we can draw.
    pub has_frame: bool,

    /// Cached scale factor for quickly scaling pixel sizes.
    pub scale_factor: f64,

    /// Flag indicating whether redraw was requested.
    pub requested_redraw: bool,

    /// Hold the window when terminal exits.
    pub hold: bool,

    backend: Backend,

    /// Whether top-level window management belongs to an embedding chrome.
    hosted: bool,

    #[cfg(any(target_os = "linux", windows))]
    attention_owner: Option<std::sync::Weak<WinitWindow>>,

    /// Current window title.
    title: String,

    current_mouse_cursor: CursorIcon,
    mouse_visible: bool,
    ime_inhibitor: ImeInhibitor,
    ime_cursor_area: Cell<Option<(PhysicalPosition<f64>, PhysicalSize<f64>)>>,
    terminal_ime_area: Cell<Option<(PhysicalPosition<f64>, PhysicalSize<f64>)>>,
    overlay_ime_area: Cell<Option<(PhysicalPosition<f64>, PhysicalSize<f64>)>>,
    #[cfg(target_os = "macos")]
    tab_shortcut_label: Option<Retained<NSTextField>>,
    #[cfg(target_os = "macos")]
    tab_shortcut: Option<u8>,
    #[cfg(target_os = "macos")]
    titlebar: Titlebar,
    #[cfg(target_os = "macos")]
    initial_background: Cell<bool>,
}

/// Vivido's paint job for the native macOS title bar.
#[cfg(target_os = "macos")]
#[derive(Default)]
struct Titlebar {
    /// Fill drawn behind the transparent system title bar.
    tint: Option<Retained<NSBox>>,

    /// Appearance already applied, so redraws only reach into AppKit when something changed.
    applied: Cell<Option<TitlebarAppearance>>,
}

/// How the title bar should look for a given terminal background.
#[cfg(target_os = "macos")]
#[derive(Clone, Copy, PartialEq, Eq)]
struct TitlebarAppearance {
    background: Rgb,
    alpha: u8,
    theme: Theme,
}

impl Window {
    /// Create a new window.
    ///
    /// This creates a window and fully initializes a window.
    ///
    /// # Errors
    ///
    /// Returns an error if native window or embedding-target initialization fails.
    pub fn new(
        event_loop: &ActiveEventLoop,
        config: &UiConfig,
        identity: &Identity,
        options: &mut WindowOptions,
    ) -> Result<Window> {
        #[cfg(any(target_os = "macos", windows))]
        let hosted = options.parent_window.is_some();
        #[cfg(not(any(target_os = "macos", windows)))]
        let hosted = false;
        let identity = identity.clone();
        let mut window_attributes = Window::get_platform_window(
            &identity,
            &config.window,
            #[cfg(target_os = "macos")]
            &options.window_tabbing_id.take(),
        );

        if let Some(position) = config.window.position {
            window_attributes = window_attributes
                .with_position(PhysicalPosition::<i32>::from((position.x, position.y)));
        }

        #[cfg(not(any(target_os = "macos", windows)))]
        if let Some(token) = options
            .activation_token
            .take()
            .map(ActivationToken::from_raw)
            .or_else(|| event_loop.read_token_from_env())
        {
            log::debug!(event = "window_activation"; "Activating window");
            window_attributes = window_attributes.with_activation_token(token);

            // Remove the token from the env.
            startup_notify::reset_activation_token_env();
        }

        window_attributes = window_attributes
            .with_title(&identity.title)
            .with_theme(initial_theme(config))
            .with_visible(false)
            .with_transparent(true)
            .with_blur(config.window.blur)
            .with_maximized(config.window.maximized())
            .with_fullscreen(config.window.fullscreen())
            .with_window_level(config.window.level.into());

        #[cfg(windows)]
        {
            window_attributes = window_attributes.with_no_redirection_bitmap(true);
        }

        #[cfg(windows)]
        if options.no_activate {
            window_attributes = window_attributes.with_active(false);
        }

        // AppKit can order a child with its visible parent even with `visible = false`.
        // The macOS pane host attaches it only after initialization and placement.
        #[cfg(windows)]
        if let Some(parent) = options.parent_window {
            // SAFETY: `ParentWindowHandle::new` requires the caller to keep the parent alive until
            // after its children. Window creation and all subsequent access happen on this active
            // event-loop thread.
            window_attributes = unsafe { window_attributes.with_parent_window(Some(parent.raw())) };
        }

        let window = Arc::new(event_loop.create_window(window_attributes)?);

        // Text cursor.
        let current_mouse_cursor = CursorIcon::Text;
        window.set_cursor(current_mouse_cursor);

        // Enable IME.
        window.set_ime_allowed(true);
        window.set_ime_purpose(ImePurpose::Terminal);

        // Set initial transparency hint.
        window.set_transparent(config.window_opacity() < 1.);

        #[cfg(target_os = "macos")]
        use_srgb_color_space(&window);

        let scale_factor = window.scale_factor();
        log::info!("Window scale factor: {scale_factor}");
        let result = Self {
            hold: options.terminal_options.hold,
            requested_redraw: false,
            title: identity.title,
            current_mouse_cursor,
            mouse_visible: true,
            has_frame: true,
            scale_factor,
            backend: Backend::Winit(window),
            hosted,
            #[cfg(any(target_os = "linux", windows))]
            attention_owner: None,
            ime_inhibitor: Default::default(),
            ime_cursor_area: Cell::new(None),
            terminal_ime_area: Cell::new(None),
            overlay_ime_area: Cell::new(None),
            #[cfg(target_os = "macos")]
            tab_shortcut_label: None,
            #[cfg(target_os = "macos")]
            tab_shortcut: None,
            #[cfg(target_os = "macos")]
            titlebar: Default::default(),
            #[cfg(target_os = "macos")]
            initial_background: Cell::new(true),
        };
        #[cfg(target_os = "macos")]
        if let Some(window) = result.ns_window() {
            // Native tabs may be ordered before the renderer is ready. Match the terminal's
            // configured fill until its first frame, rather than exposing an empty clear view.
            let background = config.colors.primary.background;
            let fill = NSColor::colorWithSRGBRed_green_blue_alpha(
                f64::from(background.r) / 255.,
                f64::from(background.g) / 255.,
                f64::from(background.b) / 255.,
                f64::from(config.window_opacity()),
            );
            window.setBackgroundColor(Some(&fill));
        }
        Ok(result)
    }

    /// Create a window with no windowing system behind it.
    ///
    /// The window owns its own geometry and scale factor, so it is immediately "mapped" at
    /// `size` and never receives resize, focus, or occlusion events from a compositor.
    pub fn headless(
        config: &UiConfig,
        identity: &Identity,
        options: &WindowOptions,
        size: PhysicalSize<u32>,
        scale_factor: f64,
    ) -> Window {
        let identity = identity.clone();
        let headless = HeadlessWindow::new(size, config.window.theme(), false);
        log::info!("Headless window {:?} at {}x{}", headless.id, size.width, size.height);

        Self {
            hold: options.terminal_options.hold,
            requested_redraw: false,
            title: identity.title,
            current_mouse_cursor: CursorIcon::Text,
            mouse_visible: true,
            has_frame: true,
            scale_factor,
            backend: Backend::Headless(headless),
            hosted: false,
            #[cfg(any(target_os = "linux", windows))]
            attention_owner: None,
            ime_inhibitor: Default::default(),
            ime_cursor_area: Cell::new(None),
            terminal_ime_area: Cell::new(None),
            overlay_ime_area: Cell::new(None),
            #[cfg(target_os = "macos")]
            tab_shortcut_label: None,
            #[cfg(target_os = "macos")]
            tab_shortcut: None,
            #[cfg(target_os = "macos")]
            titlebar: Default::default(),
            #[cfg(target_os = "macos")]
            initial_background: Cell::new(false),
        }
    }

    /// Create a window whose frames are composited into an in-process host surface.
    pub fn embedded(
        config: &UiConfig,
        identity: &Identity,
        options: &WindowOptions,
        size: PhysicalSize<u32>,
        scale_factor: f64,
    ) -> Window {
        let identity = identity.clone();
        let embedded = HeadlessWindow::new(size, config.window.theme(), true);
        log::info!("Embedded window {:?} at {}x{}", embedded.id, size.width, size.height);
        Self {
            hold: options.terminal_options.hold,
            requested_redraw: false,
            title: identity.title,
            current_mouse_cursor: CursorIcon::Text,
            mouse_visible: true,
            has_frame: true,
            scale_factor,
            backend: Backend::Headless(embedded),
            hosted: true,
            #[cfg(any(target_os = "linux", windows))]
            attention_owner: None,
            ime_inhibitor: Default::default(),
            ime_cursor_area: Cell::new(None),
            terminal_ime_area: Cell::new(None),
            overlay_ime_area: Cell::new(None),
            #[cfg(target_os = "macos")]
            tab_shortcut_label: None,
            #[cfg(target_os = "macos")]
            tab_shortcut: None,
            #[cfg(target_os = "macos")]
            titlebar: Default::default(),
            #[cfg(target_os = "macos")]
            initial_background: Cell::new(false),
        }
    }

    /// Whether this window has no windowing system behind it.
    #[inline]
    pub fn is_headless(&self) -> bool {
        matches!(&self.backend, Backend::Headless(window) if !window.embedded)
    }

    #[inline]
    /// Whether this window renders into an embedding host target.
    pub fn is_embedded(&self) -> bool {
        matches!(&self.backend, Backend::Headless(window) if window.embedded)
    }

    /// Whether top-level window operations must be delegated to an embedding chrome.
    #[inline]
    pub fn is_hosted(&self) -> bool {
        self.hosted
    }

    /// Return the cursor and input-method state requested by an embedded pane.
    pub fn embedded_input_state(&self) -> Option<EmbeddedInputState> {
        self.is_embedded().then_some(EmbeddedInputState {
            cursor: self.current_mouse_cursor,
            cursor_visible: self.mouse_visible,
            ime_allowed: self.ime_inhibitor.is_empty(),
            ime_cursor_area: self.ime_cursor_area.get(),
        })
    }

    #[cfg(any(target_os = "linux", windows))]
    pub(crate) fn winit_window(&self) -> Option<&WinitWindow> {
        self.backend.winit().map(AsRef::as_ref)
    }

    #[cfg(any(target_os = "macos", windows))]
    #[inline]
    /// Borrow this window’s native handle.
    ///
    /// # Panics
    ///
    /// Panics if the native backend exists but cannot supply a live window handle.
    pub fn raw_window_handle(&self) -> Option<RawWindowHandle> {
        Some(self.backend.winit()?.window_handle().unwrap().as_raw())
    }

    /// The source the renderer should present into.
    #[inline]
    pub fn render_source(&self) -> RenderSource {
        match &self.backend {
            Backend::Winit(window) => RenderSource::Surface(Arc::clone(window)),
            Backend::Headless(window) if window.embedded => RenderSource::Embedded,
            Backend::Headless(_) => RenderSource::Offscreen,
        }
    }

    #[inline]
    /// Request a physical-pixel content size from the native window manager.
    pub fn request_inner_size(&self, size: PhysicalSize<u32>) {
        match &self.backend {
            Backend::Winit(window) => {
                let _ = window.request_inner_size(size);
            },
            // Nothing can refuse the request, so it takes effect immediately.
            Backend::Headless(headless) => headless.size.set(size),
        }
    }

    #[inline]
    /// Return the current content size in physical pixels.
    pub fn inner_size(&self) -> PhysicalSize<u32> {
        self.backend.inner_size()
    }

    /// Current window scale factor.
    #[inline]
    pub fn scale_factor(&self) -> f64 {
        self.scale_factor
    }

    /// Move the window's outer frame to a physical screen position.
    #[inline]
    pub fn set_outer_position(&self, position: PhysicalPosition<i32>) {
        match &self.backend {
            Backend::Winit(window) => window.set_outer_position(position),
            // Nothing can refuse the request, so it takes effect immediately.
            Backend::Headless(headless) => headless.position.set(position),
        }
    }

    /// Apply host geometry while preserving the requested top-left position.
    pub fn set_geometry(&self, position: PhysicalPosition<i32>, size: PhysicalSize<u32>) {
        // AppKit preserves the bottom-left origin when resizing a borderless NSWindow.
        // Positioning first would shift the top edge by the height delta on macOS.
        self.request_inner_size(size);
        self.set_outer_position(position);
    }

    /// Physical screen position of the window's outer frame.
    ///
    /// [`None`] when the windowing system refuses to report one.
    #[inline]
    pub fn outer_position(&self) -> Option<PhysicalPosition<i32>> {
        self.backend.outer_position()
    }

    #[inline]
    /// Request native window visibility.
    pub fn set_visible(&self, visibility: bool) {
        match &self.backend {
            Backend::Winit(window) => window.set_visible(visibility),
            Backend::Headless(headless) => headless.visible.set(visibility),
        }
    }

    /// Whether the window is currently mapped.
    ///
    /// [`None`] when the windowing system cannot answer.
    #[inline]
    pub fn is_visible(&self) -> Option<bool> {
        match &self.backend {
            Backend::Winit(window) => window.is_visible(),
            Backend::Headless(headless) => Some(headless.visible.get()),
        }
    }

    /// Set the window's stacking level relative to other windows.
    #[inline]
    pub fn set_window_level(&self, level: WindowLevel) {
        if let Some(window) = self.backend.winit() {
            window.set_window_level(level);
        }
    }

    /// Map the window without making it key.
    ///
    /// Winit's `set_visible(true)` is `makeKeyAndOrderFront:`, which steals focus from whichever
    /// application is active. A window used as another application's pane must appear without
    /// taking the keyboard away from the host it is being attached to.
    #[cfg(target_os = "macos")]
    pub fn order_front_without_focus(&self) {
        let Some(window) = self.ns_window() else { return };

        // Ordering a miniaturized window does not remove it from the Dock.
        // Restore its native mapping before applying the host's stacking policy.
        if window.isMiniaturized() {
            window.deminiaturize(None);
        }
        if let Some(parent) = window.parentWindow() {
            // A pane belongs above its host, even when the host is behind another app.
            // `orderFrontRegardless` raises it above that app on every layout refresh.
            window.orderWindow_relativeTo(NSWindowOrderingMode::Above, parent.windowNumber());
        } else {
            window.orderFrontRegardless();
        }
    }

    /// The `NSWindow` this window is drawn into, if a windowing system backs it at all.
    #[cfg(target_os = "macos")]
    fn ns_window(&self) -> Option<Retained<NSWindow>> {
        let Some(RawWindowHandle::AppKit(handle)) = self.raw_window_handle() else { return None };
        assert!(MainThreadMarker::new().is_some());

        // SAFETY: Winit owns this NSView for the lifetime of the live window, and the main-thread
        // assertion above proves this AppKit access is occurring on the main thread.
        unsafe { handle.ns_view.cast::<NSView>().as_ref() }.window()
    }

    #[inline]
    #[cfg(any(unix, windows))]
    /// Request native keyboard focus.
    pub fn focus_window(&self) {
        let Some(window) = self.backend.winit() else { return };

        // Direct focus is intentionally a no-op on Wayland. Winit's attention request uses
        // xdg_activation_v1 to obtain and apply a compositor-approved activation token.
        #[cfg(target_os = "linux")]
        window.request_user_attention(Some(UserAttentionType::Critical));
        window.focus_window();
    }

    /// Set the window title.
    #[inline]
    pub fn set_title(&mut self, title: String) {
        self.title = title;
        if let Some(window) = self.backend.winit() {
            window.set_title(&self.title);
        }
    }

    /// Show `label` as the native title, which macOS also uses as the tab label, without
    /// changing the terminal title that `title` reports.
    #[cfg(target_os = "macos")]
    pub fn show_title(&self, label: &str) {
        if let Some(window) = self.backend.winit()
            && window.title() != label
        {
            window.set_title(label);
        }
    }

    /// Get the window title.
    #[inline]
    pub fn title(&self) -> &str {
        &self.title
    }

    #[inline]
    /// Schedule a native redraw event.
    pub fn request_redraw(&mut self) {
        if !self.requested_redraw {
            self.requested_redraw = true;
            // Headless windows have no windowing system to ask; `requested_redraw` alone is what
            // the headless event loop polls to decide whether to draw.
            if let Some(window) = self.backend.winit() {
                window.request_redraw();
            }
        }
    }

    #[inline]
    /// Request the native pointer cursor shape.
    pub fn set_mouse_cursor(&mut self, cursor: CursorIcon) {
        if cursor != self.current_mouse_cursor {
            self.current_mouse_cursor = cursor;
            if let Some(window) = self.backend.winit() {
                window.set_cursor(cursor);
            }
        }
    }

    /// Set mouse cursor visible.
    pub fn set_mouse_visible(&mut self, visible: bool) {
        if visible != self.mouse_visible {
            self.mouse_visible = visible;
            if let Some(window) = self.backend.winit() {
                window.set_cursor_visible(visible);
            }
        }
    }

    #[inline]
    /// Whether the native pointer cursor is visible.
    pub fn mouse_visible(&self) -> bool {
        self.mouse_visible
    }

    /// Returns the pointer shape requested by native, embedded, or headless rendering.
    pub fn mouse_cursor(&self) -> CursorIcon {
        self.current_mouse_cursor
    }

    #[cfg(not(any(target_os = "macos", windows)))]
    /// Build Wayland window attributes with the configured application identity and decorations.
    pub fn get_platform_window(
        identity: &Identity,
        window_config: &WindowConfig,
    ) -> WindowAttributes {
        WinitWindow::default_attributes()
            .with_name(&identity.class.general, &identity.class.instance)
            .with_decorations(window_config.decorations != Decorations::None)
    }

    #[cfg(windows)]
    /// Build Windows window attributes with configured decorations and application icons.
    pub fn get_platform_window(_: &Identity, window_config: &WindowConfig) -> WindowAttributes {
        let icon = winit::window::Icon::from_resource(IDI_ICON, None);

        WinitWindow::default_attributes()
            .with_decorations(window_config.decorations != Decorations::None)
            .with_window_icon(icon.as_ref().ok().cloned())
            .with_taskbar_icon(icon.ok())
    }

    #[cfg(target_os = "macos")]
    /// Borrow the native window, when this target owns one.
    pub fn get_platform_window(
        _: &Identity,
        window_config: &WindowConfig,
        tabbing_id: &Option<String>,
    ) -> WindowAttributes {
        let mut window =
            WinitWindow::default_attributes().with_option_as_alt(window_config.option_as_alt());

        if let Some(tabbing_id) = tabbing_id {
            window = window.with_tabbing_identifier(tabbing_id);
        }

        match window_config.decorations {
            Decorations::Full => window,
            Decorations::Transparent => window
                .with_title_hidden(true)
                .with_titlebar_transparent(true)
                .with_fullsize_content_view(true),
            Decorations::Buttonless => window
                .with_title_hidden(true)
                .with_titlebar_buttons_hidden(true)
                .with_titlebar_transparent(true)
                .with_fullsize_content_view(true),
            Decorations::None => window.with_titlebar_hidden(true),
        }
    }

    /// Route this hosted pane's bell to its owning toplevel.
    #[cfg(any(target_os = "linux", windows))]
    pub(crate) fn set_attention_owner(&mut self, owner: &Arc<WinitWindow>) {
        self.attention_owner = Some(Arc::downgrade(owner));
    }

    fn attention_window(&self, is_urgent: bool) -> Option<Arc<WinitWindow>> {
        #[cfg(any(target_os = "linux", windows))]
        if let Some(owner) = &self.attention_owner {
            let owner = owner.upgrade()?;
            #[cfg(target_os = "linux")]
            if !is_urgent || owner.has_focus() {
                // Wayland clears urgency when the toplevel gains focus.
                return None;
            }
            #[cfg(windows)]
            if is_urgent && is_foreground_window(&owner) {
                return None;
            }
            return Some(owner);
        }
        #[cfg(not(any(target_os = "linux", windows)))]
        let _ = is_urgent;
        self.backend.winit().cloned()
    }

    /// Request or clear the platform's user-attention indication.
    pub fn set_urgent(&self, is_urgent: bool) {
        let Some(window) = self.attention_window(is_urgent) else { return };
        let attention = if is_urgent { Some(UserAttentionType::Critical) } else { None };

        window.request_user_attention(attention);
        if is_urgent {
            log::debug!(target: "vivido::attention", "Requested critical native attention");
        }
    }

    /// Request attention for a bell from an unfocused terminal.
    pub(crate) fn request_bell_attention(&self, terminal_focused: bool) {
        #[cfg(windows)]
        let terminal_focused = terminal_focused && self.attention_owner.is_none();
        if !terminal_focused {
            self.set_urgent(true);
        }
    }

    /// Return the identifier assigned to this object.
    pub fn id(&self) -> WindowId {
        self.backend.id()
    }

    /// Enable or disable native window transparency.
    pub fn set_transparent(&self, transparent: bool) {
        if let Some(window) = self.backend.winit() {
            window.set_transparent(transparent);
        }
    }

    /// Request native background blur where supported.
    pub fn set_blur(&self, blur: bool) {
        if let Some(window) = self.backend.winit() {
            window.set_blur(blur);
        }
    }

    /// Request a maximized or restored native window.
    pub fn set_maximized(&self, maximized: bool) {
        match &self.backend {
            Backend::Winit(window) => window.set_maximized(maximized),
            Backend::Headless(headless) => headless.maximized.set(maximized),
        }
    }

    /// Request a minimized or restored native window.
    pub fn set_minimized(&self, minimized: bool) {
        if let Some(window) = self.backend.winit() {
            window.set_minimized(minimized);
        }
    }

    /// The native window a modal dialog about this terminal should belong to.
    ///
    /// Hosted panes are children of their host's window and headless windows have none; their
    /// dialogs are modal to the application instead.
    pub fn dialog_owner(&self) -> Option<&dyn winit::raw_window_handle::HasWindowHandle> {
        if self.hosted {
            return None;
        }
        self.backend
            .winit()
            .map(|window| window.as_ref() as &dyn winit::raw_window_handle::HasWindowHandle)
    }

    /// Show progress in this window's taskbar button, returning whether it has one.
    ///
    /// A hosted pane is a child of its host's window and has no button; the host mirrors it.
    #[cfg(windows)]
    pub(crate) fn set_taskbar_progress(
        &self,
        progress: Option<crate::display::progress::Progress>,
    ) -> bool {
        if self.hosted {
            return false;
        }
        let Some(window) = self.backend.winit() else { return false };
        crate::display::progress_indicator::set_taskbar_progress(window.as_ref(), progress);
        true
    }

    /// Whether the native window is currently minimized.
    pub(crate) fn is_minimized(&self) -> bool {
        #[cfg(windows)]
        {
            let Some(RawWindowHandle::Win32(handle)) = self.raw_window_handle() else {
                return false;
            };
            super::windows_live_move::is_minimized(handle.hwnd.get() as *mut std::ffi::c_void)
        }
        #[cfg(not(windows))]
        self.backend.winit().and_then(|window| window.is_minimized()).unwrap_or(false)
    }

    /// Set whether the windowing system may resize the window through user interaction.
    ///
    /// Programmatic resizing keeps working either way; this only removes the system-owned
    /// resize affordances. Embedding hosts call it to keep shell-managed pane geometry out
    /// of the user's hands.
    pub fn set_resizable(&self, resizable: bool) {
        if let Some(window) = self.backend.winit() {
            window.set_resizable(resizable);
        }
    }

    /// Set physical-pixel increments for interactive native window resizing.
    pub fn set_resize_increments(&self, increments: PhysicalSize<f32>) {
        if let Some(window) = self.backend.winit() {
            window.set_resize_increments(Some(increments));
        }
    }

    /// Toggle the window's fullscreen state.
    pub fn toggle_fullscreen(&self) {
        self.set_fullscreen(!self.backend.is_fullscreen());
    }

    /// Toggle the window's maximized state.
    pub fn toggle_maximized(&self) {
        self.set_maximized(!self.backend.is_maximized());
    }

    /// Inform windowing system about presenting to the window.
    ///
    /// Should be called right before presenting the rendered frame to the window surface.
    pub fn pre_present_notify(&self) {
        if let Some(window) = self.backend.winit() {
            window.pre_present_notify();
        }
    }

    /// Retire the startup fill only after a frame has actually reached the surface.
    pub fn did_present(&self) {
        #[cfg(target_os = "macos")]
        if self.initial_background.replace(false)
            && let Some(window) = self.ns_window()
        {
            // A native fill behind a translucent GPU frame would apply opacity twice.
            window.setBackgroundColor(Some(&NSColor::clearColor()));
        }
    }

    /// The desktop appearance the platform reports, or `None` when it reports none.
    pub fn theme(&self) -> Option<Theme> {
        self.backend.winit().and_then(|window| window.theme())
    }

    /// How often the monitor this window is on refreshes, in millihertz.
    pub fn refresh_millihertz(&self) -> Option<u32> {
        self.current_monitor().and_then(|monitor| monitor.refresh_rate_millihertz())
    }

    /// Request the native window decoration theme.
    pub fn set_theme(&self, theme: Option<Theme>) {
        // This drops whatever appearance the title bar tint installed, so let the next frame
        // derive it again from the terminal background that is current by then.
        #[cfg(target_os = "macos")]
        self.titlebar.applied.set(None);

        match &self.backend {
            Backend::Winit(window) => window.set_theme(theme),
            Backend::Headless(headless) => headless.theme.set(theme),
        }
    }

    #[cfg(target_os = "macos")]
    /// Toggle macOS fullscreen without creating a separate space.
    pub fn toggle_simple_fullscreen(&self) {
        let Some(window) = self.backend.winit() else { return };
        self.set_simple_fullscreen(!window.simple_fullscreen());
    }

    #[cfg(target_os = "macos")]
    /// Change which macOS Option keys act as terminal Alt modifiers.
    pub fn set_option_as_alt(&self, option_as_alt: OptionAsAlt) {
        if let Some(window) = self.backend.winit() {
            window.set_option_as_alt(option_as_alt);
        }
    }

    /// Request native fullscreen or windowed presentation.
    pub fn set_fullscreen(&self, fullscreen: bool) {
        match &self.backend {
            Backend::Winit(window) if fullscreen => {
                window.set_fullscreen(Some(Fullscreen::Borderless(None)))
            },
            Backend::Winit(window) => window.set_fullscreen(None),
            // Headless geometry is fixed by the caller; fullscreen is bookkeeping only.
            Backend::Headless(headless) => headless.fullscreen.set(fullscreen),
        }
    }

    /// Return the native monitor currently containing this window, if known.
    pub fn current_monitor(&self) -> Option<MonitorHandle> {
        self.backend.winit()?.current_monitor()
    }

    #[cfg(target_os = "macos")]
    /// Set macOS fullscreen without creating a separate space.
    pub fn set_simple_fullscreen(&self, simple_fullscreen: bool) {
        if let Some(window) = self.backend.winit() {
            window.set_simple_fullscreen(simple_fullscreen);
        }
    }

    /// Set IME inhibitor state and disable IME while any are present.
    ///
    /// IME is re-enabled once all inhibitors are unset.
    pub fn set_ime_inhibitor(&mut self, inhibitor: ImeInhibitor, inhibit: bool) {
        if self.ime_inhibitor.contains(inhibitor) != inhibit {
            self.ime_inhibitor.set(inhibitor, inhibit);
            if let Some(window) = self.backend.winit() {
                window.set_ime_allowed(self.ime_inhibitor.is_empty());
            }
        }
    }

    /// Adjust the IME editor position according to the new location of the cursor.
    pub fn update_ime_position(&self, point: Point<usize>, size: &SizeInfo) {
        let nspot_x = f64::from(size.padding_x() + point.column.0 as f32 * size.cell_width());
        let nspot_y = f64::from(size.padding_y() + point.line as f32 * size.cell_height());

        // NOTE: some compositors don't like excluding too much and try to render popup at the
        // bottom right corner of the provided area, so exclude just the full-width char to not
        // obscure the cursor and not render popup at the end of the window.
        let width = size.cell_width() as f64 * 2.;
        let height = size.cell_height as f64;

        let position = PhysicalPosition::new(nspot_x, nspot_y);
        let size = PhysicalSize::new(width, height);
        self.terminal_ime_area.set(Some((position, size)));
        self.apply_ime_area();
    }

    pub(crate) fn set_overlay_ime_area(
        &self,
        area: Option<(PhysicalPosition<f64>, PhysicalSize<f64>)>,
    ) {
        self.overlay_ime_area.set(area);
        self.apply_ime_area();
    }

    fn apply_ime_area(&self) {
        let area = self.overlay_ime_area.get().or(self.terminal_ime_area.get());
        if self.ime_cursor_area.get() == area {
            return;
        }
        self.ime_cursor_area.set(area);
        let Some((position, size)) = area else {
            return;
        };

        if let Some(window) = self.backend.winit() {
            window.set_ime_cursor_area(position, size);
        }
    }

    /// Last physical editor rectangle sent to the native backend (or cached for an embedded host).
    pub(crate) fn ime_area(&self) -> Option<(bool, PhysicalPosition<f64>, PhysicalSize<f64>)> {
        self.ime_cursor_area
            .get()
            .map(|(position, size)| (self.overlay_ime_area.get().is_some(), position, size))
    }

    /// Disable macOS window shadows.
    ///
    /// This prevents rendering artifacts from showing up when the window is transparent.
    #[cfg(target_os = "macos")]
    pub fn set_has_shadow(&self, has_shadows: bool) {
        let Some(window) = self.ns_window() else { return };

        window.setHasShadow(has_shadows);
    }

    /// Paint the native title bar with the terminal background.
    ///
    /// AppKit fills the title bar with its own material, so a translucent dark terminal ends up
    /// under a light gray strip. Making the bar transparent and filling the area behind it with
    /// the terminal background instead gives the window one color throughout: the fill carries the
    /// configured opacity, and being translucent it picks up the same blurred backdrop as the rest
    /// of the window. The title text and window buttons stay AppKit's, so the window appearance
    /// follows the background's brightness unless the configuration pinned a variant.
    #[cfg(target_os = "macos")]
    pub fn set_titlebar_appearance(&mut self, background: Rgb, opacity: f32, theme: Option<Theme>) {
        let appearance = TitlebarAppearance {
            background,
            alpha: (opacity.clamp(0., 1.) * 255.).round() as u8,
            theme: theme.unwrap_or_else(|| decorations_theme(background)),
        };
        if self.titlebar.applied.replace(Some(appearance)) == Some(appearance) {
            return;
        }

        let Some(mtm) = MainThreadMarker::new() else { return };
        let Some(window) = self.ns_window() else { return };

        // Borderless windows — panes hosted by another shell, `decorations = "None"` — have no
        // title bar to paint.
        if !window.styleMask().contains(NSWindowStyleMask::Titled) {
            return;
        }

        // Going through `set_theme` would discard the appearance recorded just above.
        if let Some(winit) = self.backend.winit() {
            winit.set_theme(Some(appearance.theme));
        }
        window.setTitlebarAppearsTransparent(true);

        let (r, g, b) = background.as_tuple();
        let fill = NSColor::colorWithSRGBRed_green_blue_alpha(
            f64::from(r) / 255.,
            f64::from(g) / 255.,
            f64::from(b) / 255.,
            f64::from(appearance.alpha) / 255.,
        );

        let tint = match &self.titlebar.tint {
            Some(tint) => tint,
            None => {
                let Some(content) = window.contentView() else { return };
                // SAFETY: The content view of a live window is always installed in that window's
                // frame view, and the marker above proves we are on the main thread.
                let Some(frame) = (unsafe { content.superview() }) else { return };

                let tint = NSBox::new(mtm);
                tint.setBoxType(NSBoxType::Custom);
                tint.setTitlePosition(NSTitlePosition::NoTitle);
                tint.setBorderWidth(0.);
                tint.setTranslatesAutoresizingMaskIntoConstraints(false);

                // The title bar belongs to the frame view rather than the content view, so the
                // fill goes there, ordered below everything AppKit draws over it. Pinning its
                // bottom to the content view sizes it to the title bar plus any tab bar, and
                // collapses it to nothing in fullscreen, where the content covers the window.
                frame.addSubview_positioned_relativeTo(&tint, NSWindowOrderingMode::Below, None);
                NSLayoutConstraint::activateConstraints(&NSArray::from_retained_slice(&[
                    tint.topAnchor().constraintEqualToAnchor(&frame.topAnchor()),
                    tint.leadingAnchor().constraintEqualToAnchor(&frame.leadingAnchor()),
                    tint.trailingAnchor().constraintEqualToAnchor(&frame.trailingAnchor()),
                    tint.bottomAnchor().constraintEqualToAnchor(&content.topAnchor()),
                ]));

                self.titlebar.tint.insert(tint)
            },
        };

        tint.setFillColor(&fill);
    }

    /// Synchronize the native tab's right-aligned keyboard shortcut badge.
    #[cfg(target_os = "macos")]
    pub fn refresh_tab_shortcut_badge(&mut self) {
        let Some(mtm) = MainThreadMarker::new() else { return };
        let Some(RawWindowHandle::AppKit(handle)) = self.raw_window_handle() else {
            return;
        };

        // SAFETY: Winit owns this NSView for the lifetime of the live window, and the main-thread
        // marker above proves this AppKit access is occurring on the main thread.
        let view = unsafe { handle.ns_view.cast::<NSView>().as_ref() };
        let Some(window) = view.window() else { return };
        let tab = window.tab();
        let shortcut = window.tabbedWindows().and_then(|windows| {
            let tab_count = windows.len();
            (0..tab_count)
                .find(|&index| {
                    let candidate = windows.objectAtIndex(index);
                    std::ptr::eq(&*candidate, &*window)
                })
                .and_then(|index| tab_shortcut(index, tab_count))
        });

        if self.tab_shortcut == shortcut {
            return;
        }

        let Some(shortcut) = shortcut else {
            tab.setAccessoryView(None);
            self.tab_shortcut = None;
            return;
        };

        let label = match &self.tab_shortcut_label {
            Some(label) => {
                label.setStringValue(&NSString::from_str(&format!("⌘{shortcut}")));
                label
            },
            None => {
                let label = NSTextField::labelWithString(&NSString::from_str("⌘8"), mtm);
                let size = label.intrinsicContentSize();
                label.widthAnchor().constraintEqualToConstant(size.width).setActive(true);
                label.heightAnchor().constraintEqualToConstant(size.height).setActive(true);
                label.setStringValue(&NSString::from_str(&format!("⌘{shortcut}")));
                self.tab_shortcut_label.insert(label)
            },
        };
        tab.setAccessoryView(Some(label));
        self.tab_shortcut = Some(shortcut);
    }

    /// Select tab at the given `index`.
    #[cfg(target_os = "macos")]
    pub fn select_tab_at_index(&self, index: usize) {
        if let Some(window) = self.backend.winit() {
            window.select_tab_at_index(index);
        }
    }

    /// Select the last tab.
    #[cfg(target_os = "macos")]
    pub fn select_last_tab(&self) {
        if let Some(window) = self.backend.winit() {
            window.select_tab_at_index(window.num_tabs() - 1);
        }
    }

    /// Select next tab.
    #[cfg(target_os = "macos")]
    pub fn select_next_tab(&self) {
        if let Some(window) = self.backend.winit() {
            window.select_next_tab();
        }
    }

    /// Select previous tab.
    #[cfg(target_os = "macos")]
    pub fn select_previous_tab(&self) {
        if let Some(window) = self.backend.winit() {
            window.select_previous_tab();
        }
    }

    #[cfg(target_os = "macos")]
    /// Return the native macOS tab-group identifier.
    pub fn tabbing_id(&self) -> String {
        let Some(window) = self.backend.winit() else { return String::new() };
        let identifier = window.tabbing_identifier();
        // AppKit's implicit identifier does not group with the same explicitly assigned string.
        // Make the source explicit too before winit assigns this identifier to the new tab.
        window.set_tabbing_identifier(&identifier);
        identifier
    }
}

bitflags! {
    /// IME inhibition sources.
    #[derive(Default, Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct ImeInhibitor: u8 {
        /// Inhibit composition while the window lacks focus.
        const FOCUS = 1;
        /// Inhibit composition during touch interaction.
        const TOUCH = 1 << 1;
        /// Inhibit composition in vi navigation mode.
        const VI    = 1 << 2;
    }
}

/// Appearance system-drawn decorations should use over `background`.
///
/// Vivido paints the macOS title bar with the terminal background, so AppKit's title text and
/// window buttons have to follow that color rather than the desktop's own appearance.
#[cfg(windows)]
fn is_foreground_window(window: &WinitWindow) -> bool {
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::UI::WindowsAndMessaging::GetForegroundWindow;

    let Ok(handle) = window.window_handle() else { return false };
    let RawWindowHandle::Win32(handle) = handle.as_raw() else { return false };
    // The chrome can own the foreground while its child has keyboard focus.
    // SAFETY: This query borrows no memory; the returned handle is only compared.
    unsafe { GetForegroundWindow() == handle.hwnd.get() as HWND }
}

#[cfg(target_os = "macos")]
fn decorations_theme(background: Rgb) -> Theme {
    if background.brightness() < 0.5 { Theme::Dark } else { Theme::Light }
}

/// Appearance the system window decorations should start out with.
pub fn initial_theme(config: &UiConfig) -> Option<Theme> {
    // Derive the title bar's appearance up front so the first frame does not have to change it.
    #[cfg(target_os = "macos")]
    let derived = Some(decorations_theme(config.colors.primary.background));
    #[cfg(not(target_os = "macos"))]
    let derived: Option<Theme> = None;

    config.window.theme().or(derived)
}

#[cfg(target_os = "macos")]
fn use_srgb_color_space(window: &WinitWindow) {
    let view = match window.window_handle().unwrap().as_raw() {
        RawWindowHandle::AppKit(handle) => {
            assert!(MainThreadMarker::new().is_some());
            // SAFETY: the main-thread assertion holds and winit owns this live NSView for the duration of the call.
            unsafe { handle.ns_view.cast::<NSView>().as_ref() }
        },
        _ => return,
    };

    view.window().unwrap().setColorSpace(Some(&NSColorSpace::sRGBColorSpace()));
}

/// Map a zero-based tab position to its browser-style Command-number shortcut.
#[cfg(any(target_os = "macos", test))]
fn tab_shortcut(index: usize, tab_count: usize) -> Option<u8> {
    const POSITIONAL_SHORTCUTS: [u8; 8] = [1, 2, 3, 4, 5, 6, 7, 8];

    if index >= tab_count {
        None
    } else if let Some(shortcut) = POSITIONAL_SHORTCUTS.get(index) {
        Some(*shortcut)
    } else if index == tab_count - 1 {
        Some(9)
    } else {
        None
    }
}

// Debug omits user content and native resources, and never acquires application locks.
impl std::fmt::Debug for RenderSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RenderSource").finish_non_exhaustive()
    }
}

// Debug omits user content and native resources, and never acquires application locks.
impl std::fmt::Debug for Window {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Window").finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::index::Column;

    #[test]
    fn host_sends_an_ime_area_once_until_it_moves_or_text_input_restarts() {
        let sent = HostImeArea::default();
        let (position, size) = (PhysicalPosition::new(8., 16.), PhysicalSize::new(20., 20.));
        assert!(sent.update(position, size));
        assert!(!sent.update(position, size));
        assert!(sent.update(PhysicalPosition::new(18., 16.), size));
        assert!(sent.update(position, size));
        sent.reset();
        assert!(sent.update(position, size));
    }

    #[test]
    fn overlay_ime_area_survives_terminal_draws_and_restores_latest_terminal_caret() {
        let config = UiConfig::default();
        let window = Window::embedded(
            &config,
            &Identity::default(),
            &WindowOptions::default(),
            PhysicalSize::new(640, 480),
            2.,
        );
        let size = SizeInfo::new(640., 480., 10., 20., 0., 0., false);
        window.update_ime_position(Point::new(0, Column(0)), &size);
        let overlay = (PhysicalPosition::new(120., 160.), PhysicalSize::new(2., 32.));
        window.set_overlay_ime_area(Some(overlay));
        window.update_ime_position(Point::new(2, Column(3)), &size);
        assert_eq!(window.ime_area(), Some((true, overlay.0, overlay.1)));
        assert_eq!(window.embedded_input_state().unwrap().ime_cursor_area, Some(overlay));
        window.set_overlay_ime_area(None);
        assert_eq!(
            window.ime_area(),
            Some((false, PhysicalPosition::new(30., 40.), PhysicalSize::new(20., 20.)))
        );
    }

    #[test]
    fn embedded_window_retains_host_managed_state() {
        let config = UiConfig::default();
        let mut window = Window::embedded(
            &config,
            &Identity::default(),
            &WindowOptions::default(),
            PhysicalSize::new(640, 480),
            2.0,
        );
        assert!(window.is_embedded());
        assert!(!window.is_headless());
        assert!(matches!(window.render_source(), RenderSource::Embedded));

        window.request_inner_size(PhysicalSize::new(320, 200));
        window.set_outer_position(PhysicalPosition::new(10, 20));
        window.set_visible(false);
        window.set_mouse_cursor(CursorIcon::Pointer);
        assert_eq!(window.inner_size(), PhysicalSize::new(320, 200));
        assert_eq!(window.outer_position(), Some(PhysicalPosition::new(10, 20)));
        assert_eq!(window.is_visible(), Some(false));
        let input = window.embedded_input_state().unwrap();
        assert_eq!(input.cursor, CursorIcon::Pointer);
        assert!(input.cursor_visible);
        assert!(input.ime_allowed);
    }

    #[test]
    fn tab_shortcuts_match_positions_through_nine_tabs() {
        for tab_count in 1..=9 {
            for index in 0..tab_count {
                assert_eq!(tab_shortcut(index, tab_count), Some(u8::try_from(index + 1).unwrap()));
            }
        }
    }

    #[test]
    fn tab_shortcuts_use_command_nine_for_last_tab_above_nine() {
        let shortcuts: Vec<_> = (0..12).map(|index| tab_shortcut(index, 12)).collect();

        assert_eq!(
            shortcuts,
            vec![
                Some(1),
                Some(2),
                Some(3),
                Some(4),
                Some(5),
                Some(6),
                Some(7),
                Some(8),
                None,
                None,
                None,
                Some(9),
            ]
        );
    }

    #[test]
    fn tab_shortcuts_reject_empty_and_out_of_range_positions() {
        assert_eq!(tab_shortcut(0, 0), None);
        assert_eq!(tab_shortcut(3, 3), None);
        assert_eq!(tab_shortcut(usize::MAX, usize::MAX), None);
    }

    /// The title bar carries the terminal background, so AppKit's title text and window buttons
    /// have to be legible against that rather than against the desktop's appearance.
    #[cfg(target_os = "macos")]
    #[test]
    fn decorations_follow_the_terminal_background() {
        let mut config = UiConfig::default();

        config.colors.primary.background = Rgb::new(26, 27, 38);
        assert_eq!(initial_theme(&config), Some(Theme::Dark));

        config.colors.primary.background = Rgb::new(247, 245, 238);
        assert_eq!(initial_theme(&config), Some(Theme::Light));
    }

    #[test]
    fn a_configured_decorations_variant_outranks_the_background() {
        let config: UiConfig = toml::from_str(
            r##"
            [window]
            decorations_theme_variant = "Light"

            [colors.primary]
            background = "#1a1b26"
            "##,
        )
        .unwrap();

        assert_eq!(initial_theme(&config), Some(Theme::Light));
    }
}
