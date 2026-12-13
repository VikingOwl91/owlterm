//! Windows under a pointer: clicks, drags and the wheel, on the
//! compositor without a screen that `window.rs` uses. They run when
//! asked to, as those do:
//!
//! ```sh
//! OWLTERM_E2E_COMPOSITOR=cage cargo test --test pointer -- --ignored
//! ```

#![cfg(feature = "wayland")]

mod common;

use common::pointer::Pointer;
use common::{Scratch, eventually};

/// The window's padding, where no config says otherwise.
const PADDING: u32 = 4;

/// A pixel in a cell of pane 1, which fills the window: `tenths` of the
/// cell's width from its left edge, at half its height. A selection
/// takes a cell from its middle on, so a drag starts left of that and
/// ends right of it. Good near the left and the top: the cells are a
/// whole number of pixels wide, and what the window has left over is not
/// known here.
fn cell(scratch: &Scratch, pointer: &Pointer, (col, tenths): (u32, u32), row: u32) -> (u32, u32) {
    let (width, height) = pointer.size();
    let (cols, rows) = scratch.size(1);
    let x = PADDING + (10 * col + tenths) * (width - 2 * PADDING) / (10 * cols);
    let y = PADDING + (2 * row + 1) * (height - 2 * PADDING) / (2 * rows);
    (x, y)
}

/// The row of pane 1 that shows `line`, and nothing else.
fn row_of(scratch: &Scratch, line: &str) -> u32 {
    eventually(&format!("a row with {line}"), || {
        let shown = scratch.dump(1);
        shown.lines().position(|l| l == line).map(|row| row as u32)
    })
}

