//! A window that goes on as a process of the installed owlterm, after an
//! update. A Wayland window cannot pass from one process to another, so the
//! new process opens one of its own on the same session. The old window
//! stays until that one shows the session, and for good if it never does.
//!
//! The old process starts the new one with one end of a socket as its stdin
//! and writes there what it shows. The answer is `SHOWS`, or `FAILS` and why.

use std::io::{Read, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

use super::app::Kept;
use super::net::{NetEvent, Shown, UiSender};
use crate::daemon;
use crate::proto::{Place, SessionId};

/// The form of `State`, sent before it. A change to `State` needs a new
/// number, and a window that is to update into that build is of an older one:
/// go on reading the older forms.
const FORM: u32 = 1;

const SHOWS: u8 = b'y';
const FAILS: u8 = b'n';

/// How long the new process has to show the session.
const PATIENCE: Duration = Duration::from_secs(15);

/// The most that is read: a clipboard and little else.
const MAX_STATE: u64 = 64 << 20;

/// What a window was opened with.
pub struct Options {
    pub socket: PathBuf,
    pub app_id: String,
    pub title: Option<String>,
    pub font_size: Option<f32>,
}

/// A window as it is handed on. It can hold a token and the clipboard: it
/// goes over the socket only, never to a command line or a file.
#[derive(Serialize, Deserialize, Clone, PartialEq)]
pub struct State {
    /// The daemon here.
    pub socket: PathBuf,
    pub app_id: String,
    pub title: Option<String>,
    pub font_size: Option<f32>,
    /// In logical pixels, for a compositor that leaves it to the window.
    pub size: (u32, u32),
    /// The same in cells.
    pub grid: (u16, u16),
    pub maximized: bool,
    pub fullscreen: bool,
    pub clipboard: Option<String>,
    pub session: SessionId,
    /// The daemon of that session, if it is not the one here.
    pub there: Option<Place>,
    /// The session here to come back to from there.
    pub home: Option<SessionId>,
}

impl State {
    /// None while the session shown has no number yet.
    pub fn new(
        options: &Options,
        shown: &Shown,
        size: (u32, u32),
        grid: (u16, u16),
        kept: Kept,
    ) -> Option<Self> {
        let session = shown.session?;
        let there = shown.target.place(Some(session), shown.host.clone());
        Some(Self {
            socket: options.socket.clone(),
            app_id: options.app_id.clone(),
            title: options.title.clone(),
            font_size: options.font_size,
            size,
            grid,
            maximized: kept.maximized,
            fullscreen: kept.fullscreen,
            clipboard: kept.clipboard,
            session,
            there: there.ok()?,
            home: shown.home(),
        })
    }

    fn encode(&self) -> Result<Vec<u8>> {
        let mut bytes = FORM.to_be_bytes().to_vec();
        bytes.extend(postcard::to_stdvec(self)?);
        Ok(bytes)
    }

    fn decode(bytes: &[u8]) -> Result<Self> {
        let (form, rest) = bytes
            .split_at_checked(4)
            .context("the state is cut short")?;
        let form = u32::from_be_bytes(form.try_into()?);
        ensure!(
            form == FORM,
            "the old window has form {form}, this owlterm reads form {FORM}"
        );
        postcard::from_bytes(rest).context("reading what the old window shows")
    }
}

/// Whether another owlterm is installed than the one this process runs.
pub fn is_outdated() -> Result<bool> {
    // Tried on Linux only.
    if !cfg!(target_os = "linux") {
        return Ok(false);
    }
    daemon::binary()?.is_new()
}

/// Has the installed owlterm go on for the window that `state` describes.
/// What comes of it goes to `ui`.
pub fn start(state: State, ui: UiSender) {
    std::thread::spawn(move || {
        let done = succeed(&state).map_err(|e| format!("{e:#}"));
        ui.send(NetEvent::Succeeded(done));
    });
}

fn succeed(state: &State) -> Result<()> {
    let binary = daemon::binary()?;
    let (ours, theirs) = sockets()?;
    let mut command = Command::new(binary.program());
    command
        .arg0("owlterm")
        .args(["ui", "--take-over"])
        .stdin(Stdio::from(OwnedFd::from(theirs)));
    let mut child = command.spawn().context("starting the new owlterm")?;
    // It holds the other end, which must close with the child.
    drop(command);
    let done = hand_on(ours, &state.encode()?);
    if done.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    done
}

/// The socket between the two processes: the old one's end, then the new
/// one's. The old one's patience is set while both ends are open: macOS
/// refuses it once the other is closed, as by a process that ended at once.
fn sockets() -> Result<(UnixStream, UnixStream)> {
    let (ours, theirs) = UnixStream::pair()?;
    ours.set_write_timeout(Some(PATIENCE))?;
    ours.set_read_timeout(Some(PATIENCE))?;
    Ok((ours, theirs))
}

/// Sends `state` and waits until the new window shows it.
fn hand_on(mut new: UnixStream, state: &[u8]) -> Result<()> {
    // One that ended already has maybe said why.
    let _ = new
        .write_all(state)
        .and_then(|()| new.shutdown(std::net::Shutdown::Write));
    let mut answer = [0];
    match new.read(&mut answer) {
        Ok(1) if answer[0] == SHOWS => Ok(()),
        Ok(1) if answer[0] == FAILS => {
            let mut why = String::new();
            let _ = new.take(1000).read_to_string(&mut why);
            bail!("{why}")
        }
        Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock) => {
            bail!(
                "the new one showed nothing within {} seconds",
                PATIENCE.as_secs()
            )
        }
        _ => bail!("the new one did not start"),
    }
}

