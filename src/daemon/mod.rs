//! The daemon owns every PTY, the terminal state and the tiling layouts,
//! one per session. Clients (UI or ctl) attach to a session over the Unix
//! socket or QUIC and only send input and receive snapshots.

mod bindings;
mod keys;
mod layout;
mod mouse;
mod pane;
mod search;
mod state;
mod xtversion;

use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixListener;
use tokio::sync::{broadcast, mpsc, watch};

use crate::proto::{
    self, Bootstrap, ClientMsg, Key, KeyAction, KeyInput, Layout, Mods, MouseAction, MouseButton,
    MouseInput, NamedKey, PaneId, PaneInfo, Request, ServerMsg, SessionId, SessionInfo, Status,
    TermConfig,
};
use crate::transport::{self, BoxRead, BoxWrite, Paths};
use alacritty_terminal::grid::Scroll;
use alacritty_terminal::selection::SelectionType;
use alacritty_terminal::term::TermMode;
use layout::Node;
use pane::{Pane, SpawnOpts};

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
}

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
    inner: Mutex<Inner>,
    /// Bumped on any change: pane output, layout, focus.
    changed: Arc<watch::Sender<u64>>,
    exited: mpsc::UnboundedSender<PaneId>,
    shutdown: watch::Sender<bool>,
    /// OSC 52 copies from any pane, for attached windows.
    clipboard: broadcast::Sender<pane::Copy>,
    shell: String,
    /// Where panes start.
    cwd: PathBuf,
    standalone: bool,
    token: String,
    /// Tells this daemon's panes from another's: panes get it as
    /// OWLTERM_DAEMON, `owlterm attach` typed in one sends it back.
    instance: String,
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
        let mut inner = self.inner.lock().unwrap();
        self.new_session(&mut inner, 80, 24)?;
        Ok(())
    }

    /// A new window: it takes a session no window has shown yet (the one
    /// a daemon starts with), or starts one.
    fn attach_new(&self, cols: u16, rows: u16) -> Result<WindowId> {
        let (cols, rows) = window_size(cols, rows);
        let mut inner = self.inner.lock().unwrap();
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
        let mut inner = self.inner.lock().unwrap();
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
        let mut inner = self.inner.lock().unwrap();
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
        let mut inner = self.inner.lock().unwrap();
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

    /// Ends the session `owlterm attach` left, if it is still that one
    /// pane and no window shows it.
    fn end_left(&self, pane: PaneId) {
        let inner = self.inner.lock().unwrap();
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
            let mut inner = self.inner.lock().unwrap();
            if let Some(shown) = inner.windows.get(&window) {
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
        let inner = self.inner.lock().unwrap();
        let shown = inner.windows.get(&window).map(|w| w.session);
        shown.is_some() && shown == inner.owner.get(&pane).copied()
    }

    /// The session a connection watches: the one it names, else the one
    /// ctl commands go to.
    fn watched(&self, session: Option<SessionId>) -> Result<SessionId> {
        let inner = self.inner.lock().unwrap();
        match session {
            Some(id) if inner.sessions.contains_key(&id) => Ok(id),
            Some(id) => bail!("no session {id}"),
            None => inner.resolve(None),
        }
    }

    fn layout(&self, view: View) -> Layout {
        let inner = self.inner.lock().unwrap();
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
        let mut inner = self.inner.lock().unwrap();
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
        let mut inner = self.inner.lock().unwrap();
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
        let mut inner = self.inner.lock().unwrap();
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
                    self.relayout(&mut inner, session);
                }
                None if inner.active == Some(session) => inner.active = None,
                None => {}
            }
        }
        let empty = inner.sessions.is_empty();
        drop(inner);
        self.bump_layout();
        if empty && self.standalone {
            let _ = self.shutdown.send(true);
        }
    }

    fn focus(&self, conn: Option<WindowId>, dir: proto::Direction) {
        let mut inner = self.inner.lock().unwrap();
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
        let mut inner = self.inner.lock().unwrap();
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
        let inner = self.inner.lock().unwrap();
        Status {
            panes: inner.panes.len() as u32,
            windows: inner.windows.len() as u32,
        }
    }

    /// Focuses a pane in its session.
    fn focus_pane(&self, id: PaneId) {
        let mut inner = self.inner.lock().unwrap();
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
                let inner = self.inner.lock().unwrap();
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
        let inner = self.inner.lock().unwrap();
        let session = inner.resolve(conn).ok()?;
        inner
            .session_panes(session)
            .iter()
            .find_map(|pane| pane.selection_text())
    }

    /// A pane by id, or the focused one of the connection's session.
    fn pane(&self, conn: Option<WindowId>, id: Option<PaneId>) -> Result<Arc<Pane>> {
        let inner = self.inner.lock().unwrap();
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

    fn list(&self) -> Vec<PaneInfo> {
        let inner = self.inner.lock().unwrap();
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
        let inner = self.inner.lock().unwrap();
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

pub async fn run(opts: DaemonOpts) -> Result<()> {
    // Claim the readiness fd first so no shell inherits it.
    let ready = crate::ready::take_from_env();
    // Everything named from the directory this was started in, made good
    // for any, before that directory is left.
    let launched_in = std::env::current_dir().ok();
    let paths = opts.paths.absolute()?;
    let opts_standalone = opts.standalone;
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
    let _lock = claim(&paths, CLAIM_TIMEOUT).await?;
    // A daemon from before the lock holds none.
    if tokio::net::UnixStream::connect(&paths.socket).await.is_ok() {
        bail!(
            "a daemon is already listening on {}",
            paths.socket.display()
        );
    }
    let _ = std::fs::remove_file(&paths.socket);
    let unix = UnixListener::bind(&paths.socket)
        .with_context(|| format!("binding {}", paths.socket.display()))?;
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&paths.socket, std::fs::Permissions::from_mode(0o600))?;
    }

    let token = random_hex();
    let quic = match opts
        .quic
        .map(|addr| (addr, transport::quic_server(addr, &paths)))
    {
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
    eprintln!("owlterm daemon: socket {}", paths.socket.display());

    let (exited_tx, mut exited_rx) = mpsc::unbounded_channel();
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let server = Arc::new(Server {
        inner: Mutex::new(Inner::new(command)),
        changed: Arc::new(watch::channel(0).0),
        clipboard: broadcast::channel(8).0,
        exited: exited_tx,
        shutdown: shutdown_tx,
        shell,
        cwd,
        standalone: opts.standalone,
        token,
        instance: random_hex(),
    });
    // The terminal lives here, with or without a UI: start one shell now.
    server.start_session()?;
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
            let srv = srv.clone();
            tokio::spawn(async move {
                let conn = match incoming.await {
                    Ok(c) => c,
                    Err(e) => return eprintln!("quic handshake failed: {e}"),
                };
                // Clients use one stream per connection.
                let Ok((send, recv)) = conn.accept_bi().await else {
                    return;
                };
                match handle(srv, Box::new(recv), Box::new(send), true).await {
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
                    if let Err(e) = handle(srv, Box::new(rd), Box::new(wr), false).await {
                        eprintln!("unix client: {e:#}");
                    }
                });
            }
            _ = tokio::signal::ctrl_c() => break,
            _ = terminate.recv() => break,
            _ = shutdown_rx.wait_for(|stop| *stop) => break,
        }
    }

    eprintln!("owlterm daemon: shutting down");
    for pane in server.inner.lock().unwrap().panes.values() {
        pane.hangup();
    }
    if let Some(ep) = quic {
        ep.close(0u32.into(), b"daemon shutdown");
    }
    let _ = std::fs::remove_file(&paths.socket);
    let _ = std::fs::remove_file(&paths.token);
    let _ = std::fs::remove_file(&paths.cert);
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

