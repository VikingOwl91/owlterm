//! Mouse reports for programs that ask for them (xterm modes 1000, 1002,
//! 1003 with the default, UTF-8 (1005) or SGR (1006) encoding).

use alacritty_terminal::term::TermMode;

use crate::proto::{Mods, MouseAction, MouseButton};

/// Which mouse events the pane's program wants, and how encoded.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Modes {
    /// 1000: presses and releases.
    pub click: bool,
    /// 1002: also motion while a button is held.
    pub drag: bool,
    /// 1003: all motion.
    pub motion: bool,
    pub sgr: bool,
    pub utf8: bool,
}

impl Modes {
    pub fn new(mode: TermMode) -> Modes {
        Modes {
            click: mode.contains(TermMode::MOUSE_REPORT_CLICK),
            drag: mode.contains(TermMode::MOUSE_DRAG),
            motion: mode.contains(TermMode::MOUSE_MOTION),
            sgr: mode.contains(TermMode::SGR_MOUSE),
            utf8: mode.contains(TermMode::UTF8_MOUSE),
        }
    }

    pub fn reporting(self) -> bool {
        self.click || self.drag || self.motion
    }
}

/// A pointer event on a cell, columns and rows counted from 0.
#[derive(Clone, Copy, Debug)]
pub struct Event {
    pub col: u16,
    pub row: u16,
    /// For motion, the button held, if any.
    pub button: Option<MouseButton>,
    pub action: MouseAction,
    pub mods: Mods,
}

/// The report for `ev`, or `None` if the modes do not report it or it
/// cannot be encoded (beyond column or row 223 without SGR).
pub fn encode(ev: Event, modes: Modes) -> Option<Vec<u8>> {
    let wheel = matches!(
        ev.button,
        Some(MouseButton::WheelUp | MouseButton::WheelDown)
    );
    let wanted = match ev.action {
        MouseAction::Press => modes.reporting(),
        MouseAction::Release => modes.reporting() && !wheel,
        MouseAction::Motion if ev.button.is_some() => modes.drag || modes.motion,
        MouseAction::Motion => modes.motion,
    };
    if !wanted {
        return None;
    }
    let mut code: u32 = match ev.button {
        Some(MouseButton::Left) => 0,
        Some(MouseButton::Middle) => 1,
        Some(MouseButton::Right) => 2,
        Some(MouseButton::WheelUp) => 64,
        Some(MouseButton::WheelDown) => 65,
        None => 3,
    };
    if ev.action == MouseAction::Release && !modes.sgr {
        code = 3;
    }
    if ev.action == MouseAction::Motion {
        code += 32;
    }
    if ev.mods.shift {
        code += 4;
    }
    if ev.mods.alt {
        code += 8;
    }
    if ev.mods.ctrl {
        code += 16;
    }
    let (x, y) = (u32::from(ev.col) + 1, u32::from(ev.row) + 1);
    if modes.sgr {
        let last = if ev.action == MouseAction::Release {
            'm'
        } else {
            'M'
        };
        return Some(format!("\x1b[<{code};{x};{y}{last}").into_bytes());
    }
    let mut out = b"\x1b[M".to_vec();
    out.push(32 + code as u8);
    for v in [x, y] {
        if modes.utf8 {
            let c = char::from_u32(32 + v).filter(|_| v <= 2015)?;
            let mut buf = [0; 4];
            out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
        } else {
            out.push(u8::try_from(32 + v).ok()?);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NORMAL: Modes = Modes {
        click: true,
        drag: false,
        motion: true,
        sgr: false,
        utf8: false,
    };
    const UTF8: Modes = Modes {
        utf8: true,
        ..NORMAL
    };
    const SGR: Modes = Modes {
        sgr: true,
        ..NORMAL
    };

    fn ev(button: Option<MouseButton>, action: MouseAction, col: u16, row: u16) -> Event {
        Event {
            col,
            row,
            button,
            action,
            mods: Mods::default(),
        }
    }

    fn enc(e: Event, modes: Modes) -> Vec<u8> {
        encode(e, modes).unwrap_or_default()
    }

    use MouseAction::*;
    use MouseButton::*;

    // Expected bytes from kitty 0.51's encoder
    // (kitty.fast_data_types.test_encode_mouse).

    #[test]
    fn sgr() {
        assert_eq!(enc(ev(Some(Left), Press, 0, 0), SGR), b"\x1b[<0;1;1M");
        assert_eq!(enc(ev(Some(Left), Release, 0, 0), SGR), b"\x1b[<0;1;1m");
        assert_eq!(enc(ev(Some(Right), Release, 0, 0), SGR), b"\x1b[<2;1;1m");
        assert_eq!(enc(ev(None, Motion, 2, 3), SGR), b"\x1b[<35;3;4M");
        assert_eq!(enc(ev(Some(Left), Motion, 2, 3), SGR), b"\x1b[<32;3;4M");
        assert_eq!(enc(ev(Some(WheelUp), Press, 0, 0), SGR), b"\x1b[<64;1;1M");
        assert_eq!(enc(ev(Some(WheelDown), Press, 0, 0), SGR), b"\x1b[<65;1;1M");
        assert_eq!(
            enc(ev(Some(Left), Press, 299, 1999), SGR),
            b"\x1b[<0;300;2000M"
        );
        let ctrl = Event {
            mods: Mods {
                ctrl: true,
                ..Mods::default()
            },
            ..ev(Some(Left), Press, 0, 0)
        };
        assert_eq!(enc(ctrl, SGR), b"\x1b[<16;1;1M");
    }

    #[test]
    fn normal_and_utf8() {
        assert_eq!(enc(ev(Some(Left), Press, 0, 0), NORMAL), b"\x1b[M !!");
        assert_eq!(enc(ev(Some(Left), Release, 0, 0), NORMAL), b"\x1b[M#!!");
        assert_eq!(enc(ev(None, Motion, 2, 3), NORMAL), b"\x1b[MC#$");
        assert_eq!(enc(ev(Some(Left), Motion, 2, 3), NORMAL), b"\x1b[M@#$");
        assert_eq!(enc(ev(Some(WheelUp), Press, 0, 0), NORMAL), b"\x1b[M`!!");
        assert_eq!(enc(ev(Some(Left), Press, 222, 0), NORMAL), b"\x1b[M \xff!");
        assert_eq!(encode(ev(Some(Left), Press, 223, 0), NORMAL), None);
        assert_eq!(
            enc(ev(Some(Left), Press, 223, 0), UTF8),
            "\x1b[M \u{100}!".as_bytes()
        );
        assert_eq!(
            enc(ev(Some(Left), Press, 299, 1999), UTF8),
            "\x1b[M \u{14c}\u{7f0}".as_bytes()
        );
    }

    #[test]
    fn modes_filter_events() {
        let click = Modes {
            motion: false,
            ..SGR
        };
        let drag = Modes {
            drag: true,
            ..click
        };
        assert_eq!(encode(ev(Some(Left), Motion, 0, 0), click), None);
        assert_eq!(encode(ev(None, Motion, 0, 0), drag), None);
        assert!(encode(ev(Some(Left), Motion, 0, 0), drag).is_some());
        assert_eq!(encode(ev(Some(WheelUp), Release, 0, 0), SGR), None);
        assert_eq!(encode(ev(Some(Left), Press, 0, 0), Modes::default()), None);
    }
}
