//! Turns Wayland key events into protocol key events. The kitty keyboard
//! protocol reports a key by what it types without modifiers, and with
//! Shift, in the current layout: sctk only gives the keysym after
//! modifiers, so this keeps its own copy of the keymap to look those up.

use smithay_client_toolkit::seat::keyboard::{KeyEvent, Keysym, Modifiers};
use xkbcommon::xkb;

use crate::proto::{Key, KeyAction, KeyInput, Mods, NamedKey};

#[derive(Default)]
pub struct Keymap {
    keymap: Option<xkb::Keymap>,
    /// The active layout (xkb group), from the last modifiers event.
    pub group: u32,
}

impl Keymap {
    pub fn set_keymap(&mut self, text: String) {
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        self.keymap = xkb::Keymap::new_from_string(
            &context,
            text,
            xkb::KEYMAP_FORMAT_TEXT_V1,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        );
    }

    /// The keysym a key gives at a shift level in the active layout.
    fn level(&self, raw_code: u32, level: u32) -> Option<Keysym> {
        let keymap = self.keymap.as_ref()?;
        // Wayland sends evdev codes; xkb's are 8 higher.
        let code = xkb::Keycode::new(raw_code + 8);
        keymap
            .key_get_syms_by_level(code, self.group, level)
            .first()
            .copied()
    }

    /// The protocol event for `event`, or `None` for a key the program
    /// should not see: one the protocol cannot name that types nothing, or
    /// a press inside a compose sequence.
    pub fn input(&self, event: &KeyEvent, mods: Modifiers, action: KeyAction) -> Option<KeyInput> {
        let sym = event.keysym;
        // sctk gives a press no text at all while a compose sequence is
        // under way (a dead key, the keys after Compose); the composed
        // character comes with the last key.
        if action != KeyAction::Release && event.utf8.is_none() && !sym.is_modifier_key() {
            return None;
        }
        let keypad = sym.is_keypad_key();
        // Keypad keys change with Num Lock, modifier keys are named by what
        // was pressed, and a key that gives a functional keysym (an arrow
        // on a navigation layer) is that key; any other key is named by
        // what it types unmodified.
        let base = if keypad || sym.is_modifier_key() || named_key(sym).is_some() {
            sym
        } else {
            self.level(event.raw_code, 0).unwrap_or(sym)
        };
        let text = event.utf8.clone().unwrap_or_default();
        let key = match named_key(base) {
            Some(named) => Key::Named(named),
            None => Key::Char(base.key_char().or_else(|| text.chars().next())?),
        };
        let shifted = match key {
            Key::Char(base) if !keypad => self
                .level(event.raw_code, 1)
                .and_then(Keysym::key_char)
                .filter(|&c| c != base && !c.is_control()),
            _ => None,
        };
        let mut mods = self::mods(mods);
        // Wayland sends the modifier state after the key that changes it;
        // the protocol wants a modifier key's own event to include it.
        let down = action != KeyAction::Release;
        match sym {
            Keysym::Shift_L | Keysym::Shift_R => mods.shift = down,
            Keysym::Control_L | Keysym::Control_R => mods.ctrl = down,
            Keysym::Alt_L | Keysym::Alt_R => mods.alt = down,
            Keysym::Super_L | Keysym::Super_R => mods.logo = down,
            _ => {}
        }
        Some(KeyInput {
            key,
            shifted,
            keypad,
            mods,
            action,
            text,
        })
    }
}

pub fn shortcut_key(sym: Keysym) -> Option<Key> {
    if let Some(named) = named_key(sym) {
        return Some(Key::Named(named));
    }
    sym.key_char().map(Key::Char)
}

fn named_key(sym: Keysym) -> Option<NamedKey> {
    use NamedKey::*;
    Some(match sym {
        Keysym::Return | Keysym::KP_Enter => Enter,
        Keysym::BackSpace => Backspace,
        Keysym::Tab | Keysym::ISO_Left_Tab | Keysym::KP_Tab => Tab,
        Keysym::Escape => Escape,
        Keysym::Up | Keysym::KP_Up => Up,
        Keysym::Down | Keysym::KP_Down => Down,
        Keysym::Left | Keysym::KP_Left => Left,
        Keysym::Right | Keysym::KP_Right => Right,
        Keysym::Home | Keysym::KP_Home => Home,
        Keysym::End | Keysym::KP_End => End,
        Keysym::Prior | Keysym::KP_Prior => PageUp,
        Keysym::Next | Keysym::KP_Next => PageDown,
        Keysym::Insert | Keysym::KP_Insert => Insert,
        Keysym::Delete | Keysym::KP_Delete => Delete,
        Keysym::KP_Begin => Begin,
        Keysym::KP_F1 => F(1),
        Keysym::KP_F2 => F(2),
        Keysym::KP_F3 => F(3),
        Keysym::KP_F4 => F(4),
        s if (Keysym::F1.raw()..=Keysym::F35.raw()).contains(&s.raw()) => {
            F((s.raw() - Keysym::F1.raw() + 1) as u8)
        }
        Keysym::Caps_Lock => CapsLock,
        Keysym::Scroll_Lock => ScrollLock,
        Keysym::Num_Lock => NumLock,
        Keysym::Print => PrintScreen,
        Keysym::Pause => Pause,
        Keysym::Menu => Menu,
        Keysym::Shift_L => LeftShift,
        Keysym::Control_L => LeftControl,
        Keysym::Alt_L => LeftAlt,
        Keysym::Super_L => LeftSuper,
        Keysym::Hyper_L => LeftHyper,
        Keysym::Meta_L => LeftMeta,
        Keysym::Shift_R => RightShift,
        Keysym::Control_R => RightControl,
        Keysym::Alt_R => RightAlt,
        Keysym::Super_R => RightSuper,
        Keysym::Hyper_R => RightHyper,
        Keysym::Meta_R => RightMeta,
        Keysym::ISO_Level3_Shift => IsoLevel3Shift,
        Keysym::ISO_Level5_Shift => IsoLevel5Shift,
        _ => return None,
    })
}

