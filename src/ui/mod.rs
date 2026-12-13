//! The UI is only a shell: a Wayland window that draws what the daemon sends
//! and forwards keys. It holds no terminal state of its own.
//!
//! sctk and calloop run on the main thread; the connection runs on a tokio
//! runtime in a second thread, bridged by a calloop channel inbound and a
//! tokio mpsc outbound.

mod blur;
mod clipboard;
mod config;
mod host;
mod keyboard;
mod net;
mod pointer;
mod render;
mod scale;
mod watch;

use std::collections::{HashMap, VecDeque};
use std::ffi::OsString;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use smithay_client_toolkit::compositor::{
    CompositorHandler, CompositorState, FrameCallbackData, Region,
};
use smithay_client_toolkit::data_device_manager::DataDeviceManagerState;
use smithay_client_toolkit::data_device_manager::data_device::DataDevice;
use smithay_client_toolkit::data_device_manager::data_source::CopyPasteSource;
use smithay_client_toolkit::output::{OutputHandler, OutputState};
use smithay_client_toolkit::reexports::calloop::generic::Generic;
use smithay_client_toolkit::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay_client_toolkit::reexports::calloop::{
    EventLoop, Interest, LoopHandle, Mode, PostAction, channel,
};
use smithay_client_toolkit::reexports::calloop_wayland_source::WaylandSource;
use smithay_client_toolkit::reexports::client::globals::registry_queue_init;
use smithay_client_toolkit::reexports::client::protocol::{
    wl_callback, wl_display, wl_keyboard, wl_output, wl_pointer, wl_seat, wl_shm, wl_surface,
};
use smithay_client_toolkit::reexports::protocols::wp::cursor_shape::v1::client::wp_cursor_shape_device_v1::WpCursorShapeDeviceV1;
use smithay_client_toolkit::seat::pointer::cursor_shape::CursorShapeManager;
use smithay_client_toolkit::reexports::client::{Connection, Dispatch, QueueHandle};
use smithay_client_toolkit::registry::{ProvidesRegistryState, RegistryState};
use smithay_client_toolkit::seat::keyboard::{
    KeyEvent, KeyboardHandler, Keymap, Keysym, Modifiers, RawModifiers,
};
use smithay_client_toolkit::seat::{Capability, SeatHandler, SeatState};
use smithay_client_toolkit::shell::WaylandSurface;
use smithay_client_toolkit::shell::xdg::XdgShell;
use smithay_client_toolkit::shell::xdg::window::{
    Window, WindowConfigure, WindowDecorations, WindowHandler,
};
use smithay_client_toolkit::shm::slot::SlotPool;
use smithay_client_toolkit::shm::{Shm, ShmHandler};
use smithay_client_toolkit::{delegate_registry, registry_handlers};
use tokio::sync::mpsc;

use crate::links;
use crate::palette::Palette;
use crate::proto::{
    self, Bootstrap, ClientMsg, CursorShape, Direction, KeyAction, Layout, PaneId, Program, Screen,
    ServerMsg, SessionId, SplitDir,
};
use crate::transport::{Conn, Paths, Target};
use crate::{UiArgs, client};
use net::NetEvent;
use render::{Canvas, Glyphs};

pub const APP_ID: &str = "dev.owlterm.Owlterm";

/// Font size without --font-size or a config, in logical pixels.
const FONT_SIZE: f32 = 16.0;
/// How often to look whether the config file changed: a stat call.
const CONFIG_POLL: Duration = Duration::from_secs(1);
/// How long a config file must stay unchanged before it is read.
const RELOAD_DELAY: Duration = Duration::from_millis(50);

/// A blinking cursor's half period, and how long it blinks after the
/// last key, output or focus.
const BLINK_INTERVAL: Duration = Duration::from_millis(530);
const BLINK_FOR: Duration = Duration::from_secs(5);

struct Blink {
    /// Shown, in the blink's on phase or when not blinking.
    on: bool,
    /// When it stops blinking.
    until: Instant,
    /// Its timer is in the event loop.
    running: bool,
}

impl Default for Blink {
    fn default() -> Blink {
        Blink {
            on: true,
            until: Instant::now(),
            running: false,
        }
    }
}

/// The background's alpha from `window.opacity`.
fn alpha(config: &config::Config) -> u8 {
    (config.window.opacity.unwrap_or(1.0) * 255.0).round() as u8
}

/// What a pane runs through if it is on another machine: the host the
/// first program of its foreground `job` that is one of `remote` goes to,
/// or that program's name where its arguments do not say; or else the
/// daemon's `host`, set when that is another machine.
fn runs_through(job: &[Program], remote: &[String], host: Option<&String>) -> Option<String> {
    job.iter()
        .find(|p| remote.contains(&p.name))
        .map(|p| host::host(p).unwrap_or_else(|| p.name.clone()))
        .or_else(|| host.cloned())
}

/// The window background from the config.
fn window_bg(config: &config::Config) -> u32 {
    config
        .colors
        .background
        .map_or(render::WINDOW_BG, |config::Rgb(v)| v)
}

/// What a key does in the window itself instead of going to the daemon.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shortcut {
    DismissBanner,
    ReloadConfig,
    Split(SplitDir),
    Close,
    Focus(Direction),
    Copy,
    Paste,
}

impl Shortcut {
    /// Whether holding the key does it again and again. Not where one too
    /// many costs a shell or leaves a pile of them.
    fn repeats(self) -> bool {
        !matches!(self, Shortcut::Split(_) | Shortcut::Close)
    }
}

