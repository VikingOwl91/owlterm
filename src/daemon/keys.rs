//! Turns UI key events into the bytes a program on the PTY expects. Living in
//! the daemon means it can follow the pane's modes: application cursor keys
//! and the kitty keyboard protocol
//! (<https://sw.kovidgoyal.net/kitty/keyboard-protocol/>).

use crate::proto::{Key, KeyAction, KeyInput, Mods, NamedKey};

/// The pane state key encoding depends on.
#[derive(Clone, Copy, Debug, Default)]
pub struct Modes {
    /// DECCKM: unmodified cursor keys send SS3 instead of CSI.
    pub app_cursor: bool,
    /// The kitty keyboard protocol's progressive enhancement flags.
    pub kitty: u8,
}

pub const DISAMBIGUATE: u8 = 1;
pub const EVENT_TYPES: u8 = 2;
pub const ALTERNATE_KEYS: u8 = 4;
pub const ALL_KEYS: u8 = 8;
pub const ASSOCIATED_TEXT: u8 = 16;

pub fn encode(input: &KeyInput, modes: Modes) -> Vec<u8> {
    if modes.kitty != 0 {
        return kitty(input, modes.kitty);
    }
    if input.action == KeyAction::Release {
        return Vec::new();
    }
    legacy(input, modes.app_cursor)
}

fn legacy(input: &KeyInput, app_cursor: bool) -> Vec<u8> {
    let mods = input.mods;
    match input.key {
        Key::Char(_) => {
            let mut out = Vec::with_capacity(input.text.len() + 1);
            if mods.alt && !input.text.is_empty() {
                out.push(0x1b);
            }
            out.extend_from_slice(input.text.as_bytes());
            out
        }
        Key::Named(named) => named_key(named, mods, app_cursor),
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
        NamedKey::Tab if mods.shift => alt(b"\x1b[Z"),
        NamedKey::Tab => alt(b"\t"),
        NamedKey::Escape => alt(b"\x1b"),
        NamedKey::Up => cursor('A'),
        NamedKey::Down => cursor('B'),
        NamedKey::Right => cursor('C'),
        NamedKey::Left => cursor('D'),
        NamedKey::Home => cursor('H'),
        NamedKey::End => cursor('F'),
        NamedKey::Begin => cursor('E'),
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
        _ => Vec::new(),
    }
}

// Modifier bits of the kitty protocol. Hyper and meta are not tracked.
const SHIFT: u32 = 1;
const ALT: u32 = 2;
const CTRL: u32 = 4;
const SUPER: u32 = 8;
const CAPS_LOCK: u32 = 64;
const NUM_LOCK: u32 = 128;
const LOCKS: u32 = CAPS_LOCK | NUM_LOCK;

fn kitty_mods(m: Mods) -> u32 {
    let bit = |on: bool, bit: u32| if on { bit } else { 0 };
    bit(m.shift, SHIFT)
        | bit(m.alt, ALT)
        | bit(m.ctrl, CTRL)
        | bit(m.logo, SUPER)
        | bit(m.caps_lock, CAPS_LOCK)
        | bit(m.num_lock, NUM_LOCK)
}

/// The text a key types, as the protocol reports it: none while Ctrl, Alt
/// or Super is held, and never control characters.
fn typed_text(input: &KeyInput) -> Option<&str> {
    let m = input.mods;
    let text = input.text.as_str();
    let control = |c: char| c < ' ' || ('\x7f'..='\u{9f}').contains(&c);
    (input.action != KeyAction::Release
        && !(m.ctrl || m.alt || m.logo)
        && !text.is_empty()
        && !text.chars().any(control))
    .then_some(text)
}

pub fn is_modifier(key: Key) -> bool {
    use NamedKey::*;
    matches!(
        key,
        Key::Named(
            LeftShift
                | LeftControl
                | LeftAlt
                | LeftSuper
                | LeftHyper
                | LeftMeta
                | RightShift
                | RightControl
                | RightAlt
                | RightSuper
                | RightHyper
                | RightMeta
                | IsoLevel3Shift
                | IsoLevel5Shift
                | CapsLock
                | NumLock
                | ScrollLock
        )
    )
}

