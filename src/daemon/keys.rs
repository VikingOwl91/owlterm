//! Turns UI key events into the bytes a program on the PTY expects. Living in
//! the daemon means it can follow the pane's modes (application cursor keys).

use crate::proto::{Key, Mods, NamedKey};

pub fn encode(key: &Key, mods: Mods, app_cursor: bool) -> Vec<u8> {
    match key {
        Key::Text(text) => {
            let mut out = Vec::with_capacity(text.len() + 1);
            if mods.alt {
                out.push(0x1b);
            }
            out.extend_from_slice(text.as_bytes());
            out
        }
        Key::Named(named) => named_key(*named, mods, app_cursor),
    }
}

/// xterm modifier parameter: 1 + shift + 2*alt + 4*ctrl.
fn modifier_param(mods: Mods) -> u8 {
    1 + mods.shift as u8 + 2 * mods.alt as u8 + 4 * mods.ctrl as u8
}

fn named_key(key: NamedKey, mods: Mods, app_cursor: bool) -> Vec<u8> {
    let m = modifier_param(mods);
    let alt = |bytes: &[u8]| {
        let mut out = if mods.alt { vec![0x1b] } else { Vec::new() };
        out.extend_from_slice(bytes);
        out
    };
    // CSI 1;m X when modified, SS3 X or CSI X otherwise.
    let cursor = |c: char| {
        if m > 1 {
            format!("\x1b[1;{m}{c}").into_bytes()
        } else if app_cursor {
            format!("\x1bO{c}").into_bytes()
        } else {
            format!("\x1b[{c}").into_bytes()
        }
    };
    let tilde = |n: u8| {
        if m > 1 {
            format!("\x1b[{n};{m}~").into_bytes()
        } else {
            format!("\x1b[{n}~").into_bytes()
        }
    };
    match key {
        NamedKey::Enter => alt(b"\r"),
        NamedKey::Backspace if mods.ctrl => alt(b"\x08"),
        NamedKey::Backspace => alt(b"\x7f"),
        NamedKey::Tab if mods.shift => b"\x1b[Z".to_vec(),
        NamedKey::Tab => alt(b"\t"),
        NamedKey::Escape => alt(b"\x1b"),
        NamedKey::Up => cursor('A'),
        NamedKey::Down => cursor('B'),
        NamedKey::Right => cursor('C'),
        NamedKey::Left => cursor('D'),
        NamedKey::Home => cursor('H'),
        NamedKey::End => cursor('F'),
        NamedKey::Insert => tilde(2),
        NamedKey::Delete => tilde(3),
        NamedKey::PageUp => tilde(5),
        NamedKey::PageDown => tilde(6),
        NamedKey::F(n @ 1..=4) => {
            let c = (b'P' + n - 1) as char;
            if m > 1 {
                format!("\x1b[1;{m}{c}").into_bytes()
            } else {
                format!("\x1bO{c}").into_bytes()
            }
        }
        NamedKey::F(n @ 5..=12) => tilde([15, 17, 18, 19, 20, 21, 23, 24][(n - 5) as usize]),
        NamedKey::F(_) => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONE: Mods = Mods {
        ctrl: false,
        alt: false,
        shift: false,
    };

    #[test]
    fn text_and_alt() {
        assert_eq!(encode(&Key::Text("\x03".into()), NONE, false), b"\x03");
        assert_eq!(
            encode(&Key::Text("x".into()), Mods { alt: true, ..NONE }, false),
            b"\x1bx"
        );
    }

    #[test]
    fn cursor_keys_follow_mode() {
        let up = Key::Named(NamedKey::Up);
        assert_eq!(encode(&up, NONE, false), b"\x1b[A");
        assert_eq!(encode(&up, NONE, true), b"\x1bOA");
        assert_eq!(encode(&up, Mods { ctrl: true, ..NONE }, true), b"\x1b[1;5A");
    }

    #[test]
    fn misc() {
        assert_eq!(encode(&Key::Named(NamedKey::Enter), NONE, false), b"\r");
        assert_eq!(
            encode(&Key::Named(NamedKey::Backspace), NONE, false),
            b"\x7f"
        );
        assert_eq!(
            encode(
                &Key::Named(NamedKey::Tab),
                Mods {
                    shift: true,
                    ..NONE
                },
                false
            ),
            b"\x1b[Z"
        );
        assert_eq!(
            encode(&Key::Named(NamedKey::Delete), NONE, false),
            b"\x1b[3~"
        );
        assert_eq!(encode(&Key::Named(NamedKey::F(1)), NONE, false), b"\x1bOP");
        assert_eq!(
            encode(&Key::Named(NamedKey::F(12)), NONE, false),
            b"\x1b[24~"
        );
    }
}
