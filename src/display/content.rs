use std::borrow::Cow;
use std::num::NonZeroU32;
use std::ops::Deref;
use std::{cmp, mem};

use smallvec::SmallVec;

use crate::terminal::event::EventListener;
use crate::terminal::graphics::PLACEHOLDER;
use crate::terminal::grid::{Dimensions, Indexed};
use crate::terminal::index::{Column, Line, Point};
use crate::terminal::selection::SelectionRange;
use crate::terminal::term::cell::{Cell, Flags, Hyperlink};
use crate::terminal::term::search::{Match, RegexSearch};
use crate::terminal::term::style::Style;
use crate::terminal::term::{self, Term, TermMode};
use crate::terminal::vvte::ansi::{Color, CursorShape, NamedColor};

use crate::config::UiConfig;
use crate::display::color::{CellRgb, DIM_FACTOR, List, Rgb};
use crate::display::hint::{self, HintState};
use crate::display::{Display, SizeInfo};
use crate::event::SearchState;

/// Minimum contrast between a fixed cursor color and the cell's background.
pub const MIN_CURSOR_CONTRAST: f64 = 1.5;

/// A captured viewport cell with its style resolved, so it outlives the terminal lock.
pub(super) struct SnapshotCell {
    cell: Indexed<Cell>,
    style: Style,
    /// The cell's combining characters, kept only when it has some.
    zerowidth: Option<SmallVec<[char; 4]>>,
}

/// Reusable viewport cells and the blink rates visible in them.
#[derive(Default)]
pub(super) struct SnapshotCells {
    cells: Vec<SnapshotCell>,
    blink: Flags,
}

/// Owned metadata accompanying a reusable viewport cell snapshot.
pub(super) struct Snapshot {
    selection: Option<SelectionRange>,
    cursor: term::RenderableCursor,
    display_offset: usize,
    colors: term::color::Colors,
    focused: bool,
    reverse_video: bool,
    pub(super) blink: Flags,
    search: Option<HintMatches<'static>>,
}

impl Snapshot {
    pub(super) fn capture<T: EventListener>(
        term: &Term<T>,
        snapshot: &mut SnapshotCells,
        refresh: bool,
        search: &mut SearchState,
        hints: &mut HintState,
    ) -> Self {
        let content = term.renderable_content();
        if refresh || snapshot.cells.len() != term.screen_lines() * term.columns() {
            snapshot.cells.clear();
            snapshot.blink = Flags::empty();
            snapshot.cells.extend(content.display_iter.map(|cell| {
                let style = term.style(cell.cell).clone();
                let zerowidth = term.zerowidth(cell.point).map(SmallVec::from_slice);
                if style.attrs.intersects(Flags::BLINK)
                    && !style.attrs.contains(Flags::HIDDEN)
                    && !cell.cell.has_layout(Flags::WIDE_CHAR_SPACER)
                    && (cell.cell.c() != ' '
                        || zerowidth.is_some()
                        || style.attrs.intersects(Flags::ALL_UNDERLINES | Flags::STRIKEOUT))
                {
                    snapshot.blink |= style.attrs & Flags::BLINK;
                }
                SnapshotCell {
                    cell: Indexed { point: cell.point, cell: cell.cell.clone() },
                    style,
                    zerowidth,
                }
            }));
        }
        if hints.active() {
            hints.update_matches(term);
        }
        Self {
            selection: content.selection,
            cursor: content.cursor,
            display_offset: content.display_offset,
            colors: *content.colors,
            focused: term.is_focused,
            reverse_video: term.mode().contains(TermMode::REVERSE_VIDEO),
            blink: snapshot.blink,
            search: search.dfas().map(|dfas| HintMatches::visible_regex_matches(term, dfas)),
        }
    }
}

/// Renderable terminal content.
///
/// This provides the terminal cursor and an iterator over all non-empty cells.
pub struct RenderableContent<'a> {
    terminal_content: Snapshot,
    cells: &'a mut Vec<SnapshotCell>,
    cell_index: usize,
    cursor: RenderableCursor,
    cursor_shape: CursorShape,
    cursor_point: Point<usize>,
    search: Option<HintMatches<'a>>,
    hint: Option<Hint<'a>>,
    config: &'a UiConfig,
    colors: &'a List,
    focused_match: Option<&'a Match>,
    size: &'a SizeInfo,
    hidden_blink: Flags,
}

