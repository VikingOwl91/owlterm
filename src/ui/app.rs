//! Platform-independent window state and event handling shared by every UI
//! backend.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::Result;
use tokio::sync::mpsc;

use super::config;
use super::net::{Current, NetEvent, UiSender};
use super::pointer::{self, PointerShape};
use super::render::{self, Canvas, Glyphs};
use super::shortcuts::{self, Shortcut};
use super::typed::{self, Typed};
use super::{FONT_SIZE, handover, host};
use crate::links;
use crate::palette::Palette;
use crate::proto::{
    self, Bootstrap, ClientMsg, CursorShape, KeyAction, KeyInput, Layout, Mods, MouseAction,
    PaneId, Program, Screen, ServerMsg, SessionId,
};

/// How often to look whether the config file changed: a stat call.
pub const CONFIG_POLL: Duration = Duration::from_secs(1);
/// How long a config file must stay unchanged before it is read.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const RELOAD_DELAY: Duration = Duration::from_millis(50);

/// A blinking cursor's half period, and how long it blinks after the
/// last key, output or focus.
const BLINK_INTERVAL: Duration = Duration::from_millis(530);
const BLINK_FOR: Duration = Duration::from_secs(5);
/// How long a window that took over waits for the keyboard before it lets
/// the old one go: with both there, no key goes astray.
const TAKE_OVER: Duration = Duration::from_millis(500);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimerKind {
    Blink,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    ConfigReload,
    Autoscroll,
    /// The compositor had time to give a window that took over the keyboard.
    TakeOver,
    /// The screen must show by now what was typed.
    Typed,
}

/// What a window hands on that only its platform knows.
#[derive(Default)]
pub struct Kept {
    pub maximized: bool,
    pub fullscreen: bool,
    /// The text it offers as the clipboard, which goes with it.
    pub clipboard: Option<String>,
}

/// Platform-specific window operations driven by `AppCore`.
pub trait Platform {
    fn set_title(&mut self, title: &str);
    fn set_pointer_shape(&mut self, shape: PointerShape);
    fn copy(&mut self, text: String);
    fn paste(&mut self);
    /// Presents `canvas` to the window. Returns `true` if a frame callback is
    /// now pending before the next draw should be submitted.
    fn present(
        &mut self,
        canvas: &Canvas,
        damage: &[render::Rect],
        logical_size: (u32, u32),
        alpha: u8,
        blur: bool,
    ) -> bool;
    /// Schedules a one-shot timer that invokes `AppCore::on_timer(kind, ...)`
    /// after `after`. Returns `false` if the timer could not be registered.
    fn schedule_timer(&mut self, kind: TimerKind, after: Duration) -> bool;
    fn start_config_poll(&mut self, interval: Duration) -> Result<()>;
    fn kept(&self) -> Kept {
        Kept::default()
    }
}

