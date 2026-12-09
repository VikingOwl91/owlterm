//! Wire protocol shared by every transport: length-prefixed postcard frames.

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub type PaneId = u32;

/// The newest protocol this build speaks. An additive change (a message
/// appended) raises only this; senders check `Agreed::version` before using
/// what the peer may not know.
pub const PROTOCOL: u16 = 8;
/// The oldest protocol this build speaks. A change older peers cannot read
/// raises it to `PROTOCOL`; the local socket is named after it, so daemons
/// of different epochs run side by side.
pub const MIN_PROTOCOL: u16 = 8;
/// Optional features, one bit each; a connection uses those both sides set.
pub const CAPABILITIES: u64 = 0;
const MAX_FRAME: usize = 16 << 20;

/// The unversioned start of every connection, before any postcard frame,
/// in both directions: magic, protocol range, capabilities. Never changes,
/// so any two owlterm builds from this one on can tell why they cannot talk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bootstrap {
    pub min: u16,
    pub max: u16,
    pub caps: u64,
}

const MAGIC: [u8; 4] = *b"OWLT";

/// What the protocol of a connection is: the newest version both sides
/// speak, and the capabilities both have.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Agreed {
    pub version: u16,
    pub caps: u64,
}

impl Bootstrap {
    pub const OURS: Bootstrap = Bootstrap {
        min: MIN_PROTOCOL,
        max: PROTOCOL,
        caps: CAPABILITIES,
    };

    pub fn encode(&self) -> [u8; 16] {
        let mut out = [0; 16];
        out[..4].copy_from_slice(&MAGIC);
        out[4..6].copy_from_slice(&self.min.to_be_bytes());
        out[6..8].copy_from_slice(&self.max.to_be_bytes());
        out[8..].copy_from_slice(&self.caps.to_be_bytes());
        out
    }

    pub fn decode(bytes: &[u8; 16]) -> Result<Bootstrap> {
        if bytes[..4] != MAGIC {
            bail!("not an owlterm peer, or one older than the protocol handshake");
        }
        let u16_at = |i: usize| u16::from_be_bytes([bytes[i], bytes[i + 1]]);
        Ok(Bootstrap {
            min: u16_at(4),
            max: u16_at(6),
            caps: u64::from_be_bytes(bytes[8..].try_into().unwrap()),
        })
    }

    /// The protocol two sides share, if their ranges overlap.
    pub fn agree(&self, peer: &Bootstrap) -> Option<Agreed> {
        let version = self.max.min(peer.max);
        (version >= self.min.max(peer.min)).then_some(Agreed {
            version,
            caps: self.caps & peer.caps,
        })
    }

    /// The range as people read it: `8` or `8-10`.
    pub fn range(&self) -> String {
        if self.min == self.max {
            self.max.to_string()
        } else {
            format!("{}-{}", self.min, self.max)
        }
    }

    pub async fn write<W: AsyncWrite + Unpin + ?Sized>(&self, w: &mut W) -> Result<()> {
        w.write_all(&self.encode()).await?;
        Ok(())
    }

    pub async fn read<R: AsyncRead + Unpin + ?Sized>(r: &mut R) -> Result<Bootstrap> {
        let mut bytes = [0; 16];
        match r.read_exact(&mut bytes).await {
            Ok(_) => Bootstrap::decode(&bytes),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::ConnectionReset
                ) =>
            {
                bail!(
                    "the peer closed the connection: an owlterm older than the protocol handshake?"
                )
            }
            Err(e) => Err(e.into()),
        }
    }
}

/// What a client wants, the byte after its `Bootstrap`. Fixed like it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Request {
    /// The framed protocol follows, starting with `ClientMsg::Hello`.
    Session = 1,
    /// Answered with a `Status`. Local socket only.
    Status = 2,
    /// The daemon exits if it has no pane and no window; answered with a
    /// `Status` from before. Local socket only.
    ShutdownIfIdle = 3,
}

impl Request {
    pub fn from_byte(b: u8) -> Option<Request> {
        match b {
            1 => Some(Request::Session),
            2 => Some(Request::Status),
            3 => Some(Request::ShutdownIfIdle),
            _ => None,
        }
    }
}

