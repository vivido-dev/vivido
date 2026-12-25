//! Exports the `Term` type which is a high-level API for the Grid.

use std::borrow::Cow;
use std::ops::{Index, IndexMut, Range};
use std::sync::Arc;
use std::{cmp, iter, mem, slice, str};

use serde::{Deserialize, Serialize};

use base64::Engine;
use base64::engine::general_purpose::{STANDARD as Base64, STANDARD_NO_PAD as Base64Unpadded};
use bitflags::bitflags;
use log::{debug, trace};
use memchr::memchr;
use unicode_width::UnicodeWidthChar;

use crate::osc_notification::OscWorkingDirectory;
use crate::terminal::event::{Event, EventListener};
use crate::terminal::graphics::{
    CellPixels, Cursor as GraphicsCursor, FinishedJob, KittyGraphics, QueuedJob,
    Scroll as GraphicsScroll,
};
use crate::terminal::grid::{Dimensions, Grid, GridIterator, Row, Scroll};
use crate::terminal::index::{self, Boundary, Column, Direction, Line, Point};
use crate::terminal::selection::{Selection, SelectionRange, SelectionType};
use crate::terminal::term::cell::{Cell, Flags, LineLength, UnpackedCell};
use crate::terminal::term::color::Colors;
use crate::terminal::term::style::{Style, StyleTable};
use crate::terminal::vvte::ansi::{
    self, Attr, CharsetIndex, Color, ColorControlAction, ColorControlField, CursorShape,
    CursorStyle, Handler, Hyperlink, KeyboardModes, KeyboardModesApplyBehavior, NamedColor,
    NamedMode, NamedPrivateMode, PrivateMode, Rgb, StandardCharset,
};
// The same `cursor-icon` type winit re-exports, keeping this module winit-free.
use crate::terminal::vvte::ansi::cursor_icon::CursorIcon;

/// Cell types and operations.
pub mod cell;
/// Color types and operations.
pub mod color;
pub mod extra;
/// Search types and operations.
pub mod search;
pub mod style;

#[cfg(test)]
mod rep_tests;

#[cfg(test)]
mod graphics_tests;

/// Minimum number of columns.
///
/// A minimum of 2 is necessary to hold fullwidth unicode characters.
pub const MIN_COLUMNS: usize = 2;

/// Minimum number of visible lines.
pub const MIN_SCREEN_LINES: usize = 1;

/// Max size of the window title stack.
const TITLE_STACK_MAX_DEPTH: usize = 4096;

/// Characters which end a word for double-click selection unless configured otherwise.
pub const SEMANTIC_ESCAPE_CHARS: &str = ",│`|:\"' ()[]{}<>\t";

/// Max size of the keyboard modes.
const KEYBOARD_MODE_STACK_MAX_DEPTH: usize = TITLE_STACK_MAX_DEPTH;

/// Default tab interval, corresponding to terminfo `it` value.
const INITIAL_TABSTOPS: usize = 8;
const DCS_MAX_BYTES: usize = 4096;

#[derive(Debug, Default)]
struct DcsScanner {
    state: DcsState,
    body: Vec<u8>,
    raw: Vec<u8>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum DcsState {
    #[default]
    Ground,
    Escape,
    Body,
    BodyEscape,
    Discarding,
    DiscardingEscape,
}

/// One span of scanned PTY bytes: terminal data, or a DCS request the emulator answers itself.
///
/// Spans borrow either the caller's read buffer or the scanner's own bounded body buffer, so
/// ordinary output is never copied on its way to the parser.
enum DcsChunk<'a> {
    Bytes(&'a [u8]),
    Decrqss(&'a [u8]),
    Xtgettcap(&'a [u8]),
    Xtsettcap(&'a [u8]),
}

impl DcsScanner {
    /// Split PTY bytes into terminal data and the DCS requests handled here.
    ///
    /// Ground, body, and discard runs advance with `memchr` instead of one byte at a time. In the
    /// ground state only `ESC P` matters, so everything up to it (other escape sequences
    /// included) is forwarded as one borrowed slice: splitting at every ESC handed the parser a
    /// few bytes per call and kept it off its bulk paths.
    fn push<F>(&mut self, mut bytes: &[u8], emit: &mut F)
    where
        F: FnMut(DcsChunk<'_>),
    {
        while !bytes.is_empty() {
            match self.state {
                DcsState::Ground => {
                    // A DCS starts at `ESC P`; a trailing ESC may start one in the next read.
                    let (end, next) = match memchr::memmem::find(bytes, b"\x1bP") {
                        Some(index) => (index, DcsState::Escape),
                        None if bytes.last() == Some(&0x1b) => (bytes.len() - 1, DcsState::Escape),
                        None => (bytes.len(), DcsState::Ground),
                    };
                    if end > 0 {
                        emit(DcsChunk::Bytes(&bytes[..end]));
                    }
                    self.state = next;
                    bytes = bytes.get(end + 1..).unwrap_or_default();
                },
                DcsState::Escape => {
                    let byte = bytes[0];
                    bytes = &bytes[1..];
                    match byte {
                        b'P' => {
                            self.body.clear();
                            self.raw.clear();
                            self.raw.extend_from_slice(b"\x1bP");
                            self.state = DcsState::Body;
                        },
                        0x1b => emit(DcsChunk::Bytes(b"\x1b")),
                        _ => {
                            emit(DcsChunk::Bytes(&[0x1b, byte]));
                            self.state = DcsState::Ground;
                        },
                    }
                },
                DcsState::Body => {
                    let limit = memchr(0x1b, bytes).unwrap_or(bytes.len());
                    if limit == 0 {
                        self.state = DcsState::BodyEscape;
                        bytes = &bytes[1..];
                    } else {
                        // Buffer at most the one byte past the cap needed to observe the overflow,
                        // so a long body cannot grow the scanner beyond its bound.
                        let take = limit.min(DCS_MAX_BYTES + 1 - self.body.len());
                        self.push_body(&bytes[..take]);
                        bytes = &bytes[take..];
                    }
                },
                DcsState::BodyEscape => {
                    let byte = bytes[0];
                    bytes = &bytes[1..];
                    if byte == b'\\' {
                        self.raw.extend_from_slice(b"\x1b\\");
                        self.finish(emit);
                    } else {
                        self.push_body(&[0x1b]);
                        if self.state == DcsState::Body {
                            self.push_body(&[byte]);
                        }
                    }
                },
                DcsState::Discarding => match memchr(0x1b, bytes) {
                    Some(index) => {
                        self.state = DcsState::DiscardingEscape;
                        bytes = &bytes[index + 1..];
                    },
                    None => return,
                },
                DcsState::DiscardingEscape => {
                    let byte = bytes[0];
                    bytes = &bytes[1..];
                    match byte {
                        b'\\' => {
                            self.body.clear();
                            self.raw.clear();
                            self.state = DcsState::Ground;
                        },
                        0x1b => (),
                        _ => self.state = DcsState::Discarding,
                    }
                },
            }
        }
    }

    fn push_body(&mut self, chunk: &[u8]) {
        self.body.extend_from_slice(chunk);
        self.raw.extend_from_slice(chunk);
        self.state = if self.body.len() > DCS_MAX_BYTES {
            self.body.clear();
            self.raw.clear();
            DcsState::Discarding
        } else {
            DcsState::Body
        };
    }

    fn finish<F>(&mut self, emit: &mut F)
    where
        F: FnMut(DcsChunk<'_>),
    {
        if let Some(body) = self.body.strip_prefix(b"$q") {
            emit(DcsChunk::Decrqss(body));
        } else if let Some(body) = self.body.strip_prefix(b"+q") {
            emit(DcsChunk::Xtgettcap(body));
        } else if let Some(body) = self.body.strip_prefix(b"+p") {
            emit(DcsChunk::Xtsettcap(body));
        } else {
            emit(DcsChunk::Bytes(&self.raw));
        }
        self.body.clear();
        self.raw.clear();
        self.state = DcsState::Ground;
    }
}

bitflags! {
    /// Terminal behavior selected by control sequences.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct TermMode: u32 {
        /// No terminal modes.
        const NONE                    = 0;
        /// Display the terminal cursor.
        const SHOW_CURSOR             = 1;
        /// Use application cursor-key sequences.
        const APP_CURSOR              = 1 << 1;
        /// Use application keypad sequences.
        const APP_KEYPAD              = 1 << 2;
        /// Report mouse-button presses.
        const MOUSE_REPORT_CLICK      = 1 << 3;
        /// Bracket pasted text with terminal control sequences.
        const BRACKETED_PASTE         = 1 << 4;
        /// Encode mouse reports with SGR parameters.
        const SGR_MOUSE               = 1 << 5;
        /// Report mouse movement without requiring a pressed button.
        const MOUSE_MOTION            = 1 << 6;
        /// Wrap output at the right margin.
        const LINE_WRAP               = 1 << 7;
        /// Treat line feed as a newline.
        const LINE_FEED_NEW_LINE      = 1 << 8;
        /// Interpret cursor positions relative to the scroll region.
        const ORIGIN                  = 1 << 9;
        /// Insert cells instead of replacing them.
        const INSERT                  = 1 << 10;
        /// Report window focus changes.
        const FOCUS_IN_OUT            = 1 << 11;
        /// Select the alternate terminal screen.
        const ALT_SCREEN              = 1 << 12;
        /// Report movement while a mouse button is held.
        const MOUSE_DRAG              = 1 << 13;
        /// Encode legacy mouse coordinates as UTF-8.
        const UTF8_MOUSE              = 1 << 14;
        /// Translate scroll input into cursor keys on the alternate screen.
        const ALTERNATE_SCROLL        = 1 << 15;
        /// DECSET 1016: report SGR mouse coordinates in physical pixels.
        const SGR_PIXEL_MOUSE         = 1 << 16;
        /// Request attention when terminal output signals urgency.
        const URGENCY_HINTS           = 1 << 17;
        /// Disambiguate escape-key sequences using the keyboard protocol.
        const DISAMBIGUATE_ESC_CODES  = 1 << 18;
        /// Include press, repeat, and release classifications in key reports.
        const REPORT_EVENT_TYPES      = 1 << 19;
        /// Include alternate key identities in keyboard reports.
        const REPORT_ALTERNATE_KEYS   = 1 << 20;
        /// Encode every key through the extended keyboard protocol.
        const REPORT_ALL_KEYS_AS_ESC  = 1 << 21;
        /// Include associated text in keyboard reports.
        const REPORT_ASSOCIATED_TEXT  = 1 << 22;
        /// A synchronized update (DECSET 2026) is pending: the screen must not be presented.
        const SYNC_UPDATE             = 1 << 23;
        /// Enable the left and right margin command (DECSET 69).
        const LEFT_RIGHT_MARGIN       = 1 << 24;
        /// Swap the default foreground and background.
        const REVERSE_VIDEO            = 1 << 25;
        /// Report host color scheme changes to the application.
        const COLOR_SCHEME_REPORTING   = 1 << 26;
        /// Report text area size changes to the application (DECSET 2048).
        const IN_BAND_RESIZE           = 1 << 27;
        /// All mouse-reporting modes.
        const MOUSE_MODE              = Self::MOUSE_REPORT_CLICK.bits() | Self::MOUSE_MOTION.bits() | Self::MOUSE_DRAG.bits();
        /// All supported extended keyboard-protocol flags.
        const KITTY_KEYBOARD_PROTOCOL = Self::DISAMBIGUATE_ESC_CODES.bits()
                                      | Self::REPORT_EVENT_TYPES.bits()
                                      | Self::REPORT_ALTERNATE_KEYS.bits()
                                      | Self::REPORT_ALL_KEYS_AS_ESC.bits()
                                      | Self::REPORT_ASSOCIATED_TEXT.bits();
        /// Every terminal mode bit, including reserved bits.
         const ANY                    = u32::MAX;
    }
}

impl From<KeyboardModes> for TermMode {
    fn from(value: KeyboardModes) -> Self {
        let mut mode = Self::empty();

        let disambiguate_esc_codes = value.contains(KeyboardModes::DISAMBIGUATE_ESC_CODES);
        mode.set(TermMode::DISAMBIGUATE_ESC_CODES, disambiguate_esc_codes);

        let report_event_types = value.contains(KeyboardModes::REPORT_EVENT_TYPES);
        mode.set(TermMode::REPORT_EVENT_TYPES, report_event_types);

        let report_alternate_keys = value.contains(KeyboardModes::REPORT_ALTERNATE_KEYS);
        mode.set(TermMode::REPORT_ALTERNATE_KEYS, report_alternate_keys);

        let report_all_keys_as_esc = value.contains(KeyboardModes::REPORT_ALL_KEYS_AS_ESC);
        mode.set(TermMode::REPORT_ALL_KEYS_AS_ESC, report_all_keys_as_esc);

        let report_associated_text = value.contains(KeyboardModes::REPORT_ASSOCIATED_TEXT);
        mode.set(TermMode::REPORT_ASSOCIATED_TEXT, report_associated_text);

        mode
    }
}

impl Default for TermMode {
    fn default() -> TermMode {
        TermMode::SHOW_CURSOR
            | TermMode::LINE_WRAP
            | TermMode::ALTERNATE_SCROLL
            | TermMode::URGENCY_HINTS
    }
}

/// Convert a terminal point to a viewport relative point.
#[inline]
pub fn point_to_viewport(display_offset: usize, point: Point) -> Option<Point<usize>> {
    let viewport_line = point.line.0 + display_offset as i32;
    usize::try_from(viewport_line).ok().map(|line| Point::new(line, point.column))
}

/// Convert a viewport relative point to a terminal point.
#[inline]
pub fn viewport_to_point(display_offset: usize, point: Point<usize>) -> Point {
    let line = Line(point.line as i32) - display_offset;
    Point::new(line, point.column)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// The inclusive horizontal damage range for one terminal line.
pub struct LineDamageBounds {
    /// Damaged line number.
    pub line: usize,

    /// Leftmost damaged column.
    pub left: usize,

    /// Rightmost damaged column.
    pub right: usize,
}

impl LineDamageBounds {
    #[inline]
    /// Create an inclusive damage range for one terminal line.
    pub fn new(line: usize, left: usize, right: usize) -> Self {
        Self { line, left, right }
    }

    #[inline]
    /// Create an empty damage range for one terminal line.
    pub fn undamaged(line: usize, num_cols: usize) -> Self {
        Self { line, left: num_cols, right: 0 }
    }

    #[inline]
    /// Reset line damage to its empty state.
    pub fn reset(&mut self, num_cols: usize) {
        *self = Self::undamaged(self.line, num_cols);
    }

    #[inline]
    /// Expand line damage to include these inclusive column bounds.
    pub fn expand(&mut self, left: usize, right: usize) {
        self.left = cmp::min(self.left, left);
        self.right = cmp::max(self.right, right);
    }

    #[inline]
    /// Whether the line contains a nonempty damage range.
    pub fn is_damaged(&self) -> bool {
        self.left <= self.right
    }
}

/// Terminal damage information collected since the last [`Term::reset_damage`] call.
#[derive(Debug)]
pub enum TermDamage<'a> {
    /// The entire terminal is damaged.
    Full,

    /// Iterator over damaged lines in the terminal.
    Partial(TermDamageIterator<'a>),
}

/// Iterator over the terminal's viewport damaged lines.
#[derive(Clone, Debug)]
pub struct TermDamageIterator<'a> {
    line_damage: slice::Iter<'a, LineDamageBounds>,
    display_offset: usize,
}

impl<'a> TermDamageIterator<'a> {
    /// Iterate damaged line ranges within the visible viewport.
    pub fn new(line_damage: &'a [LineDamageBounds], display_offset: usize) -> Self {
        let num_lines = line_damage.len();
        // Filter out invisible damage.
        let line_damage = &line_damage[..num_lines.saturating_sub(display_offset)];
        Self { display_offset, line_damage: line_damage.iter() }
    }
}

impl Iterator for TermDamageIterator<'_> {
    type Item = LineDamageBounds;

    fn next(&mut self) -> Option<Self::Item> {
        self.line_damage.find_map(|line| {
            line.is_damaged().then_some(LineDamageBounds::new(
                line.line + self.display_offset,
                line.left,
                line.right,
            ))
        })
    }
}

/// State of the terminal damage.
struct TermDamageState {
    /// Hint whether terminal should be damaged entirely regardless of the actual damage changes.
    full: bool,

    /// Information about damage on terminal lines.
    lines: Vec<LineDamageBounds>,

    /// Old terminal cursor point.
    last_cursor: Point,
}

impl TermDamageState {
    fn new(num_cols: usize, num_lines: usize) -> Self {
        let lines =
            (0..num_lines).map(|line| LineDamageBounds::undamaged(line, num_cols)).collect();

        Self { full: true, lines, last_cursor: Default::default() }
    }

    #[inline]
    fn resize(&mut self, num_cols: usize, num_lines: usize) {
        // Reset point, so old cursor won't end up outside of the viewport.
        self.last_cursor = Default::default();
        self.full = true;

        self.lines.clear();
        self.lines.reserve(num_lines);
        for line in 0..num_lines {
            self.lines.push(LineDamageBounds::undamaged(line, num_cols));
        }
    }

    /// Damage point inside of the viewport.
    #[inline]
    fn damage_point(&mut self, point: Point<usize>) {
        self.damage_line(point.line, point.column.0, point.column.0);
    }

    /// Expand `line`'s damage to span at least `left` to `right` column.
    #[inline]
    fn damage_line(&mut self, line: usize, left: usize, right: usize) {
        self.lines[line].expand(left, right);
    }

    /// Reset information about terminal damage.
    fn reset(&mut self, num_cols: usize) {
        self.full = false;
        self.lines.iter_mut().for_each(|line| line.reset(num_cols));
    }
}

/// Terminal parser state, visible grid, scrollback, modes, and event listener.
pub struct Term<T> {
    /// The native macOS text document includes retained rows beyond viewport damage.
    #[cfg(target_os = "macos")]
    accessibility_content_dirty: bool,
    /// Terminal focus controlling the cursor shape.
    pub is_focused: bool,

    /// Current selection or its configured appearance.
    pub selection: Option<Selection>,

    /// Currently active grid.
    ///
    /// Tracks the screen buffer currently in use. While the alternate screen buffer is active,
    /// this will be the alternate grid. Otherwise it is the primary screen buffer.
    grid: Grid<Cell>,

    /// Currently inactive grid.
    ///
    /// Opposite of the active grid. While the alternate screen buffer is active, this will be the
    /// primary grid. Otherwise it is the alternate screen buffer.
    inactive_grid: Grid<Cell>,

    /// Styles the cells of both grids refer to.
    styles: StyleTable,

    /// Tabstops.
    tabs: TabStops,

    /// Mode flags.
    mode: TermMode,

    /// Scroll region.
    ///
    /// Range going from top to bottom of the terminal, indexed from the top of the viewport.
    scroll_region: Range<Line>,

    /// Left and right margins as a half-open range of screen columns.
    scroll_columns: Range<Column>,

    /// Modified terminal colors.
    colors: Colors,

    /// Current style of the cursor.
    cursor_style: Option<CursorStyle>,

    /// Pointer shape requested with OSC 22; `None` until the application sets one.
    mouse_cursor_icon: Option<CursorIcon>,

    /// Proxy for sending events to the event loop.
    event_proxy: T,

    /// Current title of the window.
    title: Option<String>,

    /// Stack of saved window titles. When a title is popped from this stack, the `title` for the
    /// term is set.
    title_stack: Vec<Option<String>>,

    /// Working directory reported with OSC 7 by the local shell.
    working_directory: Option<OscWorkingDirectory>,
    shell_zones: super::shell_zones::ShellZones,

    /// The stack for the keyboard modes.
    keyboard_mode_stack: Vec<KeyboardModes>,

    /// Currently inactive keyboard mode stack.
    inactive_keyboard_mode_stack: Vec<KeyboardModes>,

    /// Information about damaged cells.
    damage: TermDamageState,

    /// Config directly for the terminal.
    config: Config,

    /// Fragment-safe DCS interception for requests upstream vte intentionally discards.
    dcs_scanner: DcsScanner,
    osc52_buffers: super::osc52::Buffers,
    tmux_passthrough: super::tmux::Passthrough,

    /// Grid scroll accumulated since the last delivery. See [`PendingGridScroll`].
    pending_grid_scroll: Option<PendingGridScroll>,

    /// The style an SGR sequence is building, applied to the template when it ends; `None`
    /// outside one. See [`Term::update_template_style`].
    pending_style: Option<Style>,

    /// Kitty graphics images and placements of both screens.
    graphics: KittyGraphics,
}

/// A grid scroll awaiting delivery to the Vivid scene.
///
/// Scrolling text produces one scroll per line, and every delivery is a cross-thread wakeup that
/// costs a run-loop syscall, so sending them individually dominates the parse loop. Merging
/// consecutive scrolls that share a region and a direction is exactly equivalent to applying them
/// one at a time: an anchor survives `n` single-line scrolls of `origin..end` precisely when it
/// survives one `n`-line scroll of the same region.
///
/// Direction and region must both match to merge. An anchor scrolled out of a region is removed
/// for good, so folding a later scroll back over it would revive an anchor that should be gone.
#[derive(Debug, Clone, Copy)]
struct PendingGridScroll {
    origin: i32,
    end: i32,
    lines: i32,
    history_size: usize,
}

/// A semantic terminal position carried through one grid resize/reflow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResizePoint {
    /// Grid position of this value.
    pub point: Point,
    /// Whether the alternate screen is active.
    pub alternate: bool,
}

/// Light or dark color scheme reported to terminal applications.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ColorScheme {
    /// A dark configured background.
    #[default]
    Dark,
    /// A light configured background.
    Light,
}

/// Configuration options for the [`Term`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// The maximum amount of scrolling history.
    pub scrolling_history: usize,

    /// Default cursor style to reset the cursor to.
    pub default_cursor_style: CursorStyle,

    /// Whether to enable kitty keyboard protocol.
    pub kitty_keyboard: bool,

    /// OSC52 clipboard policy.
    pub osc52: Osc52,

    /// ENQ answerback text. The default is empty.
    pub answerback: String,

    /// Light or dark scheme of the host-configured terminal palette.
    pub color_scheme: ColorScheme,

    /// Characters which end a word for double-click selection.
    pub semantic_escape_chars: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            scrolling_history: 10000,
            default_cursor_style: Default::default(),
            kitty_keyboard: Default::default(),
            osc52: Default::default(),
            answerback: String::new(),
            color_scheme: ColorScheme::default(),
            semantic_escape_chars: SEMANTIC_ESCAPE_CHARS.to_owned(),
        }
    }
}

/// What happens when a program uses one direction of the OSC 52 clipboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ClipboardAccess {
    /// The request is ignored.
    Deny,
    /// The user is asked each time.
    Ask,
    /// The request is honored.
    Allow,
}

/// OSC 52 clipboard policy, separately for reading and setting the clipboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Osc52 {
    /// A program asking for the clipboard's contents.
    pub read: ClipboardAccess,
    /// A program replacing the clipboard's contents.
    pub write: ClipboardAccess,
}

impl Default for Osc52 {
    /// Setting the clipboard is how remote editors copy, so it is allowed; reading it could leak
    /// whatever was copied last, a password included, so the user is asked.
    fn default() -> Self {
        Self { read: ClipboardAccess::Ask, write: ClipboardAccess::Allow }
    }
}

/// Byte span of row text and the cell column that produced it.
///
/// Spans are contiguous and sorted: skipped cells (tab runs, wide spacers) contribute no
/// bytes, so every byte of the row string belongs to exactly one span.
#[derive(Clone, Copy, Debug)]
struct RowTextSpan {
    /// Byte offset where this cell's text starts in the row string.
    start: usize,
    /// Byte offset where this cell's text ends.
    end: usize,
    /// Zero-based cell column of the producing cell.
    col: usize,
    /// Cells covered: 2 for a wide char, else 1.
    width: usize,
}

/// A pattern match located on one viewport row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ViewportTextMatch {
    /// Viewport row, zero-based from the visible top.
    pub row: i32,
    /// First covered cell column.
    pub col_start: usize,
    /// Last covered cell column (inclusive).
    pub col_end: usize,
    /// The matched text.
    pub text: String,
}

/// A literal or regex row pattern, compiled once per find call.
enum RowMatcher<'a> {
    Literal(&'a [u8]),
    Regex(regex_automata::meta::Regex),
}

impl<'a> RowMatcher<'a> {
    fn new(needle: &'a [u8], regex: bool) -> Option<Self> {
        if regex {
            let pattern = std::str::from_utf8(needle).ok()?;
            regex_automata::meta::Regex::new(pattern).ok().map(Self::Regex)
        } else {
            Some(Self::Literal(needle))
        }
    }

    /// Every non-overlapping match in one row, in order.
    fn find_all(&self, haystack: &[u8]) -> Vec<(usize, usize)> {
        match self {
            Self::Literal(needle) => {
                let mut matches = Vec::new();
                let mut from = 0;
                while from + needle.len() <= haystack.len() {
                    let Some(relative) =
                        haystack[from..].windows(needle.len()).position(|window| window == *needle)
                    else {
                        break;
                    };
                    let start = from + relative;
                    matches.push((start, start + needle.len()));
                    from = start + needle.len();
                }
                matches
            },
            Self::Regex(regex) => {
                regex.find_iter(haystack).map(|found| (found.start(), found.end())).collect()
            },
        }
    }
}

/// The span covering a row-text byte offset, if any.
fn span_at(spans: &[RowTextSpan], offset: usize) -> Option<RowTextSpan> {
    let index = spans.partition_point(|span| span.start <= offset).checked_sub(1)?;
    let span = spans.get(index)?;
    (offset < span.end).then_some(*span)
}

impl<T> Term<T> {
    #[inline]
    /// Move the visible viewport through terminal scrollback.
    pub fn scroll_display(&mut self, scroll: Scroll)
    where
        T: EventListener,
    {
        let old_display_offset = self.grid.display_offset();
        self.grid.scroll_display(scroll);
        self.event_proxy.send_event(Event::MouseCursorDirty);

        // Damage everything if display offset changed.
        if old_display_offset != self.grid().display_offset() {
            self.mark_fully_damaged();
        }
    }

    /// Clear the active buffer locally, retaining the cursor's logical line at the top.
    ///
    /// Unlike ED3, this also removes old viewport contents. No shell redraw is requested, so
    /// there is no asynchronous clear that can push the discarded contents back into history.
    pub fn clear_buffer(&mut self)
    where
        T: EventListener,
    {
        let cursor_line = self.grid.cursor.point.line;
        let last_column = self.last_column();
        let mut start = cursor_line;
        let mut end = cursor_line;

        // Keep wrapped input together, inspecting only the live viewport.
        while start > Line(0)
            && self.grid[start - 1usize][last_column].layout().contains(Flags::WRAPLINE)
        {
            start -= 1;
        }
        while end < self.bottommost_line()
            && self.grid[end][last_column].layout().contains(Flags::WRAPLINE)
        {
            end += 1;
        }

        let region = Line(0)..Line(self.screen_lines() as i32);
        self.grid.scroll_up(&region, start.0 as usize);
        let retained_lines = Line(end.0 - start.0 + 1);
        if retained_lines < region.end {
            self.grid.reset_region(retained_lines..);
        }
        self.grid.cursor.point.line -= start.0;
        self.grid.clear_history();
        if !self.mode.contains(TermMode::ALT_SCREEN) {
            self.shell_zones.scroll(0, region.end.0, start.0, self.screen_lines(), 0);
            self.shell_zones.trim_history(Line(0));
            self.shell_zones.erase(retained_lines..region.end, Column(0)..Column(self.columns()));
        }
        self.selection = None;
        self.graphics.clear_screen(true);

        self.flush_grid_scroll();
        self.event_proxy.send_event(Event::VividClear);
        self.event_proxy.send_event(Event::MouseCursorDirty);
        self.mark_fully_damaged();
    }

    /// Create terminal state from configuration, dimensions, and an event listener.
    pub fn new<D: Dimensions>(config: Config, dimensions: &D, event_proxy: T) -> Term<T> {
        let num_cols = dimensions.columns();
        let num_lines = dimensions.screen_lines();

        let history_size = config.scrolling_history;
        let grid = Grid::new(num_lines, num_cols, history_size);
        let inactive_grid = Grid::new(num_lines, num_cols, 0);

        let tabs = TabStops::new(grid.columns());

        let scroll_region = Line(0)..Line(grid.screen_lines() as i32);

        // Initialize terminal damage, covering the entire terminal upon launch.
        let damage = TermDamageState::new(num_cols, num_lines);

        let mut graphics = KittyGraphics::new();
        if let Some((width, height)) = dimensions.cell_pixels() {
            graphics.set_cell(CellPixels::new(width.into(), height.into()));
        }

        Term {
            #[cfg(target_os = "macos")]
            accessibility_content_dirty: true,
            inactive_grid,
            styles: StyleTable::default(),
            scroll_region,
            scroll_columns: Column(0)..Column(num_cols),
            event_proxy,
            damage,
            config,
            grid,
            tabs,
            inactive_keyboard_mode_stack: Default::default(),
            keyboard_mode_stack: Default::default(),
            cursor_style: Default::default(),
            mouse_cursor_icon: Default::default(),
            colors: color::Colors::default(),
            title_stack: Default::default(),
            working_directory: Default::default(),
            shell_zones: Default::default(),
            is_focused: Default::default(),
            selection: Default::default(),
            title: Default::default(),
            mode: Default::default(),
            dcs_scanner: Default::default(),
            osc52_buffers: Default::default(),
            tmux_passthrough: Default::default(),
            pending_grid_scroll: None,
            pending_style: None,
            graphics,
        }
    }

    /// Accumulate a grid scroll instead of delivering it immediately.
    ///
    /// Merges into the pending scroll when that is equivalent, and otherwise delivers the pending
    /// one first so scrolls reach the scene in order.
    fn queue_grid_scroll(&mut self, origin: i32, end: i32, lines: i32, history_size: usize)
    where
        T: EventListener,
    {
        if !self.mode.contains(TermMode::ALT_SCREEN) {
            self.shell_zones.scroll(origin, end, lines, self.screen_lines(), history_size);
        }
        // Images live with the grid, so they move with it now rather than when the scene hears.
        if self.graphics.has_placements() {
            self.graphics.scroll(GraphicsScroll {
                top: origin,
                end,
                lines,
                screen_lines: i32::try_from(self.screen_lines()).unwrap_or(i32::MAX),
                history_top: i32::try_from(history_size).map_or(i32::MIN, |size| -size),
            });
        }

        match &mut self.pending_grid_scroll {
            Some(pending)
                if pending.origin == origin
                    && pending.end == end
                    && pending.lines.signum() == lines.signum() =>
            {
                pending.lines = pending.lines.saturating_add(lines);
                pending.history_size = history_size;
            },
            _ => {
                self.flush_grid_scroll();
                self.pending_grid_scroll =
                    Some(PendingGridScroll { origin, end, lines, history_size });
            },
        }
    }

    /// Deliver the accumulated grid scroll.
    ///
    /// Must run at the end of every parsed chunk and before any other event that reads or places
    /// anchors, so the scene never observes an anchor against a grid it has not been scrolled to.
    fn flush_grid_scroll(&mut self)
    where
        T: EventListener,
    {
        if let Some(pending) = self.pending_grid_scroll.take() {
            self.event_proxy.send_event(Event::VividGridScroll {
                origin: pending.origin,
                end: pending.end,
                lines: pending.lines,
                history_size: pending.history_size,
            });
        }
    }

