//! Keys owlterm keeps for itself instead of sending them to the program.

use alacritty_terminal::grid::Scroll;

use crate::proto::{Key, KeyAction, KeyInput, NamedKey};

/// What the pane is doing, which decides the bindings that apply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mode {
    /// The program has the alternate screen (full-screen programs), whose
    /// keys owlterm leaves alone.
    pub alt_screen: bool,
}

#[derive(Clone, Copy, Debug)]
pub enum Action {
    Scroll(Scroll),
}

/// The action bound to a key press, or `None` if it goes to the program.
pub fn action(input: &KeyInput, mode: Mode) -> Option<Action> {
    if input.action == KeyAction::Release {
        return None;
    }
    let m = input.mods;
    let Key::Named(key) = input.key else {
        return None;
    };
    if m.shift && !m.ctrl && !m.alt && !m.logo && !mode.alt_screen {
        return match key {
            NamedKey::PageUp => Some(Action::Scroll(Scroll::PageUp)),
            NamedKey::PageDown => Some(Action::Scroll(Scroll::PageDown)),
            NamedKey::Home => Some(Action::Scroll(Scroll::Top)),
            NamedKey::End => Some(Action::Scroll(Scroll::Bottom)),
            _ => None,
        };
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::Mods;

    const SHIFT: Mods = Mods {
        ctrl: false,
        alt: false,
        shift: true,
        logo: false,
        caps_lock: false,
        num_lock: false,
    };
    const NORMAL: Mode = Mode { alt_screen: false };

    fn key(key: NamedKey, mods: Mods) -> KeyInput {
        KeyInput::press(Key::Named(key), mods)
    }

    #[test]
    fn scrolling() {
        // Scroll has no PartialEq; compare the debug form.
        let scroll = |input: &KeyInput, mode| action(input, mode).map(|a| format!("{a:?}"));
        assert_eq!(
            scroll(&key(NamedKey::PageUp, SHIFT), NORMAL).as_deref(),
            Some("Scroll(PageUp)")
        );
        assert_eq!(
            scroll(&key(NamedKey::End, SHIFT), NORMAL).as_deref(),
            Some("Scroll(Bottom)")
        );
        let repeat = KeyInput {
            action: KeyAction::Repeat,
            ..key(NamedKey::PageDown, SHIFT)
        };
        assert_eq!(scroll(&repeat, NORMAL).as_deref(), Some("Scroll(PageDown)"));
        // Full-screen programs get them, and so do unshifted keys.
        let alt = Mode { alt_screen: true };
        assert_eq!(scroll(&key(NamedKey::PageUp, SHIFT), alt), None);
        assert_eq!(
            scroll(&key(NamedKey::PageUp, Mods::default()), NORMAL),
            None
        );
        let release = KeyInput {
            action: KeyAction::Release,
            ..key(NamedKey::PageUp, SHIFT)
        };
        assert_eq!(scroll(&release, NORMAL), None);
    }
}