impl<'a> RenderableContent<'a> {
    /// Capture visible cells while preserving the public renderer construction API.
    ///
    /// # Panics
    /// Panics if terminal and display cursor geometry disagree.
    pub fn new<T: EventListener>(
        config: &'a UiConfig,
        display: &'a mut Display,
        term: &Term<T>,
        search_state: &'a mut SearchState,
    ) -> Self {
        let snapshot = Snapshot::capture(
            term,
            &mut display.snapshot_cells,
            true,
            search_state,
            &mut display.hint_state,
        );
        Self::from_snapshot(config, display, snapshot, search_state)
    }

    /// Borrow visible terminal cells and resolve their rendering attributes.
    ///
    /// # Panics
    ///
    /// Panics if the terminal cursor is outside the viewport; terminal and display geometry must agree.
    pub(super) fn from_snapshot(
        config: &'a UiConfig,
        display: &'a mut Display,
        mut terminal_content: Snapshot,
        search_state: &'a mut SearchState,
    ) -> Self {
        let search = terminal_content.search.take();
        let focused_match = search_state.focused_match();

        // Find terminal cursor shape.
        let cursor_shape = if terminal_content.cursor.shape == CursorShape::Hidden
            || display.cursor_hidden
            || search_state.regex().is_some()
            || display.ime.preedit().is_some()
        {
            CursorShape::Hidden
        } else if !terminal_content.focused && config.cursor.unfocused_hollow {
            CursorShape::HollowBlock
        } else {
            terminal_content.cursor.shape
        };

        // Convert terminal cursor point to viewport position.
        let cursor_point = terminal_content.cursor.point;
        let display_offset = terminal_content.display_offset;
        let cursor_point = term::point_to_viewport(display_offset, cursor_point).unwrap();

        let hint =
            if display.hint_state.active() { Some(Hint::from(&display.hint_state)) } else { None };

        Self {
            colors: &display.colors,
            size: &display.size_info,
            cursor: RenderableCursor::new_hidden(),
            terminal_content,
            cells: &mut display.snapshot_cells.cells,
            cell_index: 0,
            focused_match,
            cursor_shape,
            cursor_point,
            search,
            config,
            hint,
            hidden_blink: display.text_blink.hidden,
        }
    }

    /// Viewport offset.
    pub fn display_offset(&self) -> usize {
        self.terminal_content.display_offset
    }

    /// Get the terminal cursor.
    pub fn cursor(mut self) -> RenderableCursor {
        // Assure this function is only called after the iterator has been drained.
        debug_assert!(self.next().is_none());

        self.cursor
    }

    /// Get the RGB value for a color index.
    pub fn color(&self, color: usize) -> Rgb {
        let index = term::color::palette_index(color, self.terminal_content.reverse_video);
        self.terminal_content.colors[index].map(Rgb).unwrap_or_else(|| {
            if self.terminal_content.reverse_video {
                let primary = &self.config.colors.primary;
                if index == NamedColor::BrightForeground as usize
                    && primary.bright_foreground.is_none()
                {
                    return self.color(NamedColor::Foreground as usize);
                }
                if index == NamedColor::DimForeground as usize && primary.dim_foreground.is_none() {
                    return self.color(NamedColor::Foreground as usize) * DIM_FACTOR;
                }
            }
            self.colors[index]
        })
    }

    /// Return the visible terminal selection range, if any.
    pub fn selection_range(&self) -> Option<SelectionRange> {
        self.terminal_content.selection
    }

    /// Assemble the information required to render the terminal cursor.
    fn renderable_cursor(&mut self, cell: &RenderableCell) -> RenderableCursor {
        // Cursor colors.
        let color = self.config.colors.cursor;
        let cursor_color = self.terminal_content.colors[NamedColor::Cursor]
            .map_or(color.background, |c| CellRgb::Rgb(Rgb(c)));
        let text_color = color.foreground;

        let insufficient_contrast = (!matches!(cursor_color, CellRgb::Rgb(_))
            || !matches!(text_color, CellRgb::Rgb(_)))
            && cell.fg.contrast(*cell.bg) < MIN_CURSOR_CONTRAST;

        // Convert from cell colors to RGB.
        let mut text_color = text_color.color(cell.fg, cell.bg);
        let mut cursor_color = cursor_color.color(cell.fg, cell.bg);

        // Invert cursor color with insufficient contrast to prevent invisible cursors.
        if insufficient_contrast {
            cursor_color = self.color(NamedColor::Foreground as usize);
            text_color = self.color(NamedColor::Background as usize);
        }

        let width = if cell.flags.contains(Flags::WIDE_CHAR) {
            NonZeroU32::new(2).unwrap()
        } else {
            NonZeroU32::new(1).unwrap()
        };
        RenderableCursor {
            width,
            shape: self.cursor_shape,
            point: self.cursor_point,
            cursor_color,
            text_color,
        }
    }
}