    /// Advance terminal input while intercepting the bounded DCS queries that vvte's ANSI adapter
    /// otherwise discards before they reach [`Handler`].
    pub fn advance(&mut self, processor: &mut ansi::Processor, bytes: &[u8])
    where
        T: EventListener,
    {
        self.unwrap_pty(bytes, |term, decoded| term.advance_unwrapped(processor, decoded));
    }

    /// Unwrap transport envelopes before any PTY consumer handles their payload.
    pub(super) fn unwrap_pty(&mut self, bytes: &[u8], mut consume: impl FnMut(&mut Self, &[u8])) {
        let mut passthrough = mem::take(&mut self.tmux_passthrough);
        passthrough.push(bytes, |decoded| consume(self, decoded));
        self.tmux_passthrough = passthrough;
    }

    /// Advance the terminal parser on data whose transport envelopes have been removed.
    pub(super) fn advance_unwrapped(&mut self, processor: &mut ansi::Processor, bytes: &[u8])
    where
        T: EventListener,
    {
        self.invalidate_accessibility_content();
        // The scanner moves out of `self` so its borrowed spans can be handed straight to the
        // parser, which needs `&mut self` for the same terminal.
        let mut scanner = mem::take(&mut self.dcs_scanner);
        scanner.push(bytes, &mut |chunk| match chunk {
            DcsChunk::Bytes(bytes) => processor.advance(self, bytes),
            DcsChunk::Decrqss(request) => self.report_status_string(request),
            DcsChunk::Xtgettcap(request) => self.report_termcap(request),
            DcsChunk::Xtsettcap(request) => {
                // Parse and ignore. Applications cannot mutate the emulator's identity or
                // capability set, and no payload is logged.
                let _valid = request
                    .split(|byte| *byte == b';')
                    .all(|item| !item.is_empty() && decode_hex(item).is_some());
            },
        });
        self.dcs_scanner = scanner;

        self.flush_grid_scroll();
    }

    fn report_status_string(&self, request: &[u8])
    where
        T: EventListener,
    {
        let status = match request {
            b"m" => sgr_status(self.template_style()),
            b"r" => format!("{};{}r", self.scroll_region.start.0 + 1, self.scroll_region.end.0),
            b" q" => {
                // Vim probes DECSCUSR during startup. Report the actual style rather than an
                // unsupported-status reply, which Vim can treat as editing commands.
                let style = self.cursor_style();
                // DECSCUSR uses even codes for steady cursors and the preceding odd code for blink.
                let steady = match style.shape {
                    // Hollow and hidden are host styles without a DECSCUSR encoding.
                    CursorShape::Block | CursorShape::HollowBlock | CursorShape::Hidden => 2,
                    CursorShape::Underline => 4,
                    CursorShape::Beam => 6,
                };
                format!("{} q", steady - u8::from(style.blinking))
            },
            b"\"p" => "61;1\"p".to_owned(),
            b"\"q" => {
                let protected = self.template_style().attrs.contains(Flags::PROTECTED);
                format!("{}\"q", u8::from(protected))
            },
            b"s" => format!("{};{}s", self.scroll_columns.start.0 + 1, self.scroll_columns.end.0),
            _ => {
                self.event_proxy.send_event(Event::PtyWrite("\x1bP0$r\x1b\\".to_owned()));
                return;
            },
        };
        self.event_proxy.send_event(Event::PtyWrite(format!("\x1bP1$r{status}\x1b\\")));
    }

    /// Value of a terminfo capability, empty for one that is only present.
    ///
    /// String values match `extra/vivido.info`.
    fn termcap(&self, name: &[u8]) -> Option<Cow<'static, str>> {
        Some(match name {
            b"TN" => "xterm-vivido".into(),
            b"Co" => "256".into(),
            b"RGB" => "8".into(),
            b"Tc" => "".into(),
            b"cols" => self.columns().to_string().into(),
            b"lines" => self.screen_lines().to_string().into(),
            // Clipboard, cursor style and its reset, underline style, and underline color.
            b"Ms" => "\x1b]52;%p1%s;%p2%s\x07".into(),
            b"Ss" => "\x1b[%p1%d q".into(),
            b"Se" => "\x1b[0 q".into(),
            b"Smulx" => "\x1b[4:%p1%dm".into(),
            b"Setulc" => {
                concat!("\x1b[58:2::%p1%{65536}%/%d:", "%p1%{256}%/%{255}%&%d:", "%p1%{255}%&%dm")
                    .into()
            },
            _ => return None,
        })
    }

    fn report_termcap(&self, request: &[u8])
    where
        T: EventListener,
    {
        // Each name gets its own reply, so an unknown one cannot hide the rest of the request.
        for encoded_name in request.split(|byte| *byte == b';') {
            // A name that is not hex cannot be echoed back.
            let Some(name) = decode_hex(encoded_name).filter(|name| !name.is_empty()) else {
                self.event_proxy.send_event(Event::PtyWrite("\x1bP0+r\x1b\\".to_owned()));
                continue;
            };
            let encoded_name = String::from_utf8_lossy(encoded_name);
            let reply = match self.termcap(&name) {
                Some(value) if value.is_empty() => format!("\x1bP1+r{encoded_name}\x1b\\"),
                Some(value) => {
                    format!("\x1bP1+r{encoded_name}={}\x1b\\", encode_hex(value.as_bytes()))
                },
                None => format!("\x1bP0+r{encoded_name}\x1b\\"),
            };
            self.event_proxy.send_event(Event::PtyWrite(reply));
        }
    }

    /// Collect the information about the changes in the lines, which
    /// could be used to minimize the amount of drawing operations.
    ///
    /// User-controlled overlays like `Selection` are **not** part of the
    /// collected damage state. Those could easily be tracked by comparing their old and new
    /// value between adjacent frames.
    ///
    /// After reading damage [`reset_damage`] should be called.
    ///
    /// [`reset_damage`]: Self::reset_damage
    #[must_use]
    pub fn damage(&mut self) -> TermDamage<'_> {
        // Ensure the entire terminal is damaged after entering insert mode.
        // Leaving is handled in the ansi handler.
        if self.mode.contains(TermMode::INSERT) {
            self.mark_fully_damaged();
        }

        let previous_cursor = mem::replace(&mut self.damage.last_cursor, self.grid.cursor.point);

        if self.damage.full {
            return TermDamage::Full;
        }

        // Add information about old cursor position and new one if they are not the same, so we
        // cover everything that was produced by `Term::input`.
        if self.damage.last_cursor != previous_cursor {
            // Cursor coordinates are always inside viewport even if you have `display_offset`.
            let point = Point::new(previous_cursor.line.0 as usize, previous_cursor.column);
            self.damage.damage_point(point);
        }

        // Always damage current cursor.
        self.damage_cursor();

        // NOTE: damage which changes all the content when the display offset is non-zero (e.g.
        // scrolling) is handled via full damage.
        let display_offset = self.grid().display_offset();
        TermDamage::Partial(TermDamageIterator::new(&self.damage.lines, display_offset))
    }

    /// Resets the terminal damage information.
    pub fn reset_damage(&mut self) {
        self.damage.reset(self.columns());
    }

    #[inline]
    fn mark_fully_damaged(&mut self) {
        self.invalidate_accessibility_content();
        self.damage.full = true;
    }

    /// Invalidate once per parser batch or local grid mutation, independently of rendering.
    #[inline]
    pub(crate) fn invalidate_accessibility_content(&mut self) {
        #[cfg(target_os = "macos")]
        {
            self.accessibility_content_dirty = true;
        }
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn take_accessibility_content_dirty(&mut self) -> bool {
        mem::take(&mut self.accessibility_content_dirty)
    }

    /// Report the text area size if the application asked for in-band resize reports.
    ///
    /// Call this after the text area changed in cells or in pixels.
    pub fn report_resize(&self)
    where
        T: EventListener,
    {
        if !self.mode.contains(TermMode::IN_BAND_RESIZE) {
            return;
        }
        self.event_proxy.send_event(Event::TextAreaSizeRequest(Arc::new(|size| {
            let (lines, columns) = (size.num_lines, size.num_cols);
            let height = u32::from(lines) * u32::from(size.cell_height);
            let width = u32::from(columns) * u32::from(size.cell_width);
            format!("\x1b[48;{lines};{columns};{height};{width}t")
        })));
    }

    /// Set new options for the [`Term`].
    pub fn set_options(&mut self, options: Config)
    where
        T: EventListener,
    {
        let old_config = mem::replace(&mut self.config, options);
        if self.config.color_scheme != old_config.color_scheme
            && self.mode.contains(TermMode::COLOR_SCHEME_REPORTING)
        {
            self.report_color_scheme();
        }

        let title_event = match &self.title {
            Some(title) => Event::Title(title.clone()),
            None => Event::ResetTitle,
        };

        self.event_proxy.send_event(title_event);

        if self.mode.contains(TermMode::ALT_SCREEN) {
            self.inactive_grid.update_history(self.config.scrolling_history);
            self.shell_zones.trim_history(self.inactive_grid.topmost_line());
        } else {
            self.grid.update_history(self.config.scrolling_history);
            self.shell_zones.trim_history(self.grid.topmost_line());
        }

        if self.config.kitty_keyboard != old_config.kitty_keyboard {
            self.keyboard_mode_stack = Vec::new();
            self.inactive_keyboard_mode_stack = Vec::new();
            self.mode.remove(TermMode::KITTY_KEYBOARD_PROTOCOL);
        }

        // Damage everything on config updates.
        self.mark_fully_damaged();
    }

    /// Convert the active selection to a String.
    pub fn selection_to_string(&self) -> Option<String> {
        let selection_range = self.selection.as_ref().and_then(|s| s.to_range(self))?;
        let SelectionRange { start, end, .. } = selection_range;

        let mut res = String::new();

        match self.selection.as_ref() {
            Some(Selection { ty: SelectionType::Block, .. }) => {
                for line in (start.line.0..end.line.0).map(Line::from) {
                    res += self
                        .line_to_string(line, start.column..end.column, start.column.0 != 0)
                        .trim_end();
                    res += "\n";
                }

                res += self.line_to_string(end.line, start.column..end.column, true).trim_end();
            },
            // A line selection is a whole logical line, so it carries the terminating newline
            // that distinguishes it from a drag covering the same cells. `bounds_to_string`
            // strips at most one, so exactly one survives.
            Some(Selection { ty: SelectionType::Lines, .. }) => {
                res = self.bounds_to_string(start, end) + "\n";
            },
            _ => {
                res = self.bounds_to_string(start, end);
            },
        }

        Some(res)
    }

    /// Convert range between two points to a String.
    pub fn bounds_to_string(&self, start: Point, end: Point) -> String {
        let mut res = String::new();

        for line in (start.line.0..=end.line.0).map(Line::from) {
            let start_col = if line == start.line { start.column } else { Column(0) };
            let end_col = if line == end.line { end.column } else { self.last_column() };

            res += &self.line_to_string(line, start_col..end_col, line == end.line);
        }

        res.strip_suffix('\n').map(str::to_owned).unwrap_or(res)
    }

    /// Convert the currently visible terminal viewport to logical text.
    pub fn visible_text(&self) -> String {
        let display_offset = self.grid.display_offset() as i32;
        let start_line = Line(-display_offset);
        let end_line = start_line + self.screen_lines() as i32 - 1;
        self.bounds_to_string(
            Point::new(start_line, Column(0)),
            Point::new(end_line, self.last_column()),
        )
    }

    /// Convert the latest physical terminal rows to logical text.
    pub fn latest_text(&self, rows: usize) -> String {
        debug_assert!(rows > 0);

        let rows = cmp::min(rows, self.grid.total_lines());
        let end_line = self.grid.bottommost_line();
        let start_line = end_line - (rows as i32 - 1);
        self.bounds_to_string(
            Point::new(start_line, Column(0)),
            Point::new(end_line, self.last_column()),
        )
    }

    /// Convert one viewport row to text, without a trailing newline.
    ///
    /// `row` counts from the visible top; negative values count from the visible bottom
    /// (`-1` is the last row). An out-of-range row yields no text, which keeps a scoped wait
    /// pending rather than erroring on transient geometry.
    pub fn viewport_line_text(&self, row: i32) -> String {
        let screen_lines = self.screen_lines() as i32;
        let normalized = if row < 0 { screen_lines + row } else { row };
        if !(0..screen_lines).contains(&normalized) {
            return String::new();
        }
        let line = Line(-(self.grid.display_offset() as i32) + normalized);
        self.bounds_to_string(Point::new(line, Column(0)), Point::new(line, self.last_column()))
            .trim_end()
            .to_owned()
    }

    /// Convert a viewport rectangle to newline-joined row text.
    ///
    /// Coordinates are zero-based from the visible top-left; the rectangle is clamped to the
    /// viewport, and rows outside it contribute no text.
    pub fn viewport_rect_text(&self, col: u16, row: u16, width: u16, height: u16) -> String {
        let screen_lines = self.screen_lines() as u32;
        let last_col = self.last_column().0;
        let start_col = usize::from(col);
        let mut rows = Vec::new();
        for offset in 0..u32::from(height) {
            let viewport_row = u32::from(row).saturating_add(offset);
            if viewport_row >= screen_lines || start_col > last_col {
                continue;
            }
            let line = Line(-(self.grid.display_offset() as i32) + viewport_row as i32);
            let end_col =
                start_col.saturating_add(usize::from(width).saturating_sub(1)).min(last_col);
            rows.push(
                self.line_to_string(line, Column(start_col)..Column(end_col), true)
                    .trim_end()
                    .to_owned(),
            );
        }
        rows.join("\n")
    }

    /// Convert a single line in the grid to a String.
    fn line_to_string(
        &self,
        line: Line,
        cols: Range<Column>,
        include_wrapped_wide: bool,
    ) -> String {
        self.line_to_string_with_spans(line, cols, include_wrapped_wide).0
    }

    /// Find every non-overlapping pattern match on the visible viewport.
    ///
    /// Rows are the same trimmed row text `wait text` matches against, so a waited-for string
    /// is always findable here too, and each match carries its cell rectangle. Matching stays
    /// within one viewport row: a match never spans a soft wrap, because a multi-row span has
    /// no single cell rectangle to click. Zero-width regex matches are skipped for the same
    /// reason. An empty pattern or an invalid regex yields no matches.
    pub fn find_viewport_text(
        &self,
        needle: &[u8],
        regex: bool,
        max_matches: usize,
    ) -> Vec<ViewportTextMatch> {
        if needle.is_empty() || max_matches == 0 {
            return Vec::new();
        }
        let matcher = RowMatcher::new(needle, regex);
        let Some(matcher) = matcher else {
            return Vec::new();
        };

        let mut matches = Vec::new();
        for viewport_row in 0..self.screen_lines() as i32 {
            let line = Line(-(self.grid.display_offset() as i32) + viewport_row);
            let (full, spans) =
                self.line_to_string_with_spans(line, Column(0)..self.last_column(), false);
            let row = full.trim_end();
            if row.is_empty() || spans.is_empty() {
                continue;
            }
            for (start, end) in matcher.find_all(row.as_bytes()) {
                if start == end {
                    continue;
                }
                let (Some(first), Some(last)) =
                    (span_at(&spans, start), end.checked_sub(1).and_then(|at| span_at(&spans, at)))
                else {
                    debug_assert!(false, "find match outside its row spans");
                    continue;
                };
                matches.push(ViewportTextMatch {
                    row: viewport_row,
                    col_start: first.col,
                    col_end: first.col.max(last.col + last.width - 1),
                    text: row[start..end].to_owned(),
                });
                if matches.len() >= max_matches {
                    return matches;
                }
            }
        }
        matches
    }

    /// Convert a single line in the grid to a String, recording which cell produced each byte.
    fn line_to_string_with_spans(
        &self,
        line: Line,
        mut cols: Range<Column>,
        include_wrapped_wide: bool,
    ) -> (String, Vec<RowTextSpan>) {
        let mut text = String::new();
        let mut spans = Vec::new();

        let grid_line = &self.grid[line];
        let line_length = cmp::min(grid_line.line_length(), cols.end + 1);

        // Include wide char when trailing spacer is selected.
        if grid_line[cols.start].layout().contains(Flags::WIDE_CHAR_SPACER) {
            cols.start -= 1;
        }

        let mut tab_mode = false;
        for column in (cols.start.0..line_length.0).map(Column::from) {
            let cell = &grid_line[column];

            // Skip over cells until next tab-stop once a tab was found.
            if tab_mode {
                if self.tabs[column] || cell.c() != ' ' {
                    tab_mode = false;
                } else {
                    continue;
                }
            }

            if cell.c() == '\t' {
                tab_mode = true;
            }

            if !cell.layout().intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
            {
                let start = text.len();
                // Push cells primary character.
                text.push(cell.c());

                // Push zero-width characters.
                for c in grid_line.zerowidth(cell).into_iter().flatten() {
                    text.push(*c);
                }
                spans.push(RowTextSpan {
                    start,
                    end: text.len(),
                    col: column.0,
                    width: if cell.layout().contains(Flags::WIDE_CHAR) { 2 } else { 1 },
                });
            }
        }

        if cols.end >= self.columns() - 1
            && (line_length.0 == 0
                || !self.grid[line][line_length - 1].layout().contains(Flags::WRAPLINE))
        {
            text.push('\n');
        }

        // If wide char is not part of the selection, but leading spacer is, include it.
        if line_length == self.columns()
            && line_length.0 >= 2
            && grid_line[line_length - 1].layout().contains(Flags::LEADING_WIDE_CHAR_SPACER)
            && include_wrapped_wide
        {
            text.push(self.grid[line - 1i32][Column(0)].c());
        }

        (text, spans)
    }

    /// Terminal content required for rendering.
    #[inline]
    pub fn renderable_content(&self) -> RenderableContent<'_>
    where
        T: EventListener,
    {
        RenderableContent::new(self)
    }

    /// Access to the raw grid data structure.
    pub fn grid(&self) -> &Grid<Cell> {
        &self.grid
    }

    /// The styles this terminal's cells refer to.
    pub fn styles(&self) -> &StyleTable {
        &self.styles
    }

    /// Mutable access to the styles this terminal's cells refer to.
    pub fn styles_mut(&mut self) -> &mut StyleTable {
        self.invalidate_accessibility_content();
        &mut self.styles
    }

    /// The colors and styling attributes of `cell`, a cell of this terminal.
    #[inline]
    pub fn style(&self, cell: &Cell) -> &Style {
        self.styles.get(cell.style())
    }

    /// The combining characters drawn over the cell at `point`, if any.
    #[inline]
    pub fn zerowidth(&self, point: Point) -> Option<&[char]> {
        let row = &self.grid[point.line];
        row.zerowidth(&row[point.column])
    }

    /// `cell`, a cell of `row` in this terminal, with its style and extra content written out.
    pub fn serialized_cell(
        &self,
        row: &Row<Cell>,
        cell: &Cell,
    ) -> crate::terminal::term::cell::SerializedCell {
        crate::terminal::term::cell::SerializedCell::new(cell, &self.styles, row.extras())
    }

    /// Append combining characters to the cell at `point`.
    ///
    /// Kept out of line: combining characters are rare, and inlining the table update into the
    /// print loops slowed every other character down.
    #[inline(never)]
    pub(crate) fn push_zerowidths(&mut self, point: Point, chars: impl Iterator<Item = char>) {
        self.grid[point.line].update_extra(point.column, |extra| extra.zerowidth.extend(chars));
    }

    /// The OSC 8 hyperlink of `cell`, a cell of this terminal.
    #[inline]
    pub fn hyperlink(&self, cell: &Cell) -> Option<crate::terminal::term::cell::Hyperlink> {
        self.style(cell).hyperlink.clone()
    }

    /// The style new output is written with.
    #[inline]
    fn template_style(&self) -> &Style {
        self.styles.get(self.grid.cursor.template.style())
    }

    /// Change the style new output is written with.
    ///
    /// Inside an SGR sequence the change goes to the sequence's working style, which
    /// [`Handler::finish_attributes`] resolves once.
    #[inline]
    fn update_template_style(&mut self, update: impl FnOnce(&mut Style)) {
        if let Some(style) = &mut self.pending_style {
            update(style);
            return;
        }
        let mut style = self.template_style().clone();
        update(&mut style);
        self.set_template_style(style);
    }

    #[inline]
    fn set_template_style(&mut self, style: Style) {
        let previous = self.template_style();
        if style == *previous {
            return;
        }
        let new_background = style.bg != previous.bg;
        let bg = style.bg;
        let id = self.styles.intern(style);
        self.grid.cursor.template.set_style(id);
        if new_background {
            let erase = self.styles.intern(Style { bg, ..Style::default() });
            self.grid.cursor.erase.set_style(erase);
        }
        if self.styles.needs_sweep(self.stored_cells()) {
            self.sweep_styles();
        }
    }

    /// Number of cells a sweep visits: every stored row of both grids.
    fn stored_cells(&self) -> usize {
        self.grid.stored_cells().saturating_add(self.inactive_grid.stored_cells())
    }

    /// Drop styles no cell refers to any more and renumber the rest.
    ///
    /// Walks every cell of both screens, scrollback and cached rows included, and every cursor
    /// that can write or erase them. Runs only once the table has grown enough since the last
    /// sweep; see [`StyleTable::needs_sweep`].
    #[cold]
    fn sweep_styles(&mut self) {
        let mut marks = self.styles.marks();
        for grid in [&mut self.grid, &mut self.inactive_grid] {
            grid.for_each_cell_mut(|cell| marks.mark(cell.style()));
        }
        let remap = self.styles.compact(marks);
        for grid in [&mut self.grid, &mut self.inactive_grid] {
            grid.for_each_cell_mut(|cell| cell.set_style(remap.get(cell.style())));
        }
        debug!("Style sweep kept {} styles", self.styles.len());
    }

    /// Whether `column` is currently configured as a horizontal tab stop.
    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    #[inline]
    pub(crate) fn is_tab_stop(&self, column: Column) -> bool {
        self.tabs[column]
    }

    /// Mutable access to the raw grid data structure.
    pub fn grid_mut(&mut self) -> &mut Grid<Cell> {
        self.invalidate_accessibility_content();
        &mut self.grid
    }

    /// Resize terminal to new dimensions.
    pub fn resize<S: Dimensions>(&mut self, size: S) {
        self.resize_with_tracking(size, &mut []);
    }

    fn resize_grid_to<S: Dimensions>(&mut self, size: S) {
        let old_cols = self.columns();
        let old_lines = self.screen_lines();

        let num_cols = size.columns();
        let num_lines = size.screen_lines();

        // A font change resizes the cells without necessarily changing how many there are.
        if let Some((width, height)) = size.cell_pixels() {
            self.graphics.set_cell(CellPixels::new(width.into(), height.into()));
        }

        if old_cols == num_cols && old_lines == num_lines {
            debug!("Term::resize dimensions unchanged");
            return;
        }

        debug!("New num_cols is {num_cols} and num_lines is {num_lines}");

        let history_size = self.history_size();
        let mut delta = num_lines as i32 - old_lines as i32;
        let min_delta = cmp::min(0, num_lines as i32 - self.grid.cursor.point.line.0 - 1);
        delta = cmp::min(cmp::max(delta, min_delta), history_size as i32);

        let is_alt = self.mode.contains(TermMode::ALT_SCREEN);
        resize_grid(&mut self.grid, !is_alt, num_lines, num_cols);
        resize_grid(&mut self.inactive_grid, is_alt, num_lines, num_cols);

        // Invalidate selection and tabs only when necessary.
        if old_cols != num_cols {
            self.selection = None;

            // Recreate tabs list.
            self.tabs.resize(num_cols);
        } else if let Some(selection) = self.selection.take() {
            let max_lines = cmp::max(num_lines, old_lines) as i32;
            let range = Line(0)..Line(max_lines);
            self.selection = selection.rotate(self, &range, -delta);
        }

        // Reset scrolling region.
        self.scroll_region = Line(0)..Line(self.screen_lines() as i32);
        self.scroll_columns = Column(0)..Column(self.columns());

        // Resize damage information.
        self.invalidate_accessibility_content();
        self.damage.resize(num_cols, num_lines);
    }

    /// Resize the terminal while carrying semantic positions through the exact grid operations.
    ///
    /// Positions which are erased or evicted during resize are returned as `None`. Kitty graphics
    /// placements are carried the same way, so an image stays with the text it was placed beside
    /// when the grid reflows.
    pub fn resize_with_tracking<S: Dimensions>(
        &mut self,
        size: S,
        positions: &mut [Option<ResizePoint>],
    ) {
        if self.columns() == size.columns() && self.screen_lines() == size.screen_lines() {
            self.resize_grid_to(size);
            return;
        }

        let anchors = self.graphics.anchors();

        // Placements are tracked after the caller's positions, in the order the stores hold them.
        let mut tracked = Vec::with_capacity(positions.len() + anchors.len());
        tracked.extend_from_slice(positions);
        tracked.extend(anchors.iter().map(|&(alternate, _, line, column)| {
            let column = Column(usize::try_from(column).ok()?);
            Some(ResizePoint { point: Point::new(Line(line), column), alternate })
        }));

        let shell_start = tracked.len();
        tracked.extend(self.shell_zones.resize_points());
        if tracked.is_empty() {
            self.resize_grid_to(size);
            return;
        }

        let active_is_alternate = self.mode.contains(TermMode::ALT_SCREEN);
        for (index, position) in tracked.iter_mut().enumerate() {
            let Some(point) = *position else {
                continue;
            };
            let grid = if point.alternate == active_is_alternate {
                &mut self.grid
            } else {
                &mut self.inactive_grid
            };
            if point.point.line < grid.topmost_line()
                || point.point.line > grid.bottommost_line()
                || point.point.column >= grid.columns()
            {
                *position = None;
                continue;
            }
            grid[point.point.line]
                .update_extra(point.point.column, |extra| extra.vivid_resize_tracking.push(index));
        }

        self.resize_grid_to(size);
        tracked.fill(None);

        Self::collect_resize_tracking(&mut self.grid, active_is_alternate, &mut tracked);
        Self::collect_resize_tracking(&mut self.inactive_grid, !active_is_alternate, &mut tracked);

        let (tracked, shell) = tracked.split_at(shell_start);
        self.shell_zones.apply_resize(shell);
        let (caller, placements) = tracked.split_at(positions.len());
        positions.copy_from_slice(caller);
        if !anchors.is_empty() {
            // `apply_anchors` visits placements in the order `anchors` listed them.
            let mut moved = placements.iter();
            self.graphics.apply_anchors(|_, _| {
                let point = (*moved.next()?)?.point;
                Some((point.line.0, i32::try_from(point.column.0).ok()?))
            });
        }
    }

    fn collect_resize_tracking(
        grid: &mut Grid<Cell>,
        alternate: bool,
        positions: &mut [Option<ResizePoint>],
    ) {
        for line in grid.topmost_line().0..=grid.bottommost_line().0 {
            let line = Line(line);
            let occupied = grid[line].occupied_len();
            for column in 0..occupied {
                let point = Point::new(line, Column(column));
                let row = &mut grid[line];
                let Some(extra) = row.extras().get(row[point.column].extra()) else { continue };
                if extra.vivid_resize_tracking.is_empty() {
                    continue;
                }
                let tracking = extra.vivid_resize_tracking.clone();
                row.update_extra(point.column, |extra| extra.vivid_resize_tracking.clear());
                for index in tracking {
                    if let Some(position) = positions.get_mut(index) {
                        *position = Some(ResizePoint { point, alternate });
                    }
                }
            }
        }
    }

    /// Active terminal modes.
    #[inline]
    pub fn mode(&self) -> &TermMode {
        &self.mode
    }

    /// Swap primary and alternate screen buffer.
    pub fn swap_alt(&mut self)
    where
        T: EventListener,
    {
        if !self.mode.contains(TermMode::ALT_SCREEN) {
            // Set alt screen cursor to the current primary screen cursor.
            self.inactive_grid.cursor = self.grid.cursor.clone();

            // Drop information about the primary screens saved cursor.
            self.save_cursor();

            // Reset alternate screen contents.
            self.inactive_grid.reset_region(..);
        }

        mem::swap(&mut self.keyboard_mode_stack, &mut self.inactive_keyboard_mode_stack);
        self.apply_keyboard_mode();

        mem::swap(&mut self.grid, &mut self.inactive_grid);
        self.mode ^= TermMode::ALT_SCREEN;
        self.selection = None;
        self.graphics.set_alternate(self.mode.contains(TermMode::ALT_SCREEN));
        self.flush_grid_scroll();
        self.event_proxy.send_event(Event::VividScreenSwap {
            alternate: self.mode.contains(TermMode::ALT_SCREEN),
        });
        self.mark_fully_damaged();
    }

    /// Scroll screen down.
    ///
    /// Text moves down; clear at bottom
    /// Expects origin to be in scroll range.
    #[inline]
    fn scroll_down_relative(&mut self, origin: Line, mut lines: usize)
    where
        T: EventListener,
    {
        trace!("Scrolling down relative: origin={origin}, lines={lines}");

        lines = cmp::min(lines, (self.scroll_region.end - self.scroll_region.start).0 as usize);
        lines = cmp::min(lines, (self.scroll_region.end - origin).0 as usize);

        let region = origin..self.scroll_region.end;
        if self.has_horizontal_margins() {
            self.scroll_rectangle(region, -(lines as i32));
            return;
        }

        // Scroll selection.
        self.selection =
            self.selection.take().and_then(|s| s.rotate(self, &region, -(lines as i32)));

        // Scroll between origin and bottom
        self.grid.scroll_down(&region, lines);
        if lines > 0 {
            let (end, history_size) = (self.scroll_region.end.0, self.history_size());
            self.queue_grid_scroll(origin.0, end, -(lines as i32), history_size);
        }
        self.mark_fully_damaged();
    }

    /// Scroll screen up
    ///
    /// Text moves up; clear at top
    /// Expects origin to be in scroll range.
    #[inline]
    fn scroll_up_relative(&mut self, origin: Line, lines: usize)
    where
        T: EventListener,
    {
        self.scroll_up_relative_resetting(origin, lines, true);
    }

    /// Scroll up like [`Term::scroll_up_relative`]; with `reset` false, a one-line scroll leaves
    /// the line entering at the bottom uncleared (see [`Grid::scroll_up_unreset`]) and returns
    /// true. A region too small to scroll returns false.
    fn scroll_up_relative_resetting(&mut self, origin: Line, mut lines: usize, reset: bool) -> bool
    where
        T: EventListener,
    {
        trace!("Scrolling up relative: origin={origin}, lines={lines}");

        lines = cmp::min(lines, (self.scroll_region.end - self.scroll_region.start).0 as usize);

        let region = origin..self.scroll_region.end;
        if self.has_horizontal_margins() {
            self.scroll_rectangle(region, lines as i32);
            return false;
        }

        // Scroll selection.
        self.selection = self.selection.take().and_then(|s| s.rotate(self, &region, lines as i32));

        let unreset = !reset && lines == 1;
        if unreset {
            self.grid.scroll_up_unreset(&region);
        } else {
            self.grid.scroll_up(&region, lines);
        }

        if lines > 0 {
            let (end, history_size) = (self.scroll_region.end.0, self.history_size());
            self.queue_grid_scroll(origin.0, end, lines as i32, history_size);
        }

        self.mark_fully_damaged();
        unreset
    }

    /// Whether scrolling is restricted to a proper subset of the columns.
    #[inline]
    fn has_horizontal_margins(&self) -> bool {
        self.scroll_columns.start.0 != 0 || self.scroll_columns.end.0 != self.columns()
    }

    /// Horizontal movement bounds from the current column.
    fn cursor_columns(&self) -> Range<Column> {
        let column = self.grid.cursor.point.column;
        let left =
            if column >= self.scroll_columns.start { self.scroll_columns.start } else { Column(0) };
        let right = if column < self.scroll_columns.end {
            self.scroll_columns.end
        } else {
            Column(self.columns())
        };
        left..right
    }

    /// Scroll just the text rectangle without rotating rows or adding scrollback.
    fn scroll_rectangle(&mut self, rows: Range<Line>, lines: i32) {
        if lines == 0 {
            return;
        }

        let columns = self.scroll_columns.clone();
        if !self.mode.contains(TermMode::ALT_SCREEN) {
            self.shell_zones.erase(rows.clone(), columns.clone());
        }
        let erase = self.grid.cursor.erase.clone();
        let amount = lines.unsigned_abs().min((rows.end - rows.start).0 as u32) as i32;

        // A wide glyph split by the rectangle cannot move as a pair.
        for row in rows.start.0..rows.end.0 {
            clear_wide_boundary(&mut self.grid[Line(row)], columns.start, &erase);
            clear_wide_boundary(&mut self.grid[Line(row)], columns.end, &erase);
        }

        let remaining_end = rows.end.0 - amount;
        let vacated = if lines > 0 {
            for row in rows.start.0..remaining_end {
                self.grid.copy_columns(Line(row + amount), Line(row), columns.clone());
            }
            remaining_end..rows.end.0
        } else {
            for row in (rows.start.0..remaining_end).rev() {
                self.grid.copy_columns(Line(row), Line(row + amount), columns.clone());
            }
            rows.start.0..rows.start.0 + amount
        };
        for row in vacated {
            self.grid[Line(row)][columns.clone()].fill(erase.clone());
        }

        self.selection = self.selection.take().filter(|s| !s.intersects_range(rows));
        self.mark_fully_damaged();
    }

    fn set_reverse_video(&mut self, enabled: bool) {
        if self.mode.contains(TermMode::REVERSE_VIDEO) != enabled {
            self.mode.set(TermMode::REVERSE_VIDEO, enabled);
            self.mark_fully_damaged();
        }
    }

    fn deccolm(&mut self)
    where
        T: EventListener,
    {
        // Setting 132 column font makes no sense, but run the other side effects.
        // Clear scrolling region.
        self.mode.remove(TermMode::LEFT_RIGHT_MARGIN);
        self.scroll_columns = Column(0)..Column(self.columns());
        self.set_scrolling_region(1, None);

        // Clear grid.
        self.grid.reset_region(..);
        self.graphics.clear_screen(false);
        self.mark_fully_damaged();
    }

    #[inline]
    /// Mark the terminal as exited and notify its listener.
    pub fn exit(&mut self)
    where
        T: EventListener,
    {
        self.event_proxy.send_event(Event::Exit);
    }

    /// Attach an authenticated Vivid marker to the cursor position after all preceding PTY bytes
    /// have been interpreted.
    pub(crate) fn vivid_marker(&mut self, marker: String)
    where
        T: EventListener,
    {
        // An anchor is placed at a grid line, so it must not overtake a scroll of that grid.
        self.flush_grid_scroll();
        let point = self.grid.cursor.point;
        self.event_proxy.send_event(Event::VividMarker {
            marker,
            line: point.line.0,
            column: point.column.0,
            alternate: self.mode.contains(TermMode::ALT_SCREEN),
        });
    }

    /// Forward a parsed OSC desktop-notification request to the owning window.
    pub(crate) fn desktop_notification(
        &self,
        notification: crate::osc_notification::OscNotification,
    ) where
        T: EventListener,
    {
        self.event_proxy.send_event(Event::DesktopNotification(notification));
    }

    /// Keep the OSC 7 host and path for this terminal's own directory namespace.
    pub(crate) fn working_directory_report(&mut self, report: OscWorkingDirectory)
    where
        T: EventListener,
    {
        if self.working_directory.as_ref() != Some(&report) {
            self.event_proxy.send_event(Event::WorkingDirectory {
                host: report.host.clone(),
                path: report.path.clone(),
            });
            self.working_directory = Some(report);
        }
    }

    /// Forward an OSC 9;4 progress report to the owning window.
    pub(crate) fn progress_report(&self, report: crate::osc_notification::ProgressReport)
    where
        T: EventListener,
    {
        self.event_proxy.send_event(Event::Progress(report));
    }

    /// Kitty graphics images and placements of this terminal.
    pub fn graphics(&self) -> &KittyGraphics {
        &self.graphics
    }

    /// Queue compressed-image decodes for [`Self::take_graphics_jobs`] instead of running them
    /// while the command is parsed.
    ///
    /// Only a driver that drains the queue after every batch of input may turn this on; an image
    /// whose decode nobody runs never appears.
    pub(crate) fn set_deferred_graphics_decode(&mut self, defer: bool) {
        self.graphics.set_deferred_decode(defer);
    }

    /// Whether [`Self::take_graphics_jobs`] would return anything.
    pub(crate) fn has_graphics_jobs(&self) -> bool {
        self.graphics.has_jobs()
    }

    /// Image decodes waiting to be run, which needs no access to the terminal.
    pub(crate) fn take_graphics_jobs(&mut self) -> Vec<QueuedJob> {
        self.graphics.take_jobs()
    }

    /// Install the results of [`Self::take_graphics_jobs`] and send the replies they were holding.
    pub(crate) fn finish_graphics_jobs(&mut self, finished: Vec<FinishedJob>)
    where
        T: EventListener,
    {
        self.graphics.finish_jobs(finished);
        self.flush_graphics_replies();
    }

    /// Input consumed by graphics commands since the last call that changed nothing visible, and
    /// whether any graphics command did change something.
    pub(crate) fn take_graphics_activity(&mut self) -> (usize, bool) {
        (self.graphics.take_quiet_bytes(), self.graphics.take_dirty())
    }

    /// Write every graphics reply that is ready to the application.
    fn flush_graphics_replies(&mut self)
    where
        T: EventListener,
    {
        while let Some(reply) = self.graphics.pop_reply() {
            self.event_proxy.send_event(Event::PtyWrite(reply));
        }
    }

    /// Move the cursor past an image placed at it, the way Kitty does.
    ///
    /// The cursor ends on the image's last row, in the column after its right edge, or at the
    /// start of the following line when the image reaches the right margin. It moves down by line
    /// feeds, so an image placed near the bottom scrolls the screen, and itself with it.
    fn advance_past_image(&mut self, columns: u32, rows: u32)
    where
        T: EventListener,
    {
        let mut column = self.grid.cursor.point.column.0.saturating_add(columns as usize);
        let mut down = rows.saturating_sub(1) as usize;
        if column >= self.columns() {
            column = 0;
            down += 1;
        }
        // After a screenful of line feeds everything has scrolled away; more would do nothing.
        for _ in 0..down.min(self.screen_lines()) {
            self.linefeed();
        }
        self.damage_cursor();
        self.grid.cursor.point.column = Column(column);
        self.grid.cursor.input_needs_wrap = false;
        self.damage_cursor();
    }

    /// Scroll display to point if it is outside of viewport.
    pub fn scroll_to_point(&mut self, point: Point)
    where
        T: EventListener,
    {
        let display_offset = self.grid.display_offset() as i32;
        let screen_lines = self.grid.screen_lines() as i32;

        if point.line < -display_offset {
            let lines = point.line + display_offset;
            self.scroll_display(Scroll::Delta(-lines.0));
        } else if point.line >= (screen_lines - display_offset) {
            let lines = point.line + display_offset - screen_lines + 1i32;
            self.scroll_display(Scroll::Delta(-lines.0));
        }
    }

    /// Jump to the end of a wide cell.
    pub fn expand_wide(&self, mut point: Point, direction: Direction) -> Point {
        let flags = self.grid[point.line][point.column].layout();

        match direction {
            Direction::Right if flags.contains(Flags::LEADING_WIDE_CHAR_SPACER) => {
                point.column = Column(1);
                point.line += 1;
            },
            Direction::Right if flags.contains(Flags::WIDE_CHAR) => {
                point.column = cmp::min(point.column + 1, self.last_column());
            },
            Direction::Left if flags.intersects(Flags::WIDE_CHAR | Flags::WIDE_CHAR_SPACER) => {
                if flags.contains(Flags::WIDE_CHAR_SPACER) {
                    point.column -= 1;
                }

                let prev = point.sub(self, Boundary::Grid, 1);
                if self.grid[prev].layout().contains(Flags::LEADING_WIDE_CHAR_SPACER) {
                    point = prev;
                }
            },
            _ => (),
        }

        point
    }

    /// Active terminal cursor style.
    #[inline]
    pub fn cursor_style(&self) -> CursorStyle {
        self.cursor_style.unwrap_or(self.config.default_cursor_style)
    }

    /// Pointer shape requested with OSC 22, if the application set one.
    #[inline]
    pub fn mouse_cursor_icon(&self) -> Option<CursorIcon> {
        self.mouse_cursor_icon
    }

    /// Working directory reported with OSC 7 by the local shell.
    #[inline]
    pub fn working_directory(&self) -> Option<&str> {
        let directory = self.working_directory.as_ref()?;
        crate::daemon::is_local_host(&directory.host).then_some(directory.path.as_str())
    }

    /// Host and path reported by the shell, including a remote shell's namespace.
    pub fn reported_directory(&self) -> Option<(&str, &str)> {
        let directory = self.working_directory.as_ref()?;
        Some((&directory.host, &directory.path))
    }

    pub(crate) fn shell_zones(
        &self,
    ) -> impl DoubleEndedIterator<Item = super::shell_zones::Zone> + '_ {
        self.shell_zones.zones().filter(|_| !self.mode.contains(TermMode::ALT_SCREEN))
    }

    pub(crate) fn shell_prompt_scroll(&mut self, direction: Direction) -> Option<Scroll> {
        if self.mode.contains(TermMode::ALT_SCREEN) {
            return None;
        }
        self.shell_zones
            .navigate(
                direction,
                self.grid.cursor.point.line,
                self.grid.display_offset(),
                self.history_size(),
            )
            .map(Scroll::Delta)
    }

    pub(crate) fn select_shell_output(&mut self, point: Point) -> bool {
        use crate::osc_notification::ShellIntegrationMarker;
        use crate::terminal::index::Side;

        let top = Line(-(self.grid.display_offset() as i32));
        let bottom = top + self.screen_lines();
        let mut best = None;
        let mut zones = self.shell_zones().rev();
        for zone in &mut zones {
            if zone.kind != ShellIntegrationMarker::CommandOutputStart
                || zone.end.0.line < top
                || zone.start.0.line >= bottom
            {
                continue;
            }
            let starts_before_cell =
                zone.start.0 < point || (zone.start.0 == point && zone.start.1 == Side::Left);
            let ends_after_cell =
                point < zone.end.0 || (point == zone.end.0 && zone.end.1 == Side::Right);
            if starts_before_cell && ends_after_cell {
                best = Some(zone);
                break;
            }
            if best.is_none() {
                best = Some(zone);
            }
        }
        drop(zones);
        let Some(zone) = best else { return false };
        let mut selection = Selection::new(SelectionType::Simple, zone.start.0, zone.start.1);
        selection.update(zone.end.0, zone.end.1);
        self.selection = Some(selection);
        self.mark_fully_damaged();
        true
    }

    pub(crate) fn osc52_buffer(&self, index: u8) -> Option<String> {
        self.osc52_buffers.load(index)
    }

    pub(crate) fn set_osc52_buffer(&mut self, index: u8, text: Arc<str>) {
        self.osc52_buffers.store(index, text);
    }

    /// Borrow dynamic terminal palette overrides.
    pub fn colors(&self) -> &Colors {
        &self.colors
    }

    /// Insert a linebreak at the current cursor position.
    #[inline]
    fn wrapline(&mut self)
    where
        T: EventListener,
    {
        self.wrapline_recycling(false);
    }

    /// Wrap like [`Term::wrapline`]. With `recycle`, a wrap that scrolls the region leaves the
    /// cursor's new line uncleared and returns true; the caller must then write it with
    /// [`Row::reset_with_prefix`] before anything else reads the grid.
    fn wrapline_recycling(&mut self, recycle: bool) -> bool
    where
        T: EventListener,
    {
        if !self.mode.contains(TermMode::LINE_WRAP) {
            return false;
        }

        trace!("Wrapping input");

        let point = self.grid.cursor.point;
        let inside = self.scroll_columns.contains(&point.column);
        let left = if inside { self.scroll_columns.start } else { Column(0) };
        // Full-row reflow metadata cannot represent a line wrapped in a column rectangle.
        if !self.has_horizontal_margins() {
            self.grid.cursor_cell().insert_layout(Flags::WRAPLINE);
        }

        let mut recycled = false;
        if recycle && inside && point.line + 1 == self.scroll_region.end {
            let origin = self.scroll_region.start;
            recycled = self.scroll_up_relative_resetting(origin, 1, false);
        } else if self.grid.cursor.point.line + 1 >= self.scroll_region.end {
            self.linefeed();
        } else {
            self.damage_cursor();
            self.grid.cursor.point.line += 1;
        }

        self.grid.cursor.point.column = left;
        self.grid.cursor.input_needs_wrap = false;
        self.damage_cursor();
        recycled
    }

    /// Write `c` to the cell at the cursor position with the given layout flags.
    #[inline(always)]
    fn write_at_cursor(&mut self, c: char, layout: Flags) {
        let style = self.grid.cursor.template.style();

        let mut cursor_cell = self.grid.cursor_cell();

        // Clear all related cells when overwriting a fullwidth cell.
        if cursor_cell.layout().intersects(Flags::WIDE_CHAR | Flags::WIDE_CHAR_SPACER) {
            // Remove wide char and spacer.
            let wide = cursor_cell.layout().contains(Flags::WIDE_CHAR);
            let point = self.grid.cursor.point;
            if wide && point.column < self.last_column() {
                self.grid[point.line][point.column + 1].remove_layout(Flags::WIDE_CHAR_SPACER);
            } else if point.column > 0 {
                self.grid[point.line][point.column - 1].clear_wide();
            }

            // Remove leading spacers.
            if point.column <= 1 && point.line != self.topmost_line() {
                let column = self.last_column();
                self.grid[point.line - 1i32][column].remove_layout(Flags::LEADING_WIDE_CHAR_SPACER);
            }

            cursor_cell = self.grid.cursor_cell();
        }

        cursor_cell.write(c, style, layout);
    }

    #[inline]
    fn damage_cursor(&mut self) {
        // The normal cursor coordinates are always in viewport.
        let point =
            Point::new(self.grid.cursor.point.line.0 as usize, self.grid.cursor.point.column);
        self.damage.damage_point(point);
    }

    /// Erase unprotected cells in one row while preserving whole wide glyphs.
    fn erase_unprotected(&mut self, line: Line, mut columns: Range<Column>) {
        let width = self.columns();
        let row = &mut self.grid[line];
        if row[columns.start].has_layout(Flags::WIDE_CHAR_SPACER) && columns.start.0 > 0 {
            columns.start -= 1;
        }
        if columns.end.0 < width && row[columns.end].has_layout(Flags::WIDE_CHAR_SPACER) {
            columns.end += 1;
        }

        for cell in &mut self.grid[line][columns.clone()] {
            let style = cell.style();
            if !self.styles.get(style).attrs.contains(Flags::PROTECTED) {
                // Selective erase retains the rendition at each erased position.
                cell.write(' ', style, Flags::empty());
            }
        }
        self.selection = self.selection.take().filter(|s| !s.intersects_range(line..=line));
        self.damage.damage_line(line.0 as usize, columns.start.0, columns.end.0 - 1);
    }

    /// Move to an already resolved row and column.
    fn move_cursor_to(&mut self, row: Line, column: Column) {
        self.damage_cursor();
        self.grid.cursor.point = Point::new(row, column);
        self.grid.cursor.input_needs_wrap = false;
        self.damage_cursor();
    }

    fn move_cursor_vertical(&mut self, lines: i32) {
        let point = self.grid.cursor.point;
        let top =
            if point.line >= self.scroll_region.start { self.scroll_region.start } else { Line(0) };
        let bottom = if point.line < self.scroll_region.end {
            self.scroll_region.end - 1
        } else {
            self.bottommost_line()
        };
        self.move_cursor_to((point.line + lines).clamp(top, bottom), point.column);
    }

    /// Keyboard modes in effect: the top of the active screen's stack.
    fn keyboard_mode(&self) -> KeyboardModes {
        self.keyboard_mode_stack.last().copied().unwrap_or(KeyboardModes::NO_MODE)
    }

    /// Bring the terminal mode flags in step with [`Self::keyboard_mode`].
    fn apply_keyboard_mode(&mut self) {
        let mode = TermMode::from(self.keyboard_mode());
        trace!("Setting keyboard mode to {mode:?}");
        self.mode = (self.mode & !TermMode::KITTY_KEYBOARD_PROTOCOL) | mode;
    }

    /// Save the cursor of the active screen with the origin mode in effect.
    fn save_cursor(&mut self) {
        self.grid.saved_cursor = self.grid.cursor.clone();
        self.grid.saved_cursor.origin_mode = self.mode.contains(TermMode::ORIGIN);
    }
}

