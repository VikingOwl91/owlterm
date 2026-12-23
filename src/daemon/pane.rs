//! One pane: a shell on a PTY plus the terminal state it drives. All of it
//! lives in the daemon; clients only ever see `Screen` snapshots.

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::MetadataExt;
use std::panic::{self, AssertUnwindSafe};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Instant;

use alacritty_terminal::event::{Event, EventListener};
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::grid::Scroll;
use alacritty_terminal::index::{Column, Line, Point, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::cell::{Flags, Hyperlink};
use alacritty_terminal::term::color::Colors;
use alacritty_terminal::term::search::Match;
use alacritty_terminal::term::{
    ClipboardType, Config, Term, TermMode, point_to_viewport, viewport_to_point,
};
use alacritty_terminal::vi_mode::ViMotion;
use alacritty_terminal::vte::ansi::{Color, CursorShape, CursorStyle, NamedColor, Processor, Rgb};
use anyhow::{Context, Result};
use parking_lot::{Mutex, MutexGuard};
use tokio::io::unix::AsyncFd;
use tokio::sync::{broadcast, mpsc, watch};

use super::bindings::{self, Action, Jump};
use super::search::Search;
use super::{keys, osc, state, tail, xtversion};
use crate::palette::{Palette, dim};
use crate::proto::{self, PaneId, Screen, Underline};

pub struct Size {
    pub cols: u16,
    pub rows: u16,
}

impl Dimensions for Size {
    fn total_lines(&self) -> usize {
        self.rows as usize
    }
    fn screen_lines(&self) -> usize {
        self.rows as usize
    }
    fn columns(&self) -> usize {
        self.cols as usize
    }
}

type ColorFormatter = Arc<dyn Fn(Rgb) -> String + Send + Sync>;

/// A reply to a terminal query, waiting to be written to the PTY.
enum Reply {
    Text(String),
    /// OSC 4/10/11/12 query: needs the current palette, which only the
    /// terminal has, so it is resolved after the parser returns.
    Color(usize, ColorFormatter),
    /// Kitty keyboard query (CSI ? u). alacritty_terminal 0.26 answers it
    /// from the push stack, which CSI = u does not touch, so the reply is
    /// rebuilt from the flags in effect.
    KeyboardMode,
}

fn is_keyboard_mode_report(text: &str) -> bool {
    text.strip_prefix("\x1b[?")
        .and_then(|rest| rest.strip_suffix('u'))
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// Collects what the terminal wants to tell the outside world. Replies are
/// queued in order and flushed after each parse: programs like fish send a
/// colour query followed by DA1 and treat the DA1 answer as "no more
/// replies", so a colour answer must not overtake or trail it.
/// A pane's OSC 52 copy, for the windows that show the pane.
pub type Copy = (PaneId, String);

struct Listener {
    pane: PaneId,
    replies: Arc<Mutex<Vec<Reply>>>,
    title: Arc<Mutex<String>>,
    clipboard: broadcast::Sender<Copy>,
}

impl EventListener for Listener {
    fn send_event(&self, event: Event) {
        match event {
            Event::PtyWrite(text) if is_keyboard_mode_report(&text) => {
                self.replies.lock().push(Reply::KeyboardMode)
            }
            Event::PtyWrite(text) => self.replies.lock().push(Reply::Text(text)),
            Event::ColorRequest(index, format) => {
                self.replies.lock().push(Reply::Color(index, format))
            }
            // OSC 52 writes. The engine refuses reads (its default policy);
            // the primary selection is left alone.
            Event::ClipboardStore(ClipboardType::Clipboard, text) if text.len() <= MAX_COPY => {
                let _ = self.clipboard.send((self.pane, text));
            }
            // A program sets it: kept short enough for a frame and a window.
            Event::Title(title) => *self.title.lock() = proto::fit_title(&title).to_owned(),
            Event::ResetTitle => self.title.lock().clear(),
            _ => {}
        }
    }
}

/// What a program prints, on its way to the terminal.
struct Stream {
    parser: Processor,
    xtversion: xtversion::Scanner,
    limit: osc::Limit,
    tail: tail::Tail,
    /// Where the terminal puts its answers.
    replies: Arc<Mutex<Vec<Reply>>>,
}

impl Stream {
    fn new(replies: Arc<Mutex<Vec<Reply>>>) -> Stream {
        Stream {
            parser: Processor::new(),
            xtversion: Default::default(),
            limit: osc::Limit::new(MAX_OSC),
            tail: Default::default(),
            replies,
        }
    }

    fn feed(&mut self, term: &mut Term<Listener>, bytes: &[u8]) {
        // Split the parse at each XTVERSION query so its reply queues in
        // order with the replies vte produces.
        let mut rest = bytes;
        while let Some(len) = self.xtversion.find(rest) {
            let (query, after) = rest.split_at(len);
            self.parse(term, query);
            let reply = Reply::Text(xtversion::REPLY.to_owned());
            self.replies.lock().push(reply);
            rest = after;
        }
        self.parse(term, rest);
    }

    fn parse(&mut self, term: &mut Term<Listener>, bytes: &[u8]) {
        self.limit.pass(bytes, |bytes| {
            self.tail.follow(bytes);
            advance(&mut self.parser, term, bytes);
        });
    }

    /// Until when vte holds back a synchronized update the program has not
    /// ended. One that does not, or crashed, gets no longer than the time
    /// vte sets: then what there is shows.
    fn held_until(&self) -> Option<Instant> {
        self.parser.sync_timeout().sync_timeout()
    }

    fn end_update(&mut self, term: &mut Term<Listener>) {
        end_update(&mut self.parser, term);
    }

    /// The answers since the last call, as bytes for the program.
    fn answers(&self, term: &Term<Listener>, palette: &Palette) -> Vec<Vec<u8>> {
        let replies = std::mem::take(&mut *self.replies.lock());
        let text = |reply| reply_text(reply, term, palette).into_bytes();
        replies.into_iter().map(text).collect()
    }

    /// What a fresh stream has to be fed first to go on from here.
    fn unfinished(&self) -> &[u8] {
        if self.limit.skipping() {
            // As much of a sequence as it takes to ignore the rest of it.
            return b"\x1b]x";
        }
        self.tail.held()
    }
}

/// Bytes on their way to the PTY.
enum Input {
    /// Typed, pasted or reported: what the user did.
    Typed(Vec<u8>),
    /// The terminal's answer to a query.
    Reply(Vec<u8>),
}

pub struct Pane {
    pub id: PaneId,
    term: Mutex<Term<Listener>>,
    /// Locked after `term`, never before.
    stream: Arc<Mutex<Stream>>,
    title: Arc<Mutex<String>>,
    /// Bumped on every change; clients compare it with what they last sent.
    pub generation: AtomicU64,
    /// The bytes its programs have written. What a window does to the
    /// view changes `generation` and not this.
    pub output: AtomicU64,
    input: mpsc::UnboundedSender<Input>,
    /// Bytes of answers queued and not written yet.
    replies_queued: Arc<AtomicUsize>,
    master: Arc<AsyncFd<File>>,
    pid: u32,
    shell: Option<Shell>,
    /// The terminal's device number, as a program's standard input has it.
    tty: u64,
    /// Requested size; applied once it has been stable for `RESIZE_SETTLE`.
    resize_req: watch::Sender<(u16, u16)>,
    /// Locked after `term`, never before.
    search: Mutex<Option<Search>>,
    /// Never held while locking `term`.
    palette: Mutex<Palette>,
    /// Lines of history the terminal keeps. Locked after `term`.
    history: Mutex<usize>,
    /// The programs of the foreground job as last looked up.
    foreground: Mutex<Vec<proto::Program>>,
    /// Input and answers queued and not written yet.
    queued: Arc<AtomicUsize>,
    /// Read by the tasks that read and write the PTY, around each read
    /// and write; written to keep both still.
    quiet: Arc<tokio::sync::RwLock<()>>,
    /// Goes with the pane, which ends the tasks that read and write the
    /// PTY: a job the shell left behind may keep that open.
    _open: watch::Sender<()>,
}

/// What a pane is built from, whether its shell was started or taken
/// over.
struct Parts {
    id: PaneId,
    master: OwnedFd,
    pid: u32,
    tty: u64,
    title: String,
    palette: Palette,
    history: usize,
    clipboard: broadcast::Sender<Copy>,
    exit: Exit,
}

/// A handle on the shell's process. Its pid names another process once
/// the shell is reaped and the number is given out again; this never does.
#[cfg(target_os = "linux")]
#[derive(Clone)]
struct Shell(Arc<OwnedFd>);

#[cfg(target_os = "linux")]
impl Shell {
    /// For a child that is not reaped yet. None if it is gone, or on a
    /// kernel before 5.3.
    fn open(pid: u32) -> Option<Shell> {
        // SAFETY: pidfd_open returns a new fd or -1.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, libc::PIDFD_NONBLOCK) };
        // SAFETY: a fresh fd nothing else owns.
        (fd >= 0).then(|| Shell(Arc::new(unsafe { OwnedFd::from_raw_fd(fd as i32) })))
    }

    fn signal(&self, signal: i32) -> std::io::Result<()> {
        let info = std::ptr::null::<libc::siginfo_t>();
        // SAFETY: pidfd_send_signal on our own fd, as kill(2) would.
        let sent = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                self.0.as_raw_fd(),
                signal,
                info,
                0,
            )
        };
        if sent < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }
}

/// A handle on the shell's process. A `reaped` guard keeps `signal()` from
/// hitting a recycled pid once `Exit::wait` has reaped the child.
#[cfg(target_os = "macos")]
#[derive(Clone)]
struct Shell {
    pid: u32,
    reaped: Arc<Mutex<bool>>,
    /// kqueue watching `EVFILT_PROC`/`NOTE_EXIT`; None if the child already exited.
    kq: Option<Arc<OwnedFd>>,
}

#[cfg(target_os = "macos")]
impl Shell {
    fn open(pid: u32) -> Option<Shell> {
        // SAFETY: kqueue returns a new fd or -1.
        let raw = unsafe { libc::kqueue() };
        if raw < 0 {
            return None;
        }
        // SAFETY: a fresh fd nothing else owns.
        let kq = unsafe { OwnedFd::from_raw_fd(raw) };
        set_cloexec(&kq).ok()?;
        let ev = libc::kevent {
            ident: pid as libc::uintptr_t,
            filter: libc::EVFILT_PROC,
            flags: libc::EV_ADD | libc::EV_ONESHOT,
            fflags: libc::NOTE_EXIT,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        // SAFETY: registering a single kevent on our own kqueue fd.
        let rc = unsafe {
            libc::kevent(
                kq.as_raw_fd(),
                &ev,
                1,
                std::ptr::null_mut(),
                0,
                std::ptr::null(),
            )
        };
        let kq = if rc < 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
                None
            } else {
                return None;
            }
        } else {
            Some(Arc::new(kq))
        };
        Some(Shell {
            pid,
            reaped: Arc::new(Mutex::new(false)),
            kq,
        })
    }

    fn signal(&self, signal: i32) -> std::io::Result<()> {
        let reaped = self.reaped.lock();
        if *reaped {
            return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
        }
        // SAFETY: `pid` is unreaped while `reaped` is locked and false.
        if unsafe { libc::kill(self.pid as libc::pid_t, signal) } < 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }
}

/// How a pane learns that its shell is gone.
enum Exit {
    /// Started here.
    Child(Box<tokio::process::Child>),
    /// Started by the image this one replaced: still a child, known by
    /// its pid only.
    Adopted,
}

impl Exit {
    /// Returns once the shell `pid` is gone, and reaps it.
    async fn wait(self, pid: u32, shell: Option<Shell>) {
        match self {
            Exit::Child(mut child) => {
                let _ = child.wait().await;
                #[cfg(target_os = "macos")]
                if let Some(shell) = shell {
                    *shell.reaped.lock() = true;
                }
            }
            Exit::Adopted => {
                #[cfg(target_os = "linux")]
                {
                    // Readable once the process ends. Without one there is
                    // nothing to wait for.
                    // SAFETY: the AsyncFd shares the fd until drop.
                    if let Some(Ok(fd)) = shell.map(|shell| unsafe { AsyncFd::register(shell.0) }) {
                        let _ = fd.readable().await;
                    }
                    // SAFETY: waitpid on a child of this process.
                    unsafe { libc::waitpid(pid as i32, std::ptr::null_mut(), libc::WNOHANG) };
                }
                #[cfg(target_os = "macos")]
                {
                    if let Some(kq) = shell.as_ref().and_then(|s| s.kq.clone())
                        && let Ok(mut sigchld) =
                            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::child())
                    {
                        let zero = libc::timespec {
                            tv_sec: 0,
                            tv_nsec: 0,
                        };
                        loop {
                            let rc = {
                                let mut out = [std::mem::MaybeUninit::<libc::kevent>::uninit(); 1];
                                // SAFETY: polling a single kevent on our own kqueue fd.
                                unsafe {
                                    libc::kevent(
                                        kq.as_raw_fd(),
                                        std::ptr::null(),
                                        0,
                                        out.as_mut_ptr().cast(),
                                        1,
                                        &zero,
                                    )
                                }
                            };
                            if rc > 0 {
                                break;
                            }
                            if rc < 0
                                && std::io::Error::last_os_error().raw_os_error()
                                    != Some(libc::EINTR)
                            {
                                break;
                            }
                            if sigchld.recv().await.is_none() {
                                break;
                            }
                        }
                    }
                    if let Some(shell) = shell {
                        let mut reaped = shell.reaped.lock();
                        // SAFETY: waitpid on a child of this process.
                        unsafe { libc::waitpid(pid as i32, std::ptr::null_mut(), libc::WNOHANG) };
                        *reaped = true;
                    } else {
                        // SAFETY: waitpid on a child of this process.
                        unsafe { libc::waitpid(pid as i32, std::ptr::null_mut(), libc::WNOHANG) };
                    }
                }
            }
        }
    }
}

/// A pane as a daemon that replaces itself hands it on. The shell and
/// its PTY stay; this is what the next image needs to take them over.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct Saved {
    pub id: PaneId,
    pub pid: u32,
    /// The PTY master, by its number in this process.
    pub fd: i32,
    tty: u64,
    cols: u16,
    rows: u16,
    title: String,
    history: usize,
    palette: (u32, u32, [u32; 16]),
    /// The terminal and what its program has not finished sending, as
    /// `state::save` wrote them, in the form `format`. An
    /// image that reads another form starts the pane with a blank screen.
    format: u32,
    term: Vec<u8>,
}

/// How long a requested size must hold before the grid is reflowed and the
/// shell gets SIGWINCH. Dragging a window edge changes the grid every few
/// pixels; shells like fish redraw their prompt on every SIGWINCH while the
/// grid re-wraps underneath them, which leaves stale prompt fragments.
const RESIZE_SETTLE: std::time::Duration = std::time::Duration::from_millis(25);