fn kitty(input: &KeyInput, flags: u8) -> Vec<u8> {
    let all = flags & ALL_KEYS != 0;
    let report_action = flags & EVENT_TYPES != 0 && input.action != KeyAction::Press;
    if input.action == KeyAction::Release && flags & EVENT_TYPES == 0 {
        return Vec::new();
    }
    if is_modifier(input.key) && !all {
        return Vec::new();
    }
    let mods = kitty_mods(input.mods);
    // Lock keys never make a key report itself as an escape code.
    let held = mods & !LOCKS;
    if !all {
        match input.key {
            Key::Named(NamedKey::Enter | NamedKey::Tab | NamedKey::Backspace) if !input.keypad => {
                // Kept as legacy bytes so a shell stays usable after a
                // program that set the mode dies.
                if held == 0 {
                    return match input.action {
                        KeyAction::Release => Vec::new(),
                        _ => legacy(input, false),
                    };
                }
                if flags & (DISAMBIGUATE | EVENT_TYPES) == 0 {
                    return legacy(input, false);
                }
            }
            Key::Char(_) => {
                // Text is sent as text, repeats too; releases have none.
                if let Some(text) = typed_text(input)
                    && held & !SHIFT == 0
                {
                    return text.as_bytes().to_vec();
                }
                if flags & DISAMBIGUATE == 0 && !report_action {
                    return legacy(input, false);
                }
            }
            Key::Named(NamedKey::Escape) if flags & DISAMBIGUATE == 0 && !report_action => {
                return legacy(input, false);
            }
            Key::Named(_) => {}
        }
    }
    escape_code(input, flags, mods, report_action)
}

/// The key's number and the final byte of its escape code.
fn key_code(input: &KeyInput, flags: u8) -> (u32, char) {
    use NamedKey::*;
    if input.keypad
        && flags & (DISAMBIGUATE | ALL_KEYS) != 0
        && let Some(code) = keypad_code(input.key)
    {
        return (code, 'u');
    }
    match input.key {
        Key::Char(c) => (c as u32, 'u'),
        Key::Named(named) => match named {
            Enter => (13, 'u'),
            Tab => (9, 'u'),
            Backspace => (127, 'u'),
            Escape => (27, 'u'),
            Up => (1, 'A'),
            Down => (1, 'B'),
            Right => (1, 'C'),
            Left => (1, 'D'),
            Begin => (1, 'E'),
            End => (1, 'F'),
            Home => (1, 'H'),
            Insert => (2, '~'),
            Delete => (3, '~'),
            PageUp => (5, '~'),
            PageDown => (6, '~'),
            F(1) => (1, 'P'),
            F(2) => (1, 'Q'),
            F(3) => (13, '~'),
            F(4) => (1, 'S'),
            F(n @ 5..=12) => ([15, 17, 18, 19, 20, 21, 23, 24][(n - 5) as usize], '~'),
            F(n) => (57376 + u32::from(n.clamp(13, 35)) - 13, 'u'),
            CapsLock => (57358, 'u'),
            ScrollLock => (57359, 'u'),
            NumLock => (57360, 'u'),
            PrintScreen => (57361, 'u'),
            Pause => (57362, 'u'),
            Menu => (57363, 'u'),
            LeftShift => (57441, 'u'),
            LeftControl => (57442, 'u'),
            LeftAlt => (57443, 'u'),
            LeftSuper => (57444, 'u'),
            LeftHyper => (57445, 'u'),
            LeftMeta => (57446, 'u'),
            RightShift => (57447, 'u'),
            RightControl => (57448, 'u'),
            RightAlt => (57449, 'u'),
            RightSuper => (57450, 'u'),
            RightHyper => (57451, 'u'),
            RightMeta => (57452, 'u'),
            IsoLevel3Shift => (57453, 'u'),
            IsoLevel5Shift => (57454, 'u'),
        },
    }
}