pub fn mods(m: Modifiers) -> Mods {
    Mods {
        ctrl: m.ctrl,
        alt: m.alt,
        shift: m.shift,
        logo: m.logo,
        caps_lock: m.caps_lock,
        num_lock: m.num_lock,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two layouts, as `setxkbmap us,de` gives them: group 0 is us.
    fn keymap() -> Keymap {
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let keymap = xkb::Keymap::new_from_names(
            &context,
            "",
            "",
            "us,de",
            "",
            None,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
        .expect("xkeyboard-config with us and de layouts");
        let mut ours = Keymap::default();
        ours.set_keymap(keymap.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1));
        ours
    }

    fn event(raw_code: u32, keysym: Keysym, text: &str) -> KeyEvent {
        KeyEvent {
            time: 0,
            raw_code,
            keysym,
            utf8: Some(text.into()),
        }
    }

    const SHIFT: Modifiers = Modifiers {
        ctrl: false,
        alt: false,
        shift: true,
        caps_lock: false,
        logo: false,
        num_lock: false,
    };

    // evdev codes: 2 is the 1 key, 12 the key right of 0, 21 Y (Z on de),
    // 79 keypad 1, 42 left Shift.

    #[test]
    fn keys_are_named_by_their_unshifted_character() {
        let mut keymap = keymap();
        let shift_1 = keymap
            .input(&event(2, Keysym::exclam, "!"), SHIFT, KeyAction::Press)
            .unwrap();
        assert_eq!(shift_1.key, Key::Char('1'));
        assert_eq!(shift_1.shifted, Some('!'));
        assert_eq!(shift_1.text, "!");

        keymap.group = 1;
        let de = keymap
            .input(&event(12, Keysym::question, "?"), SHIFT, KeyAction::Press)
            .unwrap();
        assert_eq!(de.key, Key::Char('ß'));
        assert_eq!(de.shifted, Some('?'));
        let z = keymap
            .input(
                &event(21, Keysym::z, "z"),
                Modifiers::default(),
                KeyAction::Press,
            )
            .unwrap();
        assert_eq!(z.key, Key::Char('z'));
    }

    #[test]
    fn keypad_and_modifier_keys() {
        let keymap = keymap();
        let kp = keymap
            .input(
                &event(79, Keysym::KP_1, "1"),
                Modifiers::default(),
                KeyAction::Press,
            )
            .unwrap();
        assert_eq!(
            (kp.key, kp.keypad, kp.shifted),
            (Key::Char('1'), true, None)
        );
        let kp_end = keymap
            .input(
                &event(79, Keysym::KP_End, ""),
                Modifiers::default(),
                KeyAction::Press,
            )
            .unwrap();
        assert_eq!(kp_end.key, Key::Named(NamedKey::End));

        // The shift bit follows the Shift key's own press and release.
        let press = keymap
            .input(
                &event(42, Keysym::Shift_L, ""),
                Modifiers::default(),
                KeyAction::Press,
            )
            .unwrap();
        assert_eq!(press.key, Key::Named(NamedKey::LeftShift));
        assert!(press.mods.shift);
        let release = keymap
            .input(&event(42, Keysym::Shift_L, ""), SHIFT, KeyAction::Release)
            .unwrap();
        assert!(!release.mods.shift);
    }

    #[test]
    fn functional_keysyms_win_over_the_base_level() {
        // A navigation layer putting Left on the S key (evdev 31).
        let keymap = keymap();
        let left = keymap
            .input(
                &event(31, Keysym::Left, ""),
                Modifiers::default(),
                KeyAction::Press,
            )
            .unwrap();
        assert_eq!(left.key, Key::Named(NamedKey::Left));
    }

    #[test]
    fn compose_sequences_are_dropped_until_composed() {
        let keymap = keymap();
        let mut pending = event(40, Keysym::apostrophe, "");
        pending.utf8 = None;
        assert!(
            keymap
                .input(&pending, Modifiers::default(), KeyAction::Press)
                .is_none()
        );
        // The last key carries the composed text.
        let e = keymap
            .input(
                &event(18, Keysym::e, "é"),
                Modifiers::default(),
                KeyAction::Press,
            )
            .unwrap();
        assert_eq!((e.key, e.text.as_str()), (Key::Char('e'), "é"));
        let mut shift = event(42, Keysym::Shift_L, "");
        shift.utf8 = None;
        assert!(
            keymap
                .input(&shift, Modifiers::default(), KeyAction::Press)
                .is_some()
        );
    }

    #[test]
    fn dead_keys_are_dropped() {
        let mut keymap = keymap();
        keymap.group = 1;
        let dead = event(13, Keysym::dead_acute, "");
        assert!(
            keymap
                .input(&dead, Modifiers::default(), KeyAction::Press)
                .is_none()
        );
    }
}
