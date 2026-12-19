//! Window-local keyboard shortcuts, independent of the windowing backend.

use crate::proto::{Direction, Key, Mods, NamedKey, SplitDir};

/// What a key does in the window itself instead of going to the daemon.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shortcut {
    DismissBanner,
    ReloadConfig,
    Split(SplitDir),
    Close,
    Focus(Direction),
    Copy,
    Paste,
}

impl Shortcut {
    /// Whether holding the key does it again and again. Not where one too
    /// many costs a shell or leaves a pile of them.
    pub fn repeats(self) -> bool {
        !matches!(self, Shortcut::Split(_) | Shortcut::Close)
    }
}

/// The window's shortcuts: Ctrl+Shift and nothing else held (ignoring locks).
pub fn match_shortcut(key: Key, mods: Mods) -> Option<Shortcut> {
    if !mods.ctrl || !mods.shift || mods.alt || mods.logo {
        return None;
    }
    Some(match key {
        Key::Named(NamedKey::Escape) => Shortcut::DismissBanner,
        Key::Named(NamedKey::Enter) => Shortcut::Split(SplitDir::Horizontal),
        Key::Named(NamedKey::Left) => Shortcut::Focus(Direction::Left),
        Key::Named(NamedKey::Down) => Shortcut::Focus(Direction::Down),
        Key::Named(NamedKey::Up) => Shortcut::Focus(Direction::Up),
        Key::Named(NamedKey::Right) => Shortcut::Focus(Direction::Right),
        Key::Char(c) => match c.to_ascii_lowercase() {
            'r' => Shortcut::ReloadConfig,
            'e' => Shortcut::Split(SplitDir::Horizontal),
            'o' => Shortcut::Split(SplitDir::Vertical),
            'w' => Shortcut::Close,
            'c' => Shortcut::Copy,
            'v' => Shortcut::Paste,
            'h' => Shortcut::Focus(Direction::Left),
            'j' => Shortcut::Focus(Direction::Down),
            'k' => Shortcut::Focus(Direction::Up),
            'l' => Shortcut::Focus(Direction::Right),
            _ => return None,
        },
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const CTRL_SHIFT: Mods = Mods {
        ctrl: true,
        shift: true,
        alt: false,
        caps_lock: false,
        logo: false,
        num_lock: false,
    };

    #[test]
    fn holding_a_key_splits_or_closes_once() {
        let held = |key| match_shortcut(key, CTRL_SHIFT).unwrap().repeats();
        for once in [
            Key::Char('W'),
            Key::Char('E'),
            Key::Char('O'),
            Key::Named(NamedKey::Enter),
        ] {
            assert!(!held(once), "{once:?}");
        }
        for again in [Key::Named(NamedKey::Left), Key::Char('L'), Key::Char('V')] {
            assert!(held(again), "{again:?}");
        }
    }

    #[test]
    fn shortcuts_are_ctrl_and_shift_alone() {
        let close = Some(Shortcut::Close);
        assert_eq!(match_shortcut(Key::Char('W'), CTRL_SHIFT), close);
        // Caps Lock turns the letter around, and Num Lock is always on.
        let locks = Mods {
            caps_lock: true,
            num_lock: true,
            ..CTRL_SHIFT
        };
        assert_eq!(match_shortcut(Key::Char('w'), locks), close);
        for other in [
            Mods {
                alt: true,
                ..CTRL_SHIFT
            },
            Mods {
                logo: true,
                ..CTRL_SHIFT
            },
            Mods {
                shift: false,
                ..CTRL_SHIFT
            },
        ] {
            assert_eq!(match_shortcut(Key::Char('W'), other), None);
        }
        assert_eq!(match_shortcut(Key::Char('X'), CTRL_SHIFT), None);
    }
}
