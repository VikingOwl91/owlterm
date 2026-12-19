//! Readiness pipe between `daemon start` and the daemon it spawns: the
//! daemon writes one byte once it accepts connections, so the starter waits
//! exactly as long as startup takes instead of polling the socket.

use std::fs::File;
use std::io::Write;
#[cfg(not(target_os = "linux"))]
use std::os::fd::AsRawFd;
use std::os::fd::{FromRawFd, OwnedFd};

use anyhow::Result;

/// Names the fd number the write end has in the daemon.
pub const ENV: &str = "OWLTERM_READY_FD";
/// Where the write end lands in the daemon.
pub const CHILD_FD: i32 = 3;

/// A close-on-exec pipe: (read end, write end).
#[cfg(target_os = "linux")]
pub fn pipe() -> Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0; 2];
    // SAFETY: pipe2 fills both fds on success; we own them afterwards.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    // SAFETY: fresh fds from pipe2, not owned by anything else.
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

/// A close-on-exec pipe: (read end, write end).
#[cfg(not(target_os = "linux"))]
pub fn pipe() -> Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0; 2];
    // SAFETY: pipe fills both fds on success; we own them afterwards.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    // SAFETY: fresh fds from pipe, not owned by anything else.
    let (rd, wr) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    for fd in [&rd, &wr] {
        // SAFETY: fcntl on an open fd we own.
        if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
    }
    Ok((rd, wr))
}

/// In the daemon: claims the write end named by `ENV`, if any, and makes it
/// close-on-exec so shells started later do not inherit it.
pub fn take_from_env() -> Option<File> {
    let fd: i32 = std::env::var(ENV).ok()?.parse().ok()?;
    // SAFETY: fcntl on an fd number; F_GETFD fails cleanly if it is not open.
    unsafe {
        if libc::fcntl(fd, libc::F_GETFD) < 0 {
            return None;
        }
        libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
        // The starter passed this fd to us alone; nothing else in this
        // process refers to it.
        Some(File::from_raw_fd(fd))
    }
}

pub fn notify(mut fd: File) {
    let _ = fd.write_all(b"1");
}
