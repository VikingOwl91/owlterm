//! Shows typed text before the daemon answers, over a slow connection.
//!
//! The window guesses what a key does to the line the cursor is on, and the
//! screens that follow say whether that was right. It knows of a program
//! only what it shows, so a guess is shown only after the program has shown
//! text typed just before it: after every Enter, Tab, arrow key, click or
//! anything else that moves the cursor, that has to happen again. At a prompt
//! that shows nothing, as for a password, it never does, and neither does
//! one that shows a mark for each character. That the terminal does
//! not echo would say less: shells turn that off too, and draw what is
//! typed themselves.
//!
//! No screen says which keys it knows of. So a ping follows the keys: once
//! it is answered, the daemon has them, and a moment later the screen must
//! show what they did.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::proto::{
    Cell, Color, FLAG_WIDE, Key, KeyAction, KeyInput, MODE_ALT_SCREEN, MODE_VI, NamedKey, PaneId,
    Screen,
};

/// How long a program has to show a key after the daemon got it.
pub const SETTLE: Duration = Duration::from_millis(250);
/// Answers that take at least this long make guesses worth showing.
const SLOW: Duration = Duration::from_millis(20);
/// The most one answer counts for, as after a gap in the connection.
const LONGEST: Duration = Duration::from_secs(1);

/// What a key does to the line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Put(char),
    /// Backspace, at the end of the line.
    Erase,
    /// Nobody knows.
    Unknown,
}

/// The line the cursor is on, as the last screen or a guess has it.
#[derive(Clone, Debug)]
struct Line {
    row: u16,
    col: usize,
    cells: Vec<Cell>,
}

impl Line {
    /// None where typed text is not guessed: full-screen programs, vi mode,
    /// scrolled text, no cursor.
    fn of(screen: &Screen) -> Option<Line> {
        let cursor = screen.cursor?;
        if screen.modes & (MODE_ALT_SCREEN | MODE_VI) != 0 || screen.offset > 0 {
            return None;
        }
        let cols = usize::from(screen.cols);
        let start = usize::from(cursor.row) * cols;
        let cells = screen.cells.get(start..start + cols)?.to_vec();
        let col = usize::from(cursor.col);
        (col < cols).then_some(Line {
            row: cursor.row,
            col,
            cells,
        })
    }

    /// The text from the cursor on, up to two blanks: the rest of a line
    /// that is edited, or a shell's suggestion, but not a prompt at the
    /// right edge.
    fn rest(&self) -> &[Cell] {
        let rest = &self.cells[self.col..];
        let end = (0..rest.len())
            .find(|&i| rest[i].ch == ' ' && rest.get(i + 1).is_none_or(|next| next.ch == ' '));
        &rest[..end.unwrap_or(rest.len())]
    }

    /// Blanks the text from the cursor on: a suggestion that no longer fits.
    fn cut(&mut self) {
        let end = self.col + self.rest().len();
        self.cells[self.col..end].fill(BLANK);
    }

    /// Does `step`, with typed text in `style`, which began at column
    /// `start`. False if that is not known.
    fn takes(&mut self, step: Step, start: usize, style: Cell) -> bool {
        match step {
            // What the last column does is up to the program.
            Step::Put(ch) if self.col + 1 < self.cells.len() => {
                if self.cells[self.col].ch != ch {
                    self.cut();
                }
                self.cells[self.col] = Cell { ch, ..style };
                self.col += 1;
            }
            // What is before the typed text is not the user's to erase.
            Step::Erase if self.col > start => {
                self.col -= 1;
                self.cut();
                self.cells[self.col] = BLANK;
            }
            _ => return false,
        }
        true
    }

    /// Whether the cursor is at the same place, after the same text.
    fn is_at(&self, other: &Line) -> bool {
        let text = |line: &Line| -> Vec<char> {
            let cells = line.cells.iter().take(line.col);
            cells.map(|cell| cell.ch).collect()
        };
        (self.row, self.col) == (other.row, other.col) && text(self) == text(other)
    }

