//! The daemon owns every PTY, the terminal state and the tiling layouts,
//! one per session. Clients (UI or ctl) attach to a session over the Unix
//! socket or QUIC and only send input and receive snapshots.

mod bindings;
mod guesses;
pub mod keys;
mod layout;
mod mouse;
mod osc;
mod pane;
mod reload;
mod search;
mod state;
mod tail;
mod xtversion;

pub use guesses::WRONG as WRONG_TOKEN;

use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, SocketAddr};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use parking_lot::Mutex;
use subtle::ConstantTimeEq;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixListener;
use tokio::sync::{broadcast, mpsc, watch};

use crate::pair;
use crate::proto::{
    self, Bootstrap, ClientMsg, Key, KeyAction, KeyInput, Layout, Mods, MouseAction, MouseButton,
    MouseInput, NamedKey, PaneId, PaneInfo, Request, ServerMsg, SessionId, SessionInfo, Status,
    TermConfig,
};
use crate::transport::{self, BoxRead, BoxWrite, Paths, random_hex};
use alacritty_terminal::grid::Scroll;
use alacritty_terminal::selection::SelectionType;
use alacritty_terminal::term::TermMode;
use layout::Node;
use pane::{Outcome, Pane, SpawnOpts};

/// Lines scrolled per wheel step, or arrow keys sent for one to a
/// full-screen program.
const WHEEL_LINES: i32 = 3;
/// The shortest time between two updates to a client.
const FRAME_INTERVAL: Duration = Duration::from_millis(4);

/// A client's pointer button held down: its events stay with the pane and
/// the receiver (program or owlterm) chosen at the press.
#[derive(Clone, Copy, Debug)]
struct Grab {
    pane: PaneId,
    button: Option<MouseButton>,
    report: bool,
    /// The window follows the selection itself and sends its end.
    local: bool,
}

/// A window's size as the daemon takes it. A client can ask for any:
/// too small leaves no room for a cell, too large a grid of gigabytes.
fn window_size(cols: u16, rows: u16) -> (u16, u16) {
    (
        cols.clamp(2, proto::MAX_COLS),
        rows.clamp(2, proto::MAX_ROWS),
    )
}

pub struct DaemonOpts {
    pub paths: Paths,
    pub quic: Option<SocketAddr>,
    pub shell: String,
    /// Runs in the first pane instead of the shell, if not empty.
    pub command: Vec<String>,
    /// Where panes start.
    pub cwd: Option<PathBuf>,
    /// Exit when the last pane closes or the last window detaches.
    pub standalone: bool,
    /// The fd with the state of the image this one replaces: everything
    /// else here is then taken from that state.
    pub restore: Option<i32>,
}

#[cfg(feature = "ui")]
#[allow(unused_imports)] // Not in owlterm-headless.
pub use reload::{Binary, binary};
pub use reload::{forms as state_forms, name_process};
#[cfg(debug_assertions)]
pub use state::says as says_state_form;

/// Panes in a layout of their own, shown by the windows attached to it.
/// Every window starts one; closing a window leaves it running, detached,
/// until a window attaches again or its last shell exits.
struct Session {
    tree: Node,
    focused: PaneId,
    cols: u16,
    rows: u16,
    /// A window has shown it: a new window starts a session of its own
    /// instead of taking this one.
    claimed: bool,
    /// When its last window went away, as a count (newest highest); None
    /// while a window shows it.
    detached: Option<u64>,
}

type WindowId = u64;

/// A window and the session it shows, which `owlterm attach` typed in it
/// can change.
struct Shown {
    session: SessionId,
    cols: u16,
    rows: u16,
    /// It can show a session of another daemon for a while.
    visits: bool,
    /// When it last had input, as a count: the highest is the newest.
    used: u64,
}

struct Inner {
    panes: HashMap<PaneId, Arc<Pane>>,
    /// The session each pane is in.
    owner: HashMap<PaneId, SessionId>,
    sessions: BTreeMap<SessionId, Session>,
    windows: HashMap<WindowId, Shown>,
    next_window: WindowId,
    /// The session a window last used: where ctl commands go.
    active: Option<SessionId>,
    next_id: PaneId,
    next_session: SessionId,
    detaches: u64,
    /// Counts for `Shown::used`.
    uses: u64,
    /// The command for the next pane, used once.
    command: Option<Vec<String>>,
    /// From the last window to attach.
    config: TermConfig,
}

impl Inner {
    fn new(command: Vec<String>) -> Inner {
        Inner {
            panes: HashMap::new(),
            owner: HashMap::new(),
            sessions: BTreeMap::new(),
            windows: HashMap::new(),
            next_window: 1,
            active: None,
            next_id: 1,
            next_session: 1,
            detaches: 0,
            uses: 0,
            command: (!command.is_empty()).then_some(command),
            config: TermConfig::default(),
        }
    }

    /// The session a connection acts on: the one its window shows, even
    /// when that has ended, so its input never reaches another window's
    /// shells. A connection without a window (ctl) gets the session a
    /// window last used, or any.
    fn resolve(&self, conn: Option<WindowId>) -> Result<SessionId> {
        match conn {
            Some(window) => {
                let id = self.windows.get(&window).context("window gone")?.session;
                if !self.sessions.contains_key(&id) {
                    bail!("session {id} has ended");
                }
                Ok(id)
            }
            None => self
                .active
                .filter(|id| self.sessions.contains_key(id))
                .or_else(|| self.sessions.keys().next().copied())
                .context("no session"),
        }
    }

    fn shown_by(&self, session: SessionId) -> usize {
        self.windows
            .values()
            .filter(|w| w.session == session)
            .count()
    }

    /// Marks a session detached once no window shows it.
    fn detach_if_unseen(&mut self, session: SessionId) {
        if self.shown_by(session) > 0 {
            return;
        }
        if let Some(s) = self.sessions.get_mut(&session) {
            self.detaches += 1;
            s.detached = Some(self.detaches);
        }
    }

    /// The panes of a session, its focused one first.
    fn session_panes(&self, id: SessionId) -> Vec<Arc<Pane>> {
        let focused = self.sessions.get(&id).map(|s| s.focused);
        let mut panes: Vec<_> = self
            .owner
            .iter()
            .filter(|(_, s)| **s == id)
            .filter_map(|(p, _)| self.panes.get(p).cloned())
            .collect();
        panes.sort_by_key(|p| (Some(p.id) != focused, p.id));
        panes
    }
}

pub struct Server {
    /// A panic does not poison this lock or any other of the daemon's: that
    /// would end every other task too, with the shells still running.
    inner: Mutex<Inner>,
    /// Bumped on any change: pane output, layout, focus.
    changed: Arc<watch::Sender<u64>>,
    exited: mpsc::UnboundedSender<PaneId>,
    shutdown: watch::Sender<bool>,
    /// OSC 52 copies from any pane, for attached windows.
    clipboard: broadcast::Sender<pane::Copy>,
    /// Windows sent to a daemon elsewhere.
    visits: broadcast::Sender<(WindowId, proto::Place)>,
    shell: String,
    /// Where panes start.
    cwd: PathBuf,
    standalone: bool,
    token: String,
    guesses: Mutex<guesses::Guesses>,
    /// Where QUIC listens and the fingerprint of the certificate there.
    quic: Option<(SocketAddr, pair::Fingerprint)>,
    offer: Mutex<pair::Offer>,
    paired: pair::Paired,
    /// Tells this daemon's panes from another's: panes get it as
    /// OWLTERM_DAEMON, `owlterm attach` typed in one sends it back.
    instance: String,
    /// Set while the daemon replaces itself: every connection is told
    /// and closed.
    leaving: watch::Sender<bool>,
    /// The connections that speak the framed protocol.
    clients: std::sync::atomic::AtomicUsize,
    /// Where a `Reload` request goes: the task that owns the listener.
    reloads: mpsc::UnboundedSender<Ask>,
}

/// A request to reload, with the connection to answer on.
struct Ask {
    force: bool,
    wr: BoxWrite,
}

/// Counts a connection among `Server::clients` while it lives.
struct ClientGuard(Arc<Server>);

impl Drop for ClientGuard {
    fn drop(&mut self) {
        self.0.clients.fetch_sub(1, Ordering::Relaxed);
    }
}

/// A connection's window while it lives; its session is detached when the
/// last window showing it goes, and a standalone daemon exits with it.
struct WindowGuard {
    srv: Arc<Server>,
    window: WindowId,
}

impl Drop for WindowGuard {
    fn drop(&mut self) {
        self.srv.close_window(self.window);
    }
}

impl Server {
    /// Whether `token` is this daemon's or that of a paired computer.
    fn lets_in(&self, token: &str) -> bool {
        // Takes as long for a token that is nearly right.
        token.as_bytes().ct_eq(self.token.as_bytes()).into() || self.paired.has(token)
    }

    /// Trades the secret of a pairing code for a token. Wrong ones count
    /// like wrong tokens.
    fn pair(&self, from: IpAddr, request: pair::PairRequest) -> pair::PairReply {
        let now = std::time::Instant::now();
        let redeem = |_: &str| self.offer.lock().redeem(&request.secret, now);
        let checked = self.guesses.lock().check(from, Some(""), redeem, now);
        checked.map_err(|why| match why {
            guesses::WRONG => "the code was used, replaced by a newer one or is too old; \
                 `owlterm pair` on the server makes a new one"
                .to_owned(),
            wait => wait.to_owned(),
        })?;
        match self.paired.add(&request.name) {
            Ok((token, name)) => {
                eprintln!("owlterm daemon: paired with {name} at {from}");
                Ok(token)
            }
            Err(e) => {
                eprintln!("owlterm daemon: pairing: {e:#}");
                Err("the server could not store the pairing; its log says why".into())
            }
        }
    }

    /// The sessions as the next image gets them, each with a place among
    /// the detached: those a window shows after all that are detached
    /// already, in their own order. Taken before the windows are sent
    /// away, which detaches them in no order at all. Returns the highest
    /// place given too.
    fn hand_on(&self) -> (Vec<reload::Session>, u64) {
        let inner = self.inner.lock();
        let mut detaches = inner.detaches;
        let sessions = inner
            .sessions
            .iter()
            .map(|(id, s)| reload::Session {
                id: *id,
                tree: s.tree.clone(),
                focused: s.focused,
                cols: s.cols,
                rows: s.rows,
                detached: s.detached.unwrap_or_else(|| {
                    detaches += 1;
                    detaches
                }),
            })
            .collect();
        (sessions, detaches)
    }

    /// The state of a daemon that hands on `sessions`, with its panes
    /// as they are now: for panes that are frozen.
    fn save(
        &self,
        (sessions, detaches): (Vec<reload::Session>, u64),
        fds: (i32, i32),
        socket: &Path,
        quic: Option<SocketAddr>,
    ) -> Result<reload::Saved> {
        let inner = self.inner.lock();
        let mut panes = Vec::new();
        for (id, pane) in &inner.panes {
            let session = inner.owner.get(id).context("a pane without a session")?;
            panes.push((*session, pane.save()?));
        }
        panes.sort_by_key(|(_, pane)| pane.id);
        Ok(reload::Saved {
            instance: self.instance.clone(),
            shell: self.shell.clone(),
            cwd: self.cwd.clone(),
            socket: socket.to_path_buf(),
            quic,
            listener: fds.0,
            lock: fds.1,
            // A session that ended meanwhile took its panes along.
            sessions: sessions
                .into_iter()
                .filter(|s| inner.sessions.contains_key(&s.id))
                .collect(),
            active: inner.active,
            next_pane: inner.next_id,
            next_session: inner.next_session,
            detaches,
            config: inner.config.clone(),
            panes,
        })
    }

    /// Takes over the sessions and shells of the image before this one.
    /// No window shows any of them yet: each is detached, and taken, so
    /// that a new window starts a session of its own.
    fn resume(&self, saved: reload::Saved, masters: Vec<std::os::fd::OwnedFd>) -> Result<()> {
        let mut inner = self.inner.lock();
        inner.next_id = saved.next_pane;
        inner.next_session = saved.next_session;
        inner.detaches = saved.detaches;
        inner.active = saved.active;
        inner.config = saved.config;
        inner.command = None;
        for s in saved.sessions {
            let session = Session {
                tree: s.tree,
                focused: s.focused,
                cols: s.cols,
                rows: s.rows,
                claimed: true,
                detached: Some(s.detached),
            };
            inner.sessions.insert(s.id, session);
        }
        for ((session, pane), master) in saved.panes.into_iter().zip(masters) {
            let id = pane.id;
            let (changed, exited) = (self.changed.clone(), self.exited.clone());
            let pane = Pane::adopt(pane, master, &self.clipboard, changed, exited)?;
            pane.redraw_full_screen();
            inner.panes.insert(id, pane);
            inner.owner.insert(id, session);
        }
        Ok(())
    }

    /// The session `window` shows.
    fn session_of(&self, window: WindowId) -> Option<SessionId> {
        self.inner.lock().resolve(Some(window)).ok()
    }

