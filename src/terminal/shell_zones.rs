//! Scrollback positions of FinalTerm prompt, input, and output markers.

use std::collections::VecDeque;
use std::ops::Range;

use super::index::{Column, Direction, Line, Point, Side};
use super::term::ResizePoint;
use crate::osc_notification::ShellIntegrationMarker as Kind;

// Cap metadata independently of the configured history size.
const MAX_MARKS: usize = 4096;

#[derive(Clone, Copy)]
struct Mark {
    sequence: u64,
    row: i64,
    column: Column,
    after: bool,
    kind: Kind,
}

#[derive(Default)]
pub(super) struct ShellZones {
    marks: VecDeque<Mark>,
    /// Full-width scrolling normally only advances this origin and expires old marks.
    origin: i64,
    sequence: u64,
    navigation: Option<(Line, usize)>,
}

pub(crate) struct Zone {
    pub(crate) kind: Kind,
    pub(crate) start: (Point, Side),
    pub(crate) end: (Point, Side),
    pub(crate) exit_code: Option<i32>,
}

impl ShellZones {
    pub(super) fn record(&mut self, point: Point, after: bool, kind: Kind) {
        let row = self.origin + i64::from(point.line.0);
        if let Some(last) = self.marks.back() {
            if (row, point.column, after) < (last.row, last.column, last.after) {
                // Shells can move up to redraw a prompt. Discard stale markers in the redrawn
                // tail, so regions stay ordered and cannot span across other commands.
                self.marks.retain(|mark| {
                    (mark.row, mark.column, mark.after) < (row, point.column, after)
                });
            } else if last.kind == kind
                && (last.kind != Kind::PromptStart
                    || (last.row, last.column, last.after) == (row, point.column, after))
            {
                return;
            }
        }
        if self.marks.len() == MAX_MARKS {
            self.marks.pop_front();
        }
        self.navigation = None;
        self.sequence = self.sequence.wrapping_add(1);
        self.marks.push_back(Mark {
            sequence: self.sequence,
            row,
            column: point.column,
            after,
            kind,
        });
    }

    fn point(&self, mark: Mark) -> Point {
        let line = i32::try_from(mark.row - self.origin).unwrap_or(i32::MIN);
        Point::new(Line(line), mark.column)
    }

    pub(super) fn scroll(
        &mut self,
        top: i32,
        end: i32,
        lines: i32,
        screen_lines: usize,
        history: usize,
    ) {
        if self.marks.is_empty() || lines == 0 {
            return;
        }
        let history = i32::try_from(history).unwrap_or(i32::MAX);
        if top == 0 && end as usize == screen_lines && lines > 0 {
            self.origin += i64::from(lines);
            let floor = self.origin - i64::from(history);
            while self.marks.front().is_some_and(|mark| mark.row < floor) {
                self.marks.pop_front();
            }
        } else {
            let origin = self.origin;
            self.marks.retain_mut(|mark| {
                let row = mark.row - origin;
                let (top, end, lines) = (i64::from(top), i64::from(end), i64::from(lines));
                if top == 0 && lines > 0 && row < end {
                    mark.row -= lines;
                    return mark.row >= origin - i64::from(history);
                }
                if (top..end).contains(&row) {
                    let moved = row - lines;
                    if !(top..end).contains(&moved) {
                        return false;
                    }
                    mark.row = origin + moved;
                }
                true
            });
            self.sort();
        }
        self.navigation = None;
    }

    pub(super) fn erase(&mut self, rows: Range<Line>, columns: Range<Column>) {
        let origin = self.origin;
        let start = i64::from(rows.start.0) + origin;
        let end = i64::from(rows.end.0) + origin;
        self.marks
            .retain(|mark| !(start..end).contains(&mark.row) || !columns.contains(&mark.column));
        self.navigation = None;
    }

    pub(super) fn trim_history(&mut self, first: Line) {
        let floor = self.origin + i64::from(first.0);
        while self.marks.front().is_some_and(|mark| mark.row < floor) {
            self.marks.pop_front();
        }
    }

    pub(super) fn resize_points(&self) -> impl Iterator<Item = Option<ResizePoint>> + '_ {
        self.marks
            .iter()
            .map(|&mark| Some(ResizePoint { point: self.point(mark), alternate: false }))
    }

    pub(super) fn apply_resize(&mut self, positions: &[Option<ResizePoint>]) {
        let origin = self.origin;
        let mut positions = positions.iter();
        self.marks.retain_mut(|mark| {
            let Some(point) = positions.next().copied().flatten() else { return false };
            mark.row = origin + i64::from(point.point.line.0);
            mark.column = point.point.column;
            true
        });
        self.sort();
        self.navigation = None;
    }

    fn sort(&mut self) {
        self.marks.make_contiguous().sort_by_key(|mark| (mark.row, mark.column, mark.after));
    }

    pub(super) fn navigate(
        &mut self,
        direction: Direction,
        cursor: Line,
        display_offset: usize,
        history: usize,
    ) -> Option<i32> {
        let top = Line(-(display_offset as i32));
        let from = self
            .navigation
            .filter(|(_, offset)| *offset == display_offset)
            .map_or_else(|| if display_offset == 0 { cursor } else { top }, |(line, _)| line);
        let mut prompts = self
            .marks
            .iter()
            .filter(|mark| mark.kind == Kind::PromptStart)
            .map(|&mark| self.point(mark).line);
        let target = match direction {
            Direction::Left => prompts.rev().find(|&line| line < from)?,
            Direction::Right => prompts.find(|&line| line > from)?,
        };
        let offset = usize::try_from(-target.0).unwrap_or(0).min(history);
        self.navigation = Some((target, offset));
        Some(offset as i32 - display_offset as i32)
    }

    pub(super) fn zones(&self) -> impl DoubleEndedIterator<Item = Zone> + '_ {
        let side = |mark: Mark| if mark.after { Side::Right } else { Side::Left };
        self.marks.iter().zip(self.marks.iter().skip(1)).filter_map(move |(&start, &end)| {
            if end.sequence != start.sequence.wrapping_add(1)
                || matches!(start.kind, Kind::CommandFinished { .. })
                || (start.row, start.column, start.after) == (end.row, end.column, end.after)
            {
                return None;
            }
            let exit_code = match end.kind {
                Kind::CommandFinished { exit_code } => exit_code,
                _ => None,
            };
            Some(Zone {
                kind: start.kind,
                start: (self.point(start), side(start)),
                end: (self.point(end), side(end)),
                exit_code,
            })
        })
    }
}
