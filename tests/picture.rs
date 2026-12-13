//! What only the picture shows: colours, the cursor's shape, a window
//! that lets through what is behind it, the line under a link. On the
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

#![cfg(feature = "wayland")]

mod common;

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