impl Iterator for RenderableContent<'_> {
    type Item = RenderableCell;

    /// Gets the next renderable cell.
    ///
    /// Skips empty (background) cells and applies any flags to the cell state
    /// (eg. invert fg and bg colors).
    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let slot = self.cells.get_mut(self.cell_index)?;
            self.cell_index += 1;
            let cell = Indexed { point: slot.cell.point, cell: slot.cell.cell.clone() };
            let (style, zerowidth) = (slot.style.clone(), slot.zerowidth.clone());
            let zerowidth = zerowidth.as_deref();
            let mut cell = RenderableCell::new(
                self,
                Indexed { point: cell.point, cell: &cell.cell },
                style,
                zerowidth,
            );

            if self.cursor_point == cell.point {
                // Store the cursor which should be rendered.
                self.cursor = self.renderable_cursor(&cell);
                if self.cursor.shape == CursorShape::Block {
                    cell.fg = self.cursor.text_color;
                    cell.bg = self.cursor.cursor_color;

                    // Since we draw Block cursor by drawing cell below it with a proper color,
                    // we must adjust alpha to make it visible.
                    cell.bg_alpha = 1.;
                }

                return Some(cell);
            } else if !cell.is_empty() && !cell.flags.contains(Flags::WIDE_CHAR_SPACER) {
                // Skip empty cells and wide char spacers.
                return Some(cell);
            }
        }
    }
}

/// Cell ready for rendering.
#[derive(Clone, Debug)]
pub struct RenderableCell {
    /// Character displayed in this cell.
    pub character: char,
    /// Grid position of this value.
    pub point: Point<usize>,
    /// Foreground color.
    pub fg: Rgb,
    /// Background color.
    pub bg: Rgb,
    /// Background opacity from zero to one.
    pub bg_alpha: f32,
    /// Underline color.
    pub underline: Rgb,
    /// Terminal cell or mode flags.
    pub flags: Flags,
    /// Optional extended cell attributes.
    pub extra: Option<Box<RenderableCellExtra>>,
}

/// Extra storage with rarely present fields for [`RenderableCell`], to reduce the cell size we
/// pass around.
#[derive(Clone, Debug)]
pub struct RenderableCellExtra {
    /// Combining characters attached to this cell.
    pub zerowidth: Option<Vec<char>>,
    /// Optional OSC 8 hyperlink.
    pub hyperlink: Option<Hyperlink>,
}