pub struct Blink {
    /// Shown, in the blink's on phase or when not blinking.
    pub on: bool,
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

/// The banner while a lost connection is replaced.
const RECONNECTING: &str = "Connection lost, reconnecting...";

/// The window background from the config.
fn window_bg(config: &config::Config) -> u32 {
    config
        .colors
        .background
        .map_or(render::WINDOW_BG, |config::Rgb(v)| v)
}

pub struct Init {
    pub config: config::Loaded,
    pub options: handover::Options,
    /// The window this one goes on for.
    pub taken: Option<handover::Taken>,
    pub ui: UiSender,
    pub shown: Current,
    /// The daemon is reached over QUIC.
    pub remote: bool,
    pub visiting: bool,
    pub daemon_host: Option<String>,
    pub notices: Vec<String>,
    /// Starts a session on a daemon elsewhere: tell of those left there.
    pub count_detached: bool,
    pub join: Option<SessionId>,
    pub standalone: bool,
    pub fixed_title: bool,
    pub net: mpsc::UnboundedSender<ClientMsg>,
    pub leave: mpsc::UnboundedSender<()>,
    pub screenshot: Option<PathBuf>,
    pub exit_after_screenshot: bool,
}

pub struct AppCore {
    pub pointer: pointer::Pointer,
    /// Keys whose press the program did not get (owlterm shortcuts, keys
    /// inside a compose sequence): their release is swallowed too.
    swallowed_keys: Vec<u32>,
    /// A key press went to the daemon since the last link it had opened.
    may_open: bool,
    pub glyphs: Glyphs,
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
    /// `window.blur`: blur what shows through a translucent background.
    blur_wanted: bool,
    option_as_alt: config::OptionAsAlt,
    /// The config file as last read, to see when it changes.
    config_stamp: Option<config::Stamp>,
    /// When to read the config, once it stops changing.
    reload_at: Option<Instant>,
    /// Why the config file did not load, shown in the banner.
    config_problems: Vec<String>,
    /// Other things to tell, shown in the banner after those.
    notices: Vec<String>,
    count_detached: bool,
    /// The notice about detached sessions, which is about one daemon.
    detached: Option<String>,
    /// Display scale factor (buffer pixels per logical pixel).
    pub scale: f64,
    /// Window size in logical pixels; the buffer is this times the scale.
    width: u32,
    height: u32,
    configured: bool,
    /// The session `owlterm attach` opens; a new one if None.
    join: Option<SessionId>,
    attached: bool,
    /// Asked for its session again after the daemon reloaded or the
    /// connection was lost, and not shown it yet.
    rejoining: bool,
    /// The daemon does not answer.
    silent: bool,
    grid: (u16, u16),
    frame_pending: bool,
    dirty: bool,
    canvas: Canvas,
    pub layout: Option<Layout>,
    pub screens: HashMap<PaneId, Screen>,
    /// Typed text that the daemon has not shown yet.
    typed: Typed,
    title: String,
    /// Set by --title: the window keeps it.
    fixed_title: bool,
    standalone: bool,
    net: mpsc::UnboundedSender<ClientMsg>,
    /// Shows a daemon elsewhere, and goes back when told so here.
    visiting: bool,
    /// That daemon, or the window's own, is reached over QUIC.
    remote: bool,
    leave: mpsc::UnboundedSender<()>,
    options: handover::Options,
    ui: UiSender,
    shown: Current,
    /// Another owlterm is installed than the one this process runs, seen
    /// when a daemon had reloaded: the next one goes on for this window.
    outdated: bool,
    /// The process that is to do that is starting.
    succeeding: bool,
    /// The window this one goes on for, until this one shows its session.
    old: Option<handover::Old>,
    /// What that one offers as the clipboard.
    clipboard: Option<String>,
    /// Whether the wait for the keyboard, to let that one go, is over; None
    /// before it starts.
    waited: Option<bool>,
    screenshot: Option<PathBuf>,
    exit_after_screenshot: bool,
    pub exit: bool,
}

impl AppCore {
    pub fn new(init: Init) -> Result<Self> {
        let config = &init.config.config;
        let font_size = init
            .options
            .font_size
            .or(config.font.size)
            .unwrap_or(FONT_SIZE);
        let glyphs = Glyphs::load(font_size, config.font.family.as_deref())?;
        // The daemon's part: colours and history, before the first Attach.
        let _ = init.net.send(ClientMsg::Config(config.term()));
        let size = init.taken.as_ref().map(|taken| taken.state.size);
        let (old, clipboard) = init
            .taken
            .map(|taken| (taken.old, taken.state.clipboard))
            .unzip();
        Ok(Self {
            pointer: pointer::Pointer::default(),
            swallowed_keys: Vec::new(),
            may_open: false,
            glyphs,
            font_size,
            font_flag: init.options.font_size,
            font_family: config.font.family.clone(),
            padding: config.window.padding.unwrap_or(render::PADDING),
            window_bg: window_bg(config),
            palette: Palette::new(&config.term()),
            alpha: alpha(config),
            cursor_shape: config.cursor_shape(),
            cursor_blink: config.cursor.blink.unwrap_or(false),
            mark: config.mark(),
            remote_programs: config.remote_programs(),
            daemon_host: init.daemon_host,
            foreground: HashMap::new(),
            focused: false,
            blink: Blink::default(),
            blur_wanted: config.window.blur.unwrap_or(false),
            option_as_alt: config.keyboard.option_as_alt.unwrap_or_default(),
            config_stamp: init.config.stamp,
            reload_at: None,
            config_problems: init.config.problems,
            notices: init.notices,
            count_detached: init.count_detached,
            detached: None,
            scale: 1.0,
            width: size.map_or(800, |(width, _)| width.max(1)),
            height: size.map_or(600, |(_, height)| height.max(1)),
            configured: false,
            join: init.join,
            attached: false,
            rejoining: false,
            silent: false,
            grid: (0, 0),
            frame_pending: false,
            dirty: false,
            canvas: Canvas::default(),
            layout: None,
            screens: HashMap::new(),
            typed: Typed::new(init.remote),
            title: String::new(),
            fixed_title: init.fixed_title,
            standalone: init.standalone,
            net: init.net,
            visiting: init.visiting,
            remote: init.remote,
            leave: init.leave,
            options: init.options,
            ui: init.ui,
            shown: init.shown,
            outdated: false,
            succeeding: false,
            old,
            clipboard: clipboard.flatten(),
            waited: None,
            screenshot: init.screenshot,
            exit_after_screenshot: init.exit_after_screenshot,
            exit: false,
        })
    }

