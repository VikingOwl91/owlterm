//! Wire protocol shared by every transport: length-prefixed postcard frames.

use std::net::SocketAddr;
use std::path::PathBuf;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub type PaneId = u32;
/// A window's panes and their layout, kept in the daemon while no window
/// shows them.
pub type SessionId = u32;

/// The newest protocol this build speaks. An additive change (a message
/// appended) raises only this; senders check `Agreed::version` before using
/// what the peer may not know. 10: sessions (`Join`, `Sessions`); 11:
/// `Switch`; 12: `Watch`; 13: `Foreground`; 14: reload (`Session`,
/// `Reloading`, `Request::Reload`); 15: `Open`; 16: `Activity`.
pub const PROTOCOL: u16 = 16;
/// The first protocol with sessions; older daemons show every window the
/// same panes.
pub const SESSIONS: u16 = 10;
/// The first protocol with `Switch`.
#[cfg_attr(not(feature = "ui"), allow(dead_code))]
pub const SWITCH: u16 = 11;
/// The first protocol with `Watch`.
pub const WATCH: u16 = 12;
/// The first protocol with `Foreground`.
pub const FOREGROUND: u16 = 13;
/// The first protocol of a daemon that replaces itself and of windows
/// that find it again.
pub const RELOAD: u16 = 14;
/// The first protocol with `Open`.
pub const OPEN: u16 = 15;
/// The first protocol with `Activity`.
pub const ACTIVITY: u16 = 16;
/// The oldest protocol this build speaks. A change older peers cannot read
/// raises it to `PROTOCOL`; the local socket is named after it, so daemons
/// of different epochs run side by side. postcard is positional: changing
/// any message's fields is such a change, as one build speaks one shape.
pub const MIN_PROTOCOL: u16 = 9;
/// Optional features, one bit each; a connection uses those both sides set.
pub const CAPABILITIES: u64 = CAP_PAIR | CAP_VISIT | CAP_END;
/// Knows `Request::PairCode` and `Request::Pair`. They stand beside the framed
/// protocol, so they need no version of it.
pub const CAP_PAIR: u64 = 1;
/// Knows `ClientMsg::Visit`, `ServerMsg::Visiting` and `ServerMsg::Visit`.
pub const CAP_VISIT: u64 = 1 << 1;
/// Knows `ClientMsg::Details` and `ClientMsg::End`, and their answers.
pub const CAP_END: u64 = 1 << 2;
const MAX_FRAME: usize = 16 << 20;
/// The largest window, in cells. A screen of this size fits a frame even
/// with every cell a character of four bytes in colours of its own, and
/// the daemon never keeps a grid larger than a window asked for in earnest.
pub const MAX_COLS: u16 = 1000;
pub const MAX_ROWS: u16 = 500;
/// The longest title a pane keeps, in bytes. Every `Screen` carries the
/// title, and a window sets it in one Wayland message of at most 4096
/// bytes.
pub const MAX_TITLE: usize = 1024;

/// `title` cut to `MAX_TITLE` bytes, between two characters.
pub fn fit_title(title: &str) -> &str {
    &title[..title.floor_char_boundary(MAX_TITLE)]
}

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
    /// The daemon replaces itself with the installed binary and keeps
    /// its panes. One more byte follows: 1 to go on although the screens
    /// do not come along. Answered with `ReloadReply`s. Local socket
    /// only (`RELOAD`).
    Reload = 4,
    /// The daemon makes a code for `owlterm pair`; answered with a
    /// `pair::PairCodeReply` frame. Local socket only (`CAP_PAIR`).
    PairCode = 5,
    /// A `pair::PairRequest` frame follows, answered with a
    /// `pair::PairReply`: the one request that needs no token. QUIC only
    /// (`CAP_PAIR`).
    Pair = 6,
}

/// A daemon's answer to `Reload`. `going: false` is a refusal, with why.
/// `going: true` comes right before it replaces itself: the connection
/// then closes, or a refusal follows if that failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReloadReply {
    pub going: bool,
    pub note: String,
}

