//! Links at a cell of a screen, as under the pointer or the vi cursor: an
//! OSC 8 hyperlink a program set, or else a URL in the text, followed
//! across wrapped rows. The daemon finds them, a window opens them.

use std::ops::Range;
#[cfg(feature = "wayland")]
use std::process::{Command, Stdio};

use crate::proto::{FLAG_WIDE, Screen, SpanKind};

/// Schemes a URL in plain text is recognised by, and the only ones a
/// click or a key opens: a program must not get a `file:` or other
/// handler run by a click on text it printed.
const SCHEMES: [&str; 3] = ["https://", "http://", "mailto:"];

/// Ends a URL in the text, as alacritty's default hint does.
fn stops(c: char) -> bool {
    c.is_whitespace() || c.is_control() || "<>\"`{|}\\^⟨⟩│".contains(c)
}

/// Cells of a screen, as rows and the columns in each.
pub type Cells = Vec<(u16, Range<u16>)>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Link {
    pub target: String,
    /// Where a window underlines it.
    #[cfg_attr(not(feature = "wayland"), allow(dead_code))]
    pub cells: Cells,
}

/// Whether a link to `target` may be opened.
#[cfg(any(feature = "wayland", test))]
pub fn opens(target: &str) -> bool {
    let lower = target.to_ascii_lowercase();
    SCHEMES.iter().any(|s| lower.starts_with(s)) && !target.chars().any(char::is_control)
}

/// Hands `target` to the desktop's handler for its scheme, if it may
/// open; else says why not.
#[cfg(feature = "wayland")]
pub fn open(target: &str) -> Result<(), String> {
    if !opens(target) {
        return Err(format!(
            "not opened: {target:?} (only http, https and mailto links open)"
        ));
    }
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let child = Command::new(opener)
        .arg(target)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    let mut child = child.map_err(|e| format!("could not run {opener}: {e}"))?;
    // Reaped on a thread of its own: the opener can take a while.
    std::thread::spawn(move || child.wait());
    Ok(())
}

/// The link at a cell of `screen`.
pub fn at(screen: &Screen, col: u16, row: u16) -> Option<Link> {
    // A pane's place can be bigger than its screen while it resizes.
    if col >= screen.cols || row >= screen.rows {
        return None;
    }
    hyperlink(screen, col, row).or_else(|| url(screen, col, row))
}

fn hyperlink(screen: &Screen, col: u16, row: u16) -> Option<Link> {
    let index = screen.spans.iter().find_map(|s| match s.kind {
        SpanKind::Link(i) if s.row == row && (s.start..s.end).contains(&col) => Some(i),
        _ => None,
    })?;
    let cells = screen
        .spans
        .iter()
        .filter(|s| s.kind == SpanKind::Link(index))
        .map(|s| (s.row, s.start..s.end))
        .collect();
    Some(Link {
        target: screen.links.get(usize::from(index))?.clone(),
        cells,
    })
}

/// A character of a line of text: where it is and how wide.
struct Char {
    row: u16,
    col: u16,
    ch: char,
    width: u16,
}

fn url(screen: &Screen, col: u16, row: u16) -> Option<Link> {
    let line = logical_line(screen, row);
    // The character at the pointer; on a wide character's spacer, that
    // character.
    let at = line.iter().rposition(|c| (c.row, c.col) <= (row, col))?;
    if stops(line[at].ch) {
        return None;
    }
    let start = line[..at]
        .iter()
        .rposition(|c| stops(c.ch))
        .map_or(0, |i| i + 1);
    let end = line[at..]
        .iter()
        .position(|c| stops(c.ch))
        .map_or(line.len(), |i| at + i);
    let word: Vec<char> = line[start..end].iter().map(|c| c.ch).collect();
    // The last scheme that starts at or before the pointer.
    let lower: String = word.iter().collect::<String>().to_ascii_lowercase();
    let lower: Vec<char> = lower.chars().collect();
    let from = (0..=at - start).rev().find(|&i| {
        SCHEMES.iter().any(|s| {
            let s: Vec<char> = s.chars().collect();
            lower[i..].starts_with(&s) && lower.len() > i + s.len()
        })
    })?;
    let to = trim(&word[from..]) + from;
    if at - start >= to {
        return None;
    }
    let chars = &line[start + from..start + to];
    let mut cells = Cells::new();
    for c in chars {
        match cells.last_mut() {
            Some((r, cols)) if *r == c.row => cols.end = c.col + c.width,
            _ => cells.push((c.row, c.col..c.col + c.width)),
        }
    }
    Some(Link {
        target: chars.iter().map(|c| c.ch).collect(),
        cells,
    })
}

/// How much of `url` is left without the punctuation that more likely
/// ends the sentence around it, and closing brackets it did not open.
fn trim(url: &[char]) -> usize {
    let mut len = url.len();
    while let Some(&last) = url[..len].last() {
        let open = match last {
            ')' => '(',
            ']' => '[',
            '.' | ',' | ':' | ';' | '!' | '?' | '\'' => {
                len -= 1;
                continue;
            }
            _ => break,
        };
        let count = |c: char| url[..len].iter().filter(|&&x| x == c).count();
        if count(last) > count(open) {
            len -= 1;
        } else {
            break;
        }
    }
    len
}