/// A daemon's answer to `Status` and `ShutdownIfIdle`: 8 bytes, fixed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Status {
    pub panes: u32,
    pub windows: u32,
}

impl Status {
    /// Nothing to lose: no pane and no window.
    pub fn is_idle(&self) -> bool {
        self.panes == 0 && self.windows == 0
    }

    pub async fn write<W: AsyncWrite + Unpin + ?Sized>(&self, w: &mut W) -> Result<()> {
        w.write_u32(self.panes).await?;
        w.write_u32(self.windows).await?;
        w.flush().await?;
        Ok(())
    }

    pub async fn read<R: AsyncRead + Unpin + ?Sized>(r: &mut R) -> Result<Status> {
        Ok(Status {
            panes: r.read_u32().await?,
            windows: r.read_u32().await?,
        })
    }
}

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
    /// Renegotiates the protocol on a live connection; the daemon answers
    /// with its own. Stays the first variant in every version.
    Rehandshake(Handshake),
    /// The first frame of a session.
    Hello {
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

/// A `Bootstrap` inside the framed protocol, for `Rehandshake`.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub struct Handshake {
    pub min: u16,
    pub max: u16,
    pub caps: u64,
    /// Set on the reply. Either side may open an exchange; only an
    /// opening gets one, so an exchange is two messages.
    pub answer: bool,
}

impl Handshake {
    /// Ours, opening an exchange.
    pub fn open() -> Handshake {
        Bootstrap::OURS.into()
    }

    /// What to send back for this one: ours to an opening, nothing to an
    /// answer.
    pub fn reply(&self) -> Option<Handshake> {
        (!self.answer).then(|| Handshake {
            answer: true,
            ..Handshake::open()
        })
    }
}

impl From<Bootstrap> for Handshake {
    fn from(b: Bootstrap) -> Handshake {
        Handshake {
            min: b.min,
            max: b.max,
            caps: b.caps,
            answer: false,
        }
    }
}

impl From<Handshake> for Bootstrap {
    fn from(h: Handshake) -> Bootstrap {
        Bootstrap {
            min: h.min,
            max: h.max,
            caps: h.caps,
        }
    }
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
    /// Renegotiates the protocol on a live connection, as after the daemon
    /// was replaced in place; the client answers with its own. Stays the
    /// first variant in every version.
    Rehandshake(Handshake),
    Welcome,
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

    #[test]
    fn bootstrap_roundtrip_and_agreement() {
        let range = |min, max| Bootstrap {
            min,
            max,
            caps: 0b101,
        };
        let b = range(8, 10);
        assert_eq!(Bootstrap::decode(&b.encode()).unwrap(), b);
        assert_eq!(&b.encode()[..4], b"OWLT");
        let mut junk = b.encode();
        junk[0] = b'X';
        assert!(Bootstrap::decode(&junk).is_err());
        // The newest both speak, the capabilities both have.
        let other = Bootstrap {
            caps: 0b100,
            ..range(9, 12)
        };
        assert_eq!(
            b.agree(&other),
            Some(Agreed {
                version: 10,
                caps: 0b100
            })
        );
        assert_eq!(other.agree(&b), b.agree(&other));
        // An older peer still in range, one out of it.
        assert_eq!(b.agree(&range(7, 8)).map(|a| a.version), Some(8));
        assert_eq!(b.agree(&range(5, 7)), None);
        assert_eq!(b.agree(&range(11, 12)), None);
        assert_eq!(
            (range(8, 8).range(), b.range()),
            ("8".into(), "8-10".into())
        );
    }

    #[test]
    fn rehandshake_is_the_first_variant() {
        // Peers of any version must read it, so it never moves.
        let h = Handshake::open();
        assert_eq!(
            postcard::to_stdvec(&ClientMsg::Rehandshake(h)).unwrap()[0],
            0
        );
        assert_eq!(
            postcard::to_stdvec(&ServerMsg::Rehandshake(h)).unwrap()[0],
            0
        );
    }

    #[test]
    fn a_rehandshake_is_answered_once() {
        let opening = Handshake::open();
        let answer = opening.reply().expect("an opening gets an answer");
        assert!(answer.answer);
        assert_eq!(Bootstrap::from(answer), Bootstrap::OURS);
        assert_eq!(answer.reply(), None, "an answer gets none");
    }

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