impl ReloadReply {
    pub async fn write<W: AsyncWrite + Unpin + ?Sized>(&self, w: &mut W) -> Result<()> {
        let note = &self.note.as_bytes()[..self.note.len().min(usize::from(u16::MAX))];
        w.write_u8(u8::from(self.going)).await?;
        w.write_u16(note.len() as u16).await?;
        w.write_all(note).await?;
        w.flush().await?;
        Ok(())
    }

    /// None once the daemon has closed the connection.
    pub async fn read<R: AsyncRead + Unpin + ?Sized>(r: &mut R) -> Result<Option<ReloadReply>> {
        let going = match r.read_u8().await {
            Ok(byte) => byte == 1,
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let mut note = vec![0; usize::from(r.read_u16().await?)];
        r.read_exact(&mut note).await?;
        Ok(Some(ReloadReply {
            going,
            note: String::from_utf8_lossy(&note).into_owned(),
        }))
    }
}

impl Request {
    pub fn from_byte(b: u8) -> Option<Request> {
        match b {
            1 => Some(Request::Session),
            2 => Some(Request::Status),
            3 => Some(Request::ShutdownIfIdle),
            4 => Some(Request::Reload),
            5 => Some(Request::PairCode),
            6 => Some(Request::Pair),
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
    /// On a press: the window selects with this button itself until its
    /// release, so no motion follows and the program gets none of it.
    pub local: bool,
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
    /// Subscribe to layout and screen updates of a session of its own:
    /// the one a fresh daemon started with if no window took it, else a
    /// new one. The size is the client's whole window in cells. Daemons
    /// before `SESSIONS` have one layout for every window.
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
    /// Moves the moving end of the selection a window follows itself
    /// (`MouseInput::local`), on release and before a copy.
    SelectTo {
        pane: PaneId,
        point: GridPoint,
        right_half: bool,
    },
    /// Like `Attach`, for a session that exists (`SESSIONS`).
    Join {
        session: SessionId,
        cols: u16,
        rows: u16,
    },
    /// Asks for the sessions, answered with `Sessions` (`SESSIONS`).
    Sessions,
    /// `owlterm attach` typed in a pane: the windows showing the pane's
    /// session show `session` instead, or the one detached last. `pgid`
    /// must be the pane's foreground group, so the attach was typed there.
    /// The session left ends when it was only that pane's shell running
    /// nothing but process `pid` (the attach). `instance` is the pane's
    /// OWLTERM_DAEMON; for another daemon's pane nothing switches.
    /// Answered with `Switched` (`SWITCH`).
    Switch {
        instance: String,
        pane: PaneId,
        session: Option<SessionId>,
        pgid: u32,
        pid: u32,
    },
    /// Sends the layout and screens of `session`, or of the one ctl
    /// commands go to, as to a window of it, without being one: the
    /// session keeps its size, and stays detached if it was (`WATCH`).
    Watch {
        session: Option<SessionId>,
    },
    /// Asks how much a pane has put out, or the focused one of the
    /// session ctl commands go to; answered with an `Activity`
    /// (`ACTIVITY`).
    Activity {
        pane: Option<PaneId>,
    },
    /// `owlterm --quic` typed in a pane: the window it was typed in shows
    /// a session of the daemon at `place` until that ends or is left.
    /// `instance`, `pane` and `pgid` are as in `Switch`. Answered with
    /// `Visiting`. Local socket only (`CAP_VISIT`).
    Visit {
        instance: String,
        pane: PaneId,
        pgid: u32,
        place: Place,
    },
    /// Asks what runs in the sessions, answered with `Details` (`CAP_END`).
    Details,
    /// Ends sessions as closing their panes would. One that runs a program
    /// is kept unless `running`, one that a window shows unless `shown`.
    /// Answered with `Ended` (`CAP_END`).
    End {
        sessions: Vec<SessionId>,
        running: bool,
        shown: bool,
    },
}

/// A daemon elsewhere and what to show of it. The files are on the machine
/// of the window, named from the root.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq)]
pub struct Place {
    pub addr: SocketAddr,
    pub cert: PathBuf,
    pub token: Option<String>,
    pub token_file: PathBuf,
    /// A session that runs there, or a new one.
    pub session: Option<SessionId>,
    /// What its panes are marked with, if it is on another machine.
    pub host: Option<String>,
}

impl std::fmt::Debug for Place {
    /// Without the token: this goes into logs.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Place({}, session {:?})", self.addr, self.session)
    }
}

/// What became of a `Visit`.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum Visiting {
    /// The window has been told to go there.
    Here,
    /// Not typed in a window of this daemon: it needs one of its own.
    NoWindow,
    /// The window is of an owlterm that cannot.
    OldWindow,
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
    Sessions(Vec<SessionInfo>),
    /// The session the windows show now; None if no window of this daemon
    /// shows the pane, so the attach needs a window of its own.
    Switched(Option<SessionId>),
    /// The programs of a pane's foreground job that read its terminal,
    /// the job's leader first: what a window knows a pane on `ssh` by,
    /// and where that goes. Sent with a pane's first screen and when
    /// they change (`FOREGROUND`).
    Foreground {
        pane: PaneId,
        programs: Vec<Program>,
    },
    /// The session the window shows, sent when it attaches and when that
    /// changes: what it asks for again after `Reloading` (`RELOAD`).
    Session(SessionId),
    /// The daemon replaces itself and closes this connection: the same
    /// sessions are there to `Join` on a new one in a moment (`RELOAD`).
    Reloading,
    /// The target of the link at the vi cursor, in answer to the key that
    /// opens it: the window that pressed it opens it (`OPEN`).
    Open(String),
    /// The bytes the programs of a pane have written so far, which only
    /// ever grow; None for a pane that has ended (`ACTIVITY`).
    Activity {
        pane: PaneId,
        output: Option<u64>,
    },
    /// The answer to `ClientMsg::Visit` (`CAP_VISIT`).
    Visiting(Visiting),
    /// The window shows this place next, and comes back afterwards. Only to
    /// windows on the local socket, and only they follow it (`CAP_VISIT`).
    Visit(Place),
    /// What runs in the sessions, by number (`CAP_END`).
    Details(Vec<SessionDetail>),
    /// What became of each session of a `ClientMsg::End` (`CAP_END`).
    Ended(Vec<(SessionId, Ending)>),
}

/// What runs in a session, for a person to tell it from others.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct SessionDetail {
    pub id: SessionId,
    /// The focused one first.
    pub panes: Vec<PaneDetail>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct PaneDetail {
    /// The name of the process the pane was started with.
    pub shell: String,
    /// Where that is, with `~` for the home directory there.
    pub dir: Option<String>,
    /// What runs in the pane beside an idle shell, the foreground job
    /// first. Empty at a prompt.
    pub running: Vec<Program>,
}

/// What became of a session that was to end.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub enum Ending {
    /// It has ended, and this ran in it.
    Ended(Vec<PaneDetail>),
    /// Kept: programs run in it.
    Running(Vec<PaneDetail>),
    /// Kept: a window shows it.
    Shown,
    /// There is none of that number.
    Unknown,
}

