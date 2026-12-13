//! Keys owlterm keeps for itself instead of sending them to the program:
//! scrolling, search, and vi mode, which takes every key while it is on,
//! as typing a search query does.

use alacritty_terminal::grid::Scroll;
use alacritty_terminal::index::Direction;
use alacritty_terminal::selection::SelectionType;
use alacritty_terminal::vi_mode::ViMotion;

use crate::proto::{Key, KeyAction, KeyInput, NamedKey};

/// What the pane is doing, which decides the bindings that apply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mode {
    /// The program has the alternate screen (full-screen programs), whose
    /// keys owlterm leaves alone.
    pub alt_screen: bool,
    pub vi: bool,
    /// A search query is being typed.
    pub search: bool,
}

#[derive(Clone, Debug)]
pub enum Action {
    /// Moves the view only.
    Scroll(Scroll),
    /// Enters vi mode, or leaves it for the bottom of the history.
    ToggleVi,
    Motion(ViMotion),
    /// Moves the view and the vi cursor with it.
    Jump(Jump),
    /// Starts a selection at the vi cursor, changes its kind, or ends it.
    ToggleSelection(SelectionType),
    /// Copies the selection and drops it.
    Copy,
    /// Opens the link at the vi cursor, in the window the key came from.
    OpenLink,
    ClearSelection,
    SearchStart(Direction),
    SearchInput(String),
    SearchBackspace,
    SearchDeleteWord,
    SearchClear,
    /// Enter and Shift+Enter outside vi mode.
    SearchFocus {
        forward: bool,
    },
    /// Enter in vi mode.
    SearchConfirm,
    SearchCancel,
    /// n and N in vi mode.
    SearchNext {
        forward: bool,
    },
    /// Taken, but does nothing (an unbound key in vi mode).
    Ignore,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Jump {
    PageUp,
    PageDown,
    HalfPageUp,
    HalfPageDown,
    Top,
    Bottom,
}

/// The action bound to a key press, or `None` if it goes to the program.
pub fn action(input: &KeyInput, mode: Mode) -> Option<Action> {
    if input.action == KeyAction::Release {
        return None;
    }
    let m = input.mods;
    if mode.search {
        return Some(search(input, mode.vi));
    }
    if m.ctrl && m.shift && !m.alt && !m.logo {
        match input.key {
            Key::Char(' ') => return Some(Action::ToggleVi),
            Key::Char('f') => return Some(Action::SearchStart(Direction::Right)),
            Key::Char('b') => return Some(Action::SearchStart(Direction::Left)),
            _ => {}
        }
    }
    if mode.vi {
        return Some(vi(input).unwrap_or(Action::Ignore));
    }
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

/// Vi mode keys, after Alacritty's. Letters and symbols are matched by what
/// they type, so they follow the layout; with Ctrl or Alt by the key.
fn vi(input: &KeyInput) -> Option<Action> {
    use Action as A;
    use ViMotion::*;
    let m = input.mods;
    if m.ctrl || m.alt {
        let Key::Char(c) = input.key else {
            return None;
        };
        return match (c, m.ctrl) {
            ('b', true) => Some(A::Jump(Jump::PageUp)),
            ('f', true) => Some(A::Jump(Jump::PageDown)),
            ('u', true) => Some(A::Jump(Jump::HalfPageUp)),
            ('d', true) => Some(A::Jump(Jump::HalfPageDown)),
            ('y', true) => Some(A::Scroll(Scroll::Delta(1))),
            ('e', true) => Some(A::Scroll(Scroll::Delta(-1))),
            ('v', true) => Some(A::ToggleSelection(SelectionType::Block)),
            ('c', true) => Some(A::ToggleVi),
            ('v', false) => Some(A::ToggleSelection(SelectionType::Semantic)),
            _ => None,
        };
    }
    let typed = input.text.chars().next().filter(|c| !c.is_control());
    if let Some(c) = typed {
        return Some(match c {
            'h' => A::Motion(Left),
            'j' => A::Motion(Down),
            'k' => A::Motion(Up),
            'l' => A::Motion(Right),
            '0' => A::Motion(First),
            '$' => A::Motion(Last),
            '^' => A::Motion(FirstOccupied),
            'H' => A::Motion(High),
            'M' => A::Motion(Middle),
            'L' => A::Motion(Low),
            'b' => A::Motion(SemanticLeft),
            'w' => A::Motion(SemanticRight),
            'e' => A::Motion(SemanticRightEnd),
            'B' => A::Motion(WordLeft),
            'W' => A::Motion(WordRight),
            'E' => A::Motion(WordRightEnd),
            '%' => A::Motion(Bracket),
            '{' => A::Motion(ParagraphUp),
            '}' => A::Motion(ParagraphDown),
            'g' => A::Jump(Jump::Top),
            'G' => A::Jump(Jump::Bottom),
            'v' => A::ToggleSelection(SelectionType::Simple),
            'V' => A::ToggleSelection(SelectionType::Lines),
            'y' => A::Copy,
            'o' => A::OpenLink,
            'i' => A::ToggleVi,
            '/' => A::SearchStart(Direction::Right),
            '?' => A::SearchStart(Direction::Left),
            'n' => A::SearchNext { forward: true },
            'N' => A::SearchNext { forward: false },
            _ => return None,
        });
    }
    let Key::Named(key) = input.key else {
        return None;
    };
    Some(match key {
        NamedKey::Up => A::Motion(Up),
        NamedKey::Down => A::Motion(Down),
        NamedKey::Left => A::Motion(Left),
        NamedKey::Right => A::Motion(Right),
        NamedKey::Home => A::Motion(First),
        NamedKey::End => A::Motion(Last),
        NamedKey::PageUp => A::Jump(Jump::PageUp),
        NamedKey::PageDown => A::Jump(Jump::PageDown),
        NamedKey::Escape => A::ClearSelection,
        _ => return None,
    })
}

/// Keys while a search query is typed: all taken, text goes into the query.
fn search(input: &KeyInput, vi: bool) -> Action {
    let m = input.mods;
    if m.ctrl && !m.alt {
        return match input.key {
            Key::Char('c') => Action::SearchCancel,
            Key::Char('u') => Action::SearchClear,
            Key::Char('w') => Action::SearchDeleteWord,
            Key::Char('h') => Action::SearchBackspace,
            _ => Action::Ignore,
        };
    }
    match input.key {
        Key::Named(NamedKey::Escape) => Action::SearchCancel,
        Key::Named(NamedKey::Enter) if vi => Action::SearchConfirm,
        Key::Named(NamedKey::Enter) => Action::SearchFocus { forward: !m.shift },
        Key::Named(NamedKey::Backspace) => Action::SearchBackspace,
        _ if m.alt || m.logo => Action::Ignore,
        _ if !input.text.is_empty() && !input.text.chars().any(char::is_control) => {
            Action::SearchInput(input.text.clone())
        }
        _ => Action::Ignore,
    }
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
    const NORMAL: Mode = Mode {
        alt_screen: false,
        vi: false,
        search: false,
    };
    const VI: Mode = Mode { vi: true, ..NORMAL };
    const SEARCH: Mode = Mode {
        search: true,
        ..NORMAL
    };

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
        let alt = Mode {
            alt_screen: true,
            ..NORMAL
        };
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

    /// A key press as the UI sends it: `key` unmodified in the layout,
    /// `text` what it typed.
    fn typed(key: char, text: &str, mods: Mods) -> KeyInput {
        KeyInput {
            text: text.into(),
            ..KeyInput::press(Key::Char(key), mods)
        }
    }

    fn name(input: &KeyInput, mode: Mode) -> String {
        action(input, mode)
            .map(|a| format!("{a:?}"))
            .unwrap_or_default()
    }

    #[test]
    fn vi_mode() {
        let ctrl = Mods {
            ctrl: true,
            ..Mods::default()
        };
        let ctrl_shift = Mods {
            shift: true,
            ..ctrl
        };
        let none = Mods::default();
        // Ctrl+Shift+Space toggles in and out; Ctrl+C and i leave.
        assert_eq!(name(&typed(' ', "\0", ctrl_shift), NORMAL), "ToggleVi");
        assert_eq!(name(&typed(' ', "\0", ctrl_shift), VI), "ToggleVi");
        assert_eq!(name(&typed('c', "\x03", ctrl), VI), "ToggleVi");
        assert_eq!(name(&typed('i', "i", none), VI), "ToggleVi");
        // Outside vi mode, letters go to the program.
        assert_eq!(name(&typed('j', "j", none), NORMAL), "");
        assert_eq!(name(&typed('j', "j", none), VI), "Motion(Down)");
        assert_eq!(name(&typed('g', "G", SHIFT), VI), "Jump(Bottom)");
        assert_eq!(name(&typed('4', "$", SHIFT), VI), "Motion(Last)");
        // de layout: $ on Shift+4, { on AltGr+7 (no Alt in the mods), / on
        // Shift+7.
        let altgr = Mods::default();
        assert_eq!(name(&typed('7', "{", altgr), VI), "Motion(ParagraphUp)");
        assert_eq!(name(&typed('u', "\x15", ctrl), VI), "Jump(HalfPageUp)");
        assert_eq!(
            name(&typed('v', "\x16", ctrl), VI),
            "ToggleSelection(Block)"
        );
        let alt = Mods {
            alt: true,
            ..Mods::default()
        };
        assert_eq!(name(&typed('v', "v", alt), VI), "ToggleSelection(Semantic)");
        assert_eq!(name(&typed('v', "V", SHIFT), VI), "ToggleSelection(Lines)");
        assert_eq!(name(&typed('y', "y", none), VI), "Copy");
        // o opens a link in vi mode only; a search takes it as text.
        assert_eq!(name(&typed('o', "o", none), VI), "OpenLink");
        assert_eq!(name(&typed('o', "o", none), NORMAL), "");
        let searching = Mode { search: true, ..VI };
        assert_eq!(
            name(&typed('o', "o", none), searching),
            "SearchInput(\"o\")"
        );
        assert_eq!(name(&key(NamedKey::Escape, none), VI), "ClearSelection");
        assert_eq!(name(&key(NamedKey::PageUp, SHIFT), VI), "Jump(PageUp)");
        // Everything else is taken and ignored, repeats included.
        assert_eq!(name(&typed('x', "x", none), VI), "Ignore");
        assert_eq!(name(&key(NamedKey::Enter, none), VI), "Ignore");
        let repeat = KeyInput {
            action: KeyAction::Repeat,
            ..typed('j', "j", none)
        };
        assert_eq!(name(&repeat, VI), "Motion(Down)");
        let release = KeyInput {
            action: KeyAction::Release,
            ..typed('j', "", none)
        };
        assert_eq!(name(&release, VI), "");
    }

    #[test]
    fn search() {
        let none = Mods::default();
        let ctrl = Mods { ctrl: true, ..none };
        let ctrl_shift = Mods {
            shift: true,
            ..ctrl
        };
        assert_eq!(
            name(&typed('f', "\x06", ctrl_shift), NORMAL),
            "SearchStart(Right)"
        );
        assert_eq!(
            name(&typed('b', "\x02", ctrl_shift), VI),
            "SearchStart(Left)"
        );
        // Full-screen programs do not keep these.
        let alt = Mode {
            alt_screen: true,
            ..NORMAL
        };
        assert_eq!(
            name(&typed('f', "\x06", ctrl_shift), alt),
            "SearchStart(Right)"
        );
        // de: / on Shift+7, ? on Shift+ß.
        assert_eq!(name(&typed('7', "/", SHIFT), VI), "SearchStart(Right)");
        assert_eq!(name(&typed('ß', "?", SHIFT), VI), "SearchStart(Left)");
        assert_eq!(
            name(&typed('n', "N", SHIFT), VI),
            "SearchNext { forward: false }"
        );
        // Typing the query: text goes in, Space and AltGr text included.
        assert_eq!(name(&typed('a', "a", none), SEARCH), "SearchInput(\"a\")");
        assert_eq!(name(&typed(' ', " ", none), SEARCH), "SearchInput(\" \")");
        assert_eq!(name(&typed('q', "@", none), SEARCH), "SearchInput(\"@\")");
        assert_eq!(
            name(&key(NamedKey::Backspace, none), SEARCH),
            "SearchBackspace"
        );
        assert_eq!(name(&typed('w', "\x17", ctrl), SEARCH), "SearchDeleteWord");
        assert_eq!(name(&typed('c', "\x03", ctrl), SEARCH), "SearchCancel");
        assert_eq!(name(&key(NamedKey::Escape, none), SEARCH), "SearchCancel");
        assert_eq!(
            name(&key(NamedKey::Enter, none), SEARCH),
            "SearchFocus { forward: true }"
        );
        assert_eq!(
            name(&key(NamedKey::Enter, SHIFT), SEARCH),
            "SearchFocus { forward: false }"
        );
        let vi_search = Mode { vi: true, ..SEARCH };
        assert_eq!(
            name(&key(NamedKey::Enter, none), vi_search),
            "SearchConfirm"
        );
        // Vi mode keys and the vi toggle do not apply while typing.
        assert_eq!(
            name(&typed('j', "j", none), vi_search),
            "SearchInput(\"j\")"
        );
        assert_eq!(name(&typed(' ', "\0", ctrl_shift), SEARCH), "Ignore");
        assert_eq!(name(&key(NamedKey::Up, none), SEARCH), "Ignore");
    }
}