impl RenderableCell {
    fn new(
        content: &mut RenderableContent<'_>,
        cell: Indexed<&Cell>,
        style: Style,
        zerowidth: Option<&[char]>,
    ) -> Self {
        // Lookup RGB values.
        let mut fg = Self::compute_fg_rgb(content, style.fg, style.attrs);
        let mut bg = Self::compute_bg_rgb(content, style.bg);

        let mut bg_alpha = if style.attrs.contains(Flags::INVERSE) {
            mem::swap(&mut fg, &mut bg);
            1.0
        } else {
            Self::compute_bg_alpha(content.config, style.bg)
        };

        let is_selected = content.terminal_content.selection.is_some_and(|selection| {
            selection.contains_cell(
                &cell,
                content.terminal_content.cursor.point,
                content.cursor_shape,
            )
        });

        let display_offset = content.terminal_content.display_offset;
        let viewport_start = Point::new(Line(-(display_offset as i32)), Column(0));
        let colors = &content.config.colors;
        let mut character = cell.c();
        let mut flags = cell.layout().union(style.attrs);

        let num_cols = content.size.columns();
        if let Some((c, is_first)) = content
            .hint
            .as_mut()
            .and_then(|hint| hint.advance(viewport_start, num_cols, cell.point))
        {
            if is_first {
                let (config_fg, config_bg) =
                    (colors.hints.start.foreground, colors.hints.start.background);
                Self::compute_cell_rgb(&mut fg, &mut bg, &mut bg_alpha, config_fg, config_bg);
            } else if c.is_some() {
                let (config_fg, config_bg) =
                    (colors.hints.end.foreground, colors.hints.end.background);
                Self::compute_cell_rgb(&mut fg, &mut bg, &mut bg_alpha, config_fg, config_bg);
            } else {
                flags.insert(Flags::UNDERLINE);
            }

            character = c.unwrap_or(character);
        } else if is_selected {
            let config_fg = colors.selection.foreground;
            let config_bg = colors.selection.background;
            Self::compute_cell_rgb(&mut fg, &mut bg, &mut bg_alpha, config_fg, config_bg);

            if fg == bg && !style.attrs.contains(Flags::HIDDEN) {
                // Reveal inversed text when fg/bg is the same.
                fg = content.color(NamedColor::Background as usize);
                bg = content.color(NamedColor::Foreground as usize);
                bg_alpha = 1.0;
            }
        } else if content.search.as_mut().is_some_and(|search| search.advance(cell.point)) {
            let focused = content.focused_match.is_some_and(|fm| fm.contains(&cell.point));
            let (config_fg, config_bg) = if focused {
                (colors.search.focused_match.foreground, colors.search.focused_match.background)
            } else {
                (colors.search.matches.foreground, colors.search.matches.background)
            };
            Self::compute_cell_rgb(&mut fg, &mut bg, &mut bg_alpha, config_fg, config_bg);
        }

        // Apply transparency to all renderable cells if `transparent_background_colors` is set
        if bg_alpha > 0. && content.config.colors.transparent_background_colors {
            bg_alpha = content.config.window_opacity();
        }

        // Convert cell point to viewport position.
        let cell_point = cell.point;
        let point = term::point_to_viewport(display_offset, cell_point).unwrap();

        let underline = style
            .underline_color
            .map_or(fg, |underline| Self::compute_fg_rgb(content, underline, flags));

        // A placeholder cell stands for part of an image; its character and the combining marks
        // that carry coordinates are data, not text to draw.
        let placeholder = character == PLACEHOLDER;
        if style.attrs.intersects(content.hidden_blink) {
            flags.insert(Flags::HIDDEN);
            flags.remove(Flags::ALL_UNDERLINES | Flags::STRIKEOUT);
        }
        if placeholder {
            character = ' ';
        }
        let zerowidth = zerowidth.filter(|_| !placeholder);
        let hyperlink = style.hyperlink.clone();

        let extra = (zerowidth.is_some() || hyperlink.is_some()).then(|| {
            Box::new(RenderableCellExtra {
                zerowidth: zerowidth.map(|zerowidth| zerowidth.to_vec()),
                hyperlink,
            })
        });

        RenderableCell { flags, character, bg_alpha, point, fg, bg, underline, extra }
    }

    /// Check if cell contains any renderable content.
    fn is_empty(&self) -> bool {
        self.bg_alpha == 0.
            && self.character == ' '
            && self.extra.is_none()
            && !self.flags.intersects(Flags::ALL_UNDERLINES | Flags::STRIKEOUT)
    }

    /// Apply [`CellRgb`] colors to the cell's colors.
    fn compute_cell_rgb(
        cell_fg: &mut Rgb,
        cell_bg: &mut Rgb,
        bg_alpha: &mut f32,
        fg: CellRgb,
        bg: CellRgb,
    ) {
        let old_fg = mem::replace(cell_fg, fg.color(*cell_fg, *cell_bg));
        *cell_bg = bg.color(old_fg, *cell_bg);

        if bg != CellRgb::CellBackground {
            *bg_alpha = 1.0;
        }
    }