    /// Whether the text after the cursor moved along with it: `self` came
    /// out of typing in the middle of `before`.
    fn moved_along(&self, before: &Line) -> bool {
        let chars = |cells: &[Cell]| cells.iter().map(|cell| cell.ch).collect::<Vec<_>>();
        let rest = chars(before.rest());
        self.col != before.col && !rest.is_empty() && rest == chars(self.rest())
    }
}

const BLANK: Cell = Cell {
    ch: ' ',
    fg: Color::Fg,
    bg: Color::Bg,
    flags: 0,
};

/// Whether `ch` surely takes one cell and joins no other.
fn is_plain(ch: char) -> bool {
    match ch {
        ' '..='~' | '\u{a1}'..='\u{ac}' | '\u{ae}'..='\u{24f}' => true,
        // Greek and Cyrillic.
        '\u{370}'..='\u{52f}' => ch.is_alphabetic(),
        _ => false,
    }
}

/// Whether a `ch` that appears where one was typed shows that the program
/// shows what is typed. Symbols and x can be marks that hide it.
fn is_telling(ch: char) -> bool {
    ch.is_alphanumeric() && !matches!(ch, 'x' | 'X')
}

/// What one key does, in steps; None if it does nothing.
fn steps(input: &KeyInput) -> Option<Vec<Step>> {
    if input.action == KeyAction::Release || crate::daemon::keys::is_modifier(input.key) {
        return None;
    }
    let mods = input.mods;
    let held = mods.ctrl || mods.alt || mods.logo;
    if input.key == Key::Named(NamedKey::Backspace) && !held && !mods.shift {
        return Some(vec![Step::Erase]);
    }
    // Ctrl and Alt together are AltGr on some keyboards, but then the
    // daemon decides what the program gets.
    if held || input.text.is_empty() || !input.text.chars().all(is_plain) {
        return Some(vec![Step::Unknown]);
    }
    Some(input.text.chars().map(Step::Put).collect())
}

#[derive(Default)]
pub struct Typed {
    /// The window's daemon is reached over QUIC, and the connection stands.
    on: bool,
    /// The focused pane.
    pane: Option<PaneId>,
    /// Of its last screen; None where nothing is guessed.
    line: Option<Line>,
    /// What the keys do that the screen does not show yet, numbered.
    steps: VecDeque<(u64, Step)>,
    last: u64,
    /// The program shows what is typed: guesses can be shown.
    trusted: bool,
    /// The column where typing began.
    start: usize,
    /// How the program draws typed text.
    style: Option<Cell>,
    /// The ping on its way, and the last step sent before it.
    asked: Option<(u64, Instant)>,
    /// The last step the daemon is known to have.
    had: u64,
    /// The last steps of answered pings, and when the screen must show them.
    due: VecDeque<(u64, Instant)>,
    /// How long answers take.
    delay: Option<Duration>,
}

impl Typed {
    pub fn new(on: bool) -> Self {
        Self {
            on,
            ..Self::default()
        }
    }

    /// Another connection, or none for now: nothing known holds for it.
    pub fn reset(&mut self, on: bool) {
        *self = Self::new(on);
    }

    /// `pane` has the focus, and shows `screen` if that is known.
    pub fn focus(&mut self, pane: Option<PaneId>, screen: Option<&Screen>) {
        if self.pane != pane {
            self.pane = pane;
            self.forget();
            self.line = screen.filter(|_| self.on).and_then(Line::of);
            self.start = self.line.as_ref().map_or(0, |line| line.col);
        }
    }

    /// Drops all guesses.
    fn forget(&mut self) {
        self.line = None;
        self.steps.clear();
        self.doubt(0);
    }

    /// Shows no guess until the program shows typed text again, which
    /// begins at column `start`.
    fn doubt(&mut self, start: usize) {
        self.trusted = false;
        self.style = None;
        self.start = start;
    }

