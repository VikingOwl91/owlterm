//! A daemon that replaces itself with the installed binary, in place: the
//! same process, the same shells. It writes what it is into a sealed
//! memfd, leaves that, the PTYs, the listening socket and its lock open
//! across an exec of its own binary, and the new image builds itself from
//! them (`take`).
//!
//! The binary is the one this process was started from, by the path the
//! kernel has for it: no path comes in over a socket. It is opened once,
//! and that one file is checked, asked which state it reads, and run.
//! Nothing secret is in the state but what the screens show: the QUIC
//! token and certificate are read from disk again.

use std::ffi::CString;
use std::fs::File;
use std::io::{Read, Seek, Write};
use std::net::SocketAddr;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};

use super::layout::Node;
use super::{pane, state};
use crate::proto::{PaneId, SessionId, TermConfig};

/// The form of `Saved`. A change to it, or to what it holds, needs a new
/// number: an image that reads another one cannot take over at all.
pub const HEADER: u32 = 1;

const MAGIC: [u8; 4] = *b"OWLS";

/// The flag the new image is started with: the state's fd.
pub const RESTORE_FLAG: &str = "--restore-fd";

/// A session as it is handed on.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Session {
    pub id: SessionId,
    pub tree: Node,
    pub focused: PaneId,
    pub cols: u16,
    pub rows: u16,
    /// Its place among the detached ones. Every session has one in the
    /// new image: its windows come back by themselves, or not at all.
    pub detached: u64,
}

/// A daemon as it hands itself on.
#[derive(Serialize, Deserialize)]
pub struct Saved {
    pub instance: String,
    pub shell: String,
    pub cwd: PathBuf,
    pub socket: PathBuf,
    pub quic: Option<SocketAddr>,
    /// The listening socket and the instance's lock, by their numbers in
    /// this process.
    pub listener: RawFd,
    pub lock: RawFd,
    pub sessions: Vec<Session>,
    pub active: Option<SessionId>,
    pub next_pane: PaneId,
    pub next_session: SessionId,
    pub detaches: u64,
    pub config: TermConfig,
    pub panes: Vec<(SessionId, pane::Saved)>,
}

impl Saved {
    /// Every fd the state names.
    fn fds(&self) -> Vec<RawFd> {
        let panes = self.panes.iter().map(|(_, pane)| pane.fd);
        [self.listener, self.lock]
            .into_iter()
            .chain(panes)
            .collect()
    }
}

/// The forms this build writes and reads: of the daemon's state and of a
/// terminal. `owlterm daemon state-format` prints them.
pub fn forms() -> (u32, u32) {
    (HEADER, state::FORMAT)
}

/// The binary this process was started from, as it is on disk now: after
/// an install that is the new one, and the kernel's name for ours says
/// `(deleted)`.
pub fn binary() -> Result<File> {
    let link = std::fs::read_link("/proc/self/exe").context("reading /proc/self/exe")?;
    let bytes = link.as_os_str().as_bytes();
    let path = bytes.strip_suffix(b" (deleted)").unwrap_or(bytes);
    let path = PathBuf::from(std::ffi::OsStr::from_bytes(path));
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    vet(&file).with_context(|| format!("{} is not run", path.display()))?;
    Ok(file)
}

/// Whether `file` is a program only this user or root can have written.
fn vet(file: &File) -> Result<()> {
    let meta = file.metadata()?;
    ensure!(meta.is_file(), "not a regular file");
    // SAFETY: geteuid has no failure mode.
    let me = unsafe { libc::geteuid() };
    ensure!(
        meta.uid() == me || meta.uid() == 0,
        "it belongs to user {}",
        meta.uid()
    );
    ensure!(meta.mode() & 0o022 == 0, "others can write it");
    ensure!(meta.mode() & 0o111 != 0, "it is not executable");
    Ok(())
}

/// The path that names an open fd of this process, for a child or an
/// exec: the file itself, whatever its path names by now.
fn fd_path(fd: RawFd) -> String {
    format!("/proc/self/fd/{fd}")
}