    #[cfg(target_os = "macos")]
    pub fn option_as_alt(&self) -> config::OptionAsAlt {
        self.option_as_alt
    }

    /// Focused cursor cell rectangle in top-left logical window pixels, for
    /// positioning IME and accent popovers.
    #[cfg(target_os = "macos")]
    pub fn cursor_rect_logical(&self) -> (f64, f64, f64, f64) {
        let scale = self.scale.max(0.1);
        let cw = f64::from(self.glyphs.cell_w) / scale;
        let ch = f64::from(self.glyphs.cell_h) / scale;
        let pad = f64::from(self.padding);
        let top = f64::from(self.top()) / scale;
        if let Some(layout) = &self.layout
            && let Some(focused) = layout.focused
            && let Some(rect) = layout.panes.iter().find(|r| r.id == focused)
            && let Some(screen) = self.screens.get(&focused)
            && let Some(cursor) = screen.cursor
        {
            let x = pad + f64::from(rect.x + cursor.col) * cw;
            let y = top + pad + f64::from(rect.y + cursor.row) * ch;
            return (x, y, cw, ch);
        }
        (pad, top + pad, cw, ch)
    }

    pub fn send(&mut self, msg: ClientMsg) {
        let now = Instant::now();
        let ping = match &msg {
            ClientMsg::Key(input) => self.typed.key(input, now),
            // These can move the cursor, or the focus to another pane.
            ClientMsg::Paste(_) | ClientMsg::Split(_) | ClientMsg::Focus(_) | ClientMsg::Close => {
                self.typed.other(now)
            }
            ClientMsg::Mouse(input) if input.action == MouseAction::Press => self.typed.other(now),
            _ => false,
        };
        let _ = self.net.send(msg);
        if ping {
            let _ = self.net.send(ClientMsg::Ping);
        }
    }

    pub fn on_net_event(&mut self, event: NetEvent, platform: &mut impl Platform) {
        match event {
            NetEvent::Msg(msg) => self.on_server(msg, platform),
            NetEvent::Notice(message) => self.notify(message, platform),
            NetEvent::Silent(silent) => {
                self.silent = silent;
                self.request_redraw(platform);
            }
            NetEvent::Lost => {
                // The banner says it from now on.
                self.silent = false;
                // What is typed from now on is dropped.
                self.typed.reset(false);
                self.notify(RECONNECTING.to_owned(), platform);
            }
            NetEvent::Rejoined => {
                self.rejoining = true;
                self.typed.reset(self.remote);
                self.focus_typed();
                self.found(platform);
            }
            NetEvent::Reloaded => match handover::is_outdated() {
                Ok(outdated) => {
                    self.outdated |= outdated;
                    self.hand_over(platform);
                }
                Err(e) => self.stays(&format!("{e:#}"), platform),
            },
            NetEvent::Succeeded(Ok(())) => self.exit = true,
            NetEvent::Succeeded(Err(e)) => {
                self.succeeding = false;
                self.stays(&e, platform);
            }
            NetEvent::Moved { visiting, host } => {
                self.visiting = visiting;
                // Visits go over QUIC, and start from a daemon here.
                self.remote = visiting;
                self.typed.reset(visiting);
                self.daemon_host = host;
                // The other daemon numbers its panes from 1 as well: none
                // of what is known here is about them.
                self.layout = None;
                self.screens.clear();
                self.foreground.clear();
                self.pointer.forget();
                self.rejoining = false;
                // Said of the daemon it showed before.
                self.silent = false;
                self.may_open = false;
                self.found(platform);
                if let Some(notice) = self.detached.take() {
                    self.withdraw(&notice, platform);
                }
            }
            NetEvent::Closed(reason) => {
                // A standalone daemon ends with its command; nothing to report.
                if !self.standalone {
                    eprintln!("owlterm: {reason}");
                }
                self.exit = true;
            }
        }
    }

