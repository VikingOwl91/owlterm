//! Client side shared by `ctl` and the UI: connect, handshake, start a daemon.

use std::os::fd::AsRawFd;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::io::AsyncReadExt;

use crate::proto::{self, ClientMsg, ServerMsg};
use crate::ready;
use crate::transport::{self, Conn, Paths, Target};

/// Connects and completes the Hello/Welcome handshake.
pub async fn connect(target: &Target) -> Result<Conn> {
    let mut conn = transport::connect(target).await?;
    let hello = ClientMsg::Hello {
        version: proto::VERSION,
        token: conn.token.clone(),
    };
    proto::write_msg(&mut conn.wr, &hello).await?;
    match proto::read_msg::<_, ServerMsg>(&mut conn.rd).await? {
        Some(ServerMsg::Welcome { .. }) => Ok(conn),
        // The daemon outlives upgrades of the binary that started it.
        Some(ServerMsg::Error(e)) if e.starts_with("protocol ") => {
            bail!("daemon refused: {e}; restart it with `owlterm daemon stop`")
        }
        Some(ServerMsg::Error(e)) => bail!("daemon refused: {e}"),
        Some(other) => bail!("unexpected handshake reply: {other:?}"),
        None => bail!("daemon closed the connection during the handshake"),
    }
}

/// Starts `owlterm daemon run` detached from this process and waits until
/// its socket accepts connections. Output goes to
/// `$XDG_STATE_HOME/owlterm/daemon.log`.
pub async fn spawn_daemon(
    paths: &Paths,
    socket: Option<&Path>,
    flags: &[std::ffi::OsString],
) -> Result<()> {
    let target = Target::Unix(paths.socket.clone());
    if transport::connect(&target).await.is_ok() {
        return Ok(());
    }
    let state = std::env::var_os("XDG_STATE_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| Path::new(&h).join(".local/state")))
        .context("neither XDG_STATE_HOME nor HOME is set")?
        .join("owlterm");
    std::fs::create_dir_all(&state)?;
    let log_path = state.join("daemon.log");
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)?;

    let mut cmd = std::process::Command::new(std::env::current_exe()?);
    if let Some(socket) = socket {
        cmd.arg("--socket").arg(socket);
    }
    cmd.args(["daemon", "run"]).args(flags);
    cmd.stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);

    let (ready_rd, ready_wr) = ready::pipe()?;
    let wr_fd = ready_wr.as_raw_fd();
    cmd.env(ready::ENV, ready::CHILD_FD.to_string());
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: only async-signal-safe calls (setsid, dup2, fcntl).
        unsafe {
            cmd.pre_exec(move || {
                libc::setsid();
                // dup2 clears close-on-exec on the target; if the fd already
                // sits at CHILD_FD, clear it by hand.
                let rc = if wr_fd == ready::CHILD_FD {
                    libc::fcntl(wr_fd, libc::F_SETFD, 0)
                } else {
                    libc::dup2(wr_fd, ready::CHILD_FD)
                };
                if rc < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    let mut child = cmd.spawn().context("spawning the daemon")?;
    // Only the daemon holds the write end now, so its exit means EOF here.
    drop(ready_wr);

    // Non-blocking, so the timeout really ends the wait.
    let mut ready_rd = tokio::net::unix::pipe::Receiver::from_owned_fd(ready_rd)?;
    let mut byte = [0u8; 1];
    match tokio::time::timeout(READY_TIMEOUT, ready_rd.read(&mut byte)).await {
        Ok(Ok(1)) => Ok(()),
        Ok(Ok(_)) => {
            let status = child.wait()?;
            bail!("daemon exited with {status}, see {}", log_path.display())
        }
        Ok(Err(e)) => Err(e).context("waiting for the daemon"),
        Err(_) => bail!(
            "daemon did not come up within {}s, see {}",
            READY_TIMEOUT.as_secs(),
            log_path.display()
        ),
    }
}

const READY_TIMEOUT: Duration = Duration::from_secs(5);