/// Asks `binary` which forms it reads, and says whether it reads our
/// terminals. An error if it cannot take over at all: no reload in it,
/// or another form of state.
pub async fn asks(binary: &File) -> Result<bool> {
    let mut command = tokio::process::Command::new(fd_path(binary.as_raw_fd()));
    command
        .args(["daemon", "state-format"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(5), command.output())
        .await
        .map_err(|_| anyhow!("the installed owlterm does not answer"))?
        .context("running the installed owlterm")?;
    ensure!(
        output.status.success(),
        "the installed owlterm is from before reload"
    );
    reads(&String::from_utf8_lossy(&output.stdout))
}

/// What `owlterm daemon state-format` printed, against our own forms.
fn reads(answer: &str) -> Result<bool> {
    let mut numbers = answer.split_whitespace().map(str::parse::<u32>);
    let (Some(Ok(header)), Some(Ok(term))) = (numbers.next(), numbers.next()) else {
        bail!("the installed owlterm answers {answer:?}");
    };
    ensure!(
        header == HEADER,
        "the installed owlterm reads state of form {header}, this daemon writes form {HEADER}"
    );
    Ok(term == state::FORMAT)
}

/// The state in a memfd nobody can change any more.
pub fn seal(saved: &Saved) -> Result<OwnedFd> {
    // SAFETY: memfd_create returns a new fd or -1.
    let fd = unsafe {
        libc::memfd_create(
            c"owlterm-state".as_ptr(),
            libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error()).context("memfd_create");
    }
    // SAFETY: a fresh fd nothing else owns.
    let mut file = unsafe { File::from_raw_fd(fd) };
    file.write_all(&MAGIC)?;
    file.write_all(&HEADER.to_be_bytes())?;
    file.write_all(&postcard::to_stdvec(saved)?)?;
    let seals = libc::F_SEAL_WRITE | libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_SEAL;
    // SAFETY: fcntl on our own fd.
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_ADD_SEALS, seals) } < 0 {
        return Err(std::io::Error::last_os_error()).context("sealing the state");
    }
    Ok(file.into())
}

const SEALED: i32 =
    libc::F_SEAL_WRITE | libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_SEAL;

