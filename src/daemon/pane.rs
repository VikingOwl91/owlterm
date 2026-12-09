//! One pane: a shell on a PTY plus the terminal state it drives. All of it
//! lives in the daemon; clients only ever see `Screen` snapshots.

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::panic::{self, AssertUnwindSafe};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use alacritty_terminal::event::{Event, EventListener};
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::color::Colors;
use alacritty_terminal::term::{ClipboardType, Config, Term, TermMode};
use alacritty_terminal::vte::ansi::{Color, NamedColor, Processor, Rgb};
use anyhow::{Context, Result};
use tokio::io::unix::AsyncFd;
use tokio::sync::{broadcast, mpsc, watch};

use super::{keys, mouse, xtversion};
use crate::proto::{self, PaneId, Screen};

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
struct Listener {
    replies: Arc<Mutex<Vec<Reply>>>,
    title: Arc<Mutex<String>>,
    clipboard: broadcast::Sender<String>,
}

impl EventListener for Listener {
    fn send_event(&self, event: Event) {
        match event {
            Event::PtyWrite(text) if is_keyboard_mode_report(&text) => {
                self.replies.lock().unwrap().push(Reply::KeyboardMode)
            }
            Event::PtyWrite(text) => self.replies.lock().unwrap().push(Reply::Text(text)),
            Event::ColorRequest(index, format) => self
                .replies
                .lock()
                .unwrap()
                .push(Reply::Color(index, format)),
            // OSC 52 writes. The engine refuses reads (its default policy);
            // the primary selection is left alone.
            Event::ClipboardStore(ClipboardType::Clipboard, text) if text.len() <= MAX_COPY => {
                let _ = self.clipboard.send(text);
            }
            Event::Title(title) => *self.title.lock().unwrap() = title,
            Event::ResetTitle => self.title.lock().unwrap().clear(),
            _ => {}
        }
    }
}

pub struct Pane {
    pub id: PaneId,
    term: Mutex<Term<Listener>>,
    title: Arc<Mutex<String>>,
    /// Bumped on every change; clients compare it with what they last sent.
    pub generation: AtomicU64,
    input: mpsc::UnboundedSender<Vec<u8>>,
    master: Arc<AsyncFd<File>>,
    pid: u32,
    /// Requested size; applied once it has been stable for `RESIZE_SETTLE`.
    resize_req: watch::Sender<(u16, u16)>,
}

/// How long a requested size must hold before the grid is reflowed and the
/// shell gets SIGWINCH. Dragging a window edge changes the grid every few
/// pixels; shells like fish redraw their prompt on every SIGWINCH while the
/// grid re-wraps underneath them, which leaves stale prompt fragments.
const RESIZE_SETTLE: std::time::Duration = std::time::Duration::from_millis(25);

/// OSC 52 copies larger than this are dropped.
const MAX_COPY: usize = 1 << 20;