/// The old window, as the process that goes on for it knows it.
pub struct Old(UnixStream);

impl Old {
    pub fn try_clone(&self) -> Result<Self> {
        Ok(Self(self.0.try_clone()?))
    }

    /// Lets it go: this window shows its session.
    pub fn shows(mut self) {
        let _ = self.0.write_all(&[SHOWS]);
    }

    /// Says why this window does not come. Not heard once `shows` was said.
    pub fn fails(mut self, why: &anyhow::Error) {
        let _ = self.0.write_all(&[FAILS]);
        let _ = write!(self.0, "{why:#}");
    }
}

/// What a process started by `start` was given.
pub struct Taken {
    pub state: State,
    pub old: Old,
}

impl Taken {
    /// Reads it from stdin, which is empty from then on.
    pub fn read() -> Result<Self> {
        let old = UnixStream::from(std::io::stdin().as_fd().try_clone_to_owned()?);
        let null = std::fs::File::open("/dev/null")?;
        // SAFETY: replaces our own stdin with an open file.
        if unsafe { libc::dup2(std::os::fd::AsRawFd::as_raw_fd(&null), 0) } < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        old.set_read_timeout(Some(PATIENCE))
            .context("--take-over is for owlterm itself")?;
        let mut bytes = Vec::new();
        let read = (&old).take(MAX_STATE).read_to_end(&mut bytes);
        let old = Old(old);
        match read.map_err(Into::into).and_then(|_| State::decode(&bytes)) {
            Ok(state) => Ok(Self { state, old }),
            Err(e) => {
                old.fails(&e);
                Err(e)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> State {
        State {
            socket: "/run/owlterm.sock".into(),
            app_id: "app".into(),
            title: Some("fixed".into()),
            font_size: Some(18.5),
            size: (1000, 700),
            grid: (120, 40),
            maximized: false,
            fullscreen: true,
            clipboard: Some("copied".into()),
            session: 4,
            there: Some(Place {
                addr: "192.0.2.10:7271".parse().unwrap(),
                cert: "/cert".into(),
                token: Some("token".into()),
                token_file: "/token".into(),
                session: Some(4),
                host: Some("server".into()),
            }),
            home: Some(3),
        }
    }

    #[test]
    fn a_state_comes_back_as_it_was_and_another_form_is_refused() {
        let mut bytes = state().encode().unwrap();
        assert!(State::decode(&bytes).unwrap() == state());
        bytes[3] += 1;
        let e = State::decode(&bytes).err().expect("another form");
        assert!(format!("{e}").contains("form 2"), "{e}");
        assert!(State::decode(&[0]).is_err());
    }

    #[test]
    fn the_old_window_goes_only_when_told_that_the_new_one_shows() {
        let answered = |answer: &dyn Fn(Old)| {
            let (ours, theirs) = sockets().unwrap();
            answer(Old(theirs));
            hand_on(ours, b"state").map_err(|e| format!("{e:#}"))
        };
        assert_eq!(answered(&Old::shows), Ok(()));
        let fails = answered(&|old| old.fails(&anyhow::anyhow!("no font")));
        assert_eq!(fails, Err("no font".to_owned()));
        let gone = answered(&drop);
        assert_eq!(gone, Err("the new one did not start".to_owned()));
    }
}