/// The window's shortcuts: Ctrl+Shift and nothing else held.
fn shortcut(sym: Keysym, mods: Modifiers) -> Option<Shortcut> {
    if !mods.ctrl || !mods.shift || mods.alt || mods.logo {
        return None;
    }
    Some(match sym {
        Keysym::Escape => Shortcut::DismissBanner,
        Keysym::Return => Shortcut::Split(SplitDir::Horizontal),
        Keysym::Left => Shortcut::Focus(Direction::Left),
        Keysym::Down => Shortcut::Focus(Direction::Down),
        Keysym::Up => Shortcut::Focus(Direction::Up),
        Keysym::Right => Shortcut::Focus(Direction::Right),
        _ => match sym.key_char()?.to_ascii_lowercase() {
            'r' => Shortcut::ReloadConfig,
            'e' => Shortcut::Split(SplitDir::Horizontal),
            'o' => Shortcut::Split(SplitDir::Vertical),
            'w' => Shortcut::Close,
            'c' => Shortcut::Copy,
            'v' => Shortcut::Paste,
            'h' => Shortcut::Focus(Direction::Left),
            'j' => Shortcut::Focus(Direction::Down),
            'k' => Shortcut::Focus(Direction::Up),
            'l' => Shortcut::Focus(Direction::Right),
            _ => return None,
        },
    })
}

/// The session `owlterm attach` asked for, or the one detached last.
async fn pick_session(conn: &mut Conn, wanted: Option<SessionId>) -> Result<SessionId> {
    let sessions = client::sessions(conn).await?;
    let found = match wanted {
        Some(id) => sessions.iter().find(|s| s.id == id),
        None => sessions
            .iter()
            .filter(|s| s.detached.is_some())
            .max_by_key(|s| s.detached),
    };
    match (found, wanted) {
        (Some(s), _) => Ok(s.id),
        (None, Some(id)) => anyhow::bail!("no session {id}; `owlterm ctl sessions` lists them"),
        (None, None) => anyhow::bail!("no detached session; `owlterm ctl sessions` lists them"),
    }
}

fn compositor() -> Result<Connection> {
    Connection::connect_to_env().context("connecting to the Wayland compositor")
}