impl<T: EventListener> Term<T> {
    /// Write decoded text row by row: each character is decoded and measured once, and each row
    /// segment of same-width characters is filled in one pass.
    ///
    /// Combining characters attach to the previous cell; anything the fill declines (a width
    /// change at the row's end, a cell that needs cleanup, controls, a pending wrap) goes through
    /// [`Term::input`], so the result is identical to printing character by character.
    fn write_text_run(&mut self, text: &str) {
        if self.grid.cursor.charsets[self.grid.cursor.active_charset] != StandardCharset::Ascii
            || self.grid.cursor.single_shift.is_some()
            || self.has_horizontal_margins()
            || self.mode.contains(TermMode::INSERT)
            || !self.mode.contains(TermMode::LINE_WRAP)
        {
            for c in text.chars() {
                self.input(c);
            }
            return;
        }
        let style = self.grid.cursor.template.style();
        let mut chars = text.chars();
        while let Some(c) = chars.clone().next() {
            match cell::char_width(c) {
                Some(0) => {
                    let count =
                        chars.clone().take_while(|c| cell::char_width(*c) == Some(0)).count();
                    let mut point = self.grid.cursor.point;
                    if !self.grid.cursor.input_needs_wrap {
                        point.column.0 = point.column.saturating_sub(1);
                    }
                    if self.grid[point].layout().contains(Flags::WIDE_CHAR_SPACER) {
                        point.column.0 = point.column.saturating_sub(1);
                    }
                    self.push_zerowidths(point, chars.by_ref().take(count));
                },
                Some(width @ (1 | 2)) => {
                    // Wrapping first is what `input` would do with this character; a wrap that
                    // scrolls hands back the new bottom line uncleared for the fill to reset.
                    let recycled =
                        self.grid.cursor.input_needs_wrap && self.wrapline_recycling(true);
                    let point = self.grid.cursor.point;
                    let columns = self.columns();
                    let available = columns - point.column.0;
                    let written = if recycled {
                        let erase = self.grid.cursor.erase.clone();
                        self.grid[point.line].reset_with_prefix(&erase, available, |cells| {
                            cell::fill_chars::<true>(cells, &mut chars, width, style)
                        })
                    } else {
                        self.grid[point.line].write_prefix(point.column, available, |cells| {
                            cell::fill_chars::<false>(cells, &mut chars, width, style)
                        })
                    };
                    if written == 0 {
                        chars.next();
                        self.input(c);
                        continue;
                    }
                    let end = point.column.0 + written;
                    self.grid.cursor.input_needs_wrap = end == columns;
                    self.grid.cursor.point.column = Column(end.min(columns - 1));
                },
                _ => {
                    chars.next();
                    self.input(c);
                },
            }
        }
    }

    /// Write an ASCII run row by row with one fused check-and-store pass per row segment.
    ///
    /// Only printable bytes written over plain cells take the fill; DEL, controls, and cells
    /// that own wide-character or extra state fall back to scalar input one byte at a time.
    fn write_ascii_run(&mut self, mut bytes: &[u8]) {
        if self.grid.cursor.charsets[self.grid.cursor.active_charset] != StandardCharset::Ascii
            || self.grid.cursor.single_shift.is_some()
            || self.has_horizontal_margins()
            || self.mode.contains(TermMode::INSERT)
            || !self.mode.contains(TermMode::LINE_WRAP)
        {
            for &b in bytes {
                self.input(char::from(b));
            }
            return;
        }
        let style = self.grid.cursor.template.style();
        while let Some(&first) = bytes.first() {
            // Scalar input ignores DEL before considering a pending wrap.
            if first.wrapping_sub(0x20) >= 0x5F {
                self.input(char::from(first));
                bytes = &bytes[1..];
                continue;
            }
            // A wrap that scrolls hands back the new bottom line uncleared, and the fill below
            // resets it while writing, so each of its cells is stored once.
            let recycled = self.grid.cursor.input_needs_wrap && self.wrapline_recycling(true);
            let point = self.grid.cursor.point;
            let columns = self.columns();
            let count = (columns - point.column.0).min(bytes.len());
            let written = if recycled {
                let erase = self.grid.cursor.erase.clone();
                self.grid[point.line].reset_with_prefix(&erase, count, |cells| {
                    cell::fill_ascii::<true>(cells, bytes, style)
                })
            } else {
                self.grid[point.line].write_prefix(point.column, count, |cells| {
                    cell::fill_ascii::<false>(cells, bytes, style)
                })
            };
            if written == 0 {
                self.input(char::from(first));
                bytes = &bytes[1..];
                continue;
            }
            let end = point.column.0 + written;
            self.grid.cursor.input_needs_wrap = end == columns;
            self.grid.cursor.point.column = Column(end.min(columns - 1));
            bytes = &bytes[written..];
        }
    }

    /// Restore host input/display semantics after an application failed to tear them down.
    ///
    /// Unlike RIS, this preserves the primary grid and its scrollback so recovery does not erase
    /// the user's shell history. Parser state is owned and reset by the PTY event loop.
    pub(crate) fn reset_client_state(&mut self) {
        self.tmux_passthrough = Default::default();
        self.osc52_buffers = Default::default();
        self.shell_zones = Default::default();
        self.working_directory = None;
        let was_alternate = self.mode.contains(TermMode::ALT_SCREEN);
        if was_alternate {
            mem::swap(&mut self.grid, &mut self.inactive_grid);
        }
        self.inactive_grid.reset();
        self.grid.cursor.single_shift = None;
        self.grid.cursor.active_charset = Default::default();
        self.set_character_protection(false);
        self.cursor_style = None;
        self.mouse_cursor_icon = None;
        self.selection = None;
        self.keyboard_mode_stack = Default::default();
        self.inactive_keyboard_mode_stack = Default::default();
        self.scroll_region = Line(0)..Line(self.screen_lines() as i32);
        self.scroll_columns = Column(0)..Column(self.columns());
        self.tabs = TabStops::new(self.columns());
        self.mode = TermMode::default();
        // Like the Vivid scene, images are client state: recovery starts without them.
        self.graphics.reset();

        if was_alternate {
            self.event_proxy.send_event(Event::VividScreenSwap { alternate: false });
        }
        self.event_proxy.send_event(Event::VividClear);
        self.event_proxy.send_event(Event::CursorBlinkingChange);
        self.event_proxy.send_event(Event::MouseCursorDirty);
        self.mark_fully_damaged();
    }
}

impl<T> Dimensions for Term<T> {
    #[inline]
    fn columns(&self) -> usize {
        self.grid.columns()
    }

    #[inline]
    fn screen_lines(&self) -> usize {
        self.grid.screen_lines()
    }

    #[inline]
    fn total_lines(&self) -> usize {
        self.grid.total_lines()
    }
}

impl<T: EventListener> Handler for Term<T> {
    fn input_str(&mut self, text: &str) {
        // Escape-heavy output often prints one character between commands. It cannot
        // amortize row-span setup, and is common immediately before REP.
        if text.len() == 1 {
            self.input(char::from(text.as_bytes()[0]));
        } else if text.is_ascii() {
            self.write_ascii_run(text.as_bytes());
        } else {
            self.write_text_run(text);
        }
    }

    fn repeat_char(&mut self, c: char, count: usize) {
        // Repeating a character is printing it `count` times, so it takes the run writers, from
        // a buffer of the character repeated.
        const CHUNK: usize = 256;
        if (' '..='~').contains(&c) {
            let chunk = [c as u8; CHUNK];
            let mut left = count;
            while left > 0 {
                let len = left.min(CHUNK);
                self.write_ascii_run(&chunk[..len]);
                left -= len;
            }
            return;
        }
        let len = c.len_utf8();
        let per_chunk = CHUNK / len;
        let mut buffer = [0; CHUNK];
        for slot in buffer.chunks_exact_mut(len).take(count.min(per_chunk)) {
            c.encode_utf8(slot);
        }
        let mut left = count;
        while left > 0 {
            let chars = left.min(per_chunk);
            // The buffer holds whole encodings of `c`, so any prefix of them is valid UTF-8.
            let text = str::from_utf8(&buffer[..chars * len]).unwrap_or_default();
            self.input_str(text);
            left -= chars;
        }
    }

    /// A character to be displayed.
    #[inline(never)]
    fn input(&mut self, c: char) {
        // Number of cells the char will occupy.
        let width = match c.width() {
            Some(width) => width,
            None => return,
        };

        // Handle zero-width characters.
        if width == 0 {
            // Get previous column.
            let mut column = self.grid.cursor.point.column;
            if !self.grid.cursor.input_needs_wrap {
                column.0 = column.saturating_sub(1);
            }

            // Put zerowidth characters over first fullwidth character cell.
            let line = self.grid.cursor.point.line;
            if self.grid[line][column].layout().contains(Flags::WIDE_CHAR_SPACER) {
                column.0 = column.saturating_sub(1);
            }

            self.push_zerowidths(Point::new(line, column), iter::once(c));
            return;
        }

        let charset =
            self.grid.cursor.single_shift.take().unwrap_or(self.grid.cursor.active_charset);
        let c = self.grid.cursor.charsets[charset].map(c);

        // Move cursor to next line.
        if self.grid.cursor.input_needs_wrap {
            self.wrapline();
        }

        // If in insert mode, first shift cells to the right.
        let mut columns = self.cursor_columns().end.0;
        if self.mode.contains(TermMode::INSERT) && self.grid.cursor.point.column + width < columns {
            let line = self.grid.cursor.point.line;
            let col = self.grid.cursor.point.column;
            let row = &mut self.grid[line][..];

            for col in (col.0..(columns - width)).rev() {
                row.swap(col + width, col);
            }
        }

        if width == 1 {
            self.write_at_cursor(c, Flags::empty());
        } else {
            if self.grid.cursor.point.column + 1 >= columns {
                if self.mode.contains(TermMode::LINE_WRAP) {
                    // Insert placeholder before wide char if glyph does not fit in this row.
                    if self.has_horizontal_margins() {
                        self.write_at_cursor(' ', Flags::empty());
                    } else {
                        self.write_at_cursor(' ', Flags::LEADING_WIDE_CHAR_SPACER);
                    }
                    self.wrapline();
                    columns = self.cursor_columns().end.0;
                } else {
                    // Prevent out of bounds crash when linewrapping is disabled.
                    self.grid.cursor.input_needs_wrap = true;
                    return;
                }
            }

            // Write full width glyph to current cursor cell.
            self.write_at_cursor(c, Flags::WIDE_CHAR);

            // Write spacer to cell following the wide glyph.
            self.grid.cursor.point.column += 1;
            self.write_at_cursor(' ', Flags::WIDE_CHAR_SPACER);
        }

        if self.grid.cursor.point.column + 1 < columns {
            self.grid.cursor.point.column += 1;
        } else {
            self.grid.cursor.input_needs_wrap = true;
        }
    }

    #[inline]
    fn decaln(&mut self) {
        trace!("Decalnning");

        for line in (0..self.screen_lines()).map(Line::from) {
            for column in 0..self.columns() {
                let cell = &mut self.grid[line][Column(column)];
                *cell = Cell::default();
                cell.set_c('E');
            }
        }

        self.scroll_region = Line(0)..Line(self.screen_lines() as i32);
        self.scroll_columns = Column(0)..Column(self.columns());
        self.goto(0, 0);
        self.mark_fully_damaged();
    }

    #[inline]
    fn goto(&mut self, line: i32, col: usize) {
        let (row, column) = if self.mode.contains(TermMode::ORIGIN) {
            (
                (self.scroll_region.start + line)
                    .clamp(self.scroll_region.start, self.scroll_region.end - 1),
                (self.scroll_columns.start + col).min(self.scroll_columns.end - 1),
            )
        } else {
            (Line(line).clamp(Line(0), self.bottommost_line()), Column(col).min(self.last_column()))
        };
        self.move_cursor_to(row, column);
    }

    #[inline]
    fn goto_line(&mut self, line: i32) {
        let row = if self.mode.contains(TermMode::ORIGIN) {
            (self.scroll_region.start + line)
                .clamp(self.scroll_region.start, self.scroll_region.end - 1)
        } else {
            Line(line).clamp(Line(0), self.bottommost_line())
        };
        self.move_cursor_to(row, self.grid.cursor.point.column);
    }

    #[inline]
    fn goto_col(&mut self, col: usize) {
        let column = if self.mode.contains(TermMode::ORIGIN) {
            (self.scroll_columns.start + col).min(self.scroll_columns.end - 1)
        } else {
            Column(col).min(self.last_column())
        };
        self.move_cursor_to(self.grid.cursor.point.line, column);
    }

    #[inline]
    fn insert_blank(&mut self, count: usize) {
        let cursor = &self.grid.cursor;
        let erase = cursor.erase.clone();

        // Ensure inserting within terminal bounds
        if !self.scroll_columns.contains(&cursor.point.column) {
            return;
        }
        let columns = self.scroll_columns.end.0;
        let count = count.min(columns - cursor.point.column.0);

        let source = cursor.point.column;
        let destination = cursor.point.column.0 + count;
        let num_cells = columns - destination;

        let line = cursor.point.line;
        self.damage.damage_line(line.0 as usize, 0, self.columns() - 1);

        let row = &mut self.grid[line][..];

        for offset in (0..num_cells).rev() {
            row.swap(destination + offset, source.0 + offset);
        }

        // Cells were just moved out toward the end of the line;
        // fill in between source and dest with blanks.
        for cell in &mut row[source.0..destination] {
            *cell = erase.clone();
        }
    }

    #[inline]
    fn move_up(&mut self, lines: usize) {
        trace!("Moving up: {lines}");

        self.move_cursor_vertical(-(lines as i32));
    }

    #[inline]
    fn move_down(&mut self, lines: usize) {
        trace!("Moving down: {lines}");

        self.move_cursor_vertical(lines as i32);
    }

    #[inline]
    fn move_forward(&mut self, cols: usize) {
        trace!("Moving forward: {cols}");
        let last_column = (self.grid.cursor.point.column + cols).min(self.cursor_columns().end - 1);

        let cursor_line = self.grid.cursor.point.line.0 as usize;
        self.damage.damage_line(cursor_line, self.grid.cursor.point.column.0, last_column.0);

        self.grid.cursor.point.column = last_column;
        self.grid.cursor.input_needs_wrap = false;
    }