/// Pastes at the prompt, after `echo got-`, and waits for what came. A
/// copy goes to the window by way of the daemon, and a paste that
/// overtook it brings nothing: then once more. Only for the first copy
/// in a window: after another, a paste too early brings the one before.
fn pasted(scratch: &Scratch, display: &common::Display, expected: &str) {
    display.types("echo got-");
    scratch.shows(1, "$ echo got-");
    let first = &expected[..1];
    eventually("the paste", || {
        display.presses(&["ctrl", "shift"], "v");
        let since = std::time::Instant::now();
        while since.elapsed() < std::time::Duration::from_secs(1) {
            if scratch.dump(1).contains(&format!("$ echo got-{first}")) {
                return Some(());
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        None
    });
    display.presses(&[], "Return");
    let answer = format!("got-{expected}");
    scratch.line(1, |line| (line == answer).then_some(()));
}

#[test]
#[ignore = "starts a compositor: OWLTERM_E2E_COMPOSITOR=cage and --ignored"]
fn a_click_gives_a_pane_the_focus() {
    let scratch = Scratch::new();
    let _daemon = scratch.daemon(&[]);
    let display = scratch.display();
    let mut pointer = display.pointer();
    let _window = display.typing();
    scratch.ok(&["ctl", "split", "right"]);
    eventually("the split", || (scratch.panes() == [1, 2]).then_some(()));
    assert_eq!(scratch.focused(), 2);

    let (width, height) = pointer.size();
    pointer.clicks((width / 4, height / 2), 1);
    eventually("the focus on the left", || {
        (scratch.focused() == 1).then_some(())
    });
    pointer.clicks((3 * width / 4, height / 2), 1);
    eventually("the focus on the right", || {
        (scratch.focused() == 2).then_some(())
    });
    // And the keys go where the focus is.
    display.types("echo $((6*7))-right");
    display.presses(&[], "Return");
    scratch.shows(2, "42-right");
}

#[test]
#[ignore = "starts a compositor: OWLTERM_E2E_COMPOSITOR=cage and --ignored"]
fn the_wheel_scrolls_the_history() {
    let scratch = Scratch::new();
    let _daemon = scratch.daemon(&[]);
    let display = scratch.display();
    let mut pointer = display.pointer();
    let _window = display.typing();
    let (_, rows) = scratch.size(1);
    scratch.send(1, "seq 1 500\\n");
    scratch.shows(1, "500");
    let bottom = 500 - (rows - 2);
    let top = |fits: &dyn Fn(u32) -> bool| {
        eventually("the view to move", || {
            let shown = scratch.dump(1);
            let first = shown.lines().next()?.parse::<u32>().ok()?;
            fits(first).then_some(first)
        })
    };
    assert_eq!(top(&|_| true), bottom);

    pointer.moves(cell(&scratch, &pointer, (5, 5), 5));
    pointer.wheel(-2);
    let up = top(&|first| first < bottom);
    assert!(up > bottom - rows, "two clicks went from {bottom} to {up}");
    pointer.wheel(-1);
    top(&|first| first < up);
    pointer.wheel(3);
    top(&|first| first == bottom);
}

#[test]
#[ignore = "starts a compositor: OWLTERM_E2E_COMPOSITOR=cage and --ignored"]
fn a_drag_selects_what_a_copy_takes() {
    let scratch = Scratch::new();
    let _daemon = scratch.daemon(&[]);
    let display = scratch.display();
    let mut pointer = display.pointer();
    let _window = display.typing();
    scratch.send(1, "echo zebra-$((6*7)) and more\\n");
    let row = row_of(&scratch, "zebra-42 and more");

    // From the z to the 2: eight cells.
    let from = cell(&scratch, &pointer, (0, 2), row);
    let to = cell(&scratch, &pointer, (7, 8), row);
    pointer.drags(from, to);
    display.presses(&["ctrl", "shift"], "c");
    pasted(&scratch, &display, "zebra-42");
}

/// Clicks `times` in the second word of a line and copies: `expected`
/// is what a paste brings. One selection for each window: `pasted`
/// counts on a clipboard that was empty before.
fn clicks_select(times: u32, expected: &str) {
    let scratch = Scratch::new();
    let _daemon = scratch.daemon(&[]);
    let display = scratch.display();
    let mut pointer = display.pointer();
    let _window = display.typing();
    scratch.send(1, "echo zebra $((6*7))-times over\\n");
    let row = row_of(&scratch, "zebra 42-times over");
    let at = cell(&scratch, &pointer, (10, 5), row);
    pointer.clicks(at, times);
    display.presses(&["ctrl", "shift"], "c");
    pasted(&scratch, &display, expected);
}

#[test]
#[ignore = "starts a compositor: OWLTERM_E2E_COMPOSITOR=cage and --ignored"]
fn two_clicks_select_a_word() {
    clicks_select(2, "42-times");
}

#[test]
#[ignore = "starts a compositor: OWLTERM_E2E_COMPOSITOR=cage and --ignored"]
fn three_clicks_select_a_line() {
    clicks_select(3, "zebra 42-times over");
}

#[test]
#[ignore = "starts a compositor: OWLTERM_E2E_COMPOSITOR=cage and --ignored"]
fn a_click_takes_the_message_away() {
    let scratch = Scratch::new();
    let _daemon = scratch.daemon(&[]);
    let display = scratch.display();
    let mut pointer = display.pointer();
    let _window = display.typing();
    let (cols, rows) = scratch.size(1);

    // A mistake in the config puts a message on a line at the top.
    let config = scratch.file("config/owlterm/config.toml");
    std::fs::create_dir(config.parent().unwrap()).unwrap();
    std::fs::write(&config, "[font]\nfamliy = \"x\"\n").unwrap();
    eventually("the message", || {
        (scratch.size(1) == (cols, rows - 1)).then_some(())
    });
    pointer.clicks((pointer.size().0 / 2, PADDING + 2), 1);
    eventually("the message to go", || {
        (scratch.size(1) == (cols, rows)).then_some(())
    });
}

#[test]
#[ignore = "starts a compositor: OWLTERM_E2E_COMPOSITOR=cage and --ignored"]
fn ctrl_and_a_click_open_a_link() {
    use std::os::unix::fs::PermissionsExt;
    let scratch = Scratch::new();
    // In place of xdg-open: it writes down what it was asked to open.
    let asked = scratch.file("opened");
    let stand_in = scratch.file("bin/xdg-open");
    let script = format!("#!/bin/sh\necho \"$1\" >> {}\n", asked.display());
    std::fs::write(&stand_in, script).unwrap();
    std::fs::set_permissions(&stand_in, std::fs::Permissions::from_mode(0o755)).unwrap();

    let _daemon = scratch.daemon(&[]);
    let display = scratch.display();
    let mut pointer = display.pointer();
    let _window = display.typing();
    scratch.send(1, "echo see https://example.com/$((6*7)) there\\n");
    let row = row_of(&scratch, "see https://example.com/42 there");
    let link = cell(&scratch, &pointer, (10, 5), row);
    let opened = || std::fs::read_to_string(&asked).unwrap_or_default();

    // A click alone opens nothing: the shell has answered since, and
    // the stand-in was not asked.
    pointer.clicks(link, 1);
    scratch.send(1, "echo $((6*7))-clicked\\n");
    scratch.shows(1, "42-clicked");
    assert_eq!(opened(), "");
    // With Ctrl held it does. When the window knows of the key is not to
    // be seen from here, so: click until it has.
    display.holds("ctrl", || {
        eventually("the link to open", || {
            pointer.clicks(link, 1);
            let since = std::time::Instant::now();
            while since.elapsed() < std::time::Duration::from_millis(300) {
                if !opened().is_empty() {
                    return Some(());
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            None
        })
    });
    let opened = opened();
    assert!(
        opened.lines().all(|line| line == "https://example.com/42"),
        "{opened}"
    );
    // Ctrl is up again: what is typed now is typed plainly.
    display.types("echo $((6*7))-after");
    display.presses(&[], "Return");
    scratch.shows(1, "42-after");
}