    /// A key goes to the daemon. True if a ping is to follow it.
    pub fn key(&mut self, input: &KeyInput, now: Instant) -> bool {
        steps(input).is_some_and(|steps| self.push(steps, now))
    }

    /// Something else goes there that may move the cursor. True if a ping
    /// is to follow it.
    pub fn other(&mut self, now: Instant) -> bool {
        self.push(vec![Step::Unknown], now)
    }

    fn push(&mut self, steps: Vec<Step>, now: Instant) -> bool {
        if self.line.is_none() {
            return false;
        }
        for step in steps {
            self.last += 1;
            self.steps.push_back((self.last, step));
            // Past the end of the line, or before its start.
            if self.after(self.known()).is_none()
                && let Some((_, step)) = self.steps.back_mut()
            {
                *step = Step::Unknown;
            }
        }
        self.ask(now)
    }

    /// Asks for an answer unless one is on its way.
    fn ask(&mut self, now: Instant) -> bool {
        if self.asked.is_some() || self.steps.back().is_none_or(|(id, _)| *id <= self.had) {
            return false;
        }
        self.asked = Some((self.last, now));
        true
    }

    /// The ping is answered. True if another is to be sent, for the keys
    /// since. `SETTLE` from now, `settle` has to be called.
    pub fn answered(&mut self, now: Instant) -> bool {
        let Some((id, at)) = self.asked.take() else {
            return false;
        };
        let took = (now - at).min(LONGEST);
        self.delay = Some(self.delay.map_or(took, |delay| (delay * 7 + took) / 8));
        self.had = id;
        self.due.push_back((id, now + SETTLE));
        self.ask(now)
    }

    /// How many steps there are before the first unknown one.
    fn known(&self) -> usize {
        let unknown = self.steps.iter().position(|(_, s)| *s == Step::Unknown);
        unknown.unwrap_or(self.steps.len())
    }

    /// The line after the first `n` steps, or None if they are not known.
    fn after(&self, n: usize) -> Option<Line> {
        let mut line = self.line.clone()?;
        let style = self.style.unwrap_or(BLANK);
        let mut steps = self.steps.iter().take(n);
        steps
            .all(|(_, step)| line.takes(*step, self.start, style))
            .then_some(line)
    }

    /// `pane` shows `screen` now.
    pub fn screen(&mut self, screen: &Screen, now: Instant) {
        if !self.on || self.pane != Some(screen.pane) {
            return;
        }
        match Line::of(screen) {
            Some(line) => self.compare(line, now),
            None => self.forget(),
        }
    }

    /// Drops the guesses that the screen should show by now and does not.
    pub fn settle(&mut self, now: Instant) {
        if let Some(line) = self.line.clone() {
            self.compare(line, now);
        }
    }

    /// Takes the steps away that `seen`, the line now, shows as done.
    fn compare(&mut self, seen: Line, now: Instant) {
        let mut settled = 0;
        while let Some((id, _)) = self.due.pop_front_if(|(_, at)| *at <= now) {
            settled = id;
        }
        if self.line.is_none() {
            self.doubt(seen.col);
            self.line = Some(seen);
            return;
        }
        loop {
            // The steps that must be done, and those that can be.
            let must = self.steps.iter().take_while(|(id, _)| *id <= settled);
            let must = must.count();
            // The fewest that fit: a letter typed and erased again looks
            // like neither.
            if let Some(done) = self.first_fit(must, &seen) {
                self.done(done, seen);
                return;
            }
            self.doubt(seen.col);
            let known = self.known();
            if known < self.steps.len() {
                self.steps.drain(..=known);
                // Keys that follow may be on the screen already, if this one
                // did nothing.
                if self.first_fit(1, &seen).is_some() {
                    self.start = self.line.as_ref().map_or(0, |line| line.col);
                    continue;
                }
            } else {
                // The others are still on their way, to wherever the cursor
                // is now.
                self.steps.retain(|(id, _)| *id > self.had.max(settled));
            }
            self.line = Some(seen.clone());
        }
    }

