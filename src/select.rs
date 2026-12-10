//! The selection a window shows while it follows a drag itself, without
//! asking the daemon at every cell: alacritty's rules, on the cells the
//! window has. The daemon computes the same from the whole grid once the
//! drag ends; for text in view the two agree.
//!
//! Adapted from Alacritty (selection.rs and term/search.rs of
//! alacritty_terminal), Copyright 2020 The Alacritty
//! Project, under the Apache License 2.0 (LICENSES/Apache-2.0.txt), and
//! changed for owlterm: it works on the screens a window gets.

use crate::proto::{Cell, FLAG_WIDE, GridPoint, Screen, SelectionRange};

/// alacritty's default `semantic_escape_chars`, which the daemon uses.
const SEPARATORS: &str = ",│`|:\"' ()[]{}<>\t";
const BRACKETS: [(char, char); 4] = [('(', ')'), ('[', ']'), ('{', '}'), ('<', '>')];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Simple,
    Block,
    /// A double click: words.
    Word,
    /// A triple click: lines, wrapped ones whole.
    Line,
}

/// One end of a selection: a cell, and whether in its right half.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct End {
    pub point: GridPoint,
    pub right: bool,
}

/// The cells a selection from `anchor` to `end` covers on `screen`.
pub fn range(screen: &Screen, kind: Kind, anchor: End, end: End) -> Option<SelectionRange> {
    let view = View(screen);
    if screen.cols == 0 {
        return None;
    }
    let (mut start, mut end) = (anchor, end);
    if start.point > end.point {
        std::mem::swap(&mut start, &mut end);
    }
    match kind {
        Kind::Simple => view.simple(start, end),
        Kind::Block => view.block(anchor, end_of(anchor, start, end)),
        Kind::Word => Some(view.words(start.point, end.point)),
        Kind::Line => Some(SelectionRange {
            start: view.line_start(start.point),
            end: view.line_end(end.point),
            block: false,
        }),
    }
}

/// Of the ordered `start` and `end`, the one that is not `anchor`.
fn end_of(anchor: End, start: End, end: End) -> End {
    if anchor == start { end } else { start }
}

/// The screen as text lines: what lies outside it counts as nothing.
struct View<'a>(&'a Screen);