/// A program of a pane's foreground job.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq)]
pub struct Program {
    /// Its process name: the program's, cut to 15 bytes by the kernel.
    pub name: String,
    /// What it was started with, without its own name; the first
    /// `MAX_ARGS` bytes of it.
    pub args: Vec<String>,
}

/// The most a `Program` keeps of its arguments, in bytes.
pub const MAX_ARGS: usize = 2048;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct SessionInfo {
    pub id: SessionId,
    pub panes: u32,
    /// Windows showing it; none when detached.
    pub windows: u32,
    /// Its focused pane's title.
    pub title: String,
    /// When its last window closed, as a count: the highest is the most
    /// recently detached. None while a window shows it.
    pub detached: Option<u64>,
    /// Where ctl commands without a pane go.
    pub active: bool,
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

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Screen {
    pub pane: PaneId,
    pub cols: u16,
    pub rows: u16,
    /// Row-major, `cols * rows` entries.
    pub cells: Vec<Cell>,
    /// Per row: it continues on the next one.
    pub wrapped: Vec<bool>,
    pub cursor: Option<Cursor>,
    pub title: String,
    /// Lines scrolled back from the bottom, and lines of history.
    pub offset: u32,
    pub history: u32,
    /// `MODE_*` bits.
    pub modes: u8,
    /// Colours a program set (OSC 10, 11, 12), over every window's own.
    pub fg: Option<u32>,
    pub bg: Option<u32>,
    pub cursor_color: Option<u32>,
    pub selection: Option<SelectionRange>,
    /// What few cells have: underline colours and links, by row.
    pub spans: Vec<Span>,
    /// The links' URIs, which `SpanKind::Link` indexes.
    pub links: Vec<String>,
}

/// The program wants mouse events.
pub const MODE_MOUSE: u8 = 1;
pub const MODE_VI: u8 = 2;
pub const MODE_ALT_SCREEN: u8 = 4;

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cursor {
    pub col: u16,
    pub row: u16,
    /// What a program asked for (DECSCUSR); None leaves it to the window.
    pub shape: Option<CursorShape>,
    pub blink: Option<bool>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorShape {
    Block,
    Beam,
    Underline,
}

/// A place in a pane's text: line 0 is the top of the screen when it is
/// scrolled to the bottom, history lines are negative. Row `r` of a screen
/// is line `r - offset`.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct GridPoint {
    pub line: i32,
    pub col: u16,
}

/// A selection as it covers cells, expanded to words or lines.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub struct SelectionRange {
    pub start: GridPoint,
    pub end: GridPoint,
    pub block: bool,
}

