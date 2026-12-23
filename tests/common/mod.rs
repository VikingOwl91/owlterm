//! What the end-to-end tests share: a daemon of their own in a scratch
//! directory, and a way to wait for what it shows.
//!
//! Every owlterm these tests start goes through `Scratch::owlterm`. The
//! tests may run in a pane of the developer's own owlterm, on their
//! desktop: nothing of that may reach a test, or a mistake here reloads
//! their daemon or opens a window between their work.

// Each test file uses its own part of this.
#![allow(dead_code)]

#[cfg(all(feature = "ui", target_os = "linux"))]
mod output;
#[cfg(all(feature = "ui", target_os = "linux"))]
pub mod pointer;
#[cfg(all(feature = "ui", target_os = "linux"))]
pub mod slow;

use std::io::Read;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, mpsc};
use std::time::{Duration, Instant};

/// How long anything may take: a command to finish, a screen to show a
/// line. Far more than a loaded machine needs, so only a hang reaches it.
const PATIENCE: Duration = Duration::from_secs(20);

/// What the developer's session says about their owlterm and display,
/// and what points a shell at files of theirs.
const THEIRS: [&str; 10] = [
    "OWLTERM_SOCKET",
    "OWLTERM_PANE",
    "OWLTERM_DAEMON",
    "OWLTERM_TOKEN",
    "WAYLAND_DISPLAY",
    "DISPLAY",
    "DBUS_SESSION_BUS_ADDRESS",
    "ENV",
    "BASH_ENV",
    "HISTFILE",
];

/// Set to `cage` to let the tests with a window run: they start that
/// compositor, without a screen.
const COMPOSITOR: &str = "OWLTERM_E2E_COMPOSITOR";

/// A directory for one test: its socket, config, state and runtime files,
/// and the home of its shells.
/// Removed at the end, with every daemon left on its socket.
pub struct Scratch {
    dir: PathBuf,
}

/// A command that has ended.
pub struct Done {
    pub ok: bool,
    /// Its exit status, if it ended by itself.
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

/// A command that runs, as one that waits for something does.
pub struct Running {
    child: std::process::Child,
    name: String,
    stdout: mpsc::Receiver<String>,
    stderr: mpsc::Receiver<String>,
}

impl Running {
    /// Whether it still runs.
    pub fn runs(&mut self) -> bool {
        self.child.try_wait().unwrap().is_none()
    }

    /// Waits for its end and collects what it printed. One that hangs is
    /// killed, and the test fails. So it does if the output stays open: a
    /// process that goes on has it then.
    pub fn ends(mut self) -> Done {
        let deadline = Instant::now() + PATIENCE;
        let status = loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = self.child.kill();
                let _ = self.child.wait();
                panic!("owlterm {} did not end", self.name);
            }
            std::thread::sleep(Duration::from_millis(2));
        };
        let printed = |output: mpsc::Receiver<String>| {
            output.recv_timeout(PATIENCE).unwrap_or_else(|_| {
                panic!("owlterm {} ended, but its output stays open", self.name)
            })
        };
        Done {
            ok: status.success(),
            code: status.code(),
            stdout: printed(self.stdout),
            stderr: printed(self.stderr),
        }
    }
}

impl Scratch {
    pub fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        // Short: a socket path holds 108 bytes.
        let name = format!("owlterm-e2e-{}-{n}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        let mut private = std::fs::DirBuilder::new();
        private.mode(0o700);
        private.create(&dir).unwrap();
        for part in ["run", "config", "state", "home", "bin"] {
            private.create(dir.join(part)).unwrap();
        }
        Self { dir }
    }