/// Answers queued for a program beyond this many bytes are dropped. One
/// that asks and never reads, in raw mode (a query in a loop, a binary
/// sent to the terminal), would queue them until the daemon ran out of
/// memory, and it is not waiting for them.
const MAX_REPLIES: usize = 64 << 10;

/// The least time between two looks at the foreground job while a pane
/// prints.
const PROBE_INTERVAL: std::time::Duration = std::time::Duration::from_millis(250);
/// How long a job counts as new: it may still be about to exec, or to
/// start what it wraps, so its processes are read on every look.
const JOB_NEW: std::time::Duration = std::time::Duration::from_secs(1);
/// How often the processes of a job that is not new are read again.
const JOB_RESCAN: std::time::Duration = std::time::Duration::from_secs(2);
/// The most programs of a job a pane names.
const MAX_PROGRAMS: usize = 16;

/// OSC 52 copies larger than this are dropped.
const MAX_COPY: usize = 1 << 20;
/// The longest OSC sequence: such a copy in base64, which is a third
/// longer, and room to spare. A longer copy that is cut short here is
/// still too large, and not taken in part.
const MAX_OSC: usize = 2 * MAX_COPY;

/// An OSC 8 link with a longer target, or one past this many on a screen,
/// is shown as plain text: a `Screen` has to fit a frame, and a target cut
/// short would open something else.
const MAX_LINK: usize = 2048;
const MAX_LINKS: usize = 1024;

pub struct SpawnOpts<'a> {
    /// Program and arguments, never empty.
    pub argv: &'a [String],
    pub cwd: Option<&'a std::path::Path>,
    pub cols: u16,
    pub rows: u16,
    /// Where OSC 52 copies go.
    pub clipboard: &'a broadcast::Sender<Copy>,
    pub config: &'a proto::TermConfig,
    /// The daemon's instance, for OWLTERM_DAEMON.
    pub instance: &'a str,
    /// Prefix argv[0] with `-` so the shell starts as a login shell.
    pub login_shell: bool,
}

fn login_arg0(program: &str) -> Option<String> {
    let name = std::path::Path::new(program).file_name()?.to_str()?;
    if name.is_empty() || name.starts_with('-') {
        return None;
    }
    Some(format!("-{name}"))
}

impl Pane {
    /// Starts the shell. `changed` is bumped on any output, `exited` gets the
    /// pane id once the shell is gone.
    pub fn spawn(
        id: PaneId,
        opts: SpawnOpts,
        changed: Arc<watch::Sender<u64>>,
        exited: mpsc::UnboundedSender<PaneId>,
    ) -> Result<Arc<Pane>> {
        let ws = winsize(opts.cols, opts.rows);
        let pty = nix::pty::openpty(Some(&ws), None).context("openpty")?;
        set_cloexec(&pty.master)?;
        set_cloexec(&pty.slave)?;
        set_nonblocking(&pty.master)?;
        let tty = File::from(pty.slave.try_clone()?).metadata()?.rdev();

        let mut cmd = tokio::process::Command::new(&opts.argv[0]);
        cmd.args(&opts.argv[1..]);
        if opts.login_shell
            && let Some(arg0) = login_arg0(&opts.argv[0])
        {
            cmd.arg0(arg0);
        }
        if let Some(dir) = opts.cwd {
            cmd.current_dir(dir);
        }
        cmd.env("TERM", "xterm-256color")
            .env("COLORTERM", "truecolor")
            .env("TERM_PROGRAM", "owlterm")
            .env("TERM_PROGRAM_VERSION", env!("CARGO_PKG_VERSION"))
            .env("OWLTERM_PANE", id.to_string())
            .env("OWLTERM_DAEMON", opts.instance)
            .env_remove(crate::ready::ENV)
            .stdin(pty.slave.try_clone()?)
            .stdout(pty.slave.try_clone()?)
            .stderr(pty.slave);
        // SAFETY: only async-signal-safe calls between fork and exec.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = cmd
            .spawn()
            .with_context(|| format!("spawning {}", opts.argv[0]))?;
        let pid = child.id().unwrap_or(0);

        let config = term_options(opts.config);
        let size = Size {
            cols: opts.cols,
            rows: opts.rows,
        };
        let parts = Parts {
            id,
            master: pty.master,
            pid,
            tty,
            title: String::new(),
            palette: Palette::new(opts.config),
            history: config.scrolling_history,
            clipboard: opts.clipboard.clone(),
            exit: Exit::Child(Box::new(child)),
        };
        Pane::start(
            parts,
            |listener| (Term::new(config, &size, listener), Vec::new()),
            changed,
            exited,
        )
    }

    /// A pane around a shell that runs: its terminal from `term`, with the
    /// `unfinished` output of the stream before, its tasks started.
    fn start(
        parts: Parts,
        term: impl FnOnce(Listener) -> (Term<Listener>, Vec<u8>),
        changed: Arc<watch::Sender<u64>>,
        exited: mpsc::UnboundedSender<PaneId>,
    ) -> Result<Arc<Pane>> {
        let Parts {
            id,
            master,
            pid,
            tty,
            title,
            palette,
            history,
            clipboard,
            exit,
        } = parts;
        // Before anything waits for the shell, which reaps it.
        let shell = Shell::open(pid);
        let (input_tx, mut input_rx) = mpsc::unbounded_channel::<Input>();
        let replies_queued = Arc::new(AtomicUsize::new(0));
        let title = Arc::new(Mutex::new(title));
        let queued = Arc::new(AtomicUsize::new(0));
        let quiet = Arc::new(tokio::sync::RwLock::new(()));
        let replies = Arc::new(Mutex::new(Vec::new()));
        let listener = Listener {
            pane: id,
            replies: replies.clone(),
            title: title.clone(),
            clipboard,
        };
        let (mut term, unfinished) = term(listener);
        let mut stream = Stream::new(replies);
        stream.feed(&mut term, &unfinished);
        let stream = Arc::new(Mutex::new(stream));
        let size = (term.columns() as u16, term.screen_lines() as u16);
        // SAFETY: the File is moved into the AsyncFd and owned by it until drop.
        let master = Arc::new(
            unsafe { AsyncFd::register(File::from(master)) }.map_err(|e| e.into_parts().1)?,
        );

        let (open, mut reading) = watch::channel(());
        let mut writing = open.subscribe();
        let pane = Arc::new(Pane {
            id,
            term: Mutex::new(term),
            stream: stream.clone(),
            title,
            generation: AtomicU64::new(1),
            output: AtomicU64::new(0),
            input: input_tx,
            replies_queued: replies_queued.clone(),
            master: master.clone(),
            pid,
            shell: shell.clone(),
            tty,
            resize_req: watch::channel(size).0,
            search: Mutex::new(None),
            palette: Mutex::new(palette),
            history: Mutex::new(history),
            foreground: Mutex::default(),
            queued: queued.clone(),
            quiet: quiet.clone(),
            _open: open,
        });

        let resizer = Arc::downgrade(&pane);
        let mut req = pane.resize_req.subscribe();
        let resize_changed = changed.clone();
        tokio::spawn(async move {
            while req.changed().await.is_ok() {
                // Debounce: restart the timer on every new request.
                loop {
                    tokio::select! {
                        _ = tokio::time::sleep(RESIZE_SETTLE) => break,
                        res = req.changed() => if res.is_err() { return },
                    }
                }
                let (cols, rows) = *req.borrow_and_update();
                let Some(pane) = resizer.upgrade() else {
                    return;
                };
                if pane.apply_resize(cols, rows) {
                    resize_changed.send_modify(|g| *g += 1);
                }
            }
        });

        // Output is the cue to look at the foreground job: a program that
        // starts or ends prints, or the shell does on its behalf. One cue
        // waits while a look runs; the reader's end closes the channel.
        let (cue_tx, mut cue_rx) = mpsc::channel::<()>(1);
        // A shell taken over may print nothing for a while.
        let _ = cue_tx.try_send(());
        let prober = Arc::downgrade(&pane);
        let probe_changed = changed.clone();
        tokio::spawn(async move {
            let mut probe = Probe::default();
            let mut again = false;
            loop {
                let cued = !std::mem::take(&mut again);
                if cued && cue_rx.recv().await.is_none() {
                    return;
                }
                let Some(pane) = prober.upgrade() else {
                    return;
                };
                let group = pane.foreground_group();
                // One more look without a cue: after output, as the echo
                // of a command line comes before its job and the job may
                // print nothing; at a job just started, as it may exec
                // without printing.
                again = cued || probe.group != group;
                if let Some(programs) = probe.look(group, pane.pid, pane.tty).await
                    && std::mem::replace(&mut *pane.foreground.lock(), programs.clone()) != programs
                {
                    probe_changed.send_modify(|g| *g += 1);
                }
                drop(pane);
                tokio::time::sleep(PROBE_INTERVAL).await;
            }
        });

        // PTY -> terminal state.
        let reader = Arc::downgrade(&pane);
        let rd_fd = master.clone();
        let rd_quiet = quiet.clone();
        tokio::spawn(async move {
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                let held_until = stream.lock().held_until();
                let mut ready = tokio::select! {
                    biased;
                    _ = reading.changed() => break,
                    () = until(held_until) => None,
                    ready = rd_fd.readable() => match ready {
                        Ok(guard) => Some(guard),
                        Err(_) => break,
                    },
                };
                // Not while the pane is saved: what is not read waits in
                // the kernel for whoever reads next.
                let _reading = rd_quiet.read().await;
                let read = match &mut ready {
                    None => None,
                    Some(guard) => match guard.try_io(|f| f.get_ref().read(&mut buf)) {
                        Ok(Ok(0)) | Ok(Err(_)) => break, // EOF or EIO once the shell is gone
                        Ok(Ok(n)) => Some(n),
                        Err(_would_block) => continue,
                    },
                };
                {
                    let Some(pane) = reader.upgrade() else { break };
                    let mut term = pane.term.lock();
                    let mut stream = stream.lock();
                    match read {
                        Some(n) => {
                            pane.output.fetch_add(n as u64, Ordering::Relaxed);
                            stream.feed(&mut term, &buf[..n]);
                        }
                        None => stream.end_update(&mut term),
                    }
                    for answer in stream.answers(&term, &pane.palette()) {
                        pane.reply(answer);
                    }
                    drop(stream);
                    drop(term);
                    pane.generation.fetch_add(1, Ordering::Relaxed);
                    changed.send_modify(|g| *g += 1);
                    let _ = cue_tx.try_send(());
                }
                tokio::task::yield_now().await;
            }
        });

        // Input -> PTY.
        let wr_fd = master;
        tokio::spawn(async move {
            while let Some(input) = input_rx.recv().await {
                let (Input::Typed(data) | Input::Reply(data)) = &input;
                let mut rest = &data[..];
                while !rest.is_empty() {
                    let ready = tokio::select! {
                        _ = writing.changed() => return,
                        ready = wr_fd.writable() => ready,
                    };
                    let Ok(mut guard) = ready else { return };
                    let _writing = quiet.read().await;
                    // Read before the write: a write that would block
                    // empties the guard.
                    let hung_up = guard.ready().is_write_closed();
                    match guard.try_io(|f| f.get_ref().write(rest)) {
                        Ok(Ok(n)) => rest = &rest[n..],
                        Ok(Err(_)) => return,
                        // Hung up with input it never took. From here on
                        // the terminal counts as writable for good, so
                        // waiting for that would not wait.
                        Err(_would_block) if hung_up => return,
                        Err(_would_block) => continue,
                    }
                }
                if let Input::Reply(data) = &input {
                    replies_queued.fetch_sub(data.len(), Ordering::Relaxed);
                }
                queued.fetch_sub(1, Ordering::Relaxed);
            }
        });

        tokio::spawn(async move {
            exit.wait(pid, shell).await;
            let _ = exited.send(id);
        });