    #[inline]
    fn move_backward(&mut self, cols: usize) {
        trace!("Moving backward: {cols}");
        let column =
            self.grid.cursor.point.column.saturating_sub(cols).max(self.cursor_columns().start.0);

        let cursor_line = self.grid.cursor.point.line.0 as usize;
        self.damage.damage_line(cursor_line, column, self.grid.cursor.point.column.0);

        self.grid.cursor.point.column = Column(column);
        self.grid.cursor.input_needs_wrap = false;
    }

    #[inline]
    fn identify_terminal(&mut self, intermediate: Option<char>) {
        match intermediate {
            None => {
                trace!("Reporting primary device attributes");
                let text = String::from("\x1b[?6c");
                self.event_proxy.send_event(Event::PtyWrite(text));
            },
            Some('>') => {
                trace!("Reporting secondary device attributes");
                let version = version_number(env!("CARGO_PKG_VERSION"));
                let text = format!("\x1b[>0;{version};1c");
                self.event_proxy.send_event(Event::PtyWrite(text));
            },
            Some('=') => {
                trace!("Reporting tertiary device attributes");
                let text = String::from("\x1bP!|00000000\x1b\\");
                self.event_proxy.send_event(Event::PtyWrite(text));
            },
            _ => debug!("Unsupported device attributes intermediate"),
        }
    }

    #[inline]
    fn report_keyboard_mode(&mut self) {
        if !self.config.kitty_keyboard {
            return;
        }

        trace!("Reporting active keyboard mode");
        let current_mode = self.keyboard_mode().bits();
        let text = format!("\x1b[?{current_mode}u");
        self.event_proxy.send_event(Event::PtyWrite(text));
    }

    #[inline]
    fn push_keyboard_mode(&mut self, mode: KeyboardModes) {
        if !self.config.kitty_keyboard {
            return;
        }

        trace!("Pushing `{mode:?}` keyboard mode into the stack");

        if self.keyboard_mode_stack.len() >= KEYBOARD_MODE_STACK_MAX_DEPTH {
            let removed = self.keyboard_mode_stack.remove(0);
            trace!(
                "Removing '{removed:?}' from bottom of keyboard mode stack that exceeds its \
                 maximum depth"
            );
        }

        self.keyboard_mode_stack.push(mode);
        self.apply_keyboard_mode();
    }

    #[inline]
    fn pop_keyboard_modes(&mut self, to_pop: u16) {
        if !self.config.kitty_keyboard {
            return;
        }

        trace!("Attempting to pop {to_pop} keyboard modes from the stack");
        let new_len = self.keyboard_mode_stack.len().saturating_sub(to_pop as usize);
        self.keyboard_mode_stack.truncate(new_len);

        self.apply_keyboard_mode();
    }

    #[inline]
    fn set_keyboard_mode(&mut self, mode: KeyboardModes, apply: KeyboardModesApplyBehavior) {
        if !self.config.kitty_keyboard {
            return;
        }

        let active = self.keyboard_mode();
        let mode = match apply {
            KeyboardModesApplyBehavior::Replace => mode,
            KeyboardModesApplyBehavior::Union => active.union(mode),
            KeyboardModesApplyBehavior::Difference => active.difference(mode),
        };
        // The protocol changes the current entry, so a later push and pop returns to it.
        match self.keyboard_mode_stack.last_mut() {
            Some(current) => *current = mode,
            None => self.keyboard_mode_stack.push(mode),
        }
        self.apply_keyboard_mode();
    }

    fn terminal_version(&mut self) {
        let reply = concat!("\x1bP>|Vivido(", env!("CARGO_PKG_VERSION"), ")\x1b\\");
        self.event_proxy.send_event(Event::PtyWrite(reply.to_owned()));
    }

    fn report_color_scheme(&mut self) {
        let reply = match self.config.color_scheme {
            ColorScheme::Dark => "\x1b[?997;1n",
            ColorScheme::Light => "\x1b[?997;2n",
        };
        self.event_proxy.send_event(Event::PtyWrite(reply.to_owned()));
    }

    fn answerback(&mut self) {
        // DEC terminals stored up to twenty characters for answerback.
        const MAX_ANSWERBACK_BYTES: usize = 20;
        let message = &self.config.answerback;
        if !message.is_empty() && message.len() <= MAX_ANSWERBACK_BYTES {
            self.event_proxy.send_event(Event::PtyWrite(message.clone()));
        }
    }

    #[inline]
    fn device_status(&mut self, arg: usize) {
        trace!("Reporting device status: {arg}");
        match arg {
            5 => {
                let text = String::from("\x1b[0n");
                self.event_proxy.send_event(Event::PtyWrite(text));
            },
            6 => {
                let pos = self.grid.cursor.point;
                let (row, column) = if self.mode.contains(TermMode::ORIGIN) {
                    (
                        (pos.line - self.scroll_region.start).0.max(0) + 1,
                        pos.column.0.saturating_sub(self.scroll_columns.start.0) + 1,
                    )
                } else {
                    (pos.line.0 + 1, pos.column.0 + 1)
                };
                let text = format!("\x1b[{row};{column}R");
                self.event_proxy.send_event(Event::PtyWrite(text));
            },
            _ => debug!("unknown device status query: {arg}"),
        };
    }

    #[inline]
    fn move_down_and_cr(&mut self, lines: usize) {
        trace!("Moving down and cr: {lines}");

        self.move_cursor_vertical(lines as i32);
        self.carriage_return();
    }

    #[inline]
    fn move_up_and_cr(&mut self, lines: usize) {
        trace!("Moving up and cr: {lines}");

        self.move_cursor_vertical(-(lines as i32));
        self.carriage_return();
    }

    /// Insert tab at cursor position.
    #[inline]
    fn put_tab(&mut self, mut count: u16) {
        // A tab after the last column is the same as a linebreak.
        if self.grid.cursor.input_needs_wrap {
            self.wrapline();
            return;
        }

        let right = self.cursor_columns().end;
        while self.grid.cursor.point.column < right && count != 0 {
            count -= 1;

            let c = self.grid.cursor.charsets[self.grid.cursor.active_charset].map('\t');
            let cell = self.grid.cursor_cell();
            if cell.c() == ' ' {
                cell.set_c(c);
            }

            loop {
                if self.grid.cursor.point.column + 1 == right {
                    break;
                }

                self.grid.cursor.point.column += 1;

                if self.tabs[self.grid.cursor.point.column] {
                    break;
                }
            }
        }
    }

    /// Backspace.
    #[inline]
    fn backspace(&mut self) {
        trace!("Backspace");

        if self.grid.cursor.point.column > self.cursor_columns().start {
            let line = self.grid.cursor.point.line.0 as usize;
            let column = self.grid.cursor.point.column.0;
            self.grid.cursor.point.column -= 1;
            self.grid.cursor.input_needs_wrap = false;
            self.damage.damage_line(line, column - 1, column);
        }
    }

    /// Carriage return.
    #[inline]
    fn carriage_return(&mut self) {
        trace!("Carriage return");
        let new_col = self.cursor_columns().start.0;
        let line = self.grid.cursor.point.line.0 as usize;
        self.damage.damage_line(line, new_col, self.grid.cursor.point.column.0);
        self.grid.cursor.point.column = Column(new_col);
        self.grid.cursor.input_needs_wrap = false;
    }

    /// Linefeed.
    #[inline]
    fn linefeed(&mut self) {
        trace!("Linefeed");
        let next = self.grid.cursor.point.line + 1;
        if next == self.scroll_region.end
            && self.scroll_columns.contains(&self.grid.cursor.point.column)
        {
            self.scroll_up(1);
        } else if next < self.screen_lines() {
            self.damage_cursor();
            self.grid.cursor.point.line += 1;
            self.damage_cursor();
        }
    }

    /// Set current position as a tabstop.
    #[inline]
    fn bell(&mut self) {
        trace!("Bell");
        self.event_proxy.send_event(Event::Bell);
    }

    /// C0 SUB (0x1A) in ground state.
    ///
    /// Deliberately ignored, for parity with Alacritty and Kitty: xterm displays a
    /// replacement glyph here, but the VT100 parity-error semantic vte documents ("substitute
    /// char under cursor") is obsolete. vvte's state machine still cancels any in-progress
    /// escape sequence on SUB before this is reached.
    #[inline]
    fn substitute(&mut self) {}

    /// Run LF/NL.
    ///
    /// LF/NL mode has some interesting history. According to ECMA-48 4th
    /// edition, in LINE FEED mode,
    ///
    /// > The execution of the formatter functions LINE FEED (LF), FORM FEED
    /// > (FF), LINE TABULATION (VT) cause only movement of the active position in
    /// > the direction of the line progression.
    ///
    /// In NEW LINE mode,
    ///
    /// > The execution of the formatter functions LINE FEED (LF), FORM FEED
    /// > (FF), LINE TABULATION (VT) cause movement to the line home position on
    /// > the following line, the following form, etc. In the case of LF this is
    /// > referred to as the New Line (NL) option.
    ///
    /// Additionally, ECMA-48 4th edition says that this option is deprecated.
    /// ECMA-48 5th edition only mentions this option (without explanation)
    /// saying that it's been removed.
    ///
    /// As an emulator, we need to support it since applications may still rely
    /// on it.
    #[inline]
    fn newline(&mut self) {
        self.linefeed();

        if self.mode.contains(TermMode::LINE_FEED_NEW_LINE) {
            self.carriage_return();
        }
    }

    #[inline]
    fn set_horizontal_tabstop(&mut self) {
        trace!("Setting horizontal tabstop");
        self.tabs[self.grid.cursor.point.column] = true;
    }

    #[inline]
    fn scroll_up(&mut self, lines: usize) {
        let origin = self.scroll_region.start;
        self.scroll_up_relative(origin, lines);
    }

    #[inline]
    fn scroll_down(&mut self, lines: usize) {
        let origin = self.scroll_region.start;
        self.scroll_down_relative(origin, lines);
    }

    #[inline]
    fn insert_blank_lines(&mut self, lines: usize) {
        trace!("Inserting blank {lines} lines");

        let origin = self.grid.cursor.point.line;
        if self.scroll_region.contains(&origin)
            && self.scroll_columns.contains(&self.grid.cursor.point.column)
        {
            self.scroll_down_relative(origin, lines);
            self.carriage_return();
        }
    }

    #[inline]
    fn delete_lines(&mut self, lines: usize) {
        let origin = self.grid.cursor.point.line;
        let lines = cmp::min(self.screen_lines() - origin.0 as usize, lines);

        trace!("Deleting {lines} lines");

        if lines > 0
            && self.scroll_region.contains(&origin)
            && self.scroll_columns.contains(&self.grid.cursor.point.column)
        {
            self.scroll_up_relative(origin, lines);
            self.carriage_return();
        }
    }

    #[inline]
    fn erase_chars(&mut self, count: usize) {
        let cursor = &self.grid.cursor;

        trace!("Erasing chars: count={}, col={}", count, cursor.point.column);

        let start = cursor.point.column;
        let end = (start + count).min(self.cursor_columns().end);

        // Cleared cells have current background color set.
        let erase = self.grid.cursor.erase.clone();
        let line = cursor.point.line;
        self.damage.damage_line(line.0 as usize, start.0, end.0);
        let row = &mut self.grid[line];
        for cell in &mut row[start..end] {
            *cell = erase.clone();
        }
    }

    #[inline]
    fn delete_chars(&mut self, count: usize) {
        let cursor = &self.grid.cursor;
        if !self.scroll_columns.contains(&cursor.point.column) {
            return;
        }
        let columns = self.scroll_columns.end.0;
        let erase = cursor.erase.clone();

        let start = cursor.point.column.0;
        let count = count.min(columns - start);

        let end = start + count;
        let num_cells = columns - end;

        let line = cursor.point.line;
        self.damage.damage_line(line.0 as usize, 0, self.columns() - 1);
        let row = &mut self.grid[line][..];

        for offset in 0..num_cells {
            row.swap(start + offset, end + offset);
        }

        // Clear last `count` cells in the row. If deleting 1 char, need to delete
        // 1 cell.
        let end = columns - count;
        row[end..columns].fill(erase);
    }

    #[inline]
    fn move_backward_tabs(&mut self, count: u16) {
        trace!("Moving backward {count} tabs");

        let left = self.cursor_columns().start.0;
        let old_col = self.grid.cursor.point.column.0;
        for _ in 0..count {
            let mut col = self.grid.cursor.point.column;

            if col.0 == left {
                break;
            }

            // The left margin ends the search when no stop is left before it.
            col = (left..col.0)
                .rev()
                .map(Column)
                .find(|column| self.tabs[*column])
                .unwrap_or(Column(left));
            self.grid.cursor.point.column = col;
        }

        let line = self.grid.cursor.point.line.0 as usize;
        self.damage.damage_line(line, self.grid.cursor.point.column.0, old_col);
    }

    #[inline]
    fn move_forward_tabs(&mut self, count: u16) {
        trace!("Moving forward {count} tabs");

        let num_cols = self.cursor_columns().end.0;
        let old_col = self.grid.cursor.point.column.0;
        for _ in 0..count {
            let mut col = self.grid.cursor.point.column;

            if col == num_cols - 1 {
                break;
            }

            for i in col.0 + 1..num_cols {
                col = index::Column(i);
                if self.tabs[col] {
                    break;
                }
            }

            self.grid.cursor.point.column = col;
        }

        let line = self.grid.cursor.point.line.0 as usize;
        self.damage.damage_line(line, old_col, self.grid.cursor.point.column.0);
    }

    #[inline]
    fn save_cursor_position(&mut self) {
        trace!("Saving cursor position");

        self.save_cursor();
    }

    #[inline]
    fn restore_cursor_position(&mut self) {
        trace!("Restoring cursor position");

        self.damage_cursor();
        self.grid.cursor = self.grid.saved_cursor.clone();
        self.mode.set(TermMode::ORIGIN, self.grid.cursor.origin_mode);
        self.damage_cursor();
    }

    #[inline]
    fn clear_line(&mut self, mode: ansi::LineClearMode) {
        trace!("Clearing line: {mode:?}");

        let cursor = &self.grid.cursor;
        let erase = cursor.erase.clone();
        let point = cursor.point;

        let (left, right) = match mode {
            ansi::LineClearMode::Right if cursor.input_needs_wrap => return,
            ansi::LineClearMode::Right => (point.column, Column(self.columns())),
            ansi::LineClearMode::Left => (Column(0), point.column + 1),
            ansi::LineClearMode::All => (Column(0), Column(self.columns())),
        };

        self.damage.damage_line(point.line.0 as usize, left.0, right.0 - 1);

        let row = &mut self.grid[point.line];
        for cell in &mut row[left..right] {
            *cell = erase.clone();
        }

        let range = self.grid.cursor.point.line..=self.grid.cursor.point.line;
        self.selection = self.selection.take().filter(|s| !s.intersects_range(range));
    }

    /// Set the indexed color value.
    #[inline]
    fn set_color(&mut self, index: usize, color: Rgb) {
        let index = color::palette_index(index, self.mode.contains(TermMode::REVERSE_VIDEO));
        trace!("Setting color[{index}] = {color:?}");

        // Damage terminal if the color changed and it's not the cursor.
        if index != NamedColor::Cursor as usize && self.colors[index] != Some(color) {
            self.mark_fully_damaged();
        }

        self.colors[index] = Some(color);
    }

    /// Respond to a color query escape sequence.
    #[inline]
    fn dynamic_color_sequence(&mut self, prefix: String, index: usize, terminator: &str) {
        let index = color::palette_index(index, self.mode.contains(TermMode::REVERSE_VIDEO));
        trace!("Requested write of escape sequence for color code {prefix}: color[{index}]");

        let terminator = terminator.to_owned();
        self.event_proxy.send_event(Event::ColorRequest(
            index,
            Arc::new(move |color| {
                format!(
                    "\x1b]{};rgb:{1:02x}{1:02x}/{2:02x}{2:02x}/{3:02x}{3:02x}{4}",
                    prefix, color.r, color.g, color.b, terminator
                )
            }),
        ));
    }

    /// Reset the indexed color to original value.
    #[inline]
    fn reset_color(&mut self, index: usize) {
        let index = color::palette_index(index, self.mode.contains(TermMode::REVERSE_VIDEO));
        trace!("Resetting color[{index}]");

        // Damage terminal if the color changed and it's not the cursor.
        if index != NamedColor::Cursor as usize && self.colors[index].is_some() {
            self.mark_fully_damaged();
        }

        self.colors[index] = None;
    }

