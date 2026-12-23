//! `owlterm ctl`: one-shot commands against the daemon, no display needed.

use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::{Args, Subcommand, ValueEnum};
use regex_automata::meta::Regex;
use regex_automata::util::syntax;

use crate::client;
use crate::proto::{
    self, ClientMsg, Direction, Ending, Key, KeyInput, Mods, NamedKey, PaneDetail, PaneId,
    ServerMsg, SessionId, SplitDir,
};
use crate::transport::{Conn, Target};

#[derive(Subcommand, Clone)]
pub enum CtlCmd {
    /// List panes.
    List,
    /// List sessions: a window's panes, kept while no window shows them.
    /// `owlterm attach ID` opens one, `owlterm ctl end ID` ends it.
    Sessions,
    /// End sessions by number, as closing their panes would. One that a
    /// window shows or that runs a program is kept, unless --force.
    End {
        /// Their numbers, as `owlterm ctl sessions` lists them.
        #[arg(value_name = "ID", required_unless_present = "detached")]
        sessions: Vec<SessionId>,
        /// All sessions that no window shows, instead of some by number.
        #[arg(long, conflicts_with = "sessions")]
        detached: bool,
        /// End them also when a program runs in them, and those named also
        /// when a window shows them.
        #[arg(long)]
        force: bool,
    },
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
    /// Wait until a pane shows text that PATTERN matches, and print the
    /// line it is in. Ends with status 124 if that takes too long.
    Expect {
        /// A regex, as in the search: any case, unless it has a capital.
        #[arg(value_parser = Pattern::new)]
        pattern: Pattern,
        /// The pane to look at; else the focused one, as it is now.
        #[arg(long)]
        pane: Option<PaneId>,
        /// Give up after this many seconds.
        #[arg(long, value_parser = seconds, default_value = "5")]
        timeout: Duration,
    },
    /// Wait for a pane to end, or to write nothing for a while.
    WaitFor {
        #[command(subcommand)]
        what: Wait,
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

#[derive(Subcommand, Clone)]
pub enum Wait {
    /// Until the pane is gone: its program ended, or it was closed.
    End {
        #[command(flatten)]
        on: Waited,
    },
    /// Until the pane's programs have written nothing for a while.
    Quiet {
        /// For how many seconds, counted from now.
        #[arg(long = "for", value_parser = seconds, default_value = "1")]
        quiet_for: Duration,
        #[command(flatten)]
        on: Waited,
    },
}

#[derive(Args, Clone)]
pub struct Waited {
    /// The pane to wait for; else the focused one, as it is now.
    #[arg(long)]
    pane: Option<PaneId>,
    /// Give up after this many seconds, with status 124. Without it the
    /// wait has no end of its own.
    #[arg(long, value_parser = seconds)]
    timeout: Option<Duration>,
}

/// Seconds, also in parts: `2`, `0.5`.
fn seconds(given: &str) -> Result<Duration, String> {
    let secs = given.parse::<f64>().ok();
    secs.and_then(|secs| Duration::try_from_secs_f64(secs).ok())
        .ok_or_else(|| "give seconds, such as 2 or 0.5".to_owned())
}

impl CtlCmd {
    /// What options that are each fine cannot be together.
    pub fn conflict(&self) -> Option<String> {
        match self {
            CtlCmd::WaitFor {
                what:
                    Wait::Quiet {
                        quiet_for,
                        on:
                            Waited {
                                timeout: Some(timeout),
                                ..
                            },
                    },
            } if quiet_for >= timeout => Some(format!(
                "--for {} is not shorter than --timeout {}: the wait could only run out",
                quiet_for.as_secs_f64(),
                timeout.as_secs_f64()
            )),
            _ => None,
        }
    }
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

/// How a command ended that did not fail.
#[derive(Debug, PartialEq, Eq)]
pub enum Ended {
    Done,
    /// What it waited for did not come in its time.
    TimedOut,
    /// Some of it was not done, and that has been said.
    Partly,
}

impl Ended {
    /// The status to exit with. For a command that waited in vain it is
    /// the one `timeout` has.
    pub fn status(&self) -> i32 {
        match self {
            Ended::Done => 0,
            Ended::Partly => 1,
            Ended::TimedOut => 124,
        }
    }
}

/// What `ctl expect` waits for: a regex over the text `ctl dump` prints.
#[derive(Clone)]
pub struct Pattern(Regex);

impl Pattern {
    /// With the case rule of the search, and `^` and `$` at the ends of
    /// every line.
    fn new(pattern: &str) -> Result<Self, String> {
        let any_case = !pattern.chars().any(char::is_uppercase);
        let syntax = syntax::Config::new()
            .case_insensitive(any_case)
            .multi_line(true);
        let regex = Regex::builder().syntax(syntax).build(pattern);
        // The error's source says what is wrong with the pattern.
        regex
            .map(Self)
            .map_err(|e| format!("{:#}", anyhow::Error::new(e)))
    }

    /// The lines of `text` its first match is in, whole.
    fn lines<'t>(&self, text: &'t str) -> Option<&'t str> {
        let found = self.0.find(text)?;
        let start = text[..found.start()].rfind('\n').map_or(0, |at| at + 1);
        let end = text[found.end()..]
            .find('\n')
            .map_or(text.len(), |at| found.end() + at);
        Some(&text[start..end])
    }
}

/// How often `ctl expect` looks at its pane.
const LOOKS_EVERY: Duration = Duration::from_millis(50);

pub async fn run(target: Target, cmd: CtlCmd) -> Result<Ended> {
    let local = matches!(target, Target::Unix(_));
    let mut conn = client::connect(&target).await?;
    let result = match cmd {
        CtlCmd::Expect {
            pattern,
            pane,
            timeout,
        } => expect(&mut conn, &pattern, pane, timeout, local).await,
        CtlCmd::WaitFor { what } => wait_for(&mut conn, what, local).await,
        CtlCmd::End {
            sessions,
            detached,
            force,
        } => end(&mut conn, sessions, detached, force).await,
        cmd => command(&mut conn, cmd).await.map(|()| Ended::Done),
    };
    conn.close().await;
    result
}

/// Ends the sessions named, or all `detached` ones, and says what became
/// of each.
async fn end(
    conn: &mut Conn,
    mut sessions: Vec<SessionId>,
    detached: bool,
    force: bool,
) -> Result<Ended> {
    if conn.agreed.is_none_or(|a| a.caps & proto::CAP_END == 0) {
        bail!(
            "the daemon is an older owlterm, which cannot end sessions by number. Install \
             this version on its machine and run `owlterm daemon reload` there, or attach \
             to the session and type `exit`"
        );
    }
    if detached {
        let all = client::sessions(conn).await?;
        sessions = all
            .iter()
            .filter(|s| s.windows == 0)
            .map(|s| s.id)
            .collect();
        if sessions.is_empty() {
            outln!("no detached sessions");
            return Ok(Ended::Done);
        }
    }
    let mut seen = std::collections::HashSet::new();
    sessions.retain(|id| seen.insert(*id));
    let msg = ClientMsg::End {
        sessions,
        running: force,
        // One of the detached that a window shows by now is none of them.
        shown: force && !detached,
    };
    let ended = match ask(conn, msg).await? {
        ServerMsg::Ended(ended) => ended,
        other => bail!("the daemon answered {other:?}"),
    };
    let (mut all, mut left) = (true, false);
    for (id, ending) in ended {
        let kept = match ending {
            Ending::Ended(panes) => {
                outln!("ended {id}: {}", describe(&panes));
                continue;
            }
            Ending::Running(panes) => {
                format!("kept {id}, a program runs in it: {}", describe(&panes))
            }
            Ending::Shown => format!("kept {id}, a window shows it"),
            Ending::Unknown => {
                all = false;
                eprintln!("owlterm: no session {id}");
                continue;
            }
        };
        (all, left) = (false, true);
        eprintln!("owlterm: {kept}");
    }
    if left && !force {
        eprintln!("owlterm: --force ends what was kept too");
    }
    // Of all the detached, those that are idle were asked for.
    Ok(if all || detached {
        Ended::Done
    } else {
        Ended::Partly
    })
}

/// The longest description of a pane, in characters.
const DESCRIBED: usize = 60;

/// What runs in a session's panes and where: `vim notes in ~/src, zsh in ~`.
fn describe(panes: &[PaneDetail]) -> String {
    let pane = |pane: &PaneDetail| {
        let line = |p: &proto::Program| [&[p.name.clone()][..], &p.args].concat().join(" ");
        let what = match &pane.running[..] {
            [] => pane.shell.clone(),
            running => running.iter().map(line).collect::<Vec<_>>().join(" & "),
        };
        let what = shorten(&what);
        match &pane.dir {
            Some(dir) => format!("{what} in {}", shorten(dir)),
            None => what,
        }
    };
    panes.iter().map(pane).collect::<Vec<_>>().join(", ")
}

/// `text` on one line of at most `DESCRIBED` characters, without what a
/// terminal would act on: a program's arguments can hold anything.
fn shorten(text: &str) -> String {
    let plain = |c: char| if c.is_control() { ' ' } else { c };
    let mut out: String = text.chars().take(DESCRIBED).map(plain).collect();
    if text.chars().nth(DESCRIBED).is_some() {
        out.pop();
        out.push('…');
    }
    out
}

/// Looks at a pane until it shows what `pattern` matches. The pane is
/// the same all the while: the one focused at the start, if none was
/// named, wherever the focus goes after.
async fn expect(
    conn: &mut Conn,
    pattern: &Pattern,
    mut pane: Option<PaneId>,
    timeout: Duration,
    local: bool,
) -> Result<Ended> {
    // What the pane showed at the last look, for a wait in vain.
    let mut shown = None;
    let mut looked = false;
    let looking = async {
        loop {
            let (id, text) = match ask(conn, ClientMsg::Dump { pane }).await? {
                ServerMsg::Text { pane, text } => (pane, text),
                other => bail!("the daemon answered {other:?}"),
            };
            pane = Some(id);
            if let Some(lines) = pattern.lines(&text) {
                return anyhow::Ok(lines.to_owned());
            }
            // What is there already is found in any pane. More does not
            // come to this one.
            if !std::mem::replace(&mut looked, true) {
                not_its_own(id, local)?;
            }
            shown = Some((id, text));
            tokio::time::sleep(LOOKS_EVERY).await;
        }
    };
    // Over the looks as well: a daemon that went without a word is
    // waited for no longer than the text.
    let found = tokio::time::timeout(timeout, looking).await;
    let secs = timeout.as_secs_f64();
    match (found, shown) {
        (Ok(lines), _) => {
            outln!("{}", lines?);
            return Ok(Ended::Done);
        }
        (Err(_), Some((id, text))) => {
            eprintln!("owlterm: pane {id} did not show that in {secs} s. It shows:");
            eprint!("{text}");
        }
        (Err(_), None) => eprintln!("owlterm: the daemon did not answer in {secs} s"),
    }
    Ok(Ended::TimedOut)
}

/// Asks after a pane until it has ended, or until its programs have
/// written nothing for as long as asked, counted from the first look.
/// The pane is the same all the while, as for `expect`.
async fn wait_for(conn: &mut Conn, what: Wait, local: bool) -> Result<Ended> {
    let version = conn.agreed.map_or(0, |a| a.version);
    if version < proto::ACTIVITY {
        bail!(
            "the daemon speaks protocol {version} and `wait-for` needs {}: \
             `owlterm daemon reload` brings it up to date",
            proto::ACTIVITY
        );
    }
    let (quiet_for, Waited { mut pane, timeout }) = match what {
        Wait::End { on } => (None, on),
        Wait::Quiet { quiet_for, on } => (Some(quiet_for), on),
    };
    // What the pane had written at the last look, and since when no more.
    let mut still: Option<(u64, Instant)> = None;
    let mut asked_before = false;
    let asking = async {
        loop {
            let output = match ask(conn, ClientMsg::Activity { pane }).await {
                Ok(ServerMsg::Activity { pane: id, output }) => {
                    // Not waited for: said, as an id from another day
                    // ends a wait the same way.
                    if output.is_none() && quiet_for.is_none() && !asked_before {
                        eprintln!("owlterm: pane {id} had ended before");
                    }
                    if output.is_some() && !asked_before {
                        not_its_own(id, local)?;
                    }
                    (pane, asked_before) = (Some(id), true);
                    output
                }
                Ok(other) => bail!("the daemon answered {other:?}"),
                // A daemon that is gone has no panes. Over QUIC it may
                // be the way to it that is gone.
                Err(e) if local && e.downcast_ref() == Some(&Gone::Closed) => None,
                Err(e) => return Err(e),
            };
            match (quiet_for, output) {
                (None, None) => return Ok(()),
                (None, Some(_)) => {}
                (Some(_), None) => bail!("the pane has ended"),
                (Some(quiet_for), Some(output)) => match still {
                    Some((before, since)) if before == output => {
                        if since.elapsed() >= quiet_for {
                            return Ok(());
                        }
                    }
                    _ => still = Some((output, Instant::now())),
                },
            }
            tokio::time::sleep(LOOKS_EVERY).await;
        }
    };
    let Some(timeout) = timeout else {
        return asking.await.map(|()| Ended::Done);
    };
    if let Ok(done) = tokio::time::timeout(timeout, asking).await {
        return done.map(|()| Ended::Done);
    }
    let pane = pane.map_or("the pane".to_owned(), |id| format!("pane {id}"));
    let secs = timeout.as_secs_f64();
    match quiet_for {
        None => eprintln!("owlterm: {pane} did not end in {secs} s"),
        Some(quiet_for) => eprintln!(
            "owlterm: {pane} was not quiet for {} s in {secs} s",
            quiet_for.as_secs_f64()
        ),
    }
    Ok(Ended::TimedOut)
}

/// Refuses a wait for the pane it runs in. There the shell reads what
/// was sent to the pane only when the wait has ended, so a wait for the
/// answer to it would last its whole time, or for ever. That a job in
/// the background could still write there is given up for it.
///
/// A pane knows its id and not its daemon's socket: a wait from a pane
/// of one daemon for the pane of that id in another on this machine is
/// refused as well.
fn not_its_own(pane: PaneId, local: bool) -> Result<()> {
    let own = std::env::var("OWLTERM_PANE").ok();
    if local && own.and_then(|id| id.parse().ok()) == Some(pane) {
        bail!(
            "pane {pane} is the one this command runs in: its shell reads what is \
             sent to it only when this command has ended. Wait from another pane"
        );
    }
    Ok(())
}

/// Why the daemon gives no answer.
#[derive(Debug, PartialEq, Eq)]
enum Gone {
    /// It replaces itself, and said so. Its panes are there after, but a
    /// wait does not look for the daemon again.
    Reloaded,
    Closed,
}

impl std::fmt::Display for Gone {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(match self {
            Gone::Reloaded => "the daemon was reloaded during the wait",
            Gone::Closed => "the daemon closed the connection",
        })
    }
}