    fn bump_layout(&self) {
        self.changed.send_modify(|g| *g += 1);
    }

    fn spawn_pane(
        &self,
        inner: &mut Inner,
        session: SessionId,
        cols: u16,
        rows: u16,
    ) -> Result<PaneId> {
        let id = inner.next_id;
        inner.next_id += 1;
        let is_shell = inner.command.is_none();
        let argv = inner
            .command
            .take()
            .unwrap_or_else(|| vec![self.shell.clone()]);
        let opts = SpawnOpts {
            argv: &argv,
            cwd: Some(&self.cwd),
            cols,
            rows,
            clipboard: &self.clipboard,
            config: &inner.config,
            instance: &self.instance,
            login_shell: cfg!(target_os = "macos") && is_shell,
        };
        let pane = Pane::spawn(id, opts, self.changed.clone(), self.exited.clone())?;
        inner.panes.insert(id, pane);
        inner.owner.insert(id, session);
        Ok(id)
    }

    /// A session with one shell, not shown by any window yet.
    fn new_session(&self, inner: &mut Inner, cols: u16, rows: u16) -> Result<SessionId> {
        let session = inner.next_session;
        let pane = self.spawn_pane(inner, session, cols, rows)?;
        inner.next_session += 1;
        inner.sessions.insert(
            session,
            Session {
                tree: Node::Leaf(pane),
                focused: pane,
                cols,
                rows,
                claimed: false,
                detached: None,
            },
        );
        Ok(session)
    }

    /// The session a daemon starts with, so the terminal lives without a
    /// window too.
    fn start_session(&self) -> Result<()> {
        let mut inner = self.inner.lock();
        self.new_session(&mut inner, 80, 24)?;
        Ok(())
    }

    /// A new window: it takes a session no window has shown yet (the one
    /// a daemon starts with), or starts one.
    fn attach_new(&self, cols: u16, rows: u16) -> Result<WindowId> {
        let (cols, rows) = window_size(cols, rows);
        let mut inner = self.inner.lock();
        let fresh = inner
            .sessions
            .iter()
            .find(|(_, s)| !s.claimed)
            .map(|(id, _)| *id);
        let session = match fresh {
            Some(id) => id,
            None => self.new_session(&mut inner, cols, rows)?,
        };
        let window = self.show(&mut inner, session, cols, rows);
        drop(inner);
        self.bump_layout();
        Ok(window)
    }

    /// A window for a session that exists, detached or shown elsewhere.
    fn join(&self, session: SessionId, cols: u16, rows: u16) -> Result<WindowId> {
        let mut inner = self.inner.lock();
        if !inner.sessions.contains_key(&session) {
            bail!("no session {session}");
        }
        let (cols, rows) = window_size(cols, rows);
        let window = self.show(&mut inner, session, cols, rows);
        drop(inner);
        self.bump_layout();
        Ok(window)
    }

    fn show(&self, inner: &mut Inner, session: SessionId, cols: u16, rows: u16) -> WindowId {
        let window = inner.next_window;
        inner.next_window += 1;
        inner.windows.insert(
            window,
            Shown {
                session,
                cols,
                rows,
                visits: false,
                used: 0,
            },
        );
        let s = inner
            .sessions
            .get_mut(&session)
            .expect("checked by the caller");
        s.claimed = true;
        s.detached = None;
        (s.cols, s.rows) = (cols, rows);
        inner.active = Some(session);
        self.relayout(inner, session);
        window
    }

    /// A window went away. Its session keeps running, detached once no
    /// window shows it; it may have ended already.
    fn close_window(&self, window: WindowId) {
        let mut inner = self.inner.lock();
        if let Some(shown) = inner.windows.remove(&window) {
            inner.detach_if_unseen(shown.session);
        }
        let none = inner.windows.is_empty();
        drop(inner);
        if none && self.standalone {
            let _ = self.shutdown.send(true);
        }
    }

    /// Moves the windows showing `pane`'s session to `target`, or to the
    /// session detached last: `owlterm attach` typed in that pane, running
    /// in its foreground as process group `pgid`. None if it was not typed
    /// there or no window shows the pane. Also says whether the session
    /// left behind is only that pane's shell, running nothing but the
    /// attach (process `pid`): then the caller ends it once the attach
    /// has its answer.
    fn switch(
        &self,
        pane: PaneId,
        target: Option<SessionId>,
        pgid: u32,
        pid: u32,
    ) -> Result<Option<(SessionId, bool)>> {
        let mut inner = self.inner.lock();
        // A pane gone since, or a program started from it elsewhere.
        let (Some(shell), Some(&from)) = (inner.panes.get(&pane).cloned(), inner.owner.get(&pane))
        else {
            return Ok(None);
        };
        if !shell.foreground_is(pgid) {
            return Ok(None);
        }
        let windows: Vec<WindowId> = inner
            .windows
            .iter()
            .filter(|(_, w)| w.session == from)
            .map(|(id, _)| *id)
            .collect();
        let Some(first) = windows.first() else {
            return Ok(None);
        };
        let target = match target {
            Some(id) if id == from => bail!("this window shows session {id} already"),
            Some(id) if inner.sessions.contains_key(&id) => id,
            Some(id) => bail!("no session {id}; `owlterm ctl sessions` lists them"),
            None => inner
                .sessions
                .iter()
                .filter_map(|(id, s)| Some((s.detached?, *id)))
                .max()
                .map(|(_, id)| id)
                .context("no detached session; `owlterm ctl sessions` lists them")?,
        };
        let (cols, rows) = (inner.windows[first].cols, inner.windows[first].rows);
        for window in &windows {
            inner.windows.get_mut(window).expect("listed").session = target;
        }
        let s = inner.sessions.get_mut(&target).expect("checked");
        s.claimed = true;
        s.detached = None;
        (s.cols, s.rows) = (cols, rows);
        inner.active = Some(target);
        self.relayout(&mut inner, target);
        inner.detach_if_unseen(from);
        let alone = inner
            .sessions
            .get(&from)
            .is_some_and(|s| matches!(s.tree, Node::Leaf(_)));
        drop(inner);
        self.bump_layout();
        // Reads /proc: not while holding the lock.
        let idle = alone && shell.idle_but(pid);
        Ok(Some((target, idle)))
    }

    /// Says that `window` can go to a daemon elsewhere.
    fn can_visit(&self, window: WindowId) {
        if let Some(shown) = self.inner.lock().windows.get_mut(&window) {
            shown.visits = true;
        }
    }

    /// Sends the window that `pane` was typed in to `place`: of those that
    /// show it, the one used last. Its session stays as it is, for the
    /// window to come back to. `pgid` is as for `switch`.
    fn visit(&self, pane: PaneId, pgid: u32, place: proto::Place) -> proto::Visiting {
        use proto::Visiting;
        let inner = self.inner.lock();
        let (Some(shell), Some(from)) = (inner.panes.get(&pane), inner.owner.get(&pane)) else {
            return Visiting::NoWindow;
        };
        if !shell.foreground_is(pgid) {
            return Visiting::NoWindow;
        }
        let window = inner
            .windows
            .iter()
            .filter(|(_, w)| w.session == *from)
            .max_by_key(|(id, w)| (w.used, **id));
        match window {
            None => Visiting::NoWindow,
            Some((_, w)) if !w.visits => Visiting::OldWindow,
            Some((id, _)) => match self.visits.send((*id, place)) {
                Ok(_) => Visiting::Here,
                Err(_) => Visiting::NoWindow,
            },
        }
    }

    /// Ends the session `owlterm attach` left, if it is still that one
    /// pane and no window shows it.
    fn end_left(&self, pane: PaneId) {
        let inner = self.inner.lock();
        let alone = inner.owner.get(&pane).is_some_and(|session| {
            inner.shown_by(*session) == 0
                && inner
                    .sessions
                    .get(session)
                    .is_some_and(|s| matches!(s.tree, Node::Leaf(_)))
        });
        drop(inner);
        if alone {
            self.remove_pane(pane);
        }
    }

    /// A window's input: ctl commands now go to its session.
    fn touch(&self, conn: Option<WindowId>) {
        if let Some(window) = conn {
            let mut inner = self.inner.lock();
            inner.uses += 1;
            let used = inner.uses;
            if let Some(shown) = inner.windows.get_mut(&window) {
                shown.used = used;
                inner.active = Some(shown.session);
            }
        }
    }

    /// Recomputes a session's rectangles and resizes its PTYs to match.
    fn relayout(&self, inner: &mut Inner, session: SessionId) {
        let Some(s) = inner.sessions.get(&session) else {
            return;
        };
        for r in s.tree.rects(s.cols, s.rows) {
            if let Some(p) = inner.panes.get(&r.id) {
                p.resize(r.cols, r.rows);
            }
        }
    }

    /// The layout a window shows; without panes once its session ended.
    /// Whether `window` shows the session `pane` is in.
    fn shows(&self, window: WindowId, pane: PaneId) -> bool {
        let inner = self.inner.lock();
        let shown = inner.windows.get(&window).map(|w| w.session);
        shown.is_some() && shown == inner.owner.get(&pane).copied()
    }

    /// The session a connection watches: the one it names, else the one
    /// ctl commands go to.
    fn watched(&self, session: Option<SessionId>) -> Result<SessionId> {
        let inner = self.inner.lock();
        match session {
            Some(id) if inner.sessions.contains_key(&id) => Ok(id),
            Some(id) => bail!("no session {id}"),
            None => inner.resolve(None),
        }
    }

    fn layout(&self, view: View) -> Layout {
        let inner = self.inner.lock();
        let session = match view {
            View::Window(window) => inner.windows.get(&window).map(|w| w.session),
            View::Session(session) => Some(session),
        };
        match session.and_then(|id| inner.sessions.get(&id)) {
            Some(s) => Layout {
                cols: s.cols,
                rows: s.rows,
                focused: Some(s.focused),
                panes: s.tree.rects(s.cols, s.rows),
            },
            None => Layout {
                cols: 0,
                rows: 0,
                focused: None,
                panes: Vec::new(),
            },
        }
    }

    fn resize(&self, conn: Option<WindowId>, cols: u16, rows: u16) -> Result<()> {
        let (cols, rows) = window_size(cols, rows);
        let mut inner = self.inner.lock();
        if let Some(shown) = conn.and_then(|w| inner.windows.get_mut(&w)) {
            (shown.cols, shown.rows) = (cols, rows);
        }
        let session = inner.resolve(conn)?;
        let s = inner.sessions.get_mut(&session).expect("resolved");
        (s.cols, s.rows) = (cols, rows);
        self.relayout(&mut inner, session);
        drop(inner);
        self.bump_layout();
        Ok(())
    }

    fn split(&self, conn: Option<WindowId>, dir: proto::SplitDir) -> Result<()> {
        let mut inner = self.inner.lock();
        let session = inner.resolve(conn)?;
        let s = &inner.sessions[&session];
        let target = s.focused;
        let rects = s.tree.rects(s.cols, s.rows);
        if let Some(r) = rects.iter().find(|r| r.id == target)
            && !layout::splits(r.cols, r.rows, dir)
        {
            bail!("pane {target} is too small to split");
        }
        // Spawn at the future size so the shell starts with the right winsize.
        let mut probe = s.tree.clone();
        probe.split(target, PaneId::MAX, dir);
        let r = probe
            .rects(s.cols, s.rows)
            .into_iter()
            .find(|r| r.id == PaneId::MAX)
            .unwrap();
        let id = self.spawn_pane(&mut inner, session, r.cols, r.rows)?;
        let s = inner.sessions.get_mut(&session).expect("resolved");
        s.tree.split(target, id, dir);
        s.focused = id;
        self.relayout(&mut inner, session);
        drop(inner);
        self.bump_layout();
        Ok(())
    }

    /// Closes a pane; a session whose last pane closed ends, and with it
    /// its windows.
    fn remove_pane(&self, id: PaneId) {
        self.remove_panes(self.inner.lock(), &[id]);
    }

    fn remove_panes(&self, mut inner: parking_lot::MutexGuard<Inner>, ids: &[PaneId]) {
        for id in ids {
            self.take_out(&mut inner, *id);
        }
        let empty = inner.sessions.is_empty();
        drop(inner);
        self.bump_layout();
        if empty && self.standalone {
            let _ = self.shutdown.send(true);
        }
    }

    fn take_out(&self, inner: &mut Inner, id: PaneId) {
        let Some(pane) = inner.panes.remove(&id) else {
            return;
        };
        pane.hangup();
        if let Some(session) = inner.owner.remove(&id)
            && let Some(mut s) = inner.sessions.remove(&session)
        {
            match s.tree.remove(id) {
                Some(tree) => {
                    if s.focused == id {
                        s.focused = tree.first_leaf();
                    }
                    s.tree = tree;
                    inner.sessions.insert(session, s);
                    self.relayout(inner, session);
                }
                None if inner.active == Some(session) => inner.active = None,
                None => {}
            }
        }
    }