    /// Get the RGB color from a cell's foreground color.
    fn compute_fg_rgb(content: &RenderableContent<'_>, fg: Color, flags: Flags) -> Rgb {
        let config = &content.config;
        match fg {
            Color::Spec(rgb) => match flags & Flags::DIM {
                Flags::DIM => {
                    let rgb: Rgb = rgb.into();
                    rgb * DIM_FACTOR
                },
                _ => rgb.into(),
            },
            Color::Named(ansi) => {
                match (config.colors.draw_bold_text_with_bright_colors, flags & Flags::DIM_BOLD) {
                    // If no bright foreground is set, treat it like the BOLD flag doesn't exist.
                    (_, Flags::DIM_BOLD)
                        if ansi == NamedColor::Foreground
                            && config.colors.primary.bright_foreground.is_none() =>
                    {
                        content.color(NamedColor::DimForeground as usize)
                    },
                    // Draw bold text in bright colors *and* contains bold flag.
                    (true, Flags::BOLD) => content.color(ansi.to_bright() as usize),
                    // Cell is marked as dim and not bold.
                    (_, Flags::DIM) | (false, Flags::DIM_BOLD) => {
                        content.color(ansi.to_dim() as usize)
                    },
                    // None of the above, keep original color..
                    _ => content.color(ansi as usize),
                }
            },
            Color::Indexed(idx) => {
                let idx = match (
                    config.colors.draw_bold_text_with_bright_colors,
                    flags & Flags::DIM_BOLD,
                    idx,
                ) {
                    (true, Flags::BOLD, 0..=7) => idx as usize + 8,
                    (false, Flags::DIM, 8..=15) => idx as usize - 8,
                    (false, Flags::DIM, 0..=7) => NamedColor::DimBlack as usize + idx as usize,
                    _ => idx as usize,
                };

                content.color(idx)
            },
        }
    }

    /// Get the RGB color from a cell's background color.
    #[inline]
    fn compute_bg_rgb(content: &RenderableContent<'_>, bg: Color) -> Rgb {
        match bg {
            Color::Spec(rgb) => rgb.into(),
            Color::Named(ansi) => content.color(ansi as usize),
            Color::Indexed(idx) => content.color(idx as usize),
        }
    }

    /// Compute background alpha based on cell's original color.
    ///
    /// Since an RGB color matching the background should not be transparent, this is computed
    /// using the named input color, rather than checking the RGB of the background after its color
    /// is computed.
    #[inline]
    fn compute_bg_alpha(config: &UiConfig, bg: Color) -> f32 {
        if bg == Color::Named(NamedColor::Background) {
            0.
        } else if config.colors.transparent_background_colors {
            config.window_opacity()
        } else {
            1.
        }
    }
}

/// Cursor storing all information relevant for rendering.
#[derive(Debug, Eq, PartialEq, Copy, Clone)]
pub struct RenderableCursor {
    shape: CursorShape,
    cursor_color: Rgb,
    text_color: Rgb,
    width: NonZeroU32,
    point: Point<usize>,
}

impl RenderableCursor {
    fn new_hidden() -> Self {
        let shape = CursorShape::Hidden;
        let cursor_color = Rgb::default();
        let text_color = Rgb::default();
        let width = NonZeroU32::new(1).unwrap();
        let point = Point::default();
        Self { shape, cursor_color, text_color, width, point }
    }
}

impl RenderableCursor {
    /// Create a renderable cursor from its shape, color, width, and position.
    pub fn new(
        point: Point<usize>,
        shape: CursorShape,
        cursor_color: Rgb,
        width: NonZeroU32,
    ) -> Self {
        Self { shape, cursor_color, text_color: cursor_color, width, point }
    }

    /// Resolve or return this item's RGB color.
    pub fn color(&self) -> Rgb {
        self.cursor_color
    }

    /// Return the cursor's geometric shape.
    pub fn shape(&self) -> CursorShape {
        self.shape
    }

    /// Return the width in this geometry's coordinate system.
    pub fn width(&self) -> NonZeroU32 {
        self.width
    }

    /// Return the cursor's visible grid position.
    pub fn point(&self) -> Point<usize> {
        self.point
    }
}

/// Regex hints for keyboard shortcuts.
struct Hint<'a> {
    /// Hint matches and position.
    matches: HintMatches<'a>,

    /// Last match checked against current cell position.
    labels: &'a Vec<Vec<char>>,
}

