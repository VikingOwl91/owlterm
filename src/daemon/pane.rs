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
use alacritty_terminal::grid::Scroll;
use alacritty_terminal::index::{Column, Line, Point, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::color::Colors;
use alacritty_terminal::term::search::Match;
use alacritty_terminal::term::{
    ClipboardType, Config, Term, TermMode, point_to_viewport, viewport_to_point,
};
use alacritty_terminal::vi_mode::ViMotion;
use alacritty_terminal::vte::ansi::{Color, NamedColor, Processor, Rgb};
use anyhow::{Context, Result};
use tokio::io::unix::AsyncFd;
use tokio::sync::{broadcast, mpsc, watch};

use super::bindings::{self, Action, Jump};
use super::search::Search;
use super::{keys, xtversion};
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
    /// Locked after `term`, never before.
    search: Mutex<Option<Search>>,
    /// Never held while locking `term`.
    palette: Mutex<Palette>,
    /// Lines of history the terminal keeps. Locked after `term`.
    history: Mutex<usize>,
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
    pub config: &'a proto::TermConfig,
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
            term_options(opts.config),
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
            search: Mutex::new(None),
            palette: Mutex::new(Palette::new(opts.config)),
            history: Mutex::new(term_options(opts.config).scrolling_history),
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
                            pane.write(reply_text(reply, &term, &pane.palette()).into_bytes());
                        }
                        drop(term);
                        pane.generation.fetch_add(1, Ordering::Relaxed);
                        changed.send_modify(|g| *g += 1);
                    }
                    Err(_would_block) => continue,
                }
                drop(guard);
                tokio::task::yield_now().await;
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

    /// Pastes into the search query while one is typed, otherwise to the
    /// program; true for the program.
    pub fn paste(&self, text: &str) -> bool {
        let mut term = self.term.lock().unwrap();
        if let Some(search) = self.search.lock().unwrap().as_mut().filter(|s| s.editing) {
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
        let mut term = self.term.lock().unwrap();
        *self.palette.lock().unwrap() = Palette::new(config);
        let options = term_options(config);
        let mut history = self.history.lock().unwrap();
        if options.scrolling_history > *history {
            *history = options.scrolling_history;
            term.set_options(options);
        }
        self.generation.fetch_add(1, Ordering::Relaxed);
    }

    fn palette(&self) -> Palette {
        *self.palette.lock().unwrap()
    }

    pub fn mode(&self) -> TermMode {
        *self.term.lock().unwrap().mode()
    }

    /// Which key bindings apply.
    pub fn binding_mode(&self) -> bindings::Mode {
        let term = self.term.lock().unwrap();
        let mode = term.mode();
        bindings::Mode {
            alt_screen: mode.contains(TermMode::ALT_SCREEN),
            vi: mode.contains(TermMode::VI),
            search: self
                .search
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|s| s.editing),
        }
    }

    /// Carries out a key binding. Returns text to copy, if it copied.
    pub fn apply(&self, action: Action) -> Option<String> {
        let mut term = self.term.lock().unwrap();
        let mut search = self.search.lock().unwrap();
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
        copied
    }

    /// Moves the view through the scrollback; false if it did not move.
    pub fn scroll(&self, scroll: Scroll) -> bool {
        let mut term = self.term.lock().unwrap();
        let old = term.grid().display_offset();
        term.scroll_display(scroll);
        let moved = term.grid().display_offset() != old;
        if moved {
            self.generation.fetch_add(1, Ordering::Relaxed);
        }
        moved
    }

    pub fn key_modes(&self) -> keys::Modes {
        let mode = *self.term.lock().unwrap().mode();
        keys::Modes {
            app_cursor: mode.contains(TermMode::APP_CURSOR),
            kitty: kitty_flags(mode),
        }
    }

    /// Starts a selection at a cell of the visible screen.
    pub fn select(&self, ty: SelectionType, col: u16, row: u16, right_half: bool) {
        let mut term = self.term.lock().unwrap();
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
        let mut term = self.term.lock().unwrap();
        let (point, side) = cell_point(&term, col, row, right_half);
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
        let cleared = self.term.lock().unwrap().selection.take().is_some();
        if cleared {
            self.generation.fetch_add(1, Ordering::Relaxed);
        }
        cleared
    }

    /// The selected text, if any is selected.
    pub fn selection_text(&self) -> Option<String> {
        self.term
            .lock()
            .unwrap()
            .selection_to_string()
            .filter(|text| !text.is_empty())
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

    /// The visible screen, with owlterm's own marks drawn over it.
    pub fn snapshot(&self) -> Screen {
        let term = self.term.lock().unwrap();
        let palette = self.palette();
        let mut screen = self.screen(&term);
        let offset = term.grid().display_offset();
        let rows = term.screen_lines();
        if let Some(search) = self.search.lock().unwrap().as_mut() {
            let (matches, focused) = search.visible(&term);
            let to_cell = |point: Point| {
                point_to_viewport(offset, point)
                    .filter(|p| p.line < rows)
                    .map(|p| p.line * term.columns() + p.column.0)
            };
            let top = Line(-(offset as i32));
            let bottom = top + (rows as i32 - 1);
            let mut paint = |m: &Match, bg: u32, flags: u8| {
                if m.end().line < top || m.start().line > bottom {
                    return;
                }
                // A match may wrap and start above or end below the view.
                let first = to_cell(*m.start()).unwrap_or(0);
                let last = to_cell(*m.end()).unwrap_or(screen.cells.len() - 1);
                for cell in &mut screen.cells[first..=last] {
                    cell.fg = MATCH_FG;
                    cell.bg = bg;
                    cell.flags |= flags;
                }
            };
            for m in &matches {
                paint(m, MATCH_BG, 0);
            }
            if let Some(m) = &focused {
                paint(m, FOCUSED_MATCH_BG, proto::FLAG_UNDERLINE);
            }
            if search.editing {
                let colors = term.colors();
                let fg = resolve_index(NamedColor::Background as usize, colors, &palette);
                let bg = resolve_index(NamedColor::Foreground as usize, colors, &palette);
                // The bar covers the last row, or the first when the focused
                // match is there.
                let on_last = focused
                    .as_ref()
                    .and_then(|m| point_to_viewport(offset, *m.start()))
                    .is_some_and(|p| p.line + 1 == rows);
                let row = if on_last { 0 } else { rows - 1 };
                let prompt = search.prompt();
                bar(&mut screen, row, &prompt, fg, bg);
                let col = prompt.chars().count().min(usize::from(screen.cols) - 1);
                screen.cursor = Some((col as u16, row as u16));
            }
        }
        let vi = term.mode().contains(TermMode::VI);
        if offset > 0 || vi {
            let colors = term.colors();
            let fg = resolve_index(NamedColor::Background as usize, colors, &palette);
            let bg = resolve_index(NamedColor::Foreground as usize, colors, &palette);
            let mode = if vi { "VI " } else { "" };
            let mark = format!("[{mode}{offset}/{}]", term.grid().history_size());
            overlay(&mut screen, 0, &mark, fg, bg);
        }
        screen
    }

    /// The visible screen as the program left it.
    fn screen(&self, term: &Term<Listener>) -> Screen {
        let palette = self.palette();
        let grid = term.grid();
        let (cols, rows) = (grid.columns(), grid.screen_lines());
        let colors = term.colors();
        let offset = grid.display_offset();
        let selection = term.selection.as_ref().and_then(|s| s.to_range(term));
        let mut cells = Vec::with_capacity(cols * rows);
        for line in 0..rows {
            let line = Line(line as i32) - offset;
            let row = &grid[line];
            for col in 0..cols {
                let cell = &row[Column(col)];
                let bold = cell.flags.contains(Flags::BOLD);
                let mut fg = resolve(cell.fg, colors, &palette, bold);
                let mut bg = resolve(cell.bg, colors, &palette, false);
                let selected = selection.is_some_and(|r| r.contains(Point::new(line, Column(col))));
                if cell.flags.contains(Flags::INVERSE) != selected {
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
        let cursor = if term.mode().contains(TermMode::VI) {
            Some(term.vi_mode_cursor.point)
        } else {
            term.mode()
                .contains(TermMode::SHOW_CURSOR)
                .then_some(grid.cursor.point)
        };
        let cursor = cursor
            .and_then(|point| point_to_viewport(offset, point))
            .filter(|p| p.line < rows)
            .map(|p| (p.column.0 as u16, p.line as u16));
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
        let screen = self.screen(&self.term.lock().unwrap());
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
/// ANSI colours 0-15. Colours 1-15 keep at least 4.5:1 contrast against
/// the default background.
const DEFAULT_ANSI: [u32; 16] = [
    0x1c1c1c, 0xdd6666, 0x55aa55, 0xccaa44, 0x6688dd, 0xc06ac0, 0x55aaaa, 0xc8c8c8, //
    0x858585, 0xff7777, 0x77dd77, 0xffdd66, 0x77aaff, 0xdd77dd, 0x77dddd, 0xffffff,
];
const DEFAULT_SCROLLBACK: usize = 10_000;
/// Whatever a client asks for.
const MAX_SCROLLBACK: usize = 100_000;
/// Search matches: black on blue (8.3:1), the focused one black on orange
/// (12.6:1) and underlined, so it does not stand out by colour alone.
const MATCH_FG: u32 = 0x000000;
const MATCH_BG: u32 = 0x7aa6da;
const FOCUSED_MATCH_BG: u32 = 0xf4bf75;

fn term_options(config: &proto::TermConfig) -> Config {
    Config {
        kitty_keyboard: true,
        scrolling_history: config.scrollback.map_or(DEFAULT_SCROLLBACK, |lines| {
            (lines as usize).min(MAX_SCROLLBACK)
        }),
        ..Config::default()
    }
}

/// The base colours from the config, under the program's OSC 4/10/11
/// changes.
#[derive(Clone, Copy, Debug)]
struct Palette {
    fg: u32,
    bg: u32,
    ansi: [u32; 16],
}

impl Palette {
    fn new(config: &proto::TermConfig) -> Palette {
        let mut ansi = DEFAULT_ANSI;
        for (slot, color) in ansi.iter_mut().zip(config.ansi) {
            if let Some(color) = color {
                *slot = color;
            }
        }
        Palette {
            fg: config.foreground.unwrap_or(DEFAULT_FG),
            bg: config.background.unwrap_or(DEFAULT_BG),
            ansi,
        }
    }

    /// The 256-colour palette: the ANSI colours, then xterm's cube and grey
    /// ramp.
    fn indexed(&self, i: u8) -> u32 {
        match i {
            0..=15 => self.ansi[i as usize],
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
}

fn pack(rgb: Rgb) -> u32 {
    (rgb.r as u32) << 16 | (rgb.g as u32) << 8 | rgb.b as u32
}

fn resolve(color: Color, colors: &Colors, palette: &Palette, bold: bool) -> u32 {
    match color {
        Color::Spec(rgb) => pack(rgb),
        Color::Indexed(i) => colors[i as usize]
            .map(pack)
            .unwrap_or_else(|| palette.indexed(i)),
        Color::Named(named) => {
            let mut idx = named as usize;
            if bold && idx < 8 {
                idx += 8;
            }
            resolve_index(idx, colors, palette)
        }
    }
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

fn dim(c: u32) -> u32 {
    let f = |shift: u32| (((c >> shift) & 0xff) * 2 / 3) << shift;
    f(16) | f(8) | f(0)
}

/// Feeds program output to the terminal. A panic in the engine drops the
/// rest of `bytes` and resets the parser instead of taking the daemon down:
/// the caller's lock on `term` is still held, so it is not poisoned.
/// alacritty_terminal 0.26 panics once a program pushes more than 4096
/// keyboard modes (fixed upstream, unreleased).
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

/// Fills row `row` of the screen with `text`, left-aligned, in the given
/// colours; a text too long for it shows its end.
fn bar(screen: &mut Screen, row: usize, text: &str, fg: u32, bg: u32) {
    let cols = usize::from(screen.cols);
    let chars: Vec<char> = text.chars().collect();
    let shown = &chars[chars.len().saturating_sub(cols - 1)..];
    let cells = &mut screen.cells[row * cols..(row + 1) * cols];
    for (i, cell) in cells.iter_mut().enumerate() {
        *cell = proto::Cell {
            ch: shown.get(i).copied().unwrap_or(' '),
            fg,
            bg,
            flags: 0,
        };
    }
}

/// Writes `text` right-aligned into row `row` of the screen, in the given
/// colours, as far as it fits.
fn overlay(screen: &mut Screen, row: usize, text: &str, fg: u32, bg: u32) {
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
            fg,
            bg,
            flags: 0,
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
        let argv = ["printf".to_string(), text.to_string()];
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
                };
                let pane = Pane::spawn(1, opts, Arc::new(watch::channel(0).0), exited).unwrap();
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                let screen = pane.text();
                pane.hangup();
                done.send(screen).unwrap();
            });
        });
        let screen = finished
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the pane's reader never let the runtime go");
        assert!(screen.contains('y'), "{screen:?}");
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
    async fn snapshot_inverts_selected_cells() {
        let pane = pane_showing("ab \\033[7mcd", "cd").await;
        pane.select(SelectionType::Simple, 1, 0, false);
        pane.extend_selection(3, 0, true);
        let screen = pane.snapshot();
        let inverted = |c: &proto::Cell| c.fg != screen.cells[0].fg;
        let row: Vec<bool> = screen.cells[..5].iter().map(inverted).collect();
        // b and the blank selected, c selected and already inverse, d inverse.
        assert_eq!(row, [false, true, true, false, true]);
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
        assert_eq!(pane.snapshot().cursor, Some((0, 3)));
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
        assert_eq!(screen.cursor, None);
        // Dumps show the text only.
        assert_eq!(pane.text(), "26\n27\n28\n29\n");
        pane.scroll(Scroll::Delta(-1));
        assert_eq!(pane.snapshot().cursor, None);
        assert!(pane.scroll(Scroll::Top));
        assert_eq!(rows(&pane.snapshot())[0], format!("{:<13}[27/27]", 1));
        assert!(!pane.scroll(Scroll::Top));
        assert!(pane.scroll(Scroll::Bottom));
        assert_eq!(pane.snapshot().cursor, Some((0, 3)));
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
        assert_eq!(screen.cursor, Some((11, 1)));
        assert!(row0(&screen).ends_with("[VI 0/0]"));
        pane.apply(Action::Motion(ViMotion::First));
        pane.apply(Action::Motion(ViMotion::Up));
        assert_eq!(pane.snapshot().cursor, Some((0, 0)));
        pane.apply(Action::ToggleSelection(SelectionType::Simple));
        pane.apply(Action::Motion(ViMotion::SemanticRightEnd));
        assert_eq!(pane.apply(Action::Copy).as_deref(), Some("hello"));
        assert_eq!(pane.selection_text(), None);
        // V selects the line; v on a selection of its own kind ends it.
        pane.apply(Action::ToggleSelection(SelectionType::Lines));
        assert_eq!(pane.selection_text().as_deref(), Some("hello world\n"));
        pane.apply(Action::ToggleSelection(SelectionType::Lines));
        assert_eq!(pane.selection_text(), None);
        // A copy with nothing selected copies nothing.
        assert_eq!(pane.apply(Action::Copy), None);
        pane.apply(Action::Jump(Jump::Bottom));
        assert_eq!(pane.snapshot().cursor.map(|(_, row)| row), Some(3));
        pane.apply(Action::Motion(ViMotion::Up));
        pane.apply(Action::Motion(ViMotion::Up));
        pane.apply(Action::Motion(ViMotion::First));
        assert_eq!(pane.snapshot().cursor, Some((0, 1)));
        assert_eq!(pane.apply(Action::Ignore), None);
        // Leaving keeps a selection and shows the terminal cursor again.
        pane.apply(Action::ToggleSelection(SelectionType::Semantic));
        pane.apply(Action::ToggleVi);
        assert_eq!(pane.selection_text().as_deref(), Some("foo-bar"));
        let screen = pane.snapshot();
        assert_eq!(screen.cursor, Some((11, 1)));
        assert!(!row0(&screen).contains("VI"));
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
        assert_eq!(screen.cursor, Some((17, 3)));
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
                .all(|c| c.bg == FOCUSED_MATCH_BG && c.flags & proto::FLAG_UNDERLINE != 0)
        );
        assert_ne!(cells[6].bg, FOCUSED_MATCH_BG);
        // Enter goes on in the search's direction.
        pane.apply(Action::SearchFocus { forward: true });
        let screen = pane.snapshot();
        assert!(rows(&screen).iter().any(|r| r.starts_with("needle 5")));
        // Esc makes the focused match the selection and ends the search.
        pane.apply(Action::SearchCancel);
        assert!(!pane.binding_mode().search);
        assert_eq!(pane.selection_text().as_deref(), Some("needle"));
        assert!(pane.snapshot().cells.iter().all(|c| c.bg != MATCH_BG));
    }

    #[tokio::test]
    async fn search_keeps_focus_out_of_view_and_on_overlaps() {
        // Backwards, "00" in "1000" is found at its end, which a forward
        // pass over the line never yields.
        let pane = pane_showing("x 1000", "1000").await;
        pane.apply(Action::SearchStart(Direction::Left));
        pane.apply(Action::SearchInput("00".into()));
        let screen = pane.snapshot();
        assert_eq!(screen.cells[4].bg, FOCUSED_MATCH_BG);
        assert_eq!(screen.cells[5].bg, FOCUSED_MATCH_BG);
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

    #[tokio::test]
    async fn history_grows_but_never_shrinks() {
        let pane = haystack().await;
        let history = |pane: &Pane| pane.term.lock().unwrap().grid().history_size();
        let before = history(&pane);
        assert!(before > 0);
        let lines = |n| proto::TermConfig {
            scrollback: Some(n),
            ..Default::default()
        };
        pane.configure(&lines(0));
        assert_eq!(history(&pane), before);
        assert_eq!(*pane.history.lock().unwrap(), DEFAULT_SCROLLBACK);
        pane.configure(&lines(50_000));
        assert_eq!(*pane.history.lock().unwrap(), 50_000);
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
            let (_, row) = screen.cursor.unwrap();
            rows(&screen)[usize::from(row)].clone()
        };
        // Forward from the bottom wraps to the top.
        assert!(cursor_line(&pane).starts_with("needle 5"));
        pane.apply(Action::SearchNext { forward: true });
        assert!(cursor_line(&pane).starts_with("needle 25"));
        pane.apply(Action::SearchNext { forward: false });
        assert!(cursor_line(&pane).starts_with("needle 5"));
        // Matches stay highlighted until vi mode ends.
        assert!(pane.snapshot().cells.iter().any(|c| c.bg == MATCH_BG));
        pane.apply(Action::ToggleVi);
        assert!(pane.snapshot().cells.iter().all(|c| c.bg != MATCH_BG));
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