/// The characters of the line `row` is part of, across wrapped rows,
/// without the spacers wide characters leave.
fn logical_line(screen: &Screen, row: u16) -> Vec<Char> {
    let wrapped = |r: u16| screen.wrapped.get(usize::from(r)).copied().unwrap_or(false);
    let mut first = row;
    while first > 0 && wrapped(first - 1) {
        first -= 1;
    }
    let mut last = row;
    while last + 1 < screen.rows && wrapped(last) {
        last += 1;
    }
    let cell =
        |r: u16, c: u16| &screen.cells[usize::from(r) * usize::from(screen.cols) + usize::from(c)];
    let wide = |r: u16, c: u16| cell(r, c).flags & FLAG_WIDE != 0;
    let mut chars = Vec::new();
    for r in first..=last {
        let mut c = 0;
        while c < screen.cols {
            // A wide character that did not fit leaves the row's last
            // cell empty and goes on in the next.
            if c + 1 == screen.cols && r < last && wide(r + 1, 0) {
                break;
            }
            let width = if wide(r, c) { 2 } else { 1 };
            chars.push(Char {
                row: r,
                col: c,
                ch: cell(r, c).ch,
                width,
            });
            c += width;
        }
    }
    chars
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::{Cell, Color, Span};

    /// Rows of `cols` cells; a row ending in `\` wraps into the next, and
    /// `＃` is a wide character.
    fn screen(cols: u16, lines: &[&str]) -> Screen {
        let mut cells = Vec::new();
        let mut wrapped = Vec::new();
        for line in lines {
            let (text, wraps) = match line.strip_suffix('\\') {
                Some(text) => (text, true),
                None => (*line, false),
            };
            wrapped.push(wraps);
            let mut row = Vec::new();
            for ch in text.chars() {
                let wide = ch == '＃';
                row.push(Cell {
                    ch,
                    fg: Color::Fg,
                    bg: Color::Bg,
                    flags: if wide { FLAG_WIDE } else { 0 },
                });
                if wide {
                    row.push(Cell {
                        ch: ' ',
                        fg: Color::Fg,
                        bg: Color::Bg,
                        flags: 0,
                    });
                }
            }
            row.resize(
                usize::from(cols),
                Cell {
                    ch: ' ',
                    fg: Color::Fg,
                    bg: Color::Bg,
                    flags: 0,
                },
            );
            cells.extend(row);
        }
        Screen {
            pane: 1,
            cols,
            rows: lines.len() as u16,
            cells,
            wrapped,
            cursor: None,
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

    fn target(screen: &Screen, col: u16, row: u16) -> Option<String> {
        at(screen, col, row).map(|l| l.target)
    }

    #[test]
    fn urls_in_text() {
        let s = screen(40, &["see https://example.org/a?b=c. ok"]);
        let url = "https://example.org/a?b=c";
        for col in 4..29 {
            assert_eq!(target(&s, col, 0).as_deref(), Some(url), "col {col}");
        }
        // The full stop, the space and the word before are not in it.
        for col in [0, 3, 29, 31] {
            assert_eq!(target(&s, col, 0), None, "col {col}");
        }
        assert_eq!(at(&s, 10, 0).unwrap().cells, [(0, 4..29)]);
    }

    #[test]
    fn brackets_and_quotes_around_urls() {
        let s = screen(
            70,
            &["(https://en.wikipedia.org/wiki/Rust_(language)) 'mailto:a@b.c'"],
        );
        assert_eq!(
            target(&s, 5, 0).as_deref(),
            Some("https://en.wikipedia.org/wiki/Rust_(language)")
        );
        assert_eq!(target(&s, 52, 0).as_deref(), Some("mailto:a@b.c"));
        let s = screen(40, &["<http://x.y/z> \"https://q.r\""]);
        assert_eq!(target(&s, 3, 0).as_deref(), Some("http://x.y/z"));
        assert_eq!(target(&s, 18, 0).as_deref(), Some("https://q.r"));
    }

    #[test]
    fn urls_follow_wrapped_rows_and_wide_characters() {
        let s = screen(10, &["＃ https:/\\", "/a.b/＃c d"]);
        let link = at(&s, 2, 1).unwrap();
        assert_eq!(link.target, "https://a.b/＃c");
        assert_eq!(link.cells, [(0, 3..10), (1, 0..8)]);
        assert_eq!(at(&s, 6, 0), Some(link.clone()));
        // The wide character's spacer belongs to it.
        assert_eq!(at(&s, 6, 1), Some(link));
        assert_eq!(target(&s, 9, 1), None);
        // A wide character that did not fit leaves a spacer at the row's end.
        let s = screen(6, &["http:/\\", "/x.yz\\", "＃"]);
        let link = at(&s, 0, 2).unwrap();
        assert_eq!(link.target, "http://x.yz＃");
        assert_eq!(link.cells, [(0, 0..6), (1, 0..5), (2, 0..2)]);
    }

    #[test]
    fn only_known_schemes() {
        let s = screen(40, &["file:///etc/passwd javascript:x ftp://h"]);
        for col in [2, 22, 35] {
            assert_eq!(target(&s, col, 0), None);
        }
        // A scheme alone is no URL.
        assert_eq!(target(&screen(20, &["https:// x"]), 2, 0), None);
    }

    #[test]
    fn hyperlinks_span_rows_and_win_over_text() {
        let mut s = screen(10, &["click here\\", "ok https:/"]);
        s.links = vec!["file:///tmp/x".into(), "https://a.b".into()];
        for (row, cols) in [(0, 6..10), (1, 0..2)] {
            s.spans.push(Span {
                row,
                start: cols.start,
                end: cols.end,
                kind: SpanKind::Link(1),
            });
        }
        let link = at(&s, 0, 1).unwrap();
        assert_eq!(link.target, "https://a.b");
        assert_eq!(link.cells, [(0, 6..10), (1, 0..2)]);
        assert!(opens(&link.target));
        s.spans[0].kind = SpanKind::Link(0);
        let link = at(&s, 7, 0).unwrap();
        assert_eq!(link.target, "file:///tmp/x");
        assert!(
            !opens(&link.target),
            "a hyperlink can be any scheme; only some open"
        );
    }
}