pub fn run(paths: Paths, args: UiArgs) -> Result<()> {
    let command = if args.exec.is_empty() {
        args.trailing
    } else {
        args.exec
    };
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()?;
    // A command or a directory gets a window of its own, as launchers and
    // file managers expect: a private daemon that ends with it.
    let standalone = !command.is_empty() || args.dir.is_some();
    if standalone && args.attach.is_some() {
        anyhow::bail!("attach opens a session as it is, without a command or a directory");
    }
    // Before a daemon is started, which would be left running without a
    // window. An attach starts none, and typed in a pane it needs no
    // compositor.
    let wl = match args.attach {
        None => Some(compositor()?),
        Some(_) => None,
    };
    // Older daemons still running panes beside the one this window uses.
    let mut notices = Vec::new();
    let paths = if !standalone {
        // Attaching needs a daemon that has the session already.
        if matches!(args.conn.target(&paths), Target::Unix(_))
            && !args.no_spawn
            && args.attach.is_none()
        {
            notices = rt.block_on(client::start_daemon(&paths, Some(&paths.socket), &[]))?;
        }
        paths
    } else {
        let paths = Paths::standalone();
        let mut flags: Vec<OsString> = vec!["--no-quic".into(), "--standalone".into()];
        if let Some(dir) = &args.dir {
            let dir = std::path::absolute(dir)?;
            if !dir.is_dir() {
                anyhow::bail!("{} is not a directory", dir.display());
            }
            flags.extend(["--working-directory".into(), dir.into_os_string()]);
        }
        if !command.is_empty() {
            flags.push("-e".into());
            flags.extend(command.into_iter().map(OsString::from));
        }
        rt.block_on(client::spawn_daemon(&paths, Some(&paths.socket), &flags))?;
        paths
    };
    for notice in &notices {
        eprintln!("owlterm: {notice}");
    }
    // Told in the window too, as a launcher's stderr goes nowhere.
    let mut notices: Vec<String> = notices
        .into_iter()
        .map(|n| n.replacen("older", "Older", 1))
        .collect();
    let target = args.conn.target(&paths);
    // A daemon on another machine: everything it runs is there.
    let daemon_host = match &target {
        Target::Quic { addr, .. } if !addr.ip().is_loopback() => Some(addr.ip().to_string()),
        _ => None,
    };
    let mut conn = rt.block_on(client::connect(&target))?;
    // Which session, before a window shows up for one that is not there.
    let join = match args.attach {
        Some(wanted) => {
            // Typed in an owlterm window: that window switches, none opens.
            if rt
                .block_on(client::switch_here(&mut conn, wanted))?
                .is_some()
            {
                rt.block_on(conn.close());
                return Ok(());
            }
            Some(rt.block_on(pick_session(&mut conn, wanted))?)
        }
        None => None,
    };
    // Closes the connection when the window goes, however it goes. The
    // runtime stays with this thread for it: the network thread ends
    // with the connection, and that close has yet to go out then.
    let current = net::Current::new(&conn);
    let _goodbye = Goodbye {
        rt: &rt,
        current: current.clone(),
    };
    let runtime = rt.handle().clone();
    let version = conn.agreed.map_or(0, |a| a.version);
    if version < proto::SESSIONS {
        eprintln!(
            "owlterm: the daemon speaks protocol {version}, from before sessions: every \
             window shows the same panes until it restarts (`owlterm daemon stop` ends them)"
        );
        // Short enough for an 80-column banner.
        notices.push("Older daemon: windows share panes until it restarts".to_owned());
    }

    let (ui_tx, ui_rx) = channel::channel::<NetEvent>();
    let (net_tx, net_rx) = mpsc::unbounded_channel::<ClientMsg>();
    std::thread::Builder::new()
        .name("owlterm-net".into())
        .spawn(move || runtime.block_on(net::network(conn, target, ui_tx, net_rx, current)))?;

    let wl = wl.map_or_else(compositor, Ok)?;
    let (globals, queue) = registry_queue_init(&wl)?;
    let qh = queue.handle();
    let mut event_loop: EventLoop<App> = EventLoop::try_new()?;
    WaylandSource::new(wl.clone(), queue)
        .insert(event_loop.handle())
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    event_loop
        .handle()
        .insert_source(ui_rx, move |event, _, app: &mut App| match event {
            channel::Event::Msg(NetEvent::Msg(msg)) => app.on_server(msg),
            channel::Event::Msg(NetEvent::Notice(message)) => app.notify(message),
            channel::Event::Msg(NetEvent::Rejoined) => app.rejoining = true,
            channel::Event::Msg(NetEvent::Closed(reason)) => {
                // A standalone daemon ends with its command; nothing to report.
                if !standalone {
                    eprintln!("owlterm: {reason}");
                }
                app.exit = true;
            }
            channel::Event::Closed => app.exit = true,
        })
        .map_err(|e| anyhow::anyhow!("{e}"))?;

    let compositor = CompositorState::bind(&globals, &qh).context("wl_compositor missing")?;
    let xdg = XdgShell::bind(&globals, &qh).context("xdg_shell missing")?;
    let shm = Shm::bind(&globals, &qh).context("wl_shm missing")?;
    let window = xdg.create_window(
        compositor.create_surface(&qh),
        WindowDecorations::RequestServer,
        &qh,
    );
    window.set_title(args.title.as_deref().unwrap_or("owlterm"));
    window.set_app_id(&args.app_id);
    window.set_min_size(Some((200, 120)));
    let scaling = scale::Scaling::new(&globals, &qh, window.wl_surface());
    let blur = blur::Blur::new(&globals, &qh, window.wl_surface());
    window.commit();

    let loaded = config::Config::load();
    let config = &loaded.config;
    // The flag, then the file.
    let font_size = args.font_size.or(config.font.size).unwrap_or(FONT_SIZE);
    let glyphs = Glyphs::load(font_size, config.font.family.as_deref())?;
    // The daemon's part: colours and history, before the first Attach.
    let _ = net_tx.send(ClientMsg::Config(config.term()));
    let mut app = App {
        registry: RegistryState::new(&globals),
        seat: SeatState::new(&globals, &qh),
        outputs: OutputState::new(&globals, &qh),
        pool: SlotPool::new(800 * 600 * 4, &shm)?,
        shm,
        window,
        keyboard: None,
        released_keyboards: VecDeque::new(),
        confirmed_keyboards: Vec::new(),
        display: wl.display(),
        data_manager: DataDeviceManagerState::bind(&globals, &qh).ok(),
        data_device: None,
        offered: None,
        serial: 0,
        mods: Modifiers::default(),
        keymap: keyboard::Keymap::default(),
        wl_pointer: None,
        pointer: pointer::Pointer::default(),
        cursor_shapes: CursorShapeManager::bind(&globals, &qh).ok(),
        cursor_shape_device: None,
        swallowed_keys: Vec::new(),
        may_open: false,
        glyphs,
        font_size,
        font_flag: args.font_size,
        font_family: config.font.family.clone(),
        padding: config.window.padding.unwrap_or(render::PADDING),
        window_bg: window_bg(config),
        palette: Palette::new(&config.term()),
        alpha: alpha(config),
        blur_wanted: config.window.blur.unwrap_or(false),
        blur,
        cursor_shape: config.cursor_shape(),
        cursor_blink: config.cursor.blink.unwrap_or(false),
        mark: config.mark(),
        remote_programs: config.remote_programs(),
        daemon_host,
        foreground: HashMap::new(),
        focused: false,
        blink: Blink::default(),
        opaque: None,
        compositor,
        config_stamp: loaded.stamp,
        config_watch: None,
        reload_at: None,
        config_problems: loaded.problems,
        notices,
        scaling,
        width: 800,
        height: 600,
        configured: false,
        join,
        attached: false,
        rejoining: false,
        grid: (0, 0),
        frame_pending: false,
        dirty: false,
        canvas: Canvas::default(),
        layout: None,
        screens: HashMap::new(),
        title: String::new(),
        fixed_title: args.title.is_some(),
        net: net_tx,
        screenshot: args.screenshot,
        exit_after_screenshot: args.exit_after_screenshot,
        exit: false,
        qh: qh.clone(),
        loop_handle: event_loop.handle(),
    };
    // inotify sees a save as it happens; looking once a second is the
    // fallback where it cannot start.
    match config::dir().map(watch::Watch::new) {
        Some(Ok(watch)) => {
            let fd = watch.fd().context("watching the config")?;
            app.config_watch = Some(watch);
            let source = Generic::new(fd, Interest::READ, Mode::Level);
            event_loop
                .handle()
                .insert_source(source, |_, _, app| {
                    let Some(watch) = &mut app.config_watch else {
                        return Ok(PostAction::Remove);
                    };
                    let (touched, lost) = (watch.read(), watch.lost());
                    if touched {
                        app.config_touched();
                    }
                    if !lost {
                        return Ok(PostAction::Continue);
                    }
                    app.config_watch = None;
                    if let Err(e) = app.poll_config() {
                        eprintln!("owlterm: {e}: Ctrl+Shift+R reads the config");
                    }
                    Ok(PostAction::Remove)
                })
                .map_err(|e| anyhow::anyhow!("{e}"))?;
        }
        Some(Err(e)) => {
            eprintln!("owlterm: cannot watch the config ({e}): looking at it every second");
            app.poll_config()?;
        }
        // No home: no config.
        None => {}
    }

    while !app.exit {
        event_loop.dispatch(Duration::from_millis(100), &mut app)?;
        // The last handle on a released keyboard goes here, outside
        // dispatch: see remove_capability.
        app.confirmed_keyboards.clear();
    }
    Ok(())
}

/// Tells the daemon that the window goes, when it does: at its end, and
/// when something ended it before, as a compositor that left.
struct Goodbye<'a> {
    rt: &'a tokio::runtime::Runtime,
    current: net::Current,
}

