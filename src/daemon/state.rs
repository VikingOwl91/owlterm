//! A terminal saved to bytes and built again from them, for a daemon that
//! replaces itself (`reload.rs`). The screens and their history are kept
//! in the engine's own form; what the engine keeps to itself (modes,
//! colours, the cursor style) is set again the way a program sets it, with
//! escape sequences.
//!
//! Not kept: the selection, vi mode, tab stops other than every eighth
//! column, the scroll region, character sets and all of the kitty keyboard
//! stack but its top.

use alacritty_terminal::event::EventListener;
use alacritty_terminal::grid::{Cursor, Dimensions, Grid};
use alacritty_terminal::index::{Column, Line, Point};
use alacritty_terminal::term::cell::Cell;
use alacritty_terminal::term::{Config, Term, TermMode};
use alacritty_terminal::vte::ansi::{CursorShape, CursorStyle, NamedColor, Processor};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

use super::pane::{Size, UNSET_CURSOR, kitty_flags};
use crate::proto;

/// The form of a saved terminal. The engine's grid is part of it, so a
/// new engine version that changes how a grid serialises needs a new
/// number here: `a_saved_terminal_stays_put` fails until it has one.
pub const FORMAT: u32 = 1;

/// The form this daemon says its terminals have, and saves them as. It
/// is `FORMAT`: only a test of a reload into another form says otherwise.
static SAID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(FORMAT);

pub fn said() -> u32 {
    SAID.load(std::sync::atomic::Ordering::Relaxed)
}

/// Has this daemon claim another form than it has: the binary it reloads
/// into, which is the same, then reads another one than it finds.
#[cfg(debug_assertions)]
pub fn says(form: u32) {
    SAID.store(form, std::sync::atomic::Ordering::Relaxed);
}

/// A cursor: where it is and how it writes.
#[derive(Serialize, Deserialize)]
struct Pen {
    line: i32,
    column: usize,
    /// The colours and attributes in effect.
    template: Cell,
    wrap: bool,
}

impl Pen {
    fn of(cursor: &Cursor<Cell>) -> Pen {
        Pen {
            line: cursor.point.line.0,
            column: cursor.point.column.0,
            template: cursor.template.clone(),
            wrap: cursor.input_needs_wrap,
        }
    }

    /// The cursor, within a grid of `lines` by `columns`.
    fn cursor(self, lines: usize, columns: usize) -> Cursor<Cell> {
        let line = self.line.clamp(0, lines as i32 - 1);
        Cursor {
            point: Point::new(Line(line), Column(self.column.min(columns - 1))),
            template: self.template,
            input_needs_wrap: self.wrap,
            ..Cursor::default()
        }
    }
}

/// A screen as it is written.
#[derive(Serialize)]
struct ScreenOut<'a> {
    grid: &'a Grid<Cell>,
    cursor: Pen,
    saved: Pen,
    /// The kitty keyboard flags in effect on it.
    keyboard: u8,
}

impl ScreenOut<'_> {
    fn of(grid: &Grid<Cell>, mode: TermMode) -> ScreenOut<'_> {
        ScreenOut {
            grid,
            cursor: Pen::of(&grid.cursor),
            saved: Pen::of(&grid.saved_cursor),
            keyboard: kitty_flags(mode),
        }
    }
}

/// A screen as it is read: the same fields.
#[derive(Deserialize)]
struct ScreenIn {
    grid: Grid<Cell>,
    cursor: Pen,
    saved: Pen,
    keyboard: u8,
}

#[derive(Serialize)]
struct Out<'a> {
    primary: ScreenOut<'a>,
    /// The alternate screen, while a program shows it.
    alt: Option<ScreenOut<'a>>,
    mode: u32,
    /// The cursor style a program chose, as DECSCUSR numbers it.
    style: Option<u8>,
    /// The colours programs set: index and `0xrrggbb`.
    colors: Vec<(u16, u32)>,
}

#[derive(Deserialize)]
struct In {
    primary: ScreenIn,
    alt: Option<ScreenIn>,
    mode: u32,
    style: Option<u8>,
    colors: Vec<(u16, u32)>,
}

