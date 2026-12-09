//! Client side shared by `ctl` and the UI: connect, handshake, start a daemon.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::proto::{self, ClientMsg, ServerMsg};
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
        Some(ServerMsg::Error(e)) => bail!("daemon refused: {e}"),
        Some(other) => bail!("unexpected handshake reply: {other:?}"),
        None => bail!("daemon closed the connection during the handshake"),
    }
}

/// Starts `owlterm daemon run` detached from this process and waits until
/// its socket accepts connections. Output goes to
/// `$XDG_STATE_HOME/owlterm/daemon.log`.
pub async fn spawn_daemon(paths: &Paths, socket: Option<&Path>, flags: &[String]) -> Result<()> {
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
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: setsid is async-signal-safe.
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
    }
    let mut child = cmd.spawn().context("spawning the daemon")?;

    for _ in 0..100 {
        if transport::connect(&target).await.is_ok() {
            return Ok(());
        }
        if let Some(status) = child.try_wait()? {
            bail!("daemon exited with {status}, see {}", log_path.display());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    bail!(
        "daemon did not come up within 5s, see {}",
        log_path.display()
    )
}