impl SelectionRange {
    #[cfg_attr(not(feature = "ui"), allow(dead_code))]
    /// The columns it covers on `line`, first and last.
    pub fn columns(&self, line: i32, cols: u16) -> Option<(u16, u16)> {
        if line < self.start.line || line > self.end.line || cols == 0 {
            return None;
        }
        let last = cols - 1;
        if self.block {
            return Some((self.start.col.min(last), self.end.col.min(last)));
        }
        let first = if line == self.start.line {
            self.start.col
        } else {
            0
        };
        let end = if line == self.end.line {
            self.end.col
        } else {
            last
        };
        (first <= end).then_some((first.min(last), end.min(last)))
    }
}

/// Cells `start..end` of row `row` have `kind`.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub struct Span {
    pub row: u16,
    pub start: u16,
    pub end: u16,
    pub kind: SpanKind,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpanKind {
    /// SGR 58; without one an underline has the text's colour.
    UnderlineColor(Color),
    /// An OSC 8 link, as an index into `Screen::links`. Cells of one link
    /// share the index, across rows too.
    Link(u16),
}

pub const FLAG_BOLD: u16 = 1;
pub const FLAG_ITALIC: u16 = 1 << 1;
pub const FLAG_DIM: u16 = 1 << 2;
pub const FLAG_INVERSE: u16 = 1 << 3;
pub const FLAG_STRIKE: u16 = 1 << 4;
/// The first half of a double-width character; the second is a blank.
pub const FLAG_WIDE: u16 = 1 << 5;
const UNDERLINE_SHIFT: u16 = 8;
const UNDERLINE_MASK: u16 = 0b111 << UNDERLINE_SHIFT;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Underline {
    None,
    Single,
    Double,
    Curly,
    Dotted,
    Dashed,
}

impl Underline {
    #[cfg_attr(not(feature = "ui"), allow(dead_code))]
    const ALL: [Underline; 6] = [
        Underline::None,
        Underline::Single,
        Underline::Double,
        Underline::Curly,
        Underline::Dotted,
        Underline::Dashed,
    ];

    /// Its bits in `Cell::flags`.
    pub fn flag(self) -> u16 {
        (self as u16) << UNDERLINE_SHIFT
    }
}