    /// Puts a stand-in for xdg-open where the programs of this test find
    /// it: it writes down what it was asked to open, a line each, in the
    /// file this returns.
    pub fn xdg_open(&self) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let asked = self.file("opened");
        let name = if cfg!(target_os = "macos") {
            "bin/open"
        } else {
            "bin/xdg-open"
        };
        let stand_in = self.file(name);
        let script = format!("#!/bin/sh\necho \"$1\" >> {}\n", asked.display());
        std::fs::write(&stand_in, script).unwrap();
        std::fs::set_permissions(&stand_in, std::fs::Permissions::from_mode(0o755)).unwrap();
        asked
    }

    /// Where a file `name` of this test goes.
    pub fn file(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    pub fn socket(&self) -> PathBuf {
        self.dir.join("o.sock")
    }

    /// `program`, knowing nothing of the developer's session.
    fn command(&self, program: &str) -> Command {
        let mut cmd = Command::new(program);
        for name in THEIRS {
            cmd.env_remove(name);
        }
        // The runtime directory too: a command that lost its --socket then
        // still looks here and not at the developer's daemon, and a
        // compositor puts its display here. And a home: the shells in the
        // panes keep a history there.
        // Its own programs first: a test puts stand-ins there for what
        // owlterm starts, such as xdg-open.
        let mut path = self.dir.join("bin").into_os_string();
        if let Some(rest) = std::env::var_os("PATH") {
            path.push(":");
            path.push(rest);
        }
        cmd.env("XDG_RUNTIME_DIR", self.dir.join("run"))
            .env("PATH", path)
            .env("HOME", self.dir.join("home"))
            .env("XDG_CONFIG_HOME", self.dir.join("config"))
            .env("XDG_STATE_HOME", self.dir.join("state"))
            .env("PS1", "$ ")
            .current_dir(&self.dir)
            .stdin(Stdio::null());
        cmd
    }

    /// A path in this test's directory.
    pub fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    /// owlterm on this test's socket.
    pub fn owlterm(&self) -> Command {
        let mut cmd = self.command(env!("CARGO_BIN_EXE_owlterm"));
        cmd.arg("--socket").arg(self.socket());
        cmd
    }

    /// Installs owlterm in this test's directory, over the one that is
    /// there: the same program as another file, as an update leaves it.
    pub fn installs(&self) {
        self.installs_file(env!("CARGO_BIN_EXE_owlterm").as_ref());
    }

    /// The same with `file` as the program.
    pub fn installs_file(&self, file: &std::path::Path) {
        let new = self.file("installed.new");
        std::fs::copy(file, &new).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&new, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::rename(new, self.file("installed")).unwrap();
    }

    /// The windows that run the owlterm installed last, by their processes.
    #[cfg(target_os = "linux")]
    pub fn updated(&self) -> Vec<u32> {
        let installed = self.file("installed");
        processes()
            .filter(|pid| {
                let exe = std::fs::read_link(format!("/proc/{pid}/exe"));
                exe.is_ok_and(|exe| exe == installed) && runs(*pid)
            })
            .collect()
    }

    /// Runs owlterm with `args` to its end.
    pub fn run(&self, args: &[&str]) -> Done {
        self.starts(args).ends()
    }

    /// Starts owlterm with `args` and does not wait for it.
    pub fn starts(&self, args: &[&str]) -> Running {
        let mut cmd = self.owlterm();
        cmd.args(args);
        start(cmd, &args.join(" "))
    }

    /// The output of a command that must succeed.
    pub fn ok(&self, args: &[&str]) -> String {
        let done = self.run(args);
        assert!(done.ok, "owlterm {}: {}", args.join(" "), done.stderr);
        done.stdout
    }

    /// A daemon in the foreground, without QUIC unless `flags` ask for it.
    pub fn daemon(&self, flags: &[&str]) -> Daemon<'_> {
        let log = std::fs::File::create(self.dir.join("daemon.out")).unwrap();
        let mut cmd = self.owlterm();
        cmd.args(["daemon", "run", "--shell", "/bin/sh"]);
        if !flags.contains(&"--listen-quic") {
            cmd.arg("--no-quic");
        }
        cmd.args(flags).stdout(log.try_clone().unwrap()).stderr(log);
        let mut child = spawn(&mut cmd).unwrap();
        eventually("the daemon to listen", || {
            if let Some(status) = child.try_wait().unwrap() {
                panic!("the daemon left ({status}): {}", self.daemon_log());
            }
            self.run(&["daemon", "status"]).ok.then_some(())
        });
        Daemon {
            scratch: self,
            child,
        }
    }

    /// What the daemon of `Scratch::daemon` printed.
    pub fn daemon_log(&self) -> String {
        std::fs::read_to_string(self.dir.join("daemon.out")).unwrap_or_default()
    }

    /// The daemons on this test's socket, by the arguments they were
    /// started with. The path is this test's alone, so no other owlterm
    /// has it.
    #[cfg(target_os = "linux")]
    pub fn daemons(&self) -> Vec<u32> {
        let socket = self.socket();
        let socket = socket.as_os_str().as_encoded_bytes();
        processes()
            .filter(|pid| {
                let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
                let mut args = cmdline.split(|b| *b == 0);
                args.clone().any(|arg| arg == socket) && args.any(|arg| arg == b"run")
            })
            .collect()
    }

    /// The daemons on this test's socket, by the arguments they were
    /// started with. The path is this test's alone, so no other owlterm
    /// has it.
    #[cfg(target_os = "macos")]
    pub fn daemons(&self) -> Vec<u32> {
        let socket = self.socket();
        let socket = socket.to_string_lossy();
        ps(&["-ww", "-axo", "pid=,args="])
            .unwrap_or_default()
            .lines()
            .filter_map(|line| {
                let (pid, args) = line.trim_start().split_once(char::is_whitespace)?;
                let mut words = args.split_whitespace();
                let matches = words.clone().any(|arg| arg == socket.as_ref())
                    && words.any(|arg| arg == "run");
                matches.then(|| pid.parse().ok()).flatten()
            })
            .collect()
    }

    /// What `pane` shows.
    pub fn dump(&self, pane: u32) -> String {
        self.ok(&["ctl", "dump", "--pane", &pane.to_string()])
    }

    /// Types `text` into `pane`. `\n` and the like are for `ctl send` to
    /// read, so write them as `\\n`.
    pub fn send(&self, pane: u32, text: &str) {
        self.ok(&["ctl", "send", "--pane", &pane.to_string(), text]);
    }

    /// Waits until `pane` shows a line that `found` takes, and returns
    /// what it made of it.
    pub fn line<T>(&self, pane: u32, mut found: impl FnMut(&str) -> Option<T>) -> T {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let shown = self.dump(pane);
            if let Some(found) = shown.lines().find_map(&mut found) {
                return found;
            }
            assert!(Instant::now() < deadline, "pane {pane} shows:\n{shown}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Waits until `pane` shows `text`. Take one that the line typed for
    /// it does not hold. Where on a line it stands is not asked: after a
    /// split an answer was seen behind a command line that bash had drawn
    /// a second time.
    pub fn shows(&self, pane: u32, text: &str) {
        self.line(pane, |line| line.contains(text).then_some(()));
    }

    /// The sessions `ctl sessions` names: id, panes, windows.
    pub fn sessions(&self) -> Vec<(u32, u32, u32)> {
        let list = self.ok(&["ctl", "sessions"]);
        let sessions = list.lines().map(|line| {
            // "*  1  2 panes  1 window", or "detached" for the windows.
            let mut words = line.trim_start_matches('*').split_whitespace();
            let id = words.next().and_then(|word| word.parse().ok());
            let panes = words.next().and_then(|word| word.parse().ok());
            let windows = words.nth(1).map(|word| word.parse().unwrap_or(0));
            match (id, panes, windows) {
                (Some(id), Some(panes), Some(windows)) => (id, panes, windows),
                _ => panic!("no session in {line:?}"),
            }
        });
        sessions.collect()
    }

    /// Waits until the sessions are `expected`: id, panes, windows.
    pub fn has_sessions(&self, expected: &[(u32, u32, u32)]) {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let found = self.sessions();
            if found == expected {
                return;
            }
            assert!(Instant::now() < deadline, "the sessions are {found:?}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// A compositor without a screen, for this test alone. Only where
    /// asked for: see `COMPOSITOR`.
    pub fn display(&self) -> Display<'_> {
        let asked = std::env::var(COMPOSITOR).unwrap_or_default();
        assert_eq!(
            asked, "cage",
            "tests with a window start a compositor: set {COMPOSITOR}=cage to let them"
        );
        let log = std::fs::File::create(self.dir.join("cage.out")).unwrap();
        let mut cmd = self.command("cage");
        // Without a screen, a seat or input devices, drawing in memory.
        // Its display goes where XDG_RUNTIME_DIR points: into this
        // test's directory, away from the developer's.
        cmd.env("WLR_BACKENDS", "headless")
            .env("WLR_HEADLESS_OUTPUTS", "1")
            .env("WLR_LIBINPUT_NO_DEVICES", "1")
            .env("WLR_RENDERER", "pixman")
            // cage wants a program and ends with it. It leaves it behind
            // when killed, so both get a group to end them by. Ten
            // minutes, far longer than a test: a run that is interrupted
            // ends nothing, and this ends by itself.
            .args(["--", "sleep", "600"])
            .process_group(0)
            .stdout(log.try_clone().unwrap())
            .stderr(log);
        let mut cage = spawn(&mut cmd).expect("cage is installed");
        let run = self.dir.join("run");
        let name = eventually("the compositor's display", || {
            if let Some(status) = cage.try_wait().unwrap() {
                let log = std::fs::read_to_string(self.dir.join("cage.out"));
                panic!("cage left ({status}): {}", log.unwrap_or_default());
            }
            let mut entries = std::fs::read_dir(&run).unwrap();
            entries.find_map(|entry| {
                let name = entry.ok()?.file_name().into_string().ok()?;
                let number = name.strip_prefix("wayland-")?;
                number.parse::<u32>().ok().map(|_| name)
            })
        });
        let mut display = Display {
            scratch: self,
            cage,
            keyboard: None,
            name,
        };
        // A keyboard that stays: with none, a window lets go of its own
        // between two keys typed, and misses the first of the next.
        let mut hold = display.wtype();
        hold.args(["-s", "600000", ""]);
        display.keyboard = Some(spawn(&mut hold).expect("wtype is installed"));
        display
    }

    /// The size of `pane` in cells, as `ctl list` has it: columns, rows.
    pub fn size(&self, pane: u32) -> (u32, u32) {
        let list = self.ok(&["ctl", "list"]);
        let found = list.lines().find_map(|line| {
            let mut words = line.trim_start_matches('*').split_whitespace();
            let id: u32 = words.next()?.parse().ok()?;
            let (cols, rows) = words.next()?.split_once('x')?;
            (id == pane).then_some((cols.parse().ok()?, rows.parse().ok()?))
        });
        found.unwrap_or_else(|| panic!("no pane {pane} in {list:?}"))
    }

    /// The row of pane 1 that shows `line`, and nothing else.
    pub fn row_of(&self, line: &str) -> u32 {
        eventually(&format!("a row with {line:?}"), || {
            let shown = self.dump(1);
            shown.lines().position(|l| l == line).map(|row| row as u32)
        })
    }

    /// Where a cell of pane 1 is in a window that the pane fills, on an
    /// output of `output` pixels, which cage gives a window all of. For
    /// the padding and the font that owlterm starts with: cells are a
    /// whole number of pixels, and the window has less than one left over.
    pub fn cell(&self, output: (u32, u32), col: u32, row: u32) -> Cell {
        self.cell_scaled(output, 1, col, row)
    }

    /// The same on an output with a scale, whose pixels `output` counts:
    /// the padding is `scale` times as wide there.
    pub fn cell_scaled(&self, output: (u32, u32), scale: u32, col: u32, row: u32) -> Cell {
        let padding = PADDING * scale;
        let (cols, rows) = self.size(1);
        let width = (output.0 - 2 * padding) / cols;
        let height = (output.1 - 2 * padding) / rows;
        Cell {
            x: padding + col * width,
            y: padding + row * height,
            width,
            height,
        }
    }

    /// Writes the config file that the windows of this test read.
    pub fn config(&self, toml: &str) {
        let file = self.dir.join("config/owlterm/config.toml");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, toml).unwrap();
    }

    /// The pane with the focus, which `ctl list` marks.
    pub fn focused(&self) -> u32 {
        let list = self.ok(&["ctl", "list"]);
        let marked = list.lines().find_map(|line| line.strip_prefix('*'));
        let id = marked.and_then(|line| line.split_whitespace().next()?.parse().ok());
        id.unwrap_or_else(|| panic!("no pane with the focus in {list:?}"))
    }

    /// The ids of the panes `ctl list` names.
    pub fn panes(&self) -> Vec<u32> {
        let list = self.ok(&["ctl", "list"]);
        let ids = list.lines().map(|line| {
            let id = line.trim_start_matches(['*', ' ']).split(' ').next();
            id.and_then(|id| id.parse().ok())
                .unwrap_or_else(|| panic!("no pane id in {line:?}"))
        });
        ids.collect()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        // Daemons that `daemon start` put in the background, and any a
        // failed test left behind.
        for pid in self.daemons() {
            kill(pid);
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// A daemon that is this test's child, so its pid is known and stays the
/// same over a reload.
pub struct Daemon<'a> {
    scratch: &'a Scratch,
    child: Child,
}

impl Daemon<'_> {
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// The processes it started, the shells of its panes, in order.
    pub fn children(&self) -> Vec<u32> {
        let parent = self.pid();
        let mut children: Vec<_> = processes()
            .filter(|pid| parent_of(*pid) == Some(parent))
            .collect();
        children.sort_unstable();
        children
    }

    /// Asks it to stop and waits until it has.
    pub fn stop(mut self) {
        self.scratch.ok(&["daemon", "stop"]);
        let deadline = Instant::now() + PATIENCE;
        while self.child.try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline, "the daemon did not stop");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Daemon<'_> {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A compositor that is this test's child, and the keyboard typed on.
/// A key held down. A keyboard that goes takes its keys along, so the
/// end of its wtype lets go of it.
pub struct Held(Child);

impl Drop for Held {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The window's padding in pixels, where no config says otherwise.
const PADDING: u32 = 4;

/// The pixels of a cell: its top left corner and its size.
#[derive(Clone, Copy, Debug)]
pub struct Cell {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl Cell {
    /// The pixel `tenths` of its width from the left, at half its height.
    pub fn at(&self, tenths: u32) -> (u32, u32) {
        (self.x + tenths * self.width / 10, self.y + self.height / 2)
    }

    pub fn middle(&self) -> (u32, u32) {
        self.at(5)
    }
}

/// What the compositor shows, as grim took it.
pub struct Picture {
    width: u32,
    height: u32,
    rgb: Vec<u8>,
}

impl Picture {
    /// From a PPM of the kind grim writes: P6, 255 a channel.
    fn read(ppm: &[u8]) -> Self {
        let mut rest = ppm;
        let mut word = || {
            let end = rest.iter().position(u8::is_ascii_whitespace).unwrap();
            let word = std::str::from_utf8(&rest[..end]).unwrap().to_owned();
            rest = &rest[end + 1..];
            word
        };
        assert_eq!(word(), "P6");
        let width: u32 = word().parse().unwrap();
        let height: u32 = word().parse().unwrap();
        assert_eq!(word(), "255");
        assert_eq!(rest.len(), (width * height * 3) as usize);
        Self {
            width,
            height,
            rgb: rest.to_vec(),
        }
    }

    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// The colour of a pixel, as 0xrrggbb.
    pub fn at(&self, (x, y): (u32, u32)) -> u32 {
        assert!(x < self.width && y < self.height, "({x}, {y}) is outside");
        let i = ((y * self.width + x) * 3) as usize;
        let [r, g, b] = [self.rgb[i], self.rgb[i + 1], self.rgb[i + 2]].map(u32::from);
        r << 16 | g << 8 | b
    }
}

pub struct Display<'a> {
    scratch: &'a Scratch,
    cage: Child,
    keyboard: Option<Child>,
    name: String,
}

impl Display<'_> {
    /// A window: `owlterm` with `args`, on this display.
    pub fn window(&self, args: &[&str]) -> Window {
        self.window_with(&[], args)
    }

    /// The same, of the owlterm that `Scratch::installs` put there.
    pub fn installed(&self, args: &[&str]) -> Window {
        let program = self.scratch.file("installed");
        let mut cmd = self.scratch.command(program.to_str().unwrap());
        cmd.arg("--socket").arg(self.scratch.socket());
        self.opens(cmd, &[], args)
    }

    /// The same, with `env` in its environment: names and values.
    pub fn window_with(&self, env: &[(&str, &str)], args: &[&str]) -> Window {
        self.opens(self.scratch.owlterm(), env, args)
    }

    fn opens(&self, mut cmd: Command, env: &[(&str, &str)], args: &[&str]) -> Window {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let log = self.scratch.dir.join(format!("window-{n}.out"));
        let out = std::fs::File::create(&log).unwrap();
        cmd.env("WAYLAND_DISPLAY", &self.name)
            .envs(env.iter().copied())
            .args(args)
            .stdout(out.try_clone().unwrap())
            .stderr(out);
        Window {
            child: spawn(&mut cmd).unwrap(),
            log,
        }
    }

    /// A window on the daemon's first session, at a shell's prompt and
    /// with the keyboard.
    pub fn typing(&self) -> Window {
        let window = self.window(&["ui", "--no-spawn"]);
        self.scratch.has_sessions(&[(1, 1, 1)]);
        self.reaches(1);
        window
    }

    /// A pointer on this display. Make it before the windows: one that
    /// opens later learns of it at its start.
    #[cfg(all(feature = "ui", target_os = "linux"))]
    pub fn pointer(&self) -> pointer::Pointer {
        pointer::Pointer::on(&self.scratch.dir.join("run").join(&self.name))
    }

    /// Whether the output can be given a scale. The cage of Ubuntu 24.04
    /// (0.1.5) ends when it is: what needs a scale is left out there.
    pub fn takes_a_scale(&self) -> bool {
        let mut cmd = self.scratch.command("cage");
        cmd.arg("-v");
        let said = finish(cmd, "cage -v");
        let said = format!("{}{}", said.stdout, said.stderr);
        !said.contains("version 0.1.")
    }

    /// Gives the output a scale, as a screen with small pixels has one.
    #[cfg(all(feature = "ui", target_os = "linux"))]
    pub fn scales(&self, scale: f64) {
        output::scales(&self.scratch.dir.join("run").join(&self.name), scale);
    }

    /// What the display shows now.
    pub fn shot(&self) -> Picture {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let file = self.scratch.dir.join(format!("shot-{n}.ppm"));
        let mut cmd = self.scratch.command("grim");
        cmd.env("WAYLAND_DISPLAY", &self.name);
        cmd.args(["-t", "ppm"]).arg(&file);
        let done = finish(cmd, "grim");
        assert!(done.ok, "grim: {}", done.stderr);
        let picture = Picture::read(&std::fs::read(&file).unwrap());
        std::fs::remove_file(file).unwrap();
        picture
    }

    /// Looks until the display shows what `found` looks for. That a pane
    /// has a text says nothing of the picture: the window draws it later,
    /// and the compositor shows it later still. `found` says what is
    /// missing, for the test that waited in vain.
    pub fn sees<T>(&self, mut found: impl FnMut(&Picture) -> Result<T, String>) -> T {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let missing = match found(&self.shot()) {
                Ok(seen) => return seen,
                Err(missing) => missing,
            };
            assert!(Instant::now() < deadline, "the picture: {missing}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn wtype(&self) -> Command {
        let mut cmd = self.scratch.command("wtype");
        cmd.env("WAYLAND_DISPLAY", &self.name);
        cmd
    }

    /// Types `text` into the window that has the keyboard. It is on its
    /// way when this returns, not there: wait for what it does before
    /// anything goes to the pane by another road.
    pub fn types(&self, text: &str) {
        let mut cmd = self.wtype();
        cmd.arg("--").arg(text);
        assert!(finish(cmd, "wtype").ok, "typing {text:?}");
    }

    /// Presses `key`, by its XKB name, with `mods` held: ctrl, shift, alt.
    pub fn presses(&self, mods: &[&str], key: &str) {
        let mut cmd = self.wtype();
        for held in mods {
            cmd.args(["-M", held]);
        }
        cmd.args(["-k", key]);
        for held in mods.iter().rev() {
            cmd.args(["-m", held]);
        }
        let done = finish(cmd, "wtype");
        assert!(done.ok, "pressing {key}: {}", done.stderr);
    }

    /// Holds the key `held` (ctrl, shift, alt) down while `during` runs.
    /// The window learns of the key a moment after this has pressed it,
    /// and nothing here tells when: try again what did not work.
    pub fn holds(&self, held: &str, during: impl FnOnce()) {
        // Down, and then asleep for longer than a test. A keyboard that
        // goes takes its keys along, so ending wtype lets go of this one.
        let mut cmd = self.wtype();
        cmd.args(["-M", held, "-s", "600000"]);
        let mut wtype = spawn(&mut cmd).unwrap();
        during();
        let _ = wtype.kill();
        let _ = wtype.wait();
    }

    /// Holds `held` down until what this gives is dropped, and types
    /// `key` twice after pressing it: once the pane shows those two, the
    /// window knows of the held key. They come as without it, wtype's
    /// keys have one level each.
    pub fn held(&self, held: &str, key: &str) -> Held {
        let mut cmd = self.wtype();
        cmd.args(["-M", held, "-k", key, "-k", key, "-s", "600000"]);
        Held(spawn(&mut cmd).unwrap())
    }

    /// Waits until keys reach `pane`, which the window with the keyboard
    /// must show with the focus, at a shell's prompt. A window takes a
    /// moment to learn of a keyboard, and keys typed before are lost: so
    /// this types a comment, which a shell does nothing with, until the
    /// pane shows one.
    pub fn reaches(&self, pane: u32) {
        self.reaches_in(self.scratch, pane);
    }

    /// The same for a pane of the daemon of `scratch`, which the window
    /// shows from elsewhere.
    pub fn reaches_in(&self, scratch: &Scratch, pane: u32) {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let mark = format!("#key{}", NEXT.fetch_add(1, Ordering::Relaxed));
        let deadline = Instant::now() + PATIENCE;
        loop {
            self.types(&mark);
            let tried = Instant::now();
            while tried.elapsed() < Duration::from_millis(500) {
                if scratch.dump(pane).contains(&mark) {
                    // Until the shell has a new line: a key is on its way
                    // through the window when wtype is done, and what
                    // `ctl send` types next could overtake it.
                    self.presses(&[], "Return");
                    return eventually("the prompt after the comment", || {
                        let shown = scratch.dump(pane);
                        let last = shown.lines().rfind(|line| !line.is_empty());
                        last.is_some_and(|line| !line.contains(&mark)).then_some(())
                    });
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            assert!(Instant::now() < deadline, "no key reached pane {pane}");
        }
    }
}

impl Drop for Display<'_> {
    fn drop(&mut self) {
        if let Some(mut keyboard) = self.keyboard.take() {
            let _ = keyboard.kill();
            let _ = keyboard.wait();
        }
        // SAFETY: a signal to the group made for this compositor, which
        // holds nothing but it and the program it was given.
        unsafe { libc::kill(-(self.cage.id() as libc::pid_t), libc::SIGKILL) };
        let _ = self.cage.wait();
    }
}

/// A window that is this test's child.
pub struct Window {
    child: Child,
    log: PathBuf,
}

impl Window {
    /// Whether its process still runs.
    pub fn runs(&mut self) -> bool {
        self.child.try_wait().unwrap().is_none()
    }

    /// Waits until it has ended, and says whether it did so in peace.
    pub fn ends_well(&mut self) -> bool {
        let deadline = Instant::now() + PATIENCE;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status.success();
            }
            assert!(Instant::now() < deadline, "the window did not end");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// What it printed.
    pub fn log(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }

    /// Ends it, as a compositor that closes it would not: at once.
    pub fn close(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Whether a process `pid` is there and has not ended.
#[cfg(target_os = "linux")]
pub fn runs(pid: u32) -> bool {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
    // After the name, which may hold anything: the state. Z is a process
    // that ended and waits for its parent to ask.
    stat.rsplit_once(')')
        .and_then(|(_, rest)| rest.split_whitespace().next())
        .is_some_and(|state| state != "Z")
}

/// Whether a process `pid` is there and has not ended.
#[cfg(target_os = "macos")]
pub fn runs(pid: u32) -> bool {
    let state = ps(&["-p", &pid.to_string(), "-o", "state="]).unwrap_or_default();
    let state = state.trim();
    !state.is_empty() && !state.starts_with('Z')
}

/// Calls `ready` until it returns something, and returns that.
pub fn eventually<T>(what: &str, mut ready: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + PATIENCE;
    loop {
        if let Some(found) = ready() {
            return found;
        }
        assert!(Instant::now() < deadline, "waited for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Runs `cmd` to its end and collects what it printed. One that hangs is
/// killed, and the test fails.
pub fn finish(cmd: Command, name: &str) -> Done {
    start(cmd, name).ends()
}

/// Starts `cmd`. Every process of these tests starts here, one at a time:
/// macOS has no pipe2, so a pipe is open to other processes for a moment
/// before it is close-on-exec. A daemon started in that moment by another
/// thread keeps the pipe, and who reads it waits for as long as it runs.
fn spawn(cmd: &mut Command) -> std::io::Result<Child> {
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
    let _guard = ONE_AT_A_TIME.lock().unwrap();
    cmd.spawn()
}

/// Starts `cmd`, with what it prints collected for its end.
fn start(mut cmd: Command, name: &str) -> Running {
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = spawn(&mut cmd).unwrap();
    // Read while it runs: a full pipe would stop it.
    let read = |mut from: Box<dyn Read + Send>| {
        let (printed, output) = mpsc::channel();
        std::thread::spawn(move || {
            let mut text = String::new();
            let _ = from.read_to_string(&mut text);
            let _ = printed.send(text);
        });
        output
    };
    let stdout = read(Box::new(child.stdout.take().unwrap()));
    let stderr = read(Box::new(child.stderr.take().unwrap()));
    Running {
        child,
        name: name.to_owned(),
        stdout,
        stderr,
    }
}

/// What `ps` prints, if it finds anything.
#[cfg(target_os = "macos")]
fn ps(args: &[&str]) -> Option<String> {
    let mut cmd = Command::new("ps");
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let out = spawn(&mut cmd).ok()?.wait_with_output().ok()?;
    let printed = String::from_utf8_lossy(&out.stdout).into_owned();
    out.status.success().then_some(printed)
}

#[cfg(target_os = "linux")]
fn processes() -> impl Iterator<Item = u32> {
    let entries = std::fs::read_dir("/proc").unwrap();
    entries.filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
}

#[cfg(target_os = "macos")]
fn processes() -> impl Iterator<Item = u32> {
    ps(&["-axo", "pid="])
        .expect("ps runs")
        .lines()
        .filter_map(|line| line.trim().parse().ok())
        .collect::<Vec<_>>()
        .into_iter()
}

#[cfg(target_os = "linux")]
fn parent_of(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, rest) = stat.rsplit_once(')')?;
    rest.split_whitespace().nth(1)?.parse().ok()
}

#[cfg(target_os = "macos")]
fn parent_of(pid: u32) -> Option<u32> {
    ps(&["-p", &pid.to_string(), "-o", "ppid="])?
        .trim()
        .parse()
        .ok()
}

fn kill(pid: u32) {
    // SAFETY: kill takes any pid; this one is a daemon of this test's.
    unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
}