fn keypad_code(key: Key) -> Option<u32> {
    use NamedKey::*;
    Some(match key {
        Key::Char(c @ '0'..='9') => 57399 + (c as u32 - '0' as u32),
        Key::Char('.') => 57409,
        Key::Char('/') => 57410,
        Key::Char('*') => 57411,
        Key::Char('-') => 57412,
        Key::Char('+') => 57413,
        Key::Named(Enter) => 57414,
        Key::Char('=') => 57415,
        Key::Char(',') => 57416,
        Key::Named(Left) => 57417,
        Key::Named(Right) => 57418,
        Key::Named(Up) => 57419,
        Key::Named(Down) => 57420,
        Key::Named(PageUp) => 57421,
        Key::Named(PageDown) => 57422,
        Key::Named(Home) => 57423,
        Key::Named(End) => 57424,
        Key::Named(Insert) => 57425,
        Key::Named(Delete) => 57426,
        // Begin keeps its CSI E form.
        _ => return None,
    })
}

/// `CSI key:shifted ; mods:action ; text final`, leaving out what is empty.
fn escape_code(input: &KeyInput, flags: u8, mods: u32, report_action: bool) -> Vec<u8> {
    let (code, last) = key_code(input, flags);
    let text = (flags & ASSOCIATED_TEXT != 0 && last == 'u')
        .then(|| typed_text(input))
        .flatten();
    let shifted = input.shifted.filter(|&s| {
        flags & ALTERNATE_KEYS != 0 && mods & SHIFT != 0 && last == 'u' && s as u32 != code
    });
    let mut out = String::from("\x1b[");
    let mods_field = mods != 0 || report_action;
    if code != 1 || mods_field || text.is_some() {
        out += &code.to_string();
    }
    if let Some(s) = shifted {
        out += &format!(":{}", s as u32);
    }
    if mods_field || text.is_some() {
        out.push(';');
    }
    if mods_field {
        out += &(mods + 1).to_string();
    }
    if report_action {
        out += if input.action == KeyAction::Repeat {
            ":2"
        } else {
            ":3"
        };
    }
    if let Some(text) = text {
        let codes: Vec<String> = text.chars().map(|c| (c as u32).to_string()).collect();
        out += &format!(";{}", codes.join(":"));
    }
    out.push(last);
    out.into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONE: Mods = Mods {
        ctrl: false,
        alt: false,
        shift: false,
        logo: false,
        caps_lock: false,
        num_lock: false,
    };
    const CTRL_: Mods = Mods { ctrl: true, ..NONE };
    const SHIFT_: Mods = Mods {
        shift: true,
        ..NONE
    };
    const ALT_: Mods = Mods { alt: true, ..NONE };

    fn named(key: NamedKey, mods: Mods) -> KeyInput {
        KeyInput::press(Key::Named(key), mods)
    }

    fn typed(key: char, shifted: Option<char>, mods: Mods, text: &str) -> KeyInput {
        KeyInput {
            shifted,
            text: text.into(),
            ..KeyInput::press(Key::Char(key), mods)
        }
    }

    fn with(input: KeyInput, action: KeyAction) -> KeyInput {
        let text = if action == KeyAction::Release {
            String::new()
        } else {
            input.text
        };
        KeyInput {
            action,
            text,
            ..input
        }
    }

    fn enc(input: &KeyInput, kitty: u8) -> String {
        let bytes = encode(
            input,
            Modes {
                app_cursor: false,
                kitty,
            },
        );
        String::from_utf8(bytes).unwrap()
    }

    fn legacy_enc(input: &KeyInput, app_cursor: bool) -> Vec<u8> {
        encode(
            input,
            Modes {
                app_cursor,
                kitty: 0,
            },
        )
    }

    #[test]
    fn text_and_alt() {
        assert_eq!(legacy_enc(&typed('c', None, CTRL_, "\x03"), false), b"\x03");
        assert_eq!(legacy_enc(&typed('x', None, ALT_, "x"), false), b"\x1bx");
    }

    #[test]
    fn cursor_keys_follow_mode() {
        let up = named(NamedKey::Up, NONE);
        assert_eq!(legacy_enc(&up, false), b"\x1b[A");
        assert_eq!(legacy_enc(&up, true), b"\x1bOA");
        assert_eq!(legacy_enc(&named(NamedKey::Up, CTRL_), true), b"\x1b[1;5A");
    }

    #[test]
    fn misc() {
        assert_eq!(legacy_enc(&named(NamedKey::Enter, NONE), false), b"\r");
        assert_eq!(
            legacy_enc(&named(NamedKey::Backspace, NONE), false),
            b"\x7f"
        );
        assert_eq!(legacy_enc(&named(NamedKey::Tab, SHIFT_), false), b"\x1b[Z");
        let alt_shift = Mods {
            alt: true,
            ..SHIFT_
        };
        assert_eq!(
            legacy_enc(&named(NamedKey::Tab, alt_shift), false),
            b"\x1b\x1b[Z"
        );
        assert_eq!(
            legacy_enc(&named(NamedKey::Delete, NONE), false),
            b"\x1b[3~"
        );
        assert_eq!(legacy_enc(&named(NamedKey::F(1), NONE), false), b"\x1bOP");
        assert_eq!(
            legacy_enc(&named(NamedKey::F(12), NONE), false),
            b"\x1b[24~"
        );
        let release = with(typed('a', None, NONE, "a"), KeyAction::Release);
        assert_eq!(legacy_enc(&release, false), b"");
    }

    // Expected bytes come from kitty 0.51's own encoder
    // (kitty.fast_data_types.encode_key_for_tty), cross-checked with the spec.

    #[test]
    fn kitty_disambiguate() {
        let a = typed('a', Some('A'), NONE, "a");
        assert_eq!(enc(&a, 1), "a");
        assert_eq!(enc(&typed('a', Some('A'), SHIFT_, "A"), 1), "A");
        assert_eq!(enc(&typed('a', Some('A'), CTRL_, "\x01"), 1), "\x1b[97;5u");
        assert_eq!(enc(&typed('a', Some('A'), ALT_, "a"), 1), "\x1b[97;3u");
        assert_eq!(enc(&typed('i', Some('I'), CTRL_, "\t"), 1), "\x1b[105;5u");
        assert_eq!(enc(&typed(' ', None, CTRL_, "\0"), 1), "\x1b[32;5u");
        assert_eq!(enc(&named(NamedKey::Escape, NONE), 1), "\x1b[27u");
        assert_eq!(enc(&named(NamedKey::Enter, NONE), 1), "\r");
        assert_eq!(enc(&named(NamedKey::Enter, SHIFT_), 1), "\x1b[13;2u");
        assert_eq!(enc(&named(NamedKey::Tab, NONE), 1), "\t");
        assert_eq!(enc(&named(NamedKey::Tab, SHIFT_), 1), "\x1b[9;2u");
        assert_eq!(enc(&named(NamedKey::Backspace, NONE), 1), "\x7f");
        assert_eq!(enc(&named(NamedKey::Up, NONE), 1), "\x1b[A");
        assert_eq!(enc(&named(NamedKey::Up, CTRL_), 1), "\x1b[1;5A");
        assert_eq!(enc(&named(NamedKey::F(1), NONE), 1), "\x1b[P");
        assert_eq!(enc(&named(NamedKey::F(3), NONE), 1), "\x1b[13~");
        assert_eq!(enc(&named(NamedKey::F(13), NONE), 1), "\x1b[57376u");
        let caps = Mods {
            caps_lock: true,
            ..NONE
        };
        assert_eq!(enc(&typed('a', Some('A'), caps, "A"), 1), "A");
        assert_eq!(enc(&named(NamedKey::Escape, caps), 1), "\x1b[27;65u");
        // Shift+1: the key is 1, whatever it types.
        assert_eq!(enc(&typed('1', Some('!'), SHIFT_, "!"), 1), "!");
        assert_eq!(
            enc(
                &typed(
                    '1',
                    Some('!'),
                    Mods {
                        ctrl: true,
                        ..SHIFT_
                    },
                    "!"
                ),
                1
            ),
            "\x1b[49;6u"
        );
        // Modifier keys are reported only with ALL_KEYS.
        assert_eq!(enc(&named(NamedKey::LeftShift, SHIFT_), 1), "");
    }

    #[test]
    fn kitty_keypad() {
        let num = Mods {
            num_lock: true,
            ..NONE
        };
        let kp = |key, text: &str| KeyInput {
            keypad: true,
            text: text.into(),
            ..KeyInput::press(key, num)
        };
        assert_eq!(enc(&kp(Key::Char('1'), "1"), 1), "1");
        assert_eq!(
            enc(&kp(Key::Named(NamedKey::Enter), "\r"), 1),
            "\x1b[57414;129u"
        );
        assert_eq!(enc(&kp(Key::Char('1'), "1"), 8), "\x1b[57400;129u");
        assert_eq!(legacy_enc(&kp(Key::Char('1'), "1"), false), b"1");
        assert_eq!(
            legacy_enc(&kp(Key::Named(NamedKey::Enter), "\r"), false),
            b"\r"
        );
    }

    #[test]
    fn kitty_event_types() {
        let a = typed('a', Some('A'), NONE, "a");
        assert_eq!(enc(&a, 2), "a");
        assert_eq!(enc(&with(a.clone(), KeyAction::Repeat), 3), "a");
        let ctrl_a = typed('a', Some('A'), CTRL_, "\x01");
        assert_eq!(enc(&with(ctrl_a, KeyAction::Repeat), 3), "\x1b[97;5:2u");
        assert_eq!(enc(&with(a.clone(), KeyAction::Release), 2), "\x1b[97;1:3u");
        assert_eq!(enc(&with(a, KeyAction::Release), 1), "");
        let bs = named(NamedKey::Backspace, NONE);
        assert_eq!(enc(&bs, 3), "\x7f");
        assert_eq!(enc(&with(bs.clone(), KeyAction::Repeat), 3), "\x7f");
        assert_eq!(enc(&with(bs, KeyAction::Release), 3), "");
        let up = named(NamedKey::Up, NONE);
        assert_eq!(enc(&with(up, KeyAction::Release), 3), "\x1b[1;1:3A");
    }

    #[test]
    fn kitty_alternates_and_all_keys() {
        let shift_a = typed('a', Some('A'), SHIFT_, "A");
        assert_eq!(enc(&shift_a, 5), "A");
        assert_eq!(enc(&shift_a, 8), "\x1b[97;2u");
        assert_eq!(enc(&shift_a, 12), "\x1b[97:65;2u");
        assert_eq!(enc(&typed('a', Some('A'), NONE, "a"), 8), "\x1b[97u");
        assert_eq!(enc(&named(NamedKey::Enter, NONE), 8), "\x1b[13u");
        assert_eq!(enc(&named(NamedKey::LeftShift, SHIFT_), 8), "\x1b[57441;2u");
        assert_eq!(enc(&named(NamedKey::Up, NONE), 8), "\x1b[A");
    }

    #[test]
    fn kitty_associated_text() {
        assert_eq!(enc(&typed('a', Some('A'), NONE, "a"), 24), "\x1b[97;;97u");
        assert_eq!(
            enc(&typed('a', Some('A'), SHIFT_, "A"), 24),
            "\x1b[97;2;65u"
        );
        assert_eq!(enc(&typed('a', Some('A'), CTRL_, "\x01"), 24), "\x1b[97;5u");
        let shift_a = typed('a', Some('A'), SHIFT_, "A");
        assert_eq!(
            enc(&with(shift_a.clone(), KeyAction::Repeat), 31),
            "\x1b[97:65;2:2;65u"
        );
        assert_eq!(
            enc(&with(shift_a, KeyAction::Release), 31),
            "\x1b[97:65;2:3u"
        );
    }
}