/// A colour as the program set it, resolved by each window against its own
/// palette (`palette::Palette::cell`).
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum Color {
    /// The default foreground or background.
    Fg,
    Bg,
    /// ANSI colours 0-15; bold makes 0-7 bright.
    Ansi(u8),
    /// The 256-colour palette.
    Index(u8),
    /// 0xRRGGBB.
    Rgb(u32),
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cell {
    pub ch: char,
    pub fg: Color,
    pub bg: Color,
    /// `FLAG_*` bits and an `Underline`.
    pub flags: u16,
}

impl Cell {
    #[cfg_attr(not(feature = "ui"), allow(dead_code))]
    pub fn underline(&self) -> Underline {
        let i = (self.flags & UNDERLINE_MASK) >> UNDERLINE_SHIFT;
        Underline::ALL
            .get(usize::from(i))
            .copied()
            .unwrap_or(Underline::Single)
    }

    pub fn set_underline(&mut self, underline: Underline) {
        self.flags = self.flags & !UNDERLINE_MASK | underline.flag();
    }
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct PaneInfo {
    pub id: PaneId,
    pub cols: u16,
    pub rows: u16,
    pub title: String,
    pub focused: bool,
}

/// A frame over the limit, with its size. Neither side reads one, so
/// neither sends one: nothing of it has gone out and the stream is whole.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameTooLarge(pub usize);

impl std::fmt::Display for FrameTooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let FrameTooLarge(len) = self;
        write!(f, "frame of {len} bytes exceeds the {MAX_FRAME} byte limit")
    }
}

impl std::error::Error for FrameTooLarge {}