impl Drop for Goodbye<'_> {
    fn drop(&mut self) {
        self.rt.block_on(self.current.close());
    }
}

struct App {
    registry: RegistryState,
    seat: SeatState,
    outputs: OutputState,
    shm: Shm,
    pool: SlotPool,
    window: Window,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    /// Released keyboards the compositor has not confirmed yet, oldest
    /// first: see remove_capability.
    released_keyboards: VecDeque<wl_keyboard::WlKeyboard>,
    /// Confirmed ones, dropped when the dispatch returns.
    confirmed_keyboards: Vec<wl_keyboard::WlKeyboard>,
    display: wl_display::WlDisplay,
    /// Clipboard access; None if the compositor lacks wl_data_device_manager.
    data_manager: Option<DataDeviceManagerState>,
    data_device: Option<DataDevice>,
    /// What owlterm currently offers as the clipboard.
    offered: Option<(CopyPasteSource, String)>,
    /// Serial of the latest keyboard event: setting the selection needs one.
    serial: u32,
    mods: Modifiers,
    keymap: keyboard::Keymap,
    wl_pointer: Option<wl_pointer::WlPointer>,
    pointer: pointer::Pointer,
    /// For the text cursor over the window; None without cursor-shape-v1.
    cursor_shapes: Option<CursorShapeManager>,
    cursor_shape_device: Option<WpCursorShapeDeviceV1>,
    /// Keys whose press the program did not get (owlterm shortcuts, keys
    /// inside a compose sequence): their release is swallowed too.
    swallowed_keys: Vec<u32>,
    /// A key press went to the daemon since the last link it had opened.
    may_open: bool,
    glyphs: Glyphs,
    /// Configured font size, in logical pixels.
    font_size: f32,
    /// The size from --font-size, which beats the config file.
    font_flag: Option<f32>,
    font_family: Option<String>,
    /// Space around the grid, in logical pixels.
    padding: u32,
    /// Around and between the panes.
    window_bg: u32,
    /// The colours this window draws with.
    palette: Palette,
    /// `window.opacity` of the background, 0-255.
    alpha: u8,
    /// The cursor unless a program chooses (DECSCUSR).
    cursor_shape: CursorShape,
    cursor_blink: bool,
    /// How panes on another machine are marked, if at all.
    mark: Option<render::Mark>,
    /// The programs that put a pane on another machine.
    remote_programs: Vec<String>,
    /// The daemon's address, if it runs on another machine.
    daemon_host: Option<String>,
    /// The programs of each pane's foreground job.
    foreground: HashMap<PaneId, Vec<Program>>,
    /// The window has the keyboard.
    focused: bool,
    blink: Blink,
    /// The size the opaque region was last set for; None if unset.
    opaque: Option<(u32, u32)>,
    /// `window.blur`: blur what shows through a translucent background.
    blur_wanted: bool,
    blur: blur::Blur,
    compositor: CompositorState,
    /// The config file as last read, to see when it changes.
    config_stamp: Option<config::Stamp>,
    config_watch: Option<watch::Watch>,
    /// When to read the config, once it stops changing.
    reload_at: Option<Instant>,
    /// Why the config file did not load, shown in the banner.
    config_problems: Vec<String>,
    /// Other things to tell, shown in the banner after those.
    notices: Vec<String>,
    scaling: scale::Scaling,
    /// Window size in logical pixels; the buffer is this times the scale.
    width: u32,
    height: u32,
    configured: bool,
    /// The session `owlterm attach` opens; a new one if None.
    join: Option<SessionId>,
    attached: bool,
    /// Asked for its session again after the daemon reloaded, and not
    /// shown it yet.
    rejoining: bool,
    grid: (u16, u16),
    frame_pending: bool,
    dirty: bool,
    canvas: Canvas,
    layout: Option<Layout>,
    screens: HashMap<PaneId, Screen>,
    title: String,
    /// Set by --title: the window keeps it.
    fixed_title: bool,
    net: mpsc::UnboundedSender<ClientMsg>,
    screenshot: Option<std::path::PathBuf>,
    exit_after_screenshot: bool,
    exit: bool,
    qh: QueueHandle<App>,
    loop_handle: LoopHandle<'static, App>,
}

impl App {
    fn send(&self, msg: ClientMsg) {
        let _ = self.net.send(msg);
    }

    fn on_server(&mut self, msg: ServerMsg) {
        match msg {
            ServerMsg::Layout(layout) => {
                if layout.panes.is_empty() {
                    // The last shell exited: like any terminal, close.
                    self.exit = true;
                    return;
                }
                self.screens
                    .retain(|id, _| layout.panes.iter().any(|r| r.id == *id));
                self.foreground
                    .retain(|id, _| layout.panes.iter().any(|r| r.id == *id));
                self.layout = Some(layout);
                self.rejoining = false;
                self.update_hover();
            }
            ServerMsg::Screen(screen) => {
                let pane = screen.pane;
                self.screens.insert(pane, screen);
                if self.layout.as_ref().and_then(|l| l.focused) == Some(pane) {
                    self.restart_blink();
                }
                // The daemon's screen has the selection from the press; the
                // drag goes on from there, maybe in scrolled text.
                if self.pointer.drag_pane() == Some(pane) {
                    self.follow_drag();
                }
                // The text under the pointer may have changed.
                self.update_hover();
            }
            ServerMsg::Foreground { pane, programs } => {
                self.foreground.insert(pane, programs);
            }
            ServerMsg::Error(e) => {
                eprintln!("owlterm: daemon: {e}");
                // Refused before it showed anything, as when the session
                // to attach to ended meanwhile: nothing to show. The same
                // after a reload, for the session this window had.
                if self.attached && (self.layout.is_none() || self.rejoining) {
                    self.exit = true;
                }
            }
            ServerMsg::Clipboard(text) => return self.copy(text),
            // The link at the vi cursor, for the key that asked: a daemon
            // gets no more opened than keys were pressed here.
            ServerMsg::Open(target) => {
                if std::mem::take(&mut self.may_open)
                    && let Err(e) = links::open(&target)
                {
                    self.notify(e);
                }
            }
            ServerMsg::Rehandshake(theirs) => {
                if let Some(ours) = theirs.reply() {
                    self.send(ClientMsg::Rehandshake(ours));
                }
                let theirs = Bootstrap::from(theirs);
                if Bootstrap::OURS.agree(&theirs).is_none() {
                    eprintln!(
                        "owlterm: the daemon moved to protocol {}, this window speaks {}",
                        theirs.range(),
                        Bootstrap::OURS.range()
                    );
                    self.exit = true;
                }
                return;
            }
            _ => return,
        }
        self.update_title();
        self.request_redraw();
    }

