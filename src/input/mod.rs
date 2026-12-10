//! Handle input from winit.
//!
//! Certain key combinations should send some escape sequence back to the PTY.
//! In order to figure that out, state about which modifier keys are pressed
//! needs to be tracked. Additionally, we need a bit of a state machine to
//! determine what to do when a non-modifier key is pressed.

use std::borrow::Cow;
use std::cmp::{Ordering, max, min};
use std::collections::HashSet;
use std::ffi::OsStr;
use std::fmt::Debug;
use std::marker::PhantomData;
use std::mem;
use std::time::{Duration, Instant};

use log::debug;
use winit::dpi::PhysicalPosition;
use winit::event::{
    ElementState, Modifiers, MouseButton, MouseScrollDelta, Touch as TouchEvent, TouchPhase,
};
#[cfg(target_os = "macos")]
use winit::event_loop::ActiveEventLoop;
use winit::keyboard::ModifiersState;
#[cfg(target_os = "macos")]
use winit::platform::macos::ActiveEventLoopExtMacOS;
use winit::window::CursorIcon;

use crate::terminal::event::EventListener;
use crate::terminal::grid::{Dimensions, Scroll};
use crate::terminal::index::{Column, Direction, Point, Side};
use crate::terminal::selection::SelectionType;
use crate::terminal::term::{ClipboardType, Term, TermMode};

use crate::clipboard::Clipboard;
#[cfg(target_os = "macos")]
use crate::config::window::Decorations;
use crate::config::{Action, BindingMode, MouseEvent, SearchAction, UiConfig};
use crate::display::hint::HintMatch;
use crate::display::window::{ImeInhibitor, Window};
use crate::display::{Display, SizeInfo};
use crate::event::{ClickState, Event, EventType, Mouse, TouchPurpose, TouchZoom};
use crate::message_bar::{self, Message, MessageType};
use crate::scheduler::{Scheduler, TimerId, Topic};

pub mod keyboard;

/// Font size change interval in px.
pub const FONT_SIZE_STEP: f32 = 1.;

/// Interval for mouse scrolling during selection outside of the boundaries.
const SELECTION_SCROLLING_INTERVAL: Duration = Duration::from_millis(15);

/// Minimum number of pixels at the bottom/top where selection scrolling is performed.
const MIN_SELECTION_SCROLLING_HEIGHT: f64 = 5.;

/// Number of pixels for increasing the selection scrolling speed factor by one.
const SELECTION_SCROLLING_STEP: f64 = 20.;

/// Distance before a touch input is considered a drag.
const MAX_TAP_DISTANCE: f64 = 20.;

/// Maximum delay between two clicks in a double-click or triple-click sequence.
pub(crate) const CLICK_THRESHOLD: Duration = Duration::from_millis(400);

const SELECTION_CLIPBOARDS: [ClipboardType; 2] =
    [ClipboardType::Selection, ClipboardType::Clipboard];

/// Encode clipboard or automation text for the application running on the PTY.
pub(crate) fn encode_paste(text: &str, bracketed: bool) -> Vec<u8> {
    const START: &[u8] = b"\x1b[200~";
    const END: &[u8] = b"\x1b[201~";

    let framing = if bracketed { START.len() + END.len() } else { 0 };
    let mut bytes = Vec::with_capacity(text.len() + framing);
    if bracketed {
        bytes.extend_from_slice(START);
    }

    // Bracketed paste carries text. Plain paste emulates the Enter key (CR).
    let newline = if bracketed { b'\n' } else { b'\r' };
    let mut input = text.bytes().peekable();
    while let Some(byte) = input.next() {
        match byte {
            b'\r' => {
                input.next_if_eq(&b'\n');
                bytes.push(newline);
            },
            b'\n' => bytes.push(newline),
            // ESC could close the paste frame, and some shells end a paste on Ctrl-C.
            0x1b | 0x03 if bracketed => {},
            _ => bytes.push(byte),
        }
    }

    if bracketed {
        bytes.extend_from_slice(END);
    }
    bytes
}

fn next_click_state(mouse: &Mouse, button: MouseButton, point: Point, now: Instant) -> ClickState {
    let elapsed = now.saturating_duration_since(mouse.last_click_timestamp);
    let same_target = mouse.last_click_button == button && mouse.last_click_point == Some(point);

    match mouse.click_state {
        ClickState::Click if same_target && elapsed < CLICK_THRESHOLD => ClickState::DoubleClick,
        ClickState::DoubleClick if same_target && elapsed < CLICK_THRESHOLD => {
            ClickState::TripleClick
        },
        // A fourth click matches no arm and so restarts the sequence at a single click.
        _ => ClickState::Click,
    }
}

fn is_update_notice(message: Option<&Message>) -> bool {
    message.is_some_and(|message| {
        message.ty() == MessageType::Info
            && message.target().map(String::as_str) == Some(crate::event::UPDATE_MESSAGE_TARGET)
    })
}

fn selection_clipboards(button: MouseButton) -> &'static [ClipboardType] {
    match button {
        MouseButton::Left | MouseButton::Right => &SELECTION_CLIPBOARDS,
        _ => &[],
    }
}

fn sgr_mouse_sequence(
    point: Point,
    pixel: Option<(usize, usize)>,
    button: u8,
    state: ElementState,
) -> Vec<u8> {
    let terminator = match state {
        ElementState::Pressed => 'M',
        ElementState::Released => 'm',
    };
    let (x, y) = pixel.map_or_else(
        || (point.column.0.saturating_add(1), point.line.0.max(0) as usize + 1),
        |(x, y)| (x.saturating_add(1), y.saturating_add(1)),
    );
    format!("\x1b[<{};{};{}{}", button, x, y, terminator).into_bytes()
}

fn report_mouse_to_application(mouse_mode: bool, shift: bool) -> bool {
    mouse_mode && !shift
}

/// What a left press that Vivido handles itself does to the selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LeftPress {
    /// Clear the selection and start a new one of this type at the press.
    Start(SelectionType),
    /// Replace the selection with one of this type expanded around the press.
    Expand(SelectionType),
    /// Move the selection's free end to the press, keeping its anchor and type.
    Extend,
    Ignore,
}

/// Decide what a left press does: Shift extends an existing selection, a single click starts a
/// character (or, with Control, block) selection, and double and triple clicks select the word and
/// the logical line under the pointer.
fn left_press(
    click_state: ClickState,
    control: bool,
    shift: bool,
    has_selection: bool,
) -> LeftPress {
    match click_state {
        ClickState::None => LeftPress::Ignore,
        _ if shift && has_selection => LeftPress::Extend,
        ClickState::Click if control => LeftPress::Start(SelectionType::Block),
        ClickState::Click => LeftPress::Start(SelectionType::Simple),
        // Control is reserved for the block selection started on the first click.
        ClickState::DoubleClick | ClickState::TripleClick if control => LeftPress::Ignore,
        ClickState::DoubleClick => LeftPress::Expand(SelectionType::Semantic),
        ClickState::TripleClick => LeftPress::Expand(SelectionType::Lines),
    }
}

/// Processes input from winit.
///
/// An escape sequence may be emitted in case specific keys or key combinations
/// are activated.
pub struct Processor<T: EventListener, A: ActionContext<T>> {
    pub ctx: A,
    modifier_override: Option<ModifiersState>,
    _phantom: PhantomData<T>,
}

pub trait ActionContext<T: EventListener> {
    fn toggle_microphone(&self) {}
    fn next_microphone(&self) {}
    fn write_to_pty<B: Into<Cow<'static, [u8]>>>(&self, _data: B) {}

    /// Returns whether this route prepares native terminal input gestures.
    #[cfg(any(target_os = "macos", windows))]
    fn terminal_input_enabled(&self) -> bool {
        false
    }

    /// Routes an eligible native gesture together with its fallback bytes.
    #[cfg(any(target_os = "macos", windows))]
    fn terminal_gesture(&self, gesture: crate::terminal::event_loop::TerminalGesture) {
        self.write_to_pty(gesture.into_legacy());
    }

