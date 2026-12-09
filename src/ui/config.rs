//! `$XDG_CONFIG_HOME/owlterm/config.toml`. The window reads it and sends
//! the daemon its part (colours, history), so a remote daemon follows the
//! local file too. Unknown keys are errors, so a typo does not go
//! unnoticed; a file that does not load leaves the defaults in place.

use std::path::PathBuf;

use serde::Deserialize;

use crate::proto::TermConfig;

#[derive(Deserialize, Debug, Default)]
#[serde(deny_unknown_fields, default)]
pub struct Config {
    pub font: Font,
    pub window: Window,
    pub colors: Colors,
    pub scrollback: Scrollback,
    pub cursor: Cursor,
}

#[derive(Deserialize, Debug, Default)]
#[serde(deny_unknown_fields, default)]
pub struct Font {
    /// A family name, `monospace` by default.
    pub family: Option<String>,
    /// In logical pixels.
    pub size: Option<f32>,
}

#[derive(Deserialize, Debug, Default)]
#[serde(deny_unknown_fields, default)]
pub struct Window {
    /// Space around the grid, in logical pixels.
    pub padding: Option<u32>,
    /// Reserved: not implemented yet.
    pub opacity: Option<f32>,
}

#[derive(Deserialize, Debug, Default)]
#[serde(deny_unknown_fields, default)]
pub struct Colors {
    pub foreground: Option<Rgb>,
    pub background: Option<Rgb>,
    /// ANSI colours 0-7.
    pub normal: Ansi,
    /// ANSI colours 8-15.
    pub bright: Ansi,
}

#[derive(Deserialize, Debug, Default)]
#[serde(deny_unknown_fields, default)]
pub struct Ansi {
    pub black: Option<Rgb>,
    pub red: Option<Rgb>,
    pub green: Option<Rgb>,
    pub yellow: Option<Rgb>,
    pub blue: Option<Rgb>,
    pub magenta: Option<Rgb>,
    pub cyan: Option<Rgb>,
    pub white: Option<Rgb>,
}

impl Ansi {
    fn colors(&self) -> [Option<u32>; 8] {
        [
            self.black,
            self.red,
            self.green,
            self.yellow,
            self.blue,
            self.magenta,
            self.cyan,
            self.white,
        ]
        .map(|c| c.map(|Rgb(v)| v))
    }
}

#[derive(Deserialize, Debug, Default)]
#[serde(deny_unknown_fields, default)]
pub struct Scrollback {
    pub lines: Option<u32>,
}

/// Reserved: not implemented yet.
#[derive(Deserialize, Debug, Default)]
#[serde(deny_unknown_fields, default)]
pub struct Cursor {
    pub style: Option<CursorStyle>,
    pub blink: Option<bool>,
}

#[derive(Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum CursorStyle {
    Block,
    Beam,
    Underline,
}

/// A colour written `"#rrggbb"`.
#[derive(Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(try_from = "String")]
pub struct Rgb(pub u32);

impl TryFrom<String> for Rgb {
    type Error = String;

    fn try_from(s: String) -> Result<Rgb, String> {
        s.strip_prefix('#')
            .filter(|hex| hex.len() == 6)
            .and_then(|hex| u32::from_str_radix(hex, 16).ok())
            .map(Rgb)
            .ok_or_else(|| format!("{s:?} is not a colour; write \"#rrggbb\""))
    }
}