    /// What runs in every session. Reads `/proc`.
    fn details(&self) -> Vec<proto::SessionDetail> {
        let inner = self.inner.lock();
        let sessions: Vec<_> = inner
            .sessions
            .keys()
            .map(|id| (*id, inner.session_panes(*id)))
            .collect();
        // Not while holding the lock.
        drop(inner);
        let detail = |(id, panes): (SessionId, Vec<Arc<Pane>>)| proto::SessionDetail {
            id,
            panes: panes.iter().map(|pane| pane.detail()).collect(),
        };
        sessions.into_iter().map(detail).collect()
    }

    /// Ends a session, as closing all its panes would. One that runs a
    /// program is kept unless `running`, one that a window shows unless
    /// `shown`. Reads `/proc`.
    fn end(&self, id: SessionId, running: bool, shown: bool) -> proto::Ending {
        use proto::Ending;
        let kept = |inner: &Inner| {
            if !inner.sessions.contains_key(&id) {
                Some(Ending::Unknown)
            } else if !shown && inner.shown_by(id) > 0 {
                Some(Ending::Shown)
            } else {
                None
            }
        };
        let inner = self.inner.lock();
        if let Some(kept) = kept(&inner) {
            return kept;
        }
        let panes = inner.session_panes(id);
        // Not while holding the lock.
        drop(inner);
        let details: Vec<_> = panes.iter().map(|pane| pane.detail()).collect();
        if !running && details.iter().any(|pane| !pane.running.is_empty()) {
            return Ending::Running(details);
        }
        // A window may have come meanwhile.
        let inner = self.inner.lock();
        if let Some(kept) = kept(&inner) {
            return kept;
        }
        let panes: Vec<_> = inner.session_panes(id).iter().map(|pane| pane.id).collect();
        self.remove_panes(inner, &panes);
        Ending::Ended(details)
    }

    fn focus(&self, conn: Option<WindowId>, dir: proto::Direction) {
        let mut inner = self.inner.lock();
        let Ok(session) = inner.resolve(conn) else {
            return;
        };
        let s = inner.sessions.get_mut(&session).expect("resolved");
        if let Some(next) = layout::neighbor(&s.tree.rects(s.cols, s.rows), s.focused, dir) {
            s.focused = next;
            drop(inner);
            self.bump_layout();
        }
    }

    /// Takes what a window's config sets: its colours if it has any, its
    /// history length if it has one. Running panes get the colours and
    /// more history, never less; new panes get both.
    fn configure(&self, config: TermConfig) {
        let mut inner = self.inner.lock();
        if config.has_colors() {
            inner.config.foreground = config.foreground;
            inner.config.background = config.background;
            inner.config.ansi = config.ansi;
        }
        if config.scrollback.is_some() {
            inner.config.scrollback = config.scrollback;
        }
        for pane in inner.panes.values() {
            pane.configure(&inner.config);
        }
        drop(inner);
        self.notify();
    }

    /// Panes and attached windows, for control requests.
    fn status(&self) -> Status {
        let inner = self.inner.lock();
        Status {
            panes: inner.panes.len() as u32,
            windows: inner.windows.len() as u32,
        }
    }

    /// Focuses a pane in its session.
    fn focus_pane(&self, id: PaneId) {
        let mut inner = self.inner.lock();
        let Some(session) = inner.owner.get(&id).copied() else {
            return;
        };
        if let Some(s) = inner.sessions.get_mut(&session)
            && s.focused != id
        {
            s.focused = id;
            drop(inner);
            self.bump_layout();
        }
    }

    /// A pointer event from a client. Events for a pane that is gone are
    /// dropped: the client may not have seen the new layout yet.
    fn mouse(&self, input: MouseInput, grab: &mut Option<Grab>) {
        let wheel = matches!(
            input.button,
            Some(MouseButton::WheelUp | MouseButton::WheelDown)
        );
        let held = grab.filter(|_| input.action != MouseAction::Press || wheel);
        let pane_id = held.map_or(input.pane, |g| g.pane);
        let Ok(pane) = self.pane(None, Some(pane_id)) else {
            *grab = None;
            return;
        };
        let mode = pane.mode();
        let modes = mouse::Modes::new(mode);
        // A button press decides who gets the events until its release:
        // the program, or owlterm when it asks for none, Shift is held or
        // vi mode is on.
        let report = match held {
            Some(g) => g.report,
            None => {
                modes.reporting()
                    && !input.mods.shift
                    && !mode.contains(TermMode::VI)
                    && !input.local
            }
        };
        if input.action == MouseAction::Press && !wheel {
            self.focus_pane(pane_id);
            *grab = Some(Grab {
                pane: pane_id,
                button: input.button,
                report,
                local: input.local,
            });
        }
        if input.action == MouseAction::Release && held.is_some_and(|g| g.button == input.button) {
            *grab = None;
        }
        // Coordinates may be from before a resize.
        let (cols, rows) = pane.size();
        let col = input.col.min(cols.saturating_sub(1));
        let row = input.row.min(rows.saturating_sub(1));
        if report {
            let event = mouse::Event {
                col,
                row,
                button: input.button,
                action: input.action,
                mods: input.mods,
            };
            if let Some(bytes) = mouse::encode(event, modes) {
                pane.write(bytes);
            }
        } else if input.button == Some(MouseButton::Left) {
            // A window following its drag sends the end by text position.
            if input.action == MouseAction::Press || !held.is_some_and(|g| g.local) {
                self.select(&pane, input, col, row);
            }
        } else if wheel && input.action == MouseAction::Press {
            let up = input.button == Some(MouseButton::WheelUp);
            if !mode.contains(TermMode::ALT_SCREEN) {
                let lines = if up { WHEEL_LINES } else { -WHEEL_LINES };
                if pane.scroll(Scroll::Delta(lines)) {
                    // A drag in progress follows the text under the pointer.
                    if held.is_some_and(|g| g.button == Some(MouseButton::Left) && !g.local) {
                        pane.extend_selection(col, row, input.right_half);
                    }
                    self.notify();
                }
            } else if mode.contains(TermMode::ALTERNATE_SCROLL) {
                let key = if up { NamedKey::Up } else { NamedKey::Down };
                let arrow = keys::encode(
                    &KeyInput::press(Key::Named(key), Mods::default()),
                    pane.key_modes(),
                );
                pane.write(arrow.repeat(WHEEL_LINES as usize));
            }
        }
    }

    /// Selection with the left button: a press starts one (by word on a
    /// double click, by line on a triple click, a block with Ctrl), motion
    /// and the release move its end.
    fn select(&self, pane: &Pane, input: MouseInput, col: u16, row: u16) {
        let changed = if input.action == MouseAction::Press {
            let ty = match input.clicks {
                2 => SelectionType::Semantic,
                3 => SelectionType::Lines,
                _ if input.mods.ctrl => SelectionType::Block,
                _ => SelectionType::Simple,
            };
            // One selection per session, so copying has a single source.
            let others = {
                let inner = self.inner.lock();
                match inner.owner.get(&pane.id) {
                    Some(session) => inner.session_panes(*session),
                    None => Vec::new(),
                }
            };
            for other in others {
                self.clear_selection(&other);
            }
            pane.select(ty, col, row, input.right_half);
            true
        } else {
            pane.extend_selection(col, row, input.right_half)
        };
        if changed {
            self.notify();
        }
    }

    fn clear_selection(&self, pane: &Pane) {
        if pane.clear_selection() {
            self.notify();
        }
    }

    /// Typing or pasting into a pane brings it back to the bottom and drops
    /// the selection.
    fn input_started(&self, pane: &Pane) {
        let cleared = pane.clear_selection();
        if pane.scroll(Scroll::Bottom) || cleared {
            self.notify();
        }
    }

    /// Wakes the writers after a change to a pane they cannot see coming
    /// from its output.
    fn notify(&self) {
        self.changed.send_modify(|g| *g += 1);
    }

    /// The selected text in a session, from its focused pane or else
    /// another of its panes.
    fn selection_text(&self, conn: Option<WindowId>) -> Option<String> {
        let inner = self.inner.lock();
        let session = inner.resolve(conn).ok()?;
        inner
            .session_panes(session)
            .iter()
            .find_map(|pane| pane.selection_text())
    }

    /// A pane by id, or the focused one of the connection's session.
    fn pane(&self, conn: Option<WindowId>, id: Option<PaneId>) -> Result<Arc<Pane>> {
        let inner = self.inner.lock();
        let id = match id {
            Some(id) => id,
            None => inner.sessions[&inner.resolve(conn)?].focused,
        };
        inner
            .panes
            .get(&id)
            .cloned()
            .with_context(|| format!("no pane {id}"))
    }

    /// How much a pane has put out, by id or the focused one of the
    /// connection's session; None for one that has ended.
    fn activity(
        &self,
        conn: Option<WindowId>,
        id: Option<PaneId>,
    ) -> Result<(PaneId, Option<u64>)> {
        let inner = self.inner.lock();
        let id = match id {
            Some(id) => id,
            None => inner.sessions[&inner.resolve(conn)?].focused,
        };
        match inner.panes.get(&id) {
            Some(pane) => Ok((id, Some(pane.output.load(Ordering::Relaxed)))),
            // An id is given out once: one that was, and is no pane, has
            // ended.
            None if (1..inner.next_id).contains(&id) => Ok((id, None)),
            None => bail!("no pane {id}"),
        }
    }

    fn list(&self) -> Vec<PaneInfo> {
        let inner = self.inner.lock();
        let mut out: Vec<_> = inner
            .panes
            .values()
            .map(|p| {
                let (cols, rows) = p.size();
                let session = inner.owner.get(&p.id).and_then(|s| inner.sessions.get(s));
                PaneInfo {
                    id: p.id,
                    cols,
                    rows,
                    title: p.title(),
                    focused: session.is_some_and(|s| s.focused == p.id),
                }
            })
            .collect();
        out.sort_by_key(|p| p.id);
        out
    }

    fn sessions(&self) -> Vec<SessionInfo> {
        let inner = self.inner.lock();
        inner
            .sessions
            .iter()
            .map(|(id, s)| SessionInfo {
                id: *id,
                panes: s.tree.rects(s.cols, s.rows).len() as u32,
                windows: inner.shown_by(*id) as u32,
                title: inner
                    .panes
                    .get(&s.focused)
                    .map(|p| p.title())
                    .unwrap_or_default(),
                detached: s.detached,
                active: inner.active == Some(*id),
            })
            .collect()
    }
}

/// Where panes start: the directory asked for, else the one a window's own
/// daemon was started in, as its command may name files there, else the
/// home directory. A shared daemon serves windows opened from anywhere,
/// long after the one that happened to start it: where that was is no
/// place for their shells.
fn pane_dir(
    asked: Option<PathBuf>,
    standalone: bool,
    launched_in: Option<&Path>,
    home: Option<PathBuf>,
) -> PathBuf {
    asked
        .or_else(|| launched_in.filter(|_| standalone).map(Path::to_path_buf))
        .or(home.filter(|home| home.is_dir()))
        .unwrap_or_else(|| "/".into())
}

/// `program` as named from `dir`: a path there, a bare name left for PATH.
fn named_from(program: &str, dir: &Path) -> String {
    let path = dir.join(program);
    match path.to_str() {
        Some(path) if program.contains('/') => path.to_owned(),
        _ => program.to_owned(),
    }
}

/// How long a daemon waits for the holder of the lock to listen or to go.
const CLAIM_TIMEOUT: Duration = Duration::from_secs(3);

