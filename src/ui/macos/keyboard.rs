//! macOS virtual keycode, modifier, `option_as_alt`, and control-byte mapping.

use crate::proto::{Key, Mods, NamedKey};
use crate::ui::config::OptionAsAlt;

/// IOKit device-dependent modifier masks reported in `NSEvent.modifierFlags`.
pub const NX_DEVICELALTKEYMASK: usize = 0x0000_0020;
pub const NX_DEVICERALTKEYMASK: usize = 0x0000_0040;

/// Returns whether the currently held Option key(s) should be treated as
/// Alt/Meta instead of composing international layout characters.
pub fn option_is_alt(mode: OptionAsAlt, raw_flags: usize) -> bool {
    let left = raw_flags & NX_DEVICELALTKEYMASK != 0;
    let right = raw_flags & NX_DEVICERALTKEYMASK != 0;
    match mode {
        OptionAsAlt::None => false,
        OptionAsAlt::Left => left,
        OptionAsAlt::Right => right,
        OptionAsAlt::Both => left || right,
    }
}

/// Maps a macOS virtual keycode to a `NamedKey` and whether it belongs to the
/// numeric keypad.
pub fn named_key(keycode: u16) -> Option<(NamedKey, bool)> {
    use NamedKey::*;
    Some(match keycode {
        0x24 => (Enter, false),
        0x4C => (Enter, true),
        0x30 => (Tab, false),
        0x33 => (Backspace, false),
        0x75 => (Delete, false),
        0x35 => (Escape, false),
        0x7E => (Up, false),
        0x7D => (Down, false),
        0x7B => (Left, false),
        0x7C => (Right, false),
        0x73 => (Home, false),
        0x77 => (End, false),
        0x74 => (PageUp, false),
        0x79 => (PageDown, false),
        0x72 => (Insert, false),
        0x47 => (NumLock, true),
        0x39 => (CapsLock, false),
        0x38 => (LeftShift, false),
        0x3C => (RightShift, false),
        0x3B => (LeftControl, false),
        0x3E => (RightControl, false),
        0x3A => (LeftAlt, false),
        0x3D => (RightAlt, false),
        0x37 => (LeftSuper, false),
        0x36 => (RightSuper, false),
        0x7A => (F(1), false),
        0x78 => (F(2), false),
        0x63 => (F(3), false),
        0x76 => (F(4), false),
        0x60 => (F(5), false),
        0x61 => (F(6), false),
        0x62 => (F(7), false),
        0x64 => (F(8), false),
        0x65 => (F(9), false),
        0x6D => (F(10), false),
        0x67 => (F(11), false),
        0x6F => (F(12), false),
        0x69 => (F(13), false),
        0x6B => (F(14), false),
        0x71 => (F(15), false),
        0x6A => (F(16), false),
        0x40 => (F(17), false),
        0x4F => (F(18), false),
        0x50 => (F(19), false),
        0x5A => (F(20), false),
        _ => return None,
    })
}

/// Whether `keycode` is on the numeric keypad (digits and operators).
#[cfg(target_os = "macos")]
pub fn is_keypad(keycode: u16) -> bool {
    matches!(
        keycode,
        0x41 | 0x43 | 0x45 | 0x47 | 0x4B | 0x4C | 0x4E | 0x51..=0x59 | 0x5B | 0x5C
    )
}

/// Explicit ASCII control-byte mapping for `Ctrl+<key>` on macOS, where some
/// international layouts do not produce C0 bytes automatically.
pub fn ctrl_text(key: Key, mods: Mods) -> Option<String> {
    if !mods.ctrl || mods.logo {
        return None;
    }
    let byte = match key {
        Key::Char(' ') | Key::Char('@') | Key::Char('2') => 0x00,
        Key::Char(c) if c.is_ascii_alphabetic() => c.to_ascii_lowercase() as u8 - b'a' + 1,
        Key::Char('[') => 0x1b,
        Key::Char('\\') => 0x1c,
        Key::Char(']') => 0x1d,
        Key::Char('^') | Key::Char('6') => 0x1e,
        Key::Char('_') | Key::Char('-') | Key::Char('/') => 0x1f,
        _ => return None,
    };
    Some(String::from(byte as char))
}

#[cfg(test)]
mod tests {
    use super::*;

    const CTRL: Mods = Mods {
        ctrl: true,
        alt: false,
        shift: false,
        logo: false,
        caps_lock: false,
        num_lock: false,
    };

    #[test]
    fn option_as_alt_respects_left_and_right_keys() {
        assert!(!option_is_alt(OptionAsAlt::None, NX_DEVICELALTKEYMASK));
        assert!(option_is_alt(OptionAsAlt::Left, NX_DEVICELALTKEYMASK));
        assert!(!option_is_alt(OptionAsAlt::Left, NX_DEVICERALTKEYMASK));
        assert!(option_is_alt(OptionAsAlt::Right, NX_DEVICERALTKEYMASK));
        assert!(!option_is_alt(OptionAsAlt::Right, NX_DEVICELALTKEYMASK));
        assert!(option_is_alt(OptionAsAlt::Both, NX_DEVICELALTKEYMASK));
        assert!(option_is_alt(OptionAsAlt::Both, NX_DEVICERALTKEYMASK));
    }

    #[test]
    fn ctrl_text_maps_c0_control_bytes() {
        assert_eq!(ctrl_text(Key::Char('c'), CTRL).as_deref(), Some("\x03"));
        assert_eq!(ctrl_text(Key::Char('C'), CTRL).as_deref(), Some("\x03"));
        assert_eq!(ctrl_text(Key::Char('d'), CTRL).as_deref(), Some("\x04"));
        assert_eq!(ctrl_text(Key::Char(' '), CTRL).as_deref(), Some("\x00"));
        assert_eq!(ctrl_text(Key::Char('['), CTRL).as_deref(), Some("\x1b"));
        assert_eq!(ctrl_text(Key::Char('-'), CTRL).as_deref(), Some("\x1f"));
        assert_eq!(ctrl_text(Key::Char('/'), CTRL).as_deref(), Some("\x1f"));
        assert_eq!(ctrl_text(Key::Char('c'), Mods { logo: true, ..CTRL }), None);
    }

    #[test]
    fn named_key_maps_arrows_and_modifiers() {
        assert_eq!(named_key(0x7E), Some((NamedKey::Up, false)));
        assert_eq!(named_key(0x24), Some((NamedKey::Enter, false)));
        assert_eq!(named_key(0x4C), Some((NamedKey::Enter, true)));
        assert_eq!(named_key(0x3A), Some((NamedKey::LeftAlt, false)));
        assert_eq!(named_key(0x37), Some((NamedKey::LeftSuper, false)));
    }
}