impl View<'_> {
    fn last(&self) -> u16 {
        self.0.cols - 1
    }

    fn row(&self, line: i32) -> Option<usize> {
        let row = line + self.0.offset as i32;
        (0..i32::from(self.0.rows))
            .contains(&row)
            .then_some(row as usize)
    }

    fn cell(&self, p: GridPoint) -> Option<&Cell> {
        let row = self.row(p.line)?;
        self.0
            .cells
            .get(row * usize::from(self.0.cols) + usize::from(p.col))
    }

    fn wrapped(&self, line: i32) -> bool {
        self.row(line).is_some_and(|row| self.0.wrapped[row])
    }

    /// The second half of a wide character, or the blank before one that
    /// did not fit at the end of a line.
    fn spacer(&self, p: GridPoint) -> bool {
        let wide = |q: GridPoint| self.cell(q).is_some_and(|c| c.flags & FLAG_WIDE != 0);
        if p.col > 0
            && wide(GridPoint {
                col: p.col - 1,
                ..p
            })
        {
            return true;
        }
        p.col == self.last()
            && self.wrapped(p.line)
            && wide(GridPoint {
                line: p.line + 1,
                col: 0,
            })
    }

    fn separator(&self, p: GridPoint) -> bool {
        !self.spacer(p) && self.cell(p).is_some_and(|c| SEPARATORS.contains(c.ch))
    }

    fn next(&self, p: GridPoint) -> Option<GridPoint> {
        let next = if p.col >= self.last() {
            GridPoint {
                line: p.line + 1,
                col: 0,
            }
        } else {
            GridPoint {
                col: p.col + 1,
                ..p
            }
        };
        self.cell(next).map(|_| next)
    }

    fn prev(&self, p: GridPoint) -> Option<GridPoint> {
        let prev = if p.col == 0 {
            GridPoint {
                line: p.line - 1,
                col: self.last(),
            }
        } else {
            GridPoint {
                col: p.col - 1,
                ..p
            }
        };
        self.cell(prev).map(|_| prev)
    }

    fn simple(&self, mut start: End, mut end: End) -> Option<SelectionRange> {
        let adjacent = start.right
            && !end.right
            && start.point.line == end.point.line
            && start.point.col + 1 == end.point.col;
        if start == end || adjacent {
            return None;
        }
        // A selection ending in a cell's left half leaves it out, one
        // starting in a right half leaves that out.
        if !end.right && start.point != end.point {
            end.point = if end.point.col == 0 {
                GridPoint {
                    line: end.point.line - 1,
                    col: self.last(),
                }
            } else {
                GridPoint {
                    col: end.point.col - 1,
                    ..end.point
                }
            };
        }
        if start.right && start.point != end.point {
            start.point = if start.point.col == self.last() {
                GridPoint {
                    line: start.point.line + 1,
                    col: 0,
                }
            } else {
                GridPoint {
                    col: start.point.col + 1,
                    ..start.point
                }
            };
        }
        Some(SelectionRange {
            start: start.point,
            end: end.point,
            block: false,
        })
    }

    /// `anchor` and `end` as they were, unordered: alacritty decides
    /// emptiness on those.
    fn block(&self, anchor: End, end: End) -> Option<SelectionRange> {
        let (a, e) = (anchor, end);
        let empty = (a.point.col == e.point.col && a.right == e.right)
            || (a.point.col + 1 == e.point.col && a.right && !e.right)
            || (e.point.col + 1 == a.point.col && !a.right && e.right);
        if empty {
            return None;
        }
        let (mut start, mut end) = if a.point > e.point { (e, a) } else { (a, e) };
        if start.point.col > end.point.col {
            std::mem::swap(&mut start.right, &mut end.right);
            std::mem::swap(&mut start.point.col, &mut end.point.col);
        }
        if !end.right && start.point != end.point && end.point.col > 0 {
            end.point.col -= 1;
        }
        if start.right && start.point != end.point {
            start.point.col += 1;
        }
        Some(SelectionRange {
            start: start.point,
            end: end.point,
            block: true,
        })
    }

    fn words(&self, start: GridPoint, end: GridPoint) -> SelectionRange {
        if start == end
            && let Some(matching) = self.bracket(start)
        {
            let (start, end) = if matching < start {
                (matching, start)
            } else {
                (start, matching)
            };
            return SelectionRange {
                start,
                end,
                block: false,
            };
        }
        let start = match self.search_left(start) {
            Ok(p) => {
                let mut q = p;
                loop {
                    match self.next(q) {
                        Some(n) if self.spacer(n) => q = n,
                        Some(n) => break n,
                        None => break p,
                    }
                }
            }
            Err(p) => p,
        };
        let end = match self.search_right(end) {
            Ok(p) => self.prev(p).unwrap_or(p),
            Err(p) => p,
        };
        SelectionRange {
            start,
            end,
            block: false,
        }
    }

    /// The nearest separator left of `point` on its line (wrapped lines
    /// count as one), or where the search stopped.
    fn search_left(&self, mut point: GridPoint) -> Result<GridPoint, GridPoint> {
        let mut at = point;
        while let Some(p) = self.prev(at) {
            at = p;
            if p.col == self.last() && !self.wrapped(p.line) {
                break;
            }
            point = p;
            if self.separator(p) {
                return Ok(p);
            }
        }
        Err(point)
    }

    fn search_right(&self, mut point: GridPoint) -> Result<GridPoint, GridPoint> {
        if point.col == self.last() && !self.wrapped(point.line) {
            return Err(point);
        }
        let mut at = point;
        while let Some(p) = self.next(at) {
            at = p;
            point = p;
            if self.separator(p) {
                return Ok(p);
            }
            if p.col == self.last() && !self.wrapped(p.line) {
                break;
            }
        }
        Err(point)
    }

    /// The bracket matching the one at `point`.
    fn bracket(&self, point: GridPoint) -> Option<GridPoint> {
        let ch = self.cell(point)?.ch;
        let (forward, wanted) = BRACKETS.iter().find_map(|&(open, close)| {
            (open == ch)
                .then_some((true, close))
                .or((close == ch).then_some((false, open)))
        })?;
        let mut skip = 0;
        let mut at = point;
        loop {
            at = if forward {
                self.next(at)
            } else {
                self.prev(at)
            }?;
            let c = self.cell(at)?.ch;
            if c == wanted && skip == 0 {
                return Some(at);
            } else if c == ch {
                skip += 1;
            } else if c == wanted {
                skip -= 1;
            }
        }
    }

    fn line_start(&self, mut point: GridPoint) -> GridPoint {
        while self.wrapped(point.line - 1) {
            point.line -= 1;
        }
        point.col = 0;
        point
    }

    fn line_end(&self, mut point: GridPoint) -> GridPoint {
        while point.line + 1 < i32::from(self.0.rows) && self.wrapped(point.line) {
            point.line += 1;
        }
        point.col = self.last();
        point
    }
}