/// Writes one frame. A message too large for one fails with
/// `FrameTooLarge` before anything is written.
pub async fn write_msg<W, T>(w: &mut W, msg: &T) -> Result<()>
where
    W: AsyncWrite + Unpin + ?Sized,
    T: Serialize,
{
    let buf = postcard::to_stdvec(msg)?;
    if buf.len() > MAX_FRAME {
        return Err(FrameTooLarge(buf.len()).into());
    }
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
        return Err(FrameTooLarge(len).into());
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
    fn titles_are_cut_between_characters() {
        assert_eq!(fit_title("short"), "short");
        // 'é' is two bytes: an odd limit must not split one.
        let long = format!("a{}", "é".repeat(MAX_TITLE));
        let cut = fit_title(&long);
        assert_eq!(cut.len(), MAX_TITLE - 1);
        assert!(cut.ends_with('é'));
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

    /// One of each wire shape. postcard is positional, so a change to any
    /// field changes these bytes: then the change needs a new protocol
    /// (`MIN_PROTOCOL`), and this test new bytes.
    fn samples() -> (Screen, ClientMsg) {
        let mut cell = Cell {
            ch: 'é',
            fg: Color::Ansi(1),
            bg: Color::Rgb(0x123456),
            flags: FLAG_BOLD | FLAG_WIDE,
        };
        cell.set_underline(Underline::Curly);
        let screen = Screen {
            pane: 7,
            cols: 2,
            rows: 1,
            cells: vec![
                cell,
                Cell {
                    ch: ' ',
                    fg: Color::Fg,
                    bg: Color::Index(200),
                    flags: 0,
                },
            ],
            wrapped: vec![true],
            cursor: Some(Cursor {
                col: 1,
                row: 0,
                shape: Some(CursorShape::Beam),
                blink: None,
            }),
            title: "t".into(),
            offset: 3,
            history: 300,
            modes: MODE_MOUSE | MODE_VI,
            fg: None,
            bg: Some(0x000080),
            cursor_color: None,
            selection: Some(SelectionRange {
                start: GridPoint { line: -2, col: 1 },
                end: GridPoint { line: 0, col: 0 },
                block: false,
            }),
            spans: vec![
                Span {
                    row: 0,
                    start: 0,
                    end: 1,
                    kind: SpanKind::UnderlineColor(Color::Bg),
                },
                Span {
                    row: 0,
                    start: 1,
                    end: 2,
                    kind: SpanKind::Link(0),
                },
            ],
            links: vec!["u".into()],
        };
        let msg = ClientMsg::SelectTo {
            pane: 7,
            point: GridPoint { line: -1, col: 2 },
            right_half: true,
        };
        (screen, msg)
    }

    #[test]
    fn wire_shapes_stay_put() {
        let (screen, msg) = samples();
        let screen = postcard::to_stdvec(&ServerMsg::Screen(screen)).unwrap();
        let msg = postcard::to_stdvec(&msg).unwrap();
        assert_eq!(MIN_PROTOCOL, 9, "new protocol, new bytes below");
        assert_eq!(
            screen,
            [
                4, 7, 2, 1, 2, 2, 195, 169, 2, 1, 4, 214, 232, 72, 161, 6, 1, 32, 0, 3, 200, 0, 1,
                1, 1, 1, 0, 1, 1, 0, 1, 116, 3, 172, 2, 3, 0, 1, 128, 1, 0, 1, 3, 1, 0, 0, 0, 2, 0,
                0, 1, 0, 1, 0, 1, 2, 1, 0, 1, 1, 117
            ]
        );
        assert_eq!(msg, [17, 7, 1, 2, 1]);
        let foreground = ServerMsg::Foreground {
            pane: 7,
            programs: vec![Program {
                name: "ssh".into(),
                args: vec!["h".into()],
            }],
        };
        assert_eq!(
            postcard::to_stdvec(&foreground).unwrap(),
            [11, 7, 1, 3, 115, 115, 104, 1, 1, 104]
        );
        let session = postcard::to_stdvec(&ServerMsg::Session(300)).unwrap();
        assert_eq!(session, [12, 172, 2]);
        assert_eq!(postcard::to_stdvec(&ServerMsg::Reloading).unwrap(), [13]);
        // Behind a capability, not a version: these stay put as well.
        let end = ClientMsg::End {
            sessions: vec![5],
            running: true,
            shown: false,
        };
        assert_eq!(postcard::to_stdvec(&end).unwrap(), [25, 1, 5, 1, 0]);
        let pane = PaneDetail {
            shell: "sh".into(),
            dir: Some("~".into()),
            running: Vec::new(),
        };
        let ended = ServerMsg::Ended(vec![(5, Ending::Ended(vec![pane])), (6, Ending::Shown)]);
        assert_eq!(
            postcard::to_stdvec(&ended).unwrap(),
            [19, 2, 5, 0, 1, 2, 115, 104, 1, 1, 126, 0, 6, 2]
        );
    }

    #[test]
    fn the_largest_screen_fits_a_frame() {
        let mut cell = Cell {
            ch: char::MAX,
            fg: Color::Rgb(0xffffff),
            bg: Color::Rgb(0xffffff),
            flags: u16::MAX,
        };
        cell.set_underline(Underline::Dashed);
        let (screen, _) = samples();
        let screen = Screen {
            cols: MAX_COLS,
            rows: MAX_ROWS,
            cells: vec![cell; usize::from(MAX_COLS) * usize::from(MAX_ROWS)],
            wrapped: vec![true; usize::from(MAX_ROWS)],
            title: "t".repeat(MAX_TITLE),
            ..screen
        };
        let frame = postcard::to_stdvec(&ServerMsg::Screen(screen)).unwrap();
        assert!(frame.len() <= MAX_FRAME, "{} bytes", frame.len());
    }

    #[tokio::test]
    async fn a_frame_too_large_is_not_sent() {
        let (mut a, mut b) = tokio::io::duplex(1024);
        let paste = ClientMsg::Paste("x".repeat(MAX_FRAME));
        let refused = write_msg(&mut a, &paste).await.unwrap_err();
        let size = refused.downcast_ref::<FrameTooLarge>().expect("too large");
        assert!(size.0 > MAX_FRAME);
        // Nothing of it went out: the next frame is read as one.
        write_msg(&mut a, &ClientMsg::Ping).await.unwrap();
        let next: ClientMsg = read_msg(&mut b).await.unwrap().unwrap();
        assert!(matches!(next, ClientMsg::Ping));
        // And a peer that sends one anyway is not read.
        a.write_u32(MAX_FRAME as u32 + 1).await.unwrap();
        let read = read_msg::<_, ClientMsg>(&mut b).await.unwrap_err();
        assert!(read.is::<FrameTooLarge>());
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