/// Takes the instance's lock, held for as long as the file it returns
/// lives. Looking for a listener, removing the socket and binding it are
/// three steps: of two daemons started together, both got past the first,
/// and one took the socket from under the other.
async fn claim(paths: &Paths, patience: Duration) -> Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let path = paths.lock();
    let lock = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    let deadline = tokio::time::Instant::now() + patience;
    loop {
        match lock.try_lock() {
            Ok(()) => return Ok(lock),
            Err(std::fs::TryLockError::WouldBlock) => {}
            Err(std::fs::TryLockError::Error(e)) => {
                return Err(e).with_context(|| format!("locking {}", path.display()));
            }
        }
        // Its holder is starting, running or on its way out.
        if tokio::net::UnixStream::connect(&paths.socket).await.is_ok() {
            bail!(
                "a daemon is already listening on {}",
                paths.socket.display()
            );
        }
        if tokio::time::Instant::now() >= deadline {
            bail!(
                "another daemon holds {} and does not answer",
                path.display()
            );
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// How a daemon begins: from nothing, or from the image before it.
struct Begin {
    paths: Paths,
    unix: UnixListener,
    lock: std::fs::File,
    quic: Option<SocketAddr>,
    shell: String,
    cwd: PathBuf,
    command: Vec<String>,
    standalone: bool,
    /// What the image before left, with the PTYs of its panes.
    taken: Option<(reload::Saved, Vec<std::os::fd::OwnedFd>)>,
}

/// Claims the socket and makes the options good for any directory.
async fn begin(opts: DaemonOpts) -> Result<Begin> {
    // Everything named from the directory this was started in, made good
    // for any, before that directory is left.
    let launched_in = std::env::current_dir().ok();
    let paths = opts.paths.absolute()?;
    let asked = opts.cwd.map(std::path::absolute).transpose()?;
    // `./script` and a shell named that way are looked up where panes
    // started before: in the directory asked for, else in this one.
    let (mut command, mut shell) = (opts.command, opts.shell);
    if let Some(from) = asked.as_deref().or(launched_in.as_deref()) {
        for program in command.first_mut().into_iter().chain([&mut shell]) {
            *program = named_from(program, from);
        }
    }
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let cwd = pane_dir(asked, opts.standalone, launched_in.as_deref(), home);
    // Holding on to the directory would keep it busy for as long as the
    // daemon runs, and it may be gone long before.
    std::env::set_current_dir("/")?;
    paths.ensure_dir()?;
    let lock = claim(&paths, CLAIM_TIMEOUT).await?;
    // A daemon from before the lock holds none.
    if tokio::net::UnixStream::connect(&paths.socket).await.is_ok() {
        bail!(
            "a daemon is already listening on {}",
            paths.socket.display()
        );
    }
    let _ = std::fs::remove_file(&paths.socket);
    let unix = transport::listen(&paths.socket)?;
    Ok(Begin {
        paths,
        unix,
        lock,
        quic: opts.quic,
        shell,
        cwd,
        command,
        standalone: opts.standalone,
        taken: None,
    })
}

/// Begins where the image before this one stopped: its socket, still
/// listening, its lock, still held, and its state from fd `memfd`.
fn begin_again(memfd: i32) -> Result<Begin> {
    let taken = reload::take(memfd)?;
    std::env::set_current_dir("/")?;
    let unix = std::os::unix::net::UnixListener::from(taken.listener);
    unix.set_nonblocking(true)?;
    let saved = taken.saved;
    Ok(Begin {
        paths: Paths::new(Some(saved.socket.clone())),
        unix: UnixListener::from_std(unix)?,
        lock: taken.lock.into(),
        quic: saved.quic,
        shell: saved.shell.clone(),
        cwd: saved.cwd.clone(),
        command: Vec::new(),
        standalone: false,
        taken: Some((saved, taken.masters)),
    })
}

pub async fn run(opts: DaemonOpts) -> Result<()> {
    // Claim the readiness fd first so no shell inherits it. A daemon
    // that takes over has no starter: the variable it inherited names an
    // fd of the image before, which is some other fd by now.
    let ready = match opts.restore {
        Some(_) => None,
        None => crate::ready::take_from_env(),
    };
    let Begin {
        paths,
        unix,
        lock,
        quic: quic_addr,
        shell,
        cwd,
        command,
        standalone: opts_standalone,
        taken,
    } = match opts.restore {
        // First of all: until then every child inherits what it names.
        Some(memfd) => begin_again(memfd)?,
        None => begin(opts).await?,
    };

    // The token of the image before, which clients on this machine and
    // others hold: it is on disk, not in the state.
    let kept = taken
        .as_ref()
        .and_then(|_| std::fs::read_to_string(&paths.token).ok())
        .filter(|token| !token.is_empty());
    let token = kept.unwrap_or_else(random_hex);
    let quic = match quic_addr.map(|addr| (addr, transport::quic_server(addr, &paths))) {
        Some((_, Ok(ep))) => {
            transport::write_private(&paths.token, token.as_bytes())?;
            eprintln!(
                "owlterm daemon: QUIC on {} (cert {})",
                ep.local_addr()?,
                paths.cert.display()
            );
            Some(ep)
        }
        // Most likely a daemon of an older protocol that still runs panes:
        // local windows need this one all the same.
        Some((addr, Err(e))) if in_use(&e) => {
            eprintln!("owlterm daemon: {addr} is taken, running without QUIC");
            None
        }
        Some((_, Err(e))) => return Err(e),
        None => None,
    };
    let listens = match &quic {
        Some(ep) => Some((
            ep.local_addr()?,
            pair::fingerprint(&std::fs::read(&paths.cert)?),
        )),
        None => None,
    };
    eprintln!("owlterm daemon: socket {}", paths.socket.display());

    let (exited_tx, mut exited_rx) = mpsc::unbounded_channel();
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let (reloads_tx, mut reloads_rx) = mpsc::unbounded_channel();
    let instance = taken.as_ref().map(|(saved, _)| saved.instance.clone());
    let server = Arc::new(Server {
        inner: Mutex::new(Inner::new(command)),
        changed: Arc::new(watch::channel(0).0),
        clipboard: broadcast::channel(8).0,
        visits: broadcast::channel(8).0,
        exited: exited_tx,
        shutdown: shutdown_tx,
        shell,
        cwd,
        standalone: opts_standalone,
        token,
        guesses: Default::default(),
        quic: listens,
        offer: Default::default(),
        paired: pair::Paired::new(paths.paired()),
        instance: instance.unwrap_or_else(random_hex),
        leaving: watch::channel(false).0,
        clients: Default::default(),
        reloads: reloads_tx,
    });
    match taken {
        Some((saved, masters)) => {
            let panes = saved.panes.len();
            server.resume(saved, masters)?;
            eprintln!("owlterm daemon: took over {panes} panes");
        }
        // The terminal lives here, with or without a UI: start one shell now.
        None => server.start_session()?,
    }
    // Both listeners are bound: connections queue until accepted below.
    if let Some(fd) = ready {
        crate::ready::notify(fd);
    }

    let srv = server.clone();
    tokio::spawn(async move {
        while let Some(id) = exited_rx.recv().await {
            srv.remove_pane(id);
        }
    });

    let quic_ep = quic.clone();
    let srv = server.clone();
    tokio::spawn(async move {
        let Some(ep) = quic_ep else { return };
        while let Some(incoming) = ep.accept().await {
            // About to be replaced: the windows it just sent away look for
            // the daemon that comes, and this one would take them in and
            // drop them again. Refused, they try once more.
            if *srv.leaving.borrow() {
                incoming.refuse();
                continue;
            }
            let srv = srv.clone();
            tokio::spawn(async move {
                let conn = match incoming.await {
                    Ok(c) => c,
                    Err(e) => return eprintln!("quic handshake failed: {e}"),
                };
                let from = conn.remote_address().ip();
                // Clients use one stream per connection.
                let Ok((send, recv)) = conn.accept_bi().await else {
                    return;
                };
                // Counted until the connection is gone, not only while
                // it is served: a reload waits for the clients it sent
                // away to close.
                srv.clients.fetch_add(1, Ordering::Relaxed);
                let client = ClientGuard(srv.clone());
                match handle(srv, Box::new(recv), Box::new(send), Some(from)).await {
                    // Sent away for a reload, and told so last: a close
                    // from here would drop what the client has not
                    // confirmed, and a window that never heard of the
                    // reload gives up. It closes once it has; the reload
                    // waits for that as for any client, and no longer.
                    Ok(()) if *client.0.leaving.borrow() => {
                        conn.closed().await;
                    }
                    // The client finished its side after it had every reply
                    // it waited for. Closing from here makes the client the
                    // receiving side of the close, so it can exit at once
                    // instead of sitting out QUIC's closing period.
                    Ok(()) => conn.close(0u32.into(), b"done"),
                    // Leave the close to the client so the error it was
                    // sent is not cut off.
                    Err(e) => {
                        eprintln!("quic client: {e:#}");
                        conn.closed().await;
                    }
                }
                drop(client);
            });
        }
    });

    // What kill, systemd and the end of a login session send.
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    loop {
        tokio::select! {
            accepted = unix.accept() => {
                let (stream, _) = accepted?;
                let (rd, wr) = stream.into_split();
                let srv = server.clone();
                tokio::spawn(async move {
                    if let Err(e) = handle(srv, Box::new(rd), Box::new(wr), None).await {
                        eprintln!("unix client: {e:#}");
                    }
                });
            }
            Some(mut ask) = reloads_rx.recv() => {
                // Returns only if the daemon stays what it is.
                let fds = (unix.as_raw_fd(), lock.as_raw_fd());
                let why = reload(&server, fds, &paths, quic_addr, &mut ask).await;
                eprintln!("owlterm daemon: not reloaded: {why:#}");
                let refusal = proto::ReloadReply { going: false, note: format!("{why:#}") };
                let _ = refusal.write(&mut ask.wr).await;
            }
            _ = tokio::signal::ctrl_c() => break,
            _ = terminate.recv() => break,
            _ = shutdown_rx.wait_for(|stop| *stop) => break,
        }
    }

    eprintln!("owlterm daemon: shutting down");
    for pane in server.inner.lock().panes.values() {
        pane.hangup();
    }
    if let Some(ep) = quic {
        // The certificate and key stay: the next start presents the same identity.
        ep.close(0u32.into(), b"daemon shutdown");
        transport::remove_own(&paths.token, server.token.as_bytes());
    }
    let _ = std::fs::remove_file(&paths.socket);
    if opts_standalone {
        // A standalone instance has a directory of its own. The lock of a
        // shared one stays: removed, the next daemon and one that opened
        // it just before would each hold a lock of their own.
        let _ = std::fs::remove_file(paths.lock());
        if let Some(dir) = paths.socket.parent() {
            let _ = std::fs::remove_dir(dir);
        }
    }
    Ok(())
}

/// How long a reload waits for the connections to close, and for what
/// was typed to reach the shells.
const LEAVE_PATIENCE: Duration = Duration::from_secs(1);

/// Replaces the daemon with the installed binary, which takes over its
/// panes. Returns only if that did not happen, with why; the daemon is
/// then as it was, but for its windows, which come back by themselves.
async fn reload(
    server: &Arc<Server>,
    fds: (i32, i32),
    paths: &Paths,
    quic: Option<SocketAddr>,
    ask: &mut Ask,
) -> anyhow::Error {
    let handed_over = async {
        if server.standalone {
            bail!("this daemon belongs to one window and ends with it");
        }
        let binary = reload::binary()?;
        if !reload::asks(&binary).await? && !ask.force {
            bail!(
                "the installed owlterm keeps screens in another form: with --force the \
                 shells go on, with blank screens and no history"
            );
        }
        // Before the windows go, which detaches their sessions.
        let sessions = server.hand_on();
        server.leaving.send_replace(true);
        let deadline = tokio::time::Instant::now() + LEAVE_PATIENCE;
        let settled = |server: &Server| {
            let panes = server
                .inner
                .lock()
                .panes
                .values()
                .cloned()
                .collect::<Vec<_>>();
            server.clients.load(Ordering::Relaxed) == 0 && panes.iter().all(|p| p.flushed())
        };
        while !settled(server) && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // From here on nothing is read from a PTY: it waits there for
        // the next image.
        let panes: Vec<_> = server.inner.lock().panes.values().cloned().collect();
        // A program that reads nothing would hold a reload up for good.
        for pane in panes.iter().filter(|pane| !pane.flushed()) {
            eprintln!(
                "pane {}: its program has not taken all its input, the rest is dropped",
                pane.id
            );
        }
        let mut still = Vec::new();
        for pane in &panes {
            still.push(pane.freeze().await);
        }
        let saved = server.save(sessions, fds, &paths.socket, quic)?;
        let memfd = reload::seal(&saved)?;
        let going = proto::ReloadReply {
            going: true,
            note: String::new(),
        };
        going.write(&mut ask.wr).await?;
        Err::<std::convert::Infallible, _>(reload::exec(&binary, &memfd, &saved))
    };
    let why = match handed_over.await {
        Ok(never) => match never {},
        Err(why) => why,
    };
    server.leaving.send_replace(false);
    why
}

/// What a connection is sent the layout and screens of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum View {
    /// Its window, and whichever session that shows.
    Window(WindowId),
    /// A session it only watches.
    Session(SessionId),
}

#[derive(Debug)]
enum Out {
    Msg(ServerMsg),
    /// The connection is sent this from now on.
    Show(View),
}

/// Answers that wait for a client to read them. It is not read from while
/// there are more: one that only asks would fill the memory otherwise.
const MAX_ANSWERS: usize = 16;

/// Serves one connection: over QUIC `from` an address, which needs the
/// token, or over the local socket.
async fn handle(
    srv: Arc<Server>,
    mut rd: BoxRead,
    mut wr: BoxWrite,
    from: Option<IpAddr>,
) -> Result<()> {
    // The bootstrap: the client's header and request, then ours back,
    // whatever it asked: it may not speak our framing.
    let peer = match Bootstrap::read(&mut rd).await {
        Ok(peer) => peer,
        Err(_) if from.is_some() => bail!("not an owlterm client"),
        Err(_) => return Ok(()),
    };
    let request = Request::from_byte(rd.read_u8().await?);
    Bootstrap::OURS.write(&mut wr).await?;
    match request {
        // Pane counts and shutdowns are for the local user only.
        Some(Request::Status | Request::ShutdownIfIdle) if from.is_some() => {
            bail!("control request over QUIC")
        }
        Some(Request::Status) => return srv.status().write(&mut wr).await,
        Some(Request::ShutdownIfIdle) => {
            let status = srv.status();
            status.write(&mut wr).await?;
            if status.is_idle() {
                let _ = srv.shutdown.send(true);
            }
            return Ok(());
        }
        Some(Request::Reload) if from.is_some() => bail!("control request over QUIC"),
        Some(Request::Reload) => {
            let force = rd.read_u8().await? == 1;
            let _ = srv.reloads.send(Ask { force, wr });
            // Answered on `wr` by the task that owns the listener; this
            // end is done once the client closes or the daemon is gone.
            let _ = rd.read_u8().await;
            return Ok(());
        }
        Some(Request::PairCode) if from.is_some() => bail!("control request over QUIC"),
        Some(Request::PairCode) => {
            let reply: pair::PairCodeReply = match srv.quic {
                Some((listen, fingerprint)) => Ok(pair::NewCode {
                    listen,
                    fingerprint,
                    secret: srv.offer.lock().renew(std::time::Instant::now()),
                }),
                None => Err("the daemon does not listen over QUIC".into()),
            };
            return proto::write_msg(&mut wr, &reply).await;
        }
        Some(Request::Pair) => {
            let Some(from) = from else {
                bail!("pairing over the local socket")
            };
            let Some(request) = proto::read_msg(&mut rd).await? else {
                return Ok(());
            };
            let reply = srv.pair(from, request);
            proto::write_msg(&mut wr, &reply).await?;
            return match reply {
                Ok(_) => {
                    // The connection is closed once this returns, which
                    // would cut the token off: the client ends its side when
                    // it has it.
                    let _ = rd.read_u8().await;
                    Ok(())
                }
                Err(why) => bail!("did not pair with {from}: {why}"),
            };
        }
        Some(Request::Session) => {}
        None => bail!("unknown request"),
    }
    let Some(agreed) = Bootstrap::OURS.agree(&peer) else {
        wr.flush().await?;
        bail!("client speaks protocol {}", peer.range());
    };
    match proto::read_msg::<_, ClientMsg>(&mut rd).await? {
        Some(ClientMsg::Hello { token }) => {
            if let Some(from) = from {
                let (token, now) = (token.as_deref(), std::time::Instant::now());
                let checked = srv
                    .guesses
                    .lock()
                    .check(from, token, |t| srv.lets_in(t), now);
                if let Err(why) = checked {
                    proto::write_msg(&mut wr, &ServerMsg::Error(why.into())).await?;
                    bail!("rejected a client from {from}: {why}");
                }
            }
        }
        Some(_) => bail!("expected Hello"),
        None => return Ok(()),
    }
    proto::write_msg(&mut wr, &ServerMsg::Welcome).await?;
    srv.clients.fetch_add(1, Ordering::Relaxed);
    let _client = ClientGuard(srv.clone());
    let mut leaving = srv.leaving.subscribe();

    let mut window: Option<WindowGuard> = None;
    // A window over QUIC is on another machine: this one has no say in
    // where that connects to.
    let visits = from.is_none() && agreed.caps & proto::CAP_VISIT != 0;
    // The window this connection shows, once it attached.
    let mut shown: Option<WindowId> = None;
    // Or it watches a session, and is no window.
    let mut watching = false;
    // A session `owlterm attach` left, ended once that command is gone.
    let mut left: Option<PaneId> = None;
    let mut grab: Option<Grab> = None;
    // Keys whose press owlterm took, so their releases are dropped too.
    let mut consumed: Vec<Key> = Vec::new();
    // Asked to stop the daemon, which is this connection's last request.
    let mut stop = false;
    let (tx, rx) = mpsc::channel::<Out>(MAX_ANSWERS);
    let writer = tokio::spawn(writer(srv.clone(), wr, rx, agreed.version));

    loop {
        let next = async {
            // Room for what one message can be answered with, an answer and
            // an error. It stays free, as nothing else sends here; without
            // a writer there is nothing to wait for.
            let _ = tx.reserve_many(2).await;
            proto::read_msg::<_, ClientMsg>(&mut rd).await
        };
        let msg = tokio::select! {
            msg = next => msg?,
            // The writer tells the client; what it sends now is for the
            // next image, on a new connection.
            _ = async { let _ = leaving.wait_for(|leaving| *leaving).await; } => break,
        };
        let Some(msg) = msg else { break };
        let reply = |m: ServerMsg| {
            tx.try_send(Out::Msg(m))
                .map_err(|_| anyhow::anyhow!("writer gone"))
        };
        // These two look at every process: off the runtime's threads.
        if matches!(msg, ClientMsg::Details | ClientMsg::End { .. }) {
            let srv = srv.clone();
            let look = move || match msg {
                ClientMsg::End {
                    sessions,
                    running,
                    shown,
                } => {
                    let end = |id| (id, srv.end(id, running, shown));
                    ServerMsg::Ended(sessions.into_iter().map(end).collect())
                }
                _ => ServerMsg::Details(srv.details()),
            };
            reply(tokio::task::spawn_blocking(look).await?)?;
            continue;
        }
        let result: Result<()> = (|| {
            match msg {
                ClientMsg::Details | ClientMsg::End { .. } => unreachable!("answered above"),
                ClientMsg::Hello { .. } => bail!("duplicate Hello"),
                ClientMsg::Rehandshake(theirs) => {
                    if let Some(ours) = theirs.reply() {
                        reply(ServerMsg::Rehandshake(ours))?;
                    }
                    if Bootstrap::OURS.agree(&theirs.into()).is_none() {
                        bail!(
                            "client moved to protocol {}",
                            Bootstrap::from(theirs).range()
                        );
                    }
                }
                ClientMsg::Attach { cols, rows } => match shown {
                    // Attached already: only the size is news.
                    Some(_) => srv.resize(shown, cols, rows)?,
                    None if watching => bail!("this connection watches a session"),
                    None => {
                        let id = srv.attach_new(cols, rows)?;
                        window = Some(WindowGuard {
                            srv: srv.clone(),
                            window: id,
                        });
                        shown = Some(id);
                        if visits {
                            srv.can_visit(id);
                        }
                        tx.try_send(Out::Show(View::Window(id)))?;
                    }
                },
                ClientMsg::Join {
                    session: id,
                    cols,
                    rows,
                } => {
                    if shown.is_some() || watching {
                        bail!("this connection shows a session already");
                    }
                    let id = srv.join(id, cols, rows)?;
                    window = Some(WindowGuard {
                        srv: srv.clone(),
                        window: id,
                    });
                    shown = Some(id);
                    if visits {
                        srv.can_visit(id);
                    }
                    tx.try_send(Out::Show(View::Window(id)))?;
                }
                ClientMsg::Watch { session } => {
                    if shown.is_some() || watching {
                        bail!("this connection shows a session already");
                    }
                    let id = srv.watched(session)?;
                    watching = true;
                    tx.try_send(Out::Show(View::Session(id)))?;
                }
                ClientMsg::Switch {
                    instance,
                    pane,
                    session: target,
                    pgid,
                    pid,
                } => {
                    // A pane of another daemon: the attach opens a window.
                    let switched = if instance == srv.instance {
                        srv.switch(pane, target, pgid, pid)?
                    } else {
                        None
                    };
                    if let Some((_, true)) = switched {
                        left = Some(pane);
                    }
                    reply(ServerMsg::Switched(switched.map(|(id, _)| id)))?;
                }
                ClientMsg::Visit { .. } if from.is_some() => {
                    bail!("a window is sent elsewhere on its own machine, not over QUIC")
                }
                ClientMsg::Visit {
                    instance,
                    pane,
                    pgid,
                    place,
                } => {
                    let visiting = if instance == srv.instance {
                        srv.visit(pane, pgid, place)
                    } else {
                        proto::Visiting::NoWindow
                    };
                    reply(ServerMsg::Visiting(visiting))?;
                }
                ClientMsg::Sessions => reply(ServerMsg::Sessions(srv.sessions()))?,
                ClientMsg::Resize { cols, rows } => srv.resize(shown, cols, rows)?,
                ClientMsg::Input { pane, data } => srv.pane(shown, pane)?.write(data),
                ClientMsg::Key(input) => {
                    let pane = srv.pane(shown, None)?;
                    if input.action == KeyAction::Press {
                        srv.touch(shown);
                    }
                    // The release of a key owlterm took goes nowhere either.
                    if input.action == KeyAction::Release {
                        if let Some(i) = consumed.iter().position(|k| *k == input.key) {
                            consumed.swap_remove(i);
                            return Ok(());
                        }
                    } else {
                        if let Some(action) = bindings::action(&input, pane.binding_mode()) {
                            if !consumed.contains(&input.key) {
                                consumed.push(input.key);
                            }
                            let outcome = pane.apply(action);
                            srv.notify();
                            match outcome {
                                Some(Outcome::Copied(text)) => reply(ServerMsg::Clipboard(text))?,
                                Some(Outcome::Link(target)) => reply(ServerMsg::Open(target))?,
                                None => {}
                            }
                            return Ok(());
                        }
                        // A press for the program: an entry left by a lost
                        // release must not swallow this key's release.
                        consumed.retain(|k| *k != input.key);
                    }
                    let bytes = keys::encode(&input, pane.key_modes());
                    if !bytes.is_empty() {
                        // Typing drops the selection and the scrollback
                        // view; modifier keys alone (reported in kitty mode)
                        // do not.
                        if input.action != KeyAction::Release && !keys::is_modifier(input.key) {
                            srv.input_started(&pane);
                        }
                        pane.write(bytes);
                    }
                }
                ClientMsg::Split(dir) => srv.split(shown, dir)?,
                ClientMsg::Focus(dir) => srv.focus(shown, dir),
                ClientMsg::Close => {
                    let pane = srv.pane(shown, None)?;
                    srv.remove_pane(pane.id);
                }
                ClientMsg::List => reply(ServerMsg::Panes(srv.list()))?,
                ClientMsg::Dump { pane } => {
                    let pane = srv.pane(shown, pane)?;
                    reply(ServerMsg::Text {
                        pane: pane.id,
                        text: pane.text(),
                    })?;
                }
                ClientMsg::Activity { pane } => {
                    let (pane, output) = srv.activity(shown, pane)?;
                    reply(ServerMsg::Activity { pane, output })?;
                }
                ClientMsg::Ping => reply(ServerMsg::Pong)?,
                ClientMsg::Paste(text) => {
                    srv.touch(shown);
                    let pane = srv.pane(shown, None)?;
                    if pane.paste(&text) {
                        srv.input_started(&pane);
                    } else {
                        srv.notify();
                    }
                }
                ClientMsg::Mouse(input) => {
                    if input.action == MouseAction::Press {
                        srv.touch(shown);
                    }
                    srv.mouse(input, &mut grab);
                }
                ClientMsg::SelectTo {
                    pane,
                    point,
                    right_half,
                } => {
                    if let Ok(pane) = srv.pane(None, Some(pane))
                        && pane.select_to(point, right_half)
                    {
                        srv.notify();
                    }
                }
                ClientMsg::Config(config) => srv.configure(config),
                ClientMsg::Copy => {
                    if let Some(text) = srv.selection_text(shown) {
                        reply(ServerMsg::Clipboard(text))?;
                    }
                }
                ClientMsg::Shutdown if from.is_some() => {
                    bail!("a daemon is stopped on its own machine, not over QUIC")
                }
                ClientMsg::Shutdown => {
                    reply(ServerMsg::Pong)?;
                    stop = true;
                }
            }
            Ok(())
        })();
        if let Err(e) = result {
            let _ = tx.try_send(Out::Msg(ServerMsg::Error(format!("{e:#}"))));
        }
        if stop {
            break;
        }
    }
    drop(tx);
    let _ = writer.await;
    // Only now, with the answer written: the daemon exits at once, and
    // would take the answer along.
    if stop {
        let _ = srv.shutdown.send(true);
    }
    if let Some(pane) = left {
        srv.end_left(pane);
    }
    Ok(())
}

/// 16 random bytes in hex.
fn in_use(e: &anyhow::Error) -> bool {
    e.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::AddrInUse)
    })
}