    /// The fewest steps, at least `from`, after which the line is `seen`.
    fn first_fit(&self, from: usize, seen: &Line) -> Option<usize> {
        let style = self.style.unwrap_or(BLANK);
        let mut line = self.line.clone()?;
        for n in 0..=self.known() {
            if n > 0 && !line.takes(self.steps[n - 1].1, self.start, style) {
                return None;
            }
            if n >= from && line.is_at(seen) {
                return Some(n);
            }
        }
        None
    }

    /// The first `n` steps have been done, and gave `seen`.
    fn done(&mut self, n: usize, seen: Line) {
        let Some(before) = self.line.take() else {
            return;
        };
        let mut col = before.col;
        for (_, step) in self.steps.drain(..n) {
            match step {
                Step::Put(ch) => {
                    // A program that moves over text that is there, as vi
                    // does on l, has not shown what was typed.
                    if let Some(&new) = seen.cells.get(col)
                        && new.ch == ch
                        && before.cells.get(col) != Some(&new)
                    {
                        self.trusted |= is_telling(ch);
                        self.style = Some(Cell {
                            flags: new.flags & !FLAG_WIDE,
                            ..new
                        });
                    }
                    col += 1;
                }
                Step::Erase => col -= 1,
                Step::Unknown => {}
            }
        }
        if seen.moved_along(&before) {
            self.doubt(seen.col);
        }
        self.line = Some(seen);
    }