    fn update_title(&mut self) {
        if self.fixed_title {
            return;
        }
        let focused = self.layout.as_ref().and_then(|l| l.focused);
        let title = focused
            .and_then(|id| self.screens.get(&id))
            // Cut here too: an older daemon sends titles of any length,
            // and one past a Wayland message ends the connection.
            .map(|s| proto::fit_title(&s.title))
            .filter(|t| !t.is_empty())
            .map_or_else(|| "owlterm".to_owned(), |t| format!("{t} - owlterm"));
        if title != self.title {
            self.window.set_title(&title);
            self.title = title;
        }
    }

    /// The panes shown that run on another machine, each with what it
    /// runs through.
    fn remote_panes(&self) -> Vec<(PaneId, String)> {
        let panes = self.layout.iter().flat_map(|l| &l.panes);
        panes
            .filter_map(|rect| {
                let job = self.foreground.get(&rect.id).map_or(&[][..], Vec::as_slice);
                let through = runs_through(job, &self.remote_programs, self.daemon_host.as_ref())?;
                Some((rect.id, through))
            })
            .collect()
    }

    fn request_redraw(&mut self) {
        self.dirty = true;
        if self.configured && !self.frame_pending {
            self.draw();
        }
    }

    fn draw(&mut self) {
        let (width, height) = self.scaling.buffer_size(self.width, self.height);
        self.canvas.resize(width, height);
        let pad = self.pad();
        let banner = self.banner();
        let look = render::Look {
            pad,
            window_bg: self.window_bg,
            palette: self.palette,
            alpha: self.alpha,
            cursor: self.cursor_shape,
            mark: self.mark,
        };
        let overlay = render::Overlay {
            visible: self.blink.on,
            focused: self.focused,
            hover: self.pointer.hover(),
            remote: self.remote_panes(),
        };
        let damage = self.canvas.draw(
            &mut self.glyphs,
            &look,
            self.layout.as_ref(),
            &self.screens,
            banner.as_deref(),
            &overlay,
        );

        let complete = self
            .layout
            .as_ref()
            .is_some_and(|l| l.panes.iter().all(|r| self.screens.contains_key(&r.id)));
        if complete && let Some(path) = self.screenshot.take() {
            match render::write_ppm(&path, &self.canvas) {
                Ok(()) => eprintln!("owlterm: wrote {}", path.display()),
                Err(e) => eprintln!("owlterm: {e:#}"),
            }
            if self.exit_after_screenshot {
                self.exit = true;
            }
        }
        self.dirty = false;
        if damage.is_empty() {
            return;
        }

        let stride = width as i32 * 4;
        let (buffer, canvas) = match self.pool.create_buffer(
            width as i32,
            height as i32,
            stride,
            if self.alpha == 255 {
                wl_shm::Format::Xrgb8888
            } else {
                wl_shm::Format::Argb8888
            },
        ) {
            Ok(b) => b,
            Err(e) => return eprintln!("owlterm: shm buffer: {e}"),
        };
        // A pool buffer may be one that never held the last frame: copy all
        // of it, but tell the compositor only what changed.
        for (dst, src) in canvas
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(&self.canvas.px)
        {
            *dst = src.to_le_bytes();
        }
        self.update_opaque_region();
        let blurred = (self.blur_wanted && self.alpha < 255).then_some((self.width, self.height));
        self.blur.update(&self.compositor, blurred);
        let surface = self.window.wl_surface();
        self.scaling.present(surface, self.width, self.height);
        for r in damage {
            surface.damage_buffer(r.x as i32, r.y as i32, r.w as i32, r.h as i32);
        }
        surface.frame(&self.qh, FrameCallbackData(surface.clone()));
        if buffer.attach_to(surface).is_err() {
            return;
        }
        self.window.commit();
        self.frame_pending = true;
    }

    fn on_key(&mut self, event: KeyEvent, action: KeyAction) {
        self.restart_blink();
        let m = self.mods;
        let sym = event.keysym;
        if std::env::var_os("OWLTERM_DEBUG_KEYS").is_some() {
            eprintln!("key {action:?} {sym:?} utf8={:?} mods={m:?}", event.utf8);
        }
        if action == KeyAction::Release {
            if let Some(i) = self
                .swallowed_keys
                .iter()
                .position(|&k| k == event.raw_code)
            {
                self.swallowed_keys.swap_remove(i);
                return;
            }
        } else if let Some(shortcut) = shortcut(sym, m)
            && (shortcut != Shortcut::DismissBanner || self.has_banner())
        {
            if action == KeyAction::Repeat && !shortcut.repeats() {
                return;
            }
            self.swallow(event.raw_code);
            return match shortcut {
                Shortcut::DismissBanner => self.dismiss_banner(),
                Shortcut::ReloadConfig => self.check_config(true),
                Shortcut::Split(dir) => self.send(ClientMsg::Split(dir)),
                Shortcut::Close => self.send(ClientMsg::Close),
                Shortcut::Focus(dir) => self.send(ClientMsg::Focus(dir)),
                Shortcut::Copy => {
                    self.sync_drag();
                    self.send(ClientMsg::Copy);
                }
                Shortcut::Paste => self.paste(),
            };
        }
        self.send_key(&event, action);
    }

