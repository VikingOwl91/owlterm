//! `owlterm ctl`: one-shot commands against the daemon, no display needed.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::{Subcommand, ValueEnum};

use crate::client;
use crate::proto::{
    self, ClientMsg, Direction, Key, KeyInput, Mods, NamedKey, PaneId, ServerMsg, SplitDir,
};
use crate::transport::{Conn, Target};

#[derive(Subcommand, Clone)]
pub enum CtlCmd {
    /// List panes.
    List,
    /// List sessions: a window's panes, kept while no window shows them.
    /// `owlterm attach ID` opens one.
    Sessions,
    /// Split the focused pane.
    Split {
        #[arg(value_enum, default_value_t = Split::Right)]
        dir: Split,
    },
    /// Move focus to the neighbouring pane.
    Focus {
        #[arg(value_enum)]
        dir: Dir,
    },
    /// Close the focused pane.
    Close,
    /// Set the size, in cells, that the layout is computed for.
    Resize { cols: u16, rows: u16 },
    /// Type text into a pane. Understands \n, \r, \t, \e and \\.
    Send {
        text: String,
        #[arg(long)]
        pane: Option<PaneId>,
    },
    /// Press a named key in the focused pane (enter, up, f5, ...).
    Key {
        name: String,
        #[arg(long)]
        ctrl: bool,
        #[arg(long)]
        alt: bool,
        #[arg(long)]
        shift: bool,
    },
    /// Print a pane's visible text.
    Dump {
        #[arg(long)]
        pane: Option<PaneId>,
    },
    /// Attach like a UI would and print what arrives.
    Watch {
        /// Stop after this many screen updates.
        #[arg(long, default_value_t = 1)]
        frames: usize,
        /// Give up after this many seconds.
        #[arg(long, default_value_t = 5)]
        timeout: u64,
    },
    #[command(hide = true)]
    Shutdown,
}

#[derive(ValueEnum, Clone, Copy)]
pub enum Split {
    Right,
    Down,
}

#[derive(ValueEnum, Clone, Copy)]
pub enum Dir {
    Left,
    Right,
    Up,
    Down,
}

pub async fn run(target: Target, cmd: CtlCmd) -> Result<()> {
    let mut conn = client::connect(&target).await?;
    let result = command(&mut conn, cmd).await;
    conn.close().await;
    result
}

async fn command(conn: &mut Conn, cmd: CtlCmd) -> Result<()> {
    let msg = match cmd {
        CtlCmd::List => {
            send(conn, ClientMsg::List).await?;
            if let ServerMsg::Panes(panes) = reply(conn).await? {
                for p in panes {
                    let mark = if p.focused { "*" } else { " " };
                    outln!("{mark}{:>3}  {}x{}  {}", p.id, p.cols, p.rows, p.title);
                }
            }
            return Ok(());
        }
        CtlCmd::Sessions => {
            for s in client::sessions(conn).await? {
                let mark = if s.active { "*" } else { " " };
                let shown = match s.windows {
                    0 => "detached".to_owned(),
                    1 => "1 window".to_owned(),
                    n => format!("{n} windows"),
                };
                let panes = if s.panes == 1 { "pane " } else { "panes" };
                outln!(
                    "{mark}{:>3}  {} {panes}  {shown:<9}  {}",
                    s.id,
                    s.panes,
                    s.title
                );
            }
            return Ok(());
        }
        CtlCmd::Dump { pane } => {
            send(conn, ClientMsg::Dump { pane }).await?;
            if let ServerMsg::Text { text, .. } = reply(conn).await? {
                out!("{text}");
            }
            return Ok(());
        }
        CtlCmd::Watch { frames, timeout } => {
            return tokio::time::timeout(Duration::from_secs(timeout), watch(conn, frames))
                .await
                .unwrap_or_else(|_| bail!("timed out"));
        }
        CtlCmd::Split { dir: Split::Right } => ClientMsg::Split(SplitDir::Horizontal),
        CtlCmd::Split { dir: Split::Down } => ClientMsg::Split(SplitDir::Vertical),
        CtlCmd::Focus { dir } => ClientMsg::Focus(match dir {
            Dir::Left => Direction::Left,
            Dir::Right => Direction::Right,
            Dir::Up => Direction::Up,
            Dir::Down => Direction::Down,
        }),
        CtlCmd::Close => ClientMsg::Close,
        CtlCmd::Resize { cols, rows } => ClientMsg::Resize { cols, rows },
        CtlCmd::Send { text, pane } => ClientMsg::Input {
            pane,
            data: unescape(&text).into_bytes(),
        },
        CtlCmd::Key {
            name,
            ctrl,
            alt,
            shift,
        } => {
            let mods = Mods {
                ctrl,
                alt,
                shift,
                ..Default::default()
            };
            ClientMsg::Key(KeyInput::press(Key::Named(parse_key(&name)?), mods))
        }
        CtlCmd::Shutdown => ClientMsg::Shutdown,
    };
    // A daemon answers a Shutdown itself and is gone after that: a Ping
    // behind it may find the connection closed.
    let stops = matches!(msg, ClientMsg::Shutdown);
    send(conn, msg).await?;
    // Requests are handled in order, so the Pong confirms ours went through.
    if !stops {
        send(conn, ClientMsg::Ping).await?;
    }
    loop {
        if let ServerMsg::Pong = reply(conn).await? {
            return Ok(());
        }
    }
}

