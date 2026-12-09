//! Wire protocol shared by every transport: length-prefixed postcard frames.

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub type PaneId = u32;

pub const VERSION: u32 = 3;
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
    F(u8),
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Mods {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub enum Key {
    /// Text as produced by the keymap, control characters included.
    Text(String),
    Named(NamedKey),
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
    Key {
        key: Key,
        mods: Mods,
    },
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
        let msg = ClientMsg::Key {
            key: Key::Text("é".into()),
            mods: Mods {
                ctrl: true,
                ..Default::default()
            },
        };
        write_msg(&mut a, &msg).await.unwrap();
        drop(a);
        let got: ClientMsg = read_msg(&mut b).await.unwrap().unwrap();
        assert!(
            matches!(got, ClientMsg::Key { key: Key::Text(ref s), mods } if s == "é" && mods.ctrl)
        );
        assert!(read_msg::<_, ClientMsg>(&mut b).await.unwrap().is_none());
    }
}
