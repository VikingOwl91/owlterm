//! `$XDG_CONFIG_HOME/owlterm/config.toml`. The window reads it and sends
//! the daemon its part (colours, history), so a remote daemon follows the
//! local file too. Unknown keys are errors, so a typo does not go
//! unnoticed; a file that does not load leaves the defaults in place.

use std::path::PathBuf;

use serde::Deserialize;

use super::render::Mark;
use crate::proto::{CursorShape, TermConfig};

#[derive(Deserialize, Debug, Default)]
#[serde(deny_unknown_fields, default)]
pub struct Config {
    pub font: Font,
    pub window: Window,
    pub colors: Colors,
    pub scrollback: Scrollback,
    pub cursor: Cursor,
    pub remote: Remote,
    pub keyboard: Keyboard,
}

#[derive(Deserialize, Debug, Default)]
#[serde(deny_unknown_fields, default)]
pub struct Keyboard {
    /// Whether Option acts as Alt/Meta instead of composing layout characters
    /// on macOS.
    pub option_as_alt: Option<OptionAsAlt>,
}

#[derive(Deserialize, Debug, Default, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum OptionAsAlt {
    #[default]
    None,
    Left,
    Right,
    Both,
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
    /// Of the background, 0 to 1.
    pub opacity: Option<f32>,
    /// Blur what shows through a translucent background.
    pub blur: Option<bool>,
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

/// The cursor when no program chose one (DECSCUSR).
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

/// How a pane that runs on another machine is marked.
#[derive(Deserialize, Debug, Default)]
#[serde(deny_unknown_fields, default)]
pub struct Remote {
    pub indicator: Option<Indicator>,
    pub color: Option<Rgb>,
    /// The programs that put a pane on another machine, by process name.
    pub programs: Option<Vec<String>>,
}

#[derive(Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Indicator {
    None,
    /// What it runs through, in the pane's top right corner.
    Badge,
    /// A line around the pane.
    Frame,
    Both,
}