    fn color_control(&mut self, fields: &[ColorControlField<'_>], terminator: &str) {
        /// The whole palette, the special colors, and room for unknown names.
        const MAX_REPLIES: usize = 512;
        /// Longer than any name the protocol defines.
        const MAX_UNKNOWN_NAME_BYTES: usize = 64;

        /// One field of the reply; a color the application left alone is resolved by the window.
        enum Reply {
            Text(String),
            Configured(String, usize),
        }

        let encode = |name: &str, color: Rgb| {
            format!("{name}=rgb:{:02x}/{:02x}/{:02x}", color.r, color.g, color.b)
        };

        let mut replies = Vec::new();
        for field in fields {
            // The reply is text the application chose, so unknown names go back encoded.
            let Some(index) = field.index else {
                if field.name.len() <= MAX_UNKNOWN_NAME_BYTES {
                    let name = Base64Unpadded.encode(field.name);
                    replies.push(Reply::Text(format!("unknown={name}")));
                }
                continue;
            };
            let is_cursor = index == NamedColor::Cursor as usize;
            match field.action {
                ColorControlAction::Set(color) => self.set_color(index, color),
                ColorControlAction::Reset => self.reset_color(index),
                // Only the cursor can follow the content; it does so unless a color is set.
                ColorControlAction::Dynamic if is_cursor => self.reset_color(index),
                ColorControlAction::Dynamic => (),
                ColorControlAction::Query => {
                    let reverse_video = self.mode.contains(TermMode::REVERSE_VIDEO);
                    let index = color::palette_index(index, reverse_video);
                    // A known name is one of the protocol's keywords or a palette number.
                    let name = String::from_utf8_lossy(field.name).into_owned();
                    replies.push(match self.colors[index] {
                        Some(color) => Reply::Text(encode(&name, color)),
                        None if is_cursor => Reply::Text(format!("{name}=")),
                        None => Reply::Configured(name, index),
                    });
                },
            }
        }

        replies.truncate(MAX_REPLIES);
        if replies.is_empty() {
            return;
        }
        let terminator = terminator.to_owned();
        self.event_proxy.send_event(Event::ColorReport(Arc::new(move |configured| {
            let fields = replies.iter().map(|reply| match reply {
                Reply::Text(text) => text.clone(),
                Reply::Configured(name, index) => encode(name, configured(*index)),
            });
            format!("\x1b]21;{}{terminator}", fields.collect::<Vec<_>>().join(";"))
        })));
    }

    fn shell_integration(&mut self, kind: &[u8], arguments: &[&[u8]]) {
        let marker =
            crate::osc_notification::shell_integration_marker(kind, arguments.first().copied());
        let Some(marker) = marker else { return };
        if !self.mode.contains(TermMode::ALT_SCREEN) && kind != b"P" {
            let cursor = &self.grid.cursor;
            self.shell_zones.record(cursor.point, cursor.input_needs_wrap, marker);
        }
        self.event_proxy.send_event(Event::ShellIntegration(marker));
    }

    fn clipboard_store_selections(&mut self, selectors: &[u8], base64: &[u8]) {
        use super::osc52::{MAX_ENCODED_BYTES, MAX_TEXT_BYTES, Targets};

        if self.config.osc52.write == ClipboardAccess::Deny || base64.len() > MAX_ENCODED_BYTES {
            return;
        }
        let Some(targets) = Targets::parse(selectors) else { return };
        // xterm clears the selected buffers when the payload is not base64.
        let bytes = Base64.decode(base64).unwrap_or_default();
        if bytes.len() <= MAX_TEXT_BYTES
            && let Ok(text) = String::from_utf8(bytes)
        {
            self.event_proxy.send_event(Event::ClipboardStore(targets, text));
        }
    }

    fn clipboard_load_selections(&mut self, selectors: &[u8], terminator: &str) {
        if self.config.osc52.read == ClipboardAccess::Deny {
            return;
        }
        let Some(targets) = super::osc52::Targets::parse(selectors) else { return };
        let selector = targets.reply_selector();
        let terminator = terminator.to_owned();
        self.event_proxy.send_event(Event::ClipboardLoad(
            targets,
            Arc::new(move |text| {
                let base64 = Base64.encode(text);
                format!("\x1b]52;{selector};{base64}{terminator}")
            }),
        ));
    }

    #[inline]
    fn clear_screen(&mut self, mode: ansi::ClearMode) {
        trace!("Clearing screen: {mode:?}");
        let erase = self.grid.cursor.erase.clone();

        let screen_lines = self.screen_lines();

        // ConPTY translates Win32 screen-buffer clears, including `cmd.exe`'s `cls`, into ED3
        // followed by cursor-home. ED3 normally clears only scrollback, but the Windows console
        // operation also invalidates media anchored to the old viewport contents.
        #[cfg(windows)]
        let clears_vivid_scene = matches!(mode, ansi::ClearMode::All | ansi::ClearMode::Saved);
        #[cfg(not(windows))]
        let clears_vivid_scene = matches!(mode, ansi::ClearMode::All);

        match mode {
            ansi::ClearMode::Above => {
                let cursor = self.grid.cursor.point;

                // If clearing more than one line.
                if cursor.line > 1 {
                    // Fully clear all lines before the current line.
                    self.grid.reset_region(..cursor.line);
                }

                // Clear up to the current column in the current line.
                let end = cmp::min(cursor.column + 1, Column(self.columns()));
                for cell in &mut self.grid[cursor.line][..end] {
                    *cell = erase.clone();
                }

                if !self.mode.contains(TermMode::ALT_SCREEN) {
                    self.shell_zones.erase(Line(0)..cursor.line, Column(0)..Column(self.columns()));
                    self.shell_zones.erase(cursor.line..cursor.line + 1, Column(0)..end);
                }

                let range = Line(0)..=cursor.line;
                self.selection = self.selection.take().filter(|s| !s.intersects_range(range));
            },
            ansi::ClearMode::Below => {
                let cursor = self.grid.cursor.point;
                for cell in &mut self.grid[cursor.line][cursor.column..] {
                    *cell = erase.clone();
                }

                if (cursor.line.0 as usize) < screen_lines - 1 {
                    self.grid.reset_region((cursor.line + 1)..);
                }

                if !self.mode.contains(TermMode::ALT_SCREEN) {
                    let columns = Column(self.columns());
                    self.shell_zones.erase(cursor.line..cursor.line + 1, cursor.column..columns);
                    self.shell_zones
                        .erase(cursor.line + 1..Line(screen_lines as i32), Column(0)..columns);
                }

                let range = cursor.line..Line(screen_lines as i32);
                self.selection = self.selection.take().filter(|s| !s.intersects_range(range));
            },
            ansi::ClearMode::All => {
                if self.mode.contains(TermMode::ALT_SCREEN) {
                    self.grid.reset_region(..);
                } else {
                    let preserved = self.grid.clear_viewport();
                    let end = Line(screen_lines as i32);
                    self.shell_zones.scroll(
                        0,
                        end.0,
                        preserved as i32,
                        screen_lines,
                        self.history_size(),
                    );
                    self.shell_zones.erase(Line(0)..end, Column(0)..Column(self.columns()));
                    // The text went into scrollback rather than away, and an image beside it
                    // goes with it. Whatever that leaves on screen is erased below.
                    if preserved > 0 && self.graphics.has_placements() {
                        self.graphics.scroll(GraphicsScroll {
                            top: 0,
                            end: i32::try_from(screen_lines).unwrap_or(i32::MAX),
                            lines: i32::try_from(preserved).unwrap_or(i32::MAX),
                            screen_lines: i32::try_from(screen_lines).unwrap_or(i32::MAX),
                            history_top: self.grid.topmost_line().0,
                        });
                    }
                }

                self.selection = None;
            },
            ansi::ClearMode::Saved if self.history_size() > 0 => {
                self.grid.clear_history();
                if !self.mode.contains(TermMode::ALT_SCREEN) {
                    self.shell_zones.trim_history(Line(0));
                }

                self.selection = self.selection.take().filter(|s| !s.intersects_range(..Line(0)));
            },
            // We have no history to clear.
            ansi::ClearMode::Saved => (),
        }

        match mode {
            ansi::ClearMode::All => self.graphics.clear_screen(false),
            // On Windows this is how a console clear arrives; see `clears_vivid_scene`.
            ansi::ClearMode::Saved if clears_vivid_scene => self.graphics.clear_screen(true),
            ansi::ClearMode::Saved => self.graphics.clear_history(),
            ansi::ClearMode::Above | ansi::ClearMode::Below => (),
        }

        if clears_vivid_scene {
            self.flush_grid_scroll();
            self.event_proxy.send_event(Event::VividClear);
        }

        self.mark_fully_damaged();
    }

    fn selective_clear_line(&mut self, mode: ansi::LineClearMode) {
        let point = self.grid.cursor.point;
        let columns = match mode {
            ansi::LineClearMode::Right => point.column..Column(self.columns()),
            ansi::LineClearMode::Left => Column(0)..point.column + 1,
            ansi::LineClearMode::All => Column(0)..Column(self.columns()),
        };
        self.erase_unprotected(point.line, columns);
    }

    fn selective_clear_screen(&mut self, mode: ansi::ClearMode) {
        let point = self.grid.cursor.point;
        let (lines, line_mode) = match mode {
            ansi::ClearMode::Above => (0..point.line.0, ansi::LineClearMode::Left),
            ansi::ClearMode::Below => {
                (point.line.0 + 1..self.screen_lines() as i32, ansi::LineClearMode::Right)
            },
            ansi::ClearMode::All => (0..self.screen_lines() as i32, ansi::LineClearMode::All),
            ansi::ClearMode::Saved => return,
        };
        for line in lines {
            self.erase_unprotected(Line(line), Column(0)..Column(self.columns()));
        }
        self.selective_clear_line(line_mode);
    }

    fn set_character_protection(&mut self, protected: bool) {
        self.update_template_style(|style| style.attrs.set(Flags::PROTECTED, protected));
    }

    #[inline]
    fn clear_tabs(&mut self, mode: ansi::TabulationClearMode) {
        trace!("Clearing tabs: {mode:?}");
        match mode {
            ansi::TabulationClearMode::Current => {
                self.tabs[self.grid.cursor.point.column] = false;
            },
            ansi::TabulationClearMode::All => {
                self.tabs.clear_all();
            },
        }
    }

    /// Reset all important fields in the term struct.
    #[inline]
    fn reset_state(&mut self) {
        self.shell_zones = Default::default();
        self.osc52_buffers = Default::default();
        if self.mode.contains(TermMode::ALT_SCREEN) {
            mem::swap(&mut self.grid, &mut self.inactive_grid);
        }
        self.cursor_style = None;
        self.grid.reset();
        self.inactive_grid.reset();
        self.scroll_region = Line(0)..Line(self.screen_lines() as i32);
        self.scroll_columns = Column(0)..Column(self.columns());
        self.tabs = TabStops::new(self.columns());
        self.title_stack = Vec::new();
        self.title = None;
        self.working_directory = None;
        self.mouse_cursor_icon = None;
        self.selection = None;
        self.keyboard_mode_stack = Default::default();
        self.inactive_keyboard_mode_stack = Default::default();
        self.graphics.reset();

        self.mode = TermMode::default();

        self.event_proxy.send_event(Event::CursorBlinkingChange);
        // Resetting the modes above includes the mouse-reporting modes, so the pointer shape
        // must be re-resolved alongside the cursor style.
        self.event_proxy.send_event(Event::MouseCursorDirty);
        self.mark_fully_damaged();
    }

    #[inline]
    fn reverse_index(&mut self) {
        trace!("Reversing index");
        // If cursor is at the top.
        if self.grid.cursor.point.line == self.scroll_region.start
            && self.scroll_columns.contains(&self.grid.cursor.point.column)
        {
            self.scroll_down(1);
        } else {
            self.damage_cursor();
            self.grid.cursor.point.line = cmp::max(self.grid.cursor.point.line - 1, Line(0));
            self.damage_cursor();
        }
    }

    #[inline]
    fn set_hyperlink(&mut self, hyperlink: Option<Hyperlink>) {
        trace!("Setting hyperlink: {hyperlink:?}");
        let hyperlink = hyperlink.map(Into::into);
        self.update_template_style(|style| style.hyperlink = hyperlink);
    }

    #[inline]
    fn start_attributes(&mut self) {
        self.pending_style = Some(self.template_style().clone());
    }

    #[inline]
    fn finish_attributes(&mut self) {
        if let Some(style) = self.pending_style.take() {
            self.set_template_style(style);
        }
    }

    /// Set a terminal attribute.
    #[inline]
    fn terminal_attribute(&mut self, attr: Attr) {
        trace!("Setting attribute: {attr:?}");
        let attrs = |insert: Flags, remove: Flags| {
            move |style: &mut Style| {
                style.attrs.remove(remove);
                style.attrs.insert(insert);
            }
        };
        let none = Flags::empty();
        match attr {
            Attr::Foreground(color) => self.update_template_style(|style| style.fg = color),
            Attr::Background(color) => self.update_template_style(|style| style.bg = color),
            Attr::UnderlineColor(color) => {
                self.update_template_style(|style| style.underline_color = color);
            },
            // Hyperlink and DECSCA protection are independent of SGR.
            Attr::Reset => self.update_template_style(|style| {
                *style = Style {
                    hyperlink: style.hyperlink.take(),
                    attrs: style.attrs & Flags::PROTECTED,
                    ..Style::default()
                };
            }),
            Attr::Reverse => self.update_template_style(attrs(Flags::INVERSE, none)),
            Attr::CancelReverse => self.update_template_style(attrs(none, Flags::INVERSE)),
            Attr::Bold => self.update_template_style(attrs(Flags::BOLD, none)),
            Attr::Dim => self.update_template_style(attrs(Flags::DIM, none)),
            Attr::CancelBoldDim => {
                self.update_template_style(attrs(none, Flags::BOLD | Flags::DIM));
            },
            Attr::Italic => self.update_template_style(attrs(Flags::ITALIC, none)),
            Attr::CancelItalic => self.update_template_style(attrs(none, Flags::ITALIC)),
            Attr::Underline => {
                self.update_template_style(attrs(Flags::UNDERLINE, Flags::ALL_UNDERLINES));
            },
            Attr::DoubleUnderline => {
                self.update_template_style(attrs(Flags::DOUBLE_UNDERLINE, Flags::ALL_UNDERLINES));
            },
            Attr::Undercurl => {
                self.update_template_style(attrs(Flags::UNDERCURL, Flags::ALL_UNDERLINES));
            },
            Attr::DottedUnderline => {
                self.update_template_style(attrs(Flags::DOTTED_UNDERLINE, Flags::ALL_UNDERLINES));
            },
            Attr::DashedUnderline => {
                self.update_template_style(attrs(Flags::DASHED_UNDERLINE, Flags::ALL_UNDERLINES));
            },
            Attr::CancelUnderline => {
                self.update_template_style(attrs(none, Flags::ALL_UNDERLINES));
            },
            Attr::Hidden => self.update_template_style(attrs(Flags::HIDDEN, none)),
            Attr::CancelHidden => self.update_template_style(attrs(none, Flags::HIDDEN)),
            Attr::Strike => self.update_template_style(attrs(Flags::STRIKEOUT, none)),
            Attr::CancelStrike => self.update_template_style(attrs(none, Flags::STRIKEOUT)),
            Attr::BlinkSlow => self.update_template_style(attrs(Flags::BLINK_SLOW, Flags::BLINK)),
            Attr::BlinkFast => self.update_template_style(attrs(Flags::BLINK_RAPID, Flags::BLINK)),
            Attr::CancelBlink => self.update_template_style(attrs(none, Flags::BLINK)),
        }
    }

    #[inline]
    fn set_private_mode(&mut self, mode: PrivateMode) {
        let mode = match mode {
            PrivateMode::Named(mode) => mode,
            PrivateMode::Unknown(1016) => {
                self.mode.insert(TermMode::SGR_PIXEL_MOUSE);
                return;
            },
            PrivateMode::Unknown(mode) => {
                debug!("Ignoring unknown mode {mode} in set_private_mode");
                return;
            },
        };

        trace!("Setting private mode: {mode:?}");
        match mode {
            NamedPrivateMode::UrgencyHints => self.mode.insert(TermMode::URGENCY_HINTS),
            NamedPrivateMode::SwapScreenAndSetRestoreCursor => {
                if !self.mode.contains(TermMode::ALT_SCREEN) {
                    self.swap_alt();
                }
            },
            NamedPrivateMode::ShowCursor => self.mode.insert(TermMode::SHOW_CURSOR),
            NamedPrivateMode::CursorKeys => self.mode.insert(TermMode::APP_CURSOR),
            // Mouse protocols are mutually exclusive.
            NamedPrivateMode::ReportMouseClicks => {
                self.mode.remove(TermMode::MOUSE_MODE);
                self.mode.insert(TermMode::MOUSE_REPORT_CLICK);
                self.event_proxy.send_event(Event::MouseCursorDirty);
            },
            NamedPrivateMode::ReportCellMouseMotion => {
                self.mode.remove(TermMode::MOUSE_MODE);
                self.mode.insert(TermMode::MOUSE_DRAG);
                self.event_proxy.send_event(Event::MouseCursorDirty);
            },
            NamedPrivateMode::ReportAllMouseMotion => {
                self.mode.remove(TermMode::MOUSE_MODE);
                self.mode.insert(TermMode::MOUSE_MOTION);
                self.event_proxy.send_event(Event::MouseCursorDirty);
            },
            NamedPrivateMode::ReportFocusInOut => self.mode.insert(TermMode::FOCUS_IN_OUT),
            NamedPrivateMode::BracketedPaste => self.mode.insert(TermMode::BRACKETED_PASTE),
            // Mouse encodings are mutually exclusive.
            NamedPrivateMode::SgrMouse => {
                self.mode.remove(TermMode::UTF8_MOUSE);
                self.mode.insert(TermMode::SGR_MOUSE);
            },
            NamedPrivateMode::Utf8Mouse => {
                self.mode.remove(TermMode::SGR_MOUSE);
                self.mode.insert(TermMode::UTF8_MOUSE);
            },
            NamedPrivateMode::AlternateScroll => self.mode.insert(TermMode::ALTERNATE_SCROLL),
            NamedPrivateMode::LineWrap => self.mode.insert(TermMode::LINE_WRAP),
            NamedPrivateMode::LeftRightMargin => self.mode.insert(TermMode::LEFT_RIGHT_MARGIN),
            NamedPrivateMode::Origin => {
                self.mode.insert(TermMode::ORIGIN);
                self.goto(0, 0);
            },
            NamedPrivateMode::ColumnMode => self.deccolm(),
            NamedPrivateMode::BlinkingCursor => {
                let style = self.cursor_style.get_or_insert(self.config.default_cursor_style);
                style.blinking = true;
                self.event_proxy.send_event(Event::CursorBlinkingChange);
            },
            NamedPrivateMode::SyncUpdate => self.mode.insert(TermMode::SYNC_UPDATE),
            NamedPrivateMode::ReverseVideo => self.set_reverse_video(true),
            NamedPrivateMode::ColorSchemeReporting => {
                self.mode.insert(TermMode::COLOR_SCHEME_REPORTING)
            },
            NamedPrivateMode::InBandResize => {
                // Every request to enable the mode is answered with the current size.
                self.mode.insert(TermMode::IN_BAND_RESIZE);
                self.report_resize();
            },
        }
    }

    #[inline]
    fn unset_private_mode(&mut self, mode: PrivateMode) {
        let mode = match mode {
            PrivateMode::Named(mode) => mode,
            PrivateMode::Unknown(1016) => {
                self.mode.remove(TermMode::SGR_PIXEL_MOUSE);
                return;
            },
            PrivateMode::Unknown(mode) => {
                debug!("Ignoring unknown mode {mode} in unset_private_mode");
                return;
            },
        };

        trace!("Unsetting private mode: {mode:?}");
        match mode {
            NamedPrivateMode::UrgencyHints => self.mode.remove(TermMode::URGENCY_HINTS),
            NamedPrivateMode::SwapScreenAndSetRestoreCursor => {
                if self.mode.contains(TermMode::ALT_SCREEN) {
                    self.swap_alt();
                }
            },
            NamedPrivateMode::ShowCursor => self.mode.remove(TermMode::SHOW_CURSOR),
            NamedPrivateMode::CursorKeys => self.mode.remove(TermMode::APP_CURSOR),
            NamedPrivateMode::ReportMouseClicks => {
                self.mode.remove(TermMode::MOUSE_REPORT_CLICK);
                self.event_proxy.send_event(Event::MouseCursorDirty);
            },
            NamedPrivateMode::ReportCellMouseMotion => {
                self.mode.remove(TermMode::MOUSE_DRAG);
                self.event_proxy.send_event(Event::MouseCursorDirty);
            },
            NamedPrivateMode::ReportAllMouseMotion => {
                self.mode.remove(TermMode::MOUSE_MOTION);
                self.event_proxy.send_event(Event::MouseCursorDirty);
            },
            NamedPrivateMode::ReportFocusInOut => self.mode.remove(TermMode::FOCUS_IN_OUT),
            NamedPrivateMode::BracketedPaste => self.mode.remove(TermMode::BRACKETED_PASTE),
            NamedPrivateMode::SgrMouse => self.mode.remove(TermMode::SGR_MOUSE),
            NamedPrivateMode::Utf8Mouse => self.mode.remove(TermMode::UTF8_MOUSE),
            NamedPrivateMode::AlternateScroll => self.mode.remove(TermMode::ALTERNATE_SCROLL),
            NamedPrivateMode::LineWrap => self.mode.remove(TermMode::LINE_WRAP),
            NamedPrivateMode::LeftRightMargin => {
                self.mode.remove(TermMode::LEFT_RIGHT_MARGIN);
                self.scroll_columns = Column(0)..Column(self.columns());
                self.grid.cursor.input_needs_wrap = false;
            },
            NamedPrivateMode::Origin => {
                self.mode.remove(TermMode::ORIGIN);
                self.goto(0, 0);
            },
            NamedPrivateMode::ColumnMode => self.deccolm(),
            NamedPrivateMode::BlinkingCursor => {
                let style = self.cursor_style.get_or_insert(self.config.default_cursor_style);
                style.blinking = false;
                self.event_proxy.send_event(Event::CursorBlinkingChange);
            },
            NamedPrivateMode::SyncUpdate => self.mode.remove(TermMode::SYNC_UPDATE),
            NamedPrivateMode::ReverseVideo => self.set_reverse_video(false),
            NamedPrivateMode::ColorSchemeReporting => {
                self.mode.remove(TermMode::COLOR_SCHEME_REPORTING)
            },
            NamedPrivateMode::InBandResize => self.mode.remove(TermMode::IN_BAND_RESIZE),
        }
    }

    #[inline]
    fn report_private_mode(&mut self, mode: PrivateMode) {
        trace!("Reporting private mode {mode:?}");
        let state = match mode {
            PrivateMode::Named(mode) => match mode {
                NamedPrivateMode::CursorKeys => self.mode.contains(TermMode::APP_CURSOR).into(),
                NamedPrivateMode::Origin => self.mode.contains(TermMode::ORIGIN).into(),
                NamedPrivateMode::LineWrap => self.mode.contains(TermMode::LINE_WRAP).into(),
                NamedPrivateMode::LeftRightMargin => {
                    self.mode.contains(TermMode::LEFT_RIGHT_MARGIN).into()
                },
                NamedPrivateMode::BlinkingCursor => {
                    let style = self.cursor_style.get_or_insert(self.config.default_cursor_style);
                    style.blinking.into()
                },
                NamedPrivateMode::ShowCursor => self.mode.contains(TermMode::SHOW_CURSOR).into(),
                NamedPrivateMode::ReportMouseClicks => {
                    self.mode.contains(TermMode::MOUSE_REPORT_CLICK).into()
                },
                NamedPrivateMode::ReportCellMouseMotion => {
                    self.mode.contains(TermMode::MOUSE_DRAG).into()
                },
                NamedPrivateMode::ReportAllMouseMotion => {
                    self.mode.contains(TermMode::MOUSE_MOTION).into()
                },
                NamedPrivateMode::ReportFocusInOut => {
                    self.mode.contains(TermMode::FOCUS_IN_OUT).into()
                },
                NamedPrivateMode::Utf8Mouse => self.mode.contains(TermMode::UTF8_MOUSE).into(),
                NamedPrivateMode::SgrMouse => self.mode.contains(TermMode::SGR_MOUSE).into(),
                NamedPrivateMode::AlternateScroll => {
                    self.mode.contains(TermMode::ALTERNATE_SCROLL).into()
                },
                NamedPrivateMode::UrgencyHints => {
                    self.mode.contains(TermMode::URGENCY_HINTS).into()
                },
                NamedPrivateMode::SwapScreenAndSetRestoreCursor => {
                    self.mode.contains(TermMode::ALT_SCREEN).into()
                },
                NamedPrivateMode::BracketedPaste => {
                    self.mode.contains(TermMode::BRACKETED_PASTE).into()
                },
                NamedPrivateMode::SyncUpdate => self.mode.contains(TermMode::SYNC_UPDATE).into(),
                NamedPrivateMode::ColumnMode => ModeState::NotSupported,
                NamedPrivateMode::ReverseVideo => {
                    self.mode.contains(TermMode::REVERSE_VIDEO).into()
                },
                NamedPrivateMode::ColorSchemeReporting => {
                    self.mode.contains(TermMode::COLOR_SCHEME_REPORTING).into()
                },
                NamedPrivateMode::InBandResize => {
                    self.mode.contains(TermMode::IN_BAND_RESIZE).into()
                },
            },
            PrivateMode::Unknown(1016) => self.mode.contains(TermMode::SGR_PIXEL_MOUSE).into(),
            PrivateMode::Unknown(_) => ModeState::NotSupported,
        };

        self.event_proxy.send_event(Event::PtyWrite(format!(
            "\x1b[?{};{}$y",
            mode.raw(),
            state as u8,
        )));
    }

    #[inline]
    fn set_mode(&mut self, mode: ansi::Mode) {
        let mode = match mode {
            ansi::Mode::Named(mode) => mode,
            ansi::Mode::Unknown(mode) => {
                debug!("Ignoring unknown mode {mode} in set_mode");
                return;
            },
        };

        trace!("Setting public mode: {mode:?}");
        match mode {
            NamedMode::Insert => self.mode.insert(TermMode::INSERT),
            NamedMode::LineFeedNewLine => self.mode.insert(TermMode::LINE_FEED_NEW_LINE),
        }
    }

    #[inline]
    fn unset_mode(&mut self, mode: ansi::Mode) {
        let mode = match mode {
            ansi::Mode::Named(mode) => mode,
            ansi::Mode::Unknown(mode) => {
                debug!("Ignoring unknown mode {mode} in unset_mode");
                return;
            },
        };

        trace!("Setting public mode: {mode:?}");
        match mode {
            NamedMode::Insert => {
                self.mode.remove(TermMode::INSERT);
                self.mark_fully_damaged();
            },
            NamedMode::LineFeedNewLine => self.mode.remove(TermMode::LINE_FEED_NEW_LINE),
        }
    }

    #[inline]
    fn report_mode(&mut self, mode: ansi::Mode) {
        trace!("Reporting mode {mode:?}");
        let state = match mode {
            ansi::Mode::Named(mode) => match mode {
                NamedMode::Insert => self.mode.contains(TermMode::INSERT).into(),
                NamedMode::LineFeedNewLine => {
                    self.mode.contains(TermMode::LINE_FEED_NEW_LINE).into()
                },
            },
            ansi::Mode::Unknown(_) => ModeState::NotSupported,
        };

        self.event_proxy.send_event(Event::PtyWrite(format!(
            "\x1b[{};{}$y",
            mode.raw(),
            state as u8,
        )));
    }

    #[inline]
    fn set_scrolling_region(&mut self, top: usize, bottom: Option<usize>) {
        // Fallback to the last line as default.
        let bottom = bottom.unwrap_or_else(|| self.screen_lines());

        if top == 0 || top >= bottom || bottom > self.screen_lines() {
            debug!("Invalid scrolling region: ({top};{bottom})");
            return;
        }

        // Bottom should be included in the range, but range end is not
        // usually included. One option would be to use an inclusive
        // range, but instead we just let the open range end be 1
        // higher.
        let start = Line(top as i32 - 1);
        let end = Line(bottom as i32);

        trace!("Setting scrolling region: ({start};{end})");

        let screen_lines = Line(self.screen_lines() as i32);
        self.scroll_region.start = cmp::min(start, screen_lines);
        self.scroll_region.end = cmp::min(end, screen_lines);
        self.goto(0, 0);
    }

    fn set_horizontal_margins_or_save_cursor(&mut self, left: u16, right: u16) {
        if !self.mode.contains(TermMode::LEFT_RIGHT_MARGIN) {
            if left == 0 && right == 0 {
                self.save_cursor_position();
            }
            return;
        }

        let left = Column(usize::from(left.saturating_sub(1)));
        let right = Column(if right == 0 { self.columns() } else { usize::from(right) });
        if right > self.columns() || left + 1 >= right {
            return;
        }

        self.scroll_columns = left..right;
        self.goto(0, 0);
    }

    #[inline]
    fn set_keypad_application_mode(&mut self) {
        trace!("Setting keypad application mode");
        self.mode.insert(TermMode::APP_KEYPAD);
    }

    #[inline]
    fn unset_keypad_application_mode(&mut self) {
        trace!("Unsetting keypad application mode");
        self.mode.remove(TermMode::APP_KEYPAD);
    }

    #[inline]
    fn configure_charset(&mut self, index: CharsetIndex, charset: StandardCharset) {
        trace!("Configuring charset {index:?} as {charset:?}");
        self.grid.cursor.charsets[index] = charset;
    }

    #[inline]
    fn set_active_charset(&mut self, index: CharsetIndex) {
        trace!("Setting active charset {index:?}");
        self.grid.cursor.active_charset = index;
    }

    #[inline]
    fn single_shift(&mut self, index: CharsetIndex) {
        self.grid.cursor.single_shift = Some(index);
    }

    #[inline]
    fn set_cursor_style(&mut self, style: Option<CursorStyle>) {
        trace!("Setting cursor style {style:?}");
        self.cursor_style = style;

        // Notify UI about blinking changes.
        self.event_proxy.send_event(Event::CursorBlinkingChange);
    }

    #[inline]
    fn set_cursor_shape(&mut self, shape: CursorShape) {
        trace!("Setting cursor shape {shape:?}");

        let style = self.cursor_style.get_or_insert(self.config.default_cursor_style);
        style.shape = shape;
    }

    #[inline]
    fn set_title(&mut self, title: Option<String>) {
        trace!(event = "terminal_title_changed"; "Terminal title changed");

        self.title.clone_from(&title);

        let title_event = match title {
            Some(title) => Event::Title(title),
            None => Event::ResetTitle,
        };

        self.event_proxy.send_event(title_event);
    }

    /// OSC 22: pointer shape requested by the application.
    #[inline]
    fn set_mouse_cursor_icon(&mut self, icon: CursorIcon) {
        trace!("Setting mouse cursor icon {icon:?}");

        self.mouse_cursor_icon = Some(icon);

        // The pointer shape depends on this state, so the UI must re-resolve it.
        self.event_proxy.send_event(Event::MouseCursorDirty);
    }

    #[inline]
    fn push_title(&mut self) {
        trace!(event = "terminal_title_pushed"; "Terminal title stack extended");

        if self.title_stack.len() >= TITLE_STACK_MAX_DEPTH {
            self.title_stack.remove(0);
            trace!(event = "terminal_title_evicted"; "Terminal title stack reached its limit");
        }

        self.title_stack.push(self.title.clone());
    }

    #[inline]
    fn pop_title(&mut self) {
        trace!("Attempting to pop title from stack...");

        if let Some(popped) = self.title_stack.pop() {
            trace!(event = "terminal_title_popped"; "Terminal title restored");
            self.set_title(popped);
        }
    }

    #[inline]
    fn text_area_size_pixels(&mut self) {
        self.event_proxy.send_event(Event::TextAreaSizeRequest(Arc::new(move |window_size| {
            let height = window_size.num_lines * window_size.cell_height;
            let width = window_size.num_cols * window_size.cell_width;
            format!("\x1b[4;{height};{width}t")
        })));
    }

    #[inline]
    fn text_area_size_chars(&mut self) {
        let text = format!("\x1b[8;{};{}t", self.screen_lines(), self.columns());
        self.event_proxy.send_event(Event::PtyWrite(text));
    }

    #[inline]
    fn text_area_cell_size_pixels(&mut self) {
        self.event_proxy.send_event(Event::TextAreaSizeRequest(Arc::new(move |window_size| {
            format!("\x1b[6;{};{}t", window_size.cell_height, window_size.cell_width)
        })));
    }

    #[inline]
    fn apc_start(&mut self) {
        self.graphics.apc_start();
    }

    #[inline]
    fn apc_put(&mut self, bytes: &[u8]) {
        self.graphics.apc_put(bytes);
    }

    fn apc_end(&mut self, cancelled: bool) {
        let point = self.grid.cursor.point;
        let cursor = GraphicsCursor {
            row: point.line.0,
            col: i32::try_from(point.column.0).unwrap_or(i32::MAX),
        };
        let outcome = self.graphics.apc_end(cancelled, cursor);
        if let Some((columns, rows)) = outcome.advance {
            self.advance_past_image(columns, rows);
        }
        self.flush_graphics_replies();
    }
}

/// The state of the [`Mode`] and [`PrivateMode`].
#[repr(u8)]
#[derive(Debug, Clone, Copy)]
enum ModeState {
    /// The mode is not supported.
    NotSupported = 0,
    /// The mode is currently set.
    Set = 1,
    /// The mode is currently not set.
    Reset = 2,
}

impl From<bool> for ModeState {
    fn from(value: bool) -> Self {
        if value { Self::Set } else { Self::Reset }
    }
}

/// Terminal version for escape sequence reports.
///
/// This returns the current terminal version as a unique number based on vivido_terminal's
/// semver version. The different versions are padded to ensure that a higher semver version will
/// always report a higher version number.
fn version_number(mut version: &str) -> usize {
    if let Some(separator) = version.rfind('-') {
        version = &version[..separator];
    }

    let mut version_number = 0;

    let semver_versions = version.split('.');
    for (i, semver_version) in semver_versions.rev().enumerate() {
        let semver_number = semver_version.parse::<usize>().unwrap_or(0);
        version_number += usize::pow(100, i as u32) * semver_number;
    }

    version_number
}

fn decode_hex(value: &[u8]) -> Option<Vec<u8>> {
    if !value.len().is_multiple_of(2) {
        return None;
    }
    value
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| {
            let high = (pair[0] as char).to_digit(16)?;
            let low = (pair[1] as char).to_digit(16)?;
            Some(((high << 4) | low) as u8)
        })
        .collect()
}

fn encode_hex(value: &[u8]) -> String {
    use std::fmt::Write;

    let mut encoded = String::with_capacity(value.len() * 2);
    for byte in value {
        write!(encoded, "{byte:02x}").unwrap();
    }
    encoded
}

/// Resize `grid`, reflowing it if `reflow`.
///
/// Reflow moves cells between rows, and the rows' combining characters travel in one list while it
/// does, numbered beyond what a packed cell holds. A grid with any is resized as
/// [`UnpackedCell`]s and packed again afterwards; one without, the usual case, directly.
/// Erase a wide glyph that straddles a column boundary.
fn clear_wide_boundary(row: &mut Row<Cell>, column: Column, erase: &Cell) {
    if column.0 > 0 && column.0 < row.len() && row[column].has_layout(Flags::WIDE_CHAR_SPACER) {
        row[column - 1..column + 1].fill(erase.clone());
    }
}

fn resize_grid(grid: &mut Grid<Cell>, reflow: bool, lines: usize, columns: usize) {
    if !grid.has_extras() {
        grid.resize(reflow, lines, columns);
        return;
    }
    let packed = mem::replace(grid, Grid::new(1, 1, 0));
    let mut unpacked = packed.map_owned(|cell| UnpackedCell::from(cell));
    unpacked.resize(reflow, lines, columns);
    *grid = unpacked.map_owned(|cell| Cell::from(cell));
}

fn sgr_status(style: &Style) -> String {
    let mut params = Vec::new();
    if style.attrs.contains(Flags::BOLD) {
        params.push("1".to_owned());
    }
    if style.attrs.contains(Flags::DIM) {
        params.push("2".to_owned());
    }
    if style.attrs.contains(Flags::ITALIC) {
        params.push("3".to_owned());
    }
    for (flag, value) in [
        (Flags::UNDERLINE, "4"),
        (Flags::DOUBLE_UNDERLINE, "4:2"),
        (Flags::UNDERCURL, "4:3"),
        (Flags::DOTTED_UNDERLINE, "4:4"),
        (Flags::DASHED_UNDERLINE, "4:5"),
    ] {
        if style.attrs.contains(flag) {
            params.push(value.to_owned());
            break;
        }
    }
    if style.attrs.contains(Flags::BLINK_SLOW) {
        params.push("5".to_owned());
    } else if style.attrs.contains(Flags::BLINK_RAPID) {
        params.push("6".to_owned());
    }
    if style.attrs.contains(Flags::INVERSE) {
        params.push("7".to_owned());
    }
    if style.attrs.contains(Flags::HIDDEN) {
        params.push("8".to_owned());
    }
    if style.attrs.contains(Flags::STRIKEOUT) {
        params.push("9".to_owned());
    }
    push_sgr_color(&mut params, style.fg, true);
    push_sgr_color(&mut params, style.bg, false);
    if params.is_empty() {
        params.push("0".to_owned());
    }
    format!("{}m", params.join(";"))
}

fn push_sgr_color(params: &mut Vec<String>, color: Color, foreground: bool) {
    let base = if foreground { 30_u8 } else { 40_u8 };
    match color {
        Color::Named(named) if (named as usize) < 8 => {
            params.push((base + named as u8).to_string());
        },
        Color::Named(named) if (named as usize) < 16 => {
            params.push((base + 60 + named as u8 - 8).to_string());
        },
        Color::Named(_) => {},
        Color::Indexed(index @ 0..=7) => params.push((base + index).to_string()),
        Color::Indexed(index @ 8..=15) => params.push((base + 60 + index - 8).to_string()),
        Color::Indexed(index) => {
            params.push(format!("{};5;{index}", if foreground { 38 } else { 48 }));
        },
        Color::Spec(Rgb { r, g, b }) => {
            params.push(format!("{};2;{r};{g};{b}", if foreground { 38 } else { 48 }))
        },
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// The system clipboard or primary selection.
pub enum ClipboardType {
    /// The system clipboard.
    Clipboard,
    /// The primary selection buffer.
    Selection,
}

struct TabStops {
    tabs: Vec<bool>,
}

impl TabStops {
    #[inline]
    fn new(columns: usize) -> TabStops {
        TabStops { tabs: (0..columns).map(|i| i % INITIAL_TABSTOPS == 0).collect() }
    }

    /// Remove all tabstops.
    #[inline]
    fn clear_all(&mut self) {
        self.tabs.fill(false);
    }

    /// Increase tabstop capacity.
    #[inline]
    fn resize(&mut self, columns: usize) {
        let mut index = self.tabs.len();
        self.tabs.resize_with(columns, || {
            let is_tabstop = index.is_multiple_of(INITIAL_TABSTOPS);
            index += 1;
            is_tabstop
        });
    }
}

impl Index<Column> for TabStops {
    type Output = bool;

    fn index(&self, index: Column) -> &bool {
        &self.tabs[index.0]
    }
}

impl IndexMut<Column> for TabStops {
    fn index_mut(&mut self, index: Column) -> &mut bool {
        self.tabs.index_mut(index.0)
    }
}

/// Terminal cursor rendering information.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct RenderableCursor {
    /// Cursor geometry.
    pub shape: CursorShape,
    /// Grid position of this value.
    pub point: Point,
}

impl RenderableCursor {
    fn new<T>(term: &Term<T>) -> Self {
        // Cursor position.
        let mut point = term.grid.cursor.point;
        if term.grid[point].layout().contains(Flags::WIDE_CHAR_SPACER) {
            point.column -= 1;
        }

        // Cursor shape.
        let shape = if term.mode().contains(TermMode::SHOW_CURSOR) {
            term.cursor_style().shape
        } else {
            CursorShape::Hidden
        };

        Self { shape, point }
    }
}

/// Visible terminal content.
///
/// This contains all content required to render the current terminal view.
pub struct RenderableContent<'a> {
    /// Iterator over cells in the visible viewport.
    pub display_iter: GridIterator<'a, Cell>,
    /// Current selection or its configured appearance.
    pub selection: Option<SelectionRange>,
    /// Cursor appearance or current cursor state.
    pub cursor: RenderableCursor,
    /// Number of lines scrolled back from the live viewport.
    pub display_offset: usize,
    /// Resolved terminal palette.
    pub colors: &'a color::Colors,
    /// Terminal mode selection.
    pub mode: TermMode,
}

impl<'a> RenderableContent<'a> {
    fn new<T>(term: &'a Term<T>) -> Self {
        Self {
            display_iter: term.grid().display_iter(),
            display_offset: term.grid().display_offset(),
            cursor: RenderableCursor::new(term),
            selection: term.selection.as_ref().and_then(|s| s.to_range(term)),
            colors: &term.colors,
            mode: *term.mode(),
        }
    }
}

/// Terminal test helpers.
pub mod test {
    use super::*;

    use serde::{Deserialize, Serialize};

    use crate::terminal::event::VoidListener;

    #[derive(Serialize, Deserialize, Debug)]
    /// Grid dimensions for terminal examples and test fixtures.
    pub struct TermSize {
        /// Number of terminal columns.
        pub columns: usize,
        /// Number of visible grid lines.
        pub screen_lines: usize,
    }

    impl TermSize {
        /// Create terminal dimensions for examples and test fixtures.
        pub fn new(columns: usize, screen_lines: usize) -> Self {
            Self { columns, screen_lines }
        }
    }

    impl Dimensions for TermSize {
        fn total_lines(&self) -> usize {
            self.screen_lines()
        }

        fn screen_lines(&self) -> usize {
            self.screen_lines
        }

        fn columns(&self) -> usize {
            self.columns
        }
    }

    /// Construct a terminal from its content as string.
    ///
    /// A `\n` will break line and `\r\n` will break line without wrapping.
    ///
    /// # Examples
    ///
    /// ```rust
    /// use vivido::terminal::term::test::mock_term;
    ///
    /// // Create a terminal with the following cells:
    /// //
    /// // [h][e][l][l][o] <- WRAPLINE flag set
    /// // [:][)][ ][ ][ ]
    /// // [t][e][s][t][ ]
    /// mock_term(
    ///     "\
    ///     hello\n:)\r\ntest",
    /// );
    /// ```
    ///
    /// # Panics
    ///
    /// Panics for characters without a display width or content with no terminal columns.
    pub fn mock_term(content: &str) -> Term<VoidListener> {
        let lines: Vec<&str> = content.split('\n').collect();
        let num_cols = lines
            .iter()
            .map(|line| line.chars().filter(|c| *c != '\r').map(|c| c.width().unwrap()).sum())
            .max()
            .unwrap_or(0);

        // Create terminal with the appropriate dimensions.
        let size = TermSize::new(num_cols, lines.len());
        let mut term = Term::new(Config::default(), &size, VoidListener);

        // Fill terminal with content.
        for (line, text) in lines.iter().enumerate() {
            let line = Line(line as i32);
            if !text.ends_with('\r') && line + 1 != lines.len() {
                term.grid[line][Column(num_cols - 1)].insert_layout(Flags::WRAPLINE);
            }

            let mut index = 0;
            for c in text.chars().take_while(|c| *c != '\r') {
                term.grid[line][Column(index)].set_c(c);

                // Handle fullwidth characters.
                let width = c.width().unwrap();
                if width == 2 {
                    term.grid[line][Column(index)].insert_layout(Flags::WIDE_CHAR);
                    term.grid[line][Column(index + 1)].insert_layout(Flags::WIDE_CHAR_SPACER);
                }

                index += width;
            }
        }

        term
    }
}

// Debug omits user content and native resources, and never acquires application locks.
impl<T> std::fmt::Debug for Term<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Term").finish_non_exhaustive()
    }
}

