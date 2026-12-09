//! The daemon owns every PTY, the terminal state and the tiling layout.
//! Clients (UI or ctl) attach over the Unix socket or QUIC and only send
//! input and receive snapshots.

mod bindings;
mod keys;
mod layout;
mod mouse;
mod pane;
mod search;
mod xtversion;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixListener;
use tokio::sync::{broadcast, mpsc, watch};

use crate::proto::{
    self, Bootstrap, ClientMsg, Key, KeyAction, KeyInput, Layout, Mods, MouseAction, MouseButton,
    MouseInput, NamedKey, PaneId, PaneInfo, Request, ServerMsg, Status, TermConfig,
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

pub struct DaemonOpts {
    pub paths: Paths,
    pub quic: Option<SocketAddr>,
    pub shell: String,
    /// Runs in the first pane instead of the shell, if not empty.
    pub command: Vec<String>,
    /// Where panes start.
    pub cwd: Option<std::path::PathBuf>,
    /// Exit when the last pane closes or the last window detaches.
    pub standalone: bool,
}

struct Inner {
    panes: HashMap<PaneId, Arc<Pane>>,
    tree: Option<Node>,
    focused: Option<PaneId>,
    cols: u16,
    rows: u16,
    next_id: PaneId,
    /// The command for the next pane, used once.
    command: Option<Vec<String>>,
    /// From the last window to attach.
    config: TermConfig,
}

pub struct Server {
    inner: Mutex<Inner>,
    /// Bumped on any change: pane output, layout, focus.
    changed: Arc<watch::Sender<u64>>,
    exited: mpsc::UnboundedSender<PaneId>,
    shutdown: watch::Sender<bool>,
    /// OSC 52 copies from any pane, for attached windows.
    clipboard: broadcast::Sender<String>,
    shell: String,
    cwd: Option<std::path::PathBuf>,
    standalone: bool,
    /// Connections that attached a window.
    windows: std::sync::atomic::AtomicUsize,
    token: String,
}

/// Counts an attached window while it lives; a standalone daemon exits
/// with its last one.
struct WindowGuard(Arc<Server>);

impl WindowGuard {
    fn new(srv: Arc<Server>) -> Self {
        srv.windows.fetch_add(1, Ordering::Relaxed);
        Self(srv)
    }
}

impl Drop for WindowGuard {
    fn drop(&mut self) {
        if self.0.windows.fetch_sub(1, Ordering::Relaxed) == 1 && self.0.standalone {
            let _ = self.0.shutdown.send(true);
        }
    }
}

impl Server {
    fn bump_layout(&self) {
        self.changed.send_modify(|g| *g += 1);
    }

    fn spawn_pane(&self, inner: &mut Inner, cols: u16, rows: u16) -> Result<PaneId> {
        let id = inner.next_id;
        inner.next_id += 1;
        let argv = inner
            .command
            .take()
            .unwrap_or_else(|| vec![self.shell.clone()]);
        let opts = SpawnOpts {
            argv: &argv,
            cwd: self.cwd.as_deref(),
            cols,
            rows,
            clipboard: &self.clipboard,
            config: &inner.config,
        };
        let pane = Pane::spawn(id, opts, self.changed.clone(), self.exited.clone())?;
        inner.panes.insert(id, pane);
        Ok(id)
    }

    /// Makes sure there is at least one pane, as after start or after the
    /// last shell exited.
    fn ensure_pane(&self) -> Result<()> {
        let mut inner = self.inner.lock().unwrap();
        if inner.tree.is_none() {
            let (cols, rows) = (inner.cols, inner.rows);
            let id = self.spawn_pane(&mut inner, cols, rows)?;
            inner.tree = Some(Node::Leaf(id));
            inner.focused = Some(id);
            drop(inner);
            self.bump_layout();
        }
        Ok(())
    }

    /// Recomputes rectangles and resizes every PTY to match.
    fn relayout(&self, inner: &mut Inner) {
        if let Some(tree) = &inner.tree {
            for r in tree.rects(inner.cols, inner.rows) {
                if let Some(p) = inner.panes.get(&r.id) {
                    p.resize(r.cols, r.rows);
                }
            }
        }
    }

    fn layout(&self) -> Layout {
        let inner = self.inner.lock().unwrap();
        let panes = inner
            .tree
            .as_ref()
            .map(|t| t.rects(inner.cols, inner.rows))
            .unwrap_or_default();
        Layout {
            cols: inner.cols,
            rows: inner.rows,
            focused: inner.focused,
            panes,
        }
    }

    fn resize(&self, cols: u16, rows: u16) {
        let mut inner = self.inner.lock().unwrap();
        (inner.cols, inner.rows) = (cols.max(2), rows.max(2));
        self.relayout(&mut inner);
        drop(inner);
        self.bump_layout();
    }

    fn split(&self, dir: proto::SplitDir) -> Result<()> {
        self.ensure_pane()?;
        let mut inner = self.inner.lock().unwrap();
        let Some(target) = inner.focused else {
            bail!("no focused pane")
        };
        // Spawn at the future size so the shell starts with the right winsize.
        let mut probe = inner.tree.clone().unwrap();
        probe.split(target, PaneId::MAX, dir);
        let r = probe
            .rects(inner.cols, inner.rows)
            .into_iter()
            .find(|r| r.id == PaneId::MAX)
            .unwrap();
        let id = self.spawn_pane(&mut inner, r.cols, r.rows)?;
        inner.tree.as_mut().unwrap().split(target, id, dir);
        inner.focused = Some(id);
        self.relayout(&mut inner);
        drop(inner);
        self.bump_layout();
        Ok(())
    }

    fn remove_pane(&self, id: PaneId) {
        let mut inner = self.inner.lock().unwrap();
        let Some(pane) = inner.panes.remove(&id) else {
            return;
        };
        pane.hangup();
        inner.tree = inner.tree.take().and_then(|t| t.remove(id));
        if inner.focused == Some(id) {
            inner.focused = inner.tree.as_ref().map(Node::first_leaf);
        }
        self.relayout(&mut inner);
        let empty = inner.tree.is_none();
        drop(inner);
        self.bump_layout();
        if empty && self.standalone {
            let _ = self.shutdown.send(true);
        }
    }

    fn focus(&self, dir: proto::Direction) {
        let mut inner = self.inner.lock().unwrap();
        let (Some(tree), Some(from)) = (&inner.tree, inner.focused) else {
            return;
        };
        if let Some(next) = layout::neighbor(&tree.rects(inner.cols, inner.rows), from, dir) {
            inner.focused = Some(next);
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
        Status {
            panes: self.inner.lock().unwrap().panes.len() as u32,
            windows: self.windows.load(Ordering::Relaxed) as u32,
        }
    }

    fn focus_pane(&self, id: PaneId) {
        let mut inner = self.inner.lock().unwrap();
        if inner.focused != Some(id) && inner.panes.contains_key(&id) {
            inner.focused = Some(id);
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
        let Ok(pane) = self.pane(Some(pane_id)) else {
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
            // One selection at a time, so copying has a single source.
            let others: Vec<_> = self.inner.lock().unwrap().panes.values().cloned().collect();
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

    /// The selected text, from the focused pane or else any other.
    fn selection_text(&self) -> Option<String> {
        let inner = self.inner.lock().unwrap();
        let focused = inner.focused.and_then(|id| inner.panes.get(&id));
        focused
            .into_iter()
            .chain(inner.panes.values())
            .find_map(|pane| pane.selection_text())
    }

    fn pane(&self, id: Option<PaneId>) -> Result<Arc<Pane>> {
        let inner = self.inner.lock().unwrap();
        let id = id.or(inner.focused).context("no panes")?;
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
                PaneInfo {
                    id: p.id,
                    cols,
                    rows,
                    title: p.title(),
                    focused: inner.focused == Some(p.id),
                }
            })
            .collect();
        out.sort_by_key(|p| p.id);
        out
    }
}

pub async fn run(opts: DaemonOpts) -> Result<()> {
    // Claim the readiness fd first so no shell inherits it.
    let ready = crate::ready::take_from_env();
    let paths = opts.paths;
    let opts_standalone = opts.standalone;
    paths.ensure_dir()?;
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

    let token = {
        use rand::Rng;
        let bytes: [u8; 16] = rand::rng().random();
        bytes.iter().map(|b| format!("{b:02x}")).collect::<String>()
    };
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
        inner: Mutex::new(Inner {
            panes: HashMap::new(),
            tree: None,
            focused: None,
            cols: 80,
            rows: 24,
            next_id: 1,
            command: (!opts.command.is_empty()).then_some(opts.command),
            config: TermConfig::default(),
        }),
        changed: Arc::new(watch::channel(0).0),
        clipboard: broadcast::channel(8).0,
        exited: exited_tx,
        shutdown: shutdown_tx,
        shell: opts.shell,
        cwd: opts.cwd,
        standalone: opts.standalone,
        windows: Default::default(),
        token,
    });
    // The terminal lives here, with or without a UI: start one shell now.
    server.ensure_pane()?;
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
        // A standalone instance has a directory of its own.
        if let Some(dir) = paths.socket.parent() {
            let _ = std::fs::remove_dir(dir);
        }
    }
    Ok(())
}