    fn stays(&mut self, why: &str, platform: &mut impl Platform) {
        let message = format!("Not updated, this window stays on the old owlterm: {why}");
        self.notify(message, platform);
    }

    /// Whether it shows a session, with all its panes.
    fn is_complete(&self) -> bool {
        let layout = self.layout.as_ref().filter(|_| !self.rejoining);
        layout.is_some_and(|l| l.panes.iter().all(|r| self.screens.contains_key(&r.id)))
    }

    /// After an update: has the installed owlterm go on for this window, as
    /// a process and a window of its own. This one stays until that one
    /// shows the session. Only with the keyboard, as a compositor opens a
    /// window on the workspace in use: a window elsewhere waits for its turn.
    fn hand_over(&mut self, platform: &mut impl Platform) {
        let ready = self.focused && self.is_complete() && self.old.is_none();
        if !self.outdated || self.succeeding || !ready {
            return;
        }
        let kept = platform.kept();
        let state = self.shown.shown().and_then(|shown| {
            handover::State::new(
                &self.options,
                &shown,
                (self.width, self.height),
                self.grid,
                kept,
            )
        });
        let Some(state) = state else { return };
        self.outdated = false;
        self.succeeding = true;
        handover::start(state, self.ui.clone());
    }

    /// Lets the old window go that this one goes on for, once this one shows
    /// the session and has the keyboard, or was not given it.
    fn take_over(&mut self, platform: &mut impl Platform) {
        if self.old.is_none() || !self.configured || !self.is_complete() {
            return;
        }
        if self.focused {
            // While the old one offers it: later it could be another's.
            if let Some(text) = self.clipboard.take() {
                platform.copy(text);
            }
        } else if self.waited != Some(true) {
            if self.waited.is_none() {
                self.waited = Some(!platform.schedule_timer(TimerKind::TakeOver, TAKE_OVER));
            }
            if self.waited == Some(false) {
                return;
            }
        }
        if let Some(old) = self.old.take() {
            old.shows();
        }
    }

    /// The lost connection is no more, one way or the other.
    fn found(&mut self, platform: &mut impl Platform) {
        self.withdraw(RECONNECTING, platform);
    }

    /// Takes a notice back that no longer holds.
    fn withdraw(&mut self, notice: &str, platform: &mut impl Platform) {
        if let Some(i) = self.notices.iter().position(|n| n == notice) {
            self.notices.remove(i);
            self.banner_changed(platform);
        }
    }