/// The modes a program sets with a sequence, and those sequences: on,
/// off. Every mode but the alternate screen and the kitty keyboard flags,
/// which come with their screens, and vi mode, which is not kept.
const MODES: [(TermMode, &str, &str); 16] = [
    (TermMode::SHOW_CURSOR, "\x1b[?25h", "\x1b[?25l"),
    (TermMode::APP_CURSOR, "\x1b[?1h", "\x1b[?1l"),
    (TermMode::APP_KEYPAD, "\x1b=", "\x1b>"),
    (TermMode::MOUSE_REPORT_CLICK, "\x1b[?1000h", "\x1b[?1000l"),
    (TermMode::BRACKETED_PASTE, "\x1b[?2004h", "\x1b[?2004l"),
    (TermMode::SGR_MOUSE, "\x1b[?1006h", "\x1b[?1006l"),
    (TermMode::MOUSE_MOTION, "\x1b[?1003h", "\x1b[?1003l"),
    (TermMode::LINE_WRAP, "\x1b[?7h", "\x1b[?7l"),
    (TermMode::LINE_FEED_NEW_LINE, "\x1b[20h", "\x1b[20l"),
    (TermMode::ORIGIN, "\x1b[?6h", "\x1b[?6l"),
    (TermMode::INSERT, "\x1b[4h", "\x1b[4l"),
    (TermMode::FOCUS_IN_OUT, "\x1b[?1004h", "\x1b[?1004l"),
    (TermMode::MOUSE_DRAG, "\x1b[?1002h", "\x1b[?1002l"),
    (TermMode::UTF8_MOUSE, "\x1b[?1005h", "\x1b[?1005l"),
    (TermMode::ALTERNATE_SCROLL, "\x1b[?1007h", "\x1b[?1007l"),
    (TermMode::URGENCY_HINTS, "\x1b[?1042h", "\x1b[?1042l"),
];

/// The DECSCUSR number of a style a program can choose.
fn style_number(style: CursorStyle) -> Option<u8> {
    let steady = match style.shape {
        CursorShape::Block => 2,
        CursorShape::Underline => 4,
        CursorShape::Beam => 6,
        _ => return None,
    };
    Some(steady - u8::from(style.blinking))
}

/// The terminal as bytes. It is left as it was, but for the selection,
/// which is dropped while a program shows the alternate screen.
/// `unfinished` output goes behind it, where images that do not know it
/// do not look: that keeps the form as it is.
pub fn save<T: EventListener>(term: &mut Term<T>, unfinished: &[u8]) -> Result<Vec<u8>> {
    let mode = *term.mode();
    let style = Some(term.cursor_style())
        .filter(|style| *style != UNSET_CURSOR)
        .and_then(style_number);
    let colors = (0..alacritty_terminal::term::color::COUNT)
        .filter_map(|i| {
            let rgb = term.colors()[i]?;
            let packed = u32::from(rgb.r) << 16 | u32::from(rgb.g) << 8 | u32::from(rgb.b);
            Some((i as u16, packed))
        })
        .collect();
    // The engine shows one screen at a time. The alternate one is small
    // and copied; leaving it shows the primary one, which is not copied
    // for the history it has.
    let alt = mode
        .contains(TermMode::ALT_SCREEN)
        .then(|| term.grid().clone());
    if alt.is_some() {
        term.swap_alt();
    }
    let out = Out {
        primary: ScreenOut::of(term.grid(), *term.mode()),
        alt: alt.as_ref().map(|grid| ScreenOut::of(grid, mode)),
        mode: mode.bits(),
        style,
        colors,
    };
    let bytes = postcard::to_stdvec(&out);
    // Entering the alternate screen again clears it: put the copy back.
    if let Some(grid) = alt {
        term.swap_alt();
        *term.grid_mut() = grid;
    }
    let mut bytes = bytes?;
    bytes.extend_from_slice(unfinished);
    Ok(bytes)
}

/// Puts a saved screen into the one the terminal shows.
fn show<T: EventListener>(term: &mut Term<T>, parser: &mut Processor, screen: ScreenIn) {
    let (lines, columns) = (screen.grid.screen_lines(), screen.grid.columns());
    *term.grid_mut() = screen.grid;
    term.grid_mut().saved_cursor = screen.saved.cursor(lines, columns);
    term.grid_mut().cursor = screen.cursor.cursor(lines, columns);
    if screen.keyboard != 0 {
        parser.advance(term, format!("\x1b[>{}u", screen.keyboard).as_bytes());
    }
}