#[derive(Debug)]
enum Out {
    Msg(ServerMsg),
    Attach,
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
    if Bootstrap::OURS.agree(&peer).is_none() {
        wr.flush().await?;
        bail!("client speaks protocol {}", peer.range());
    }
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
    let mut grab: Option<Grab> = None;
    // Keys whose press owlterm took, so their releases are dropped too.
    let mut consumed: Vec<Key> = Vec::new();
    let (tx, rx) = mpsc::unbounded_channel::<Out>();
    let writer = tokio::spawn(writer(srv.clone(), wr, rx));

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
                ClientMsg::Attach { cols, rows } => {
                    window.get_or_insert_with(|| WindowGuard::new(srv.clone()));
                    srv.ensure_pane()?;
                    srv.resize(cols, rows);
                    tx.send(Out::Attach)?;
                }
                ClientMsg::Resize { cols, rows } => srv.resize(cols, rows),
                ClientMsg::Input { pane, data } => srv.pane(pane)?.write(data),
                ClientMsg::Key(input) => {
                    let pane = srv.pane(None)?;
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
                ClientMsg::Split(dir) => srv.split(dir)?,
                ClientMsg::Focus(dir) => srv.focus(dir),
                ClientMsg::Close => {
                    let pane = srv.pane(None)?;
                    srv.remove_pane(pane.id);
                }
                ClientMsg::List => reply(ServerMsg::Panes(srv.list()))?,
                ClientMsg::Dump { pane } => {
                    let pane = srv.pane(pane)?;
                    reply(ServerMsg::Text {
                        pane: pane.id,
                        text: pane.text(),
                    })?;
                }
                ClientMsg::Ping => reply(ServerMsg::Pong)?,
                ClientMsg::Paste(text) => {
                    let pane = srv.pane(None)?;
                    if pane.paste(&text) {
                        srv.input_started(&pane);
                    } else {
                        srv.notify();
                    }
                }
                ClientMsg::Mouse(input) => srv.mouse(input, &mut grab),
                ClientMsg::SelectTo {
                    pane,
                    point,
                    right_half,
                } => {
                    if let Ok(pane) = srv.pane(Some(pane))
                        && pane.select_to(point, right_half)
                    {
                        srv.notify();
                    }
                }
                ClientMsg::Config(config) => srv.configure(config),
                ClientMsg::Copy => {
                    if let Some(text) = srv.selection_text() {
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
    Ok(())
}

fn in_use(e: &anyhow::Error) -> bool {
    e.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::AddrInUse)
    })
}