/// Sets or clears close-on-exec on `fd`.
fn close_on_exec(fd: RawFd, on: bool) -> std::io::Result<()> {
    let flags = if on { libc::FD_CLOEXEC } else { 0 };
    // SAFETY: fcntl on an fd number; a bad one fails cleanly.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, flags) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Replaces this process with `binary`, which gets `memfd` and every fd
/// `saved` names. Returns only if that failed: every fd is close-on-exec
/// again and the daemon is what it was.
pub fn exec(binary: &File, memfd: &OwnedFd, saved: &Saved) -> anyhow::Error {
    let kept: Vec<RawFd> = saved.fds().into_iter().chain([memfd.as_raw_fd()]).collect();
    let args = ["owlterm", "daemon", "run", RESTORE_FLAG];
    let mut argv: Vec<CString> = args.map(|a| CString::new(a).unwrap()).to_vec();
    argv.push(CString::new(memfd.as_raw_fd().to_string()).unwrap());
    let mut pointers: Vec<*const libc::c_char> = argv.iter().map(|a| a.as_ptr()).collect();
    pointers.push(std::ptr::null());
    unsafe extern "C" {
        static environ: *const *const libc::c_char;
    }
    let cleared = kept.iter().try_for_each(|fd| close_on_exec(*fd, false));
    let error = match cleared {
        // SAFETY: argv is null-terminated and outlives the call; the
        // environment is the process's own. On success this never
        // returns.
        Ok(()) => unsafe {
            libc::syscall(
                libc::SYS_execveat,
                binary.as_raw_fd(),
                c"".as_ptr(),
                pointers.as_ptr(),
                environ,
                libc::AT_EMPTY_PATH,
            );
            std::io::Error::last_os_error()
        },
        Err(e) => e,
    };
    for fd in kept {
        let _ = close_on_exec(fd, true);
    }
    anyhow!(error).context("starting the installed owlterm")
}

/// What the new image is built from: the state, and the fds it names,
/// each owned and close-on-exec.
pub struct Taken {
    pub saved: Saved,
    pub listener: OwnedFd,
    pub lock: OwnedFd,
    /// By pane, in the order of `saved.panes`.
    pub masters: Vec<OwnedFd>,
}

/// Reads the state the image before this one left in fd `memfd` and takes
/// the fds it names. Before anything else runs: until this returns the
/// fds are inherited by any child.
pub fn take(memfd: RawFd) -> Result<Taken> {
    ensure!(memfd > 2, "state in fd {memfd}");
    // The number is from the command line: only a sealed memfd of the
    // right kind is read, and it is closed once read.
    // SAFETY: fcntl on an fd number; a bad one fails cleanly.
    let seals = unsafe { libc::fcntl(memfd, libc::F_GET_SEALS) };
    ensure!(seals >= 0, "fd {memfd} holds no state");
    close_on_exec(memfd, true)?;
    // SAFETY: open, checked above, and handed to this image alone.
    let mut file = unsafe { File::from_raw_fd(memfd) };
    ensure!(
        seals & SEALED == SEALED,
        "the state in fd {memfd} is not sealed"
    );
    let mut bytes = Vec::new();
    file.rewind()?;
    file.read_to_end(&mut bytes)?;
    drop(file);
    let saved = decode(&bytes)?;
    let mut owned = own(&saved.fds(), memfd)?.into_iter();
    let listener = owned.next().context("no listener")?;
    let lock = owned.next().context("no lock")?;
    let masters: Vec<OwnedFd> = owned.collect();
    let is = |fd: &OwnedFd, test: fn(&std::fs::FileType) -> bool| {
        std::fs::metadata(fd_path(fd.as_raw_fd())).is_ok_and(|m| test(&m.file_type()))
    };
    ensure!(
        is(&listener, FileTypeExt::is_socket),
        "the listener is no socket"
    );
    ensure!(is(&lock, std::fs::FileType::is_file), "the lock is no file");
    for master in &masters {
        ensure!(
            is(master, FileTypeExt::is_char_device),
            "a pane's fd is no terminal"
        );
    }
    Ok(Taken {
        saved,
        listener,
        lock,
        masters,
    })
}

/// The state from the bytes of a memfd.
fn decode(bytes: &[u8]) -> Result<Saved> {
    let rest = bytes
        .strip_prefix(&MAGIC)
        .context("this is no owlterm state")?;
    let (header, rest) = rest.split_at_checked(4).context("the state is cut short")?;
    let header = u32::from_be_bytes(header.try_into().unwrap());
    ensure!(
        header == HEADER,
        "state of form {header}, this owlterm reads form {HEADER}"
    );
    postcard::from_bytes(rest).context("reading the state")
}

/// Takes ownership of inherited `fds`, each open, named once, none of
/// the standard three and none `but`. All of them are close-on-exec
/// before the first is owned.
fn own(fds: &[RawFd], but: RawFd) -> Result<Vec<OwnedFd>> {
    for (i, fd) in fds.iter().enumerate() {
        ensure!(*fd > 2 && *fd != but, "the state names fd {fd}");
        ensure!(!fds[..i].contains(fd), "the state names fd {fd} twice");
        // SAFETY: fcntl on an fd number; a bad one fails cleanly.
        ensure!(
            unsafe { libc::fcntl(*fd, libc::F_GETFD) } >= 0,
            "the state names fd {fd}, which is not open"
        );
    }
    for fd in fds {
        close_on_exec(*fd, true)?;
    }
    // SAFETY: open, distinct, and handed to this image alone.
    Ok(fds
        .iter()
        .map(|fd| unsafe { OwnedFd::from_raw_fd(*fd) })
        .collect())
}

/// The process is named by what it was started as; started from an fd,
/// that is the fd's number. Gives the main thread its name back.
pub fn name_process() {
    // SAFETY: a null-terminated name of under 16 bytes.
    unsafe { libc::prctl(libc::PR_SET_NAME, c"owlterm".as_ptr()) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn saved(fds: [RawFd; 2]) -> Saved {
        Saved {
            instance: "i".into(),
            shell: "/bin/sh".into(),
            cwd: "/".into(),
            socket: "/run/owlterm.sock".into(),
            quic: None,
            listener: fds[0],
            lock: fds[1],
            sessions: vec![Session {
                id: 3,
                tree: Node::Leaf(7),
                focused: 7,
                cols: 80,
                rows: 24,
                detached: 2,
            }],
            active: Some(3),
            next_pane: 8,
            next_session: 4,
            detaches: 2,
            config: TermConfig::default(),
            panes: Vec::new(),
        }
    }

    fn close_on_exec_is_set(fd: RawFd) -> bool {
        // SAFETY: fcntl on an open fd.
        unsafe { libc::fcntl(fd, libc::F_GETFD) & libc::FD_CLOEXEC != 0 }
    }

    /// A file of its own in a directory of its own, with `mode`.
    fn file_with(mode: u32) -> (PathBuf, File) {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("owlterm-reload-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("owlterm");
        std::fs::write(&path, b"#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        let file = File::open(&path).unwrap();
        (dir, file)
    }

    #[test]
    fn only_a_program_of_ours_is_run() {
        let reason = |mode| {
            let (dir, file) = file_with(mode);
            let verdict = vet(&file).map_err(|e| e.to_string());
            std::fs::remove_dir_all(dir).unwrap();
            verdict
        };
        assert_eq!(reason(0o755), Ok(()));
        assert_eq!(reason(0o700), Ok(()));
        assert_eq!(reason(0o757).unwrap_err(), "others can write it");
        assert_eq!(reason(0o775).unwrap_err(), "others can write it");
        assert_eq!(reason(0o644).unwrap_err(), "it is not executable");
        let dir = File::open(std::env::temp_dir()).unwrap();
        assert_eq!(vet(&dir).unwrap_err().to_string(), "not a regular file");
        // The test binary itself passes, by the path the kernel has.
        binary().unwrap();
    }

    #[test]
    fn the_installed_binary_says_what_it_reads() {
        let ours = format!("{HEADER} {}\n", state::FORMAT);
        assert!(reads(&ours).unwrap());
        // Other terminals: it takes over, with blank screens.
        let other = format!("{HEADER} {}\n", state::FORMAT + 1);
        assert!(!reads(&other).unwrap());
        // Another state: it cannot.
        let error = reads(&format!("{} {}\n", HEADER + 1, state::FORMAT)).unwrap_err();
        assert!(
            error.to_string().contains("reads state of form 2"),
            "{error}"
        );
        assert!(reads("").is_err());
        assert!(reads("owlterm 0.1.0").is_err());
    }

    #[test]
    fn the_state_is_sealed_and_read_once() {
        let (dir, lock) = file_with(0o600);
        let (listener, _) = std::os::unix::net::UnixStream::pair().unwrap();
        let before = saved([listener.as_raw_fd(), lock.as_raw_fd()]);
        let memfd = seal(&before).unwrap();
        // Sealed: no write, no truncation, no unsealing.
        let mut again = File::from(memfd.try_clone().unwrap());
        assert!(again.write_all(b"x").is_err());
        assert!(again.set_len(0).is_err());
        // SAFETY: fcntl on our own fd.
        let seals = unsafe { libc::fcntl(memfd.as_raw_fd(), libc::F_GET_SEALS) };
        assert_eq!(seals & SEALED, SEALED);

        // As the next image finds them: the numbers, and none of them
        // close-on-exec.
        let fds = [OwnedFd::from(listener), OwnedFd::from(lock)];
        let numbers: Vec<RawFd> = fds
            .into_iter()
            .map(std::os::fd::IntoRawFd::into_raw_fd)
            .collect();
        // A number no other test's files get: it is taken again below when
        // it is closed, and take() closes what it finds.
        // SAFETY: fcntl on our own fd; returns a new fd or -1.
        let memfd = unsafe { libc::fcntl(memfd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 900) };
        assert!(memfd >= 900);
        for fd in numbers.iter().chain([&memfd]) {
            close_on_exec(*fd, false).unwrap();
        }
        let taken = take(memfd).unwrap();
        assert_eq!(taken.saved.sessions, before.sessions);
        assert_eq!(taken.saved.socket, before.socket);
        assert_eq!(taken.listener.as_raw_fd(), numbers[0]);
        assert_eq!(taken.lock.as_raw_fd(), numbers[1]);
        assert!(close_on_exec_is_set(numbers[0]) && close_on_exec_is_set(numbers[1]));
        // The state is closed: its number holds nothing to read again.
        assert!(take(memfd).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn what_is_no_state_is_not_taken() {
        // Not sealed, so anyone with the fd could still change it.
        // SAFETY: memfd_create returns a new fd or -1.
        let open = unsafe { libc::memfd_create(c"t".as_ptr(), libc::MFD_ALLOW_SEALING) };
        let error = take(open).err().unwrap().to_string();
        assert!(error.contains("not sealed"), "{error}");
        // No memfd at all (a file in a tmpfs has seals too, but not
        // these), and no fd at all.
        let (dir, file) = file_with(0o600);
        let plain = std::os::fd::IntoRawFd::into_raw_fd(file);
        assert!(take(plain).is_err());
        assert!(take(0).is_err());
        assert!(take(1 << 20).is_err());
        std::fs::remove_dir_all(dir).unwrap();

        assert!(decode(b"").is_err());
        assert!(decode(b"OWLS").is_err());
        let other = [&MAGIC[..], &(HEADER + 1).to_be_bytes()].concat();
        let error = decode(&other).err().unwrap().to_string();
        assert!(error.contains("state of form 2"), "{error}");
        let cut = [&MAGIC[..], &HEADER.to_be_bytes(), &[1, 2, 3]].concat();
        assert!(decode(&cut).is_err());
    }

    #[test]
    fn a_start_that_fails_leaves_nothing_open_to_children() {
        let (dir, lock) = file_with(0o600);
        let (listener, _) = std::os::unix::net::UnixStream::pair().unwrap();
        let state = saved([listener.as_raw_fd(), lock.as_raw_fd()]);
        let memfd = seal(&state).unwrap();
        // Executable by its mode, but no program.
        let (other, _) = file_with(0o700);
        std::fs::write(other.join("owlterm"), [0x7f, 1, 2, 3]).unwrap();
        let no_program = File::open(other.join("owlterm")).unwrap();
        let error = exec(&no_program, &memfd, &state);
        assert!(error.to_string().contains("starting the installed owlterm"));
        for fd in [listener.as_raw_fd(), lock.as_raw_fd(), memfd.as_raw_fd()] {
            assert!(close_on_exec_is_set(fd), "fd {fd}");
        }
        for dir in [dir, other] {
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn inherited_fds_are_checked_before_any_is_owned() {
        let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
        let (a, b) = (a.as_raw_fd(), b.as_raw_fd());
        let refused = |fds: &[RawFd], but| own(fds, but).err().unwrap().to_string();
        assert!(refused(&[a, a], -1).contains("twice"));
        assert!(refused(&[a, 2], -1).contains("names fd 2"));
        assert!(refused(&[a, -1], -1).contains("names fd -1"));
        assert!(refused(&[a, b], b).contains(&format!("names fd {b}")));
        assert!(refused(&[a, 1 << 20], -1).contains("not open"));
        // Refused as a whole: nothing was touched.
        close_on_exec(a, false).unwrap();
        assert!(own(&[a, 1 << 20], -1).is_err());
        assert!(!close_on_exec_is_set(a));
    }
}