    fn mark_dirty(&mut self) {}
    fn size_info(&self) -> SizeInfo;
    fn copy_selection(&mut self, _ty: ClipboardType) {}
    fn start_selection(&mut self, _ty: SelectionType, _point: Point, _side: Side) {}
    fn update_selection(&mut self, _point: Point, _side: Side) {}
    fn clear_selection(&mut self) {}
    fn selection_is_empty(&self) -> bool;
    /// Offer one desktop input event to a producer holding a grant, returning whether it took it.
    ///
    /// The default is "no grant", which is every context that is not a live window.
    fn send_desktop_input(&self, _event: vivid_protocol::input::InputEvent) -> bool {
        false
    }
    fn overlay_keyboard(&self, _event: vivid_protocol::overlay::Event, _escape: bool) -> bool {
        false
    }
    fn overlay_capturing(&self) -> bool {
        false
    }
    /// The cursor the hovered overlay region asks for, if any.
    fn overlay_cursor(&self) -> Option<CursorIcon> {
        None
    }
    fn overlay_pointer(
        &self,
        _x: f64,
        _y: f64,
        _button: Option<(u16, bool)>,
        _modifiers: u32,
        _pressure: Option<f64>,
    ) -> bool {
        false
    }
    fn overlay_wheel(
        &self,
        _x: f64,
        _y: f64,
        _scroll: crate::vivid::overlay::ScrollInput,
        _modifiers: u32,
    ) -> bool {
        false
    }
    /// Route clipboard media to the live file-drop binding, returning whether it took the paste.
    ///
    /// The default is "no binding", which is every context that is not a live window.
    fn paste_clipboard_media(&mut self) -> bool {
        false
    }
    /// Paste text the user took from a clipboard, asking first when it could run commands.
    fn paste_clipboard_text(&mut self, text: &str) {
        self.paste(text, true);
    }
    /// Answer the open clipboard prompt: `true` pastes or allows, `false` cancels or denies.
    fn answer_clipboard_prompt(&mut self, _confirm: bool) {}
    fn mouse_mut(&mut self) -> &mut Mouse;
    fn mouse(&self) -> &Mouse;
    fn touch_purpose(&mut self) -> &mut TouchPurpose;
    fn modifiers(&mut self) -> &mut Modifiers;
    fn scroll(&mut self, _scroll: Scroll) {}
    fn shell_prompt_scroll(&mut self, _direction: Direction) {}
    fn select_shell_output(&mut self) {}
    fn window(&mut self) -> &mut Window;
    fn display(&mut self) -> &mut Display;
    fn terminal(&self) -> &Term<T>;
    fn terminal_mut(&mut self) -> &mut Term<T>;
    fn export_scrollback(&self) {}
    fn spawn_new_instance(&mut self) {}
    #[cfg(any(target_os = "linux", windows))]
    fn shell_action(&mut self, _action: crate::shell::ShellAction) {}
    #[cfg(any(target_os = "linux", windows))]
    fn create_new_tab(&mut self) {}
    #[cfg(target_os = "macos")]
    fn create_new_window(&mut self, _tabbing_id: Option<String>) {}
    #[cfg(not(target_os = "macos"))]
    fn create_new_window(&mut self) {}
    fn change_font_size(&mut self, _delta: f32) {}
    fn reset_font_size(&mut self) {}
    fn terminal_recovery(&mut self) {}
    /// Close this terminal at the user's request, asking first if a program is running.
    fn request_close(&mut self) {}
    fn check_for_updates(&self) {}
    fn install_update(&self) {}
    fn pop_message(&mut self) {}
    fn message(&self) -> Option<&Message>;
    fn config(&self) -> &UiConfig;
    #[cfg(target_os = "macos")]
    fn event_loop(&self) -> Option<&ActiveEventLoop>;
    fn mouse_mode(&self) -> bool;
    fn clipboard_mut(&mut self) -> &mut Clipboard;
    fn scheduler_mut(&mut self) -> &mut Scheduler;
    fn start_search(&mut self, _direction: Direction) {}
    fn confirm_search(&mut self) {}
    fn cancel_search(&mut self) {}
    fn search_input(&mut self, _c: char) {}
    fn search_pop_word(&mut self) {}
    fn search_history_previous(&mut self) {}
    fn search_history_next(&mut self) {}
    fn advance_search_origin(&mut self, _direction: Direction) {}
    fn search_direction(&self) -> Direction;
    fn search_active(&self) -> bool;
    fn on_typing_start(&mut self) {}
    fn hint_input(&mut self, _character: char) {}
    fn trigger_hint(&mut self, _hint: &HintMatch) {}
    fn on_terminal_input_start(&mut self) {}
    fn paste(&mut self, _text: &str, _bracketed: bool) {}
    fn spawn_daemon<I, S>(&self, _program: &str, _args: I)
    where
        I: IntoIterator<Item = S> + Debug + Copy,
        S: AsRef<OsStr>,
    {
    }
}

trait Execute<T: EventListener> {
    fn execute<A: ActionContext<T>>(&self, ctx: &mut A);
}

