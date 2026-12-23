//! What only the picture shows: colours, the cursor's shape, a window
//! that lets through what is behind it, the line under a link, typed text
//! that the daemon does not know of yet. On the
//! compositor without a screen that `window.rs` uses, with grim to take
//! the picture. They run when asked to, as those do:
//!
//! ```sh
//! OWLTERM_E2E_COMPOSITOR=cage cargo test --test picture -- --ignored
//! ```
//!
//! No picture is compared with one kept: the font is another one on
//! another machine. They look at cells that hold no letter, and at
//! colours that the test's config names.

#![cfg(all(feature = "ui", target_os = "linux"))]

mod common;

use std::time::Duration;

use common::slow::Slow;
use common::{Cell, Picture, Scratch, eventually};

const BACKGROUND: u32 = 0x102030;
const FOREGROUND: u32 = 0xf0e0d0;
const BLUE: u32 = 0x2040c0;

/// A config with the colours above, and `more`.
fn colours(background: u32, more: &str) -> String {
    format!(
        "[colors]\nforeground = \"#{FOREGROUND:06x}\"\nbackground = \"#{background:06x}\"\n\
         [colors.normal]\nblue = \"#{BLUE:06x}\"\n{more}"
    )
}

/// Prints a line with four cells on blue from column 4 and four in
/// inverse from column 9, and gives its row.
fn painted(scratch: &Scratch) -> u32 {
    scratch.send(
        1,
        "printf 'pic \\\\033[44m    \\\\033[0m \\\\033[7m    \\\\033[0m end\\\\n'\\n",
    );
    scratch.row_of("pic           end")
}

/// Says what is wrong when a pixel is not of the colour `expected`.
fn is(picture: &Picture, what: &str, at: (u32, u32), expected: u32) -> Result<(), String> {
    let seen = picture.at(at);
    if seen == expected {
        return Ok(());
    }
    Err(format!("{what} is #{seen:06x}, not #{expected:06x}"))
}

#[test]
#[ignore = "starts a compositor: OWLTERM_E2E_COMPOSITOR=cage and --ignored"]
fn the_colours_are_those_of_the_config() {
    let scratch = Scratch::new();
    scratch.config(&colours(BACKGROUND, ""));
    let _daemon = scratch.daemon(&[]);
    let display = scratch.display();
    let _window = display.typing();
    let row = painted(&scratch);
    let output = display.shot().size();
    let cell = |col| scratch.cell(output, col, row).middle();

    let shows = |background: u32| {
        display.sees(|picture| {
            is(picture, "a cell on blue", cell(5), BLUE)?;
            is(picture, "a cell in inverse", cell(10), FOREGROUND)?;
            is(picture, "an empty cell", cell(30), background)
        })
    };
    shows(BACKGROUND);
    // And they follow the file.
    scratch.config(&colours(0x302010, ""));
    shows(0x302010);
}

/// Which parts of a cell are not of the background's colour: its middle,
/// its left edge, its bottom edge.
fn covered(picture: &Picture, cell: Cell) -> (bool, bool, bool) {
    let (x, y) = cell.middle();
    let on = |at| picture.at(at) != BACKGROUND;
    (
        on((x, y)),
        on((cell.x, y)),
        on((x, cell.y + cell.height - 1)),
    )
}

#[test]
#[ignore = "starts a compositor: OWLTERM_E2E_COMPOSITOR=cage and --ignored"]
fn the_cursor_has_the_shape_the_config_names() {
    let scratch = Scratch::new();
    scratch.config(&colours(BACKGROUND, "[cursor]\nstyle = \"block\"\n"));
    let _daemon = scratch.daemon(&[]);
    let display = scratch.display();
    let _window = display.typing();
    // The cursor on the first row, after the prompt.
    scratch.send(1, "clear\\n");
    eventually("an empty pane", || {
        (scratch.dump(1).trim() == "$").then_some(())
    });
    let cursor = scratch.cell(display.shot().size(), 2, 0);

    let shows = |shape: &str, expected: (bool, bool, bool)| {
        display.sees(|picture| {
            let seen = covered(picture, cursor);
            (seen == expected).then_some(()).ok_or(format!(
                "a {shape} covers (middle, left, bottom) {expected:?}, this {seen:?}"
            ))
        })
    };
    shows("block", (true, true, true));
    scratch.config(&colours(BACKGROUND, "[cursor]\nstyle = \"beam\"\n"));
    shows("beam", (false, true, false));
    scratch.config(&colours(BACKGROUND, "[cursor]\nstyle = \"underline\"\n"));
    shows("underline", (false, false, true));
}