// Debug omits user content and native resources, and never acquires application locks.
impl std::fmt::Debug for RenderableContent<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RenderableContent").finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::Mutex;
    #[cfg(windows)]
    use std::sync::atomic::{AtomicUsize, Ordering};

    use crate::terminal::event::VoidListener;
    use crate::terminal::index::Side;
    use crate::terminal::term::test::{TermSize, mock_term};

    #[cfg(windows)]
    #[derive(Clone, Default)]
    struct VividClearListener(Arc<AtomicUsize>);

    #[cfg(windows)]
    #[derive(Clone, Default)]
    struct VividMarkerListener(Arc<std::sync::Mutex<Vec<bool>>>);

    #[cfg(windows)]
    impl EventListener for VividClearListener {
        fn send_event(&self, event: Event) {
            if matches!(event, Event::VividClear) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    #[cfg(windows)]
    impl EventListener for VividMarkerListener {
        fn send_event(&self, event: Event) {
            if let Event::VividMarker { alternate, .. } = event {
                self.0.lock().unwrap().push(alternate);
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn conpty_marker_reports_its_terminal_screen() {
        let size = TermSize::new(25, 80);
        let listener = VividMarkerListener::default();
        let marker_screens = listener.0.clone();
        let mut term = Term::new(Config::default(), &size, listener);
        let mut parser: ansi::Processor = ansi::Processor::new();

        parser.advance(&mut term, b"\x1b[?1049h");
        term.vivid_marker("test-marker".into());

        assert_eq!(*marker_screens.lock().unwrap(), vec![true]);
    }

    #[cfg(windows)]
    #[test]
    fn conpty_cls_notifies_vivid_scene() {
        let size = TermSize::new(25, 80);
        let listener = VividClearListener::default();
        let clear_count = listener.0.clone();
        let mut term = Term::new(Config::default(), &size, listener);
        let mut parser: ansi::Processor = ansi::Processor::new();

        // ConPTY's translation of `cmd.exe`'s `cls` operation.
        parser.advance(&mut term, b"\x1b[3J\x1b[H");

        assert_eq!(clear_count.load(Ordering::Relaxed), 1);
    }

    #[derive(Clone, Default)]
    struct VividSceneListener(Arc<std::sync::Mutex<Vec<String>>>);

    impl EventListener for VividSceneListener {
        fn send_event(&self, event: Event) {
            let recorded = match event {
                Event::VividGridScroll { origin, end, lines, .. } => {
                    format!("scroll({origin}..{end}, {lines})")
                },
                Event::VividMarker { marker, .. } => format!("marker({marker})"),
                Event::VividClear => "clear".to_owned(),
                Event::VividScreenSwap { alternate } => format!("swap({alternate})"),
                _ => return,
            };
            self.0.lock().unwrap().push(recorded);
        }
    }

    fn scene_term(lines: u16) -> (Term<VividSceneListener>, Arc<std::sync::Mutex<Vec<String>>>) {
        let size = TermSize::new(10, usize::from(lines));
        let listener = VividSceneListener::default();
        let events = listener.0.clone();
        (Term::new(Config::default(), &size, listener), events)
    }

    #[test]
    fn scrolls_sharing_a_region_and_direction_are_delivered_once() {
        let (mut term, events) = scene_term(3);
        let mut parser: ansi::Processor = ansi::Processor::new();

        // Two linefeeds reach the last line, the next three each scroll one line.
        term.advance(&mut parser, b"\n\n\n\n\n");

        assert_eq!(*events.lock().unwrap(), ["scroll(0..3, 3)"]);
    }

    #[test]
    fn a_reversed_scroll_is_not_folded_into_the_pending_one() {
        let (mut term, events) = scene_term(6);
        let mut parser: ansi::Processor = ansi::Processor::new();

        // An anchor scrolled out of a region stays gone, so scrolling back must be its own event.
        term.advance(&mut parser, b"\x1b[2S\x1b[1T\x1b[1S");

        assert_eq!(
            *events.lock().unwrap(),
            ["scroll(0..6, 2)", "scroll(0..6, -1)", "scroll(0..6, 1)"]
        );
    }

    #[test]
    fn scrolls_of_different_regions_are_not_folded_together() {
        let (mut term, events) = scene_term(6);
        let mut parser: ansi::Processor = ansi::Processor::new();

        // `delete_lines` scrolls from the cursor, so each origin is a distinct region.
        term.advance(&mut parser, b"\x1b[3;1H\x1b[1M\x1b[2;1H\x1b[1M");

        assert_eq!(*events.lock().unwrap(), ["scroll(2..6, 1)", "scroll(1..6, 1)"]);
    }

    #[test]
    fn a_pending_scroll_is_delivered_before_the_anchor_it_moves() {
        let (mut term, events) = scene_term(3);
        let mut parser: ansi::Processor = ansi::Processor::new();

        // Drive the handler without `Term::advance`, so only the ordering rule can flush.
        parser.advance(&mut term, b"\n\n\n\n\n");
        term.vivid_marker("anchor".into());

        assert_eq!(*events.lock().unwrap(), ["scroll(0..3, 3)", "marker(anchor)"]);
    }

    #[test]
    fn a_pending_scroll_is_delivered_before_the_scene_is_cleared() {
        let (mut term, events) = scene_term(3);
        let mut parser: ansi::Processor = ansi::Processor::new();

        parser.advance(&mut term, b"\n\n\n\n\n\x1b[2J");

        assert_eq!(*events.lock().unwrap(), ["scroll(0..3, 3)", "clear"]);
    }

    #[test]
    fn a_pending_scroll_is_delivered_before_the_screen_is_swapped() {
        let (mut term, events) = scene_term(3);
        let mut parser: ansi::Processor = ansi::Processor::new();

        parser.advance(&mut term, b"\n\n\n\n\n\x1b[?1049h");

        assert_eq!(*events.lock().unwrap(), ["scroll(0..3, 3)", "swap(true)"]);
    }

    #[test]
    fn combining_characters_follow_their_cells_through_reflow() {
        let mut term = Term::new(Config::default(), &TermSize::new(4, 3), VoidListener);
        let mut parser: ansi::Processor = ansi::Processor::new();
        parser.advance(&mut term, "ab\u{301}cd\u{302}e\u{303}f".as_bytes());
        let text = |term: &Term<VoidListener>| {
            let grid = term.grid();
            let mut text = String::new();
            for line in grid.topmost_line().0..=grid.bottommost_line().0 {
                let row = &grid[Line(line)];
                for column in 0..grid.columns() {
                    let cell = &row[Column(column)];
                    if cell.c() != ' ' {
                        text.push(cell.c());
                        text.extend(row.zerowidth(cell).into_iter().flatten());
                    }
                }
            }
            text
        };
        let written = "ab\u{301}cd\u{302}e\u{303}f";
        assert_eq!(text(&term), written);

        // Narrower moves `d̂` and `ẽ` to rows that never held them; wider pulls them back.
        term.resize(TermSize::new(3, 3));
        assert_eq!(text(&term), written);
        term.resize(TermSize::new(2, 3));
        assert_eq!(text(&term), written);
        term.resize(TermSize::new(8, 3));
        assert_eq!(text(&term), written);
        let row = &term.grid()[Line(0)];
        assert!(row.extras().len() <= 3, "entries moved, not copied");
    }

    #[test]
    fn a_row_redrawn_in_place_keeps_its_combining_entries_bounded() {
        let mut term = Term::new(Config::default(), &TermSize::new(4, 1), VoidListener);
        let mut parser: ansi::Processor = ansi::Processor::new();
        parser.advance(&mut term, "\x1b[1;2Hx\u{301}".as_bytes());
        for first in 0x300..0x346_u32 {
            for second in 0x300..0x346_u32 {
                let [first, second] = [first, second].map(|mark| char::from_u32(mark).unwrap());
                parser.advance(&mut term, format!("\x1b[1;1He{first}{second}").as_bytes());
            }
        }
        // 4,900 overwrites; the row compacts once dead entries reach twice its width (eight
        // columns at least).
        let entries = term.grid()[Line(0)].extras().len();
        assert!(entries <= 17, "{entries} entries kept");
        let at = |column| term.zerowidth(Point::new(Line(0), Column(column)));
        assert_eq!(at(0), Some(['\u{345}', '\u{345}'].as_slice()));
        assert_eq!(at(1), Some(['\u{301}'].as_slice()));
    }

    #[test]
    fn sgr_reset_keeps_the_hyperlink_and_clears_the_underline_color() {
        let mut term = Term::new(Config::default(), &TermSize::new(8, 1), VoidListener);
        let mut parser: ansi::Processor = ansi::Processor::new();
        parser
            .advance(&mut term, b"\x1b]8;;https://a\x1b\\\x1b[4;58;5;3mab\x1b[mcd\x1b]8;;\x1b\\ef");

        let style = |column: usize| term.style(&term.grid()[Line(0)][Column(column)]);
        let uri = |column: usize| style(column).hyperlink.as_ref().map(|link| link.uri());
        assert_eq!((uri(0), uri(1)), (Some("https://a"), Some("https://a")));
        assert_eq!(style(1).underline_color, Some(Color::Indexed(3)));
        assert_eq!((uri(2), uri(3)), (Some("https://a"), Some("https://a")), "SGR 0 keeps it");
        assert_eq!(style(2).underline_color, None);
        assert_eq!(style(2).attrs, Flags::empty());
        assert_eq!((uri(4), uri(5)), (None, None), "OSC 8 with no URI ends it");
        assert_eq!(style(0).hyperlink, style(3).hyperlink, "one link spans the run");
    }

    #[test]
    fn erased_cells_keep_only_the_background_of_the_current_style() {
        let mut term = Term::new(Config::default(), &TermSize::new(4, 2), VoidListener);
        let mut parser: ansi::Processor = ansi::Processor::new();
        parser.advance(&mut term, b"\x1b[1;4;31;44mab\x1b[H\x1b[K\r\n\x1b[@");

        let erased = Style { bg: Color::Named(NamedColor::Blue), ..Style::default() };
        assert_eq!(term.style(&term.grid()[Line(0)][Column(0)]), &erased, "erase in line");
        assert_eq!(term.style(&term.grid()[Line(1)][Column(0)]), &erased, "insert blank");
        assert_eq!(term.template_style().attrs, Flags::BOLD | Flags::UNDERLINE);
    }

    #[test]
    fn a_style_sweep_reclaims_unused_styles_and_keeps_every_screen_intact() {
        let size = TermSize::new(8, 2);
        let mut term = Term::new(Config::default(), &size, VoidListener);
        let mut parser: ansi::Processor = ansi::Processor::new();
        // A styled cell that scrolls into history, and one that stays on the primary screen.
        parser.advance(&mut term, b"\x1b[38;5;200mh\r\n\r\n\x1b[48;5;100mp");
        parser.advance(&mut term, b"\x1b[?1049h\x1b[38;5;33m\x1b[1;2Ha");

        // Churn through many more styles than the sweep floor on the alternate screen.
        for i in 0..20_000_u32 {
            let [_, r, g, b] = i.to_be_bytes();
            let sgr = format!("\x1b[38;2;{r};{g};{b}m\x1b[Hx");
            parser.advance(&mut term, sgr.as_bytes());
        }
        assert!(term.styles().len() < 8192, "{} styles kept", term.styles().len());

        let last = Color::Spec(Rgb { r: 0, g: 0x4e, b: 0x1f });
        assert_eq!(term.style(&term.grid()[Line(0)][Column(0)]).fg, last);
        assert_eq!(term.style(&term.grid()[Line(0)][Column(1)]).fg, Color::Indexed(33));
        // The cursor template survived the sweep with the style last selected.
        assert_eq!(term.template_style().fg, last);

        parser.advance(&mut term, b"\x1b[?1049l");
        let history = Line(-1);
        assert_eq!(term.style(&term.grid()[history][Column(0)]).fg, Color::Indexed(200));
        assert_eq!(term.style(&term.grid()[Line(1)][Column(0)]).bg, Color::Indexed(100));
        // The cursor saved before the switch was remapped too.
        let saved = Style { fg: Color::Indexed(200), bg: Color::Indexed(100), ..Style::default() };
        assert_eq!(term.template_style(), &saved);
    }

    #[test]
    fn sgr_undercurl_is_distinct_and_cancellable() {
        let size = TermSize::new(5, 1);
        let mut term = Term::new(Config::default(), &size, VoidListener);
        let mut parser: ansi::Processor = ansi::Processor::new();

        parser.advance(
            &mut term,
            b"\x1b[4:3;58:2::255:0:0mA\x1b[4mB\x1b[4:3mC\x1b[4:0mD\x1b[4:3m\x1b[24mE",
        );

        let cells = &term.grid()[Line(0)];
        let attrs = |column: usize| term.style(&cells[Column(column)]).attrs;
        assert!(attrs(0).contains(Flags::UNDERCURL));
        assert!(!attrs(0).contains(Flags::UNDERLINE));
        assert_eq!(
            term.style(&cells[Column(0)]).underline_color,
            Some(ansi::Color::Spec(ansi::Rgb { r: 255, g: 0, b: 0 }))
        );

        assert!(attrs(1).contains(Flags::UNDERLINE));
        assert!(!attrs(1).contains(Flags::UNDERCURL));
        assert!(attrs(2).contains(Flags::UNDERCURL));
        assert!(!attrs(3).intersects(Flags::ALL_UNDERLINES));
        assert!(!attrs(4).intersects(Flags::ALL_UNDERLINES));
    }

    #[test]
    fn scroll_display_page_up() {
        let size = TermSize::new(5, 10);
        let mut term = Term::new(Config::default(), &size, VoidListener);

        // Create 11 lines of scrollback.
        for _ in 0..20 {
            term.newline();
        }

        // Scrollable amount to top is 11.
        term.scroll_display(Scroll::PageUp);
        assert_eq!(term.grid.display_offset(), 10);

        // Scrollable amount to top is 1.
        term.scroll_display(Scroll::PageUp);
        assert_eq!(term.grid.display_offset(), 11);

        // Scrollable amount to top is 0.
        term.scroll_display(Scroll::PageUp);
        assert_eq!(term.grid.display_offset(), 11);
    }

    #[test]
    fn scroll_display_page_down() {
        let size = TermSize::new(5, 10);
        let mut term = Term::new(Config::default(), &size, VoidListener);

        // Create 11 lines of scrollback.
        for _ in 0..20 {
            term.newline();
        }

        // Change display_offset to topmost.
        term.grid_mut().scroll_display(Scroll::Top);

        // Scrollable amount to bottom is 11.
        term.scroll_display(Scroll::PageDown);
        assert_eq!(term.grid.display_offset(), 1);

        // Scrollable amount to bottom is 1.
        term.scroll_display(Scroll::PageDown);
        assert_eq!(term.grid.display_offset(), 0);

        // Scrollable amount to bottom is 0.
        term.scroll_display(Scroll::PageDown);
        assert_eq!(term.grid.display_offset(), 0);
    }

    #[test]
    fn visible_text_uses_logical_wrapping() {
        let term = mock_term("abc\nDEF\r\n今x");

        assert_eq!(term.visible_text(), "abcDEF\n今x");
        assert_eq!(term.latest_text(2), "DEF\n今x");
    }

    #[test]
    fn scoped_text_reads_one_row_or_rectangle() {
        let term = mock_term("ROW0\nROW1 STATUS-42\nROW2");

        assert_eq!(term.viewport_line_text(0), "ROW0");
        assert_eq!(term.viewport_line_text(1), "ROW1 STATUS-42");
        assert_eq!(term.viewport_line_text(-1), "ROW2");
        assert_eq!(term.viewport_line_text(3), "");
        assert_eq!(term.viewport_line_text(-4), "");

        // "STATUS" starts at column 5 of row 1.
        assert_eq!(term.viewport_rect_text(5, 1, 6, 1), "STATUS");
        assert_eq!(term.viewport_rect_text(0, 0, 80, 3), "ROW0\nROW1 STATUS-42\nROW2");
        // Rectangles clamp to the viewport instead of reaching outside it.
        assert_eq!(term.viewport_rect_text(0, 2, 80, 5), "ROW2");
        assert_eq!(term.viewport_rect_text(80, 0, 4, 1), "");
    }

    #[test]
    fn find_viewport_text_reports_cell_rectangles() {
        let term = mock_term("Submit form\nCancel");

        let matches = term.find_viewport_text(b"Submit", false, 10);
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].row, 0);
        assert_eq!(matches[0].col_start, 0);
        assert_eq!(matches[0].col_end, 5);
        assert_eq!(matches[0].text, "Submit");

        let matches = term.find_viewport_text(b"Cancel", false, 10);
        assert_eq!(matches.len(), 1);
        assert_eq!((matches[0].row, matches[0].col_start, matches[0].col_end), (1, 0, 5));
    }

    #[test]
    fn find_viewport_text_maps_wide_chars_to_two_cells() {
        let term = mock_term("今Submit");

        // The wide char covers columns 0-1, so "Submit" starts at column 2.
        let matches = term.find_viewport_text(b"Submit", false, 10);
        assert_eq!(matches.len(), 1);
        assert_eq!((matches[0].col_start, matches[0].col_end), (2, 7));

        // A match ending on the wide char covers both of its cells.
        let matches = term.find_viewport_text("今".as_bytes(), false, 10);
        assert_eq!(matches.len(), 1);
        assert_eq!((matches[0].col_start, matches[0].col_end), (0, 1));
    }

    #[test]
    fn find_viewport_text_enumerates_literal_and_regex_matches() {
        let term = mock_term("foo bar foo\nstatus=1234");

        let literal: Vec<_> = term
            .find_viewport_text(b"foo", false, 10)
            .into_iter()
            .map(|found| (found.row, found.col_start, found.col_end))
            .collect();
        assert_eq!(literal, [(0, 0, 2), (0, 8, 10)]);

        let regex = term.find_viewport_text(br"status=\d+", true, 10);
        assert_eq!(regex.len(), 1);
        assert_eq!((regex[0].row, regex[0].col_start, regex[0].col_end), (1, 0, 10));
        assert_eq!(regex[0].text, "status=1234");

        assert_eq!(term.find_viewport_text(b"foo", false, 1).len(), 1);
        assert!(term.find_viewport_text(b"", false, 10).is_empty());
        assert!(term.find_viewport_text(b"(", true, 10).is_empty());
        assert!(term.find_viewport_text(b"missing", false, 10).is_empty());
    }

    #[test]
    fn latest_text_ignores_display_offset() {
        let size = TermSize::new(5, 3);
        let mut term = Term::new(Config::default(), &size, VoidListener);
        let mut parser: ansi::Processor = ansi::Processor::new();
        parser.advance(&mut term, b"one\r\ntwo\r\nthree\r\nfour");

        assert_eq!(term.visible_text(), "two\nthree\nfour");
        term.scroll_display(Scroll::Top);
        assert_eq!(term.visible_text(), "one\ntwo\nthree");
        assert_eq!(term.latest_text(2), "three\nfour");
        assert_eq!(term.latest_text(1000), "one\ntwo\nthree\nfour");
    }

    #[test]
    fn simple_selection_works() {
        let size = TermSize::new(5, 5);
        let mut term = Term::new(Config::default(), &size, VoidListener);
        let grid = term.grid_mut();
        for i in 0..4 {
            if i == 1 {
                continue;
            }

            grid[Line(i)][Column(0)].set_c('"');

            for j in 1..4 {
                grid[Line(i)][Column(j)].set_c('a');
            }

            grid[Line(i)][Column(4)].set_c('"');
        }
        grid[Line(2)][Column(0)].set_c(' ');
        grid[Line(2)][Column(4)].set_c(' ');
        grid[Line(2)][Column(4)].insert_layout(Flags::WRAPLINE);
        grid[Line(3)][Column(0)].set_c(' ');

        // Multiple lines contain an empty line.
        term.selection = Some(Selection::new(
            SelectionType::Simple,
            Point { line: Line(0), column: Column(0) },
            Side::Left,
        ));
        if let Some(s) = term.selection.as_mut() {
            s.update(Point { line: Line(2), column: Column(4) }, Side::Right);
        }
        assert_eq!(term.selection_to_string(), Some(String::from("\"aaa\"\n\n aaa ")));

        // A wrapline.
        term.selection = Some(Selection::new(
            SelectionType::Simple,
            Point { line: Line(2), column: Column(0) },
            Side::Left,
        ));
        if let Some(s) = term.selection.as_mut() {
            s.update(Point { line: Line(3), column: Column(4) }, Side::Right);
        }
        assert_eq!(term.selection_to_string(), Some(String::from(" aaa  aaa\"")));
    }

    #[test]
    fn semantic_selection_uses_terminal_token_boundaries() {
        let mut term = mock_term("echo path/to/my-file.txt, next");
        term.selection = Some(Selection::new(
            SelectionType::Semantic,
            Point::new(Line(0), Column(12)),
            Side::Left,
        ));

        assert_eq!(term.selection_to_string().as_deref(), Some("path/to/my-file.txt"));

        term.selection = Some(Selection::new(
            SelectionType::Semantic,
            Point::new(Line(0), Column(24)),
            Side::Left,
        ));

        assert_eq!(term.selection_to_string().as_deref(), Some(","));
    }

    #[test]
    fn semantic_selection_respects_hard_and_wrapped_line_breaks() {
        let mut wrapped = mock_term("abc\ndef");
        wrapped.selection = Some(Selection::new(
            SelectionType::Semantic,
            Point::new(Line(1), Column(1)),
            Side::Left,
        ));
        assert_eq!(wrapped.selection_to_string().as_deref(), Some("abcdef"));

        let mut hard_break = mock_term("abc\r\ndef");
        hard_break.selection = Some(Selection::new(
            SelectionType::Semantic,
            Point::new(Line(1), Column(1)),
            Side::Left,
        ));
        assert_eq!(hard_break.selection_to_string().as_deref(), Some("def"));
    }

    #[test]
    fn line_selection_joins_wrapped_rows_and_terminates_with_a_newline() {
        // `mock_term` treats "\n" as a soft wrap, so this is one logical line across two rows.
        let mut wrapped = mock_term("abc\ndef");
        wrapped.selection =
            Some(Selection::new(SelectionType::Lines, Point::new(Line(1), Column(1)), Side::Left));
        assert_eq!(wrapped.selection_to_string().as_deref(), Some("abcdef\n"));
    }

    #[test]
    fn line_selection_stops_at_a_hard_line_break() {
        let mut hard_break = mock_term("abc\r\ndef");
        hard_break.selection =
            Some(Selection::new(SelectionType::Lines, Point::new(Line(1), Column(1)), Side::Left));
        assert_eq!(hard_break.selection_to_string().as_deref(), Some("def\n"));
    }

    #[test]
    fn line_selection_ignores_the_anchor_side_and_column() {
        // Anchoring on the far edge with the opposite side must select the same line.
        let mut term = mock_term("abc\r\ndef");
        term.selection =
            Some(Selection::new(SelectionType::Lines, Point::new(Line(0), Column(2)), Side::Right));
        assert_eq!(term.selection_to_string().as_deref(), Some("abc\n"));
    }

    #[test]
    fn semantic_selection_keeps_wide_characters_intact() {
        let mut term = mock_term("foo🦇bar baz");
        term.selection = Some(Selection::new(
            SelectionType::Semantic,
            Point::new(Line(0), Column(4)),
            Side::Left,
        ));

        assert_eq!(term.selection_to_string().as_deref(), Some("foo🦇bar"));
    }

    #[test]
    fn block_selection_works() {
        let size = TermSize::new(5, 5);
        let mut term = Term::new(Config::default(), &size, VoidListener);
        let grid = term.grid_mut();
        for i in 1..4 {
            grid[Line(i)][Column(0)].set_c('"');

            for j in 1..4 {
                grid[Line(i)][Column(j)].set_c('a');
            }

            grid[Line(i)][Column(4)].set_c('"');
        }
        grid[Line(2)][Column(2)].set_c(' ');
        grid[Line(2)][Column(4)].insert_layout(Flags::WRAPLINE);
        grid[Line(3)][Column(4)].set_c(' ');

        term.selection = Some(Selection::new(
            SelectionType::Block,
            Point { line: Line(0), column: Column(3) },
            Side::Left,
        ));

        // The same column.
        if let Some(s) = term.selection.as_mut() {
            s.update(Point { line: Line(3), column: Column(3) }, Side::Right);
        }
        assert_eq!(term.selection_to_string(), Some(String::from("\na\na\na")));

        // The first column.
        if let Some(s) = term.selection.as_mut() {
            s.update(Point { line: Line(3), column: Column(0) }, Side::Left);
        }
        assert_eq!(term.selection_to_string(), Some(String::from("\n\"aa\n\"a\n\"aa")));

        // The last column.
        if let Some(s) = term.selection.as_mut() {
            s.update(Point { line: Line(3), column: Column(4) }, Side::Right);
        }
        assert_eq!(term.selection_to_string(), Some(String::from("\na\"\na\"\na")));
    }

    /// A selection is grid coordinates, not cell content: rewriting the selected cells — the
    /// identical rewrite a TUI full redraw performs, and even a rewrite with different values —
    /// must never clear or move it. This locks the WezTerm #7984 bug class out of vivido.
    #[test]
    fn selection_survives_rewrite_of_selected_cells() {
        let size = TermSize::new(20, 5);
        let mut term = Term::new(Config::default(), &size, VoidListener);
        {
            let grid = term.grid_mut();
            for (i, text) in ["htop redraw", "cpu 42%", "mem 13%"].iter().enumerate() {
                for (j, c) in text.chars().enumerate() {
                    grid[Line(i as i32)][Column(j)].set_c(c);
                }
            }
        }
        term.selection = Some(Selection::new(
            SelectionType::Simple,
            Point { line: Line(1), column: Column(0) },
            Side::Left,
        ));
        if let Some(s) = term.selection.as_mut() {
            s.update(Point { line: Line(1), column: Column(6) }, Side::Right);
        }
        // An identical redraw of the selected cells keeps both the selection and its text.
        {
            let grid = term.grid_mut();
            for (j, c) in "cpu 42%".chars().enumerate() {
                grid[Line(1)][Column(j)].set_c(c);
            }
        }
        assert_eq!(term.selection_to_string().as_deref(), Some("cpu 42%"));
        assert_eq!(
            term.selection.as_ref().and_then(|s| s.to_range(&term)),
            Some(SelectionRange {
                start: Point { line: Line(1), column: Column(0) },
                end: Point { line: Line(1), column: Column(6) },
                is_block: false,
            })
        );

        // Even a redraw that changes the selected values keeps the selection on the same
        // coordinates; the extracted text tracks the new content, the range does not move.
        {
            let grid = term.grid_mut();
            for (j, c) in "cpu 99%".chars().enumerate() {
                grid[Line(1)][Column(j)].set_c(c);
            }
            grid[Line(4)][Column(0)].set_c('x');
        }
        assert_eq!(term.selection_to_string().as_deref(), Some("cpu 99%"));
        assert_eq!(
            term.selection.as_ref().and_then(|s| s.to_range(&term)),
            Some(SelectionRange {
                start: Point { line: Line(1), column: Column(0) },
                end: Point { line: Line(1), column: Column(6) },
                is_block: false,
            })
        );
    }

    /// The intentional clears must stay intentional: swapping to the alternate screen, clearing
    /// the whole screen, erasing the selected line, a full reset, and a column-changing resize
    /// all drop the selection — while clears that miss the selection keep it.
    #[test]
    fn selection_clears_only_on_intentional_operations() {
        let select = |term: &mut Term<VoidListener>, line: i32| {
            term.selection = Some(Selection::new(
                SelectionType::Simple,
                Point { line: Line(line), column: Column(0) },
                Side::Left,
            ));
            if let Some(s) = term.selection.as_mut() {
                s.update(Point { line: Line(line), column: Column(3) }, Side::Right);
            }
        };

        // Alt-screen swap clears.
        let size = TermSize::new(20, 5);
        let mut term = Term::new(Config::default(), &size, VoidListener);
        select(&mut term, 1);
        term.swap_alt();
        assert!(term.selection.is_none());

        // Erasing the whole screen clears; erasing above a selection below the cursor keeps it.
        select(&mut term, 3);
        term.clear_screen(ansi::ClearMode::All);
        assert!(term.selection.is_none());
        select(&mut term, 3);
        term.clear_screen(ansi::ClearMode::Above);
        assert!(term.selection.is_some());

        // Erasing the cursor's line clears only a selection on that line.
        term.clear_line(ansi::LineClearMode::All);
        assert!(term.selection.is_some(), "EL on line 0 must keep a line-3 selection");
        select(&mut term, 0);
        term.clear_line(ansi::LineClearMode::All);
        assert!(term.selection.is_none());

        // A full reset clears.
        select(&mut term, 2);
        term.reset_state();
        assert!(term.selection.is_none());

        // A column-changing resize clears; a rows-only resize keeps (rotates) the selection.
        select(&mut term, 2);
        term.resize(TermSize::new(10, 5));
        assert!(term.selection.is_none());
        select(&mut term, 2);
        term.resize(TermSize::new(10, 7));
        assert!(term.selection.is_some());
    }

    /// Content scrolling rotates the selection with the text instead of clearing it: the
    /// selected text stays selected as lines move up, including when it recedes into scrollback.
    #[test]
    fn selection_rotates_with_content_scroll() {
        let size = TermSize::new(20, 5);
        let mut term = Term::new(Config::default(), &size, VoidListener);
        let mut parser: ansi::Processor = ansi::Processor::new();
        parser.advance(&mut term, b"alpha\r\nbravo\r\ncharlie\r\ndelta\r\necho");

        term.selection = Some(Selection::new(
            SelectionType::Simple,
            Point { line: Line(2), column: Column(0) },
            Side::Left,
        ));
        if let Some(s) = term.selection.as_mut() {
            s.update(Point { line: Line(3), column: Column(4) }, Side::Right);
        }
        let selected = term.selection_to_string();
        assert_eq!(selected.as_deref(), Some("charlie\ndelta"));

        // Newline at the bottom scrolls the grid up by one; the selection must follow the text.
        term.newline();
        assert_eq!(term.selection_to_string(), selected);
        assert_eq!(
            term.selection.as_ref().and_then(|s| s.to_range(&term)),
            Some(SelectionRange {
                start: Point { line: Line(1), column: Column(0) },
                end: Point { line: Line(2), column: Column(4) },
                is_block: false,
            })
        );

        // Keep scrolling: the selected text recedes into scrollback but stays selected.
        for _ in 0..3 {
            term.newline();
            assert_eq!(term.selection_to_string(), selected);
        }
        assert!(term.selection.is_some());
    }

    /// Display-offset scrolling is a pure viewport change: it must not move or clear a
    /// selection anchored in grid coordinates.
    #[test]
    fn selection_ignores_display_offset_scroll() {
        let size = TermSize::new(20, 5);
        let mut term = Term::new(Config::default(), &size, VoidListener);
        let mut parser: ansi::Processor = ansi::Processor::new();
        parser.advance(&mut term, b"alpha\r\nbravo\r\ncharlie\r\ndelta\r\necho");
        for _ in 0..10 {
            term.newline();
        }

        term.selection = Some(Selection::new(
            SelectionType::Simple,
            Point { line: Line(1), column: Column(0) },
            Side::Left,
        ));
        if let Some(s) = term.selection.as_mut() {
            s.update(Point { line: Line(1), column: Column(5) }, Side::Right);
        }
        let before = term.selection.as_ref().and_then(|s| s.to_range(&term));

        term.scroll_display(Scroll::PageUp);
        assert_eq!(term.grid.display_offset(), 5);
        assert_eq!(term.selection.as_ref().and_then(|s| s.to_range(&term)), before);

        term.scroll_display(Scroll::Delta(2));
        assert_eq!(term.grid.display_offset(), 7);
        assert_eq!(term.selection.as_ref().and_then(|s| s.to_range(&term)), before);
        assert!(term.selection.is_some());
    }

    /// Check that the grid can be serialized back and forth losslessly.
    ///
    /// This test is in the term module as opposed to the grid since we want to
    /// test this property with a T=Cell.
    #[test]
    #[cfg(feature = "serde")]
    fn grid_serde() {
        use crate::terminal::term::cell::SerializedCell;

        let styles = StyleTable::default();
        let grid = Grid::<Cell>::new(24, 80, 0)
            .map(|row, cell| SerializedCell::new(cell, &styles, row.extras()));
        let serialized = serde_json::to_string(&grid).expect("ser");
        let deserialized = serde_json::from_str::<Grid<SerializedCell>>(&serialized).expect("de");

        assert_eq!(deserialized, grid);
    }

    #[test]
    fn input_line_drawing_character() {
        let size = TermSize::new(7, 17);
        let mut term = Term::new(Config::default(), &size, VoidListener);
        let cursor = Point::new(Line(0), Column(0));
        term.configure_charset(CharsetIndex::G0, StandardCharset::SpecialCharacterAndLineDrawing);
        term.input('a');

        assert_eq!(term.grid()[cursor].c(), '▒');
    }

    #[test]
    fn clear_buffer_discards_full_history_and_old_viewport_without_pty_input() {
        let size = TermSize::new(20, 5);
        let listener = PtyWriteListener::default();
        let writes = listener.0.clone();
        let config = Config::default();
        let history_limit = config.scrolling_history;
        let mut term = Term::new(config, &size, listener);
        let mut parser: ansi::Processor = ansi::Processor::new();
        for _ in 0..history_limit + size.screen_lines() {
            parser.advance(&mut term, b"old output\r\n");
        }
        parser.advance(&mut term, b"$ input");
        assert_eq!(term.history_size(), history_limit);
        term.scroll_display(Scroll::Top);
        term.selection = Some(Selection::new(
            SelectionType::Simple,
            Point::new(Line(-1), Column(0)),
            Side::Left,
        ));
        term.reset_damage();

        term.clear_buffer();

        assert_eq!(term.history_size(), 0);
        assert_eq!(term.grid.display_offset(), 0);
        assert_eq!(term.grid.cursor.point, Point::new(Line(0), Column(7)));
        assert_eq!(term.viewport_line_text(0), "$ input");
        for line in 1..size.screen_lines() {
            assert_eq!(term.viewport_line_text(line as i32), "");
        }
        assert!(term.selection.is_none());
        assert!(matches!(term.damage(), TermDamage::Full));
        assert!(writes.lock().unwrap().is_empty());

        // Repeating the shortcut is harmless; subsequent shell output continues at the prompt.
        term.clear_buffer();
        parser.advance(&mut term, b"!\r\nnew output\r\n$ ");
        term.scroll_display(Scroll::Top);
        assert_eq!(term.history_size(), 0);
        assert_eq!(term.grid.display_offset(), 0);
        assert_eq!(term.viewport_line_text(0), "$ input!");
        assert_eq!(term.viewport_line_text(1), "new output");
        assert!(!term.visible_text().contains("old output"));
        assert!(writes.lock().unwrap().is_empty());
    }

    #[test]
    fn clear_buffer_keeps_wrapped_input_and_cursor_state() {
        let size = TermSize::new(5, 6);
        let mut term = Term::new(Config::default(), &size, VoidListener);
        let mut parser: ansi::Processor = ansi::Processor::new();
        parser.advance(&mut term, b"old\r\n$ abcdefghijk\r\nstale\x1b[3;3H");
        term.clear_buffer();

        assert_eq!(term.history_size(), 0);
        assert_eq!(term.grid.cursor.point, Point::new(Line(1), Column(2)));
        assert_eq!(term.viewport_line_text(0), "$ abc");
        assert_eq!(term.viewport_line_text(1), "defgh");
        assert_eq!(term.viewport_line_text(2), "ijk");
        for line in 3..6 {
            assert_eq!(term.viewport_line_text(line), "");
        }
        assert!(term.grid[Line(0)][Column(4)].layout().contains(Flags::WRAPLINE));
        assert!(term.grid[Line(1)][Column(4)].layout().contains(Flags::WRAPLINE));
    }

    #[test]
    fn clear_buffer_handles_empty_single_row_and_alternate_screens() {
        for lines in [1, 5] {
            let size = TermSize::new(5, lines);
            let mut term = Term::new(Config::default(), &size, VoidListener);
            let mut parser: ansi::Processor = ansi::Processor::new();
            term.clear_buffer();
            assert_eq!(term.history_size(), 0);
            assert_eq!(term.grid.cursor.point, Point::new(Line(0), Column(0)));

            parser.advance(&mut term, b"\x1b[?1049h$ abc");
            assert!(term.grid.cursor.input_needs_wrap);
            term.clear_buffer();
            assert!(term.mode.contains(TermMode::ALT_SCREEN));
            assert!(term.grid.cursor.input_needs_wrap);
            assert_eq!(term.viewport_line_text(0), "$ abc");
            assert_eq!(term.grid.cursor.point, Point::new(Line(0), Column(4)));
        }
    }

    #[test]
    fn clear_buffer_notifies_the_media_scene() {
        let (mut term, events) = scene_term(3);
        term.clear_buffer();
        assert_eq!(*events.lock().unwrap(), ["clear"]);
    }

    #[test]
    fn clearing_viewport_keeps_history_position() {
        let size = TermSize::new(10, 20);
        let mut term = Term::new(Config::default(), &size, VoidListener);

        // Create 10 lines of scrollback.
        for _ in 0..29 {
            term.newline();
        }

        // Change the display area.
        term.scroll_display(Scroll::Top);

        assert_eq!(term.grid.display_offset(), 10);

        // Clear the viewport.
        term.clear_screen(ansi::ClearMode::All);

        assert_eq!(term.grid.display_offset(), 10);
    }

    #[test]
    fn clearing_scrollback_resets_display_offset() {
        let size = TermSize::new(10, 20);
        let mut term = Term::new(Config::default(), &size, VoidListener);

        // Create 10 lines of scrollback.
        for _ in 0..29 {
            term.newline();
        }

        // Change the display area.
        term.scroll_display(Scroll::Top);

        assert_eq!(term.grid.display_offset(), 10);

        // Clear the scrollback buffer.
        term.clear_screen(ansi::ClearMode::Saved);

        assert_eq!(term.grid.display_offset(), 0);
    }

    #[test]
    fn clear_saved_lines() {
        let size = TermSize::new(7, 17);
        let mut term = Term::new(Config::default(), &size, VoidListener);

        // Add one line of scrollback.
        term.grid.scroll_up(&(Line(0)..Line(1)), 1);

        // Clear the history.
        term.clear_screen(ansi::ClearMode::Saved);

        // Make sure that scrolling does not change the grid.
        let mut scrolled_grid = term.grid.clone();
        scrolled_grid.scroll_display(Scroll::Top);

        // Truncate grids for comparison.
        scrolled_grid.truncate();
        term.grid.truncate();

        assert_eq!(term.grid, scrolled_grid);
    }

    #[test]
    fn grow_lines_updates_active_cursor_pos() {
        let mut size = TermSize::new(100, 10);
        let mut term = Term::new(Config::default(), &size, VoidListener);

        // Create 10 lines of scrollback.
        for _ in 0..19 {
            term.newline();
        }
        assert_eq!(term.history_size(), 10);
        assert_eq!(term.grid.cursor.point, Point::new(Line(9), Column(0)));

        // Increase visible lines.
        size.screen_lines = 30;
        term.resize(size);

        assert_eq!(term.history_size(), 0);
        assert_eq!(term.grid.cursor.point, Point::new(Line(19), Column(0)));
    }

    #[test]
    fn grow_lines_updates_inactive_cursor_pos() {
        let mut size = TermSize::new(100, 10);
        let mut term = Term::new(Config::default(), &size, VoidListener);

        // Create 10 lines of scrollback.
        for _ in 0..19 {
            term.newline();
        }
        assert_eq!(term.history_size(), 10);
        assert_eq!(term.grid.cursor.point, Point::new(Line(9), Column(0)));

        // Enter alt screen.
        term.set_private_mode(NamedPrivateMode::SwapScreenAndSetRestoreCursor.into());

        // Increase visible lines.
        size.screen_lines = 30;
        term.resize(size);

        // Leave alt screen.
        term.unset_private_mode(NamedPrivateMode::SwapScreenAndSetRestoreCursor.into());

        assert_eq!(term.history_size(), 0);
        assert_eq!(term.grid.cursor.point, Point::new(Line(19), Column(0)));
    }

    #[test]
    fn decset_1016_toggles_sgr_pixel_mouse_mode() {
        let size = TermSize::new(80, 24);
        let mut term = Term::new(Config::default(), &size, VoidListener);

        term.set_private_mode(PrivateMode::Unknown(1016));
        assert!(term.mode().contains(TermMode::SGR_PIXEL_MOUSE));

        term.unset_private_mode(PrivateMode::Unknown(1016));
        assert!(!term.mode().contains(TermMode::SGR_PIXEL_MOUSE));
    }

    #[test]
    fn client_reset_restores_primary_input_modes_and_preserves_scrollback() {
        let size = TermSize::new(20, 5);
        let config = Config { kitty_keyboard: true, ..Config::default() };
        let mut term = Term::new(config, &size, VoidListener);
        for _ in 0..12 {
            term.newline();
        }
        let history_size = term.history_size();
        assert!(history_size > 0);

        term.set_private_mode(NamedPrivateMode::SwapScreenAndSetRestoreCursor.into());
        term.set_private_mode(NamedPrivateMode::ReportAllMouseMotion.into());
        term.set_private_mode(NamedPrivateMode::SgrMouse.into());
        term.set_private_mode(NamedPrivateMode::ReportFocusInOut.into());
        term.set_private_mode(NamedPrivateMode::BracketedPaste.into());
        term.set_private_mode(PrivateMode::Unknown(1016));
        term.push_keyboard_mode(KeyboardModes::DISAMBIGUATE_ESC_CODES);

        assert!(term.mode().contains(TermMode::ALT_SCREEN));
        assert!(term.mode().intersects(TermMode::MOUSE_MODE));
        assert!(term.mode().contains(TermMode::DISAMBIGUATE_ESC_CODES));

        term.reset_client_state();

        assert_eq!(*term.mode(), TermMode::default());
        assert_eq!(term.history_size(), history_size);
        assert!(term.keyboard_mode_stack.is_empty());
        assert!(term.inactive_keyboard_mode_stack.is_empty());
    }

    #[test]
    fn resize_tracking_follows_height_growth_and_shrinkage() {
        let mut size = TermSize::new(100, 10);
        let mut term = Term::new(Config::default(), &size, VoidListener);
        for _ in 0..19 {
            term.newline();
        }

        let mut positions = [
            Some(ResizePoint { point: Point::new(Line(-1), Column(0)), alternate: false }),
            Some(ResizePoint { point: Point::new(Line(5), Column(0)), alternate: false }),
        ];
        size.screen_lines = 30;
        term.resize_with_tracking(size, &mut positions);
        assert_eq!(
            positions,
            [
                Some(ResizePoint { point: Point::new(Line(9), Column(0)), alternate: false }),
                Some(ResizePoint { point: Point::new(Line(15), Column(0)), alternate: false }),
            ]
        );

        term.resize_with_tracking(TermSize::new(100, 5), &mut positions);
        assert_eq!(
            positions,
            [
                Some(ResizePoint { point: Point::new(Line(-6), Column(0)), alternate: false }),
                Some(ResizePoint { point: Point::new(Line(0), Column(0)), alternate: false }),
            ]
        );
    }

    #[test]
    fn resize_tracking_discards_rows_removed_from_bottom() {
        let mut term = Term::new(Config::default(), &TermSize::new(10, 10), VoidListener);
        let mut positions =
            [Some(ResizePoint { point: Point::new(Line(8), Column(0)), alternate: false })];

        term.resize_with_tracking(TermSize::new(10, 5), &mut positions);
        assert_eq!(positions, [None]);
    }

    #[test]
    fn resize_tracking_follows_width_reflow_in_both_directions() {
        let mut growing = mock_term("12\n3");
        let mut growing_position =
            [Some(ResizePoint { point: Point::new(Line(1), Column(0)), alternate: false })];
        growing.resize_with_tracking(TermSize::new(3, 2), &mut growing_position);
        assert_eq!(
            growing_position,
            [Some(ResizePoint { point: Point::new(Line(0), Column(2)), alternate: false })]
        );

        let mut shrinking = mock_term("12345");
        let mut shrinking_position =
            [Some(ResizePoint { point: Point::new(Line(0), Column(4)), alternate: false })];
        shrinking.resize_with_tracking(TermSize::new(2, 1), &mut shrinking_position);
        assert_eq!(
            shrinking_position,
            [Some(ResizePoint { point: Point::new(Line(0), Column(0)), alternate: false })]
        );
    }

    #[test]
    fn resize_tracking_preserves_primary_and_alternate_screen_identity() {
        let mut term = Term::new(Config::default(), &TermSize::new(10, 10), VoidListener);
        term.grid.cursor.point.line = Line(9);
        term.swap_alt();
        let mut positions = [
            Some(ResizePoint { point: Point::new(Line(5), Column(0)), alternate: false }),
            Some(ResizePoint { point: Point::new(Line(5), Column(0)), alternate: true }),
        ];

        term.resize_with_tracking(TermSize::new(10, 5), &mut positions);
        assert_eq!(
            positions,
            [
                Some(ResizePoint { point: Point::new(Line(0), Column(0)), alternate: false }),
                Some(ResizePoint { point: Point::new(Line(0), Column(0)), alternate: true }),
            ]
        );
    }

    #[test]
    fn shrink_lines_updates_active_cursor_pos() {
        let mut size = TermSize::new(100, 10);
        let mut term = Term::new(Config::default(), &size, VoidListener);

        // Create 10 lines of scrollback.
        for _ in 0..19 {
            term.newline();
        }
        assert_eq!(term.history_size(), 10);
        assert_eq!(term.grid.cursor.point, Point::new(Line(9), Column(0)));

        // Increase visible lines.
        size.screen_lines = 5;
        term.resize(size);

        assert_eq!(term.history_size(), 15);
        assert_eq!(term.grid.cursor.point, Point::new(Line(4), Column(0)));
    }

    #[test]
    fn shrink_lines_updates_inactive_cursor_pos() {
        let mut size = TermSize::new(100, 10);
        let mut term = Term::new(Config::default(), &size, VoidListener);

        // Create 10 lines of scrollback.
        for _ in 0..19 {
            term.newline();
        }
        assert_eq!(term.history_size(), 10);
        assert_eq!(term.grid.cursor.point, Point::new(Line(9), Column(0)));

        // Enter alt screen.
        term.set_private_mode(NamedPrivateMode::SwapScreenAndSetRestoreCursor.into());

        // Increase visible lines.
        size.screen_lines = 5;
        term.resize(size);

        // Leave alt screen.
        term.unset_private_mode(NamedPrivateMode::SwapScreenAndSetRestoreCursor.into());

        assert_eq!(term.history_size(), 15);
        assert_eq!(term.grid.cursor.point, Point::new(Line(4), Column(0)));
    }

    #[test]
    fn damage_public_usage() {
        let size = TermSize::new(10, 10);
        let mut term = Term::new(Config::default(), &size, VoidListener);
        // Reset terminal for partial damage tests since it's initialized as fully damaged.
        term.reset_damage();

        // Test that we damage input form [`Term::input`].

        let left = term.grid.cursor.point.column.0;
        term.input('d');
        term.input('a');
        term.input('m');
        term.input('a');
        term.input('g');
        term.input('e');
        let right = term.grid.cursor.point.column.0;

        let mut damaged_lines = match term.damage() {
            TermDamage::Full => panic!("Expected partial damage, however got Full"),
            TermDamage::Partial(damaged_lines) => damaged_lines,
        };
        assert_eq!(damaged_lines.next(), Some(LineDamageBounds { line: 0, left, right }));
        assert_eq!(damaged_lines.next(), None);
        term.reset_damage();

        // Create scrollback.
        for _ in 0..20 {
            term.newline();
        }

        match term.damage() {
            TermDamage::Full => (),
            TermDamage::Partial(_) => panic!("Expected Full damage, however got Partial "),
        };
        term.reset_damage();

        term.scroll_display(Scroll::Delta(10));
        term.reset_damage();

        // No damage when scrolled into viewport.
        for idx in 0..term.columns() {
            term.goto(idx as i32, idx);
        }
        let mut damaged_lines = match term.damage() {
            TermDamage::Full => panic!("Expected partial damage, however got Full"),
            TermDamage::Partial(damaged_lines) => damaged_lines,
        };
        assert_eq!(damaged_lines.next(), None);

        // Scroll back into the viewport, so we have 2 visible lines which terminal can write
        // to.
        term.scroll_display(Scroll::Delta(-2));
        term.reset_damage();

        term.goto(0, 0);
        term.goto(1, 0);
        term.goto(2, 0);
        let display_offset = term.grid().display_offset();
        let mut damaged_lines = match term.damage() {
            TermDamage::Full => panic!("Expected partial damage, however got Full"),
            TermDamage::Partial(damaged_lines) => damaged_lines,
        };
        assert_eq!(
            damaged_lines.next(),
            Some(LineDamageBounds { line: display_offset, left: 0, right: 0 })
        );
        assert_eq!(
            damaged_lines.next(),
            Some(LineDamageBounds { line: display_offset + 1, left: 0, right: 0 })
        );
        assert_eq!(damaged_lines.next(), None);
    }

    #[test]
    fn damage_cursor_movements() {
        let size = TermSize::new(10, 10);
        let mut term = Term::new(Config::default(), &size, VoidListener);
        let num_cols = term.columns();
        // Reset terminal for partial damage tests since it's initialized as fully damaged.
        term.reset_damage();

        term.goto(1, 1);

        // NOTE While we can use `[Term::damage]` to access terminal damage information, in the
        // following tests we will be accessing `term.damage.lines` directly to avoid adding extra
        // damage information (like the cursor), which we're not testing.

        assert_eq!(term.damage.lines[0], LineDamageBounds { line: 0, left: 0, right: 0 });
        assert_eq!(term.damage.lines[1], LineDamageBounds { line: 1, left: 1, right: 1 });
        term.damage.reset(num_cols);

        term.move_forward(3);
        assert_eq!(term.damage.lines[1], LineDamageBounds { line: 1, left: 1, right: 4 });
        term.damage.reset(num_cols);

        term.move_backward(8);
        assert_eq!(term.damage.lines[1], LineDamageBounds { line: 1, left: 0, right: 4 });
        term.goto(5, 5);
        term.damage.reset(num_cols);

        term.backspace();
        term.backspace();
        assert_eq!(term.damage.lines[5], LineDamageBounds { line: 5, left: 3, right: 5 });
        term.damage.reset(num_cols);

        term.move_up(1);
        assert_eq!(term.damage.lines[5], LineDamageBounds { line: 5, left: 3, right: 3 });
        assert_eq!(term.damage.lines[4], LineDamageBounds { line: 4, left: 3, right: 3 });
        term.damage.reset(num_cols);

        term.move_down(1);
        term.move_down(1);
        assert_eq!(term.damage.lines[4], LineDamageBounds { line: 4, left: 3, right: 3 });
        assert_eq!(term.damage.lines[5], LineDamageBounds { line: 5, left: 3, right: 3 });
        assert_eq!(term.damage.lines[6], LineDamageBounds { line: 6, left: 3, right: 3 });
        term.damage.reset(num_cols);

        term.wrapline();
        assert_eq!(term.damage.lines[6], LineDamageBounds { line: 6, left: 3, right: 3 });
        assert_eq!(term.damage.lines[7], LineDamageBounds { line: 7, left: 0, right: 0 });
        term.move_forward(3);
        term.move_up(1);
        term.damage.reset(num_cols);

        term.linefeed();
        assert_eq!(term.damage.lines[6], LineDamageBounds { line: 6, left: 3, right: 3 });
        assert_eq!(term.damage.lines[7], LineDamageBounds { line: 7, left: 3, right: 3 });
        term.damage.reset(num_cols);

        term.carriage_return();
        assert_eq!(term.damage.lines[7], LineDamageBounds { line: 7, left: 0, right: 3 });
        term.damage.reset(num_cols);

        term.erase_chars(5);
        assert_eq!(term.damage.lines[7], LineDamageBounds { line: 7, left: 0, right: 5 });
        term.damage.reset(num_cols);

        term.delete_chars(3);
        let right = term.columns() - 1;
        assert_eq!(term.damage.lines[7], LineDamageBounds { line: 7, left: 0, right });
        term.move_forward(term.columns());
        term.damage.reset(num_cols);

        term.move_backward_tabs(1);
        assert_eq!(term.damage.lines[7], LineDamageBounds { line: 7, left: 8, right });
        term.save_cursor_position();
        term.goto(1, 1);
        term.damage.reset(num_cols);

        term.restore_cursor_position();
        assert_eq!(term.damage.lines[1], LineDamageBounds { line: 1, left: 1, right: 1 });
        assert_eq!(term.damage.lines[7], LineDamageBounds { line: 7, left: 8, right: 8 });
        term.damage.reset(num_cols);

        term.clear_line(ansi::LineClearMode::All);
        assert_eq!(term.damage.lines[7], LineDamageBounds { line: 7, left: 0, right });
        term.damage.reset(num_cols);

        term.clear_line(ansi::LineClearMode::Left);
        assert_eq!(term.damage.lines[7], LineDamageBounds { line: 7, left: 0, right: 8 });
        term.damage.reset(num_cols);

        term.clear_line(ansi::LineClearMode::Right);
        assert_eq!(term.damage.lines[7], LineDamageBounds { line: 7, left: 8, right });
        term.damage.reset(num_cols);

        term.reverse_index();
        assert_eq!(term.damage.lines[7], LineDamageBounds { line: 7, left: 8, right: 8 });
        assert_eq!(term.damage.lines[6], LineDamageBounds { line: 6, left: 8, right: 8 });
    }

    #[test]
    fn full_damage() {
        let size = TermSize::new(100, 10);
        let mut term = Term::new(Config::default(), &size, VoidListener);

        assert!(term.damage.full);
        for _ in 0..20 {
            term.newline();
        }
        term.reset_damage();

        term.clear_screen(ansi::ClearMode::Above);
        assert!(term.damage.full);
        term.reset_damage();

        term.scroll_display(Scroll::Top);
        assert!(term.damage.full);
        term.reset_damage();

        // Sequential call to scroll display without doing anything shouldn't damage.
        term.scroll_display(Scroll::Top);
        assert!(!term.damage.full);
        term.reset_damage();

        term.set_options(Config::default());
        assert!(term.damage.full);
        term.reset_damage();

        term.scroll_down_relative(Line(5), 2);
        assert!(term.damage.full);
        term.reset_damage();

        term.scroll_up_relative(Line(3), 2);
        assert!(term.damage.full);
        term.reset_damage();

        term.deccolm();
        assert!(term.damage.full);
        term.reset_damage();

        term.decaln();
        assert!(term.damage.full);
        term.reset_damage();

        term.set_mode(NamedMode::Insert.into());
        // Just setting `Insert` mode shouldn't mark terminal as damaged.
        assert!(!term.damage.full);
        term.reset_damage();

        let color_index = 257;
        term.set_color(color_index, Rgb::default());
        assert!(term.damage.full);
        term.reset_damage();

        // Setting the same color once again shouldn't trigger full damage.
        term.set_color(color_index, Rgb::default());
        assert!(!term.damage.full);

        term.reset_color(color_index);
        assert!(term.damage.full);
        term.reset_damage();

        // We shouldn't trigger fully damage when cursor gets update.
        term.set_color(NamedColor::Cursor as usize, Rgb::default());
        assert!(!term.damage.full);

        // However requesting terminal damage should mark terminal as fully damaged in `Insert`
        // mode.
        let _ = term.damage();
        assert!(term.damage.full);
        term.reset_damage();

        term.unset_mode(NamedMode::Insert.into());
        assert!(term.damage.full);
        term.reset_damage();

        // Keep this as a last check, so we don't have to deal with restoring from alt-screen.
        term.swap_alt();
        assert!(term.damage.full);
        term.reset_damage();

        let size = TermSize::new(10, 10);
        term.resize(size);
        assert!(term.damage.full);
    }

    #[derive(Clone, Default)]
    struct DirectoryListener(Arc<Mutex<Vec<String>>>);

    impl EventListener for DirectoryListener {
        fn send_event(&self, event: Event) {
            let Event::WorkingDirectory { path: directory, .. } = event else { return };
            self.0.lock().unwrap().push(directory);
        }
    }

    fn directory_report(host: &str, path: &str) -> OscWorkingDirectory {
        OscWorkingDirectory { host: host.to_owned(), path: path.to_owned() }
    }

    #[test]
    fn osc7_working_directory() {
        let size = TermSize::new(7, 17);
        let listener = DirectoryListener::default();
        let directories = listener.0.clone();
        let mut term = Term::new(Config::default(), &size, listener);

        // Any local host form is accepted.
        term.working_directory_report(directory_report("", "/tmp"));
        term.working_directory_report(directory_report("LoCaLhOsT", "/var"));
        assert_eq!(term.working_directory(), Some("/var"));
        term.working_directory_report(directory_report("LoCaLhOsT", "/var"));
        term.working_directory_report(directory_report("remote.example", "/remote"));

        assert_eq!(term.working_directory(), None);
        assert_eq!(term.reported_directory(), Some(("remote.example", "/remote")));
        assert_eq!(*directories.lock().unwrap(), ["/tmp", "/var", "/remote"]);

        // The report is forgotten when the terminal state is reset.
        term.reset_state();
        assert_eq!(term.working_directory(), None);
    }

    #[test]
    fn osc22_mouse_cursor_icon() {
        let size = TermSize::new(7, 17);
        let mut term = Term::new(Config::default(), &size, VoidListener);
        let mut parser: ansi::Processor = ansi::Processor::new();

        assert_eq!(term.mouse_cursor_icon(), None);

        parser.advance(&mut term, b"\x1b]22;progress\x07");
        assert_eq!(term.mouse_cursor_icon(), Some(CursorIcon::Progress));

        parser.advance(&mut term, b"\x1b]22;text\x07");
        assert_eq!(term.mouse_cursor_icon(), Some(CursorIcon::Text));

        // The requested shape is forgotten when the terminal state is reset.
        term.reset_state();
        assert_eq!(term.mouse_cursor_icon(), None);
    }

    #[test]
    fn window_title() {
        let size = TermSize::new(7, 17);
        let mut term = Term::new(Config::default(), &size, VoidListener);

        // Title None by default.
        assert_eq!(term.title, None);

        // Title can be set.
        term.set_title(Some("Test".into()));
        assert_eq!(term.title, Some("Test".into()));

        // Title can be pushed onto stack.
        term.push_title();
        term.set_title(Some("Next".into()));
        assert_eq!(term.title, Some("Next".into()));
        assert_eq!(term.title_stack.first().unwrap(), &Some("Test".into()));

        // Title can be popped from stack and set as the window title.
        term.pop_title();
        assert_eq!(term.title, Some("Test".into()));
        assert!(term.title_stack.is_empty());

        // Title stack doesn't grow infinitely.
        for _ in 0..4097 {
            term.push_title();
        }
        assert_eq!(term.title_stack.len(), 4096);

        // Title and title stack reset when terminal state is reset.
        term.push_title();
        term.reset_state();
        assert_eq!(term.title, None);
        assert!(term.title_stack.is_empty());

        // Title stack pops back to default.
        term.title = None;
        term.push_title();
        term.set_title(Some("Test".into()));
        term.pop_title();
        assert_eq!(term.title, None);

        // Title can be reset to default.
        term.title = Some("Test".into());
        term.set_title(None);
        assert_eq!(term.title, None);
    }

    #[test]
    fn keyboard_mode_stack_bounded() {
        let size = TermSize::new(7, 17);
        let config = Config { kitty_keyboard: true, ..Config::default() };
        let mut term = Term::new(config, &size, VoidListener);

        // Keyboard mode stack doesn't grow infinitely and trims the correct stack.
        for _ in 0..KEYBOARD_MODE_STACK_MAX_DEPTH + 1 {
            term.push_keyboard_mode(KeyboardModes::DISAMBIGUATE_ESC_CODES);
        }
        assert_eq!(term.keyboard_mode_stack.len(), KEYBOARD_MODE_STACK_MAX_DEPTH);
        assert!(term.title_stack.is_empty());

        // Modes can still be popped after trimming.
        term.pop_keyboard_modes(u16::MAX);
        assert!(term.keyboard_mode_stack.is_empty());
    }

    #[derive(Clone, Default)]
    struct PtyWriteListener(Arc<Mutex<Vec<String>>>);

    impl EventListener for PtyWriteListener {
        fn send_event(&self, event: Event) {
            if let Event::PtyWrite(text) = event {
                self.0.lock().unwrap().push(text);
            }
        }
    }

    /// OSC 52 requests passed on: a store with its text, or a load.
    type ClipboardRequests = Vec<(super::super::osc52::Targets, Option<String>)>;

    /// Records the OSC 52 requests a terminal passes on.
    #[derive(Clone, Default)]
    struct ClipboardListener(Arc<Mutex<ClipboardRequests>>);

    impl EventListener for ClipboardListener {
        fn send_event(&self, event: Event) {
            match event {
                Event::ClipboardStore(ty, text) => self.0.lock().unwrap().push((ty, Some(text))),
                Event::ClipboardLoad(ty, _) => self.0.lock().unwrap().push((ty, None)),
                _ => (),
            }
        }
    }

    /// Only a denied direction stops at the terminal; asking is the window's business, so an
    /// `ask` request is passed on exactly like an allowed one.
    #[test]
    fn osc52_passes_on_every_direction_that_is_not_denied() {
        use ClipboardAccess::{Allow, Ask, Deny};

        for read in [Deny, Ask, Allow] {
            for write in [Deny, Ask, Allow] {
                let size = TermSize::new(25, 80);
                let listener = ClipboardListener::default();
                let requests = listener.0.clone();
                let config = Config { osc52: Osc52 { read, write }, ..Config::default() };
                let mut term = Term::new(config, &size, listener);
                let mut parser: ansi::Processor = ansi::Processor::new();

                parser.advance(&mut term, b"\x1b]52;c;aMOpbGxvIPCfpoA=\x1b\\");
                parser.advance(&mut term, b"\x1b]52;p;?\x1b\\");

                let mut expected = Vec::new();
                if write != Deny {
                    expected.push((
                        super::super::osc52::Targets::parse(b"c").unwrap(),
                        Some("héllo 🦀".to_owned()),
                    ));
                }
                if read != Deny {
                    expected.push((super::super::osc52::Targets::parse(b"p").unwrap(), None));
                }
                assert_eq!(*requests.lock().unwrap(), expected, "read={read:?} write={write:?}");
            }
        }
    }

    #[test]
    fn osc52_selection_list_and_reply_survive_every_read_split() {
        use super::super::osc52::{Target, Targets};

        #[derive(Clone, Default)]
        struct Replies(Arc<Mutex<Vec<String>>>);

        impl EventListener for Replies {
            fn send_event(&self, event: Event) {
                match event {
                    Event::ClipboardStore(targets, text) => {
                        assert_eq!(
                            *targets.resolve(false),
                            [Target::Buffer(1), Target::Buffer(0), Target::Buffer(9)],
                        );
                        self.0.lock().unwrap().push(text);
                    },
                    Event::ClipboardLoad(targets, reply) => {
                        assert_eq!(targets, Targets::parse(b"q70").unwrap());
                        self.0.lock().unwrap().push(reply("héllo"));
                    },
                    _ => (),
                }
            }
        }

        let input = b"\x1b]52;qp7q;aMOpbGxv\x07\x1b]52;q70;?\x1b\\\x1b]52;q70;?\x07";
        for split in 0..=input.len() {
            let listener = Replies::default();
            let replies = listener.0.clone();
            let mut term = Term::new(Config::default(), &TermSize::new(12, 4), listener);
            let mut parser = ansi::Processor::new();
            term.advance(&mut parser, &input[..split]);
            term.advance(&mut parser, &input[split..]);
            assert_eq!(
                *replies.lock().unwrap(),
                ["héllo", "\x1b]52;q70;aMOpbGxv\x1b\\", "\x1b]52;q70;aMOpbGxv\x07"],
                "split={split}",
            );
        }
    }

    #[test]
    fn osc133_tracks_text_at_every_read_split() {
        use crate::osc_notification::ShellIntegrationMarker as Marker;

        let input = b"\x1b]133;A\x07$ \x1b]133;B\x1b\\run\r\n\x1b]133;C\x07body\x1b]133;D;7\x1b\\\r\n\x1b]133;A\x07$ ";
        for split in 0..=input.len() {
            let mut term = Term::new(Config::default(), &TermSize::new(12, 4), VoidListener);
            let mut parser = ansi::Processor::new();
            term.advance(&mut parser, &input[..split]);
            term.advance(&mut parser, &input[split..]);

            let zones = term.shell_zones().collect::<Vec<_>>();
            assert_eq!(zones.len(), 3, "split={split}");
            assert_eq!(zones[0].kind, Marker::PromptStart);
            assert_eq!(zones[0].start, (Point::new(Line(0), Column(0)), Side::Left));
            assert_eq!(zones[0].end, (Point::new(Line(0), Column(2)), Side::Left));
            assert_eq!(zones[1].kind, Marker::InputStart);
            assert_eq!(zones[2].kind, Marker::CommandOutputStart);
            assert_eq!(zones[2].start, (Point::new(Line(1), Column(0)), Side::Left));
            assert_eq!(zones[2].end, (Point::new(Line(1), Column(4)), Side::Left));
            assert_eq!(zones[2].exit_code, Some(7));
            assert!(term.select_shell_output(Point::new(Line(1), Column(2))));
            assert_eq!(term.selection_to_string().as_deref(), Some("body"));
        }
    }

    #[test]
    fn osc133_follows_scrollback_and_reflow() {
        let mut term = Term::new(Config::default(), &TermSize::new(12, 4), VoidListener);
        let mut parser = ansi::Processor::new();
        term.advance(
            &mut parser,
            b"\x1b]133;A\x07$ \x1b]133;B\x07run\r\n\x1b]133;C\x07abcdefghijkL\x1b]133;D;0\x07\r\n\x1b]133;A\x07$ \r\n\r\n\r\n\r\n",
        );

        let scroll = term.shell_prompt_scroll(Direction::Left).unwrap();
        term.scroll_display(scroll);
        let first_offset = term.grid.display_offset();
        let scroll = term.shell_prompt_scroll(Direction::Left).unwrap();
        term.scroll_display(scroll);
        assert!(term.grid.display_offset() > first_offset);
        let scroll = term.shell_prompt_scroll(Direction::Right).unwrap();
        term.scroll_display(scroll);
        assert_eq!(term.grid.display_offset(), first_offset);

        term.resize(TermSize::new(8, 4));
        term.scroll_display(Scroll::Top);
        let output = term.shell_zones().next_back().unwrap();
        assert!(term.select_shell_output(output.start.0));
        assert_eq!(term.selection_to_string().as_deref(), Some("abcdefghijkL"));

        term.advance(&mut parser, b"\x1b[3J");
        assert!(term.shell_zones().next().is_none());
    }

    #[test]
    fn osc52_asks_before_reading_and_allows_setting_by_default() {
        assert_eq!(
            Osc52::default(),
            Osc52 { read: ClipboardAccess::Ask, write: ClipboardAccess::Allow }
        );
    }

    #[test]
    fn tertiary_device_attributes_reply() {
        let size = TermSize::new(25, 80);
        let listener = PtyWriteListener::default();
        let replies = listener.0.clone();
        let mut term = Term::new(Config::default(), &size, listener);
        let mut parser: ansi::Processor = ansi::Processor::new();

        parser.advance(&mut term, b"\x1b[=c");

        assert_eq!(*replies.lock().unwrap(), vec!["\x1bP!|00000000\x1b\\".to_owned()]);
    }

    #[test]
    fn one_sgr_sequence_equals_one_sequence_per_attribute() {
        // Each case is a list of attribute groups; one sequence carries them all, the other
        // sends each group as its own sequence, which applies attributes one at a time.
        let cases: &[&[&str]] = &[
            &["1", "2", "3", "4:3", "31"],
            &["38:5:24", "48:2:125:136:147"],
            &["58;5;44", "2"],
            &["44", "0", "1"],
            &["1", "22", "39", "49"],
            &["7", "27", "48;5;200", "0"],
        ];
        let prefixes: &[&str] = &["", "\x1b[1;41m", "\x1b]8;id=x;https://example.invalid\x1b\\"];
        for prefix in prefixes {
            for groups in cases {
                let run = |input: String| {
                    let size = TermSize::new(20, 4);
                    let mut term = Term::new(Config::default(), &size, VoidListener);
                    let mut parser: ansi::Processor = ansi::Processor::new();
                    parser.advance(&mut term, format!("{prefix}{input}x\x1b[K").as_bytes());
                    let erase = term.grid.cursor.erase.style();
                    let written = term.grid[Line(0)][Column(0)].style();
                    let cleared = term.grid[Line(0)][Column(5)].style();
                    (
                        term.template_style().clone(),
                        term.styles.get(erase).clone(),
                        term.styles.get(written).clone(),
                        term.styles.get(cleared).clone(),
                    )
                };
                let together = run(format!("\x1b[{}m", groups.join(";")));
                let apart = run(groups.iter().map(|group| format!("\x1b[{group}m")).collect());
                assert_eq!(together, apart, "{prefix:?} {groups:?}");
            }
        }
    }

    #[test]
    fn terminal_version_and_color_scheme_reply_at_every_read_split() {
        let input = b"\x1b[>q\x1b[>0q\x1b[>1q\x1b[?996n\x1b[?2031$p\x1b[?2031h\x1b[?2031$p";
        for split in 0..=input.len() {
            let listener = PtyWriteListener::default();
            let replies = listener.0.clone();
            let mut term = Term::new(Config::default(), &TermSize::new(10, 4), listener);
            let mut parser: ansi::Processor = ansi::Processor::new();
            term.advance(&mut parser, &input[..split]);
            term.advance(&mut parser, &input[split..]);

            let version = concat!("\x1bP>|Vivido(", env!("CARGO_PKG_VERSION"), ")\x1b\\");
            assert_eq!(
                *replies.lock().unwrap(),
                [version, version, "\x1b[?997;1n", "\x1b[?2031;2$y", "\x1b[?2031;1$y"],
                "split={split}",
            );
            replies.lock().unwrap().clear();

            term.set_options(Config { color_scheme: ColorScheme::Light, ..Config::default() });
            term.advance(&mut parser, b"\x1b]11;#000000\x07\x1b[?996n\x1b[?2031l");
            term.set_options(Config::default());
            term.advance(&mut parser, b"\x1b[?996n");
            assert_eq!(*replies.lock().unwrap(), ["\x1b[?997;2n", "\x1b[?997;2n", "\x1b[?997;1n"]);
        }
    }

    #[test]
    fn reverse_video_exchanges_default_palette_slots_and_is_idempotent() {
        let listener = PtyWriteListener::default();
        let replies = listener.0.clone();
        let mut term = Term::new(Config::default(), &TermSize::new(10, 4), listener);
        let mut parser: ansi::Processor = ansi::Processor::new();

        term.advance(
            &mut parser,
            b"\x1b]10;#557799\x07\x1b[?5h\x1b[?5h\x1b]11;#998877\x07\x1b[?5$p",
        );
        assert_eq!(
            term.colors()[ansi::NamedColor::Foreground],
            Some(Rgb { r: 0x99, g: 0x88, b: 0x77 })
        );
        assert!(term.mode().contains(TermMode::REVERSE_VIDEO));
        term.advance(&mut parser, b"\x1b[?5l\x1b[?5$p\x1b[?5h\x1bc\x1b[?5$p");
        assert!(!term.mode().contains(TermMode::REVERSE_VIDEO));
        assert_eq!(*replies.lock().unwrap(), ["\x1b[?5;1$y", "\x1b[?5;2$y", "\x1b[?5;2$y"]);
    }

    #[test]
    fn text_blink_is_per_cell_and_reported_as_sgr() {
        let listener = PtyWriteListener::default();
        let replies = listener.0.clone();
        let mut term = Term::new(Config::default(), &TermSize::new(10, 4), listener);
        let mut parser: ansi::Processor = ansi::Processor::new();

        term.advance(
            &mut parser,
            b"\x1b[5ma\x1bP$qm\x1b\\\x1b[6mb\x1bP$qm\x1b\\\x1b[25mc\x1b[5m\x1b[md",
        );
        let flags = [Flags::BLINK_SLOW, Flags::BLINK_RAPID, Flags::empty(), Flags::empty()];
        for (column, expected) in flags.into_iter().enumerate() {
            assert_eq!(
                term.style(&term.grid[Line(0)][Column(column)]).attrs & Flags::BLINK,
                expected
            );
        }
        assert_eq!(*replies.lock().unwrap(), ["\x1bP1$r5m\x1b\\", "\x1bP1$r6m\x1b\\"]);
    }

    #[test]
    fn enquiry_replies_in_order_at_every_read_split() {
        let input = b"\x1b[5n\x05\x1b[6n";
        for split in 0..=input.len() {
            let config = Config { answerback: "Vivido".into(), ..Config::default() };
            let listener = PtyWriteListener::default();
            let replies = listener.0.clone();
            let mut term = Term::new(config, &TermSize::new(10, 4), listener);
            let mut parser: ansi::Processor = ansi::Processor::new();

            term.advance(&mut parser, &input[..split]);
            term.advance(&mut parser, &input[split..]);

            assert_eq!(*replies.lock().unwrap(), ["\x1b[0n", "Vivido", "\x1b[1;1R"]);
        }

        let listener = PtyWriteListener::default();
        let replies = listener.0.clone();
        let mut term = Term::new(Config::default(), &TermSize::new(10, 4), listener);
        term.advance(&mut ansi::Processor::new(), b"\x05");
        assert!(replies.lock().unwrap().is_empty());
    }

    #[test]
    fn single_shifts_consume_one_graphic_in_all_encodings_and_read_splits() {
        let input = b"\x1b*0\x1b+0\x1bN\x1b[31mqq\x1bOxq\x8eqq\xc2\x8fxq";
        for split in 0..=input.len() {
            let mut term = Term::new(Config::default(), &TermSize::new(10, 4), VoidListener);
            let mut parser: ansi::Processor = ansi::Processor::new();

            term.advance(&mut parser, &input[..split]);
            term.advance(&mut parser, &input[split..]);

            let text: String = term.grid[Line(0)][..Column(8)].iter().map(Cell::c).collect();
            assert_eq!(text, "─q│q─q│q", "split={split}");
        }
    }

    #[test]
    fn selective_erase_preserves_protected_cells_and_reports_the_current_attribute() {
        let input = b"\x1b[41ma\x1b[1\"q\x1b[0mB\xe7\x95\x8c\x1bP$q\"q\x1b\\\x1b[2\"qc\x1b[?2K\x1b[2;1Hde\x1b[?2J\x1bP$q\"q\x1b\\";
        for split in 0..=input.len() {
            let listener = PtyWriteListener::default();
            let replies = listener.0.clone();
            let mut term = Term::new(Config::default(), &TermSize::new(8, 4), listener);
            let mut parser: ansi::Processor = ansi::Processor::new();

            term.advance(&mut parser, &input[..split]);
            term.advance(&mut parser, &input[split..]);

            let text: String = term.grid[Line(0)].into_iter().map(Cell::c).collect();
            assert_eq!(text, " B界     ", "split={split}");
            assert!(term.grid[Line(0)][Column(3)].has_layout(Flags::WIDE_CHAR_SPACER));
            let erased_style = term.grid[Line(0)][Column(0)].style();
            assert_eq!(term.styles.get(erased_style).bg, Color::Named(ansi::NamedColor::Red));
            assert!(term.grid[Line(1)].into_iter().all(|cell| cell.c() == ' '));
            assert_eq!(*replies.lock().unwrap(), ["\x1bP1$r1\"q\x1b\\", "\x1bP1$r0\"q\x1b\\"]);
            assert_eq!(term.history_size(), 0);

            term.advance(&mut parser, b"\x1b[1;1H\x1b[2K");
            assert!(term.grid[Line(0)].into_iter().all(|cell| cell.c() == ' '));
        }
    }

    #[test]
    fn horizontal_margins_wrap_and_scroll_only_the_rectangle() {
        let input = b"L123R\r\nM456S\r\nN789T\x1b[?69h\x1b[2;4s\x1b[?6h\x1b[3;1Hab\xcc\x81cd\x1bP$qs\x1b\\\x1b[?69$p\x1b[6n";
        for split in 0..=input.len() {
            let listener = PtyWriteListener::default();
            let replies = listener.0.clone();
            let mut term = Term::new(Config::default(), &TermSize::new(5, 3), listener);
            let mut parser: ansi::Processor = ansi::Processor::new();

            term.advance(&mut parser, &input[..split]);
            term.advance(&mut parser, &input[split..]);

            let rows: Vec<String> =
                (0..3).map(|row| term.grid[Line(row)].into_iter().map(Cell::c).collect()).collect();
            assert_eq!(rows, ["L456R", "MabcS", "Nd  T"], "split={split}");
            let row = &term.grid[Line(1)];
            assert_eq!(row.zerowidth(&row[Column(2)]), Some(&['\u{301}'][..]));
            assert_eq!(term.history_size(), 0);
            assert_eq!(
                *replies.lock().unwrap(),
                ["\x1bP1$r2;4s\x1b\\", "\x1b[?69;1$y", "\x1b[3;2R"]
            );

            term.advance(&mut parser, b"\x1b[99;100s\x1b[1;1H\x1bM");
            let text: String = term.grid[Line(1)].into_iter().map(Cell::c).collect();
            assert_eq!(text, "M456S");
            term.advance(&mut parser, b"\x1b[?69l\x1b[2;5H\x1b[s\x1b[H\x1b[u");
            assert_eq!(term.grid.cursor.point, Point::new(Line(1), Column(4)));
        }
    }

    /// Feed `input` split at every position, each time to a new 8x4 terminal.
    ///
    /// `check` sees the terminal and its replies, with 10x20 pixel cells, once per split.
    fn at_every_split(input: &[u8], check: impl Fn(&Term<ReplyListener>, &[String])) {
        for split in 0..=input.len() {
            let listener = ReplyListener::default();
            let replies = listener.0.clone();
            let mut term = Term::new(Config::default(), &TermSize::new(8, 4), listener);
            let mut parser: ansi::Processor = ansi::Processor::new();
            term.advance(&mut parser, &input[..split]);
            term.advance(&mut parser, &input[split..]);
            let replies = replies.lock().unwrap().clone();
            check(&term, &replies);
        }
    }

    /// Resolves replies as a window would, keeping them in order.
    #[derive(Clone, Default)]
    struct ReplyListener(Arc<Mutex<Vec<String>>>);

    impl EventListener for ReplyListener {
        fn send_event(&self, event: Event) {
            let window = crate::terminal::event::WindowSize {
                num_lines: 4,
                num_cols: 8,
                cell_width: 10,
                cell_height: 20,
            };
            let reply = match event {
                Event::PtyWrite(text) => text,
                Event::TextAreaSizeRequest(format) => format(window),
                Event::ColorReport(format) => format(&|index| Rgb { r: index as u8, g: 0, b: 1 }),
                _ => return,
            };
            self.0.lock().unwrap().push(reply);
        }
    }

    fn cursor(term: &Term<ReplyListener>) -> (i32, usize) {
        (term.grid.cursor.point.line.0, term.grid.cursor.point.column.0)
    }

    fn rows(term: &Term<ReplyListener>) -> Vec<String> {
        let row = |line| term.grid[Line(line)].into_iter().map(Cell::c).collect::<String>();
        (0..term.screen_lines() as i32).map(|line| row(line).trim_end().to_owned()).collect()
    }

    #[test]
    fn line_feed_mode_returns_to_the_first_column() {
        at_every_split(b"ab\ncd\x1b[20h\nef\x0b\x0cg\x1b[20l\nh", |term, _| {
            // The last two line feeds scroll the first two rows away.
            assert_eq!(rows(term), ["ef", "", "g", " h"]);
            assert_eq!(term.grid[Line(-1)][Column(2)].c(), 'c', "LF kept the column before");
        });
    }

    #[test]
    fn insert_and_delete_lines_return_to_the_left_margin() {
        at_every_split(b"ab\x1b[L", |term, _| assert_eq!(cursor(term), (0, 0)));
        at_every_split(b"ab\x1b[M", |term, _| assert_eq!(cursor(term), (0, 0)));
        at_every_split(b"\x1b[?69h\x1b[3;6s\x1b[2;5H\x1b[M", |term, _| {
            assert_eq!(cursor(term), (1, 2));
        });
        // Outside the scrolling region nothing happens, the cursor included.
        at_every_split(b"\x1b[1;2r\x1b[4;5H\x1b[L\x1b[M", |term, _| {
            assert_eq!(cursor(term), (3, 4));
        });
    }

    #[test]
    fn back_tab_stops_at_the_left_margin_without_tab_stops() {
        at_every_split(b"\x1b[3g\x1b[1;6H\x1b[Z", |term, _| assert_eq!(cursor(term), (0, 0)));
        at_every_split(b"\x1b[3g\x1b[?69h\x1b[3;8s\x1b[1;6H\x1b[Z", |term, _| {
            assert_eq!(cursor(term), (0, 2));
        });
    }

    #[test]
    fn alignment_test_resets_margins_and_homes_the_cursor() {
        at_every_split(b"\x1b[?69h\x1b[2;4s\x1b[2;3r\x1b[?6h\x1b[2;2H\x1b#8", |term, _| {
            assert_eq!(rows(term), vec!["EEEEEEEE".to_owned(); 4]);
            assert_eq!(cursor(term), (0, 0));
            assert_eq!(term.scroll_region, Line(0)..Line(4));
            assert_eq!(term.scroll_columns, Column(0)..Column(8));
        });
    }

    #[test]
    fn saved_cursor_carries_origin_mode_and_charset_per_screen() {
        // G1 line drawing and origin mode are saved, changed, and restored.
        let input = b"\x1b[2;3r\x1b)0\x0e\x1b[?6h\x1b7\x0f\x1b[?6l\x1b8\x1b[?6$pq";
        at_every_split(input, |term, replies| {
            assert_eq!(replies, ["\x1b[?6;1$y"]);
            assert_eq!(rows(term)[1], "─");
        });
        // A save on the alternate screen leaves the primary screen's save alone.
        let input = b"\x1b[?6h\x1b7\x1b[?6l\x1b[?1049h\x1b7\x1b[?1049l\x1b8\x1b[?6$p";
        at_every_split(input, |_, replies| assert_eq!(replies, ["\x1b[?6;2$y"]));
        // Restoring without a save resets origin mode.
        at_every_split(b"\x1b[?6h\x1b8\x1b[?6$p", |_, replies| {
            assert_eq!(replies, ["\x1b[?6;2$y"]);
        });
    }

    #[test]
    fn keyboard_mode_query_reports_flags_that_were_set() {
        // Set, add, push, pop, remove: each query matches the flags in effect.
        let input = b"\x1b[=1u\x1b[?u\x1b[=4;2u\x1b[?u\x1b[>2u\x1b[?u\x1b[<u\x1b[?u\x1b[=1;3u\x1b[?u\x1b[<u\x1b[?u";
        for split in 0..=input.len() {
            let listener = ReplyListener::default();
            let replies = listener.0.clone();
            let config = Config { kitty_keyboard: true, ..Config::default() };
            let mut term = Term::new(config, &TermSize::new(8, 4), listener);
            let mut parser: ansi::Processor = ansi::Processor::new();
            term.advance(&mut parser, &input[..split]);
            term.advance(&mut parser, &input[split..]);
            assert_eq!(
                *replies.lock().unwrap(),
                ["\x1b[?1u", "\x1b[?5u", "\x1b[?2u", "\x1b[?5u", "\x1b[?4u", "\x1b[?0u"]
            );
            assert!(!term.mode.intersects(TermMode::KITTY_KEYBOARD_PROTOCOL));
        }
    }

    #[test]
    fn in_band_resize_reports_on_every_enable_and_on_resize() {
        let report = "\x1b[48;4;8;80;80t";
        at_every_split(b"\x1b[?2048$p\x1b[?2048h\x1b[?2048h\x1b[?2048$p", |term, replies| {
            assert_eq!(replies, ["\x1b[?2048;2$y", report, report, "\x1b[?2048;1$y"]);
            assert!(term.mode.contains(TermMode::IN_BAND_RESIZE));
        });
        at_every_split(b"\x1b[?2048h\x1b[?2048l", |term, _| {
            term.report_resize();
            assert_eq!(term.event_proxy.0.lock().unwrap().len(), 1, "disabled mode stays silent");
        });
        at_every_split(b"\x1b[?2048h", |term, _| {
            term.report_resize();
            assert_eq!(*term.event_proxy.0.lock().unwrap(), [report, report]);
        });
    }

    #[test]
    fn color_control_answers_in_one_ordered_reply() {
        let input = b"\x1b]21;1=?;foreground=#102030;foreground=?;cursor=?;bogus=?;background=?\x1b\\\x1b[5n";
        at_every_split(input, |_, replies| {
            assert_eq!(
                replies,
                [
                    "\x1b]21;1=rgb:01/00/01;foreground=rgb:10/20/30;cursor=;unknown=Ym9ndXM;\
                     background=rgb:01/00/01\x1b\\",
                    "\x1b[0n"
                ]
            );
        });
        // Reset and dynamic undo a color; the terminator is echoed; no query means no reply.
        let input =
            b"\x1b]21;cursor=#ff0000;2=#ff0000\x07\x1b]21;cursor=;2\x07\x1b]21;cursor=?;2=?\x07";
        at_every_split(input, |_, replies| {
            assert_eq!(replies, ["\x1b]21;cursor=;2=rgb:02/00/01\x07"]);
        });
    }

    #[test]
    fn color_control_never_echoes_request_text() {
        let name = "x".repeat(65);
        let input = format!("\x1b]21;$(id)=?;{name}=?\x07");
        at_every_split(input.as_bytes(), |_, replies| {
            assert_eq!(replies, ["\x1b]21;unknown=JChpZCk\x07"]);
        });
    }

    #[test]
    fn color_control_follows_reverse_video() {
        let input = b"\x1b[?5h\x1b]21;foreground=#102030\x07\x1b[?5l\x1b]21;background=?\x07";
        at_every_split(input, |_, replies| {
            assert_eq!(replies, ["\x1b]21;background=rgb:10/20/30\x07"]);
        });
    }

    #[test]
    fn termcap_answers_each_name_in_order() {
        // cols, nope, lines, Tc
        at_every_split(b"\x1bP+q636f6c73;6e6f7065;6c696e6573;5463\x1b\\", |_, replies| {
            assert_eq!(
                replies,
                [
                    "\x1bP1+r636f6c73=38\x1b\\",
                    "\x1bP0+r6e6f7065\x1b\\",
                    "\x1bP1+r6c696e6573=34\x1b\\",
                    "\x1bP1+r5463\x1b\\",
                ]
            );
        });
    }

    /// The strings XTGETTCAP reports are the ones the terminfo entry installs.
    #[test]
    fn termcap_strings_match_the_terminfo_entry() {
        let source = include_str!("../../../extra/vivido.info");
        let term = Term::new(Config::default(), &TermSize::new(8, 4), VoidListener);
        for name in ["Ms", "Ss", "Se", "Smulx", "Setulc"] {
            let value = term.termcap(name.as_bytes()).unwrap();
            // terminfo escapes ESC, BEL, and `:`.
            let escaped = value.replace(':', "\\:").replace('\x1b', "\\E").replace('\x07', "\\007");
            assert!(source.contains(&format!("{name}={escaped},")), "{name}={escaped}");
        }
    }

    #[test]
    fn decrqss_reports_sgr_scroll_region_and_refuses_unknown_requests() {
        let size = TermSize::new(10, 20);
        let listener = PtyWriteListener::default();
        let replies = listener.0.clone();
        let mut term = Term::new(Config::default(), &size, listener);
        let mut parser: ansi::Processor = ansi::Processor::new();

        term.advance(&mut parser, b"\x1b[1;31m\x1b[3;7r");
        term.advance(&mut parser, b"\x1bP$qm\x1b\\");
        term.advance(&mut parser, b"\x1bP$qr\x1b\\");
        term.advance(&mut parser, b"\x1bP$qz\x1b\\");

        assert_eq!(
            *replies.lock().unwrap(),
            vec![
                "\x1bP1$r1;31m\x1b\\".to_owned(),
                "\x1bP1$r3;7r\x1b\\".to_owned(),
                "\x1bP0$r\x1b\\".to_owned(),
            ]
        );
    }

    #[test]
    fn vim_cursor_style_probe_reports_current_style_at_every_read_boundary() {
        let styles = [
            (CursorShape::Block, 2),
            (CursorShape::Underline, 4),
            (CursorShape::Beam, 6),
            (CursorShape::HollowBlock, 2),
            (CursorShape::Hidden, 2),
        ];
        for (shape, steady) in styles {
            for blinking in [false, true] {
                let config = Config {
                    default_cursor_style: CursorStyle { shape, blinking },
                    ..Config::default()
                };
                // Include Vim's following blink-mode query to pin reply order as well.
                let input = b"\x1bP$q q\x1b\\\x1b[?12$p";
                for split in 0..=input.len() {
                    let listener = PtyWriteListener::default();
                    let replies = listener.0.clone();
                    let mut term = Term::new(config.clone(), &TermSize::new(80, 24), listener);
                    let mut parser = ansi::Processor::new();
                    term.advance(&mut parser, &input[..split]);
                    term.advance(&mut parser, &input[split..]);
                    let code = steady - u8::from(blinking);
                    let mode = if blinking { 1 } else { 2 };
                    assert_eq!(
                        *replies.lock().unwrap(),
                        [format!("\x1bP1$r{code} q\x1b\\"), format!("\x1b[?12;{mode}$y")],
                        "{shape:?} blinking={blinking} split={split}"
                    );
                    // Explicit DECSCUSR and DECSET/DECRST 12 must override the default.
                    replies.lock().unwrap().clear();
                    term.advance(&mut parser, b"\x1b[5 q\x1b[?12l\x1bP$q q\x1b\\");
                    assert_eq!(*replies.lock().unwrap(), ["\x1bP1$r6 q\x1b\\"]);
                    replies.lock().unwrap().clear();
                    term.advance(&mut parser, b"\x1b[0 q\x1bP$q q\x1b\\");
                    assert_eq!(*replies.lock().unwrap(), [format!("\x1bP1$r{code} q\x1b\\")]);
                }
            }
        }
    }

    #[test]
    fn xtgettcap_is_fragment_safe_bounded_and_reports_honest_capabilities() {
        let size = TermSize::new(10, 20);
        let listener = PtyWriteListener::default();
        let replies = listener.0.clone();
        let mut term = Term::new(Config::default(), &size, listener);
        let mut parser: ansi::Processor = ansi::Processor::new();

        term.advance(&mut parser, b"\x1bP+q544e;524");
        assert!(replies.lock().unwrap().is_empty());
        term.advance(&mut parser, b"742;5463;756e6b6e6f776e\x1b\\");
        term.advance(&mut parser, b"\x1bP+q756e6b6e6f776e\x1b\\");
        term.advance(&mut parser, b"\x1bP+p544e=6576696c\x1b\\");

        let mut oversized = b"\x1bP+q".to_vec();
        oversized.extend(std::iter::repeat_n(b'a', DCS_MAX_BYTES + 1));
        oversized.extend_from_slice(b"\x1b\\");
        term.advance(&mut parser, &oversized);

        assert_eq!(
            *replies.lock().unwrap(),
            vec![
                "\x1bP1+r544e=787465726d2d76697669646f\x1b\\".to_owned(),
                "\x1bP1+r524742=38\x1b\\".to_owned(),
                "\x1bP1+r5463\x1b\\".to_owned(),
                "\x1bP0+r756e6b6e6f776e\x1b\\".to_owned(),
                "\x1bP0+r756e6b6e6f776e\x1b\\".to_owned(),
            ]
        );
    }

    /// The DCS scanner forwards ground-state runs in bulk instead of one byte at a time, so the
    /// bytes handed to the parser must not depend on where a PTY read happened to end.
    #[test]
    fn dcs_scanning_is_independent_of_read_boundaries() {
        const INPUT: &[u8] =
            b"ab\x1b[31mcd\x1bP$qm\x1b\\ef\x1b_VIVID\x1b\\gh\x1bPnope\x1b\\ij\x1b[0mkl";

        fn feed(cuts: &[usize]) -> String {
            let size = TermSize::new(40, 10);
            let mut term = Term::new(Config::default(), &size, VoidListener);
            let mut parser: ansi::Processor = ansi::Processor::new();
            let mut start = 0;
            for &cut in cuts {
                term.advance(&mut parser, &INPUT[start..cut]);
                start = cut;
            }
            let row: String = (0..term.columns())
                .map(|column| term.grid()[Line(0)][Column(column)].c())
                .collect();
            row.trim_end().to_owned()
        }

        let whole = feed(&[INPUT.len()]);
        assert_eq!(whole, "abcdefghijkl");

        for split in 1..INPUT.len() {
            assert_eq!(feed(&[split, INPUT.len()]), whole, "read split after {split} bytes");
        }

        // One byte at a time is the worst case for any buffered scanner state.
        let single: Vec<usize> = (1..=INPUT.len()).collect();
        assert_eq!(feed(&single), whole);
    }

    /// Producers that draw into their own pixels ask whether mode 1016 took effect before they map
    /// mouse reports, and the reply is the only answer available to a producer running over a
    /// forwarded session, where no per-window environment reaches the remote shell.
    #[test]
    fn sgr_pixel_mouse_mode_is_reported() {
        let size = TermSize::new(25, 80);
        let listener = PtyWriteListener::default();
        let replies = listener.0.clone();
        let mut term = Term::new(Config::default(), &size, listener);
        let mut parser: ansi::Processor = ansi::Processor::new();

        parser.advance(&mut term, b"\x1b[?1016$p");
        parser.advance(&mut term, b"\x1b[?1016h\x1b[?1016$p");
        parser.advance(&mut term, b"\x1b[?1016l\x1b[?1016$p");

        assert_eq!(
            *replies.lock().unwrap(),
            vec![
                "\x1b[?1016;2$y".to_owned(),
                "\x1b[?1016;1$y".to_owned(),
                "\x1b[?1016;2$y".to_owned(),
            ]
        );
    }

    /// The PTY reader parses synchronized updates as they arrive, so `Term` itself must know when
    /// one is pending: the renderer reads this mode to keep the half-drawn screen off the display.
    #[test]
    fn a_synchronized_update_is_tracked_and_reported() {
        let size = TermSize::new(25, 80);
        let listener = PtyWriteListener::default();
        let replies = listener.0.clone();
        let mut term = Term::new(Config::default(), &size, listener);
        let mut parser: ansi::Processor = ansi::Processor::with_unbuffered_sync();

        parser.advance(&mut term, b"\x1b[?2026hdrawn\x1b[?2026$p");
        assert!(term.mode().contains(TermMode::SYNC_UPDATE));
        assert_eq!(term.grid()[Line(0)][Column(0)].c(), 'd', "the update is not held back");
        parser.advance(&mut term, b"\x1b[?2026l\x1b[?2026$p");
        assert!(!term.mode().contains(TermMode::SYNC_UPDATE));

        parser.advance(&mut term, b"\x1b[?2026h\x1bc");
        assert!(!term.mode().contains(TermMode::SYNC_UPDATE), "RIS ends it on screen");

        assert_eq!(
            *replies.lock().unwrap(),
            vec!["\x1b[?2026;1$y".to_owned(), "\x1b[?2026;2$y".to_owned()]
        );
    }
}