impl<T: EventListener> Execute<T> for Action {
    #[inline]
    fn execute<A: ActionContext<T>>(&self, ctx: &mut A) {
        match self {
            Action::Esc(s) => ctx.paste(s, false),
            Action::Command(program) => ctx.spawn_daemon(program.program(), program.args()),
            Action::Hint(hint) => {
                ctx.display().hint_state.start(hint.clone());
                ctx.mark_dirty();
            },
            action @ Action::Search(_) if !ctx.search_active() => {
                debug!("Ignoring {action:?}: Search mode inactive");
            },
            Action::Search(SearchAction::SearchFocusNext) => {
                ctx.advance_search_origin(ctx.search_direction());
            },
            Action::Search(SearchAction::SearchFocusPrevious) => {
                let direction = ctx.search_direction().opposite();
                ctx.advance_search_origin(direction);
            },
            Action::Search(SearchAction::SearchConfirm) => ctx.confirm_search(),
            Action::Search(SearchAction::SearchCancel) => ctx.cancel_search(),
            Action::Search(SearchAction::SearchClear) => {
                let direction = ctx.search_direction();
                ctx.cancel_search();
                ctx.start_search(direction);
            },
            Action::Search(SearchAction::SearchDeleteWord) => ctx.search_pop_word(),
            Action::Search(SearchAction::SearchHistoryPrevious) => ctx.search_history_previous(),
            Action::Search(SearchAction::SearchHistoryNext) => ctx.search_history_next(),
            Action::SearchForward => ctx.start_search(Direction::Right),
            Action::SearchBackward => ctx.start_search(Direction::Left),
            Action::Copy => ctx.copy_selection(ClipboardType::Clipboard),
            #[cfg(not(any(target_os = "macos", windows)))]
            Action::CopySelection => ctx.copy_selection(ClipboardType::Selection),
            Action::ClearSelection => ctx.clear_selection(),
            Action::Paste if !ctx.paste_clipboard_media() => {
                if let Some(text) = ctx.clipboard_mut().load(ClipboardType::Clipboard) {
                    ctx.paste_clipboard_text(&text);
                }
            },
            // Clipboard media took the paste and routed it to a file-drop binding.
            Action::Paste => {},
            Action::PasteSelection => {
                if let Some(text) = ctx.clipboard_mut().load(ClipboardType::Selection) {
                    ctx.paste_clipboard_text(&text);
                }
            },
            #[cfg(any(target_os = "linux", windows))]
            Action::ToggleFullscreen if ctx.window().is_hosted() => {
                ctx.shell_action(crate::shell::ShellAction::ToggleFullscreen);
            },
            Action::ToggleFullscreen => ctx.window().toggle_fullscreen(),
            Action::ToggleMicrophone => ctx.toggle_microphone(),
            Action::NextMicrophone => ctx.next_microphone(),
            #[cfg(any(target_os = "linux", windows))]
            Action::ToggleMaximized if ctx.window().is_hosted() => {
                ctx.shell_action(crate::shell::ShellAction::ToggleMaximized);
            },
            Action::ToggleMaximized => ctx.window().toggle_maximized(),
            #[cfg(target_os = "macos")]
            Action::ToggleSimpleFullscreen => ctx.window().toggle_simple_fullscreen(),
            #[cfg(target_os = "macos")]
            Action::Hide => {
                if let Some(event_loop) = ctx.event_loop() {
                    event_loop.hide_application();
                }
            },
            #[cfg(target_os = "macos")]
            Action::HideOtherApplications => {
                if let Some(event_loop) = ctx.event_loop() {
                    event_loop.hide_other_applications();
                }
            },
            #[cfg(any(target_os = "linux", windows))]
            Action::Hide if ctx.window().is_hosted() => {
                ctx.shell_action(crate::shell::ShellAction::Hide);
            },
            #[cfg(not(target_os = "macos"))]
            Action::Hide => ctx.window().set_visible(false),
            #[cfg(any(target_os = "linux", windows))]
            Action::Minimize if ctx.window().is_hosted() => {
                ctx.shell_action(crate::shell::ShellAction::Minimize);
            },
            Action::Minimize => ctx.window().set_minimized(true),
            Action::Quit => ctx.request_close(),
            Action::ToggleCommandPalette => {
                if ctx.display().command_palette().is_some() {
                    ctx.display().close_command_palette();
                } else {
                    // One modal input at a time: the palette takes over from an open search.
                    if ctx.search_active() {
                        ctx.cancel_search();
                    }
                    let entries = crate::command_palette::entries(ctx.config());
                    ctx.display().open_command_palette(entries);
                }
                ctx.mark_dirty();
            },
            Action::IncreaseFontSize => ctx.change_font_size(FONT_SIZE_STEP),
            Action::DecreaseFontSize => ctx.change_font_size(-FONT_SIZE_STEP),
            Action::ResetFontSize => ctx.reset_font_size(),
            Action::TerminalRecovery => ctx.terminal_recovery(),
            Action::CheckForUpdates => ctx.check_for_updates(),
            Action::ScrollPageUp
            | Action::ScrollPageDown
            | Action::ScrollHalfPageUp
            | Action::ScrollHalfPageDown => {
                let term = ctx.terminal_mut();
                let scroll = match self {
                    Action::ScrollPageUp => Scroll::PageUp,
                    Action::ScrollPageDown => Scroll::PageDown,
                    Action::ScrollHalfPageUp => Scroll::Delta(term.screen_lines() as i32 / 2),
                    Action::ScrollHalfPageDown => Scroll::Delta(-(term.screen_lines() as i32 / 2)),
                    _ => unreachable!(),
                };
                ctx.scroll(scroll);
            },
            Action::ScrollLineUp => ctx.scroll(Scroll::Delta(1)),
            Action::ScrollLineDown => ctx.scroll(Scroll::Delta(-1)),
            Action::ScrollToTop => ctx.scroll(Scroll::Top),
            Action::ScrollToBottom => ctx.scroll(Scroll::Bottom),
            Action::ScrollToPreviousPrompt => ctx.shell_prompt_scroll(Direction::Left),
            Action::ScrollToNextPrompt => ctx.shell_prompt_scroll(Direction::Right),
            Action::SelectCommandOutput => ctx.select_shell_output(),
            Action::ExportScrollback => ctx.export_scrollback(),
            Action::ClearHistory => ctx.terminal_mut().clear_buffer(),
            Action::ClearLogNotice => ctx.pop_message(),
            #[cfg(any(target_os = "linux", windows))]
            Action::CreateNewWindow if ctx.window().is_hosted() => ctx.create_new_tab(),
            #[cfg(not(target_os = "macos"))]
            Action::CreateNewWindow => ctx.create_new_window(),
            Action::SpawnNewInstance => ctx.spawn_new_instance(),
            #[cfg(target_os = "macos")]
            Action::CreateNewWindow => ctx.create_new_window(None),
            // Tabs on macOS are not possible without decorations.
            #[cfg(target_os = "macos")]
            Action::CreateNewTab if ctx.config().window.decorations != Decorations::None => {
                let tabbing_id = Some(ctx.window().tabbing_id());
                ctx.create_new_window(tabbing_id);
            },
            #[cfg(target_os = "macos")]
            Action::CreateNewTab => (),
            #[cfg(any(target_os = "linux", windows))]
            Action::CreateNewTab if ctx.window().is_hosted() => ctx.create_new_tab(),
            #[cfg(any(target_os = "linux", windows))]
            Action::CreateNewTab => ctx.create_new_window(),
            #[cfg(any(target_os = "linux", windows))]
            Action::SelectNextTab if ctx.window().is_hosted() => {
                ctx.shell_action(crate::shell::ShellAction::SelectNextTab);
            },
            #[cfg(any(target_os = "linux", windows))]
            Action::SelectPreviousTab if ctx.window().is_hosted() => {
                ctx.shell_action(crate::shell::ShellAction::SelectPreviousTab);
            },
            #[cfg(any(target_os = "linux", windows))]
            Action::SelectTab1 if ctx.window().is_hosted() => {
                ctx.shell_action(crate::shell::ShellAction::SelectTab(0));
            },
            #[cfg(any(target_os = "linux", windows))]
            Action::SelectTab2 if ctx.window().is_hosted() => {
                ctx.shell_action(crate::shell::ShellAction::SelectTab(1));
            },
            #[cfg(any(target_os = "linux", windows))]
            Action::SelectTab3 if ctx.window().is_hosted() => {
                ctx.shell_action(crate::shell::ShellAction::SelectTab(2));
            },
            #[cfg(any(target_os = "linux", windows))]
            Action::SelectTab4 if ctx.window().is_hosted() => {
                ctx.shell_action(crate::shell::ShellAction::SelectTab(3));
            },
            #[cfg(any(target_os = "linux", windows))]
            Action::SelectTab5 if ctx.window().is_hosted() => {
                ctx.shell_action(crate::shell::ShellAction::SelectTab(4));
            },
            #[cfg(any(target_os = "linux", windows))]
            Action::SelectTab6 if ctx.window().is_hosted() => {
                ctx.shell_action(crate::shell::ShellAction::SelectTab(5));
            },
            #[cfg(any(target_os = "linux", windows))]
            Action::SelectTab7 if ctx.window().is_hosted() => {
                ctx.shell_action(crate::shell::ShellAction::SelectTab(6));
            },
            #[cfg(any(target_os = "linux", windows))]
            Action::SelectTab8 if ctx.window().is_hosted() => {
                ctx.shell_action(crate::shell::ShellAction::SelectTab(7));
            },
            #[cfg(any(target_os = "linux", windows))]
            Action::SelectTab9 if ctx.window().is_hosted() => {
                ctx.shell_action(crate::shell::ShellAction::SelectTab(8));
            },
            #[cfg(any(target_os = "linux", windows))]
            Action::SelectLastTab if ctx.window().is_hosted() => {
                ctx.shell_action(crate::shell::ShellAction::SelectLastTab);
            },
            #[cfg(target_os = "macos")]
            Action::SelectNextTab => ctx.window().select_next_tab(),
            #[cfg(target_os = "macos")]
            Action::SelectPreviousTab => ctx.window().select_previous_tab(),
            #[cfg(target_os = "macos")]
            Action::SelectTab1 => ctx.window().select_tab_at_index(0),
            #[cfg(target_os = "macos")]
            Action::SelectTab2 => ctx.window().select_tab_at_index(1),
            #[cfg(target_os = "macos")]
            Action::SelectTab3 => ctx.window().select_tab_at_index(2),
            #[cfg(target_os = "macos")]
            Action::SelectTab4 => ctx.window().select_tab_at_index(3),
            #[cfg(target_os = "macos")]
            Action::SelectTab5 => ctx.window().select_tab_at_index(4),
            #[cfg(target_os = "macos")]
            Action::SelectTab6 => ctx.window().select_tab_at_index(5),
            #[cfg(target_os = "macos")]
            Action::SelectTab7 => ctx.window().select_tab_at_index(6),
            #[cfg(target_os = "macos")]
            Action::SelectTab8 => ctx.window().select_tab_at_index(7),
            #[cfg(target_os = "macos")]
            Action::SelectTab9 => ctx.window().select_tab_at_index(8),
            #[cfg(target_os = "macos")]
            Action::SelectLastTab => ctx.window().select_last_tab(),
            _ => (),
        }
    }
}