#[test]
#[ignore = "starts a compositor: OWLTERM_E2E_COMPOSITOR=cage and --ignored"]
fn a_window_lets_through_what_is_behind_its_background() {
    let scratch = Scratch::new();
    scratch.config(&colours(BACKGROUND, "[window]\nopacity = 0.5\n"));
    let _daemon = scratch.daemon(&[]);
    let display = scratch.display();
    let _window = display.typing();
    let row = painted(&scratch);
    let output = display.shot().size();
    let cell = |col| scratch.cell(output, col, row).middle();

    // Behind the window cage is black: the background gets darker, and
    // what a program coloured stays as it is.
    display.sees(|picture| {
        is(picture, "a cell on blue", cell(5), BLUE)?;
        let seen = picture.at(cell(30));
        let channels = |colour: u32| [colour >> 16 & 0xff, colour >> 8 & 0xff, colour & 0xff];
        let darker = channels(seen)
            .iter()
            .zip(channels(BACKGROUND))
            .all(|(&seen, full)| seen < full);
        darker.then_some(()).ok_or(format!(
            "an empty cell is #{seen:06x}, not darker than #{BACKGROUND:06x}"
        ))
    });
    scratch.config(&colours(BACKGROUND, "[window]\nopacity = 1.0\n"));
    display.sees(|picture| is(picture, "an empty cell", cell(30), BACKGROUND));
}

/// Whether a line goes through the lower half of a cell, from its left
/// edge to its right one. No letter does that.
fn underlined(picture: &Picture, cell: Cell) -> bool {
    let mut rows = cell.y + cell.height / 2..cell.y + cell.height;
    let line = |y| (cell.x..cell.x + cell.width).all(|x| picture.at((x, y)) != BACKGROUND);
    rows.any(line)
}

#[test]
#[ignore = "starts a compositor: OWLTERM_E2E_COMPOSITOR=cage and --ignored"]
fn a_link_under_the_pointer_gets_a_line() {
    let scratch = Scratch::new();
    scratch.config(&colours(BACKGROUND, ""));
    let _daemon = scratch.daemon(&[]);
    let display = scratch.display();
    let mut pointer = display.pointer();
    let _window = display.typing();
    scratch.send(1, "echo see https://example.com/$((6*7)) there\\n");
    let row = scratch.row_of("see https://example.com/42 there");
    let output = pointer.size();
    // The x of example, well away from where the pointer goes.
    let letter = scratch.cell(output, 13, row);

    let shows = |expected: bool| {
        display.sees(|picture| {
            let seen = underlined(picture, letter);
            (seen == expected)
                .then_some(())
                .ok_or(format!("a line under the link: {seen}, not {expected}"))
        })
    };
    pointer.moves(scratch.cell(output, 40, row + 3).middle());
    shows(false);
    pointer.moves(scratch.cell(output, 22, row).middle());
    shows(true);
    pointer.moves(scratch.cell(output, 40, row + 3).middle());
    shows(false);
}

/// The colours of the lines between panes: of the focused pane, and of
/// the others.
const FOCUSED: u32 = 0x5f87d7;
const OTHERS: u32 = 0x6c6c6c;

#[test]
#[ignore = "starts a compositor: OWLTERM_E2E_COMPOSITOR=cage and --ignored"]
fn the_focused_pane_has_thicker_lines() {
    let scratch = Scratch::new();
    scratch.config(&colours(BACKGROUND, ""));
    let _daemon = scratch.daemon(&[]);
    let display = scratch.display();
    let _window = display.typing();
    // 1 | 2
    //   | -
    //   | 3, with the focus
    scratch.ok(&["ctl", "split", "right"]);
    scratch.ok(&["ctl", "split", "down"]);
    eventually("three panes", || {
        (scratch.panes() == [1, 2, 3]).then_some(())
    });
    assert_eq!(scratch.focused(), 3);

    // How many pixels of each colour a line across the window meets, a
    // quarter down, beside pane 2, and three quarters down, beside 3.
    let (width, height) = display.shot().size();
    let across = |picture: &Picture, y: u32| {
        let count = |colour| (0..width).filter(|&x| picture.at((x, y)) == colour).count();
        (count(FOCUSED), count(OTHERS))
    };
    let shows = |beside_2: (usize, usize), beside_3: (usize, usize)| {
        display.sees(|picture| {
            let seen = (across(picture, height / 4), across(picture, 3 * height / 4));
            (seen == (beside_2, beside_3)).then_some(()).ok_or(format!(
                "(focused, others) beside 2 and beside 3: {seen:?}, not {:?}",
                (beside_2, beside_3)
            ))
        })
    };
    // Not by the colour alone: two pixels for the focused pane, one for
    // the others.
    shows((0, 1), (2, 0));
    // And they go along when the keyboard moves the focus.
    display.presses(&["ctrl", "shift"], "Up");
    eventually("the focus on pane 2", || {
        (scratch.focused() == 2).then_some(())
    });
    shows((2, 0), (0, 1));
}