        Ok(pane)
    }

    /// Takes over a shell the image before this one started, with its
    /// PTY `master` and the screen it had. A screen saved in a form this
    /// image does not read comes back blank; the shell goes on.
    pub fn adopt(
        saved: Saved,
        master: OwnedFd,
        clipboard: &broadcast::Sender<Copy>,
        changed: Arc<watch::Sender<u64>>,
        exited: mpsc::UnboundedSender<PaneId>,
    ) -> Result<Arc<Pane>> {
        let (fg, bg, ansi) = saved.palette;
        let parts = Parts {
            id: saved.id,
            master,
            pid: saved.pid,
            tty: saved.tty,
            title: saved.title,
            palette: Palette { fg, bg, ansi },
            history: saved.history,
            clipboard: clipboard.clone(),
            exit: Exit::Adopted,
        };
        let (id, format, history) = (saved.id, saved.format, saved.history);
        let blank = Size {
            cols: saved.cols,
            rows: saved.rows,
        };
        let term = move |listener: Listener| {
            // The listener goes into whichever terminal is made.
            let spare = Listener {
                pane: listener.pane,
                replies: listener.replies.clone(),
                title: listener.title.clone(),
                clipboard: listener.clipboard.clone(),
            };
            let restored = if format == state::FORMAT {
                state::restore(&saved.term, history, listener)
            } else {
                Err(anyhow::anyhow!("saved in form {format}"))
            };
            restored.unwrap_or_else(|e| {
                eprintln!("pane {id}: its screen is lost ({e:#}), its shell goes on");
                let config = Config {
                    scrolling_history: history,
                    ..term_options(&Default::default())
                };
                (Term::new(config, &blank, spare), Vec::new())
            })
        };
        Pane::start(parts, term, changed, exited)
    }

    /// Keeps the pane still: nothing is read from its PTY or written to
    /// it until the returned guard is dropped. Waits for a read or write
    /// under way.
    pub async fn freeze(&self) -> tokio::sync::OwnedRwLockWriteGuard<()> {
        self.quiet.clone().write_owned().await
    }

    /// Whether everything typed and answered has gone to the PTY.
    pub fn flushed(&self) -> bool {
        self.queued.load(Ordering::Relaxed) == 0
    }

    /// What the next image needs to take the pane over. For a frozen
    /// pane, or what it reads meanwhile is lost.
    pub fn save(&self) -> Result<Saved> {
        let mut term = self.term.lock();
        let mut stream = self.stream.lock();
        let palette = self.palette();
        if stream.held_until().is_some() {
            // The next image shows the rest of the update as it comes.
            stream.end_update(&mut term);
            let answers = stream.answers(&term, &palette).concat();
            // Straight to the program, as the writer is still; but not past
            // input that waits there, which is not handed on.
            if self.flushed() {
                let _ = self.master.get_ref().write(&answers);
            }
        }
        Ok(Saved {
            id: self.id,
            pid: self.pid,
            fd: self.master.get_ref().as_raw_fd(),
            tty: self.tty,
            cols: term.columns() as u16,
            rows: term.screen_lines() as u16,
            title: self.title(),
            history: *self.history.lock(),
            palette: (palette.fg, palette.bg, palette.ansi),
            format: state::said(),
            term: state::save(&mut term, stream.unfinished())?,
        })
    }

    /// Tells a full-screen program to draw again, as after a resize: the
    /// scroll region and tab stops it set did not come along.
    pub fn redraw_full_screen(&self) {
        let full_screen = self.term.lock().mode().contains(TermMode::ALT_SCREEN);
        if let Some(group) = self.foreground_group().filter(|_| full_screen) {
            // SAFETY: a signal to the job on our own terminal.
            unsafe { libc::kill(-(group as i32), libc::SIGWINCH) };
        }
    }

    pub fn write(&self, data: Vec<u8>) {
        self.queued.fetch_add(1, Ordering::Relaxed);
        if self.input.send(Input::Typed(data)).is_err() {
            self.queued.fetch_sub(1, Ordering::Relaxed);
        }
    }

    /// Queues the answer to a query, unless `MAX_REPLIES` already wait.
    fn reply(&self, data: Vec<u8>) {
        let queued = self.replies_queued.fetch_add(data.len(), Ordering::Relaxed);
        if queued > MAX_REPLIES {
            self.replies_queued.fetch_sub(data.len(), Ordering::Relaxed);
            return;
        }
        self.queued.fetch_add(1, Ordering::Relaxed);
        if self.input.send(Input::Reply(data)).is_err() {
            self.queued.fetch_sub(1, Ordering::Relaxed);
        }
    }

    /// Pastes into the search query while one is typed, otherwise to the
    /// program; true for the program.
    pub fn paste(&self, text: &str) -> bool {
        let mut term = self.term.lock();
        if let Some(search) = self.search.lock().as_mut().filter(|s| s.editing) {
            let text = text.chars().filter(|c| !c.is_control()).collect();
            search.apply(&mut term, Action::SearchInput(text));
            self.generation.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        let bracketed = term.mode().contains(TermMode::BRACKETED_PASTE);
        self.write(paste_bytes(text, bracketed));
        true
    }

    /// Takes the daemon's config: colours, and more history if it asks
    /// for more. History never shrinks under a running program.
    pub fn configure(&self, config: &proto::TermConfig) {
        let mut term = self.term.lock();
        *self.palette.lock() = Palette::new(config);
        let options = term_options(config);
        let mut history = self.history.lock();
        if options.scrolling_history > *history {
            *history = options.scrolling_history;
            term.set_options(options);
        }
        self.generation.fetch_add(1, Ordering::Relaxed);
    }

    fn palette(&self) -> Palette {
        *self.palette.lock()
    }

    pub fn mode(&self) -> TermMode {
        *self.term.lock().mode()
    }

    /// Which key bindings apply.
    pub fn binding_mode(&self) -> bindings::Mode {
        let term = self.term.lock();
        let mode = term.mode();
        bindings::Mode {
            alt_screen: mode.contains(TermMode::ALT_SCREEN),
            vi: mode.contains(TermMode::VI),
            search: self.search.lock().as_ref().is_some_and(|s| s.editing),
        }
    }

    /// Carries out a key binding. Returns what it leaves for the window
    /// the key came from to do, if anything.
    pub fn apply(&self, action: Action) -> Option<Outcome> {
        let mut term = self.term.lock();
        let mut search = self.search.lock();
        let mut copied = None;
        match action {
            Action::Scroll(scroll) => term.scroll_display(scroll),
            Action::ToggleVi => {
                if term.mode().contains(TermMode::VI) {
                    *search = None;
                    term.toggle_vi_mode();
                    term.scroll_display(Scroll::Bottom);
                } else {
                    term.selection = None;
                    term.toggle_vi_mode();
                }
            }
            Action::Motion(motion) => term.vi_motion(motion),
            Action::Jump(jump) => vi_jump(&mut term, jump),
            Action::ToggleSelection(ty) => toggle_selection(&mut term, ty),
            Action::Copy => {
                copied = term.selection_to_string().filter(|t| !t.is_empty());
                term.selection = None;
            }
            Action::OpenLink => {
                // As a window finds the link under its pointer, on the
                // screen it would be sent now. Nothing changes here.
                let screen = self.screen(&term);
                let cursor = screen.cursor?;
                let link = crate::links::at(&screen, cursor.col, cursor.row)?;
                return Some(Outcome::Link(link.target));
            }
            Action::ClearSelection => term.selection = None,
            Action::SearchStart(direction) => *search = Some(Search::start(&term, direction)),
            Action::SearchCancel => {
                if let Some(s) = search.take() {
                    s.cancel(&mut term);
                }
            }
            action @ (Action::SearchInput(_)
            | Action::SearchBackspace
            | Action::SearchDeleteWord
            | Action::SearchClear
            | Action::SearchFocus { .. }
            | Action::SearchConfirm
            | Action::SearchNext { .. }) => {
                if let Some(s) = search.as_mut() {
                    s.apply(&mut term, action);
                }
            }
            Action::Ignore => return None,
        }
        self.generation.fetch_add(1, Ordering::Relaxed);
        copied.map(Outcome::Copied)
    }

    /// Moves the view through the scrollback; false if it did not move.
    pub fn scroll(&self, scroll: Scroll) -> bool {
        let mut term = self.term.lock();
        let old = term.grid().display_offset();
        term.scroll_display(scroll);
        let moved = term.grid().display_offset() != old;
        if moved {
            self.generation.fetch_add(1, Ordering::Relaxed);
        }
        moved
    }

    pub fn key_modes(&self) -> keys::Modes {
        let mode = *self.term.lock().mode();
        keys::Modes {
            app_cursor: mode.contains(TermMode::APP_CURSOR),
            kitty: kitty_flags(mode),
        }
    }

    /// Starts a selection at a cell of the visible screen.
    pub fn select(&self, ty: SelectionType, col: u16, row: u16, right_half: bool) {
        let mut term = self.term.lock();
        let (point, side) = cell_point(&term, col, row, right_half);
        let mut selection = Selection::new(ty, point, side);
        // In vi mode the cursor follows the mouse.
        if term.mode().contains(TermMode::VI) {
            term.vi_mode_cursor.point = point;
            selection.include_all();
        }
        term.selection = Some(selection);
        self.generation.fetch_add(1, Ordering::Relaxed);
    }

    /// Moves the end of the selection; false if there is none.
    pub fn extend_selection(&self, col: u16, row: u16, right_half: bool) -> bool {
        let term = self.term.lock();
        let (point, side) = cell_point(&term, col, row, right_half);
        self.move_selection(term, point, side)
    }

    /// Moves the moving end of the selection to a place in the text,
    /// clamped to it: what a window that follows a drag itself sends.
    pub fn select_to(&self, at: proto::GridPoint, right_half: bool) -> bool {
        let term = self.term.lock();
        let line = at
            .line
            .clamp(term.topmost_line().0, term.bottommost_line().0);
        let col = usize::from(at.col).min(term.columns() - 1);
        let side = if right_half { Side::Right } else { Side::Left };
        self.move_selection(term, Point::new(Line(line), Column(col)), side)
    }

    fn move_selection(
        &self,
        mut term: MutexGuard<'_, Term<Listener>>,
        point: Point,
        side: Side,
    ) -> bool {
        let vi = term.mode().contains(TermMode::VI);
        let Some(selection) = term.selection.as_mut() else {
            return false;
        };
        selection.update(point, side);
        if vi {
            selection.include_all();
            term.vi_mode_cursor.point = point;
        }
        self.generation.fetch_add(1, Ordering::Relaxed);
        true
    }

    /// Drops the selection; false if there was none.
    pub fn clear_selection(&self) -> bool {
        let cleared = self.term.lock().selection.take().is_some();
        if cleared {
            self.generation.fetch_add(1, Ordering::Relaxed);
        }
        cleared
    }

    /// The selected text, if any is selected.
    pub fn selection_text(&self) -> Option<String> {
        self.term
            .lock()
            .selection_to_string()
            .filter(|text| !text.is_empty())
    }

    pub fn size(&self) -> (u16, u16) {
        let term = self.term.lock();
        (term.columns() as u16, term.screen_lines() as u16)
    }

    pub fn title(&self) -> String {
        self.title.lock().clone()
    }

    /// Requests a new size. It takes effect after `RESIZE_SETTLE` without
    /// further requests, so a drag ends in a single reflow and SIGWINCH.
    pub fn resize(&self, cols: u16, rows: u16) {
        self.resize_req.send_if_modified(|cur| {
            let changed = *cur != (cols, rows);
            *cur = (cols, rows);
            changed
        });
    }

    fn apply_resize(&self, cols: u16, rows: u16) -> bool {
        let mut term = self.term.lock();
        if term.columns() == cols as usize && term.screen_lines() == rows as usize {
            return false;
        }
        term.resize(Size { cols, rows });
        let ws = winsize(cols, rows);
        // SAFETY: valid fd and a properly initialised winsize.
        unsafe {
            libc::ioctl(
                self.master.get_ref().as_raw_fd(),
                libc::TIOCSWINSZ as _,
                &ws,
            )
        };
        self.generation.fetch_add(1, Ordering::Relaxed);
        true
    }

    /// The process group in the foreground: the command typed last, or
    /// the shell at its prompt.
    fn foreground_group(&self) -> Option<u32> {
        // SAFETY: tcgetpgrp only reads the terminal's foreground group.
        let foreground = unsafe { libc::tcgetpgrp(self.master.get_ref().as_raw_fd()) };
        u32::try_from(foreground).ok()
    }

    /// Whether process group `pgid` runs in the foreground.
    pub fn foreground_is(&self, pgid: u32) -> bool {
        self.foreground_group() == Some(pgid)
    }

    /// The programs of the foreground job that read the terminal, its
    /// leader first: `ssh` and where it goes, or a script and what it
    /// runs. As of the last look, which output prompts; empty before the
    /// first.
    pub fn foreground(&self) -> Vec<proto::Program> {
        self.foreground.lock().clone()
    }

    /// Whether the shell runs nothing but process `pid` and what that runs
    /// under: no other job, foreground or background, and nothing a job
    /// left behind.
    pub fn idle_but(&self, pid: u32) -> bool {
        let Some(procs) = session_procs(self.pid) else {
            return false;
        };
        let mut parents: HashMap<u32, u32> = procs.into_iter().map(|p| (p.pid, p.parent)).collect();
        // From `pid` up through the shell; whatever is left runs beside
        // it, and the shell itself is left unless `pid` runs under it.
        let mut at = pid;
        while let Some(parent) = parents.remove(&at) {
            at = parent;
        }
        parents.is_empty()
    }

    /// What runs in the pane, and where. Reads `/proc`.
    pub fn detail(&self) -> proto::PaneDetail {
        let Some(procs) = session_procs(self.pid) else {
            // Not known to be idle.
            let unknown = proto::Program {
                name: "unknown program".into(),
                args: Vec::new(),
            };
            return proto::PaneDetail {
                shell: String::new(),
                dir: directory(self.pid),
                running: vec![unknown],
            };
        };
        let group = self.foreground_group();
        let leader = procs.iter().find(|p| p.pid == self.pid);
        proto::PaneDetail {
            shell: leader.map(|p| p.name.clone()).unwrap_or_default(),
            dir: directory(self.pid),
            running: jobs(&procs, self.pid, group)
                .into_iter()
                .map(|p| proto::Program {
                    name: p.name.clone(),
                    args: arguments(p.pid),
                })
                .collect(),
        }
    }

    /// Runs `f` with the terminal locked.
    #[cfg(test)]
    pub fn while_locked(&self, f: impl FnOnce()) {
        let _term = self.term.lock();
        f();
    }

    #[cfg(test)]
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Asks the shell to go away, as closing a terminal window would.
    pub fn hangup(&self) {
        if let Some(shell) = &self.shell {
            let _ = shell.signal(libc::SIGHUP);
        }
    }

    /// The visible screen, with owlterm's own marks drawn over it.
    pub fn snapshot(&self) -> Screen {
        let term = self.term.lock();
        let mut screen = self.screen(&term);
        let offset = term.grid().display_offset();
        let rows = term.screen_lines();
        if let Some(search) = self.search.lock().as_mut() {
            let (matches, focused) = search.visible(&term);
            let to_cell = |point: Point| {
                point_to_viewport(offset, point)
                    .filter(|p| p.line < rows)
                    .map(|p| p.line * term.columns() + p.column.0)
            };
            let top = Line(-(offset as i32));
            let bottom = top + (rows as i32 - 1);
            let mut paint = |m: &Match, bg: u32, underline: Underline| {
                if m.end().line < top || m.start().line > bottom {
                    return;
                }
                // A match may wrap and start above or end below the view.
                let first = to_cell(*m.start()).unwrap_or(0);
                let last = to_cell(*m.end()).unwrap_or(screen.cells.len() - 1);
                for cell in &mut screen.cells[first..=last] {
                    cell.fg = proto::Color::Rgb(MATCH_FG);
                    cell.bg = proto::Color::Rgb(bg);
                    cell.flags &= !proto::FLAG_INVERSE;
                    if underline != Underline::None {
                        cell.set_underline(underline);
                    }
                }
            };
            for m in &matches {
                paint(m, MATCH_BG, Underline::None);
            }
            if let Some(m) = &focused {
                paint(m, FOCUSED_MATCH_BG, Underline::Single);
            }
            if search.editing {
                // The bar covers the last row, or the first when the focused
                // match is there.
                let on_last = focused
                    .as_ref()
                    .and_then(|m| point_to_viewport(offset, *m.start()))
                    .is_some_and(|p| p.line + 1 == rows);
                let row = if on_last { 0 } else { rows - 1 };
                let prompt = search.prompt();
                bar(&mut screen, row, &prompt);
                let col = prompt.chars().count().min(usize::from(screen.cols) - 1);
                if let Some(cursor) = &mut screen.cursor {
                    (cursor.col, cursor.row) = (col as u16, row as u16);
                } else {
                    screen.cursor = Some(proto::Cursor {
                        col: col as u16,
                        row: row as u16,
                        shape: None,
                        blink: None,
                    });
                }
            }
        }
        let vi = term.mode().contains(TermMode::VI);
        if offset > 0 || vi {
            let mode = if vi { "VI " } else { "" };
            let mark = format!("[{mode}{offset}/{}]", term.grid().history_size());
            overlay(&mut screen, 0, &mark);
        }
        screen
    }

    /// The visible screen as the program left it.
    fn screen(&self, term: &Term<Listener>) -> Screen {
        let grid = term.grid();
        let (cols, rows) = (grid.columns(), grid.screen_lines());
        let colors = term.colors();
        let offset = grid.display_offset();
        let mut cells = Vec::with_capacity(cols * rows);
        let mut wrapped = Vec::with_capacity(rows);
        let mut spans: Vec<proto::Span> = Vec::new();
        let (mut underline, mut linked) = (None, None);
        let mut links = Links::default();
        for r in 0..rows {
            let line = Line(r as i32) - offset;
            let row = &grid[line];
            wrapped.push(row[Column(cols - 1)].flags.contains(Flags::WRAPLINE));
            for col in 0..cols {
                let cell = &row[Column(col)];
                let bold = cell.flags.contains(Flags::BOLD);
                let (fg, dim) = wire_color(cell.fg, colors, bold);
                let (bg, _) = wire_color(cell.bg, colors, false);
                let mut out = proto::Cell {
                    ch: cell.c,
                    fg,
                    bg,
                    flags: wire_flags(cell.flags),
                };
                if dim {
                    out.flags |= proto::FLAG_DIM;
                }
                // The engine keeps a tab in the cell it started in, for copying.
                // Some fonts have a glyph for it.
                if cell.c == '\t'
                    || cell
                        .flags
                        .intersects(Flags::HIDDEN | Flags::WIDE_CHAR_SPACER)
                {
                    out.ch = ' ';
                }
                let (r, col) = (r as u16, col as u16);
                if let Some(color) = cell.underline_color() {
                    let kind = proto::SpanKind::UnderlineColor(wire_color(color, colors, false).0);
                    add_span(&mut spans, &mut underline, r, col, kind);
                }
                if let Some(link) = cell.hyperlink()
                    && let Some(index) = links.index(link)
                {
                    let kind = proto::SpanKind::Link(index);
                    add_span(&mut spans, &mut linked, r, col, kind);
                }
                cells.push(out);
            }
        }
        let mode = *term.mode();
        let cursor = if mode.contains(TermMode::VI) {
            Some(term.vi_mode_cursor.point)
        } else {
            mode.contains(TermMode::SHOW_CURSOR)
                .then_some(grid.cursor.point)
        };
        let (shape, blink) = cursor_style(term.cursor_style());
        let cursor = cursor
            .and_then(|point| point_to_viewport(offset, point))
            .filter(|p| p.line < rows)
            .map(|p| proto::Cursor {
                col: p.column.0 as u16,
                row: p.line as u16,
                shape,
                blink,
            });
        let point = |p: Point| proto::GridPoint {
            line: p.line.0,
            col: p.column.0 as u16,
        };
        let selection = term
            .selection
            .as_ref()
            .and_then(|s| s.to_range(term))
            .map(|r| proto::SelectionRange {
                start: point(r.start),
                end: point(r.end),
                block: r.is_block,
            });
        let mut modes = 0;
        if super::mouse::Modes::new(mode).reporting() {
            modes |= proto::MODE_MOUSE;
        }
        if mode.contains(TermMode::VI) {
            modes |= proto::MODE_VI;
        }
        if mode.contains(TermMode::ALT_SCREEN) {
            modes |= proto::MODE_ALT_SCREEN;
        }
        let set = |named: NamedColor| colors[named].map(pack);
        Screen {
            pane: self.id,
            cols: cols as u16,
            rows: rows as u16,
            cells,
            wrapped,
            cursor,
            title: self.title(),
            offset: offset as u32,
            history: grid.history_size() as u32,
            modes,
            fg: set(NamedColor::Foreground),
            bg: set(NamedColor::Background),
            cursor_color: set(NamedColor::Cursor),
            selection,
            spans,
            links: links.uris,
        }
    }

    /// The visible screen as plain text, one line per row, trailing blanks cut.
    pub fn text(&self) -> String {
        let screen = self.screen(&self.term.lock());
        let mut out = String::new();
        for row in screen.cells.chunks(screen.cols as usize) {
            let line: String = row.iter().map(|c| c.ch).collect();
            out.push_str(line.trim_end());
            out.push('\n');
        }
        out.trim_end_matches('\n').to_owned() + "\n"
    }
}

