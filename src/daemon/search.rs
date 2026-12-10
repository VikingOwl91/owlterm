//! Regex search through the screen and the history, after Alacritty's:
//! incremental while typing, then on with Enter, or n and N in vi mode.
//!
//! Adapted from Alacritty (event.rs and display/hint.rs), Copyright 2020 The Alacritty
//! Project, under the Apache License 2.0 (LICENSES/Apache-2.0.txt), and
//! changed for owlterm: it runs in the daemon, per pane.

use alacritty_terminal::event::EventListener;
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Boundary, Column, Direction, Line, Point, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::search::{Match, RegexIter, RegexSearch};
use alacritty_terminal::term::{Term, TermMode};

use super::bindings::Action;

/// Lines searched per key while the query is typed, so a long history does
/// not hold up the terminal; Enter searches all of it.
const TYPING_LINES: usize = 1000;
/// Longest query, for the same reason.
const MAX_QUERY: usize = 256;
/// Lines beyond the view searched for matches that wrap into it.
const VISIBLE_MARGIN: i32 = 100;

pub struct Search {
    query: String,
    direction: Direction,
    /// None while the query is empty or not a valid regex.
    regex: Option<RegexSearch>,
    /// The query is being typed. In vi mode Enter ends that, and the
    /// matches stay for n and N.
    pub editing: bool,
    origin: Point,
    /// How far searching moved the view, to undo on cancel in vi mode.
    offset_delta: i32,
    focused: Option<Match>,
}

impl Search {
    pub fn start<T: EventListener>(term: &Term<T>, direction: Direction) -> Search {
        let origin = if term.mode().contains(TermMode::VI) {
            term.vi_mode_cursor.point
        } else {
            let top = Line(-(term.grid().display_offset() as i32)) - 1;
            match direction {
                Direction::Right => Point::new(top, Column(0)),
                Direction::Left => Point::new(top + term.bottommost_line(), term.last_column()),
            }
        };
        Search {
            query: String::new(),
            direction,
            regex: None,
            editing: true,
            origin,
            offset_delta: 0,
            focused: None,
        }
    }

    /// What the search bar shows.
    pub fn prompt(&self) -> String {
        let kind = match self.direction {
            Direction::Right => "Search",
            Direction::Left => "Backward Search",
        };
        format!("{kind}: {}", self.query)
    }

    /// Carries out a search key binding; others are ignored.
    pub fn apply(&mut self, term: &mut Term<impl EventListener>, action: Action) {
        match action {
            Action::SearchInput(text) => {
                if !term.mode().contains(TermMode::VI) {
                    // Out of the way of the matches.
                    term.selection = None;
                }
                let room = MAX_QUERY.saturating_sub(self.query.chars().count());
                self.query.extend(text.chars().take(room));
                self.update(term);
            }
            Action::SearchBackspace => {
                self.query.pop();
                self.update(term);
            }
            Action::SearchDeleteWord => {
                self.query.truncate(self.query.trim_end().len());
                self.query
                    .truncate(self.query.rfind(' ').map_or(0, |i| i + 1));
                self.update(term);
            }
            Action::SearchClear => {
                self.query.clear();
                self.update(term);
            }
            Action::SearchFocus { forward } => self.focus_next(term, forward),
            Action::SearchConfirm => self.confirm(term),
            Action::SearchNext { forward } => self.vi_next(term, forward),
            _ => {}
        }
    }

    fn update(&mut self, term: &mut Term<impl EventListener>) {
        if self.query.is_empty() {
            self.reset(term);
            self.regex = None;
        } else {
            // A query that is not a valid regex (yet) has no matches.
            self.regex = RegexSearch::new(&self.query).ok();
            self.goto_match(term, Some(TYPING_LINES));
        }
    }

    /// Focuses the next match from the origin and brings it into view.
    fn goto_match(&mut self, term: &mut Term<impl EventListener>, limit: Option<usize>) {
        let Some(regex) = &mut self.regex else {
            self.focused = None;
            return;
        };
        let limit = limit.filter(|&limit| limit <= term.total_lines());
        let origin = self.origin.grid_clamp(term, Boundary::Grid);
        match term.search_next(regex, origin, self.direction, Side::Left, limit) {
            Some(found) => {
                let old = term.grid().display_offset() as i32;
                if term.mode().contains(TermMode::VI) {
                    term.vi_goto_point(*found.start());
                } else {
                    term.scroll_to_point(*found.start());
                }
                self.offset_delta += old - term.grid().display_offset() as i32;
                self.focused = Some(found);
            }
            None if limit.is_none() => self.reset(term),
            None => self.focused = None,
        }
    }