/// Sends replies in order and, once attached, the latest layout and screens.
/// Updates are latest-wins: a slow client skips frames instead of queueing
/// them, so `yes` in a pane cannot flood it.
async fn writer(
    srv: Arc<Server>,
    mut wr: BoxWrite,
    mut rx: mpsc::UnboundedReceiver<Out>,
) -> Result<()> {
    let mut changed = srv.changed.subscribe();
    let mut clipboard = srv.clipboard.subscribe();
    let mut attached = false;
    let mut sent_layout: Option<Layout> = None;
    let mut sent_gen: HashMap<PaneId, u64> = HashMap::new();
    let mut last_sent: Option<tokio::time::Instant> = None;
    loop {
        tokio::select! {
            out = rx.recv() => match out {
                Some(Out::Msg(m)) => { proto::write_msg(&mut wr, &m).await?; continue; }
                Some(Out::Attach) => attached = true,
                None => return Ok(()),
            },
            copy = clipboard.recv(), if attached => {
                match copy {
                    Ok(text) => proto::write_msg(&mut wr, &ServerMsg::Clipboard(text)).await?,
                    // Older copies were overwritten anyway.
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => return Ok(()),
                }
                continue;
            }
            res = changed.changed(), if attached => {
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

        let layout = srv.layout();
        if sent_layout.as_ref() != Some(&layout) {
            proto::write_msg(&mut wr, &ServerMsg::Layout(layout.clone())).await?;
            sent_gen.retain(|id, _| layout.panes.iter().any(|r| r.id == *id));
            sent_layout = Some(layout.clone());
        }
        for r in &layout.panes {
            let Ok(pane) = srv.pane(Some(r.id)) else {
                continue;
            };
            let generation = pane.generation.load(Ordering::Relaxed);
            if sent_gen.get(&r.id) != Some(&generation) {
                sent_gen.insert(r.id, generation);
                proto::write_msg(&mut wr, &ServerMsg::Screen(pane.snapshot())).await?;
            }
        }
    }
}