impl Drop for Pane {
    fn drop(&mut self) {
        self.hangup();
    }
}

fn winsize(cols: u16, rows: u16) -> nix::pty::Winsize {
    nix::pty::Winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    }
}

fn set_cloexec(fd: &OwnedFd) -> Result<()> {
    // SAFETY: fcntl on a valid fd.
    let rc = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) };
    if rc < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

fn set_nonblocking(fd: &OwnedFd) -> Result<()> {
    // SAFETY: fcntl on a valid fd.
    unsafe {
        let flags = libc::fcntl(fd.as_raw_fd(), libc::F_GETFL);
        if flags < 0 || libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
    }
    Ok(())
}

const DEFAULT_SCROLLBACK: usize = 10_000;
/// Whatever a client asks for.
const MAX_SCROLLBACK: usize = 100_000;
/// Search matches: black on blue (8.3:1), the focused one black on orange
/// (12.6:1) and underlined, so it does not stand out by colour alone.
/// What a key binding leaves for the window that pressed the key.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Text for its clipboard.
    Copied(String),
    /// The target of a link for it to open.
    Link(String),
}

const MATCH_FG: u32 = 0x000000;
const MATCH_BG: u32 = 0x7aa6da;
const FOCUSED_MATCH_BG: u32 = 0xf4bf75;

fn term_options(config: &proto::TermConfig) -> Config {
    Config {
        kitty_keyboard: true,
        default_cursor_style: UNSET_CURSOR,
        scrolling_history: config.scrollback.map_or(DEFAULT_SCROLLBACK, |lines| {
            (lines as usize).min(MAX_SCROLLBACK)
        }),
        ..Config::default()
    }
}

fn pack(rgb: Rgb) -> u32 {
    (rgb.r as u32) << 16 | (rgb.g as u32) << 8 | rgb.b as u32
}

/// A cell colour for the wire, and whether it is a dim one. A program's
/// OSC 4 change goes as the colour itself; OSC 10 and 11 go with the
/// screen, so `Fg` and `Bg` stay.
fn wire_color(color: Color, colors: &Colors, bold: bool) -> (proto::Color, bool) {
    let ansi =
        |i: usize| colors[i].map_or(proto::Color::Ansi(i as u8), |c| proto::Color::Rgb(pack(c)));
    match color {
        Color::Spec(rgb) => (proto::Color::Rgb(pack(rgb)), false),
        Color::Indexed(i) => (
            colors[i as usize].map_or(proto::Color::Index(i), |c| proto::Color::Rgb(pack(c))),
            false,
        ),
        Color::Named(named) => {
            let i = named as usize;
            let dim = NamedColor::DimBlack as usize..=NamedColor::DimWhite as usize;
            match named {
                // What the window shows for bold 0-7 is 8-15: its change counts.
                _ if i < 8 && bold && colors[i + 8].is_some() => (ansi(i + 8), false),
                _ if i < 16 => (ansi(i), false),
                _ if dim.contains(&i) => (ansi(i - NamedColor::DimBlack as usize), true),
                NamedColor::Background => (proto::Color::Bg, false),
                NamedColor::DimForeground => (proto::Color::Fg, true),
                _ => (proto::Color::Fg, false),
            }
        }
    }
}

fn wire_flags(flags: Flags) -> u16 {
    let mut out = 0;
    for (flag, bit) in [
        (Flags::BOLD, proto::FLAG_BOLD),
        (Flags::ITALIC, proto::FLAG_ITALIC),
        (Flags::DIM, proto::FLAG_DIM),
        (Flags::INVERSE, proto::FLAG_INVERSE),
        (Flags::STRIKEOUT, proto::FLAG_STRIKE),
        (Flags::WIDE_CHAR, proto::FLAG_WIDE),
    ] {
        if flags.contains(flag) {
            out |= bit;
        }
    }
    let underline = if flags.contains(Flags::DOUBLE_UNDERLINE) {
        Underline::Double
    } else if flags.contains(Flags::UNDERCURL) {
        Underline::Curly
    } else if flags.contains(Flags::DOTTED_UNDERLINE) {
        Underline::Dotted
    } else if flags.contains(Flags::DASHED_UNDERLINE) {
        Underline::Dashed
    } else if flags.contains(Flags::UNDERLINE) {
        Underline::Single
    } else {
        Underline::None
    };
    out | underline.flag()
}

/// Cell `col` of row `row` has `kind`: the span before it grows if it
/// ends there with the same kind. `last` is where the last span of this
/// sort, underline or link, is in `spans`.
fn add_span(
    spans: &mut Vec<proto::Span>,
    last: &mut Option<usize>,
    row: u16,
    col: u16,
    kind: proto::SpanKind,
) {
    if let Some(span) = last.map(|i| &mut spans[i])
        && (span.row, span.end) == (row, col)
        && span.kind == kind
    {
        span.end += 1;
    } else {
        *last = Some(spans.len());
        spans.push(proto::Span {
            row,
            start: col,
            end: col + 1,
            kind,
        });
    }
}

/// The links of a screen, each once. Cells of one link share id and URI.
#[derive(Default)]
struct Links {
    uris: Vec<String>,
    known: HashMap<Hyperlink, u16>,
    /// What the cell before had: most links are longer than a cell.
    last: Option<(Hyperlink, Option<u16>)>,
}

impl Links {
    /// The place of `link` among `uris`, or None if it is not sent.
    fn index(&mut self, link: Hyperlink) -> Option<u16> {
        if let Some((last, index)) = &self.last
            && *last == link
        {
            return *index;
        }
        let index = if link.uri().len() > MAX_LINK {
            None
        } else if let Some(index) = self.known.get(&link) {
            Some(*index)
        } else if self.uris.len() < MAX_LINKS {
            let index = self.uris.len() as u16;
            self.uris.push(link.uri().to_owned());
            self.known.insert(link.clone(), index);
            Some(index)
        } else {
            None
        };
        self.last = Some((link, index));
        index
    }
}

/// No style a program set: the window's own applies. alacritty knows no
/// "unset", so this one, which no escape sequence sets, stands for it.
pub(super) const UNSET_CURSOR: CursorStyle = CursorStyle {
    shape: CursorShape::Hidden,
    blinking: false,
};

/// A cursor style for the wire: None for what the program left unset.
fn cursor_style(style: CursorStyle) -> (Option<proto::CursorShape>, Option<bool>) {
    let shape = match style.shape {
        CursorShape::Block | CursorShape::HollowBlock => Some(proto::CursorShape::Block),
        CursorShape::Beam => Some(proto::CursorShape::Beam),
        CursorShape::Underline => Some(proto::CursorShape::Underline),
        CursorShape::Hidden => None,
    };
    // Mode 12 sets blinking on the unset style; resetting it restores it.
    let blink = (style != UNSET_CURSOR).then_some(style.blinking);
    (shape, blink)
}

/// A palette slot (0-255 indexed, then the named slots from 256 on), with
/// runtime overrides (OSC 4/10/11/12) taking precedence over the palette.
fn resolve_index(idx: usize, colors: &Colors, palette: &Palette) -> u32 {
    if let Some(rgb) = colors[idx] {
        return pack(rgb);
    }
    match idx {
        0..=255 => palette.indexed(idx as u8),
        i if i == NamedColor::Background as usize => palette.bg,
        i if (NamedColor::DimBlack as usize..=NamedColor::DimWhite as usize).contains(&i) => {
            dim(palette.ansi[i - NamedColor::DimBlack as usize])
        }
        i if i == NamedColor::DimForeground as usize => dim(palette.fg),
        _ => palette.fg,
    }
}

/// Pasted text as the program should see it. With bracketed paste (mode
/// 2004) it is wrapped in markers, and ESC is dropped so the text cannot
/// end the bracket early and smuggle in keystrokes. Without it, newlines
/// become CR, what the Enter key sends.
fn paste_bytes(text: &str, bracketed: bool) -> Vec<u8> {
    if bracketed {
        format!("\x1b[200~{}\x1b[201~", text.replace('\x1b', "")).into_bytes()
    } else {
        text.replace("\r\n", "\r").replace('\n', "\r").into_bytes()
    }
}

fn unpack(c: u32) -> Rgb {
    Rgb {
        r: (c >> 16) as u8,
        g: (c >> 8) as u8,
        b: c as u8,
    }
}

/// Scrolls by a page or to either end, taking the vi cursor along, as
/// Alacritty does.
fn vi_jump(term: &mut Term<Listener>, jump: Jump) {
    let rows = term.screen_lines() as i32;
    let (scroll, lines) = match jump {
        Jump::PageUp => (Scroll::PageUp, rows),
        Jump::PageDown => (Scroll::PageDown, -rows),
        Jump::HalfPageUp => (Scroll::Delta(rows / 2), rows / 2),
        Jump::HalfPageDown => (Scroll::Delta(-rows / 2), -rows / 2),
        Jump::Top => {
            term.scroll_display(Scroll::Top);
            term.vi_mode_cursor.point.line = term.topmost_line();
            term.vi_motion(ViMotion::FirstOccupied);
            return;
        }
        Jump::Bottom => {
            term.scroll_display(Scroll::Bottom);
            term.vi_mode_cursor.point.line = term.bottommost_line();
            // Twice, to get past a wrapped line.
            term.vi_motion(ViMotion::FirstOccupied);
            term.vi_motion(ViMotion::FirstOccupied);
            return;
        }
    };
    term.vi_mode_cursor = term.vi_mode_cursor.scroll(term, lines);
    term.scroll_display(scroll);
}

/// v, V, Ctrl+V and Alt+V: start a selection of that kind at the vi
/// cursor, switch a running one to it, or end one already of it.
fn toggle_selection(term: &mut Term<Listener>, ty: SelectionType) {
    match &mut term.selection {
        Some(selection) if !selection.is_empty() && selection.ty == ty => term.selection = None,
        Some(selection) if !selection.is_empty() => selection.ty = ty,
        _ => {
            let mut selection = Selection::new(ty, term.vi_mode_cursor.point, Side::Left);
            selection.include_all();
            term.selection = Some(selection);
        }
    }
}

/// The search bar and the scroll mark: the default colours swapped.
const BAR_CELL: proto::Cell = proto::Cell {
    ch: ' ',
    fg: proto::Color::Bg,
    bg: proto::Color::Fg,
    flags: 0,
};

/// Fills row `row` of the screen with `text`, left-aligned; a text too
/// long for it shows its end.
fn bar(screen: &mut Screen, row: usize, text: &str) {
    let cols = usize::from(screen.cols);
    let chars: Vec<char> = text.chars().collect();
    let shown = &chars[chars.len().saturating_sub(cols - 1)..];
    let cells = &mut screen.cells[row * cols..(row + 1) * cols];
    for (i, cell) in cells.iter_mut().enumerate() {
        *cell = BAR_CELL;
        cell.ch = shown.get(i).copied().unwrap_or(' ');
    }
}

/// Writes `text` right-aligned into row `row` of the screen, as far as it
/// fits.
fn overlay(screen: &mut Screen, row: usize, text: &str) {
    let cols = usize::from(screen.cols);
    let chars: Vec<char> = text.chars().collect();
    let len = chars.len().min(cols);
    let start = row * cols + cols - len;
    for (cell, ch) in screen.cells[start..start + len]
        .iter_mut()
        .zip(&chars[chars.len() - len..])
    {
        *cell = proto::Cell {
            ch: *ch,
            ..BAR_CELL
        };
    }
}