/// Sends `msg`, unless it is too large for a frame: then its size comes
/// back and the stream is as it was.
async fn send(wr: &mut BoxWrite, msg: &ServerMsg) -> Result<Option<usize>> {
    match proto::write_msg(wr, msg).await {
        Ok(()) => Ok(None),
        Err(e) => match e.downcast_ref::<proto::FrameTooLarge>() {
            Some(proto::FrameTooLarge(size)) => Ok(Some(*size)),
            None => Err(e),
        },
    }
}

/// Sends replies in order and, once attached, the latest layout and screens.
/// Updates are latest-wins: a slow client skips frames instead of queueing
/// them, so `yes` in a pane cannot flood it. `version` is the protocol the
/// client speaks.
async fn writer(
    srv: Arc<Server>,
    mut wr: BoxWrite,
    mut rx: mpsc::Receiver<Out>,
    version: u16,
) -> Result<()> {
    let mut changed = srv.changed.subscribe();
    let mut clipboard = srv.clipboard.subscribe();
    let mut visits = srv.visits.subscribe();
    let mut view: Option<View> = None;
    let mut sent_layout: Option<Layout> = None;
    let mut sent_gen: HashMap<PaneId, u64> = HashMap::new();
    let mut sent_programs: HashMap<PaneId, Vec<proto::Program>> = HashMap::new();
    let mut sent_session: Option<SessionId> = None;
    let mut leaving = srv.leaving.subscribe();
    // To a client that comes back by itself: why the connection closes.
    let reloading = (version >= proto::RELOAD).then_some(ServerMsg::Reloading);
    let mut last_sent: Option<tokio::time::Instant> = None;
    // A screen too large for a frame was reported once.
    let mut reported = false;
    loop {
        tokio::select! {
            out = rx.recv() => match out {
                // The key that opens a link is taken from a window too old
                // to open one, and answered with nothing.
                Some(Out::Msg(ServerMsg::Open(_))) if version < proto::OPEN => continue,
                Some(Out::Msg(m)) => {
                    // The client waits for an answer: it gets this one.
                    if let Some(size) = send(&mut wr, &m).await? {
                        let error = format!("the reply of {size} bytes is too large to send");
                        proto::write_msg(&mut wr, &ServerMsg::Error(error)).await?;
                    }
                    continue;
                }
                Some(Out::Show(shown)) => view = Some(shown),
                None => {
                    // Closed for a reload, or by the client.
                    if let Some(reloading) = &reloading
                        && *srv.leaving.borrow()
                    {
                        proto::write_msg(&mut wr, reloading).await?;
                    }
                    return Ok(());
                }
            },
            // In a block: what `wait_for` returns is a lock.
            _ = async { let _ = leaving.wait_for(|leaving| *leaving).await; } => {
                if let Some(reloading) = &reloading {
                    proto::write_msg(&mut wr, reloading).await?;
                }
                return Ok(());
            }
            copy = clipboard.recv(), if matches!(view, Some(View::Window(_))) => {
                match copy {
                    // For the windows that show the pane. Another
                    // session's window has not asked for it, and may be
                    // on another machine.
                    Ok((pane, text)) => {
                        if let Some(View::Window(window)) = view
                            && srv.shows(window, pane)
                        {
                            send(&mut wr, &ServerMsg::Clipboard(text)).await?;
                        }
                    }
                    // Older copies were overwritten anyway.
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => return Ok(()),
                }
                continue;
            }
            // For this window alone, and only one that can is ever named.
            visit = visits.recv(), if matches!(view, Some(View::Window(_))) => {
                match visit {
                    Ok((window, place)) => {
                        if view == Some(View::Window(window)) {
                            proto::write_msg(&mut wr, &ServerMsg::Visit(place)).await?;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => return Ok(()),
                }
                continue;
            }
            res = changed.changed(), if view.is_some() => {
                res?;
                // A change after a quiet spell, like a key or a click, goes
                // out at once; a burst of output is coalesced into one
                // frame per FRAME_INTERVAL.
                if let Some(at) = last_sent {
                    tokio::time::sleep_until(at + FRAME_INTERVAL).await;
                }
                changed.borrow_and_update();
                last_sent = Some(tokio::time::Instant::now());
            }
        }

        let Some(view) = view else {
            continue;
        };
        // A window is told which session it shows, to ask for it again
        // after a reload.
        if let View::Window(window) = view
            && version >= proto::RELOAD
            && let Some(session) = srv.session_of(window)
            && sent_session != Some(session)
        {
            proto::write_msg(&mut wr, &ServerMsg::Session(session)).await?;
            sent_session = Some(session);
        }
        let layout = srv.layout(view);
        if sent_layout.as_ref() != Some(&layout) {
            proto::write_msg(&mut wr, &ServerMsg::Layout(layout.clone())).await?;
            sent_gen.retain(|id, _| layout.panes.iter().any(|r| r.id == *id));
            sent_programs.retain(|id, _| layout.panes.iter().any(|r| r.id == *id));
            sent_layout = Some(layout.clone());
        }
        for r in &layout.panes {
            let Ok(pane) = srv.pane(None, Some(r.id)) else {
                continue;
            };
            let generation = pane.generation.load(Ordering::Relaxed);
            if sent_gen.get(&r.id) != Some(&generation) {
                sent_gen.insert(r.id, generation);
                // Skipped if too large: the window keeps the screen it has.
                let sent = send(&mut wr, &ServerMsg::Screen(pane.snapshot())).await?;
                if let Some(size) = sent
                    && !std::mem::replace(&mut reported, true)
                {
                    eprintln!("pane {}: a screen of {size} bytes is not sent", r.id);
                }
            }
            let programs = pane.foreground();
            if version >= proto::FOREGROUND && sent_programs.get(&r.id) != Some(&programs) {
                sent_programs.insert(r.id, programs.clone());
                let foreground = ServerMsg::Foreground {
                    pane: r.id,
                    programs,
                };
                proto::write_msg(&mut wr, &foreground).await?;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proto::SplitDir;

    /// A daemon without sockets, whose panes run cat.
    fn server() -> Arc<Server> {
        Arc::new(Server {
            inner: Mutex::new(Inner::new(Vec::new())),
            changed: Arc::new(watch::channel(0).0),
            exited: mpsc::unbounded_channel().0,
            shutdown: watch::channel(false).0,
            clipboard: broadcast::channel(8).0,
            visits: broadcast::channel(8).0,
            shell: "/bin/cat".into(),
            cwd: "/".into(),
            standalone: false,
            token: "secret".into(),
            guesses: Default::default(),
            quic: None,
            offer: Default::default(),
            paired: pair::Paired::new("/nonexistent/paired".into()),
            instance: "test".into(),
            leaving: watch::channel(false).0,
            clients: Default::default(),
            reloads: mpsc::unbounded_channel().0,
        })
    }

    /// The daemon `srv` becomes in a reload: built from its state as it
    /// goes through the memfd, with copies of its PTYs. `srv`'s panes
    /// stay frozen for as long as the guards live.
    async fn reloaded(srv: &Server) -> (Arc<Server>, Vec<impl Sized + use<>>) {
        let sessions = srv.hand_on();
        let panes: Vec<_> = srv.inner.lock().panes.values().cloned().collect();
        let mut still = Vec::new();
        for pane in &panes {
            still.push(pane.freeze().await);
        }
        let saved = srv.save(sessions, (-1, -1), Path::new("/s"), None).unwrap();
        let bytes = postcard::to_stdvec(&saved).unwrap();
        let saved: reload::Saved = postcard::from_bytes(&bytes).unwrap();
        let masters = saved.panes.iter().map(|(_, pane)| {
            // SAFETY: the fd of a pane that lives in `srv`.
            let fd = unsafe { std::os::fd::BorrowedFd::borrow_raw(pane.fd) };
            fd.try_clone_to_owned().unwrap()
        });
        let masters = masters.collect();
        let after = server();
        after.resume(saved, masters).unwrap();
        (after, still)
    }

    #[tokio::test]
    async fn sessions_come_back_as_they_were() {
        let srv = server();
        srv.start_session().unwrap();
        let a = srv.attach_new(80, 24).unwrap();
        srv.split(Some(a), SplitDir::Horizontal).unwrap();
        let b = srv.attach_new(100, 30).unwrap();
        srv.split(Some(b), SplitDir::Vertical).unwrap();
        srv.split(Some(b), SplitDir::Horizontal).unwrap();
        let c = srv.attach_new(80, 24).unwrap();
        let ids = [a, b, c].map(|window| session(&srv, window));
        // The third is detached already; the others have windows.
        srv.close_window(c);
        let shown = [a, b].map(|window| panes(&srv, window));
        let trees = |srv: &Server| {
            let inner = srv.inner.lock();
            let seen = inner.sessions.iter();
            seen.map(|(id, s)| (*id, s.tree.clone(), s.focused))
                .collect::<Vec<_>>()
        };

        let (after, _still) = reloaded(&srv).await;
        assert_eq!(trees(&after), trees(&srv));
        assert_eq!(after.status().panes, 6);
        assert_eq!(after.status().windows, 0);
        // All detached now: the one that was, first, so that a plain
        // `attach` takes a session a window showed until the reload.
        let detached = ids.map(|id| info(&after, id).detached);
        assert_eq!(detached, [Some(2), Some(3), Some(1)]);

        // Each is some window's: a new window gets a session of its own,
        // with numbers nothing had before.
        let new = after.attach_new(80, 24).unwrap();
        assert!(!ids.contains(&session(&after, new)));
        assert_eq!(session(&after, new), ids[2] + 1);
        assert_eq!(panes(&after, new)[0].0, 7);
        // The windows that come back show what they showed.
        let back = [
            after.join(ids[0], 80, 24).unwrap(),
            after.join(ids[1], 100, 30).unwrap(),
        ];
        assert_eq!(back.map(|window| panes(&after, window)), shown);
        assert_eq!(info(&after, ids[0]).detached, None);
        // And a detach after the reload is the latest one.
        after.close_window(back[0]);
        assert_eq!(info(&after, ids[0]).detached, Some(4));
    }

    #[tokio::test]
    async fn a_reloaded_pane_is_the_same_shell() {
        let srv = server();
        srv.start_session().unwrap();
        let pane = srv.inner.lock().panes[&1].clone();
        pane.write(b"before\n".to_vec());
        for _ in 0..300 {
            if pane.text().contains("before\nbefore") && pane.flushed() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let (after, _still) = reloaded(&srv).await;
        let taken = after.inner.lock().panes[&1].clone();
        assert_eq!(taken.pid(), pane.pid());
        assert_eq!(taken.text(), pane.text());
        taken.write(b"after\n".to_vec());
        for _ in 0..300 {
            if taken.text().contains("after\nafter") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(taken.text().contains("before\nbefore\nafter\nafter"));
    }

    #[tokio::test]
    async fn a_window_of_its_own_is_not_reloaded() {
        let mut srv = server();
        Arc::get_mut(&mut srv).unwrap().standalone = true;
        srv.start_session().unwrap();
        let mut ask = Ask {
            force: true,
            wr: Box::new(tokio::io::sink()),
        };
        let paths = Paths::new(Some("/s".into()));
        let why = reload(&srv, (-1, -1), &paths, None, &mut ask).await;
        assert!(why.to_string().contains("belongs to one window"), "{why}");
        // Nothing was sent away for it.
        assert!(!*srv.leaving.borrow());
    }

    /// What a window shows: pane, columns, rows.
    fn panes(srv: &Server, window: WindowId) -> Vec<(PaneId, u16, u16)> {
        let layout = srv.layout(View::Window(window));
        layout
            .panes
            .iter()
            .map(|r| (r.id, r.cols, r.rows))
            .collect()
    }

    fn session(srv: &Server, window: WindowId) -> SessionId {
        srv.inner.lock().resolve(Some(window)).unwrap()
    }

    fn info(srv: &Server, id: SessionId) -> SessionInfo {
        srv.sessions().into_iter().find(|s| s.id == id).unwrap()
    }

    fn guard(srv: &Arc<Server>, window: WindowId) -> WindowGuard {
        WindowGuard {
            srv: srv.clone(),
            window,
        }
    }

    #[tokio::test]
    async fn each_window_gets_a_session_of_its_own() {
        let srv = server();
        srv.start_session().unwrap();
        // The first window takes the shell the daemon started with.
        let a = srv.attach_new(80, 24).unwrap();
        assert_eq!(panes(&srv, a), [(1, 80, 24)]);
        let b = srv.attach_new(100, 30).unwrap();
        assert_ne!(session(&srv, a), session(&srv, b));
        assert_eq!(panes(&srv, b), [(2, 100, 30)]);
        srv.resize(Some(b), 60, 20).unwrap();
        srv.split(Some(b), SplitDir::Horizontal).unwrap();
        assert_eq!(panes(&srv, a), [(1, 80, 24)], "the other window's layout");
        assert_eq!(panes(&srv, b).len(), 2);
        assert_eq!(srv.layout(View::Window(b)).focused, Some(3));
        assert_eq!(srv.layout(View::Window(a)).focused, Some(1));
        let ids = |w| -> Vec<_> {
            let inner = srv.inner.lock();
            let session = inner.resolve(Some(w)).unwrap();
            inner.session_panes(session).iter().map(|p| p.id).collect()
        };
        assert_eq!(ids(a), [1]);
        assert_eq!(ids(b), [3, 2], "focused first");
    }

    #[tokio::test]
    async fn a_session_ends_alone_and_its_window_gets_nothing_else() {
        let srv = server();
        let a = srv.attach_new(80, 24).unwrap();
        let b = srv.attach_new(80, 24).unwrap();
        srv.remove_pane(srv.pane(Some(a), None).unwrap().id);
        assert!(
            srv.layout(View::Window(a)).panes.is_empty(),
            "its windows close"
        );
        assert_eq!(panes(&srv, b).len(), 1);
        // Input still on its way from the closed window goes nowhere.
        assert!(srv.pane(Some(a), None).is_err());
        assert!(srv.split(Some(a), SplitDir::Vertical).is_err());
        assert_eq!(panes(&srv, b).len(), 1);
        // ctl finds the session that is left.
        assert_eq!(srv.pane(None, None).unwrap().id, 2);
    }

    #[tokio::test]
    async fn closed_windows_leave_their_sessions_running() {
        let srv = server();
        let a = srv.attach_new(80, 24).unwrap();
        let guard_a = guard(&srv, a);
        let b = srv.attach_new(80, 24).unwrap();
        let guard_b = guard(&srv, b);
        let (sa, sb) = (session(&srv, a), session(&srv, b));
        assert_eq!(srv.status().windows, 2);
        drop(guard_b);
        drop(guard_a);
        let all = srv.sessions();
        assert_eq!(all.len(), 2);
        assert!(all.iter().all(|s| s.windows == 0 && s.panes == 1));
        let last = all.iter().max_by_key(|s| s.detached).unwrap();
        assert_eq!(last.id, sa, "detached last");
        // A new window does not take a detached session.
        let c = srv.attach_new(80, 24).unwrap();
        assert!(![sa, sb].contains(&session(&srv, c)));
        let joined = srv.join(sb, 90, 30).unwrap();
        assert_eq!((info(&srv, sb).windows, info(&srv, sb).detached), (1, None));
        assert_eq!(panes(&srv, joined), [(2, 90, 30)]);
        assert!(srv.join(99, 80, 24).is_err());
        assert_eq!(srv.status().windows, 2, "c and the join");
    }

    #[tokio::test]
    async fn only_what_was_asked_for_is_ended() {
        use proto::Ending;
        let srv = server();
        let a = srv.attach_new(80, 24).unwrap();
        let b = srv.attach_new(80, 24).unwrap();
        srv.split(Some(b), SplitDir::Vertical).unwrap();
        let (sa, sb) = (session(&srv, a), session(&srv, b));
        srv.close_window(b);
        assert_eq!(srv.end(99, true, true), Ending::Unknown);
        // A window shows it, whatever runs there.
        assert_eq!(srv.end(sa, true, false), Ending::Shown);
        // cat is no shell at its prompt.
        let Ending::Running(panes) = srv.end(sb, false, false) else {
            panic!("not kept");
        };
        assert_eq!(panes.len(), 2);
        assert_eq!(panes[0].running[0].name, "cat");
        assert_eq!(panes[0].dir.as_deref(), Some("/"));
        assert_eq!(srv.sessions().len(), 2, "both kept");
        // With all its panes, and no other session.
        assert_eq!(srv.end(sb, true, false), Ending::Ended(panes));
        assert_eq!(srv.status().panes, 1);
        assert_eq!(detailed(&srv), [sa]);
        assert!(matches!(srv.end(sa, true, true), Ending::Ended(_)));
        assert!(srv.layout(View::Window(a)).panes.is_empty(), "it closes");
        assert!(srv.details().is_empty());
    }

    /// The sessions there are, by what `details` says of them.
    fn detailed(srv: &Server) -> Vec<SessionId> {
        srv.details().iter().map(|s| s.id).collect()
    }

    #[tokio::test]
    async fn a_window_outlives_its_session() {
        let srv = server();
        let a = srv.attach_new(80, 24).unwrap();
        let window = guard(&srv, a);
        srv.remove_pane(1);
        assert!(srv.sessions().is_empty());
        drop(window);
        assert_eq!(srv.status().windows, 0);
    }

    /// `owlterm attach` typed in `pane`, as its shell would run it: in
    /// the foreground. Each pane runs cat, which leads its own group; the
    /// attach is cat itself (`idle`) or no process of the pane.
    fn attach_in(
        srv: &Server,
        pane: PaneId,
        target: Option<SessionId>,
        idle: bool,
    ) -> Result<Option<(SessionId, bool)>> {
        let cat = srv.pane(None, Some(pane)).unwrap().pid();
        srv.switch(pane, target, cat, if idle { cat } else { 0 })
    }

    #[tokio::test]
    async fn attach_in_a_pane_switches_its_window() {
        let srv = server();
        let a = srv.attach_new(80, 24).unwrap();
        let b = srv.attach_new(100, 30).unwrap();
        let (sa, sb) = (session(&srv, a), session(&srv, b));
        drop(guard(&srv, b));
        // Not in the foreground: typed elsewhere, as in a program started
        // from the pane. Nothing switches.
        assert_eq!(srv.switch(1, None, 1, 1).unwrap(), None);
        assert_eq!(session(&srv, a), sa);
        assert_eq!(srv.switch(99, None, 1, 1).unwrap(), None, "a pane gone");
        let (now, idle) = attach_in(&srv, 1, None, false).unwrap().unwrap();
        assert_eq!((now, idle), (sb, false));
        assert_eq!(session(&srv, a), sb);
        assert_eq!(panes(&srv, a), [(2, 80, 24)], "at the window's size");
        assert_eq!(info(&srv, sa).windows, 0);
        assert!(info(&srv, sa).detached.is_some());
        assert_eq!((info(&srv, sb).windows, info(&srv, sb).detached), (1, None));
        // Back by id; to the shown session, or one that is not there, no.
        assert!(attach_in(&srv, 2, Some(sb), false).is_err());
        assert!(attach_in(&srv, 2, Some(99), false).is_err());
        assert_eq!(
            attach_in(&srv, 2, Some(sa), true).unwrap().unwrap(),
            (sa, true)
        );
        assert_eq!(panes(&srv, a), [(1, 80, 24)]);
        // A pane no window shows: the attach needs a window.
        assert_eq!(attach_in(&srv, 2, Some(sa), false).unwrap(), None);
    }

    #[tokio::test]
    async fn a_visit_goes_to_the_window_it_was_typed_in() {
        use proto::Visiting;
        let srv = server();
        let place = proto::Place {
            addr: "192.0.2.1:7271".parse().unwrap(),
            cert: "/c".into(),
            token: None,
            token_file: "/t".into(),
            session: None,
            host: None,
        };
        let a = srv.attach_new(80, 24).unwrap();
        let cat = srv.pane(None, Some(1)).unwrap().pid();
        // Two windows on one session, the first used last.
        let b = srv.join(session(&srv, a), 80, 24).unwrap();
        srv.touch(Some(b));
        srv.touch(Some(a));
        assert_eq!(srv.visit(1, cat, place.clone()), Visiting::OldWindow);
        srv.can_visit(a);
        let mut sent = srv.visits.subscribe();
        assert_eq!(srv.visit(1, cat, place.clone()), Visiting::Here);
        assert_eq!(sent.try_recv().unwrap(), (a, place.clone()));
        // It still counts as showing its session.
        assert_eq!(info(&srv, session(&srv, a)).windows, 2);
        // Not in the foreground, no such pane, no window on it.
        assert_eq!(srv.visit(1, 1, place.clone()), Visiting::NoWindow);
        assert_eq!(srv.visit(9, cat, place.clone()), Visiting::NoWindow);
        srv.close_window(a);
        srv.close_window(b);
        assert_eq!(srv.visit(1, cat, place), Visiting::NoWindow);
        assert!(sent.try_recv().is_err());
    }

    #[tokio::test]
    async fn the_session_left_ends_only_when_still_alone() {
        let srv = server();
        let a = srv.attach_new(80, 24).unwrap();
        let b = srv.attach_new(80, 24).unwrap();
        let (sa, sb) = (session(&srv, a), session(&srv, b));
        drop(guard(&srv, b));
        attach_in(&srv, 1, Some(sb), true).unwrap();
        // Shown again meanwhile: it stays.
        attach_in(&srv, 2, None, true).unwrap();
        assert_eq!(session(&srv, a), sa);
        srv.end_left(1);
        assert!(srv.pane(None, Some(1)).is_ok());
        // Alone: it ends.
        attach_in(&srv, 1, Some(sb), true).unwrap();
        srv.end_left(1);
        assert!(srv.pane(None, Some(1)).is_err());
        assert_eq!(srv.sessions().len(), 1);
    }

    #[tokio::test]
    async fn copy_takes_only_its_own_sessions_selection() {
        let srv = server();
        let a = srv.attach_new(80, 24).unwrap();
        let b = srv.attach_new(80, 24).unwrap();
        let pane = srv.pane(Some(a), None).unwrap();
        // cat's terminal echoes it.
        pane.write(b"secret\n".to_vec());
        for _ in 0..100 {
            if pane.text().contains("secret") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        pane.select(SelectionType::Semantic, 1, 0, false);
        assert_eq!(srv.selection_text(Some(a)).as_deref(), Some("secret"));
        assert_eq!(srv.selection_text(Some(b)), None, "another window's copy");
    }

    #[test]
    fn panes_start_where_asked_or_at_home() {
        let (here, home) = (Path::new("/usr"), Some(PathBuf::from("/tmp")));
        let dir = |asked: Option<&str>, standalone| {
            pane_dir(
                asked.map(PathBuf::from),
                standalone,
                Some(here),
                home.clone(),
            )
        };
        assert_eq!(dir(Some("/var"), false), Path::new("/var"));
        assert_eq!(dir(Some("/var"), true), Path::new("/var"));
        // A window's own daemon stays where the window was opened.
        assert_eq!(dir(None, true), here);
        // A shared one does not.
        assert_eq!(dir(None, false), Path::new("/tmp"));
        // What the command line named from there is still found.
        assert_eq!(named_from("./run", here), "/usr/./run");
        assert_eq!(named_from("bin/sh", here), "/usr/bin/sh");
        assert_eq!(named_from("/bin/sh", here), "/bin/sh");
        assert_eq!(named_from("fish", here), "fish");
        let gone = Some(PathBuf::from("/nonexistent/home"));
        assert_eq!(pane_dir(None, false, Some(here), gone), Path::new("/"));
        assert_eq!(pane_dir(None, true, None, None), Path::new("/"));
    }

    #[tokio::test]
    async fn one_daemon_at_a_time_claims_a_socket() {
        let dir = std::env::temp_dir().join(format!("owlterm-claim-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let paths = Paths::new(Some(dir.join("o.sock")));
        let short = Duration::from_millis(100);
        let first = claim(&paths, short).await.unwrap();
        // Held, and nobody listens: its holder is starting or leaving.
        let waited = claim(&paths, short).await.unwrap_err();
        assert!(waited.to_string().contains("does not answer"), "{waited}");
        // Held, and its holder listens.
        let listener = UnixListener::bind(&paths.socket).unwrap();
        let taken = claim(&paths, short).await.unwrap_err();
        assert!(taken.to_string().contains("already listening"), "{taken}");
        // The holder goes while the next one waits: that one gets it.
        drop(listener);
        std::fs::remove_file(&paths.socket).unwrap();
        let leaving = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(60)).await;
            drop(first);
        });
        claim(&paths, Duration::from_secs(5)).await.unwrap();
        leaving.await.unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn a_pane_too_small_is_not_split() {
        let srv = server();
        let a = srv.attach_new(4, 2).unwrap();
        assert!(srv.split(Some(a), SplitDir::Horizontal).is_err());
        assert!(srv.split(Some(a), SplitDir::Vertical).is_err());
        assert_eq!(panes(&srv, a).len(), 1);
        srv.resize(Some(a), 5, 3).unwrap();
        srv.split(Some(a), SplitDir::Horizontal).unwrap();
        assert_eq!(panes(&srv, a), [(1, 2, 3), (2, 2, 3)]);
        // A window shrunk after the split: its panes keep two columns.
        srv.resize(Some(a), 2, 2).unwrap();
        assert_eq!(panes(&srv, a), [(1, 2, 2), (2, 2, 2)]);
    }

    #[tokio::test]
    async fn window_sizes_are_kept_in_bounds() {
        let srv = server();
        let size = |w| {
            (
                srv.layout(View::Window(w)).cols,
                srv.layout(View::Window(w)).rows,
            )
        };
        let a = srv.attach_new(u16::MAX, u16::MAX).unwrap();
        assert_eq!(size(a), (proto::MAX_COLS, proto::MAX_ROWS));
        srv.resize(Some(a), 0, 0).unwrap();
        assert_eq!(size(a), (2, 2));
        srv.resize(Some(a), u16::MAX, 30).unwrap();
        assert_eq!(size(a), (proto::MAX_COLS, 30));
        let joined = srv.join(session(&srv, a), 40, u16::MAX).unwrap();
        assert_eq!(size(joined), (40, proto::MAX_ROWS));
    }

    type Pipe = (mpsc::Sender<Out>, tokio::io::DuplexStream);

    /// A connection's writer on one end of a pipe: where to queue what it
    /// sends, and where that arrives. The client is one from before
    /// `Foreground`, sent layouts and screens only.
    fn writing(srv: &Arc<Server>) -> Pipe {
        writing_to(srv, proto::WATCH)
    }

    /// Like `writing`, for a client that speaks protocol `version`.
    fn writing_to(srv: &Arc<Server>, version: u16) -> Pipe {
        let (ours, theirs) = tokio::io::duplex(1 << 16);
        let (tx, rx) = mpsc::channel(MAX_ANSWERS);
        tokio::spawn(writer(srv.clone(), Box::new(theirs), rx, version));
        (tx, ours)
    }

    async fn next(rd: &mut tokio::io::DuplexStream) -> ServerMsg {
        let read = proto::read_msg(rd);
        let msg = tokio::time::timeout(Duration::from_secs(5), read).await;
        msg.expect("a frame in time").unwrap().expect("a frame")
    }

    /// A client's end of a connection that is served, after the handshake.
    async fn connected(srv: &Arc<Server>, from: Option<IpAddr>) -> tokio::io::DuplexStream {
        let (mut client, theirs) = tokio::io::duplex(1 << 16);
        let (rd, wr) = tokio::io::split(theirs);
        tokio::spawn(handle(srv.clone(), Box::new(rd), Box::new(wr), from));
        Bootstrap::OURS.write(&mut client).await.unwrap();
        client.write_u8(Request::Session as u8).await.unwrap();
        let hello = ClientMsg::Hello {
            token: Some(srv.token.clone()),
        };
        proto::write_msg(&mut client, &hello).await.unwrap();
        Bootstrap::read(&mut client).await.unwrap();
        assert!(matches!(next(&mut client).await, ServerMsg::Welcome));
        client
    }

    #[tokio::test]
    async fn a_panic_in_one_task_does_not_lock_out_the_others() {
        let srv = server();
        let window = srv.attach_new(80, 24).unwrap();
        let pane = srv.pane(Some(window), None).unwrap();
        let (theirs, held) = (srv.clone(), pane.clone());
        let panicked = tokio::spawn(async move {
            let _inner = theirs.inner.lock();
            held.while_locked(|| panic!("on purpose"));
        });
        assert!(panicked.await.is_err());
        assert_eq!(srv.status().panes, 1);
        assert_eq!(pane.size(), (80, 24));
        // And a client is served.
        let mut client = connected(&srv, None).await;
        proto::write_msg(&mut client, &ClientMsg::List)
            .await
            .unwrap();
        assert!(matches!(next(&mut client).await, ServerMsg::Panes(p) if p.len() == 1));
    }

    #[tokio::test]
    async fn a_client_that_does_not_read_is_not_read_from() {
        const MANY: usize = 100_000;
        let srv = server();
        let (mut rd, mut wr) = tokio::io::split(connected(&srv, None).await);
        let asked = std::sync::atomic::AtomicUsize::new(0);
        let ask = async {
            while asked.load(Ordering::Relaxed) < MANY {
                proto::write_msg(&mut wr, &ClientMsg::Ping).await.unwrap();
                asked.fetch_add(1, Ordering::Relaxed);
            }
        };
        tokio::pin!(ask);
        let held = tokio::time::timeout(Duration::from_secs(2), &mut ask).await;
        assert!(held.is_err(), "took {MANY} requests without an answer read");
        // Once it reads, it gets every answer.
        let answers = async {
            for _ in 0..MANY {
                let answer = proto::read_msg(&mut rd).await.unwrap();
                assert!(matches!(answer, Some(ServerMsg::Pong)));
            }
        };
        let both = async { tokio::join!(ask, answers) };
        let done = tokio::time::timeout(Duration::from_secs(30), both).await;
        done.expect("every answer");
    }

    /// What a client gets that asks the daemon to stop, over QUIC or the
    /// local socket, and whether the daemon does.
    async fn asked_to_stop(quic: bool) -> (ServerMsg, bool) {
        let srv = server();
        // As the daemon does: without a receiver nothing is sent.
        let stopping = srv.shutdown.subscribe();
        let from = quic.then_some(IpAddr::from([192, 0, 2, 1]));
        let mut client = connected(&srv, from).await;
        let stop = ClientMsg::Shutdown;
        proto::write_msg(&mut client, &stop).await.unwrap();
        let answer = next(&mut client).await;
        if matches!(answer, ServerMsg::Pong) {
            // That was its last word: the daemon stops once it is out.
            let end = proto::read_msg::<_, ServerMsg>(&mut client).await;
            assert!(matches!(end, Ok(None)), "{end:?}");
        } else {
            // Refused, the connection goes on.
            proto::write_msg(&mut client, &ClientMsg::Ping)
                .await
                .unwrap();
            assert!(matches!(next(&mut client).await, ServerMsg::Pong));
        }
        (answer, *stopping.borrow())
    }

    #[tokio::test]
    async fn only_local_clients_stop_the_daemon() {
        let (answer, stops) = asked_to_stop(false).await;
        assert!(matches!(answer, ServerMsg::Pong), "{answer:?}");
        assert!(stops);
        let (answer, stops) = asked_to_stop(true).await;
        assert!(matches!(answer, ServerMsg::Error(_)), "{answer:?}");
        assert!(!stops);
    }

    #[tokio::test]
    async fn watching_a_session_leaves_it_as_it_is() {
        let srv = server();
        let a = srv.attach_new(100, 30).unwrap();
        let session = session(&srv, a);
        drop(guard(&srv, a));
        let before = srv.sessions();
        assert!(before[0].detached.is_some(), "to see that it stays so");

        assert_eq!(srv.watched(None).unwrap(), session);
        assert_eq!(srv.watched(Some(session)).unwrap(), session);
        assert!(srv.watched(Some(session + 1)).is_err());
        let (tx, mut rd) = writing(&srv);
        tx.try_send(Out::Show(View::Session(session))).unwrap();
        let ServerMsg::Layout(layout) = next(&mut rd).await else {
            panic!("a layout first");
        };
        assert_eq!((layout.cols, layout.rows), (100, 30));
        let ServerMsg::Screen(screen) = next(&mut rd).await else {
            panic!("then the screen");
        };
        assert_eq!((screen.cols, screen.rows), (100, 30));
        // Nothing of the session changed: no size, no window, no order.
        assert_eq!(srv.sessions(), before);
        assert_eq!(srv.status().windows, 0);
    }

    #[tokio::test]
    async fn the_foreground_job_goes_to_clients_that_know_it() {
        let srv = server();
        let a = srv.attach_new(80, 24).unwrap();
        let pane = panes(&srv, a)[0].0;
        // Until the pane has looked, which takes output, it names none.
        let (tx, mut rd) = writing_to(&srv, proto::FOREGROUND);
        tx.try_send(Out::Show(View::Window(a))).unwrap();
        assert!(matches!(next(&mut rd).await, ServerMsg::Layout(_)));
        assert!(matches!(next(&mut rd).await, ServerMsg::Screen(_)));
        let ServerMsg::Foreground { pane: of, programs } = next(&mut rd).await else {
            panic!("the job after the first screen");
        };
        assert_eq!((of, programs), (pane, Vec::new()));
        // cat echoes, which is output: the pane looks, and the change is
        // sent though the job is the same.
        srv.pane(None, Some(pane)).unwrap().write(b"x\n".to_vec());
        let programs = loop {
            if let ServerMsg::Foreground { programs, .. } = next(&mut rd).await {
                break programs;
            }
        };
        let cat = proto::Program {
            name: "cat".into(),
            args: Vec::new(),
        };
        assert_eq!(programs, [cat]);

        // An older client is sent none: it could not read the frame.
        let (tx, mut rd) = writing(&srv);
        tx.try_send(Out::Show(View::Window(a))).unwrap();
        assert!(matches!(next(&mut rd).await, ServerMsg::Layout(_)));
        assert!(matches!(next(&mut rd).await, ServerMsg::Screen(_)));
        tx.try_send(Out::Msg(ServerMsg::Pong)).unwrap();
        // The terminal has echoed the line; what cat prints may come only
        // now, and bring another screen.
        loop {
            match next(&mut rd).await {
                ServerMsg::Screen(_) => {}
                ServerMsg::Pong => break,
                other => panic!("{other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn a_copy_goes_to_the_windows_of_its_session() {
        let srv = server();
        let a = srv.attach_new(80, 24).unwrap();
        let b = srv.attach_new(80, 24).unwrap();
        let also_a = srv.join(session(&srv, a), 80, 24).unwrap();
        let pane_of = |w| panes(&srv, w)[0].0;
        assert!(srv.shows(a, pane_of(a)) && srv.shows(also_a, pane_of(a)));
        assert!(!srv.shows(b, pane_of(a)) && !srv.shows(a, pane_of(b)));
        assert!(!srv.shows(a, 99) && !srv.shows(99, pane_of(a)));

        // One writer per window, and one that only watches a's session.
        let mut ends = Vec::new();
        let watched = View::Session(session(&srv, a));
        for view in [
            View::Window(a),
            View::Window(b),
            View::Window(also_a),
            watched,
        ] {
            let (tx, mut rd) = writing(&srv);
            tx.try_send(Out::Show(view)).unwrap();
            // Its layout and screen come first: it is subscribed by now.
            assert!(matches!(next(&mut rd).await, ServerMsg::Layout(_)));
            assert!(matches!(next(&mut rd).await, ServerMsg::Screen(_)));
            ends.push((tx, rd));
        }
        srv.clipboard.send((pane_of(a), "secret".into())).unwrap();
        srv.clipboard.send((pane_of(b), "other".into())).unwrap();
        // The first copy a window is sent is the one of its own session.
        let mut first_copy = Vec::new();
        for (_, rd) in &mut ends[..3] {
            first_copy.push(loop {
                if let ServerMsg::Clipboard(text) = next(rd).await {
                    break text;
                }
            });
        }
        assert_eq!(first_copy, ["secret", "other", "secret"]);
        // And one that only watches is sent none.
        let (tx, rd) = &mut ends[3];
        tx.try_send(Out::Msg(ServerMsg::Pong)).unwrap();
        loop {
            match next(rd).await {
                ServerMsg::Clipboard(text) => panic!("a watcher was sent {text:?}"),
                ServerMsg::Pong => break,
                _ => {}
            }
        }
    }

    #[tokio::test]
    async fn activity_is_output_and_outlasts_the_pane() {
        let srv = server();
        let window = srv.attach_new(80, 24).unwrap();
        let pane = srv.pane(Some(window), None).unwrap();
        let (id, before) = srv.activity(Some(window), None).unwrap();
        assert_eq!((id, before), (pane.id, Some(0)), "cat has said nothing");
        // What a window does to the view is no output.
        pane.apply(bindings::Action::ToggleVi);
        pane.apply(bindings::Action::ToggleVi);
        pane.select(SelectionType::Simple, 0, 0, false);
        assert_eq!(srv.activity(None, Some(id)).unwrap(), (id, before));
        // The echo of what is typed is.
        pane.write(b"x\n".to_vec());
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while srv.activity(None, Some(id)).unwrap().1 == before {
            assert!(std::time::Instant::now() < deadline, "no output counted");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // A pane that ended is known from one that never was.
        srv.remove_pane(id);
        assert_eq!(srv.activity(None, Some(id)).unwrap(), (id, None));
        let never = srv.activity(None, Some(id + 1)).unwrap_err();
        assert_eq!(never.to_string(), format!("no pane {}", id + 1));
    }

    #[tokio::test]
    async fn a_link_to_open_goes_to_clients_that_know_it() {
        let srv = server();
        let open = || Out::Msg(ServerMsg::Open("https://a.b".into()));
        let (tx, mut rd) = writing_to(&srv, proto::OPEN);
        tx.try_send(open()).unwrap();
        assert!(matches!(next(&mut rd).await, ServerMsg::Open(target) if target == "https://a.b"));
        // An older one could not read the message: it is sent the next.
        let (tx, mut rd) = writing_to(&srv, proto::OPEN - 1);
        tx.try_send(open()).unwrap();
        tx.try_send(Out::Msg(ServerMsg::Pong)).unwrap();
        assert!(matches!(next(&mut rd).await, ServerMsg::Pong));
    }

    #[tokio::test]
    async fn a_reply_too_large_becomes_an_error() {
        let srv = server();
        let (tx, mut rd) = writing(&srv);
        let text = "x".repeat(17 << 20);
        tx.try_send(Out::Msg(ServerMsg::Text { pane: 1, text }))
            .unwrap();
        tx.try_send(Out::Msg(ServerMsg::Pong)).unwrap();
        assert!(matches!(next(&mut rd).await, ServerMsg::Error(e) if e.contains("too large")));
        assert!(
            matches!(next(&mut rd).await, ServerMsg::Pong),
            "the connection goes on"
        );
    }

    #[tokio::test]
    async fn ctl_goes_to_the_window_used_last() {
        let srv = server();
        let a = srv.attach_new(80, 24).unwrap();
        let b = srv.attach_new(80, 24).unwrap();
        assert_eq!(srv.pane(None, None).unwrap().id, 2, "attached last");
        srv.touch(Some(a));
        assert_eq!(srv.pane(None, None).unwrap().id, 1);
        srv.touch(None);
        assert_eq!(srv.pane(None, None).unwrap().id, 1);
        assert!(info(&srv, session(&srv, a)).active);
        assert!(!info(&srv, session(&srv, b)).active);
    }
}