impl Config {
    /// The config file, or the defaults if there is none or it does not
    /// load, with what is wrong printed.
    pub fn load() -> Config {
        let Some(path) = path() else {
            return Config::default();
        };
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Config::default(),
            Err(e) => {
                eprintln!("owlterm: {}: {e}", path.display());
                return Config::default();
            }
        };
        match Config::parse(&text) {
            Ok((config, warnings)) => {
                for warning in warnings {
                    eprintln!("owlterm: {}: {warning}", path.display());
                }
                config
            }
            Err(e) => {
                eprintln!("owlterm: {}: {e}", path.display());
                eprintln!("owlterm: using the default settings");
                Config::default()
            }
        }
    }

    /// Parses and checks a config, with warnings for settings that are
    /// accepted but do nothing yet.
    pub fn parse(text: &str) -> Result<(Config, Vec<String>), String> {
        let config: Config =
            toml::from_str(text).map_err(|e| e.to_string().trim_end().to_owned())?;
        let check = |ok: bool, key: &str, range: &str| {
            if ok {
                Ok(())
            } else {
                Err(format!("{key} must be {range}"))
            }
        };
        if let Some(size) = config.font.size {
            check((4.0..=200.0).contains(&size), "font.size", "4 to 200")?;
        }
        if let Some(padding) = config.window.padding {
            check(padding <= 200, "window.padding", "0 to 200")?;
        }
        if let Some(opacity) = config.window.opacity {
            check((0.0..=1.0).contains(&opacity), "window.opacity", "0 to 1")?;
        }
        if let Some(lines) = config.scrollback.lines {
            check(lines <= 100_000, "scrollback.lines", "0 to 100000")?;
        }
        let reserved = [
            ("window.opacity", config.window.opacity.is_some()),
            ("cursor.style", config.cursor.style.is_some()),
            ("cursor.blink", config.cursor.blink.is_some()),
        ];
        let warnings = reserved
            .iter()
            .filter(|(_, set)| *set)
            .map(|(key, _)| format!("{key} is not supported yet and has no effect"))
            .collect();
        Ok((config, warnings))
    }

    /// What the daemon applies.
    pub fn term(&self) -> TermConfig {
        let mut ansi = [None; 16];
        ansi[..8].copy_from_slice(&self.colors.normal.colors());
        ansi[8..].copy_from_slice(&self.colors.bright.colors());
        TermConfig {
            foreground: self.colors.foreground.map(|Rgb(v)| v),
            background: self.colors.background.map(|Rgb(v)| v),
            ansi,
            scrollback: self.scrollback.lines,
        }
    }
}

fn path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))?;
    Some(base.join("owlterm").join("config.toml"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_is_the_defaults() {
        let (config, warnings) = Config::parse("").unwrap();
        assert!(warnings.is_empty());
        assert_eq!(config.term(), TermConfig::default());
        assert_eq!(config.font.size, None);
    }

    #[test]
    fn example_parses() {
        let (config, warnings) = Config::parse(include_str!("../../config.example.toml")).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        let term = config.term();
        assert_eq!(term.background, Some(0x1c1c1c));
        assert_eq!(term.ansi[1], Some(0xdd6666));
        assert_eq!(term.ansi[15], Some(0xffffff));
        assert_eq!(term.scrollback, Some(10_000));
    }

    #[test]
    fn errors_name_the_key() {
        let err = Config::parse("[font]\nsize = 14\nfamliy = \"x\"\n").unwrap_err();
        assert!(err.contains("famliy") && err.contains("line 3"), "{err}");
        let err = Config::parse("[colors]\nforeground = \"red\"\n").unwrap_err();
        assert!(err.contains("#rrggbb") && err.contains("line 2"), "{err}");
        let err = Config::parse("[font]\nsize = \"big\"\n").unwrap_err();
        assert!(err.contains("size"), "{err}");
        let err = Config::parse("[scrollback]\nlines = 1000000\n").unwrap_err();
        assert!(err.contains("scrollback.lines"), "{err}");
    }

    #[test]
    fn reserved_keys_warn() {
        let (_, warnings) =
            Config::parse("[window]\nopacity = 0.9\n[cursor]\nstyle = \"beam\"\n").unwrap();
        assert_eq!(warnings.len(), 2);
        assert!(warnings[0].starts_with("window.opacity"));
        let err = Config::parse("[cursor]\nstyle = \"bar\"\n").unwrap_err();
        assert!(err.contains("bar"), "{err}");
    }
}