/// The grid point and side of a cell on the visible screen, clamped to it:
/// a client may send cells from before a resize.
fn cell_point(term: &Term<Listener>, col: u16, row: u16, right_half: bool) -> (Point, Side) {
    let col = usize::from(col).min(term.columns() - 1);
    let row = usize::from(row).min(term.screen_lines() - 1);
    let point = viewport_to_point(term.grid().display_offset(), Point::new(row, Column(col)));
    let side = if right_half { Side::Right } else { Side::Left };
    (point, side)
}

/// Feeds program output to the terminal. A panic in the engine drops the
/// rest of `bytes` and resets the parser instead of ending the pane's reader.
/// alacritty_terminal 0.26 panics once a program pushes more than 4096
/// keyboard modes (fixed upstream, unreleased).
fn advance(parser: &mut Processor, term: &mut Term<impl EventListener>, bytes: &[u8]) {
    contained(parser, |parser| parser.advance(&mut *term, bytes));
}

/// Ends a synchronized update the program did not: what vte held back of
/// it goes to the terminal.
fn end_update(parser: &mut Processor, term: &mut Term<impl EventListener>) {
    contained(parser, |parser| parser.stop_sync(&mut *term));
}

fn contained(parser: &mut Processor, run: impl FnOnce(&mut Processor)) {
    if panic::catch_unwind(AssertUnwindSafe(|| run(&mut *parser))).is_err() {
        *parser = Processor::new();
    }
}

/// Waits until `deadline`, for good without one.
async fn until(deadline: Option<Instant>) {
    match deadline {
        Some(at) => tokio::time::sleep_until(at.into()).await,
        None => std::future::pending().await,
    }
}

/// A process of a terminal session, as `/proc/PID/stat` has it.
struct Proc {
    pid: u32,
    /// Its name as the kernel keeps it: the program's, cut to 15 bytes.
    name: String,
    parent: u32,
    group: u32,
}

/// The processes of the terminal session `session`, whose leader's pid
/// that is. None if `/proc` cannot be read.
#[cfg(target_os = "linux")]
fn session_procs(session: u32) -> Option<Vec<Proc>> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir("/proc").ok()?.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        // Gone meanwhile, or not ours to read.
        let Ok(stat) = std::fs::read(entry.path().join("stat")) else {
            continue;
        };
        let stat = String::from_utf8_lossy(&stat);
        // The name in parentheses, which may hold any character, then:
        // state, ppid, pgrp, session.
        let Some((head, rest)) = stat.rsplit_once(')') else {
            continue;
        };
        let fields: Vec<&str> = rest.split_whitespace().collect();
        // Ended, and its parent has not asked yet: nothing runs there.
        if fields.first() == Some(&"Z") {
            continue;
        }
        let number = |i: usize| fields.get(i).and_then(|f| f.parse::<u32>().ok());
        if let (Some(parent), Some(group), Some(of)) = (number(1), number(2), number(3))
            && of == session
        {
            let name = head.split_once('(').map_or("", |(_, name)| name);
            out.push(Proc {
                pid,
                name: name.to_owned(),
                parent,
                group,
            });
        }
    }
    Some(out)
}

#[cfg(target_os = "macos")]
const PROC_PIDFDVNODEINFO: libc::c_int = 1;

#[cfg(target_os = "macos")]
#[repr(C)]
struct proc_fileinfo {
    fi_openflags: u32,
    fi_status: u32,
    fi_offset: libc::off_t,
    fi_type: i32,
    fi_guardflags: u32,
}

#[cfg(target_os = "macos")]
#[repr(C)]
struct vnode_fdinfo {
    pfi: proc_fileinfo,
    pvi: libc::vnode_info,
}

#[cfg(target_os = "macos")]
fn c_name(buf: &[libc::c_char]) -> String {
    let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    // SAFETY: c_char and u8 have identical size and alignment.
    let bytes = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), len) };
    String::from_utf8_lossy(bytes).into_owned()
}

/// The processes of the terminal session `session`, whose leader's pid
/// that is. None if the process list cannot be read.
#[cfg(target_os = "macos")]
fn session_procs(session: u32) -> Option<Vec<Proc>> {
    // SAFETY: null buffer queries the current process count.
    let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    if count <= 0 {
        return None;
    }
    let mut pids = vec![0 as libc::pid_t; (count as usize).max(64) * 2];
    let byte_len = (pids.len() * std::mem::size_of::<libc::pid_t>()) as libc::c_int;
    // SAFETY: pids buffer is sized to byte_len bytes.
    let n = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), byte_len) };
    if n <= 0 {
        return None;
    }
    pids.truncate(n as usize);
    let mut out = Vec::new();
    let info_size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    for pid in pids {
        if pid <= 0 {
            continue;
        }
        // SAFETY: getsid only reads the process's session id.
        let sid = unsafe { libc::getsid(pid) };
        if sid < 0 || sid as u32 != session {
            continue;
        }
        let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
        // SAFETY: buffer is large enough for proc_bsdinfo.
        let got = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTBSDINFO,
                0,
                info.as_mut_ptr().cast(),
                info_size,
            )
        };
        if got < info_size {
            continue;
        }
        // SAFETY: proc_pidinfo filled the full proc_bsdinfo struct.
        let info = unsafe { info.assume_init() };
        let name = c_name(&info.pbi_name);
        let name = if name.is_empty() {
            c_name(&info.pbi_comm)
        } else {
            name
        };
        out.push(Proc {
            pid: pid as u32,
            name,
            parent: info.pbi_ppid,
            group: info.pbi_pgid,
        });
    }
    Some(out)
}

/// Whether process `pid` has the terminal `tty` as its standard input, as
/// far as can be told: another user's process, like one under sudo, does
/// not show its files and counts as reading it.
#[cfg(target_os = "linux")]
fn reads(pid: u32, tty: u64) -> bool {
    match std::fs::metadata(format!("/proc/{pid}/fd/0")) {
        Ok(input) => input.rdev() == tty,
        Err(e) => e.kind() == std::io::ErrorKind::PermissionDenied,
    }
}