impl Hint<'_> {
    /// Advance the hint iterator.
    ///
    /// If the point is within a hint, the keyboard shortcut character that should be displayed at
    /// this position will be returned.
    ///
    /// The tuple's [`bool`] will be `true` when the character is the first for this hint.
    ///
    /// The tuple's [`Option<char>`] will be [`None`] when the point is part of the match, but not
    /// part of the hint label.
    fn advance(
        &mut self,
        viewport_start: Point,
        num_cols: usize,
        point: Point,
    ) -> Option<(Option<char>, bool)> {
        // Check if we're within a match at all.
        if !self.matches.advance(point) {
            return None;
        }

        // Match starting position on this line; linebreaks interrupt the hint labels.
        let start = self
            .matches
            .get(self.matches.index)
            .map(|bounds| cmp::max(*bounds.start(), viewport_start))?;

        // Position within the hint label.
        let line_delta = point.line.0 - start.line.0;
        let col_delta = point.column.0 as i32 - start.column.0 as i32;
        let label_position = usize::try_from(line_delta * num_cols as i32 + col_delta).unwrap_or(0);
        let is_first = label_position == 0;

        // Hint label character.
        let hint_char = self.labels[self.matches.index]
            .get(label_position)
            .copied()
            .map(|c| (Some(c), is_first))
            .unwrap_or((None, false));

        Some(hint_char)
    }
}

impl<'a> From<&'a HintState> for Hint<'a> {
    fn from(hint_state: &'a HintState) -> Self {
        let matches = HintMatches::new(hint_state.matches());
        Self { labels: hint_state.labels(), matches }
    }
}

/// Visible hint match tracking.
#[derive(Default)]
struct HintMatches<'a> {
    /// All visible matches.
    matches: Cow<'a, [Match]>,

    /// Index of the last match checked.
    index: usize,
}

impl<'a> HintMatches<'a> {
    /// Create new renderable matches iterator..
    fn new(matches: impl Into<Cow<'a, [Match]>>) -> Self {
        Self { matches: matches.into(), index: 0 }
    }

    /// Create from regex matches on term visible part.
    fn visible_regex_matches<T>(term: &Term<T>, dfas: &mut RegexSearch) -> Self {
        let matches = hint::visible_regex_match_iter(term, dfas).collect::<Vec<_>>();
        Self::new(matches)
    }

    /// Advance the regex tracker to the next point.
    ///
    /// This will return `true` if the point passed is part of a regex match.
    fn advance(&mut self, point: Point) -> bool {
        while let Some(bounds) = self.get(self.index) {
            if bounds.start() > &point {
                break;
            } else if bounds.end() < &point {
                self.index += 1;
            } else {
                return true;
            }
        }
        false
    }
}

impl Deref for HintMatches<'_> {
    type Target = [Match];

    fn deref(&self) -> &Self::Target {
        self.matches.deref()
    }
}

// Debug omits user content and native resources, and never acquires application locks.
impl std::fmt::Debug for RenderableContent<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RenderableContent").finish_non_exhaustive()
    }
}

#[cfg(test)]
mod snapshot_tests {
    use super::*;
    use crate::terminal::event::VoidListener;
    use crate::terminal::term::{Config, test::TermSize};
    use crate::terminal::vvte::ansi::{Handler, Processor};

    #[test]
    fn owned_cells_survive_mutation_and_reuse_capacity() {
        let mut term = Term::new(Config::default(), &TermSize::new(8, 3), VoidListener);
        let mut parser = Processor::new();
        term.advance(&mut parser, "a\u{301}界".as_bytes());
        let mut cells = SnapshotCells::default();
        let mut search = SearchState::default();
        let mut hints = HintState::new("asdf");
        let snapshot = Snapshot::capture(&term, &mut cells, true, &mut search, &mut hints);
        let cursor = snapshot.cursor;
        let capacity = cells.cells.capacity();
        term.input('z');
        term.goto(0, 0);
        term.input('x');
        assert_eq!(cells.cells[0].cell.c(), 'a');
        assert_eq!(cells.cells[0].zerowidth.as_deref(), Some(['\u{301}'].as_slice()));
        assert_eq!(snapshot.cursor, cursor);
        Snapshot::capture(&term, &mut cells, false, &mut search, &mut hints);
        assert_eq!(cells.cells[0].cell.c(), 'a', "an undamaged viewport reuses its owned cells");
        Snapshot::capture(&term, &mut cells, true, &mut search, &mut hints);
        assert_eq!(cells.cells[0].cell.c(), 'x');
        assert_eq!(cells.cells.capacity(), capacity);
    }
}