    fn on_server(&mut self, msg: ServerMsg, platform: &mut impl Platform) {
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
                self.focus_typed();
                self.update_hover(platform);
            }
            ServerMsg::Screen(screen) => {
                let pane = screen.pane;
                self.typed.screen(&screen, Instant::now());
                self.screens.insert(pane, screen);
                if self.layout.as_ref().and_then(|l| l.focused) == Some(pane) {
                    self.restart_blink(platform);
                }
                // The daemon's screen has the selection from the press; the
                // drag goes on from there, maybe in scrolled text.
                if self.pointer.drag_pane() == Some(pane) {
                    self.follow_drag(platform);
                }
                // The text under the pointer may have changed.
                self.update_hover(platform);
            }
            // Asked for only with a new session on a daemon elsewhere.
            ServerMsg::Sessions(sessions) => {
                let detached = sessions.iter().filter(|s| s.detached.is_some()).count();
                if let Some(notice) = left_there(detached, self.daemon_host.as_deref()) {
                    self.detached = Some(notice.clone());
                    self.notify(notice, platform);
                }
                return;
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
            ServerMsg::Clipboard(text) => return platform.copy(text),
            // The link at the vi cursor, for the key that asked: a daemon
            // gets no more opened than keys were pressed here.
            ServerMsg::Open(target) => {
                if std::mem::take(&mut self.may_open)
                    && let Err(e) = links::open(&target)
                {
                    self.notify(e, platform);
                }
            }
            // To the ping behind what was typed.
            ServerMsg::Pong => {
                if self.typed.answered(Instant::now()) {
                    let _ = self.net.send(ClientMsg::Ping);
                }
                platform.schedule_timer(TimerKind::Typed, typed::SETTLE);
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
        self.update_title(platform);
        self.request_redraw(platform);
        self.take_over(platform);
        self.hand_over(platform);
    }

    /// Typed text goes to the focused pane.
    fn focus_typed(&mut self) {
        let focused = self.layout.as_ref().and_then(|l| l.focused);
        let screen = focused.and_then(|id| self.screens.get(&id));
        self.typed.focus(focused, screen);
    }

    fn update_title(&mut self, platform: &mut impl Platform) {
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
            platform.set_title(&title);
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

    pub fn request_redraw(&mut self, platform: &mut impl Platform) {
        self.dirty = true;
        if self.configured && !self.frame_pending {
            self.draw(platform);
        }
    }

    fn buffer_size(&self) -> (u32, u32) {
        let scale = |v: u32| (f64::from(v) * self.scale).round() as u32;
        (scale(self.width), scale(self.height))
    }

    fn draw(&mut self, platform: &mut impl Platform) {
        let (width, height) = self.buffer_size();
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
            silent: self.silent,
        };
        // Drawn in place of the screen, and taken out again: all else goes by
        // what the daemon sent.
        let focused = self.layout.as_ref().and_then(|l| l.focused);
        let guess = focused
            .and_then(|id| self.screens.get(&id))
            .and_then(|screen| self.typed.over(screen, self.silent));
        let sent = guess.and_then(|guess| self.screens.insert(guess.pane, guess));
        let damage = self.canvas.draw(
            &mut self.glyphs,
            &look,
            self.layout.as_ref(),
            &self.screens,
            banner.as_deref(),
            &overlay,
        );
        if let Some(sent) = sent {
            self.screens.insert(sent.pane, sent);
        }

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
        let blur = self.blur_wanted && self.alpha < 255;
        self.frame_pending = platform.present(
            &self.canvas,
            &damage,
            (self.width, self.height),
            self.alpha,
            blur,
        );
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn on_frame(&mut self, platform: &mut impl Platform) {
        self.frame_pending = false;
        if self.dirty {
            self.draw(platform);
        }
    }

    pub fn on_close_requested(&mut self) {
        // Closing the window only detaches; the shells keep running in the daemon.
        self.exit = true;
    }

    pub fn on_configure(
        &mut self,
        new_size: (Option<u32>, Option<u32>),
        platform: &mut impl Platform,
    ) {
        self.width = new_size.0.unwrap_or(self.width);
        self.height = new_size.1.unwrap_or(self.height);
        self.update_grid(platform);
        self.configured = true;
        // A configure must be answered with a new buffer even if a frame is pending.
        self.frame_pending = false;
        self.request_redraw(platform);
    }

    pub fn on_focus(&mut self, focused: bool, platform: &mut impl Platform) {
        if !focused {
            // Releases now go to another window.
            self.swallowed_keys.clear();
        }
        self.focused = focused;
        if focused {
            self.restart_blink(platform);
        }
        self.request_redraw(platform);
        self.take_over(platform);
        self.hand_over(platform);
    }

    /// Follows a new output scale: glyphs at the new size, and the grid
    /// that fits now.
    pub fn on_scale(&mut self, factor: f64, platform: &mut impl Platform) {
        if factor <= 0.0 || factor == self.scale {
            return;
        }
        if let Err(e) = self.glyphs.set_scale(self.font_size, factor as f32) {
            return eprintln!("owlterm: scale {factor}: {e:#}");
        }
        self.scale = factor;
        self.canvas.invalidate();
        if self.configured {
            self.update_grid(platform);
            self.request_redraw(platform);
        }
    }

    /// Handles a key event. Returns `true` when the key was handled as a
    /// local shortcut or forwarded to the daemon.
    pub fn on_key(
        &mut self,
        raw_code: u32,
        action: KeyAction,
        shortcut_key: Option<proto::Key>,
        mods: Mods,
        input: Option<KeyInput>,
        platform: &mut impl Platform,
    ) {
        self.restart_blink(platform);
        if action == KeyAction::Release {
            if let Some(i) = self.swallowed_keys.iter().position(|&k| k == raw_code) {
                self.swallowed_keys.swap_remove(i);
                return;
            }
        } else if let Some(key) = shortcut_key
            && let Some(shortcut) = shortcuts::match_shortcut(key, mods)
            && (shortcut != Shortcut::DismissBanner || self.has_banner())
            && (shortcut != Shortcut::Leave || self.visiting)
        {
            if action == KeyAction::Repeat && !shortcut.repeats() {
                return;
            }
            self.swallow(raw_code);
            match shortcut {
                Shortcut::DismissBanner => self.dismiss_banner(platform),
                Shortcut::ReloadConfig => self.check_config(true, platform),
                Shortcut::Split(dir) => self.send(ClientMsg::Split(dir)),
                Shortcut::Leave => {
                    let _ = self.leave.send(());
                }
                Shortcut::Close => self.send(ClientMsg::Close),
                Shortcut::Focus(dir) => self.send(ClientMsg::Focus(dir)),
                Shortcut::Copy => {
                    self.sync_drag();
                    self.send(ClientMsg::Copy);
                }
                Shortcut::Paste => {
                    // It may go out without passing here.
                    if self.typed.other(Instant::now()) {
                        self.send(ClientMsg::Ping);
                    }
                    platform.paste();
                }
                Shortcut::Search => self.send(ClientMsg::Key(KeyInput {
                    key: proto::Key::Char('f'),
                    shifted: Some('F'),
                    keypad: false,
                    mods: Mods {
                        ctrl: true,
                        shift: true,
                        alt: false,
                        logo: false,
                        caps_lock: false,
                        num_lock: false,
                    },
                    action: KeyAction::Press,
                    text: String::new(),
                })),
            }
            return;
        }
        match input {
            Some(input) => {
                self.may_open |= action == KeyAction::Press;
                self.send(ClientMsg::Key(input));
                self.request_redraw(platform);
            }
            None if action == KeyAction::Press => self.swallow(raw_code),
            None => {}
        }
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn on_paste(&mut self, text: String) {
        self.send(ClientMsg::Paste(text));
    }

    fn swallow(&mut self, raw_code: u32) {
        if !self.swallowed_keys.contains(&raw_code) {
            self.swallowed_keys.push(raw_code);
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
    fn restart_blink(&mut self, platform: &mut impl Platform) {
        self.blink.until = Instant::now() + BLINK_FOR;
        if !self.blink.on {
            self.blink.on = true;
            self.request_redraw(platform);
        }
        if self.blink.running || !self.blinks() {
            return;
        }
        self.blink.running = platform.schedule_timer(TimerKind::Blink, BLINK_INTERVAL);
    }

    pub fn on_timer(&mut self, kind: TimerKind, mods: Mods, platform: &mut impl Platform) {
        match kind {
            TimerKind::Blink => {
                // Blinking stops after a while (WCAG 2.2.2), with the cursor shown.
                let done = !self.blinks() || Instant::now() >= self.blink.until;
                self.blink.on = done || !self.blink.on;
                self.request_redraw(platform);
                if done {
                    self.blink.running = false;
                } else {
                    self.blink.running = platform.schedule_timer(TimerKind::Blink, BLINK_INTERVAL);
                }
            }
            TimerKind::ConfigReload => match self.reload_at {
                Some(at) if Instant::now() < at => {
                    platform.schedule_timer(TimerKind::ConfigReload, at - Instant::now());
                }
                _ => {
                    self.reload_at = None;
                    self.check_config(false, platform);
                }
            },
            TimerKind::Typed => {
                self.typed.settle(Instant::now());
                self.request_redraw(platform);
            }
            TimerKind::TakeOver => {
                self.waited = Some(true);
                self.take_over(platform);
            }
            TimerKind::Autoscroll => {
                if let Some(next) = self.autoscroll_tick(mods) {
                    platform.schedule_timer(TimerKind::Autoscroll, next);
                }
            }
        }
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

    pub fn has_banner(&self) -> bool {
        !self.config_problems.is_empty() || !self.notices.is_empty()
    }

    /// The banner's height in buffer pixels, 0 without one.
    pub fn top(&self) -> u32 {
        if self.has_banner() {
            render::banner_height(&self.glyphs)
        } else {
            0
        }
    }

    /// Shows `message` in the banner, unless it is there already.
    pub fn notify(&mut self, message: String, platform: &mut impl Platform) {
        eprintln!("owlterm: {message}");
        if self.notices.contains(&message) {
            return;
        }
        let had_banner = self.has_banner();
        self.notices.push(message);
        // A new banner takes a line from the grid.
        if !had_banner && self.configured {
            self.update_grid(platform);
        }
        self.request_redraw(platform);
    }

    pub fn dismiss_banner(&mut self, platform: &mut impl Platform) {
        if !self.config_problems.is_empty() {
            self.config_problems.remove(0);
        } else if !self.notices.is_empty() {
            self.notices.remove(0);
        }
        self.banner_changed(platform);
    }

    /// Without a banner, its line goes back to the grid.
    fn banner_changed(&mut self, platform: &mut impl Platform) {
        if self.configured {
            self.update_grid(platform);
        }
        self.request_redraw(platform);
    }

    /// Whether `pos`, in logical pixels, is on the banner.
    pub fn on_banner(&self, pos: (f64, f64)) -> bool {
        self.has_banner() && pos.1 * self.scale < f64::from(self.top())
    }

    /// Reloads the config once saves have settled: an editor may write
    /// the file in steps, each a change.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn on_config_touched(&mut self, platform: &mut impl Platform) {
        let waiting = self.reload_at.is_some();
        self.reload_at = Some(Instant::now() + RELOAD_DELAY);
        if waiting {
            return;
        }
        if !platform.schedule_timer(TimerKind::ConfigReload, RELOAD_DELAY) {
            self.reload_at = None;
            self.check_config(false, platform);
        }
    }

    pub fn on_config_poll(&mut self, platform: &mut impl Platform) {
        self.check_config(false, platform);
    }

    /// Reads the config file again if it changed, or anyway with `force`
    /// (Ctrl+Shift+R). One that does not load leaves the settings as they
    /// are; one that does clears its banner.
    fn check_config(&mut self, force: bool, platform: &mut impl Platform) {
        if !force && config::stamp() == self.config_stamp {
            return;
        }
        let loaded = config::Config::load();
        self.config_stamp = loaded.stamp;
        self.config_problems = loaded.problems;
        if self.config_problems.is_empty() {
            self.apply_config(&loaded.config, platform);
        }
        if self.configured {
            self.update_grid(platform);
        }
        self.request_redraw(platform);
    }

    fn apply_config(&mut self, config: &config::Config, platform: &mut impl Platform) {
        let size = self.font_flag.or(config.font.size).unwrap_or(FONT_SIZE);
        if size != self.font_size || config.font.family != self.font_family {
            let glyphs = Glyphs::load(size, config.font.family.as_deref()).and_then(|mut g| {
                g.set_scale(size, self.scale as f32)?;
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
        self.option_as_alt = config.keyboard.option_as_alt.unwrap_or_default();
        self.cursor_shape = config.cursor_shape();
        self.cursor_blink = config.cursor.blink.unwrap_or(false);
        self.mark = config.mark();
        self.remote_programs = config.remote_programs();
        self.restart_blink(platform);
        self.send(ClientMsg::Config(config.term()));
        self.canvas.invalidate();
        if self.configured {
            self.update_grid(platform);
        }
    }

    /// The padding in buffer pixels.
    pub fn pad(&self) -> u32 {
        (f64::from(self.padding) * self.scale).round() as u32
    }

    /// Tells the daemon the grid size for the current window and scale.
    fn update_grid(&mut self, platform: &mut impl Platform) {
        let (width, height) = self.buffer_size();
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
            if self.count_detached {
                self.send(ClientMsg::Sessions);
            }
        } else if grid != self.grid {
            self.send(ClientMsg::Resize {
                cols: grid.0,
                rows: grid.1,
            });
        }
        self.grid = grid;
        // Cells moved under the pointer: a banner, a font, a scale.
        self.update_hover(platform);
    }
}

/// What to tell of `detached` sessions on `host` when a window starts one
/// more there: they pile up unseen otherwise.
fn left_there(detached: usize, host: Option<&str>) -> Option<String> {
    let sessions = match detached {
        0 => return None,
        1 => "1 detached session".to_owned(),
        n => format!("{n} detached sessions"),
    };
    let host = host.map(|host| format!(" on {host}")).unwrap_or_default();
    Some(format!("{sessions}{host}: see `owlterm ctl sessions`"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detached_sessions_elsewhere_are_told_of() {
        assert_eq!(left_there(0, Some("server")), None);
        assert_eq!(
            left_there(1, Some("server")).as_deref(),
            Some("1 detached session on server: see `owlterm ctl sessions`")
        );
        assert_eq!(
            left_there(4, None).as_deref(),
            Some("4 detached sessions: see `owlterm ctl sessions`")
        );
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