    /// `screen` with the guesses, if there are any to show: over a slow
    /// connection, or on one whose daemon is `silent`.
    pub fn over(&self, screen: &Screen, silent: bool) -> Option<Screen> {
        let slow = silent || self.delay.is_some_and(|delay| delay >= SLOW);
        if !slow || !self.trusted || self.pane != Some(screen.pane) {
            return None;
        }
        // Up to where the line ends, or something else is unknown.
        let guess = (1..=self.known()).rev().find_map(|n| self.after(n))?;
        let mut screen = screen.clone();
        let start = usize::from(guess.row) * usize::from(screen.cols);
        let row = screen.cells.get_mut(start..start + guess.cells.len())?;
        row.copy_from_slice(&guess.cells);
        screen.cursor.as_mut()?.col = guess.col as u16;
        Some(screen)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::{Cursor, FLAG_DIM, Mods};

    const ROUND_TRIP: Duration = Duration::from_millis(100);

    /// A program on the other end of a slow connection.
    struct Pane {
        typed: Typed,
        now: Instant,
        screen: Screen,
    }

    impl Pane {
        fn new(line: &str) -> Pane {
            let mut pane = Pane {
                typed: Typed::new(true),
                now: Instant::now(),
                screen: screen(line, 0),
            };
            pane.typed.focus(Some(1), Some(&pane.screen));
            pane
        }

        fn press(&mut self, key: Key, text: &str) {
            let input = KeyInput {
                text: text.into(),
                ..KeyInput::press(key, Mods::default())
            };
            self.typed.key(&input, self.now);
        }

        fn types(&mut self, text: &str) {
            for ch in text.chars() {
                self.press(Key::Char(ch), &ch.to_string());
            }
        }

        fn enter(&mut self) {
            self.press(Key::Named(NamedKey::Enter), "\r");
        }

        fn erase(&mut self) {
            self.press(Key::Named(NamedKey::Backspace), "\x7f");
        }

        /// The daemon answers the ping, and the program has shown nothing.
        fn answers(&mut self) {
            self.now += ROUND_TRIP;
            self.typed.answered(self.now);
        }

        fn settles(&mut self) {
            self.now += SETTLE;
            self.typed.settle(self.now);
        }

        fn shows(&mut self, line: &str) {
            self.gets(screen(line, 0));
        }

        fn gets(&mut self, screen: Screen) {
            self.typed.screen(&screen, self.now);
            self.screen = screen;
        }

        /// The line in the window, with | for the cursor.
        fn seen(&self) -> String {
            let guess = self.typed.over(&self.screen, false);
            let screen = guess.as_ref().unwrap_or(&self.screen);
            let cursor = screen.cursor.unwrap();
            let start = usize::from(cursor.row) * usize::from(screen.cols);
            let row = &screen.cells[start..start + usize::from(screen.cols)];
            let mut line: Vec<char> = row.iter().map(|cell| cell.ch).collect();
            line.insert(usize::from(cursor.col), '|');
            line.iter().collect::<String>().trim_end().to_owned()
        }

        /// At a prompt, after a letter that the shell has shown.
        fn trusted() -> Pane {
            let mut pane = Pane::new("$ |");
            pane.types("e");
            pane.answers();
            pane.shows("$ e|");
            pane
        }
    }

    /// 20 by 3 cells with `line` in `row`: | is the cursor, and what is
    /// between brackets is dim.
    fn screen(line: &str, row: u16) -> Screen {
        let (cols, rows) = (20, 3);
        let mut cells = vec![BLANK; cols * rows];
        let (mut at, mut col, mut flags) = (0, 0, 0);
        for ch in line.chars() {
            match ch {
                '|' => at = col,
                '[' => flags = FLAG_DIM,
                ']' => flags = 0,
                ch => {
                    cells[usize::from(row) * cols + col] = Cell { ch, flags, ..BLANK };
                    col += 1;
                }
            }
        }
        Screen {
            pane: 1,
            cols: cols as u16,
            rows: rows as u16,
            cells,
            wrapped: vec![false; rows],
            cursor: Some(Cursor {
                col: at as u16,
                row,
                shape: None,
                blink: None,
            }),
            title: String::new(),
            offset: 0,
            history: 0,
            modes: 0,
            fg: None,
            bg: None,
            cursor_color: None,
            selection: None,
            spans: Vec::new(),
            links: Vec::new(),
        }
    }

    #[test]
    fn typed_text_shows_once_the_program_has_shown_some() {
        let mut pane = Pane::new("$ |");
        pane.types("ec");
        assert_eq!(pane.seen(), "$ |");
        pane.answers();
        pane.shows("$ e|");
        // The c is still on its way, and so is what follows.
        assert_eq!(pane.seen(), "$ ec|");
        pane.types("ho ü");
        assert_eq!(pane.seen(), "$ echo ü|");
        // Screens from before leave the rest as it is.
        pane.shows("$ ec|");
        pane.shows("$ echo|");
        assert_eq!(pane.seen(), "$ echo ü|");
        pane.shows("$ echo ü|");
        assert_eq!(pane.seen(), "$ echo ü|");
        assert!(pane.typed.steps.is_empty());
    }

    #[test]
    fn a_password_never_shows() {
        let mut pane = Pane::trusted();
        pane.types("x");
        assert_eq!(pane.seen(), "$ ex|");
        pane.enter();
        // Typed ahead, before the program asks.
        pane.types("hun");
        assert_eq!(pane.seen(), "$ ex|");
        pane.shows("Password: |");
        pane.types("ter");
        assert_eq!(pane.seen(), "Password: |");
        for _ in 0..3 {
            pane.answers();
            pane.types("2");
            pane.settles();
            assert_eq!(pane.seen(), "Password: |");
        }
        // At the same place as the prompt before it, too.
        let mut pane = Pane::trusted();
        pane.erase();
        pane.shows("$ |");
        pane.enter();
        pane.types("hunter2");
        for _ in 0..3 {
            assert_eq!(pane.seen(), "$ |");
            pane.answers();
            pane.settles();
        }
    }

    #[test]
    fn a_password_behind_marks_never_shows() {
        for mark in ['*', '•', '●', 'x'] {
            let mut pane = Pane::new("Password: |");
            // With the mark in the password itself.
            let password = format!("{mark}a{mark}{mark}b");
            for n in 1..=password.chars().count() {
                pane.types(&password.chars().nth(n - 1).unwrap().to_string());
                let before = mark.to_string().repeat(n - 1);
                assert_eq!(pane.seen(), format!("Password: {before}|"));
                pane.answers();
                pane.shows(&format!("Password: {before}{mark}|"));
            }
        }
    }

    #[test]
    fn a_program_that_asks_without_enter_is_not_trusted() {
        let mut pane = Pane::trusted();
        pane.shows("Password: |");
        pane.types("hunter2");
        assert_eq!(pane.seen(), "Password: |");
        // Nor one that asks where the cursor was.
        let mut pane = Pane::trusted();
        pane.shows("P: |");
        pane.shows("Q: |");
        pane.types("h");
        assert_eq!(pane.seen(), "Q: |");
    }

    #[test]
    fn a_wrong_guess_goes_with_the_screen_that_differs() {
        let mut pane = Pane::trusted();
        pane.types("gs ");
        assert_eq!(pane.seen(), "$ egs |");
        // The shell puts something else there.
        pane.answers();
        pane.shows("$ egit status |");
        assert_eq!(pane.seen(), "$ egit status |");
        pane.types("a");
        assert_eq!(pane.seen(), "$ egit status |");
    }

    #[test]
    fn a_wrong_guess_goes_without_a_new_screen_too() {
        let mut pane = Pane::trusted();
        pane.types("q");
        assert_eq!(pane.seen(), "$ eq|");
        pane.settles();
        // As long as the daemon may not have it, it stays.
        assert_eq!(pane.seen(), "$ eq|");
        pane.answers();
        assert_eq!(pane.seen(), "$ eq|");
        pane.settles();
        assert_eq!(pane.seen(), "$ e|");
        pane.types("q");
        assert_eq!(pane.seen(), "$ e|");
    }

    #[test]
    fn typed_text_is_erased_but_not_the_prompt() {
        let mut pane = Pane::trusted();
        pane.types("co");
        pane.erase();
        pane.types("h");
        assert_eq!(pane.seen(), "$ ech|");
        pane.shows("$ eco|");
        pane.shows("$ ec|");
        pane.shows("$ ech|");
        assert_eq!(pane.seen(), "$ ech|");
        for _ in 0..5 {
            pane.erase();
        }
        assert_eq!(pane.seen(), "$ |");
        pane.shows("$ |");
        // The first answer is to the ping behind the first key.
        pane.answers();
        pane.answers();
        pane.settles();
        assert_eq!(pane.seen(), "$ |");
        assert!(pane.typed.steps.is_empty());
    }

    #[test]
    fn a_letter_typed_and_erased_again_is_waited_for() {
        let mut pane = Pane::trusted();
        pane.types("a");
        pane.erase();
        pane.types("b");
        // Something else changed: none of them is there yet.
        pane.shows("$ e|     12:00");
        assert_eq!(pane.seen(), "$ eb|    12:00");
        pane.shows("$ ea|    12:00");
        assert_eq!(pane.seen(), "$ eb|    12:00");
    }

    #[test]
    fn full_screen_programs_show_no_guesses() {
        for mode in [MODE_ALT_SCREEN, MODE_VI] {
            let mut pane = Pane::trusted();
            let mut vim = screen("e|", 0);
            vim.modes = mode;
            pane.gets(vim.clone());
            assert!(!pane.typed.other(pane.now), "pinged");
            pane.types("i");
            vim.cells[1].ch = 'i';
            vim.cursor.as_mut().unwrap().col = 2;
            pane.gets(vim);
            pane.types("j");
            assert_eq!(pane.seen(), "ei|");
            // Back at the prompt it starts over.
            pane.shows("$ e|");
            pane.types("c");
            assert_eq!(pane.seen(), "$ e|");
        }
    }

    #[test]
    fn moving_over_text_does_not_count_as_showing_it() {
        // As vi keys do in a shell: l goes one to the right.
        let mut pane = Pane::new("$ |ls -l");
        pane.types("l");
        pane.answers();
        pane.shows("$ l|s -l");
        pane.types("d");
        assert_eq!(pane.seen(), "$ l|s -l");
    }

    #[test]
    fn a_suggestion_is_typed_over_and_a_text_is_not() {
        let mut pane = Pane::new("$ |");
        pane.types("l");
        pane.answers();
        pane.shows("$ l|[s -l]      12:00");
        // It goes on as suggested, then not.
        pane.types("s");
        assert_eq!(pane.seen(), "$ ls| -l      12:00");
        pane.types("x");
        assert_eq!(pane.seen(), "$ lsx|        12:00");
        pane.shows("$ ls|[ -l]      12:00");
        pane.shows("$ lsx|        12:00");
        assert_eq!(pane.seen(), "$ lsx|        12:00");
        // Back into the line: the text there moves along.
        pane.press(Key::Named(NamedKey::Left), "");
        pane.press(Key::Named(NamedKey::Left), "");
        pane.shows("$ l|sx        12:00");
        pane.types("a");
        pane.answers();
        pane.shows("$ la|sx       12:00");
        pane.types("b");
        assert_eq!(pane.seen(), "$ la|sx       12:00");
    }

    #[test]
    fn keys_typed_ahead_are_found_on_the_next_line() {
        let mut pane = Pane::trusted();
        pane.enter();
        pane.types("ls");
        pane.gets(screen("$ |", 1));
        assert_eq!(pane.seen(), "$ |");
        pane.gets(screen("$ l|", 1));
        assert_eq!(pane.seen(), "$ ls|");
    }

    #[test]
    fn the_last_column_is_left_to_the_program() {
        let mut pane = Pane::trusted();
        pane.types("abcdefghijklmnopqrstuvw");
        assert_eq!(pane.seen(), "$ eabcdefghijklmnop|");
        pane.gets(screen("rstuvw|", 1));
        pane.answers();
        pane.settles();
        assert_eq!(pane.seen(), "rstuvw|");
    }

    #[test]
    fn a_quick_daemon_is_waited_for_and_a_silent_one_is_not() {
        let mut pane = Pane::new("$ |");
        for (typed, shown) in [("e", "$ e|"), ("c", "$ ec|")] {
            pane.types(typed);
            pane.now += Duration::from_millis(1);
            pane.typed.answered(pane.now);
            pane.shows(shown);
        }
        pane.types("h");
        assert_eq!(pane.seen(), "$ ec|");
        let guess = pane.typed.over(&pane.screen, true).unwrap();
        assert_eq!(guess.cursor.unwrap().col, 5);
    }

    #[test]
    fn only_a_connection_over_quic_guesses() {
        let mut pane = Pane::trusted();
        for on in [false, true] {
            pane.typed.reset(on);
            pane.typed.focus(Some(1), Some(&pane.screen));
            let input = KeyInput {
                text: "c".into(),
                ..KeyInput::press(Key::Char('c'), Mods::default())
            };
            assert_eq!(pane.typed.key(&input, pane.now), on);
        }
        // One ping at a time, and none for a modifier.
        let shift = KeyInput::press(Key::Named(NamedKey::LeftShift), Mods::default());
        assert!(!pane.typed.key(&shift, pane.now));
        assert_eq!(pane.typed.steps.len(), 1);
        pane.types("d");
        assert!(pane.typed.answered(pane.now));
        assert!(!pane.typed.answered(pane.now));
    }

    #[test]
    fn another_pane_starts_over() {
        let mut pane = Pane::trusted();
        pane.types("c");
        let mut other = screen("$ e|", 0);
        other.pane = 2;
        pane.typed.focus(Some(2), Some(&other));
        assert!(pane.typed.over(&other, false).is_none());
        assert!(pane.typed.over(&pane.screen, false).is_none());
        assert!(pane.typed.steps.is_empty());
    }
}