/// `remote.programs` unless configured.
const REMOTE_PROGRAMS: [&str; 7] = [
    "ssh",
    "slogin",
    "mosh-client",
    "et",
    "telnet",
    "rlogin",
    "rsh",
];
/// `remote.color` unless configured: 7:1 on the default background.
const REMOTE_COLOR: u32 = 0xff8700;
/// The kernel keeps this much of a process name, in bytes.
#[cfg(target_os = "macos")]
const PROCESS_NAME: usize = 31;
/// The kernel keeps this much of a process name, in bytes.
#[cfg(not(target_os = "macos"))]
const PROCESS_NAME: usize = 15;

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
    /// Reads the config file. A file that does not load gives the defaults;
    /// why goes to stderr in full and into `problems` in a line.
    pub fn load() -> Loaded {
        let mut loaded = Loaded {
            config: Config::default(),
            problems: Vec::new(),
            stamp: stamp(),
        };
        let Some(path) = path() else {
            return loaded;
        };
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return loaded,
            Err(e) => {
                eprintln!("owlterm: {}: {e}", path.display());
                loaded.problems.push(format!("config.toml: {e}"));
                return loaded;
            }
        };
        match Config::parse(&text) {
            Ok(config) => loaded.config = config,
            Err(problem) => {
                eprintln!("owlterm: {}: {}", path.display(), problem.full);
                eprintln!("owlterm: using the default settings");
                loaded.problems.push(problem.line);
            }
        }
        loaded
    }

    /// Parses and checks a config.
    pub fn parse(text: &str) -> Result<Config, Problem> {
        let config: Config = toml::from_str(text).map_err(|e| {
            let at = e
                .span()
                .map(|span| text[..span.start].matches('\n').count() + 1)
                .map_or_else(String::new, |line| format!(" line {line}"));
            Problem {
                line: format!("config.toml{at}: {}", e.message().trim_end()),
                full: e.to_string().trim_end().to_owned(),
            }
        })?;
        let check = |ok: bool, key: &str, range: &str| {
            if ok {
                Ok(())
            } else {
                let message = format!("{key} must be {range}");
                Err(Problem {
                    line: format!("config.toml: {message}"),
                    full: message,
                })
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
        if let Some(programs) = &config.remote.programs {
            let named = programs.iter().all(|p| !p.is_empty() && !p.contains('/'));
            check(named, "remote.programs", "program names, not paths")?;
        }
        Ok(config)
    }

    /// The cursor shape unless a program chooses one.
    pub fn cursor_shape(&self) -> CursorShape {
        match self.cursor.style {
            Some(CursorStyle::Block) | None => CursorShape::Block,
            Some(CursorStyle::Beam) => CursorShape::Beam,
            Some(CursorStyle::Underline) => CursorShape::Underline,
        }
    }

    /// How panes on another machine are marked, None for not at all.
    pub fn mark(&self) -> Option<Mark> {
        let (badge, frame) = match self.remote.indicator {
            Some(Indicator::None) => return None,
            Some(Indicator::Badge) | None => (true, false),
            Some(Indicator::Frame) => (false, true),
            Some(Indicator::Both) => (true, true),
        };
        Some(Mark {
            badge,
            frame,
            color: self.remote.color.map_or(REMOTE_COLOR, |Rgb(v)| v),
        })
    }

    /// The programs that put a pane on another machine, as the daemon
    /// names them: the kernel cuts process names short.
    pub fn remote_programs(&self) -> Vec<String> {
        let cut = |name: &String| name[..name.floor_char_boundary(PROCESS_NAME)].to_owned();
        match &self.remote.programs {
            Some(names) => names.iter().map(cut).collect(),
            None => REMOTE_PROGRAMS.map(String::from).to_vec(),
        }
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

/// What reading the config file gave.
pub struct Loaded {
    pub config: Config,
    /// Why the file did not load, in a line: empty if it did or there
    /// is none. Warnings go to stderr only.
    pub problems: Vec<String>,
    /// The file's stamp when it was read.
    pub stamp: Option<Stamp>,
}

/// Why a config was rejected: in a line, and as the parser put it.
#[derive(Debug)]
pub struct Problem {
    pub line: String,
    pub full: String,
}

/// When the file last changed, and its size: a change of either means
/// it needs reading again.
pub type Stamp = (std::time::SystemTime, u64);

/// The config file's stamp, None while there is none.
pub fn stamp() -> Option<Stamp> {
    let meta = std::fs::metadata(path()?).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

fn path() -> Option<PathBuf> {
    Some(dir()?.join("config.toml"))
}

/// Where config.toml is: `$XDG_CONFIG_HOME/owlterm`, `~/.config/owlterm`
/// without it.
pub fn dir() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))?;
    Some(base.join("owlterm"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_is_the_defaults() {
        let config = Config::parse("").unwrap();
        assert_eq!(config.term(), TermConfig::default());
        assert_eq!(config.font.size, None);
    }

    #[test]
    fn example_parses() {
        let config = Config::parse(include_str!("../../config.example.toml")).unwrap();
        let term = config.term();
        assert_eq!(term.background, Some(0x1c1c1c));
        assert_eq!(term.ansi[1], Some(0xdd6666));
        assert_eq!(term.ansi[15], Some(0xffffff));
        assert_eq!(term.scrollback, Some(10_000));
    }

    #[test]
    fn remote_panes_are_known_by_their_programs() {
        let config = Config::parse("").unwrap();
        let mark = config.mark().expect("a badge unless turned off");
        assert!(mark.badge && !mark.frame);
        let programs = config.remote_programs();
        assert!(
            programs.contains(&"ssh".to_owned()) && programs.contains(&"mosh-client".to_owned())
        );
        let config = Config::parse(
            "[remote]\nindicator = \"both\"\ncolor = \"#00ff00\"\n\
             programs = [\"kubectl\", \"a-name-of-more-than-15-bytes\"]\n",
        )
        .unwrap();
        let mark = config.mark().unwrap();
        assert!(mark.badge && mark.frame);
        assert_eq!(mark.color, 0x00ff00);
        #[cfg(target_os = "macos")]
        let expected = "a-name-of-more-than-15-bytes";
        #[cfg(not(target_os = "macos"))]
        let expected = "a-name-of-more-";
        assert_eq!(config.remote_programs(), ["kubectl", expected]);
        let off = Config::parse("[remote]\nindicator = \"none\"\n").unwrap();
        assert_eq!(off.mark(), None);
        let err = Config::parse("[remote]\nprograms = [\"/usr/bin/ssh\"]\n").unwrap_err();
        assert_eq!(
            err.line,
            "config.toml: remote.programs must be program names, not paths"
        );
    }

    #[test]
    fn errors_name_the_key() {
        let err = Config::parse("[font]\nsize = 14\nfamliy = \"x\"\n").unwrap_err();
        assert!(
            err.full.contains("famliy") && err.full.contains("line 3"),
            "{err:?}"
        );
        assert!(
            err.line
                .starts_with("config.toml line 3: unknown field `famliy`"),
            "{err:?}"
        );
        assert!(!err.line.contains('\n'), "{err:?}");
        let err = Config::parse("[colors]\nforeground = \"red\"\n").unwrap_err();
        assert!(
            err.line.contains("#rrggbb") && err.line.contains("line 2"),
            "{err:?}"
        );
        let err = Config::parse("[font]\nsize = \"big\"\n").unwrap_err();
        assert!(err.full.contains("size"), "{err:?}");
        let err = Config::parse("[scrollback]\nlines = 1000000\n").unwrap_err();
        assert_eq!(
            err.line,
            "config.toml: scrollback.lines must be 0 to 100000"
        );
    }

    #[test]
    fn cursor_settings_parse() {
        let config = Config::parse("[cursor]\nstyle = \"beam\"\nblink = true\n").unwrap();
        assert_eq!(config.cursor.style, Some(CursorStyle::Beam));
        assert_eq!(config.cursor.blink, Some(true));
        let err = Config::parse("[cursor]\nstyle = \"bar\"\n").unwrap_err();
        assert!(err.line.contains("bar"), "{err:?}");
    }

    #[test]
    fn window_settings_parse() {
        let config = Config::parse("[window]\nopacity = 0.8\nblur = true\n").unwrap();
        assert_eq!(config.window.opacity, Some(0.8));
        assert_eq!(config.window.blur, Some(true));
        assert!(Config::parse("[window]\nblur = 1\n").is_err());
    }

    #[test]
    fn keyboard_option_as_alt_parses() {
        assert_eq!(Config::parse("").unwrap().keyboard.option_as_alt, None);
        for (raw, expected) in [
            ("none", OptionAsAlt::None),
            ("left", OptionAsAlt::Left),
            ("right", OptionAsAlt::Right),
            ("both", OptionAsAlt::Both),
        ] {
            let cfg = Config::parse(&format!("[keyboard]\noption_as_alt = \"{raw}\"\n")).unwrap();
            assert_eq!(cfg.keyboard.option_as_alt, Some(expected));
        }
        assert!(Config::parse("[keyboard]\noption_as_alt = \"invalid\"\n").is_err());
    }
}
