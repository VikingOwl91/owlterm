//! Colours: the default palette, a config's palette over it, and a cell's
//! colours resolved against one. The daemon answers colour queries from
//! the palette windows send it; each window draws with its own.

use crate::proto::{self, Cell, Color, Screen};

pub const DEFAULT_FG: u32 = 0xd8d8d8;
pub const DEFAULT_BG: u32 = 0x1c1c1c;
/// ANSI colours 0-15. Colours 1-15 keep at least 4.5:1 contrast against
/// the default background.
pub const DEFAULT_ANSI: [u32; 16] = [
    0x1c1c1c, 0xdd6666, 0x55aa55, 0xccaa44, 0x6688dd, 0xc06ac0, 0x55aaaa, 0xc8c8c8, //
    0x858585, 0xff7777, 0x77dd77, 0xffdd66, 0x77aaff, 0xdd77dd, 0x77dddd, 0xffffff,
];

/// The base colours from a config, over the defaults.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Palette {
    pub fg: u32,
    pub bg: u32,
    pub ansi: [u32; 16],
}

impl Default for Palette {
    fn default() -> Palette {
        Palette {
            fg: DEFAULT_FG,
            bg: DEFAULT_BG,
            ansi: DEFAULT_ANSI,
        }
    }
}

impl Palette {
    pub fn new(config: &proto::TermConfig) -> Palette {
        let mut ansi = DEFAULT_ANSI;
        for (slot, color) in ansi.iter_mut().zip(config.ansi) {
            if let Some(color) = color {
                *slot = color;
            }
        }
        Palette {
            fg: config.foreground.unwrap_or(DEFAULT_FG),
            bg: config.background.unwrap_or(DEFAULT_BG),
            ansi,
        }
    }

    /// The 256-colour palette: the ANSI colours, then xterm's cube and grey
    /// ramp.
    pub fn indexed(&self, i: u8) -> u32 {
        match i {
            0..=15 => self.ansi[i as usize],
            16..=231 => {
                let i = i - 16;
                let level = |v: u8| if v == 0 { 0 } else { 55 + v as u32 * 40 };
                level(i / 36) << 16 | level((i / 6) % 6) << 8 | level(i % 6)
            }
            _ => {
                let v = 8 + (i - 232) as u32 * 10;
                v << 16 | v << 8 | v
            }
        }
    }

    // Windows draw with these; the daemon only answers queries.
    #[cfg_attr(not(feature = "wayland"), allow(dead_code))]
    /// The default foreground and background on `screen`: a program's
    /// OSC 10 and 11 beat the palette.
    pub fn defaults(&self, screen: &Screen) -> (u32, u32) {
        (screen.fg.unwrap_or(self.fg), screen.bg.unwrap_or(self.bg))
    }

    #[cfg_attr(not(feature = "wayland"), allow(dead_code))]
    /// A colour as drawn, `defaults` from `Palette::defaults`.
    pub fn color(&self, color: Color, defaults: (u32, u32)) -> u32 {
        match color {
            Color::Fg => defaults.0,
            Color::Bg => defaults.1,
            Color::Ansi(i) => self.ansi[usize::from(i & 15)],
            Color::Index(i) => self.indexed(i),
            Color::Rgb(rgb) => rgb,
        }
    }

    #[cfg_attr(not(feature = "wayland"), allow(dead_code))]
    /// A cell's foreground and background as drawn, `defaults` from
    /// `Palette::defaults`.
    pub fn cell(&self, cell: &Cell, defaults: (u32, u32), selected: bool) -> (u32, u32) {
        let bold = cell.flags & proto::FLAG_BOLD != 0;
        let mut fg = match cell.fg {
            Color::Ansi(i) if bold && i < 8 => self.ansi[usize::from(i) + 8],
            color => self.color(color, defaults),
        };
        if cell.flags & proto::FLAG_DIM != 0 {
            fg = dim(fg);
        }
        let mut bg = self.color(cell.bg, defaults);
        if (cell.flags & proto::FLAG_INVERSE != 0) != selected {
            std::mem::swap(&mut fg, &mut bg);
        }
        (fg, bg)
    }
}

pub fn dim(c: u32) -> u32 {
    let f = |shift: u32| (((c >> shift) & 0xff) * 2 / 3) << shift;
    f(16) | f(8) | f(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cell(fg: Color, bg: Color, flags: u16) -> Cell {
        Cell {
            ch: 'x',
            fg,
            bg,
            flags,
        }
    }

    #[test]
    fn cells_resolve_against_the_palette() {
        let p = Palette::default();
        let d = (p.fg, p.bg);
        assert_eq!(p.cell(&cell(Color::Fg, Color::Bg, 0), d, false), d);
        // Bold brightens ANSI 0-7, not the 256-colour indices.
        let bold = proto::FLAG_BOLD;
        assert_eq!(
            p.cell(&cell(Color::Ansi(1), Color::Bg, bold), d, false).0,
            p.ansi[9]
        );
        assert_eq!(
            p.cell(&cell(Color::Index(1), Color::Bg, bold), d, false).0,
            p.ansi[1]
        );
        assert_eq!(p.indexed(196), 0xff0000);
        assert_eq!(p.indexed(232), 0x080808);
        let dimmed = p.cell(
            &cell(Color::Rgb(0x30_60_90), Color::Bg, proto::FLAG_DIM),
            d,
            false,
        );
        assert_eq!(dimmed.0, 0x20_40_60);
        // Inverse and selection each swap, both together cancel out.
        let inverse = cell(Color::Fg, Color::Bg, proto::FLAG_INVERSE);
        assert_eq!(p.cell(&inverse, d, false), (p.bg, p.fg));
        assert_eq!(p.cell(&inverse, d, true), d);
        assert_eq!(
            p.cell(&cell(Color::Fg, Color::Bg, 0), d, true),
            (p.bg, p.fg)
        );
    }
}