/// A terminal from `bytes` of `save`, keeping `history` lines at least as
/// the saved one did, and the unfinished output.
pub fn restore<T: EventListener>(
    bytes: &[u8],
    history: usize,
    listener: T,
) -> Result<(Term<T>, Vec<u8>)> {
    let (saved, unfinished): (In, _) = postcard::take_from_bytes(bytes)?;
    let grid = &saved.primary.grid;
    let (cols, rows) = (grid.columns(), grid.screen_lines());
    ensure!(
        (2..=usize::from(proto::MAX_COLS)).contains(&cols)
            && (1..=usize::from(proto::MAX_ROWS)).contains(&rows),
        "a saved screen of {cols}x{rows}"
    );
    if let Some(alt) = &saved.alt {
        let alt = (alt.grid.columns(), alt.grid.screen_lines());
        ensure!(alt == (cols, rows), "screens of two sizes");
    }
    let size = Size {
        cols: cols as u16,
        rows: rows as u16,
    };
    let config = Config {
        kitty_keyboard: true,
        default_cursor_style: UNSET_CURSOR,
        scrolling_history: history,
        ..Config::default()
    };
    let mut term = Term::new(config, &size, listener);
    let mut parser: Processor = Processor::new();

    let mode = TermMode::from_bits_truncate(saved.mode);
    // Modes first: some move the cursor, which the screens then place.
    let mut modes = String::new();
    for (flag, on, off) in MODES {
        modes.push_str(if mode.contains(flag) { on } else { off });
    }
    if let Some(style) = saved.style {
        modes.push_str(&format!("\x1b[{style} q"));
    }
    for (index, rgb) in saved.colors {
        let (r, g, b) = (rgb >> 16 & 0xff, rgb >> 8 & 0xff, rgb & 0xff);
        let spec = format!("rgb:{r:02x}/{g:02x}/{b:02x}");
        let named = |color: NamedColor| index == color as u16;
        if index < 256 {
            modes.push_str(&format!("\x1b]4;{index};{spec}\x1b\\"));
        } else if named(NamedColor::Foreground) {
            modes.push_str(&format!("\x1b]10;{spec}\x1b\\"));
        } else if named(NamedColor::Background) {
            modes.push_str(&format!("\x1b]11;{spec}\x1b\\"));
        } else if named(NamedColor::Cursor) {
            modes.push_str(&format!("\x1b]12;{spec}\x1b\\"));
        }
    }
    parser.advance(&mut term, modes.as_bytes());

    show(&mut term, &mut parser, saved.primary);
    if let Some(alt) = saved.alt {
        term.swap_alt();
        show(&mut term, &mut parser, alt);
    }
    Ok((term, unfinished.to_vec()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use alacritty_terminal::grid::Scroll;

    struct Quiet;
    impl EventListener for Quiet {}

    fn term(cols: u16, rows: u16, history: usize) -> Term<Quiet> {
        let config = Config {
            kitty_keyboard: true,
            default_cursor_style: UNSET_CURSOR,
            scrolling_history: history,
            ..Config::default()
        };
        Term::new(config, &Size { cols, rows }, Quiet)
    }

    fn feed(term: &mut Term<Quiet>, text: &str) {
        Processor::<alacritty_terminal::vte::ansi::StdSyncHandler>::new()
            .advance(term, text.as_bytes());
    }

    /// Every cell of the screen and the history, with the cursor.
    fn content(term: &Term<Quiet>) -> (Vec<Cell>, Point, usize) {
        let grid = term.grid();
        let top = -(grid.history_size() as i32);
        let cells = (top..grid.screen_lines() as i32)
            .flat_map(|line| (0..grid.columns()).map(move |col| (line, col)))
            .map(|(line, col)| grid[Line(line)][Column(col)].clone())
            .collect();
        (cells, grid.cursor.point, grid.display_offset())
    }

    #[test]
    fn a_terminal_comes_back_as_it_was() {
        let mut before = term(20, 4, 100);
        // History, a wrapped line, wide and combining characters, a link,
        // a coloured curly underline, colours and a style in effect.
        let mut text = String::new();
        for i in 0..30 {
            text.push_str(&format!("\x1b[3{}mline {i}\x1b[0m\r\n", i % 8));
        }
        text.push_str("a line that is longer than the twenty columns\r\n");
        text.push_str("\x1b]8;;https://example.org\x1b\\link\x1b]8;;\x1b\\ ");
        text.push_str("\x1b[4:3m\x1b[58:2::255:0:0mcurly\x1b[0m 漢字 e\u{301}\r\n");
        text.push_str("\x1b]4;1;rgb:12/34/56\x1b\\\x1b]11;rgb:00/00/80\x1b\\");
        text.push_str("\x1b[?2004h\x1b[?1000h\x1b[?1006h\x1b[?25l\x1b[5 q\x1b[>5u");
        text.push_str("\x1b[1;32mprompt ");
        feed(&mut before, &text);
        before.scroll_display(Scroll::Delta(3));

        let bytes = save(&mut before, b"").unwrap();
        let (mut after, _) = restore(&bytes, 100, Quiet).unwrap();
        assert!(content(&after) == content(&before), "the content differs");
        assert_eq!(after.mode(), before.mode());
        assert_eq!(after.cursor_style(), before.cursor_style());
        assert_eq!(after.colors()[1], before.colors()[1]);
        let background = NamedColor::Background as usize;
        assert_eq!(after.colors()[background], before.colors()[background]);
        assert_eq!(after.colors()[2], None);
        // Saving left the terminal alone.
        assert_eq!(save(&mut before, b"").unwrap(), bytes);

        // And it goes on from there: in the same colours, into the same
        // history, at any size.
        for term in [&mut before, &mut after] {
            feed(term, "typed\r\nmore\r\n");
            term.resize(Size { cols: 11, rows: 7 });
        }
        assert!(content(&after) == content(&before), "they part ways");
    }

    #[test]
    fn the_alternate_screen_comes_back_over_the_primary_one() {
        let mut before = term(20, 4, 100);
        feed(&mut before, "one\r\ntwo\r\nthree\r\nfour\r\nshell$ vim");
        feed(
            &mut before,
            "\x1b[>1u\x1b[?1049h\x1b[>13u\x1b[2;3Hfull screen",
        );
        let alt = content(&before);
        let bytes = save(&mut before, b"").unwrap();
        assert!(content(&before) == alt, "saving changed the screen");
        assert_eq!(save(&mut before, b"").unwrap(), bytes);

        let (mut after, _) = restore(&bytes, 100, Quiet).unwrap();
        assert!(content(&after) == alt);
        assert_eq!(after.mode(), before.mode());
        assert_eq!(kitty_flags(*after.mode()), 13);
        // Leaving it shows the shell's screen, history and keyboard flags.
        for term in [&mut before, &mut after] {
            feed(term, "\x1b[?1049l");
        }
        assert!(content(&after) == content(&before));
        assert_eq!(after.grid().history_size(), 1);
        assert_eq!(after.mode(), before.mode());
        assert_eq!(kitty_flags(*after.mode()), 1);
    }

    #[test]
    fn every_mode_a_program_sets_comes_back() {
        // Each one on its own, set and unset: the engine starts with some.
        let kept: TermMode = MODES.iter().fold(TermMode::NONE, |all, m| all | m.0);
        for (flag, on, off) in MODES {
            for sequence in [on, off] {
                let mut before = term(10, 3, 0);
                feed(&mut before, sequence);
                let bytes = save(&mut before, b"").unwrap();
                let (after, _) = restore(&bytes, 0, Quiet).unwrap();
                assert_eq!(after.mode(), before.mode(), "{flag:?} after {sequence:?}");
            }
        }
        // A mode of a newer engine needs a line in `MODES`, or a reason
        // here why it is not kept.
        let apart = TermMode::ALT_SCREEN | TermMode::VI | TermMode::KITTY_KEYBOARD_PROTOCOL;
        assert_eq!(TermMode::all() - TermMode::ANY, TermMode::NONE);
        let known = (kept | apart).bits();
        assert_eq!(known, (1 << 23) - 1, "a mode bit nobody restores");
    }

    #[test]
    fn a_saved_terminal_stays_put() {
        // The bytes of the smallest terminal with one character in it. A
        // change here is a change of the form: raise `FORMAT`.
        let mut tiny = term(2, 1, 0);
        feed(&mut tiny, "a");
        let bytes = save(&mut tiny, b"").unwrap();
        assert_eq!(FORMAT, 1, "new form, new bytes below");
        assert_eq!(bytes, GOLDEN, "{bytes:?}");
    }

    const GOLDEN: &[u8] = &[
        1, 2, 1, 97, 0, 16, 0, 17, 0, 0, 1, 32, 0, 16, 0, 17, 0, 0, 1, 0, 1, 1, 2, 1, 0, 0, 0, 1,
        1, 32, 0, 16, 0, 17, 0, 0, 0, 0, 0, 1, 32, 0, 16, 0, 17, 0, 0, 0, 0, 0, 129, 129, 10, 0, 0,
    ];

    #[test]
    fn unfinished_output_goes_behind_the_terminal() {
        let mut tiny = term(2, 1, 0);
        feed(&mut tiny, "a");
        let bytes = save(&mut tiny, b"\x1b[3").unwrap();
        assert_eq!(bytes, [GOLDEN, b"\x1b[3"].concat());
        // As an image from before reads it.
        postcard::from_bytes::<In>(&bytes).unwrap();
        assert_eq!(restore(&bytes, 0, Quiet).unwrap().1, b"\x1b[3");
    }

    #[test]
    fn what_is_no_saved_terminal_is_refused() {
        assert!(restore(b"", 0, Quiet).is_err());
        assert!(restore(&[0xff; 64], 0, Quiet).is_err());
        let mut tiny = term(2, 1, 0);
        let bytes = save(&mut tiny, b"").unwrap();
        assert!(restore(&bytes[..bytes.len() - 1], 0, Quiet).is_err());
    }
}