impl<T: EventListener, A: ActionContext<T>> Processor<T, A> {
    pub fn new(ctx: A) -> Self {
        Self { ctx, modifier_override: None, _phantom: Default::default() }
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn execute_action(&mut self, action: &Action) {
        action.execute(&mut self.ctx);
    }

    /// Temporarily use a neutral automation modifier state without changing physical key state.
    #[cfg(any(unix, windows))]
    pub fn set_modifier_override(&mut self, modifiers: ModifiersState) {
        self.modifier_override = Some(modifiers);
    }

    fn modifiers_state(&mut self) -> ModifiersState {
        self.modifier_override.unwrap_or_else(|| self.ctx.modifiers().state())
    }

    #[inline]
    pub fn mouse_moved(&mut self, position: PhysicalPosition<f64>) {
        let size_info = self.ctx.size_info();
        let scrollbar_scale = self.ctx.display().window.scale_factor as f32;

        // A scrollbar drag owns the pointer: track it ahead of pane overlays so a host
        // gesture never leaks into producer UI mid-drag.
        if self.ctx.display().scrollbar.dragging() {
            let x = position.x.max(0.) as usize;
            let y = position.y.max(0.) as usize;
            self.ctx.mouse_mut().x = x;
            self.ctx.mouse_mut().y = y;
            if let Some(target) =
                self.ctx.display().scrollbar.drag_target(&size_info, scrollbar_scale, y as f32)
            {
                let current = self.ctx.terminal().grid().display_offset();
                if target != current {
                    self.ctx.scroll(Scroll::Delta(target as i32 - current as i32));
                }
            }
            return;
        }

        let (raw_x, raw_y): (i32, i32) = position.into();
        let x = raw_x.clamp(0, size_info.width() as i32 - 1) as usize;
        let y = raw_y.clamp(0, size_info.height() as i32 - 1) as usize;

        // The wider invisible interaction strip is host chrome. Keep pointer motion in it away
        // from terminal selection, application mouse reporting, and producer overlays. An overlay
        // which already owns a gesture keeps its capture until release.
        let scrollbar_inside = !self.ctx.overlay_capturing()
            && self.ctx.display().scrollbar.contains_point(
                &size_info,
                scrollbar_scale,
                position.x as f32,
                position.y as f32,
            );
        let scrollbar_hover_changed =
            self.ctx.display().scrollbar.set_hover(Instant::now(), scrollbar_inside);
        if scrollbar_hover_changed {
            self.ctx.mark_dirty();
            // The frame pump may be idle in quiescence; a bare dirty flag waits for a frame
            // timer that is not scheduled, so request the redraw explicitly.
            self.ctx.window().request_redraw();
        }
        if scrollbar_inside {
            let mouse = self.ctx.mouse_mut();
            mouse.x = x;
            mouse.y = y;
            mouse.inside_text_area = false;
            mouse.hint_highlight_dirty = true;
            mouse.block_hint_launcher = true;
            self.ctx.window().set_mouse_cursor(CursorIcon::Default);
            return;
        }

        let overlay_modifiers = crate::vivid::hid::modifiers(self.ctx.modifiers().state());
        if (size_info.contains_point(position.x.max(0.) as usize, position.y.max(0.) as usize)
            || self.ctx.overlay_capturing())
            && self.ctx.overlay_pointer(position.x, position.y, None, overlay_modifiers, None)
        {
            self.ctx.mouse_mut().x = position.x.max(0.) as usize;
            self.ctx.mouse_mut().y = position.y.max(0.) as usize;
            return;
        }

        let old_pixel = (self.ctx.mouse().x, self.ctx.mouse().y);

        let lmb_pressed = self.ctx.mouse().left_button_state == ElementState::Pressed;
        let rmb_pressed = self.ctx.mouse().right_button_state == ElementState::Pressed;
        if !self.ctx.selection_is_empty() && (lmb_pressed || rmb_pressed) {
            self.update_selection_scrolling(raw_y);
        }

        let display_offset = self.ctx.terminal().grid().display_offset();
        let old_point = self.ctx.mouse().point(&size_info, display_offset);

        self.ctx.mouse_mut().x = x;
        self.ctx.mouse_mut().y = y;

        let inside_text_area = size_info.contains_point(x, y);
        let cell_side = self.cell_side(x);

        let point = self.ctx.mouse().point(&size_info, display_offset);
        let cell_changed = old_point != point;
        let pixel_mouse =
            self.ctx.terminal().mode().contains(TermMode::SGR_MOUSE | TermMode::SGR_PIXEL_MOUSE);
        let pixel_changed = old_pixel != (x, y);

        // If the mouse hasn't changed cells, do nothing.
        if !(cell_changed || pixel_mouse && pixel_changed)
            && self.ctx.mouse().cell_side == cell_side
            && self.ctx.mouse().inside_text_area == inside_text_area
        {
            return;
        }

        self.ctx.mouse_mut().inside_text_area = inside_text_area;
        self.ctx.mouse_mut().cell_side = cell_side;

        // Update mouse state and check for URL change.
        let mouse_state = self.cursor_state();
        self.ctx.window().set_mouse_cursor(mouse_state);

        // Prompt hint highlight update.
        self.ctx.mouse_mut().hint_highlight_dirty = true;

        // Don't launch URLs if mouse has moved.
        self.ctx.mouse_mut().block_hint_launcher = true;

        if self.ctx.mouse().pressed_hint.is_some() {
            return;
        }

        if (lmb_pressed || rmb_pressed)
            && (self.modifiers_state().shift_key() || !self.ctx.mouse_mode())
        {
            self.ctx.update_selection(point, cell_side);
        } else if (cell_changed || pixel_mouse)
            && self.ctx.terminal().mode().intersects(TermMode::MOUSE_MOTION | TermMode::MOUSE_DRAG)
        {
            if lmb_pressed {
                self.mouse_report(32, ElementState::Pressed);
            } else if self.ctx.mouse().middle_button_state == ElementState::Pressed {
                self.mouse_report(33, ElementState::Pressed);
            } else if self.ctx.mouse().right_button_state == ElementState::Pressed {
                self.mouse_report(34, ElementState::Pressed);
            } else if self.ctx.terminal().mode().contains(TermMode::MOUSE_MOTION) {
                self.mouse_report(35, ElementState::Pressed);
            }
        }
    }

    /// Check which side of a cell an X coordinate lies on.
    fn cell_side(&self, x: usize) -> Side {
        let size_info = self.ctx.size_info();

        let cell_x =
            x.saturating_sub(size_info.padding_x() as usize) % size_info.cell_width() as usize;
        let half_cell_width = (size_info.cell_width() / 2.0) as usize;

        let additional_padding =
            (size_info.width() - size_info.padding_x() * 2.) % size_info.cell_width();
        let end_of_grid = size_info.width() - size_info.padding_x() - additional_padding;

        if cell_x > half_cell_width
            // Edge case when mouse leaves the window.
            || x as f32 >= end_of_grid
        {
            Side::Right
        } else {
            Side::Left
        }
    }

    fn mouse_report(&mut self, button: u8, state: ElementState) {
        let display_offset = self.ctx.terminal().grid().display_offset();
        let point = self.ctx.mouse().point(&self.ctx.size_info(), display_offset);

        // Assure the mouse point is not in the scrollback.
        if point.line < 0 {
            return;
        }

        // Calculate modifiers value.
        let mut mods = 0;
        let modifiers = self.modifiers_state();
        if modifiers.shift_key() {
            mods += 4;
        }
        if modifiers.alt_key() {
            mods += 8;
        }
        if modifiers.control_key() {
            mods += 16;
        }

        // Report mouse events.
        if self.ctx.terminal().mode().contains(TermMode::SGR_MOUSE) {
            self.sgr_mouse_report(point, button + mods, state);
        } else if let ElementState::Released = state {
            self.normal_mouse_report(point, 3 + mods);
        } else {
            self.normal_mouse_report(point, button + mods);
        }
    }

    fn normal_mouse_report(&mut self, point: Point, button: u8) {
        let Point { line, column } = point;
        let utf8 = self.ctx.terminal().mode().contains(TermMode::UTF8_MOUSE);

        let max_point = if utf8 { 2015 } else { 223 };

        if line >= max_point || column >= max_point {
            return;
        }

        let mut msg = vec![b'\x1b', b'[', b'M', 32 + button];

        let mouse_pos_encode = |pos: usize| -> Vec<u8> {
            let pos = 32 + 1 + pos;
            let first = 0xC0 + pos / 64;
            let second = 0x80 + (pos & 63);
            vec![first as u8, second as u8]
        };

        if utf8 && column >= Column(95) {
            msg.append(&mut mouse_pos_encode(column.0));
        } else {
            msg.push(32 + 1 + column.0 as u8);
        }

        if utf8 && line >= 95 {
            msg.append(&mut mouse_pos_encode(line.0 as usize));
        } else {
            msg.push(32 + 1 + line.0 as u8);
        }

        self.ctx.write_to_pty(msg);
    }

    fn sgr_mouse_report(&mut self, point: Point, button: u8, state: ElementState) {
        let mode = self.ctx.terminal().mode();
        let pixel = if mode.contains(TermMode::SGR_PIXEL_MOUSE) {
            Some((self.ctx.mouse().x, self.ctx.mouse().y))
        } else {
            None
        };
        self.ctx.write_to_pty(sgr_mouse_sequence(point, pixel, button, state));
    }

    fn pointer_hint(&mut self) -> Option<HintMatch> {
        let mods = self.modifiers_state();
        if !self.ctx.mouse().inside_text_area || !self.ctx.selection_is_empty() {
            return None;
        }
        let term = self.ctx.terminal();
        let point = self.ctx.mouse().point(&self.ctx.size_info(), term.grid().display_offset());
        crate::display::hint::highlighted_at(term, self.ctx.config(), point, mods)
    }

    fn on_mouse_press(&mut self, button: MouseButton) {
        // Handle mouse mode.
        if report_mouse_to_application(self.ctx.mouse_mode(), self.modifiers_state().shift_key()) {
            self.ctx.mouse_mut().click_state = ClickState::None;

            let code = match button {
                MouseButton::Left => 0,
                MouseButton::Middle => 1,
                MouseButton::Right => 2,
                // Can't properly report more than three buttons..
                MouseButton::Back | MouseButton::Forward | MouseButton::Other(_) => return,
            };

            self.mouse_report(code, ElementState::Pressed);
        } else {
            // Load mouse point, treating message bar and padding as the closest cell.
            let display_offset = self.ctx.terminal().grid().display_offset();
            let point = self.ctx.mouse().point(&self.ctx.size_info(), display_offset);

            // Update click state before processing the press, so the second click can expand the
            // selection immediately.
            let now = Instant::now();
            let click_state = next_click_state(self.ctx.mouse(), button, point, now);

            let mouse = self.ctx.mouse_mut();
            mouse.last_click_timestamp = now;
            mouse.last_click_button = button;
            mouse.last_click_point = Some(point);
            mouse.click_state = click_state;

            if let MouseButton::Left = button {
                self.on_left_click(point)
            }
        }
    }

    /// Handle left click selection.
    fn on_left_click(&mut self, point: Point) {
        let side = self.ctx.mouse().cell_side;
        let modifiers = self.modifiers_state();
        let press = left_press(
            self.ctx.mouse().click_state,
            modifiers.control_key(),
            modifiers.shift_key(),
            !self.ctx.selection_is_empty(),
        );

        match press {
            LeftPress::Start(ty) => {
                // Don't launch URLs if this click cleared the selection.
                self.ctx.mouse_mut().block_hint_launcher = !self.ctx.selection_is_empty();
                self.ctx.clear_selection();
                self.ctx.start_selection(ty, point, side);
            },
            LeftPress::Expand(ty) => {
                self.ctx.mouse_mut().block_hint_launcher = true;
                self.ctx.start_selection(ty, point, side);
            },
            LeftPress::Extend => {
                let mouse = self.ctx.mouse_mut();
                mouse.block_hint_launcher = true;
                // A quick click after this one starts afresh instead of selecting a word.
                mouse.click_state = ClickState::None;
                self.ctx.update_selection(point, side);
            },
            LeftPress::Ignore => (),
        }
    }

    fn on_mouse_release(&mut self, button: MouseButton) {
        if report_mouse_to_application(self.ctx.mouse_mode(), self.modifiers_state().shift_key()) {
            let code = match button {
                MouseButton::Left => 0,
                MouseButton::Middle => 1,
                MouseButton::Right => 2,
                // Can't properly report more than three buttons.
                MouseButton::Back | MouseButton::Forward | MouseButton::Other(_) => return,
            };
            self.mouse_report(code, ElementState::Released);
            return;
        }

        // Trigger hints highlighted by the mouse.
        if button == MouseButton::Left
            && let Some(hint) = self.pointer_hint()
        {
            self.ctx.trigger_hint(&hint);
        }

        let timer_id = TimerId::new(Topic::SelectionScrolling, self.ctx.window().id());
        self.ctx.scheduler_mut().unschedule(timer_id);

        // Copy selection on release, to prevent flooding the display server.
        for &clipboard_type in selection_clipboards(button) {
            self.ctx.copy_selection(clipboard_type);
        }
    }

    pub fn mouse_wheel_input(&mut self, delta: MouseScrollDelta, phase: TouchPhase) {
        let overlay_modifiers = crate::vivid::hid::modifiers(self.ctx.modifiers().state());
        let (dx, dy, precise) = match delta {
            MouseScrollDelta::LineDelta(x, y) => (
                f64::from(x * self.ctx.size_info().cell_width()),
                f64::from(y * self.ctx.size_info().cell_height()),
                false,
            ),
            MouseScrollDelta::PixelDelta(position) => (position.x, position.y, true),
        };
        let scroll = crate::vivid::overlay::ScrollInput {
            dx,
            dy,
            precise,
            phase: match phase {
                TouchPhase::Started => vivid_protocol::overlay::ScrollPhase::Began,
                TouchPhase::Moved => vivid_protocol::overlay::ScrollPhase::Changed,
                TouchPhase::Ended => vivid_protocol::overlay::ScrollPhase::Ended,
                TouchPhase::Cancelled => vivid_protocol::overlay::ScrollPhase::Cancelled,
            },
        };
        if self.ctx.overlay_wheel(
            self.ctx.mouse().x as f64,
            self.ctx.mouse().y as f64,
            scroll,
            overlay_modifiers,
        ) {
            return;
        }
        let multiplier = self.ctx.config().scrolling.multiplier;
        match delta {
            MouseScrollDelta::LineDelta(columns, lines) => {
                let new_scroll_px_x = columns * self.ctx.size_info().cell_width();
                let new_scroll_px_y = lines * self.ctx.size_info().cell_height();
                self.scroll_terminal(
                    new_scroll_px_x as f64,
                    new_scroll_px_y as f64,
                    multiplier as f64,
                );
            },
            MouseScrollDelta::PixelDelta(mut lpos) => {
                match phase {
                    TouchPhase::Started => {
                        // Reset offset to zero.
                        self.ctx.mouse_mut().accumulated_scroll = Default::default();
                    },
                    TouchPhase::Moved => {
                        // When the angle between (x, 0) and (x, y) is lower than ~25 degrees
                        // (cosine is larger that 0.9) we consider this scrolling as horizontal.
                        if lpos.x.abs() / lpos.x.hypot(lpos.y) > 0.9 {
                            lpos.y = 0.;
                        } else {
                            lpos.x = 0.;
                        }

                        self.scroll_terminal(lpos.x, lpos.y, multiplier as f64);
                    },
                    _ => (),
                }
            },
        }
    }

    fn scroll_terminal(&mut self, new_scroll_x_px: f64, new_scroll_y_px: f64, multiplier: f64) {
        const MOUSE_WHEEL_UP: u8 = 64;
        const MOUSE_WHEEL_DOWN: u8 = 65;
        const MOUSE_WHEEL_LEFT: u8 = 66;
        const MOUSE_WHEEL_RIGHT: u8 = 67;

        let width = f64::from(self.ctx.size_info().cell_width());
        let height = f64::from(self.ctx.size_info().cell_height());

        let multiplier = if self.ctx.mouse_mode() { 1. } else { multiplier };

        self.ctx.mouse_mut().accumulated_scroll.x += new_scroll_x_px * multiplier;
        self.ctx.mouse_mut().accumulated_scroll.y += new_scroll_y_px * multiplier;

        let lines = (self.ctx.mouse().accumulated_scroll.y / height).abs() as usize;
        let columns = (self.ctx.mouse().accumulated_scroll.x / width).abs() as usize;

        let is_scroll_up = new_scroll_y_px > 0.;
        let event = if is_scroll_up { MouseEvent::WheelUp } else { MouseEvent::WheelDown };

        if lines != 0 && self.process_mouse_bindings(event) {
            // Repeat for remaining number of lines.
            for _ in 1..lines {
                self.process_mouse_bindings(event);
            }
        } else if self.ctx.mouse_mode() {
            let code = if is_scroll_up { MOUSE_WHEEL_UP } else { MOUSE_WHEEL_DOWN };
            for _ in 0..lines {
                self.mouse_report(code, ElementState::Pressed);
            }

            let code = if new_scroll_x_px > 0. { MOUSE_WHEEL_LEFT } else { MOUSE_WHEEL_RIGHT };
            for _ in 0..columns {
                self.mouse_report(code, ElementState::Pressed);
            }
        } else if self
            .ctx
            .terminal()
            .mode()
            .contains(TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL)
            && !self.modifiers_state().shift_key()
        {
            // The chars here are the same as for the respective arrow keys.
            let line_cmd = if is_scroll_up { b'A' } else { b'B' };
            let column_cmd = if new_scroll_x_px > 0. { b'D' } else { b'C' };

            let mut content = Vec::with_capacity(3 * (lines + columns));

            for _ in 0..lines {
                content.push(0x1b);
                content.push(b'O');
                content.push(line_cmd);
            }

            for _ in 0..columns {
                content.push(0x1b);
                content.push(b'O');
                content.push(column_cmd);
            }

            self.ctx.write_to_pty(content);
        } else if lines != 0 {
            let lines = if is_scroll_up { lines as i32 } else { -(lines as i32) };
            self.ctx.scroll(Scroll::Delta(lines));
        }

        self.ctx.mouse_mut().accumulated_scroll.x %= width;
        self.ctx.mouse_mut().accumulated_scroll.y %= height;
    }

    pub fn on_focus_change(&mut self, is_focused: bool) {
        if self.ctx.terminal().mode().contains(TermMode::FOCUS_IN_OUT) {
            let chr = if is_focused { "I" } else { "O" };

            let msg = format!("\x1b[{chr}");
            self.ctx.write_to_pty(msg.into_bytes());
        }
    }

    /// Handle touch input.
    pub fn touch(&mut self, touch: TouchEvent) {
        match touch.phase {
            TouchPhase::Started => self.on_touch_start(touch),
            TouchPhase::Moved => self.on_touch_motion(touch),
            TouchPhase::Ended | TouchPhase::Cancelled => self.on_touch_end(touch),
        }
    }

    /// Handle beginning of touch input.
    pub fn on_touch_start(&mut self, touch: TouchEvent) {
        // Inhibit IME on touch while not focused, forcing a touch tap while focused to enable IME.
        if !self.ctx.terminal().is_focused {
            self.ctx.window().set_ime_inhibitor(ImeInhibitor::TOUCH, true);
        }

        let touch_purpose = self.ctx.touch_purpose();
        *touch_purpose = match mem::take(touch_purpose) {
            TouchPurpose::None => TouchPurpose::Tap(touch),
            TouchPurpose::Tap(start) => TouchPurpose::Zoom(TouchZoom::new((start, touch))),
            TouchPurpose::ZoomPendingSlot(slot) => {
                TouchPurpose::Zoom(TouchZoom::new((slot, touch)))
            },
            TouchPurpose::Zoom(zoom) => {
                let slots = zoom.slots();
                let mut set = HashSet::default();
                set.insert(slots.0.id);
                set.insert(slots.1.id);
                TouchPurpose::Invalid(set)
            },
            TouchPurpose::Scroll(event) | TouchPurpose::Select(event) => {
                let mut set = HashSet::default();
                set.insert(event.id);
                TouchPurpose::Invalid(set)
            },
            TouchPurpose::Invalid(mut slots) => {
                slots.insert(touch.id);
                TouchPurpose::Invalid(slots)
            },
        };
    }

    /// Handle touch input movement.
    pub fn on_touch_motion(&mut self, touch: TouchEvent) {
        let touch_purpose = self.ctx.touch_purpose();
        match touch_purpose {
            TouchPurpose::None => (),
            // Handle transition from tap to scroll/select.
            TouchPurpose::Tap(start) => {
                let delta_x = touch.location.x - start.location.x;
                let delta_y = touch.location.y - start.location.y;
                if delta_x.abs() > MAX_TAP_DISTANCE {
                    // Update gesture state.
                    let start_location = start.location;
                    *touch_purpose = TouchPurpose::Select(*start);

                    // Start simulated mouse input.
                    self.mouse_moved(start_location);
                    self.mouse_input(ElementState::Pressed, MouseButton::Left);

                    // Apply motion since touch start.
                    self.on_touch_motion(touch);
                } else if delta_y.abs() > MAX_TAP_DISTANCE {
                    // Update gesture state.
                    *touch_purpose = TouchPurpose::Scroll(*start);

                    // Apply motion since touch start.
                    self.on_touch_motion(touch);
                }
            },
            TouchPurpose::Zoom(zoom) => {
                let font_delta = zoom.font_delta(touch);
                self.ctx.change_font_size(font_delta);
            },
            TouchPurpose::Scroll(last_touch) => {
                // Calculate delta and update last touch position.
                let delta_y = touch.location.y - last_touch.location.y;
                *touch_purpose = TouchPurpose::Scroll(touch);

                // Use a fixed scroll factor for touchscreens, to accurately track finger motion.
                self.scroll_terminal(0., delta_y, 1.0);
            },
            TouchPurpose::Select(_) => self.mouse_moved(touch.location),
            TouchPurpose::ZoomPendingSlot(_) | TouchPurpose::Invalid(_) => (),
        }
    }

    /// Handle end of touch input.
    pub fn on_touch_end(&mut self, touch: TouchEvent) {
        // Finalize the touch motion up to the release point.
        self.on_touch_motion(touch);

        let touch_purpose = self.ctx.touch_purpose();
        match touch_purpose {
            // Simulate LMB clicks.
            TouchPurpose::Tap(start) => {
                let start_location = start.location;
                *touch_purpose = Default::default();

                self.mouse_moved(start_location);
                self.mouse_input(ElementState::Pressed, MouseButton::Left);
                self.mouse_input(ElementState::Released, MouseButton::Left);

                self.ctx.window().set_ime_inhibitor(ImeInhibitor::TOUCH, false);
            },
            // Transition zoom to pending state once a finger was released.
            TouchPurpose::Zoom(zoom) => {
                let slots = zoom.slots();
                let remaining = if slots.0.id == touch.id { slots.1 } else { slots.0 };
                *touch_purpose = TouchPurpose::ZoomPendingSlot(remaining);
            },
            TouchPurpose::ZoomPendingSlot(_) => *touch_purpose = Default::default(),
            // Reset touch state once all slots were released.
            TouchPurpose::Invalid(slots) => {
                slots.remove(&touch.id);
                if slots.is_empty() {
                    *touch_purpose = Default::default();
                }
            },
            // Release simulated LMB.
            TouchPurpose::Select(_) => {
                *touch_purpose = Default::default();
                self.mouse_input(ElementState::Released, MouseButton::Left);
            },
            // Reset touch state on scroll finish.
            TouchPurpose::Scroll(_) => *touch_purpose = Default::default(),
            TouchPurpose::None => (),
        }
    }

    /// Reset mouse cursor based on modifier and terminal state.
    #[inline]
    pub fn reset_mouse_cursor(&mut self) {
        let mouse_state = self.cursor_state();
        self.ctx.window().set_mouse_cursor(mouse_state);
    }

    /// Modifier state change.
    pub fn modifiers_input(&mut self, modifiers: Modifiers) {
        *self.ctx.modifiers() = modifiers;

        // Prompt hint highlight update.
        self.ctx.mouse_mut().hint_highlight_dirty = true;

        // Update mouse state and check for URL change.
        let mouse_state = self.cursor_state();
        self.ctx.window().set_mouse_cursor(mouse_state);
    }

    pub fn mouse_input(&mut self, state: ElementState, button: MouseButton) {
        // The scrollbar is host chrome: presses on its invisible interaction strip drag the
        // scrollback instead of selecting, reporting to the application, or hitting overlays and
        // mouse bindings. An overlay which already captured a gesture keeps priority until release.
        if button == MouseButton::Left {
            let size_info = self.ctx.size_info();
            let scrollbar_scale = self.ctx.display().window.scale_factor as f32;
            let (mouse_x, mouse_y) = (self.ctx.mouse().x, self.ctx.mouse().y);
            let drag_starting = state == ElementState::Pressed
                && !self.ctx.overlay_capturing()
                && self.ctx.display().scrollbar.contains_point(
                    &size_info,
                    scrollbar_scale,
                    mouse_x as f32,
                    mouse_y as f32,
                );
            let drag_ending =
                state == ElementState::Released && self.ctx.display().scrollbar.dragging();
            if drag_starting || drag_ending {
                self.ctx.mouse_mut().left_button_state = state;
                let scrollbar = &mut self.ctx.display().scrollbar;
                if drag_starting {
                    scrollbar.begin_drag(
                        Instant::now(),
                        &size_info,
                        scrollbar_scale,
                        mouse_y as f32,
                    );
                } else {
                    scrollbar.end_drag(Instant::now());
                }
                self.ctx.mark_dirty();
                self.ctx.window().request_redraw();
                return;
            }
        }

        let overlay_modifiers = crate::vivid::hid::modifiers(self.ctx.modifiers().state());
        if let Some(overlay_button) = crate::vivid::hid::button(button)
            && (self.ctx.size_info().contains_point(self.ctx.mouse().x, self.ctx.mouse().y)
                || self.ctx.overlay_capturing())
            && self.ctx.overlay_pointer(
                self.ctx.mouse().x as f64,
                self.ctx.mouse().y as f64,
                Some((overlay_button, state == ElementState::Pressed)),
                overlay_modifiers,
                None,
            )
        {
            return;
        }

        match button {
            MouseButton::Left => self.ctx.mouse_mut().left_button_state = state,
            MouseButton::Middle => self.ctx.mouse_mut().middle_button_state = state,
            MouseButton::Right => self.ctx.mouse_mut().right_button_state = state,
            _ => (),
        }

        // Skip normal mouse events if the message bar has been clicked.
        if self.message_bar_cursor_state() == Some(CursorIcon::Pointer)
            && state == ElementState::Pressed
        {
            let size = self.ctx.size_info();

            let current_lines = self.ctx.message().map_or(0, |m| m.text(&size).len());

            self.ctx.clear_selection();
            if self.update_notice_active() {
                self.ctx.install_update();
                return;
            }
            self.ctx.pop_message();

            // Reset cursor when message bar height changed or all messages are gone.
            let new_lines = self.ctx.message().map_or(0, |m| m.text(&size).len());

            let new_icon = match current_lines.cmp(&new_lines) {
                Ordering::Less => CursorIcon::Default,
                Ordering::Equal => CursorIcon::Pointer,
                Ordering::Greater => crate::display::resolve_mouse_cursor(
                    None,
                    self.ctx.overlay_cursor(),
                    false,
                    self.ctx.terminal().mouse_cursor_icon(),
                    self.ctx.mouse_mode(),
                ),
            };

            self.ctx.window().set_mouse_cursor(new_icon);
        } else {
            // Claim both halves of a deliberate hint click. Looking it up here also covers
            // press and release delivered before the next hover redraw.
            if button == MouseButton::Left {
                match state {
                    ElementState::Pressed => {
                        self.ctx.mouse_mut().pressed_hint = None;
                        if self.ctx.mouse_mode()
                            && let Some(hint) = self.pointer_hint()
                        {
                            self.ctx.mouse_mut().pressed_hint = Some(hint);
                            self.ctx.mouse_mut().block_hint_launcher = false;
                            return;
                        }
                    },
                    ElementState::Released => {
                        if let Some(pressed) = self.ctx.mouse_mut().pressed_hint.take() {
                            if self.pointer_hint().as_ref() == Some(&pressed) {
                                self.ctx.trigger_hint(&pressed);
                            }
                            return;
                        }
                    },
                }
            }
            match state {
                ElementState::Pressed => {
                    // Process mouse press before bindings to update the `click_state`.
                    self.on_mouse_press(button);
                    self.process_mouse_bindings(MouseEvent::Button(button));
                },
                ElementState::Released => self.on_mouse_release(button),
            }
        }
    }

    /// Attempt to find a binding and execute its action.
    ///
    /// The provided mode, mods, and key must match what is allowed by a binding
    /// for its action to be executed.
    fn process_mouse_bindings(&mut self, event: MouseEvent) -> bool {
        let mode = BindingMode::new(self.ctx.terminal().mode(), self.ctx.search_active());
        let mouse_mode = self.ctx.mouse_mode();
        let mods = self.modifiers_state();
        let mouse_bindings = self.ctx.config().mouse_bindings().to_owned();

        // If mouse mode is active, also look for bindings without shift.
        let fallback_allowed = mouse_mode && mods.contains(ModifiersState::SHIFT);
        let mut match_found: bool = false;

        for binding in &mouse_bindings {
            // Don't trigger normal bindings in mouse mode unless Shift is pressed.
            if binding.is_triggered_by(mode, mods, &event) && (fallback_allowed || !mouse_mode) {
                binding.action.execute(&mut self.ctx);
                match_found = true;
            }
        }

        if fallback_allowed && !match_found {
            let fallback_mods = mods & !ModifiersState::SHIFT;
            for binding in &mouse_bindings {
                if binding.is_triggered_by(mode, fallback_mods, &event) {
                    binding.action.execute(&mut self.ctx);
                    match_found = true;
                }
            }
        }

        match_found
    }

    /// Check mouse icon state in relation to the message bar.
    fn message_bar_cursor_state(&self) -> Option<CursorIcon> {
        // Since search is above the message bar, the button is offset by search's height.
        let search_height = usize::from(self.ctx.search_active());

        // Calculate Y position of the end of the last terminal line.
        let size = self.ctx.size_info();
        let terminal_end = size.padding_y() as usize
            + size.cell_height() as usize * (size.screen_lines() + search_height);

        let mouse = self.ctx.mouse();
        let display_offset = self.ctx.terminal().grid().display_offset();
        let point = self.ctx.mouse().point(&self.ctx.size_info(), display_offset);

        if self.ctx.message().is_none() || (mouse.y <= terminal_end) {
            None
        } else if self.update_notice_active()
            || (mouse.y <= terminal_end + size.cell_height() as usize
                && point.column + message_bar::CLOSE_BUTTON_TEXT.len() >= size.columns())
        {
            Some(CursorIcon::Pointer)
        } else {
            Some(CursorIcon::Default)
        }
    }

    fn update_notice_active(&self) -> bool {
        is_update_notice(self.ctx.message())
    }

    /// Icon state of the cursor.
    fn cursor_state(&mut self) -> CursorIcon {
        let display_offset = self.ctx.terminal().grid().display_offset();
        let point = self.ctx.mouse().point(&self.ctx.size_info(), display_offset);
        let hyperlink = {
            let terminal = self.ctx.terminal();
            terminal.hyperlink(&terminal.grid()[point])
        };

        // Function to check if mouse is on top of a hint.
        let hint_highlighted = |hint: &HintMatch| hint.should_highlight(point, hyperlink.as_ref());

        crate::display::resolve_mouse_cursor(
            self.message_bar_cursor_state(),
            self.ctx.overlay_cursor(),
            self.ctx.display().highlighted_hint.as_ref().is_some_and(hint_highlighted),
            self.ctx.terminal().mouse_cursor_icon(),
            !self.modifiers_state().shift_key() && self.ctx.mouse_mode(),
        )
    }

    /// Handle automatic scrolling when selecting above/below the window.
    fn update_selection_scrolling(&mut self, mouse_y: i32) {
        let scale_factor = self.ctx.window().scale_factor;
        let size = self.ctx.size_info();
        let window_id = self.ctx.window().id();
        let scheduler = self.ctx.scheduler_mut();

        // Scale constants by DPI.
        let min_height = (MIN_SELECTION_SCROLLING_HEIGHT * scale_factor) as i32;
        let step = (SELECTION_SCROLLING_STEP * scale_factor) as i32;

        // Compute the height of the scrolling areas.
        let end_top = max(min_height, size.padding_y() as i32);
        let text_area_bottom = size.padding_y() + size.screen_lines() as f32 * size.cell_height();
        let start_bottom = min(size.height() as i32 - min_height, text_area_bottom as i32);

        // Get distance from closest window boundary.
        let delta = if mouse_y < end_top {
            end_top - mouse_y + step
        } else if mouse_y >= start_bottom {
            start_bottom - mouse_y - step
        } else {
            scheduler.unschedule(TimerId::new(Topic::SelectionScrolling, window_id));
            return;
        };

        // Scale number of lines scrolled based on distance to boundary.
        let event = Event::new(EventType::Scroll(Scroll::Delta(delta / step)), Some(window_id));

        // Schedule event.
        let timer_id = TimerId::new(Topic::SelectionScrolling, window_id);
        scheduler.unschedule(timer_id);
        scheduler.schedule(event, SELECTION_SCROLLING_INTERVAL, true, timer_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use winit::keyboard::Key;

    use crate::config::Binding;
    use crate::terminal::index::Line;
    const KEY: Key<&'static str> = Key::Character("0");

    #[test]
    fn paste_preserves_each_logical_line_break() {
        for text in ["α\n\nβ\n", "α\r\n\r\nβ\r\n", "α\r\rβ\r", "α\r\n\nβ\r"] {
            assert_eq!(encode_paste(text, true), "\x1b[200~α\n\nβ\n\x1b[201~".as_bytes());
            assert_eq!(encode_paste(text, false), "α\r\rβ\r".as_bytes());
        }
    }

    #[test]
    fn paste_filters_escape_and_ctrl_c_only_inside_brackets() {
        let text = "one\x1b[201~\x03two";
        assert_eq!(encode_paste(text, true), b"\x1b[200~one[201~two\x1b[201~");
        assert_eq!(encode_paste(text, false), text.as_bytes());
    }

    #[test]
    fn click_state_detects_same_cell_double_click() {
        let point = Point::new(Line(2), Column(3));
        let now = Instant::now();
        let mouse = Mouse {
            click_state: ClickState::Click,
            last_click_timestamp: now - Duration::from_millis(100),
            last_click_button: MouseButton::Left,
            last_click_point: Some(point),
            ..Mouse::default()
        };

        assert_eq!(
            next_click_state(&mouse, MouseButton::Left, point, now),
            ClickState::DoubleClick
        );
    }

    #[test]
    fn click_state_rejects_timeout_button_and_cell_changes() {
        let point = Point::new(Line(2), Column(3));
        let now = Instant::now();
        let mut mouse = Mouse {
            click_state: ClickState::Click,
            last_click_timestamp: now - CLICK_THRESHOLD,
            last_click_button: MouseButton::Left,
            last_click_point: Some(point),
            ..Mouse::default()
        };

        assert_eq!(next_click_state(&mouse, MouseButton::Left, point, now), ClickState::Click);

        mouse.last_click_timestamp = now - Duration::from_millis(100);
        assert_eq!(next_click_state(&mouse, MouseButton::Right, point, now), ClickState::Click);
        assert_eq!(
            next_click_state(
                &mouse,
                MouseButton::Left,
                Point::new(point.line, point.column + 1),
                now,
            ),
            ClickState::Click
        );
    }

    #[test]
    fn click_state_detects_same_cell_triple_click() {
        let point = Point::new(Line(2), Column(3));
        let now = Instant::now();
        let mouse = Mouse {
            click_state: ClickState::DoubleClick,
            last_click_timestamp: now - Duration::from_millis(100),
            last_click_button: MouseButton::Left,
            last_click_point: Some(point),
            ..Mouse::default()
        };

        assert_eq!(
            next_click_state(&mouse, MouseButton::Left, point, now),
            ClickState::TripleClick
        );
    }

    #[test]
    fn click_state_restarts_the_sequence_after_a_triple_click() {
        let point = Point::new(Line(2), Column(3));
        let now = Instant::now();
        let mouse = Mouse {
            click_state: ClickState::TripleClick,
            last_click_timestamp: now - Duration::from_millis(100),
            last_click_button: MouseButton::Left,
            last_click_point: Some(point),
            ..Mouse::default()
        };

        // A fourth rapid click wraps back around to a single click rather than staying on lines.
        assert_eq!(next_click_state(&mouse, MouseButton::Left, point, now), ClickState::Click);
    }

    #[test]
    fn click_state_rejects_triple_click_on_timeout_button_and_cell_changes() {
        let point = Point::new(Line(2), Column(3));
        let now = Instant::now();
        let mut mouse = Mouse {
            click_state: ClickState::DoubleClick,
            last_click_timestamp: now - CLICK_THRESHOLD,
            last_click_button: MouseButton::Left,
            last_click_point: Some(point),
            ..Mouse::default()
        };

        assert_eq!(next_click_state(&mouse, MouseButton::Left, point, now), ClickState::Click);

        mouse.last_click_timestamp = now - Duration::from_millis(100);
        assert_eq!(next_click_state(&mouse, MouseButton::Right, point, now), ClickState::Click);
        assert_eq!(
            next_click_state(
                &mouse,
                MouseButton::Left,
                Point::new(point.line, point.column + 1),
                now,
            ),
            ClickState::Click
        );
    }

    #[test]
    fn mouse_release_targets_primary_and_system_clipboards() {
        assert_eq!(selection_clipboards(MouseButton::Left), &SELECTION_CLIPBOARDS);
        assert_eq!(selection_clipboards(MouseButton::Right), &SELECTION_CLIPBOARDS);
        assert!(selection_clipboards(MouseButton::Middle).is_empty());
    }

    #[test]
    fn only_targeted_info_messages_activate_update_installation() {
        let mut update = Message::new("Vivido 1.0 is available".into(), MessageType::Info);
        update.set_target(crate::event::UPDATE_MESSAGE_TARGET.into());
        assert!(is_update_notice(Some(&update)));

        let mut warning = Message::new("Vivido 1.0 is available".into(), MessageType::Warning);
        warning.set_target(crate::event::UPDATE_MESSAGE_TARGET.into());
        assert!(!is_update_notice(Some(&warning)));

        let information = Message::new("Vivido is up to date".into(), MessageType::Info);
        assert!(!is_update_notice(Some(&information)));
        assert!(!is_update_notice(None));
    }

    #[test]
    fn shift_overrides_application_mouse_reporting() {
        assert!(report_mouse_to_application(true, false));
        assert!(!report_mouse_to_application(true, true));
        assert!(!report_mouse_to_application(false, false));
    }

    #[test]
    fn clicks_select_characters_words_and_lines() {
        let press = |state| left_press(state, false, false, false);
        assert_eq!(press(ClickState::Click), LeftPress::Start(SelectionType::Simple));
        assert_eq!(press(ClickState::DoubleClick), LeftPress::Expand(SelectionType::Semantic));
        assert_eq!(press(ClickState::TripleClick), LeftPress::Expand(SelectionType::Lines));

        // Control starts a block selection and leaves it alone on the following clicks.
        let control = |state| left_press(state, true, false, true);
        assert_eq!(control(ClickState::Click), LeftPress::Start(SelectionType::Block));
        assert_eq!(control(ClickState::DoubleClick), LeftPress::Ignore);
        assert_eq!(control(ClickState::TripleClick), LeftPress::Ignore);
    }

    #[test]
    fn shift_click_extends_an_existing_selection() {
        for state in [ClickState::Click, ClickState::DoubleClick, ClickState::TripleClick] {
            assert_eq!(left_press(state, false, true, true), LeftPress::Extend, "{state:?}");
            assert_eq!(left_press(state, true, true, true), LeftPress::Extend, "{state:?}");
        }

        // With nothing to extend, Shift only bypasses mouse reporting and a click selects anew.
        assert_eq!(
            left_press(ClickState::Click, false, true, false),
            LeftPress::Start(SelectionType::Simple)
        );
    }

    #[test]
    fn sgr_pixels_reports_one_based_physical_coordinates() {
        let point = Point::new(Line(2), Column(3));
        assert_eq!(
            sgr_mouse_sequence(point, Some((319, 199)), 32, ElementState::Pressed),
            b"\x1b[<32;320;200M"
        );
        assert_eq!(
            sgr_mouse_sequence(point, Some((0, 0)), 0, ElementState::Released),
            b"\x1b[<0;1;1m"
        );
    }

    #[test]
    fn legacy_sgr_mouse_keeps_cell_coordinates() {
        let point = Point::new(Line(2), Column(3));
        assert_eq!(sgr_mouse_sequence(point, None, 64, ElementState::Pressed), b"\x1b[<64;4;3M");
    }

    macro_rules! test_process_binding {
        {
            name: $name:ident,
            binding: $binding:expr,
            triggers: $triggers:expr,
            mode: $mode:expr,
            mods: $mods:expr,
        } => {
            #[test]
            fn $name() {
                if $triggers {
                    assert!($binding.is_triggered_by($mode, $mods, &KEY));
                } else {
                    assert!(!$binding.is_triggered_by($mode, $mods, &KEY));
                }
            }
        }
    }

    test_process_binding! {
        name: process_binding_nomode_shiftmod_require_shift,
        binding: Binding { trigger: KEY, mods: ModifiersState::SHIFT, action: Action::from("\x1b[1;2D"), mode: BindingMode::empty(), notmode: BindingMode::empty() },
        triggers: true,
        mode: BindingMode::empty(),
        mods: ModifiersState::SHIFT,
    }

    test_process_binding! {
        name: process_binding_nomode_nomod_require_shift,
        binding: Binding { trigger: KEY, mods: ModifiersState::SHIFT, action: Action::from("\x1b[1;2D"), mode: BindingMode::empty(), notmode: BindingMode::empty() },
        triggers: false,
        mode: BindingMode::empty(),
        mods: ModifiersState::empty(),
    }

    test_process_binding! {
        name: process_binding_nomode_controlmod,
        binding: Binding { trigger: KEY, mods: ModifiersState::CONTROL, action: Action::from("\x1b[1;5D"), mode: BindingMode::empty(), notmode: BindingMode::empty() },
        triggers: true,
        mode: BindingMode::empty(),
        mods: ModifiersState::CONTROL,
    }

    test_process_binding! {
        name: process_binding_nomode_nomod_require_not_appcursor,
        binding: Binding { trigger: KEY, mods: ModifiersState::empty(), action: Action::from("\x1b[D"), mode: BindingMode::empty(), notmode: BindingMode::APP_CURSOR },
        triggers: true,
        mode: BindingMode::empty(),
        mods: ModifiersState::empty(),
    }

    test_process_binding! {
        name: process_binding_appcursormode_nomod_require_appcursor,
        binding: Binding { trigger: KEY, mods: ModifiersState::empty(), action: Action::from("\x1bOD"), mode: BindingMode::APP_CURSOR, notmode: BindingMode::empty() },
        triggers: true,
        mode: BindingMode::APP_CURSOR,
        mods: ModifiersState::empty(),
    }

    test_process_binding! {
        name: process_binding_nomode_nomod_require_appcursor,
        binding: Binding { trigger: KEY, mods: ModifiersState::empty(), action: Action::from("\x1bOD"), mode: BindingMode::APP_CURSOR, notmode: BindingMode::empty() },
        triggers: false,
        mode: BindingMode::empty(),
        mods: ModifiersState::empty(),
    }

    test_process_binding! {
        name: process_binding_appcursormode_appkeypadmode_nomod_require_appcursor,
        binding: Binding { trigger: KEY, mods: ModifiersState::empty(), action: Action::from("\x1bOD"), mode: BindingMode::APP_CURSOR, notmode: BindingMode::empty() },
        triggers: true,
        mode: BindingMode::APP_CURSOR | BindingMode::APP_KEYPAD,
        mods: ModifiersState::empty(),
    }

    test_process_binding! {
        name: process_binding_fail_with_extra_mods,
        binding: Binding { trigger: KEY, mods: ModifiersState::SUPER, action: Action::from("arst"), mode: BindingMode::empty(), notmode: BindingMode::empty() },
        triggers: false,
        mode: BindingMode::empty(),
        mods: ModifiersState::ALT | ModifiersState::SUPER,
    }
}