#[test]
#[ignore = "starts a compositor: OWLTERM_E2E_COMPOSITOR=cage and --ignored"]
fn a_window_follows_the_scale_of_its_output() {
    let scratch = Scratch::new();
    scratch.config(&colours(BACKGROUND, "[cursor]\nstyle = \"block\"\n"));
    let _daemon = scratch.daemon(&[]);
    let display = scratch.display();
    if !display.takes_a_scale() {
        return eprintln!("left out: this cage ends when its output is given a scale");
    }
    let mut pointer = display.pointer();
    let _window = display.typing();
    scratch.send(1, "clear; echo see https://example.com/$((6*7)) there\\n");
    let row = scratch.row_of("see https://example.com/42 there");
    let plain = scratch.size(1);
    let output = pointer.size();

    // Twice the scale: the letters are twice as big, and about half as
    // many cells fit. The output has the pixels it had.
    display.scales(2.0);
    let (cols, rows) = eventually("fewer cells", || {
        let size = scratch.size(1);
        (size != plain).then_some(size)
    });
    assert!(
        (plain.0 / 2 - 2..=plain.0 / 2).contains(&cols),
        "{plain:?} to {cols}"
    );
    assert!(
        (plain.1 / 2 - 2..=plain.1 / 2).contains(&rows),
        "{plain:?} to {rows}"
    );
    assert_eq!(display.shot().size(), output);

    // The cursor is a block after the prompt, two rows down. It starts
    // where its cell does, to the pixel: the padding is twice as wide too.
    let prompt = scratch.row_of("$");
    let cursor = scratch.cell_scaled(output, 2, 2, prompt);
    let (x, y) = cursor.middle();
    display.sees(|picture| {
        let colours = [
            (cursor.x - 1, y),
            (cursor.x, y),
            (x, y),
            (cursor.x + cursor.width, y),
        ]
        .map(|at| picture.at(at) != BACKGROUND);
        (colours == [false, true, true, false])
            .then_some(())
            .ok_or(format!("the cursor at {cursor:?} covers {colours:?}"))
    });

    // The pointer is where the compositor says, in the window's own
    // measure: over the link, which gets its line.
    let letter = scratch.cell_scaled(output, 2, 13, row);
    let shows = |expected: bool| {
        display.sees(|picture| {
            let seen = underlined(picture, letter);
            (seen == expected)
                .then_some(())
                .ok_or(format!("a line under the link: {seen}, not {expected}"))
        })
    };
    pointer.moves(scratch.cell_scaled(output, 2, 30, row + 3).middle());
    shows(false);
    pointer.moves(scratch.cell_scaled(output, 2, 22, row).middle());
    shows(true);

    // And back.
    display.scales(1.0);
    eventually("the cells it had", || {
        (scratch.size(1) == plain).then_some(())
    });
}

/// Over a slow connection a window shows typed text before the daemon has
/// it, but none that the program does not show, as a password.
#[test]
#[ignore = "starts a compositor: OWLTERM_E2E_COMPOSITOR=cage and --ignored"]
fn typed_text_shows_before_the_daemon_has_it() {
    let scratch = Scratch::new();
    scratch.config(&colours(BACKGROUND, ""));
    let free = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let addr = free.local_addr().unwrap().to_string();
    drop(free);
    let _daemon = scratch.daemon(&["--listen-quic", &addr]);
    let slow = Slow::new(&addr, Duration::from_millis(30));
    let display = scratch.display();
    let _window = display.window(&["ui", "--no-spawn", "--quic", &slow.addr]);
    scratch.has_sessions(&[(1, 1, 1)]);
    display.reaches(1);
    let output = display.shot().size();
    // A block with nothing in it: the cursor, at the end of the text.
    let cursor_at = |picture: &Picture, col| {
        let at = |col| covered(picture, scratch.cell(output, col, 0));
        if at(col) == (true, true, true) {
            Ok(())
        } else {
            Err(format!("no cursor in column {col}"))
        }
    };
    let first_line = |line: &str| {
        eventually("the first line", || {
            (scratch.dump(1).trim_end() == line).then_some(())
        });
    };

    scratch.send(1, "clear\\n");
    first_line("$");
    // The shell shows this one, so the window goes ahead with the next.
    display.types("e");
    first_line("$ e");
    display.sees(|picture| cursor_at(picture, 3));
    slow.holds(|| {
        display.types("cho");
        display.sees(|picture| cursor_at(picture, 6));
        assert_eq!(scratch.dump(1).trim_end(), "$ e");
        display.presses(&[], "BackSpace");
        display.sees(|picture| cursor_at(picture, 5));
    });
    first_line("$ ech");
    display.sees(|picture| cursor_at(picture, 5));

    let asks = "clear; stty -echo; printf Password:; read p; stty echo; clear; echo $((6*7))-$p";
    display.types(&format!("o; {asks}"));
    display.presses(&[], "Return");
    first_line("Password:");
    display.sees(|picture| cursor_at(picture, 9));
    // With the network as it is, and with what is typed on its way.
    display.types("hun");
    let hidden = || {
        for _ in 0..5 {
            cursor_at(&display.shot(), 9).unwrap();
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    hidden();
    slow.holds(|| {
        display.types("ter");
        hidden();
    });
    display.presses(&[], "Return");
    scratch.shows(1, "42-hunter");
}