async fn watch(conn: &mut Conn, frames: usize) -> Result<()> {
    let version = conn.agreed.map_or(0, |a| a.version);
    let attach = if version >= proto::WATCH {
        ClientMsg::Watch { session: None }
    } else {
        // An older daemon shows a session to windows only, and a window
        // sets the size.
        let (cols, rows) = (80, 24);
        eprintln!("owlterm: the daemon is older and resizes the session to {cols}x{rows}");
        if version >= proto::SESSIONS {
            // The session ctl commands go to; a plain Attach would start
            // one.
            let sessions = client::sessions(conn).await?;
            let session = sessions
                .iter()
                .find(|s| s.active)
                .or(sessions.first())
                .context("no session")?;
            ClientMsg::Join {
                session: session.id,
                cols,
                rows,
            }
        } else {
            ClientMsg::Attach { cols, rows }
        }
    };
    send(conn, attach).await?;
    let mut seen = 0;
    while seen < frames {
        match reply(conn).await? {
            ServerMsg::Layout(l) => outln!(
                "layout {}x{} focused={:?} panes={:?}",
                l.cols,
                l.rows,
                l.focused,
                l.panes
            ),
            ServerMsg::Screen(s) => {
                seen += 1;
                let first = s
                    .cells
                    .chunks(s.cols as usize)
                    .map(|row| row.iter().map(|c| c.ch).collect::<String>());
                let text: Vec<_> = first
                    .map(|l| l.trim_end().to_owned())
                    .filter(|l| !l.is_empty())
                    .collect();
                outln!(
                    "screen pane={} {}x{} cursor={:?} text={:?}",
                    s.pane,
                    s.cols,
                    s.rows,
                    s.cursor,
                    text
                );
            }
            ServerMsg::Foreground { pane, programs } => {
                let lines: Vec<String> = programs
                    .iter()
                    .map(|p| [&[p.name.clone()][..], &p.args].concat().join(" "))
                    .collect();
                outln!("foreground pane={pane} programs={lines:?}")
            }
            _ => {}
        }
    }
    Ok(())
}

async fn send(conn: &mut Conn, msg: ClientMsg) -> Result<()> {
    proto::write_msg(&mut conn.wr, &msg).await
}

async fn reply(conn: &mut Conn) -> Result<ServerMsg> {
    match proto::read_msg(&mut conn.rd).await? {
        Some(ServerMsg::Error(e)) => bail!("daemon: {e}"),
        Some(msg) => Ok(msg),
        None => bail!("daemon closed the connection"),
    }
}

fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('t') => out.push('\t'),
            Some('e') => out.push('\x1b'),
            Some('\\') => out.push('\\'),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

fn parse_key(name: &str) -> Result<NamedKey> {
    let lower = name.to_ascii_lowercase();
    Ok(match lower.as_str() {
        "enter" | "return" => NamedKey::Enter,
        "backspace" => NamedKey::Backspace,
        "tab" => NamedKey::Tab,
        "esc" | "escape" => NamedKey::Escape,
        "up" => NamedKey::Up,
        "down" => NamedKey::Down,
        "left" => NamedKey::Left,
        "right" => NamedKey::Right,
        "home" => NamedKey::Home,
        "end" => NamedKey::End,
        "pageup" => NamedKey::PageUp,
        "pagedown" => NamedKey::PageDown,
        "insert" => NamedKey::Insert,
        "delete" => NamedKey::Delete,
        f if f.starts_with('f') => match f[1..].parse::<u8>() {
            Ok(n @ 1..=35) => NamedKey::F(n),
            _ => bail!("unknown key {name}"),
        },
        _ => bail!("unknown key {name}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_function_key_has_a_name() {
        for n in 1..=35 {
            assert_eq!(parse_key(&format!("F{n}")).unwrap(), NamedKey::F(n));
        }
        for name in ["f", "f0", "f36", "f300", "foo"] {
            assert!(parse_key(name).is_err(), "{name}");
        }
    }
}