    fn send_key(&mut self, event: &KeyEvent, action: KeyAction) {
        match self.keymap.input(event, self.mods, action) {
            Some(input) => {
                self.may_open |= action == KeyAction::Press;
                self.send(ClientMsg::Key(input));
            }
            None if action == KeyAction::Press => self.swallow(event.raw_code),
            None => {}
        }
    }

    fn swallow(&mut self, raw_code: u32) {
        if !self.swallowed_keys.contains(&raw_code) {
            self.swallowed_keys.push(raw_code);
        }
    }
}

impl CompositorHandler for App {
    fn scale_factor_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        factor: i32,
    ) {
        // With fractional scaling its events are the ones to follow.
        if !self.scaling.fractional() {
            self.set_scale(f64::from(factor));
        }
    }
    fn transform_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: wl_output::Transform,
    ) {
    }
    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: u32) {
        self.frame_pending = false;
        if self.dirty {
            self.draw();
        }
    }
    fn surface_enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }
    fn surface_leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }
}

impl OutputHandler for App {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.outputs
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}

impl WindowHandler for App {
    fn request_close(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &Window) {
        // Closing the window only detaches; the shells keep running in the daemon.
        self.exit = true;
    }

    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &Window,
        configure: WindowConfigure,
        _: u32,
    ) {
        self.width = configure.new_size.0.map_or(self.width, |v| v.get());
        self.height = configure.new_size.1.map_or(self.height, |v| v.get());
        self.update_grid();
        self.configured = true;
        // A configure must be answered with a new buffer even if a frame is pending.
        self.frame_pending = false;
        self.request_redraw();
    }
}

impl App {
    /// Follows a new output scale: glyphs at the new size, and the grid
    /// that fits now.
    fn set_scale(&mut self, factor: f64) {
        if factor <= 0.0 || factor == self.scaling.factor {
            return;
        }
        if let Err(e) = self.glyphs.set_scale(self.font_size, factor as f32) {
            return eprintln!("owlterm: scale {factor}: {e:#}");
        }
        self.scaling.factor = factor;
        self.canvas.invalidate();
        if self.configured {
            self.update_grid();
            self.request_redraw();
        }
    }

    /// Whether the focused pane's cursor blinks: as its program asked, or
    /// as configured.
    fn blinks(&self) -> bool {
        let screen = self
            .layout
            .as_ref()
            .and_then(|l| l.focused)
            .and_then(|pane| self.screens.get(&pane));
        self.focused
            && screen
                .and_then(|s| s.cursor)
                .map_or(self.cursor_blink, |c| c.blink.unwrap_or(self.cursor_blink))
    }

    /// Shows the cursor and blinks it for a while from now: after typing,
    /// output or getting the focus.
    fn restart_blink(&mut self) {
        self.blink.until = Instant::now() + BLINK_FOR;
        if !self.blink.on {
            self.blink.on = true;
            self.request_redraw();
        }
        if self.blink.running || !self.blinks() {
            return;
        }
        let timer = Timer::from_duration(BLINK_INTERVAL);
        let inserted = self
            .loop_handle
            .insert_source(timer, |_, _, app| app.blink_tick());
        self.blink.running = inserted.is_ok();
    }

    fn blink_tick(&mut self) -> TimeoutAction {
        // Blinking stops after a while (WCAG 2.2.2), with the cursor shown.
        let done = !self.blinks() || Instant::now() >= self.blink.until;
        self.blink.on = done || !self.blink.on;
        self.request_redraw();
        if done {
            self.blink.running = false;
            return TimeoutAction::Drop;
        }
        TimeoutAction::ToDuration(BLINK_INTERVAL)
    }

    /// Tells the compositor the window is opaque, unless it is not: then it
    /// draws what lies behind, and can blur it.
    fn update_opaque_region(&mut self) {
        let wanted = (self.alpha == 255).then_some((self.width, self.height));
        if wanted == self.opaque {
            return;
        }
        let surface = self.window.wl_surface();
        match wanted.map(|size| (size, Region::new(&self.compositor))) {
            Some(((w, h), Ok(region))) => {
                region.add(0, 0, w as i32, h as i32);
                surface.set_opaque_region(Some(region.wl_region()));
            }
            Some((_, Err(_))) | None => surface.set_opaque_region(None),
        }
        self.opaque = wanted;
    }

    /// The banner's line: why the config did not load, then notices.
    fn banner(&self) -> Option<String> {
        let mut messages = self.config_problems.iter().chain(&self.notices);
        let first = messages.next()?;
        let more = match messages.count() {
            0 => String::new(),
            n => format!(" (+{n} more)"),
        };
        Some(format!("{first}{more}"))
    }

    fn has_banner(&self) -> bool {
        !self.config_problems.is_empty() || !self.notices.is_empty()
    }

    /// The banner's height in buffer pixels, 0 without one.
    fn top(&self) -> u32 {
        if self.has_banner() {
            render::banner_height(&self.glyphs)
        } else {
            0
        }
    }

    /// Shows `message` in the banner, unless it is there already.
    fn notify(&mut self, message: String) {
        eprintln!("owlterm: {message}");
        if self.notices.contains(&message) {
            return;
        }
        let had_banner = self.has_banner();
        self.notices.push(message);
        // A new banner takes a line from the grid.
        if !had_banner && self.configured {
            self.update_grid();
        }
        self.request_redraw();
    }