async fn handle(
    srv: Arc<Server>,
    mut rd: BoxRead,
    mut wr: BoxWrite,
    need_token: bool,
) -> Result<()> {
    // The bootstrap: the client's header and request, then ours back,
    // whatever it asked: it may not speak our framing.
    let peer = match Bootstrap::read(&mut rd).await {
        Ok(peer) => peer,
        Err(_) if need_token => bail!("not an owlterm client"),
        Err(_) => return Ok(()),
    };
    let request = Request::from_byte(rd.read_u8().await?);
    Bootstrap::OURS.write(&mut wr).await?;
    match request {
        // Pane counts and shutdowns are for the local user only.
        Some(Request::Status | Request::ShutdownIfIdle) if need_token => {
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
        Some(Request::Session) => {}
        None => bail!("unknown request"),
    }
    let Some(agreed) = Bootstrap::OURS.agree(&peer) else {
        wr.flush().await?;
        bail!("client speaks protocol {}", peer.range());
    };
    match proto::read_msg::<_, ClientMsg>(&mut rd).await? {
        Some(ClientMsg::Hello { token }) => {
            if need_token && token.as_deref() != Some(srv.token.as_str()) {
                proto::write_msg(&mut wr, &ServerMsg::Error("bad token".into())).await?;
                bail!("rejected client with a bad token");
            }
        }
        Some(_) => bail!("expected Hello"),
        None => return Ok(()),
    }
    proto::write_msg(&mut wr, &ServerMsg::Welcome).await?;

    let mut window: Option<WindowGuard> = None;
    // The window this connection shows, once it attached.
    let mut shown: Option<WindowId> = None;
    // Or it watches a session, and is no window.
    let mut watching = false;
    // A session `owlterm attach` left, ended once that command is gone.
    let mut left: Option<PaneId> = None;
    let mut grab: Option<Grab> = None;
    // Keys whose press owlterm took, so their releases are dropped too.
    let mut consumed: Vec<Key> = Vec::new();
    let (tx, rx) = mpsc::unbounded_channel::<Out>();
    let writer = tokio::spawn(writer(srv.clone(), wr, rx, agreed.version));

    while let Some(msg) = proto::read_msg::<_, ClientMsg>(&mut rd).await? {
        let reply = |m: ServerMsg| {
            tx.send(Out::Msg(m))
                .map_err(|_| anyhow::anyhow!("writer gone"))
        };
        let result: Result<()> = (|| {
            match msg {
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
                        tx.send(Out::Show(View::Window(id)))?;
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
                    tx.send(Out::Show(View::Window(id)))?;
                }
                ClientMsg::Watch { session } => {
                    if shown.is_some() || watching {
                        bail!("this connection shows a session already");
                    }
                    let id = srv.watched(session)?;
                    watching = true;
                    tx.send(Out::Show(View::Session(id)))?;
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
                            let copied = pane.apply(action);
                            srv.notify();
                            if let Some(text) = copied {
                                reply(ServerMsg::Clipboard(text))?;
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
                ClientMsg::Shutdown => {
                    let _ = srv.shutdown.send(true);
                    reply(ServerMsg::Pong)?;
                }
            }
            Ok(())
        })();
        if let Err(e) = result {
            let _ = tx.send(Out::Msg(ServerMsg::Error(format!("{e:#}"))));
        }
    }
    drop(tx);
    let _ = writer.await;
    if let Some(pane) = left {
        srv.end_left(pane);
    }
    Ok(())
}

/// 16 random bytes in hex.
fn random_hex() -> String {
    use rand::Rng;
    let bytes: [u8; 16] = rand::rng().random();
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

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
    mut rx: mpsc::UnboundedReceiver<Out>,
    version: u16,
) -> Result<()> {
    let mut changed = srv.changed.subscribe();
    let mut clipboard = srv.clipboard.subscribe();
    let mut view: Option<View> = None;
    let mut sent_layout: Option<Layout> = None;
    let mut sent_gen: HashMap<PaneId, u64> = HashMap::new();
    let mut sent_programs: HashMap<PaneId, Vec<proto::Program>> = HashMap::new();
    let mut last_sent: Option<tokio::time::Instant> = None;
    // A screen too large for a frame was reported once.
    let mut reported = false;
    loop {
        tokio::select! {
            out = rx.recv() => match out {
                Some(Out::Msg(m)) => {
                    // The client waits for an answer: it gets this one.
                    if let Some(size) = send(&mut wr, &m).await? {
                        let error = format!("the reply of {size} bytes is too large to send");
                        proto::write_msg(&mut wr, &ServerMsg::Error(error)).await?;
                    }
                    continue;
                }
                Some(Out::Show(shown)) => view = Some(shown),
                None => return Ok(()),
            },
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
            shell: "/bin/cat".into(),
            cwd: "/".into(),
            standalone: false,
            token: String::new(),
            instance: "test".into(),
        })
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
        srv.inner.lock().unwrap().resolve(Some(window)).unwrap()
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
            let inner = srv.inner.lock().unwrap();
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

    type Pipe = (mpsc::UnboundedSender<Out>, tokio::io::DuplexStream);

    /// A connection's writer on one end of a pipe: where to queue what it
    /// sends, and where that arrives. The client is one from before
    /// `Foreground`, sent layouts and screens only.
    fn writing(srv: &Arc<Server>) -> Pipe {
        writing_to(srv, proto::WATCH)
    }

    /// Like `writing`, for a client that speaks protocol `version`.
    fn writing_to(srv: &Arc<Server>, version: u16) -> Pipe {
        let (ours, theirs) = tokio::io::duplex(1 << 16);
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(writer(srv.clone(), Box::new(theirs), rx, version));
        (tx, ours)
    }

    async fn next(rd: &mut tokio::io::DuplexStream) -> ServerMsg {
        let read = proto::read_msg(rd);
        let msg = tokio::time::timeout(Duration::from_secs(5), read).await;
        msg.expect("a frame in time").unwrap().expect("a frame")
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
        tx.send(Out::Show(View::Session(session))).unwrap();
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
        tx.send(Out::Show(View::Window(a))).unwrap();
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
        tx.send(Out::Show(View::Window(a))).unwrap();
        assert!(matches!(next(&mut rd).await, ServerMsg::Layout(_)));
        assert!(matches!(next(&mut rd).await, ServerMsg::Screen(_)));
        tx.send(Out::Msg(ServerMsg::Pong)).unwrap();
        assert!(matches!(next(&mut rd).await, ServerMsg::Pong));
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
            tx.send(Out::Show(view)).unwrap();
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
        tx.send(Out::Msg(ServerMsg::Pong)).unwrap();
        loop {
            match next(rd).await {
                ServerMsg::Clipboard(text) => panic!("a watcher was sent {text:?}"),
                ServerMsg::Pong => break,
                _ => {}
            }
        }
    }

    #[tokio::test]
    async fn a_reply_too_large_becomes_an_error() {
        let srv = server();
        let (tx, mut rd) = writing(&srv);
        let text = "x".repeat(17 << 20);
        tx.send(Out::Msg(ServerMsg::Text { pane: 1, text }))
            .unwrap();
        tx.send(Out::Msg(ServerMsg::Pong)).unwrap();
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