pub struct SpawnOpts<'a> {
    /// Program and arguments, never empty.
    pub argv: &'a [String],
    pub cwd: Option<&'a std::path::Path>,
    pub cols: u16,
    pub rows: u16,
    /// Where OSC 52 copies go.
    pub clipboard: &'a broadcast::Sender<String>,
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

        let mut cmd = tokio::process::Command::new(&opts.argv[0]);
        cmd.args(&opts.argv[1..]);
        if let Some(dir) = opts.cwd {
            cmd.current_dir(dir);
        }
        cmd.env("TERM", "xterm-256color")
            .env("COLORTERM", "truecolor")
            .env("TERM_PROGRAM", "owlterm")
            .env("TERM_PROGRAM_VERSION", env!("CARGO_PKG_VERSION"))
            .env("OWLTERM_PANE", id.to_string())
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
        let mut child = cmd
            .spawn()
            .with_context(|| format!("spawning {}", opts.argv[0]))?;
        let pid = child.id().unwrap_or(0);

        let (input_tx, mut input_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let title = Arc::new(Mutex::new(String::new()));
        let replies = Arc::new(Mutex::new(Vec::new()));
        let listener = Listener {
            replies: replies.clone(),
            title: title.clone(),
            clipboard: opts.clipboard.clone(),
        };
        let term = Term::new(
            Config {
                kitty_keyboard: true,
                ..Config::default()
            },
            &Size {
                cols: opts.cols,
                rows: opts.rows,
            },
            listener,
        );
        // SAFETY: the File is moved into the AsyncFd and owned by it until drop.
        let master = Arc::new(
            unsafe { AsyncFd::register(File::from(pty.master)) }.map_err(|e| e.into_parts().1)?,
        );

        let pane = Arc::new(Pane {
            id,
            term: Mutex::new(term),
            title,
            generation: AtomicU64::new(1),
            input: input_tx,
            master: master.clone(),
            pid,
            resize_req: watch::channel((opts.cols, opts.rows)).0,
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

        // PTY -> terminal state.
        let reader = Arc::downgrade(&pane);
        let rd_fd = master.clone();
        tokio::spawn(async move {
            let mut parser: Processor = Processor::new();
            let mut xtversion = xtversion::Scanner::default();
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                let Ok(mut guard) = rd_fd.readable().await else {
                    break;
                };
                match guard.try_io(|f| f.get_ref().read(&mut buf)) {
                    Ok(Ok(0)) | Ok(Err(_)) => break, // EOF or EIO once the shell is gone
                    Ok(Ok(n)) => {
                        let Some(pane) = reader.upgrade() else { break };
                        let mut term = pane.term.lock().unwrap();
                        // Split the parse at each XTVERSION query so its reply
                        // queues in order with the replies vte produces.
                        let mut start = 0;
                        while let Some(len) = xtversion.find(&buf[start..n]) {
                            advance(&mut parser, &mut term, &buf[start..start + len]);
                            let reply = Reply::Text(xtversion::REPLY.to_owned());
                            replies.lock().unwrap().push(reply);
                            start += len;
                        }
                        advance(&mut parser, &mut term, &buf[start..n]);
                        for reply in replies.lock().unwrap().drain(..) {
                            pane.write(reply_text(reply, &term).into_bytes());
                        }
                        drop(term);
                        pane.generation.fetch_add(1, Ordering::Relaxed);
                        changed.send_modify(|g| *g += 1);
                    }
                    Err(_would_block) => continue,
                }
            }
        });

        // Input -> PTY.
        let wr_fd = master;
        tokio::spawn(async move {
            while let Some(data) = input_rx.recv().await {
                let mut rest = &data[..];
                while !rest.is_empty() {
                    let Ok(mut guard) = wr_fd.writable().await else {
                        return;
                    };
                    match guard.try_io(|f| f.get_ref().write(rest)) {
                        Ok(Ok(n)) => rest = &rest[n..],
                        Ok(Err(_)) => return,
                        Err(_would_block) => continue,
                    }
                }
            }
        });

        tokio::spawn(async move {
            let _ = child.wait().await;
            let _ = exited.send(id);
        });

        Ok(pane)
    }

    pub fn write(&self, data: Vec<u8>) {
        let _ = self.input.send(data);
    }

    pub fn paste(&self, text: &str) {
        let bracketed = self
            .term
            .lock()
            .unwrap()
            .mode()
            .contains(TermMode::BRACKETED_PASTE);
        self.write(paste_bytes(text, bracketed));
    }

    /// What the program wants from the mouse, and whether the wheel should
    /// scroll it with arrow keys (alternate screen with mode 1007).
    pub fn mouse_modes(&self) -> (mouse::Modes, bool) {
        let mode = *self.term.lock().unwrap().mode();
        let modes = mouse::Modes {
            click: mode.contains(TermMode::MOUSE_REPORT_CLICK),
            drag: mode.contains(TermMode::MOUSE_DRAG),
            motion: mode.contains(TermMode::MOUSE_MOTION),
            sgr: mode.contains(TermMode::SGR_MOUSE),
            utf8: mode.contains(TermMode::UTF8_MOUSE),
        };
        let alternate_scroll = mode.contains(TermMode::ALT_SCREEN | TermMode::ALTERNATE_SCROLL);
        (modes, alternate_scroll)
    }

    pub fn key_modes(&self) -> keys::Modes {
        let mode = *self.term.lock().unwrap().mode();
        keys::Modes {
            app_cursor: mode.contains(TermMode::APP_CURSOR),
            kitty: kitty_flags(mode),
        }
    }

    pub fn size(&self) -> (u16, u16) {
        let term = self.term.lock().unwrap();
        (term.columns() as u16, term.screen_lines() as u16)
    }

    pub fn title(&self) -> String {
        self.title.lock().unwrap().clone()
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
        let mut term = self.term.lock().unwrap();
        if term.columns() == cols as usize && term.screen_lines() == rows as usize {
            return false;
        }
        term.resize(Size { cols, rows });
        let ws = winsize(cols, rows);
        // SAFETY: valid fd and a properly initialised winsize.
        unsafe { libc::ioctl(self.master.get_ref().as_raw_fd(), libc::TIOCSWINSZ, &ws) };
        self.generation.fetch_add(1, Ordering::Relaxed);
        true
    }

    /// Asks the shell to go away, as closing a terminal window would.
    pub fn hangup(&self) {
        if self.pid > 0 {
            // SAFETY: plain kill(2) on our own child.
            unsafe { libc::kill(self.pid as i32, libc::SIGHUP) };
        }
    }

    pub fn snapshot(&self) -> Screen {
        let term = self.term.lock().unwrap();
        let grid = term.grid();
        let (cols, rows) = (grid.columns(), grid.screen_lines());
        let colors = term.colors();
        let mut cells = Vec::with_capacity(cols * rows);
        for line in 0..rows {
            let row = &grid[Line(line as i32)];
            for col in 0..cols {
                let cell = &row[Column(col)];
                let bold = cell.flags.contains(Flags::BOLD);
                let mut fg = resolve(cell.fg, colors, bold);
                let mut bg = resolve(cell.bg, colors, false);
                if cell.flags.contains(Flags::INVERSE) {
                    std::mem::swap(&mut fg, &mut bg);
                }
                let hidden = cell
                    .flags
                    .intersects(Flags::HIDDEN | Flags::WIDE_CHAR_SPACER);
                let mut flags = 0;
                if bold {
                    flags |= proto::FLAG_BOLD;
                }
                if cell.flags.intersects(Flags::ALL_UNDERLINES) {
                    flags |= proto::FLAG_UNDERLINE;
                }
                if cell.flags.contains(Flags::ITALIC) {
                    flags |= proto::FLAG_ITALIC;
                }
                cells.push(proto::Cell {
                    ch: if hidden { ' ' } else { cell.c },
                    fg,
                    bg,
                    flags,
                });
            }
        }
        let cursor = term.mode().contains(TermMode::SHOW_CURSOR).then(|| {
            let p = grid.cursor.point;
            (p.column.0 as u16, p.line.0.max(0) as u16)
        });
        Screen {
            pane: self.id,
            cols: cols as u16,
            rows: rows as u16,
            cells,
            cursor,
            title: self.title(),
        }
    }

    /// The visible screen as plain text, one line per row, trailing blanks cut.
    pub fn text(&self) -> String {
        let screen = self.snapshot();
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

const DEFAULT_FG: u32 = 0xd8d8d8;
const DEFAULT_BG: u32 = 0x1c1c1c;

fn pack(rgb: Rgb) -> u32 {
    (rgb.r as u32) << 16 | (rgb.g as u32) << 8 | rgb.b as u32
}

fn resolve(color: Color, colors: &Colors, bold: bool) -> u32 {
    match color {
        Color::Spec(rgb) => pack(rgb),
        Color::Indexed(i) => colors[i as usize].map(pack).unwrap_or_else(|| palette(i)),
        Color::Named(named) => {
            let mut idx = named as usize;
            if bold && idx < 8 {
                idx += 8;
            }
            resolve_index(idx, colors)
        }
    }
}

/// A palette slot (0-255 indexed, then the named slots from 256 on), with
/// runtime overrides (OSC 4/10/11/12) taking precedence over the defaults.
fn resolve_index(idx: usize, colors: &Colors) -> u32 {
    if let Some(rgb) = colors[idx] {
        return pack(rgb);
    }
    match idx {
        0..=255 => palette(idx as u8),
        i if i == NamedColor::Background as usize => DEFAULT_BG,
        i if (NamedColor::DimBlack as usize..=NamedColor::DimWhite as usize).contains(&i) => {
            dim(palette((i - NamedColor::DimBlack as usize) as u8))
        }
        i if i == NamedColor::DimForeground as usize => dim(DEFAULT_FG),
        _ => DEFAULT_FG,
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

fn dim(c: u32) -> u32 {
    let f = |shift: u32| (((c >> shift) & 0xff) * 2 / 3) << shift;
    f(16) | f(8) | f(0)
}

/// The xterm 256-colour palette. Colours 1-15 keep at least 4.5:1 contrast
/// against the default background.
fn palette(i: u8) -> u32 {
    const BASE: [u32; 16] = [
        0x1c1c1c, 0xdd6666, 0x55aa55, 0xccaa44, 0x6688dd, 0xc06ac0, 0x55aaaa, 0xc8c8c8, //
        0x858585, 0xff7777, 0x77dd77, 0xffdd66, 0x77aaff, 0xdd77dd, 0x77dddd, 0xffffff,
    ];
    match i {
        0..=15 => BASE[i as usize],
        16..=231 => {
            let i = i - 16;
            let level = |v: u8| if v == 0 { 0 } else { 55 + v as u32 * 40 };
            level(i / 36) << 16 | level((i / 6) % 6) << 8 | level(i % 6)
        }
        _ => {
            let v = 8 + (i - 232) as u32 * 10;
            v << 16 | v << 8 | v
        }
    }
}

/// Feeds program output to the terminal. A panic in the engine drops the
/// rest of `bytes` and resets the parser instead of taking the daemon down:
/// the caller's lock on `term` is still held, so it is not poisoned.
/// alacritty_terminal 0.26 panics once a program pushes more than 4096
/// keyboard modes (fixed upstream, unreleased).
fn advance(parser: &mut Processor, term: &mut Term<impl EventListener>, bytes: &[u8]) {
    let run = AssertUnwindSafe(|| parser.advance(&mut *term, bytes));
    if panic::catch_unwind(run).is_err() {
        *parser = Processor::new();
    }
}

/// The kitty keyboard flags in effect.
fn kitty_flags(mode: TermMode) -> u8 {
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

fn reply_text(reply: Reply, term: &Term<Listener>) -> String {
    match reply {
        Reply::Text(text) => text,
        Reply::Color(index, format) => format(unpack(resolve_index(index, term.colors()))),
        Reply::KeyboardMode => format!("\x1b[?{}u", kitty_flags(*term.mode())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn keyboard_mode_query_reports_set_flags() {
        let replies = Arc::new(Mutex::new(Vec::new()));
        let listener = Listener {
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
            let drained: Vec<Reply> = replies.lock().unwrap().drain(..).collect();
            drained
                .into_iter()
                .map(|r| reply_text(r, &term))
                .collect::<String>()
        };
        assert_eq!(ask(b"\x1b[?u"), "\x1b[?0u");
        assert_eq!(ask(b"\x1b[>1u\x1b[?u"), "\x1b[?1u");
        // CSI = sets the flags without pushing.
        assert_eq!(ask(b"\x1b[=5u\x1b[?u"), "\x1b[?5u");
        assert_eq!(ask(b"\x1b[<u\x1b[?u"), "\x1b[?0u");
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
}