    fn dismiss_banner(&mut self) {
        if !self.config_problems.is_empty() {
            self.config_problems.remove(0);
        } else if !self.notices.is_empty() {
            self.notices.remove(0);
        }
        if self.configured {
            self.update_grid();
        }
        self.request_redraw();
    }

    /// Whether `pos`, in logical pixels, is on the banner.
    fn on_banner(&self, pos: (f64, f64)) -> bool {
        self.has_banner() && pos.1 * self.scaling.factor < f64::from(self.top())
    }

    /// Reloads the config once saves have settled: an editor may write
    /// the file in steps, each a change.
    fn config_touched(&mut self) {
        let waiting = self.reload_at.is_some();
        self.reload_at = Some(Instant::now() + RELOAD_DELAY);
        if waiting {
            return;
        }
        let timer = Timer::from_duration(RELOAD_DELAY);
        if self
            .loop_handle
            .insert_source(timer, |_, _, app| app.reload_tick())
            .is_err()
        {
            self.reload_at = None;
            self.check_config(false);
        }
    }

    fn reload_tick(&mut self) -> TimeoutAction {
        match self.reload_at {
            Some(at) if Instant::now() < at => TimeoutAction::ToInstant(at),
            _ => {
                self.reload_at = None;
                self.check_config(false);
                TimeoutAction::Drop
            }
        }
    }

    /// Looks at the config every second from now on.
    fn poll_config(&self) -> Result<()> {
        self.loop_handle
            .insert_source(Timer::from_duration(CONFIG_POLL), |_, _, app| {
                app.check_config(false);
                TimeoutAction::ToDuration(CONFIG_POLL)
            })
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        Ok(())
    }

    /// Reads the config file again if it changed, or anyway with `force`
    /// (Ctrl+Shift+R). One that does not load leaves the settings as they
    /// are; one that does clears its banner.
    fn check_config(&mut self, force: bool) {
        if !force && config::stamp() == self.config_stamp {
            return;
        }
        let loaded = config::Config::load();
        self.config_stamp = loaded.stamp;
        self.config_problems = loaded.problems;
        if self.config_problems.is_empty() {
            self.apply_config(&loaded.config);
        }
        if self.configured {
            self.update_grid();
        }
        self.request_redraw();
    }

    fn apply_config(&mut self, config: &config::Config) {
        let size = self.font_flag.or(config.font.size).unwrap_or(FONT_SIZE);
        if size != self.font_size || config.font.family != self.font_family {
            let glyphs = Glyphs::load(size, config.font.family.as_deref()).and_then(|mut g| {
                g.set_scale(size, self.scaling.factor as f32)?;
                Ok(g)
            });
            match glyphs {
                Ok(glyphs) => {
                    self.glyphs = glyphs;
                    self.font_size = size;
                    self.font_family = config.font.family.clone();
                }
                Err(e) => {
                    eprintln!("owlterm: font: {e:#}");
                    self.config_problems.push(format!("font: {e:#}"));
                }
            }
        }
        self.padding = config.window.padding.unwrap_or(render::PADDING);
        self.window_bg = window_bg(config);
        self.palette = Palette::new(&config.term());
        self.alpha = alpha(config);
        self.blur_wanted = config.window.blur.unwrap_or(false);
        self.cursor_shape = config.cursor_shape();
        self.cursor_blink = config.cursor.blink.unwrap_or(false);
        self.mark = config.mark();
        self.remote_programs = config.remote_programs();
        self.restart_blink();
        self.send(ClientMsg::Config(config.term()));
        self.canvas.invalidate();
        if self.configured {
            self.update_grid();
        }
    }

    /// The padding in buffer pixels.
    fn pad(&self) -> u32 {
        (f64::from(self.padding) * self.scaling.factor).round() as u32
    }

    /// Tells the daemon the grid size for the current window and scale.
    fn update_grid(&mut self) {
        let (width, height) = self.scaling.buffer_size(self.width, self.height);
        let grid = render::grid_size(&self.glyphs, self.pad(), self.top(), width, height);
        if !self.attached {
            let (cols, rows) = grid;
            self.send(match self.join {
                Some(session) => ClientMsg::Join {
                    session,
                    cols,
                    rows,
                },
                None => ClientMsg::Attach { cols, rows },
            });
            self.attached = true;
        } else if grid != self.grid {
            self.send(ClientMsg::Resize {
                cols: grid.0,
                rows: grid.1,
            });
        }
        self.grid = grid;
        // Cells moved under the pointer: a banner, a font, a scale.
        self.update_hover();
    }
}

impl SeatHandler for App {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat
    }
    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
    fn new_capability(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        cap: Capability,
    ) {
        if cap == Capability::Keyboard && self.data_device.is_none() {
            self.data_device = self
                .data_manager
                .as_ref()
                .map(|m| m.get_data_device(qh, &seat));
        }
        if cap == Capability::Pointer && self.wl_pointer.is_none() {
            match self.seat.get_pointer(qh, &seat) {
                Ok(p) => self.wl_pointer = Some(p),
                Err(e) => eprintln!("owlterm: pointer: {e}"),
            }
        }
        if cap == Capability::Keyboard && self.keyboard.is_none() {
            let repeat = Box::new(|app: &mut App, _: &wl_keyboard::WlKeyboard, event| {
                app.on_key(event, KeyAction::Repeat)
            });
            match self.seat.get_keyboard_with_repeat(
                qh,
                &seat,
                None,
                self.loop_handle.clone(),
                repeat,
            ) {
                Ok(kb) => self.keyboard = Some(kb),
                Err(e) => eprintln!("owlterm: keyboard: {e}"),
            }
        }
    }
    fn remove_capability(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: wl_seat::WlSeat,
        cap: Capability,
    ) {
        if cap == Capability::Keyboard
            && let Some(kb) = self.keyboard.take()
        {
            // Dropping a keyboard's data while calloop dispatches can
            // unregister its key-repeat timer from inside calloop, which
            // panics; sctk drops it when the compositor confirms the
            // release. Holding a handle keeps the data alive until the
            // main loop can drop it safely. The sync confirms the release
            // without reading events outside calloop: a roundtrip here
            // would queue events that nothing dispatched until the next one
            // arrived, a frame callback among them.
            kb.release();
            self.released_keyboards.push_back(kb);
            self.display.sync(&self.qh, KeyboardReleased);
        }
        if cap == Capability::Pointer
            && let Some(p) = self.wl_pointer.take()
        {
            if let Some(device) = self.cursor_shape_device.take() {
                device.destroy();
            }
            p.release();
            self.pointer_cancel();
            self.pointer = pointer::Pointer::default();
        }
    }
    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
}