impl std::error::Error for Gone {}

/// Asks the daemon and gives its answer, or says how the daemon went.
async fn ask(conn: &mut Conn, msg: ClientMsg) -> Result<ServerMsg> {
    let hung_up = |e: &anyhow::Error| {
        use std::io::ErrorKind::{BrokenPipe, ConnectionAborted, ConnectionReset, UnexpectedEof};
        let kind = e.downcast_ref::<std::io::Error>().map(|e| e.kind());
        matches!(
            kind,
            Some(BrokenPipe | ConnectionAborted | ConnectionReset | UnexpectedEof)
        )
    };
    if let Err(e) = send(conn, msg).await {
        // Closed since the last answer: why, it may have said before.
        let said = proto::read_msg::<_, ServerMsg>(&mut conn.rd);
        return Err(match tokio::time::timeout(LOOKS_EVERY, said).await {
            Ok(Ok(Some(ServerMsg::Reloading))) => Gone::Reloaded.into(),
            _ if hung_up(&e) => Gone::Closed.into(),
            _ => e,
        });
    }
    match proto::read_msg(&mut conn.rd).await {
        Ok(Some(ServerMsg::Error(e))) => bail!("daemon: {e}"),
        Ok(Some(ServerMsg::Reloading)) => Err(Gone::Reloaded.into()),
        Ok(Some(msg)) => Ok(msg),
        Ok(None) => Err(Gone::Closed.into()),
        Err(e) if hung_up(&e) => Err(Gone::Closed.into()),
        Err(e) => Err(e),
    }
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
            let sessions = client::sessions(conn).await?;
            // An older daemon gives the title alone, which many shells
            // never set.
            let details = client::details(conn).await?.unwrap_or_default();
            for s in sessions {
                let mark = if s.active { "*" } else { " " };
                let shown = match s.windows {
                    0 => "detached".to_owned(),
                    1 => "1 window".to_owned(),
                    n => format!("{n} windows"),
                };
                let panes = if s.panes == 1 { "pane " } else { "panes" };
                let runs = details.iter().find(|d| d.id == s.id);
                let mut line = format!("{mark}{:>3}  {} {panes}  {shown:<9}", s.id, s.panes);
                for part in [runs.map(|d| describe(&d.panes)), Some(shorten(&s.title))] {
                    if let Some(part) = part.filter(|part| !part.is_empty()) {
                        line.push_str("  ");
                        line.push_str(&part);
                    }
                }
                outln!("{}", line.trim_end());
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
        CtlCmd::Expect { .. } | CtlCmd::WaitFor { .. } | CtlCmd::End { .. } => {
            unreachable!("`run` does it")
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
    fn a_pattern_finds_the_lines_of_its_match() {
        let text = "$ echo Done-$((6*7))\nDone-42\n$\n";
        let lines = |pattern: &str| Pattern::new(pattern).unwrap().lines(text);
        assert_eq!(lines("done-4"), Some("Done-42"), "any case, the line whole");
        assert_eq!(lines("Done-"), Some("$ echo Done-$((6*7))"), "the first");
        assert_eq!(lines("DONE"), None, "a capital asks for its case");
        // The ends of a line are those of every line.
        assert_eq!(lines("^done"), Some("Done-42"));
        assert_eq!(lines(r"^\$$"), Some("$"));
        assert_eq!(lines("42$"), Some("Done-42"));
        // A dot is no line end, and a match over two lines gives both.
        assert_eq!(lines("echo.*42"), None);
        assert_eq!(lines(r"42\n\$"), Some("Done-42\n$"));
        assert_eq!(lines("nowhere"), None);
        // What is wrong with a pattern is said, not only that it is.
        let wrong = Pattern::new("a(").err().unwrap();
        assert!(wrong.contains("unclosed group"), "{wrong}");
    }

    #[test]
    fn a_session_is_described_by_what_runs_where() {
        let pane = |running: &[(&str, &[&str])], dir: Option<&str>| PaneDetail {
            shell: "zsh".into(),
            dir: dir.map(str::to_owned),
            running: running
                .iter()
                .map(|(name, args)| proto::Program {
                    name: (*name).into(),
                    args: args.iter().map(|arg| (*arg).into()).collect(),
                })
                .collect(),
        };
        let idle = pane(&[], Some("~"));
        let busy = pane(&[("vim", &["a b"]), ("make", &[])], Some("~/src"));
        assert_eq!(describe(&[busy, idle]), "vim a b & make in ~/src, zsh in ~");
        // Nothing in it reaches the terminal as a command to it.
        let odd = pane(&[("x", &["\x1b]0;owned\x07"])], None);
        assert_eq!(describe(&[odd]), "x  ]0;owned ");
        let long = shorten(&"é".repeat(DESCRIBED + 1));
        assert_eq!(long.chars().count(), DESCRIBED);
        assert!(long.ends_with('…'));
        assert_eq!(shorten(&"é".repeat(DESCRIBED)), "é".repeat(DESCRIBED));
    }

    #[test]
    fn seconds_come_whole_and_in_parts() {
        assert_eq!(seconds("2"), Ok(Duration::from_secs(2)));
        assert_eq!(seconds("0.5"), Ok(Duration::from_millis(500)));
        assert_eq!(seconds("0"), Ok(Duration::ZERO));
        for none in ["", "-1", "soon", "inf", "NaN", "1e30"] {
            assert!(seconds(none).is_err(), "{none}");
        }
    }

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
