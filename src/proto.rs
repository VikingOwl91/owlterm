//! Wire protocol shared by every transport: length-prefixed postcard frames.

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub type PaneId = u32;

pub const VERSION: u32 = 7;
const MAX_FRAME: usize = 16 << 20;

/// How a pane is split. `Horizontal` puts the new pane to the right,
/// `Vertical` puts it below.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum SplitDir {
    Horizontal,
    Vertical,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Left,
    Right,
    Up,
    Down,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum NamedKey {
    Enter,
    Backspace,
    Tab,
    Escape,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
    Insert,
    Delete,
    /// F1 to F35.
    F(u8),
    /// The keypad's middle key without Num Lock.
    Begin,
    CapsLock,
    ScrollLock,
    NumLock,
    PrintScreen,
    Pause,
    Menu,
    LeftShift,
    LeftControl,
    LeftAlt,
    LeftSuper,
    LeftHyper,
    LeftMeta,
    RightShift,
    RightControl,
    RightAlt,
    RightSuper,
    RightHyper,
    RightMeta,
    IsoLevel3Shift,
    IsoLevel5Shift,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Mods {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    /// Super, the logo key.
    pub logo: bool,
    pub caps_lock: bool,
    pub num_lock: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    /// A key that types a character: the one it types without modifiers
    /// in the current layout (`a` for Shift+A, `1` for `!`).
    Char(char),
    Named(NamedKey),
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum KeyAction {
    #[default]
    Press,
    Repeat,
    Release,
}

/// A key event, as complete as the UI knows it: the daemon encodes it for
/// the pane's keyboard mode and drops what that mode does not report.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct KeyInput {
    pub key: Key,
    /// What the key types with Shift in the current layout, if that is
    /// another character.
    pub shifted: Option<char>,
    /// On the numeric keypad; `key` is then its twin on the main keyboard.
    pub keypad: bool,
    /// Modifier state for this event; for a modifier key, including its own
    /// press or release.
    pub mods: Mods,
    pub action: KeyAction,
    /// What the keymap typed, control characters included; empty on release.
    pub text: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Middle,
    Right,
    WheelUp,
    WheelDown,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseAction {
    Press,
    Release,
    Motion,
}

/// A pointer event on a pane's cell. The daemon reports it to the program
/// if it asked for mouse events, unless Shift is held; otherwise it is
/// owlterm's (focus, selection, scrolling).
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub struct MouseInput {
    pub pane: PaneId,
    pub col: u16,
    pub row: u16,
    /// In the right half of the cell, which decides whether a selection
    /// boundary takes the cell.
    pub right_half: bool,
    /// The button pressed or released; for motion, the one held, if any.
    pub button: Option<MouseButton>,
    pub action: MouseAction,
    /// 1, 2 or 3 for a single, double or triple click.
    pub clicks: u8,
    pub mods: Mods,
}

impl KeyInput {
    /// A press that types nothing itself, as `ctl key` sends.
    pub fn press(key: Key, mods: Mods) -> Self {
        Self {
            key,
            shifted: None,
            keypad: false,
            mods,
            action: KeyAction::Press,
            text: String::new(),
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub enum ClientMsg {
    Hello {
        version: u32,
        token: Option<String>,
    },
    /// Subscribe to layout and screen updates. The size is the client's
    /// whole window in cells.
    Attach {
        cols: u16,
        rows: u16,
    },
    Resize {
        cols: u16,
        rows: u16,
    },
    /// Raw bytes for a pane, the focused one if `pane` is `None`.
    Input {
        pane: Option<PaneId>,
        data: Vec<u8>,
    },
    /// A key for the focused pane, encoded by the daemon for the pane's modes.
    Key(KeyInput),
    Split(SplitDir),
    Focus(Direction),
    Close,
    List,
    Dump {
        pane: Option<PaneId>,
    },
    Ping,
    Shutdown,
    /// Clipboard text for the focused pane.
    Paste(String),
    Mouse(MouseInput),
    /// Asks for the selected text; answered with `Clipboard` if there is any.
    Copy,
    /// Settings from the window's config file for every pane.
    Config(TermConfig),
}

/// The terminal settings of the config file, which the daemon applies.
/// Unset ones keep the daemon's defaults.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq)]
pub struct TermConfig {
    pub foreground: Option<u32>,
    pub background: Option<u32>,
    /// ANSI colours 0-15.
    pub ansi: [Option<u32>; 16],
    /// Lines of history.
    pub scrollback: Option<u32>,
}

impl TermConfig {
    /// Whether any colour is set.
    pub fn has_colors(&self) -> bool {
        self.foreground.is_some()
            || self.background.is_some()
            || self.ansi.iter().any(Option::is_some)
    }
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub enum ServerMsg {
    Welcome {
        version: u32,
    },
    Error(String),
    Layout(Layout),
    Screen(Screen),
    Panes(Vec<PaneInfo>),
    Text {
        pane: PaneId,
        text: String,
    },
    Pong,
    /// Text a program copied (OSC 52), for the window's clipboard.
    Clipboard(String),
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    pub cols: u16,
    pub rows: u16,
    pub focused: Option<PaneId>,
    pub panes: Vec<PaneRect>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub struct PaneRect {
    pub id: PaneId,
    pub x: u16,
    pub y: u16,
    pub cols: u16,
    pub rows: u16,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Screen {
    pub pane: PaneId,
    pub cols: u16,
    pub rows: u16,
    /// Row-major, `cols * rows` entries.
    pub cells: Vec<Cell>,
    pub cursor: Option<(u16, u16)>,
    pub title: String,
}

pub const FLAG_BOLD: u8 = 1;
pub const FLAG_UNDERLINE: u8 = 2;
pub const FLAG_ITALIC: u8 = 4;

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cell {
    pub ch: char,
    /// 0xRRGGBB, already resolved against the palette and inverse.
    pub fg: u32,
    pub bg: u32,
    pub flags: u8,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct PaneInfo {
    pub id: PaneId,
    pub cols: u16,
    pub rows: u16,
    pub title: String,
    pub focused: bool,
}

pub async fn write_msg<W, T>(w: &mut W, msg: &T) -> Result<()>
where
    W: AsyncWrite + Unpin + ?Sized,
    T: Serialize,
{
    let buf = postcard::to_stdvec(msg)?;
    w.write_u32(buf.len() as u32).await?;
    w.write_all(&buf).await?;
    w.flush().await?;
    Ok(())
}

/// Reads one frame. `Ok(None)` means the peer closed the stream cleanly.
/// Not cancel-safe: run it in its own task, not as a `select!` branch.
pub async fn read_msg<R, T>(r: &mut R) -> Result<Option<T>>
where
    R: AsyncRead + Unpin + ?Sized,
    T: DeserializeOwned,
{
    let len = match r.read_u32().await {
        Ok(n) => n as usize,
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    if len > MAX_FRAME {
        bail!("frame of {len} bytes exceeds the {MAX_FRAME} byte limit");
    }
    let mut buf = vec![0; len];
    r.read_exact(&mut buf).await?;
    Ok(Some(postcard::from_bytes(&buf)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn frame_roundtrip() {
        let (mut a, mut b) = tokio::io::duplex(1024);
        let ctrl = Mods {
            ctrl: true,
            ..Default::default()
        };
        let input = KeyInput {
            text: "é".into(),
            ..KeyInput::press(Key::Char('e'), ctrl)
        };
        let msg = ClientMsg::Key(input.clone());
        write_msg(&mut a, &msg).await.unwrap();
        drop(a);
        let got: ClientMsg = read_msg(&mut b).await.unwrap().unwrap();
        assert!(matches!(got, ClientMsg::Key(ref k) if *k == input));
        assert!(read_msg::<_, ClientMsg>(&mut b).await.unwrap().is_none());
    }
}