impl KeyboardHandler for App {
    fn enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: &wl_surface::WlSurface,
        serial: u32,
        _: &[u32],
        _: &[Keysym],
    ) {
        self.serial = serial;
        self.focused = true;
        self.restart_blink();
        self.request_redraw();
    }
    fn leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: &wl_surface::WlSurface,
        _: u32,
    ) {
        // Releases now go to another window.
        self.swallowed_keys.clear();
        self.focused = false;
        self.request_redraw();
    }
    fn press_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        serial: u32,
        event: KeyEvent,
    ) {
        self.serial = serial;
        self.on_key(event, KeyAction::Press);
    }
    fn repeat_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        event: KeyEvent,
    ) {
        self.on_key(event, KeyAction::Repeat);
    }
    fn release_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        serial: u32,
        event: KeyEvent,
    ) {
        self.serial = serial;
        self.on_key(event, KeyAction::Release);
    }
    fn update_modifiers(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        mods: Modifiers,
        _: RawModifiers,
        layout: u32,
    ) {
        self.mods = mods;
        self.keymap.group = layout;
    }
    fn update_keymap(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        keymap: Keymap<'_>,
    ) {
        self.keymap.set_keymap(keymap.as_string());
    }
}

impl ShmHandler for App {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl ProvidesRegistryState for App {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry
    }
    registry_handlers![OutputState, SeatState];
}

delegate_registry!(App);

/// Answers the sync sent after releasing a keyboard.
struct KeyboardReleased;

impl Dispatch<wl_callback::WlCallback, KeyboardReleased> for App {
    fn event(
        app: &mut App,
        _: &wl_callback::WlCallback,
        _: wl_callback::Event,
        _: &KeyboardReleased,
        _: &Connection,
        _: &QueueHandle<App>,
    ) {
        // The compositor answers in order: the oldest release is done.
        if let Some(kb) = app.released_keyboards.pop_front() {
            app.confirmed_keyboards.push(kb);
        }
    }
}
smithay_client_toolkit::delegate_dispatch2!(App);

#[cfg(test)]
mod tests {
    use super::*;

    const CTRL_SHIFT: Modifiers = Modifiers {
        ctrl: true,
        shift: true,
        alt: false,
        caps_lock: false,
        logo: false,
        num_lock: false,
    };

    #[test]
    fn holding_a_key_splits_or_closes_once() {
        let held = |sym| shortcut(sym, CTRL_SHIFT).unwrap().repeats();
        for once in [Keysym::W, Keysym::E, Keysym::O, Keysym::Return] {
            assert!(!held(once), "{once:?}");
        }
        for again in [Keysym::Left, Keysym::L, Keysym::V] {
            assert!(held(again), "{again:?}");
        }
    }

    #[test]
    fn shortcuts_are_ctrl_and_shift_alone() {
        let close = Some(Shortcut::Close);
        assert_eq!(shortcut(Keysym::W, CTRL_SHIFT), close);
        // Caps Lock turns the letter around, and Num Lock is always on.
        let locks = Modifiers {
            caps_lock: true,
            num_lock: true,
            ..CTRL_SHIFT
        };
        assert_eq!(shortcut(Keysym::w, locks), close);
        for other in [
            Modifiers {
                alt: true,
                ..CTRL_SHIFT
            },
            Modifiers {
                logo: true,
                ..CTRL_SHIFT
            },
            Modifiers {
                shift: false,
                ..CTRL_SHIFT
            },
        ] {
            assert_eq!(shortcut(Keysym::W, other), None);
        }
        assert_eq!(shortcut(Keysym::X, CTRL_SHIFT), None);
    }

    #[test]
    fn a_pane_runs_through_its_remote_program_or_the_daemons_host() {
        let job = |lines: &[&str]| -> Vec<Program> {
            let program = |line: &&str| {
                let mut words = line.split(' ').map(String::from);
                Program {
                    name: words.next().unwrap(),
                    args: words.collect(),
                }
            };
            lines.iter().map(program).collect()
        };
        let remote = ["ssh", "mosh-client", "kubectl"].map(String::from);
        let host = "192.0.2.7".to_owned();
        let through =
            |lines: &[&str], host: Option<&String>| runs_through(&job(lines), &remote, host);
        // A local daemon: only a remote program in the job counts, also
        // behind what started it, and the pane is known by its host.
        assert_eq!(through(&["fish"], None), None);
        assert_eq!(through(&[], None), None);
        let sudo = ["sudo ssh me@build", "ssh me@build"];
        assert_eq!(through(&sudo, None).as_deref(), Some("build"));
        // By the program where its arguments name no host.
        assert_eq!(through(&["ssh -Q mac"], None).as_deref(), Some("ssh"));
        assert_eq!(
            through(&["kubectl exec pod"], None).as_deref(),
            Some("kubectl")
        );
        // A daemon elsewhere: every pane, and ssh from there by its host.
        assert_eq!(through(&["fish"], Some(&host)), Some(host.clone()));
        assert_eq!(through(&[], Some(&host)), Some(host.clone()));
        assert_eq!(
            through(&["ssh build"], Some(&host)).as_deref(),
            Some("build")
        );
    }
}