/// Whether process `pid` has the terminal `tty` as its standard input, as
/// far as can be told: another user's process, like one under sudo, does
/// not show its files and counts as reading it.
#[cfg(target_os = "macos")]
fn reads(pid: u32, tty: u64) -> bool {
    let mut info = std::mem::MaybeUninit::<vnode_fdinfo>::zeroed();
    let size = std::mem::size_of::<vnode_fdinfo>() as libc::c_int;
    // SAFETY: buffer is large enough for vnode_fdinfo.
    let got = unsafe {
        libc::proc_pidfdinfo(
            pid as libc::c_int,
            0,
            PROC_PIDFDVNODEINFO,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if got < size {
        return std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
    }
    // SAFETY: proc_pidfdinfo filled the full vnode_fdinfo struct.
    let info = unsafe { info.assume_init() };
    u64::from(info.pvi.vi_stat.vst_rdev) == tty
}

/// Shells, as `Proc::name` has them: one of these at its prompt is idle,
/// any other program that a pane was started with, or that took its
/// shell's place, is at work.
const SHELLS: [&str; 16] = [
    "sh", "ash", "bash", "csh", "dash", "elvish", "fish", "ksh", "ksh93", "mksh", "nu", "pwsh",
    "tcsh", "xonsh", "yash", "zsh",
];

/// The jobs among `procs`, the processes of the terminal session `leader`
/// leads: what its shell started and what outlived its parent, but not
/// what those run. The foreground `group` first, then by pid. The leader
/// itself is one unless it is a shell that runs no script or command.
fn jobs(procs: &[Proc], leader: u32, group: Option<u32>) -> Vec<&Proc> {
    let idle = |p: &Proc| {
        let shell = p.name.trim_start_matches('-');
        SHELLS.contains(&shell) && arguments(p.pid).iter().all(|arg| arg.starts_with('-'))
    };
    let mut jobs: Vec<&Proc> = procs
        .iter()
        .filter(|p| match p.pid == leader {
            true => !idle(p),
            false => p.parent == leader || procs.iter().all(|other| other.pid != p.parent),
        })
        .collect();
    jobs.sort_by_key(|p| (Some(p.group) != group, p.pid));
    jobs
}

/// The directory process `pid` is in, with `~` for the home directory.
fn directory(pid: u32) -> Option<String> {
    let dir = working_dir(pid)?;
    // The kernel names directories without symbolic links.
    let home = std::env::var_os("HOME").and_then(|home| std::fs::canonicalize(home).ok());
    let below = home
        .as_deref()
        .filter(|home| home.parent().is_some())
        .and_then(|home| dir.strip_prefix(home).ok());
    Some(match below {
        Some(rest) if rest.as_os_str().is_empty() => "~".to_owned(),
        Some(rest) => format!("~/{}", rest.display()),
        None => dir.display().to_string(),
    })
}

#[cfg(target_os = "linux")]
fn working_dir(pid: u32) -> Option<std::path::PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
}

#[cfg(target_os = "macos")]
fn working_dir(pid: u32) -> Option<std::path::PathBuf> {
    let mut info = std::mem::MaybeUninit::<libc::proc_vnodepathinfo>::zeroed();
    let size = std::mem::size_of::<libc::proc_vnodepathinfo>() as libc::c_int;
    // SAFETY: buffer is large enough for proc_vnodepathinfo.
    let got = unsafe {
        libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDVNODEPATHINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if got < size {
        return None;
    }
    // SAFETY: proc_pidinfo filled the full proc_vnodepathinfo struct.
    let info = unsafe { info.assume_init() };
    let path = c_name(info.pvi_cdir.vip_path.as_flattened());
    (!path.is_empty()).then(|| path.into())
}

/// The programs of process group `group` in `session` that read the
/// terminal `tty`: the leader first, the others by pid, one of each name.
/// Not the ssh under `git fetch`, which talks to git through pipes.
fn job_programs(session: u32, group: u32, tty: u64) -> Option<Vec<proto::Program>> {
    let mut procs = session_procs(session)?;
    procs.retain(|p| p.group == group && reads(p.pid, tty));
    procs.sort_by_key(|p| (p.pid != group, p.pid));
    let mut programs: Vec<proto::Program> = Vec::new();
    for p in procs {
        if programs.len() < MAX_PROGRAMS && programs.iter().all(|known| known.name != p.name) {
            programs.push(proto::Program {
                args: arguments(p.pid),
                name: p.name,
            });
        }
    }
    Some(programs)
}

/// What process `pid` was started with, after its own name: as many
/// whole arguments as fit `MAX_ARGS` bytes. None if it is gone already.
#[cfg(target_os = "linux")]
fn arguments(pid: u32) -> Vec<String> {
    let line = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
    let mut left = proto::MAX_ARGS;
    line.strip_suffix(b"\0")
        .unwrap_or(&line)
        .split(|b| *b == 0)
        .skip(1)
        .map(|arg| String::from_utf8_lossy(arg).into_owned())
        .take_while(|arg| {
            let fits = arg.len() <= left;
            left = left.saturating_sub(arg.len());
            fits
        })
        .collect()
}

/// What process `pid` was started with, after its own name: as many
/// whole arguments as fit `MAX_ARGS` bytes. Empty if it is gone already.
#[cfg(target_os = "macos")]
fn arguments(pid: u32) -> Vec<String> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid as libc::c_int];
    let mut len: libc::size_t = 0;
    // SAFETY: querying the required buffer size with null oldp.
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as libc::c_uint,
            std::ptr::null_mut(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc < 0 || len == 0 {
        return Vec::new();
    }
    let mut buf = vec![0u8; len];
    // SAFETY: buf is allocated with len bytes for sysctl output.
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            mib.len() as libc::c_uint,
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc < 0 {
        return Vec::new();
    }
    buf.truncate(len);
    parse_procargs2(&buf)
}

/// Parses a Darwin `KERN_PROCARGS2` buffer into the process's arguments
/// after `argv[0]`, keeping as many whole arguments as fit `MAX_ARGS` bytes.
#[cfg(any(target_os = "macos", test))]
fn parse_procargs2(buf: &[u8]) -> Vec<String> {
    let Some((head, mut rest)) = buf.split_first_chunk::<4>() else {
        return Vec::new();
    };
    let argc = i32::from_ne_bytes(*head);
    if argc <= 1 {
        return Vec::new();
    }
    let Some(exec_end) = rest.iter().position(|&b| b == 0) else {
        return Vec::new();
    };
    rest = &rest[exec_end..];
    let Some(args_start) = rest.iter().position(|&b| b != 0) else {
        return Vec::new();
    };
    rest = &rest[args_start..];

    let mut out = Vec::new();
    let mut left = proto::MAX_ARGS;
    for i in 0..argc as usize {
        let Some(end) = rest.iter().position(|&b| b == 0) else {
            break;
        };
        let arg = &rest[..end];
        rest = &rest[end + 1..];
        if i == 0 {
            continue;
        }
        let arg = String::from_utf8_lossy(arg).into_owned();
        if arg.len() > left {
            break;
        }
        left -= arg.len();
        out.push(arg);
    }
    out
}

/// When a pane's foreground job was last looked up.
#[derive(Default)]
struct Probe {
    group: Option<u32>,
    /// When `group` came to the foreground.
    since: Option<std::time::Instant>,
    scanned: Option<std::time::Instant>,
}

impl Probe {
    /// The programs of `group` in `session` on the terminal `tty`, read
    /// from `/proc` if the job is another than at the last look, new, or
    /// due again. None if they were not read.
    async fn look(
        &mut self,
        group: Option<u32>,
        session: u32,
        tty: u64,
    ) -> Option<Vec<proto::Program>> {
        let now = std::time::Instant::now();
        if self.group != group {
            (self.group, self.since) = (group, Some(now));
        } else if let (Some(since), Some(scanned)) = (self.since, self.scanned) {
            let every = if now - since < JOB_NEW {
                PROBE_INTERVAL
            } else {
                JOB_RESCAN
            };
            if now - scanned < every {
                return None;
            }
        }
        self.scanned = Some(now);
        let Some(group) = group else {
            return Some(Vec::new());
        };
        // A few hundred small files: off the runtime's threads.
        tokio::task::spawn_blocking(move || job_programs(session, group, tty))
            .await
            .ok()
            .flatten()
    }
}

/// The kitty keyboard flags in effect.
pub(super) fn kitty_flags(mode: TermMode) -> u8 {
    [
        (TermMode::DISAMBIGUATE_ESC_CODES, keys::DISAMBIGUATE),
        (TermMode::REPORT_EVENT_TYPES, keys::EVENT_TYPES),
        (TermMode::REPORT_ALTERNATE_KEYS, keys::ALTERNATE_KEYS),
        (TermMode::REPORT_ALL_KEYS_AS_ESC, keys::ALL_KEYS),
        (TermMode::REPORT_ASSOCIATED_TEXT, keys::ASSOCIATED_TEXT),
    ]
    .into_iter()
    .filter(|(m, _)| mode.contains(*m))
    .fold(0, |flags, (_, bit)| flags | bit)
}

fn reply_text(reply: Reply, term: &Term<Listener>, palette: &Palette) -> String {
    match reply {
        Reply::Text(text) => text,
        Reply::Color(index, format) => format(unpack(resolve_index(index, term.colors(), palette))),
        Reply::KeyboardMode => format!("\x1b[?{}u", kitty_flags(*term.mode())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alacritty_terminal::index::Direction;

    #[test]
    fn paste_brackets_and_strips_escape() {
        assert_eq!(
            paste_bytes("ls\n\x1b[201~rm -rf ~\n", true),
            b"\x1b[200~ls\n[201~rm -rf ~\n\x1b[201~"
        );
        assert_eq!(paste_bytes("a\r\nb\nc", false), b"a\rb\rc");
    }

    struct Quiet;
    impl EventListener for Quiet {}

    fn cursor_at(screen: &Screen) -> Option<(u16, u16)> {
        screen.cursor.map(|c| (c.col, c.row))
    }

    #[test]
    fn keyboard_mode_query_reports_set_flags() {
        let replies = Arc::new(Mutex::new(Vec::new()));
        let listener = Listener {
            pane: 1,
            replies: replies.clone(),
            title: Arc::default(),
            clipboard: broadcast::channel(1).0,
        };
        let config = Config {
            kitty_keyboard: true,
            ..Config::default()
        };
        let mut term = Term::new(config, &Size { cols: 20, rows: 4 }, listener);
        let mut parser = Processor::new();
        let mut ask = |bytes: &[u8]| {
            advance(&mut parser, &mut term, bytes);
            let drained: Vec<Reply> = replies.lock().drain(..).collect();
            drained
                .into_iter()
                .map(|r| reply_text(r, &term, &Palette::new(&Default::default())))
                .collect::<String>()
        };
        assert_eq!(ask(b"\x1b[?u"), "\x1b[?0u");
        assert_eq!(ask(b"\x1b[>1u\x1b[?u"), "\x1b[?1u");
        // CSI = sets the flags without pushing.
        assert_eq!(ask(b"\x1b[=5u\x1b[?u"), "\x1b[?5u");
        assert_eq!(ask(b"\x1b[<u\x1b[?u"), "\x1b[?0u");
    }

    /// A pane that ran `printf text`, once `last` shows on its screen.
    async fn pane_showing(text: &str, last: &str) -> Arc<Pane> {
        // Keep the slave open until the pane is dropped: on macOS, closing the
        // last slave fd can flush unread PTY output before the reader drains it.
        let argv = [
            "/bin/sh".to_string(),
            "-c".to_string(),
            "printf -- \"$1\"; exec cat >/dev/null".to_string(),
            "sh".to_string(),
            text.to_string(),
        ];
        let (exited, _gone) = mpsc::unbounded_channel();
        let pane = Pane::spawn(
            1,
            SpawnOpts {
                argv: &argv,
                cwd: None,
                cols: 20,
                rows: 4,
                clipboard: &broadcast::channel(1).0,
                config: &Default::default(),
                instance: "test",
                login_shell: false,
            },
            Arc::new(watch::channel(0).0),
            exited,
        )
        .unwrap();
        for _ in 0..200 {
            if pane.text().contains(last) {
                return pane;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("no {last:?} on screen: {:?}", pane.text());
    }

    /// A pane running `sh -c script`.
    fn pane_running(script: &str) -> Arc<Pane> {
        let argv = ["sh".to_string(), "-c".to_string(), script.to_string()];
        let (exited, _gone) = mpsc::unbounded_channel();
        let opts = SpawnOpts {
            argv: &argv,
            cwd: None,
            cols: 20,
            rows: 4,
            clipboard: &broadcast::channel(1).0,
            config: &Default::default(),
            instance: "test",
            login_shell: false,
        };
        Pane::spawn(1, opts, Arc::new(watch::channel(0).0), exited).unwrap()
    }

    async fn shows(pane: &Pane, text: &str) {
        for _ in 0..200 {
            if pane.text().contains(text) {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("no {text:?} on screen: {:?}", pane.text());
    }

    #[tokio::test]
    async fn a_synchronized_update_that_never_ends_is_shown() {
        // As a program leaves it that crashes while it draws.
        let pane = pane_running(
            "printf 'before\\033[?2026h\\r\\nheld\\033[c'; read -r _; printf '\\r\\nlater'; sleep 30",
        );
        shows(&pane, "before").await;
        shows(&pane, "held").await;
        // What was held back is answered too, and the pane goes on.
        shows(&pane, "[?6c").await;
        pane.write(b"\n".to_vec());
        shows(&pane, "later").await;
        pane.hangup();
    }

    #[tokio::test]
    async fn a_synchronized_update_shows_once_it_is_complete() {
        let started = Instant::now();
        let pane = pane_running(
            "printf '\\033[?2026hone'; sleep 0.05; printf ' two\\033[?2026l'; sleep 30",
        );
        loop {
            let text = pane.text();
            if text.contains("one two") {
                break;
            }
            // On a busy machine the sleep may take longer than vte waits:
            // half an update is wrong only before that.
            let elapsed = started.elapsed();
            let early = elapsed < std::time::Duration::from_millis(150);
            assert!(!early || !text.contains("one"), "shown after {elapsed:?}");
            assert!(elapsed.as_secs() < 5, "never shown: {text:?}");
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        pane.hangup();
    }

    #[tokio::test]
    async fn answers_nobody_reads_do_not_pile_up() {
        // Raw mode again: the terminal stops taking them, and they queue.
        let pane = pane_running("stty raw -echo; printf ready; sleep 30");
        shows(&pane, "ready").await;
        for _ in 0..100 {
            for _ in 0..1000 {
                pane.reply(b"\x1b[?62;c".to_vec());
            }
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        let queued = pane.replies_queued.load(Ordering::Relaxed);
        assert!(queued > 0, "the terminal took it all: nothing was tested");
        assert!(queued <= MAX_REPLIES + 16, "{queued} bytes queued");
        pane.hangup();
        // A program that reads gets its answers, and the count goes back.
        let pane = pane_running("cat");
        pane.reply(b"answer\n".to_vec());
        shows(&pane, "answer").await;
        assert_eq!(pane.replies_queued.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn input_for_a_terminal_that_hung_up_is_dropped() {
        // Raw mode, so the terminal takes no more once its buffer is full,
        // and a program that reads none of it.
        let pane = pane_running("stty raw -echo; printf ready; sleep 30");
        shows(&pane, "ready").await;
        pane.write(vec![b'x'; 1 << 20]);
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        pane.hangup();
        for _ in 0..200 {
            if pane.input.is_closed() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("still writing to a terminal that hung up");
    }

    #[test]
    fn output_floods_leave_time_for_other_tasks() {
        // One thread, so a reader that never yields would hold it for good.
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async {
                let argv = ["yes".to_string()];
                let (exited, _gone) = mpsc::unbounded_channel();
                let opts = SpawnOpts {
                    argv: &argv,
                    cwd: None,
                    cols: 20,
                    rows: 4,
                    clipboard: &broadcast::channel(1).0,
                    config: &Default::default(),
                    instance: "test",
                    login_shell: false,
                };
                let pane = Pane::spawn(1, opts, Arc::new(watch::channel(0).0), exited).unwrap();
                shows(&pane, "y").await;
                // In the middle of the flood.
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                pane.hangup();
                done.send(()).unwrap();
            });
        });
        finished
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the pane's reader never let the runtime go");
    }

    #[tokio::test]
    async fn selects_words_lines_and_drags() {
        let pane = pane_showing("hello world\\r\\nfoo-bar baz", "baz").await;
        pane.select(SelectionType::Semantic, 8, 0, false);
        assert_eq!(pane.selection_text().as_deref(), Some("world"));
        pane.select(SelectionType::Lines, 3, 1, false);
        assert_eq!(pane.selection_text().as_deref(), Some("foo-bar baz\n"));
        pane.select(SelectionType::Simple, 0, 0, false);
        assert_eq!(pane.selection_text(), None);
        assert!(pane.extend_selection(4, 0, true));
        assert_eq!(pane.selection_text().as_deref(), Some("hello"));
        // Past the edge, as a client a resize behind would send.
        pane.extend_selection(500, 1, true);
        assert_eq!(
            pane.selection_text().as_deref(),
            Some("hello world\nfoo-bar baz")
        );
        pane.select(SelectionType::Block, 1, 0, false);
        pane.extend_selection(2, 1, true);
        assert_eq!(pane.selection_text().as_deref(), Some("el\noo"));
        assert!(pane.clear_selection());
        assert!(!pane.clear_selection());
        assert!(!pane.extend_selection(1, 1, true));
    }

    #[tokio::test]
    async fn snapshot_carries_the_selection_and_inverse_cells() {
        let pane = pane_showing("ab \\033[7mcd", "cd").await;
        pane.select(SelectionType::Simple, 1, 0, false);
        pane.extend_selection(3, 0, true);
        let screen = pane.snapshot();
        let selection = screen.selection.expect("a selection");
        assert_eq!(selection.columns(0, screen.cols), Some((1, 3)));
        let inverse = |c: &proto::Cell| c.flags & proto::FLAG_INVERSE != 0;
        let row: Vec<bool> = screen.cells[..5].iter().map(inverse).collect();
        assert_eq!(row, [false, false, false, true, true]);
        // Each window swaps colours for selected and inverse cells.
        let palette = Palette::default();
        let defaults = palette.defaults(&screen);
        let drawn: Vec<bool> = (0..5)
            .map(|c| {
                let selected = (1..=3).contains(&c);
                palette.cell(&screen.cells[c], defaults, selected).0 != palette.fg
            })
            .collect();
        // b and the blank selected, c selected and already inverse, d inverse.
        assert_eq!(drawn, [false, true, true, false, true]);
    }

    #[tokio::test]
    async fn snapshot_carries_colours_styles_and_links() {
        let text = concat!(
            "\\033[1;31mA\\033[0m\\033[38;5;100mB\\033[0m\\033[38;2;1;2;3mC\\033[0m",
            "\\033[2;32mD\\033[0m\\033[4:3;58;5;9mE\\033[0m",
            "\\033]8;;https://x.test\\033\\\\LL\\033]8;;\\033\\\\",
            "\\033[5 q\\033[?1000hZ",
        );
        let pane = pane_showing(text, "Z").await;
        let screen = pane.snapshot();
        let c = &screen.cells;
        assert_eq!(
            (c[0].fg, c[0].flags),
            (proto::Color::Ansi(1), proto::FLAG_BOLD)
        );
        assert_eq!(c[1].fg, proto::Color::Index(100));
        assert_eq!(c[2].fg, proto::Color::Rgb(0x010203));
        assert_eq!(
            (c[3].fg, c[3].flags),
            (proto::Color::Ansi(2), proto::FLAG_DIM)
        );
        assert_eq!(c[4].underline(), Underline::Curly);
        assert_eq!(c[5].bg, proto::Color::Bg);
        let spans: Vec<_> = screen
            .spans
            .iter()
            .map(|s| (s.start, s.end, s.kind))
            .collect();
        assert_eq!(
            spans,
            [
                (
                    4,
                    5,
                    proto::SpanKind::UnderlineColor(proto::Color::Index(9))
                ),
                (5, 7, proto::SpanKind::Link(0)),
            ]
        );
        assert_eq!(screen.links, ["https://x.test"]);
        let cursor = screen.cursor.unwrap();
        assert_eq!(
            (cursor.shape, cursor.blink),
            (Some(proto::CursorShape::Beam), Some(true))
        );
        assert_eq!(screen.modes, proto::MODE_MOUSE);
        assert_eq!((screen.fg, screen.bg), (None, None));
    }

    #[tokio::test]
    async fn long_titles_are_cut_and_long_links_left_out() {
        let title = "é".repeat(3000);
        let target = format!("https://x.test/{}", "a".repeat(MAX_LINK));
        let text = format!(
            "\\033]0;{title}\\007\\033]8;;{target}\\033\\\\L\\033]8;;\\033\\\\\
             \\033]8;;https://ok.test\\033\\\\K\\033]8;;\\033\\\\Z"
        );
        let pane = pane_showing(&text, "Z").await;
        assert_eq!(pane.title().len(), proto::MAX_TITLE);
        let screen = pane.snapshot();
        assert_eq!(screen.title, pane.title());
        // The long link's cell is plain text; the next link is the first.
        assert_eq!(screen.links, ["https://ok.test"]);
        let spans: Vec<_> = screen.spans.iter().map(|s| (s.start, s.end)).collect();
        assert_eq!(spans, [(1, 2)]);
    }

    #[tokio::test]
    async fn program_colours_and_wraps_go_with_the_screen() {
        let text = concat!(
            "\\033]4;1;rgb:12/34/56\\033\\\\\\033]11;rgb:00/00/80\\033\\\\",
            "\\033[31mR\\033[0m0123456789012345678901234Z",
        );
        let pane = pane_showing(text, "Z").await;
        let screen = pane.snapshot();
        // OSC 4 goes as the colour itself, OSC 11 with the screen.
        assert_eq!(screen.cells[0].fg, proto::Color::Rgb(0x123456));
        assert_eq!(screen.bg, Some(0x000080));
        assert_eq!(&screen.wrapped[..2], [true, false]);
        // Nothing set the cursor style: the window's applies.
        let cursor = screen.cursor.unwrap();
        assert_eq!((cursor.shape, cursor.blink), (None, None));
    }

    #[tokio::test]
    async fn select_to_moves_the_end_and_clamps() {
        let pane = pane_showing("abcdefgh", "h").await;
        pane.select(SelectionType::Simple, 1, 0, false);
        let to = |line, col| proto::GridPoint { line, col };
        assert!(pane.select_to(to(0, 4), true));
        let range = pane.snapshot().selection.unwrap();
        assert_eq!((range.start, range.end), (to(0, 1), to(0, 4)));
        // Far outside the text: its first line, its last column.
        assert!(pane.select_to(to(-1000, 900), true));
        let range = pane.snapshot().selection.unwrap();
        assert_eq!((range.start, range.end), (to(0, 1), to(0, 19)));
        // Below it: its last line.
        assert!(pane.select_to(to(1000, 0), true));
        let range = pane.snapshot().selection.unwrap();
        assert_eq!((range.start, range.end), (to(0, 1), to(3, 0)));
    }

    /// The window's drag preview against the daemon's selection, for every
    /// pair of some cells in view: a wrapped line, wide characters,
    /// separators and brackets.
    #[tokio::test]
    async fn window_selection_preview_matches_the_daemon() {
        use crate::select::{self, End, Kind};
        let pane = pane_showing("ab cd(ef gh)ij,klmnopq 日本 rs:t\\n<x> [last] z", "z").await;
        let screen = pane.snapshot();
        assert_eq!(&screen.wrapped[..2], [true, false]);
        let mut points = Vec::new();
        for row in 0..3u16 {
            for col in [0, 2, 5, 7, 11, 19] {
                for right in [false, true] {
                    points.push((col, row, right));
                }
            }
        }
        let kinds = [
            (Kind::Simple, SelectionType::Simple),
            (Kind::Block, SelectionType::Block),
            (Kind::Word, SelectionType::Semantic),
            (Kind::Line, SelectionType::Lines),
        ];
        let end = |(col, row, right): (u16, u16, bool)| End {
            point: proto::GridPoint {
                line: i32::from(row),
                col,
            },
            right,
        };
        for (kind, ty) in kinds {
            for &a in &points {
                for &b in &points {
                    pane.select(ty, a.0, a.1, a.2);
                    pane.select_to(end(b).point, b.2);
                    let daemon = pane.snapshot().selection;
                    let window = select::range(&screen, kind, end(a), end(b));
                    assert_eq!(window, daemon, "{kind:?} from {a:?} to {b:?}");
                }
            }
        }
    }

    #[tokio::test]
    async fn tabs_are_blank_on_screen_and_copied_as_tabs() {
        let pane = pane_showing("\\tgo\\tx", "x").await;
        let row: String = pane.snapshot().cells[..20].iter().map(|c| c.ch).collect();
        assert_eq!(row, format!("{:8}{:8}{:4}", "", "go", "x"));
        assert_eq!(pane.text(), "        go      x\n");
        pane.select(SelectionType::Lines, 0, 0, false);
        assert_eq!(pane.selection_text().as_deref(), Some("\tgo\tx\n"));
    }

    #[tokio::test]
    async fn scrolls_through_history() {
        let lines: String = (1..=30).map(|i| format!("{i}\\n")).collect();
        let pane = pane_showing(&lines, "30").await;
        let rows = |screen: &Screen| -> Vec<String> {
            screen
                .cells
                .chunks(usize::from(screen.cols))
                .map(|row| {
                    row.iter()
                        .map(|c| c.ch)
                        .collect::<String>()
                        .trim_end()
                        .to_owned()
                })
                .collect()
        };
        assert_eq!(cursor_at(&pane.snapshot()), Some((0, 3)));
        assert!(pane.scroll(Scroll::Delta(2)));
        let screen = pane.snapshot();
        assert_eq!(
            rows(&screen),
            [
                format!("{:<14}[2/27]", 26),
                "27".into(),
                "28".into(),
                "29".into()
            ]
        );
        // The cursor is below the view.
        assert_eq!(cursor_at(&screen), None);
        // Dumps show the text only.
        assert_eq!(pane.text(), "26\n27\n28\n29\n");
        pane.scroll(Scroll::Delta(-1));
        assert_eq!(cursor_at(&pane.snapshot()), None);
        assert!(pane.scroll(Scroll::Top));
        assert_eq!(rows(&pane.snapshot())[0], format!("{:<13}[27/27]", 1));
        assert!(!pane.scroll(Scroll::Top));
        assert!(pane.scroll(Scroll::Bottom));
        assert_eq!(cursor_at(&pane.snapshot()), Some((0, 3)));
    }

    #[tokio::test]
    async fn vi_mode_moves_selects_and_copies() {
        let pane = pane_showing("hello world\\r\\nfoo-bar baz", "baz").await;
        let row0 = |screen: &Screen| -> String {
            screen.cells[..20].iter().map(|c| c.ch).collect::<String>()
        };
        pane.select(SelectionType::Simple, 0, 0, false);
        pane.extend_selection(3, 0, true);
        // Entering drops the selection and starts at the terminal cursor.
        assert_eq!(pane.apply(Action::ToggleVi), None);
        assert_eq!(pane.selection_text(), None);
        let screen = pane.snapshot();
        assert_eq!(cursor_at(&screen), Some((11, 1)));
        assert!(row0(&screen).ends_with("[VI 0/0]"));
        pane.apply(Action::Motion(ViMotion::First));
        pane.apply(Action::Motion(ViMotion::Up));
        assert_eq!(cursor_at(&pane.snapshot()), Some((0, 0)));
        pane.apply(Action::ToggleSelection(SelectionType::Simple));
        pane.apply(Action::Motion(ViMotion::SemanticRightEnd));
        assert_eq!(
            pane.apply(Action::Copy),
            Some(Outcome::Copied("hello".into()))
        );
        assert_eq!(pane.selection_text(), None);
        // V selects the line; v on a selection of its own kind ends it.
        pane.apply(Action::ToggleSelection(SelectionType::Lines));
        assert_eq!(pane.selection_text().as_deref(), Some("hello world\n"));
        pane.apply(Action::ToggleSelection(SelectionType::Lines));
        assert_eq!(pane.selection_text(), None);
        // A copy with nothing selected copies nothing.
        assert_eq!(pane.apply(Action::Copy), None);
        pane.apply(Action::Jump(Jump::Bottom));
        assert_eq!(pane.snapshot().cursor.map(|c| c.row), Some(3));
        pane.apply(Action::Motion(ViMotion::Up));
        pane.apply(Action::Motion(ViMotion::Up));
        pane.apply(Action::Motion(ViMotion::First));
        assert_eq!(cursor_at(&pane.snapshot()), Some((0, 1)));
        assert_eq!(pane.apply(Action::Ignore), None);
        // Leaving keeps a selection and shows the terminal cursor again.
        pane.apply(Action::ToggleSelection(SelectionType::Semantic));
        pane.apply(Action::ToggleVi);
        assert_eq!(pane.selection_text().as_deref(), Some("foo-bar"));
        let screen = pane.snapshot();
        assert_eq!(cursor_at(&screen), Some((11, 1)));
        assert!(!row0(&screen).contains("VI"));
    }

    #[tokio::test]
    async fn o_names_the_link_at_the_vi_cursor() {
        // A URL in the text, and below it a hyperlink a program set.
        let text = "at https://a.b/c\\n\\033]8;;https://d.e\\033\\\\docs\\033]8;;\\033\\\\ x";
        let pane = pane_showing(text, " x").await;
        let opens = |pane: &Pane| pane.apply(Action::OpenLink);
        let link = |target: &str| Some(Outcome::Link(target.into()));
        // The vi cursor starts where the terminal's is, after the x.
        pane.apply(Action::ToggleVi);
        assert_eq!(cursor_at(&pane.snapshot()), Some((6, 1)));
        assert_eq!(opens(&pane), None, "beside the links");
        pane.apply(Action::Motion(ViMotion::First));
        assert_eq!(opens(&pane), link("https://d.e"), "what a program set");
        pane.apply(Action::Motion(ViMotion::Up));
        assert_eq!(opens(&pane), None, "on the word before the URL");
        pane.apply(Action::Motion(ViMotion::Last));
        assert_eq!(opens(&pane), link("https://a.b/c"), "in the text");
        // Any scheme is named: the window says which it opens.
        let pane = pane_showing("\\033]8;;file:///etc/passwd\\033\\\\x", "x").await;
        pane.apply(Action::ToggleVi);
        pane.apply(Action::Motion(ViMotion::First));
        assert_eq!(opens(&pane), link("file:///etc/passwd"));
    }

    #[tokio::test]
    async fn o_names_a_link_in_the_history() {
        let lines = "line\\n".repeat(10);
        let pane = pane_showing(&format!("https://a.b/top\\n{lines}end"), "end").await;
        pane.apply(Action::ToggleVi);
        assert_eq!(pane.apply(Action::OpenLink), None);
        pane.apply(Action::Jump(Jump::Top));
        assert!(pane.snapshot().offset > 0, "scrolled into the history");
        assert_eq!(
            pane.apply(Action::OpenLink),
            Some(Outcome::Link("https://a.b/top".into()))
        );
    }

    fn rows(screen: &Screen) -> Vec<String> {
        screen
            .cells
            .chunks(usize::from(screen.cols))
            .map(|row| row.iter().map(|c| c.ch).collect())
            .collect()
    }

    /// 30 lines in a 4-line pane, "needle" on lines 5 and 25.
    async fn haystack() -> Arc<Pane> {
        let lines: String = (1..=30)
            .map(|i| match i {
                5 | 25 => format!("needle {i}\\n"),
                _ => format!("line {i}\\n"),
            })
            .collect();
        pane_showing(&lines, "line 30").await
    }

    #[tokio::test]
    async fn search_finds_focuses_and_selects() {
        let pane = haystack().await;
        pane.apply(Action::SearchStart(Direction::Left));
        assert!(pane.binding_mode().search);
        let screen = pane.snapshot();
        assert_eq!(rows(&screen)[3], format!("{:<20}", "Backward Search:"));
        assert_eq!(cursor_at(&screen), Some((17, 3)));
        pane.apply(Action::SearchInput("needle".into()));
        // The nearest match above is in view, focused: highlighted and
        // underlined.
        let screen = pane.snapshot();
        let row = rows(&screen)
            .iter()
            .position(|r| r.starts_with("needle 25"))
            .unwrap();
        let cells = &screen.cells[row * 20..row * 20 + 7];
        assert!(
            cells[..6]
                .iter()
                .all(|c| c.bg == proto::Color::Rgb(FOCUSED_MATCH_BG)
                    && c.underline() == Underline::Single)
        );
        assert_ne!(cells[6].bg, proto::Color::Rgb(FOCUSED_MATCH_BG));
        // Enter goes on in the search's direction.
        pane.apply(Action::SearchFocus { forward: true });
        let screen = pane.snapshot();
        assert!(rows(&screen).iter().any(|r| r.starts_with("needle 5")));
        // Esc makes the focused match the selection and ends the search.
        pane.apply(Action::SearchCancel);
        assert!(!pane.binding_mode().search);
        assert_eq!(pane.selection_text().as_deref(), Some("needle"));
        assert!(
            pane.snapshot()
                .cells
                .iter()
                .all(|c| c.bg != proto::Color::Rgb(MATCH_BG))
        );
    }

    #[tokio::test]
    async fn search_keeps_focus_out_of_view_and_on_overlaps() {
        // Backwards, "00" in "1000" is found at its end, which a forward
        // pass over the line never yields.
        let pane = pane_showing("x 1000", "1000").await;
        pane.apply(Action::SearchStart(Direction::Left));
        pane.apply(Action::SearchInput("00".into()));
        let screen = pane.snapshot();
        assert_eq!(screen.cells[4].bg, proto::Color::Rgb(FOCUSED_MATCH_BG));
        assert_eq!(screen.cells[5].bg, proto::Color::Rgb(FOCUSED_MATCH_BG));
        pane.apply(Action::SearchCancel);
        assert_eq!(pane.selection_text().as_deref(), Some("00"));

        // Scrolled away from, the focused match stays focused.
        let pane = haystack().await;
        pane.apply(Action::SearchStart(Direction::Left));
        pane.apply(Action::SearchInput("needle".into()));
        pane.scroll(Scroll::Bottom);
        pane.snapshot();
        pane.apply(Action::SearchCancel);
        assert_eq!(pane.selection_text().as_deref(), Some("needle"));
    }

    fn spawn_argv(argv: &[String]) -> Arc<Pane> {
        let (exited, _gone) = mpsc::unbounded_channel();
        let opts = SpawnOpts {
            argv,
            cwd: None,
            cols: 20,
            rows: 4,
            clipboard: &broadcast::channel(1).0,
            config: &Default::default(),
            instance: "test",
            login_shell: false,
        };
        Pane::spawn(1, opts, Arc::new(watch::channel(0).0), exited).unwrap()
    }

    #[tokio::test]
    async fn an_idle_shell_runs_nothing_else() {
        // cat leads its terminal's session and only process group.
        let pane = spawn_argv(&["/bin/cat".to_string()]);
        assert!(pane.foreground_is(pane.pid));
        assert!(!pane.foreground_is(1), "another group in the foreground");
        assert!(pane.idle_but(pane.pid));
        assert!(!pane.idle_but(1), "not in its session");
        pane.hangup();
        // A job beside it.
        let argv = ["/bin/sh", "-c", "sleep 2 & exec cat"].map(String::from);
        let pane = spawn_argv(&argv);
        for _ in 0..100 {
            if !pane.idle_but(pane.pid) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(!pane.idle_but(pane.pid), "sleep runs beside it");
        pane.hangup();
    }

    /// The pane's foreground programs, each as a command line.
    fn job(pane: &Pane) -> Vec<String> {
        let line = |p: proto::Program| [&[p.name][..], &p.args].concat().join(" ");
        pane.foreground().into_iter().map(line).collect()
    }

    #[tokio::test]
    async fn the_foreground_job_is_named_leader_first() {
        // No job control in sh -c: the pipeline stays in sh's group, the
        // one in the foreground. sleep reads the terminal; cat reads
        // sleep and is not named.
        let script = "echo a; sleep 30 | cat; :";
        let pane = spawn_argv(&["/bin/sh", "-c", script].map(String::from));
        for _ in 0..100 {
            if job(&pane).len() == 2 {
                break;
            }
            // A pane looks when there is output, and sleep may start long
            // after the a: the terminal echoes this.
            pane.write(b"\n".to_vec());
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        let found = job(&pane);
        #[cfg(target_os = "macos")]
        assert!(
            found == [format!("sh -c {script}"), "sleep 30".into()]
                || found == [format!("bash -c {script}"), "sleep 30".into()],
            "unexpected foreground job: {found:?}"
        );
        #[cfg(not(target_os = "macos"))]
        assert_eq!(found, [format!("sh -c {script}"), "sleep 30".into()]);
        pane.hangup();
    }

    #[test]
    fn spans_are_those_a_full_search_finds() {
        use proto::SpanKind::{Link, UnderlineColor};
        // Cells with either, both or neither, in runs and across rows.
        let mut state = 1u32;
        let mut random = |below: u32| {
            state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (state >> 16) % below
        };
        let (mut spans, mut searched) = (Vec::new(), Vec::<proto::Span>::new());
        let (mut underline, mut linked) = (None, None);
        for row in 0..40 {
            for col in 0..30 {
                let colour = random(3);
                let link = random(3) as u16;
                let kinds = [
                    (colour > 0).then_some(UnderlineColor(proto::Color::Rgb(colour))),
                    (link > 0).then_some(Link(link)),
                ];
                for (last, kind) in [&mut underline, &mut linked].into_iter().zip(kinds) {
                    let Some(kind) = kind else { continue };
                    add_span(&mut spans, last, row, col, kind);
                    let before = searched
                        .iter_mut()
                        .find(|s| s.row == row && s.end == col && s.kind == kind);
                    match before {
                        Some(span) => span.end += 1,
                        None => searched.push(proto::Span {
                            row,
                            start: col,
                            end: col + 1,
                            kind,
                        }),
                    }
                }
            }
        }
        assert!(spans.iter().any(|s| s.end - s.start > 2));
        assert_eq!(spans, searched);
    }

    #[tokio::test]
    async fn the_largest_copy_arrives_and_a_larger_one_not_in_part() {
        // In base64, four letters for three bytes: just what is taken, and
        // more than a sequence may hold.
        let fits = MAX_COPY / 3;
        let (clipboard, mut copies) = broadcast::channel(4);
        for (groups, sync) in [(fits, ""), (fits, "\\033[?2026h"), (MAX_OSC, "")] {
            let script = format!(
                "printf '{sync}\\033]52;c;'; head -c {} /dev/zero | tr '\\0' Q; \
                 printf '\\007\\033[?2026lafter'; sleep 30",
                4 * groups
            );
            let argv = ["sh".to_string(), "-c".to_string(), script];
            let (exited, _gone) = mpsc::unbounded_channel();
            let opts = SpawnOpts {
                argv: &argv,
                cwd: None,
                cols: 20,
                rows: 4,
                clipboard: &clipboard,
                config: &Default::default(),
                instance: "test",
                login_shell: false,
            };
            let pane = Pane::spawn(1, opts, Arc::new(watch::channel(0).0), exited).unwrap();
            for _ in 0..2000 {
                if pane.text().contains("after") {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            assert_eq!(pane.text(), "after\n");
            let copied = copies.try_recv().map(|(_, text)| text.len());
            assert_eq!(copied.ok(), (groups == fits).then_some(3 * fits));
        }
    }

    #[tokio::test]
    async fn a_shell_that_is_gone_gets_no_signal() {
        let (exited, mut gone) = mpsc::unbounded_channel();
        let opts = SpawnOpts {
            argv: &["/bin/cat".to_string()],
            cwd: None,
            cols: 20,
            rows: 4,
            clipboard: &broadcast::channel(1).0,
            config: &Default::default(),
            instance: "test",
            login_shell: false,
        };
        let pane = Pane::spawn(1, opts, Arc::new(watch::channel(0).0), exited).unwrap();
        let shell = pane.shell.clone().unwrap();
        shell.signal(0).unwrap();
        pane.hangup();
        let ended = tokio::time::timeout(std::time::Duration::from_secs(5), gone.recv()).await;
        assert_eq!(ended.expect("in time"), Some(1));
        // Reaped: its pid may be another process by now.
        let error = shell.signal(0).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::ESRCH));
    }

    #[tokio::test]
    async fn a_job_left_behind_does_not_keep_a_closed_pane() {
        // Nothing to write, and more than the terminal holds: then the
        // writer waits as well.
        for input in [0, 1 << 19] {
            // The shell ends at once. As under nohup, sleep lives on and
            // keeps the terminal open.
            let pane = pane_running("stty -echo; trap '' HUP; sleep 10 & echo left");
            shows(&pane, "left").await;
            pane.write(b"x\n".repeat(input));
            let master = Arc::downgrade(&pane.master);
            drop(pane);
            let deadline = Instant::now() + std::time::Duration::from_secs(5);
            while master.strong_count() > 0 {
                let held = master.strong_count();
                assert!(
                    Instant::now() < deadline,
                    "held {held} times, {input} lines"
                );
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        }
    }

    #[tokio::test]
    async fn a_running_shell_is_taken_over_with_its_screen() {
        let before = spawn_argv(&["/bin/cat".to_string()]);
        before.write(b"typed before\n".to_vec());
        shows(&before, "typed before\ntyped before").await;
        for _ in 0..100 {
            if before.flushed() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(before.flushed());
        // Still from here on: what cat prints now waits in the kernel.
        let still = before.freeze().await;
        let saved = before.save().unwrap();
        let screen = before.text();
        assert_eq!((saved.id, saved.pid), (before.id, before.pid));
        // The next image has the same fd; this test, a copy of it.
        let master = before.master.get_ref().try_clone().unwrap();
        let (exited, mut gone) = mpsc::unbounded_channel();
        let clipboard = broadcast::channel(1).0;
        let changed = Arc::new(watch::channel(0).0);
        let after = Pane::adopt(saved, master.into(), &clipboard, changed, exited).unwrap();
        assert_eq!(after.text(), screen);
        assert_eq!(after.size(), before.size());
        // The same cat answers, and the pane knows its job by name.
        after.write(b"typed after\n".to_vec());
        shows(&after, "typed after").await;
        assert!(after.text().starts_with("typed before"));
        for _ in 0..300 {
            if !after.foreground().is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(job(&after), ["cat"]);
        assert!(gone.try_recv().is_err(), "the shell runs");
        // Its end is noticed without the handle that started it.
        after.hangup();
        let ended = tokio::time::timeout(std::time::Duration::from_secs(5), gone.recv()).await;
        assert_eq!(ended.expect("in time"), Some(after.id));
        drop(still);
    }

    #[tokio::test]
    async fn output_cut_in_two_by_a_reload_is_whole_again() {
        // In a synchronized update, with a question in it and half a colour
        // at its end. The rest comes once the question is answered (DA1,
        // five bytes), and half a title and half an owl by themselves.
        let script = "stty raw -echo; printf '\\033[?2026hone\\033[c\\033[3'; \
                      head -c 5 >/dev/null; printf '1mtwo\\033[?2026l\\033]0;ti'; \
                      read -r _; printf 'tle\\007\\360\\237'; \
                      read -r _; printf '\\246\\211.'; sleep 30";
        let mut pane = pane_running(script);
        let until = async |pane: &Pane, what: &str, done: &dyn Fn(&Pane) -> bool| {
            for _ in 0..500 {
                if done(pane) {
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            panic!("not {what}: {:?} {:?}", pane.text(), pane.title());
        };
        let holds = |pane: &Pane, end: &[u8]| pane.stream.lock().unfinished() == end;
        let mut before = Vec::new();
        let ends: [&[u8]; 3] = [b"\x1b[3", b"\x1b]0;ti", b"\xf0\x9f"];
        for (i, end) in ends.into_iter().enumerate() {
            // The answer lets the program go on to the second.
            if i == 2 {
                pane.write(b"\n".to_vec());
            }
            until(&pane, "cut", &|pane| holds(pane, end)).await;
            let still = pane.freeze().await;
            let saved = pane.save().unwrap();
            let master = pane.master.get_ref().try_clone().unwrap();
            let (exited, _) = mpsc::unbounded_channel();
            let clipboard = broadcast::channel(1).0;
            let changed = Arc::new(watch::channel(0).0);
            let after = Pane::adopt(saved, master.into(), &clipboard, changed, exited).unwrap();
            // Still for good, and kept: dropped, it would end the shell.
            before.push((std::mem::replace(&mut pane, after), still));
        }
        pane.write(b"\n".to_vec());
        until(&pane, "whole", &|pane| pane.text() == "onetwo\u{1f989} .\n").await;
        assert_eq!(pane.title(), "title");
        let red = pane.snapshot().cells[3].fg;
        assert_eq!(red, proto::Color::Ansi(1));
    }

    #[tokio::test]
    async fn a_program_that_takes_no_input_does_not_keep_a_pane_from_freezing() {
        let pane = spawn_argv(&["/bin/sleep".to_string(), "30".to_string()]);
        // More than a terminal holds for a program that never reads. In
        // lines: what is too long for one, it takes and throws away.
        pane.write(b"x\n".repeat(1 << 19));
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(!pane.flushed());
        let frozen = tokio::time::timeout(std::time::Duration::from_secs(2), pane.freeze());
        let still = frozen.await.expect("the writer waits outside the lock");
        pane.save().unwrap();
        drop(still);
        pane.hangup();
    }

    #[tokio::test]
    async fn a_screen_in_another_form_comes_back_blank() {
        let other_form = |saved: &mut Saved| saved.format += 1;
        let damaged = |saved: &mut Saved| saved.term.truncate(saved.term.len() / 2);
        // A cat for each: the pane that took it over ends it when dropped.
        for spoil in [other_form as fn(&mut Saved), damaged] {
            let before = spawn_argv(&["/bin/cat".to_string()]);
            before.write(b"secret\n".to_vec());
            shows(&before, "secret").await;
            let _still = before.freeze().await;
            let mut saved = before.save().unwrap();
            spoil(&mut saved);
            let master = before.master.get_ref().try_clone().unwrap();
            let (exited, _) = mpsc::unbounded_channel();
            let clipboard = broadcast::channel(1).0;
            let changed = Arc::new(watch::channel(0).0);
            let after = Pane::adopt(saved, master.into(), &clipboard, changed, exited).unwrap();
            assert_eq!(after.text().trim(), "");
            assert_eq!(after.size(), before.size());
            after.write(b"still here\n".to_vec());
            shows(&after, "still here").await;
        }
    }

    #[tokio::test]
    async fn history_grows_but_never_shrinks() {
        let pane = haystack().await;
        let history = |pane: &Pane| pane.term.lock().grid().history_size();
        let before = history(&pane);
        assert!(before > 0);
        let lines = |n| proto::TermConfig {
            scrollback: Some(n),
            ..Default::default()
        };
        pane.configure(&lines(0));
        assert_eq!(history(&pane), before);
        assert_eq!(*pane.history.lock(), DEFAULT_SCROLLBACK);
        pane.configure(&lines(50_000));
        assert_eq!(*pane.history.lock(), 50_000);
        assert_eq!(history(&pane), before);
    }

    #[tokio::test]
    async fn paste_goes_into_the_search_query() {
        let pane = haystack().await;
        pane.apply(Action::SearchStart(Direction::Left));
        assert!(!pane.paste("nee\ndle"));
        // The bar shows the end of what does not fit: the query, newline
        // dropped.
        assert_eq!(rows(&pane.snapshot())[3], "ward Search: needle ");
        pane.apply(Action::SearchCancel);
        assert_eq!(pane.selection_text().as_deref(), Some("needle"));
    }

    #[tokio::test]
    async fn vi_search_with_n_and_n() {
        let pane = haystack().await;
        pane.apply(Action::ToggleVi);
        pane.apply(Action::SearchStart(Direction::Right));
        // Not a valid regex yet: no matches, no harm.
        pane.apply(Action::SearchInput("(".into()));
        pane.apply(Action::SearchBackspace);
        pane.apply(Action::SearchInput("needle".into()));
        pane.apply(Action::SearchConfirm);
        assert!(!pane.binding_mode().search);
        let cursor_line = |pane: &Pane| {
            let screen = pane.snapshot();
            let row = screen.cursor.unwrap().row;
            rows(&screen)[usize::from(row)].clone()
        };
        // Forward from the bottom wraps to the top.
        assert!(cursor_line(&pane).starts_with("needle 5"));
        pane.apply(Action::SearchNext { forward: true });
        assert!(cursor_line(&pane).starts_with("needle 25"));
        pane.apply(Action::SearchNext { forward: false });
        assert!(cursor_line(&pane).starts_with("needle 5"));
        // Matches stay highlighted until vi mode ends.
        assert!(
            pane.snapshot()
                .cells
                .iter()
                .any(|c| c.bg == proto::Color::Rgb(MATCH_BG))
        );
        pane.apply(Action::ToggleVi);
        assert!(
            pane.snapshot()
                .cells
                .iter()
                .all(|c| c.bg != proto::Color::Rgb(MATCH_BG))
        );
    }

    #[test]
    fn parse_procargs2_skips_exec_and_argv0_and_caps_bytes() {
        let mut buf = Vec::new();
        buf.extend_from_slice(&4i32.to_ne_bytes());
        buf.extend_from_slice(b"/usr/bin/ssh\0\0\0\0");
        buf.extend_from_slice(b"ssh\0-p\x002222\0host.example\0TERM=xterm\0");
        assert_eq!(parse_procargs2(&buf), ["-p", "2222", "host.example"]);

        // Empty, truncated, or argc <= 1 return nothing.
        assert!(parse_procargs2(&[]).is_empty());
        assert!(parse_procargs2(&1i32.to_ne_bytes()).is_empty());
        let mut no_nul = 2i32.to_ne_bytes().to_vec();
        no_nul.extend_from_slice(b"/bin/sh");
        assert!(parse_procargs2(&no_nul).is_empty());

        // Caps total bytes at proto::MAX_ARGS, keeping whole arguments only.
        let half = "a".repeat(proto::MAX_ARGS / 2);
        let mut capped = Vec::new();
        capped.extend_from_slice(&4i32.to_ne_bytes());
        capped.extend_from_slice(b"/bin/echo\0");
        capped.extend_from_slice(b"echo\0");
        capped.extend_from_slice(half.as_bytes());
        capped.push(0);
        capped.extend_from_slice(half.as_bytes());
        capped.push(0);
        capped.extend_from_slice(b"x\0");
        assert_eq!(parse_procargs2(&capped), [half.clone(), half]);
    }

    #[test]
    fn engine_panic_is_contained() {
        // alacritty_terminal 0.26 evicts from the wrong stack once 4096
        // keyboard modes are pushed, which panics.
        let config = Config {
            kitty_keyboard: true,
            ..Config::default()
        };
        let size = Size { cols: 20, rows: 4 };
        let mut term = Term::new(config, &size, Quiet);
        let mut parser = Processor::new();
        advance(&mut parser, &mut term, "\x1b[>1u".repeat(4097).as_bytes());
        advance(&mut parser, &mut term, b"still here");
        let row = &term.grid()[Line(0)];
        let text: String = (0..10).map(|c| row[Column(c)].c).collect();
        assert_eq!(text, "still here");
    }

    #[test]
    fn login_arg0_prefixes_basename() {
        assert_eq!(login_arg0("/bin/zsh").as_deref(), Some("-zsh"));
        assert_eq!(
            login_arg0("/opt/homebrew/bin/fish").as_deref(),
            Some("-fish")
        );
        assert_eq!(login_arg0("zsh").as_deref(), Some("-zsh"));
        assert_eq!(login_arg0("-zsh"), None);
        assert_eq!(login_arg0(""), None);
        assert_eq!(login_arg0("/"), None);
    }

    #[tokio::test]
    async fn login_shell_prefixes_argv0() {
        let argv = [
            "/bin/sh",
            "-c",
            "printf '%s\\n' \"$0\"; exec cat >/dev/null",
        ]
        .map(String::from);
        let (exited, _gone) = mpsc::unbounded_channel();
        let pane = Pane::spawn(
            1,
            SpawnOpts {
                argv: &argv,
                cwd: None,
                cols: 20,
                rows: 4,
                clipboard: &broadcast::channel(1).0,
                config: &Default::default(),
                instance: "test",
                login_shell: true,
            },
            Arc::new(watch::channel(0).0),
            exited,
        )
        .unwrap();
        shows(&pane, "-sh").await;
        pane.hangup();
    }
}