    /// Drops the focus; in vi mode the cursor and view go back to where the
    /// search started.
    fn reset(&mut self, term: &mut Term<impl EventListener>) {
        self.focused = None;
        if term.mode().contains(TermMode::VI) {
            term.vi_mode_cursor.point = self.origin;
            term.scroll_display(Scroll::Delta(self.offset_delta));
            self.offset_delta = 0;
        }
    }

    /// Enter (forward) or Shift+Enter outside vi mode: the next match past
    /// the focused one.
    fn focus_next(&mut self, term: &mut Term<impl EventListener>, forward: bool) {
        let direction = if forward {
            self.direction
        } else {
            self.direction.opposite()
        };
        if let Some(focused) = &self.focused {
            self.origin = match direction {
                Direction::Right => focused.end().add(term, Boundary::None, 1),
                Direction::Left => focused.start().sub(term, Boundary::None, 1),
            };
            term.scroll_to_point(self.origin);
            self.offset_delta = 0;
        }
        let kept = std::mem::replace(&mut self.direction, direction);
        self.goto_match(term, None);
        self.direction = kept;
        // Restart edits of the query from this match.
        if let Some(focused) = &self.focused {
            self.origin = match self.direction {
                Direction::Right => *focused.start(),
                Direction::Left => *focused.end(),
            };
        }
    }

    /// Enter in vi mode: the cursor stays on the match, n and N go on.
    fn confirm(&mut self, term: &mut Term<impl EventListener>) {
        if self.focused.is_none() {
            self.goto_match(term, None);
        }
        self.editing = false;
        self.focused = None;
    }

    /// Esc: in vi mode back to where the search started, otherwise the
    /// focused match becomes the selection. The search is over either way.
    pub fn cancel(mut self, term: &mut Term<impl EventListener>) {
        if term.mode().contains(TermMode::VI) {
            self.reset(term);
        } else if let Some(found) = self.focused.take() {
            let mut selection = Selection::new(SelectionType::Simple, *found.start(), Side::Left);
            selection.update(*found.end(), Side::Right);
            term.selection = Some(selection);
        }
    }

    /// n and N in vi mode: the next match from the cursor, in the search's
    /// direction or against it.
    fn vi_next(&mut self, term: &mut Term<impl EventListener>, forward: bool) {
        let Some(regex) = &mut self.regex else {
            return;
        };
        let direction = if forward {
            self.direction
        } else {
            self.direction.opposite()
        };
        let cursor = term.vi_mode_cursor.point;
        let origin = match direction {
            Direction::Right => cursor.add(term, Boundary::None, 1),
            Direction::Left => cursor.sub(term, Boundary::None, 1),
        };
        if let Some(found) = term.search_next(regex, origin, direction, Side::Left, None) {
            term.vi_goto_point(*found.start());
        }
    }

    /// The matches in view, and the focused one if its text still matches:
    /// output moves the text, not the match.
    pub fn visible<T>(&mut self, term: &Term<T>) -> (Vec<Match>, Option<Match>) {
        let Some(regex) = &mut self.regex else {
            return (Vec::new(), None);
        };
        let top = Line(-(term.grid().display_offset() as i32));
        let bottom = top + term.bottommost_line();
        let mut start = term.line_search_left(Point::new(top, Column(0)));
        let mut end = term.line_search_right(Point::new(bottom, Column(0)));
        start.line = start.line.max(top - VISIBLE_MARGIN);
        end.line = end.line.min(bottom + VISIBLE_MARGIN);
        let matches: Vec<Match> = RegexIter::new(start, end, Direction::Right, term, regex)
            .skip_while(|m| m.end().line < top)
            .take_while(|m| m.start().line <= bottom)
            .collect();
        // Checked on its own: a backward search can focus a match that
        // overlaps one found going forward, and it may be out of view.
        if let Some(focused) = &self.focused
            && term
                .regex_search_right(regex, *focused.start(), *focused.end())
                .as_ref()
                != Some(focused)
        {
            self.focused = None;
        }
        (matches, self.focused.clone())
    }
}
