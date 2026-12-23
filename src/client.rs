//! Client side shared by `ctl` and the UI: connect, handshake, start a daemon.

use std::os::fd::AsRawFd;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::proto::{self, Bootstrap, ClientMsg, Request, ServerMsg, SessionInfo, Status};
use crate::ready;
use crate::transport::{self, Conn, Paths, Target};

/// The daemon answered, and does not take this client: asking again gets
/// the same answer.
#[derive(Debug)]
pub struct Refused(String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

/// Connects and opens a session: the bootstrap header, the request and
/// Hello go out in one write, the daemon's header and Welcome come back.
pub async fn connect(target: &Target) -> Result<Conn> {
    let mut conn = transport::connect(target).await?;
    let peer = hail(&mut conn).await?;
    if Bootstrap::OURS.agree(&peer).is_none() {
        return Err(Refused(mismatch(target, &peer)).into());
    }
    welcome(&mut conn, &peer).await?;
    Ok(conn)
}

/// The first half of `connect`: says everything at once and returns the
/// daemon's header.
pub async fn hail(conn: &mut Conn) -> Result<Bootstrap> {
    let mut opening = Bootstrap::OURS.encode().to_vec();
    opening.push(Request::Session as u8);
    conn.wr.write_all(&opening).await?;
    let hello = ClientMsg::Hello {
        token: conn.token.clone(),
    };
    proto::write_msg(&mut conn.wr, &hello).await?;
    Bootstrap::read(&mut conn.rd).await
}

/// The second half: whether the daemon, which speaks a protocol of ours,
/// takes the token.
pub async fn welcome(conn: &mut Conn, peer: &Bootstrap) -> Result<()> {
    conn.agreed = Bootstrap::OURS.agree(peer);
    match proto::read_msg::<_, ServerMsg>(&mut conn.rd).await? {
        Some(ServerMsg::Welcome) => Ok(()),
        Some(ServerMsg::Error(e)) => Err(Refused(format!("daemon refused: {e}")).into()),
        Some(other) => bail!("unexpected handshake reply: {other:?}"),
        None => bail!("daemon closed the connection during the handshake"),
    }
}

/// The daemon's sessions, asked on a connection that has not attached.
pub async fn sessions(conn: &mut Conn) -> Result<Vec<SessionInfo>> {
    let version = conn.agreed.map_or(0, |a| a.version);
    if version < proto::SESSIONS {
        bail!(
            "the daemon speaks protocol {version}, from before sessions; \
             `owlterm daemon stop` ends it and its shells, the next window starts a current one"
        );
    }
    proto::write_msg(&mut conn.wr, &ClientMsg::Sessions).await?;
    match proto::read_msg::<_, ServerMsg>(&mut conn.rd).await? {
        Some(ServerMsg::Sessions(sessions)) => Ok(sessions),
        Some(ServerMsg::Error(e)) => bail!("daemon: {e}"),
        Some(other) => bail!("unexpected reply: {other:?}"),
        None => bail!("daemon closed the connection"),
    }
}

/// What runs in the daemon's sessions, or None from one that is too old to
/// say.
pub async fn details(conn: &mut Conn) -> Result<Option<Vec<proto::SessionDetail>>> {
    if conn.agreed.is_none_or(|a| a.caps & proto::CAP_END == 0) {
        return Ok(None);
    }
    proto::write_msg(&mut conn.wr, &ClientMsg::Details).await?;
    match proto::read_msg::<_, ServerMsg>(&mut conn.rd).await? {
        Some(ServerMsg::Details(details)) => Ok(Some(details)),
        Some(ServerMsg::Error(e)) => bail!("daemon: {e}"),
        Some(other) => bail!("unexpected reply: {other:?}"),
        None => bail!("daemon closed the connection"),
    }
}

/// `owlterm attach` typed in an owlterm pane: switches the window showing
/// it to `wanted` (or the session detached last). Returns the session now
/// shown, or None when not typed in a pane of the daemon on `conn` (or
/// that daemon cannot switch), so the attach needs a window of its own.
#[cfg_attr(not(feature = "ui"), allow(dead_code))]
pub async fn switch_here(
    conn: &mut Conn,
    wanted: Option<proto::SessionId>,
) -> Result<Option<proto::SessionId>> {
    let pane = std::env::var("OWLTERM_PANE")
        .ok()
        .and_then(|p| p.parse::<proto::PaneId>().ok());
    let (Some(pane), Ok(instance)) = (pane, std::env::var("OWLTERM_DAEMON")) else {
        return Ok(None);
    };
    if conn.agreed.is_none_or(|a| a.version < proto::SWITCH) {
        return Ok(None);
    }
    // SAFETY: getpgrp cannot fail.
    let pgid = unsafe { libc::getpgrp() } as u32;
    let msg = ClientMsg::Switch {
        instance,
        pane,
        session: wanted,
        pgid,
        pid: std::process::id(),
    };
    proto::write_msg(&mut conn.wr, &msg).await?;
    match proto::read_msg::<_, ServerMsg>(&mut conn.rd).await? {
        Some(ServerMsg::Switched(session)) => Ok(session),
        Some(ServerMsg::Error(e)) => bail!("{e}"),
        Some(other) => bail!("unexpected reply: {other:?}"),
        None => bail!("daemon closed the connection"),
    }
}

/// `owlterm --quic` typed in an owlterm pane: has the window it was typed
/// in show `place`, a daemon that answered just now, until that is over.
/// False when the caller needs a window of its own; if that is only for
/// something being too old, says so.
#[cfg_attr(not(feature = "ui"), allow(dead_code))]
pub async fn visit_here(socket: &Path, place: proto::Place) -> Result<bool> {
    let pane = std::env::var("OWLTERM_PANE")
        .ok()
        .and_then(|p| p.parse::<proto::PaneId>().ok());
    let (Some(pane), Ok(instance)) = (pane, std::env::var("OWLTERM_DAEMON")) else {
        return Ok(false);
    };
    // The pane may be of a daemon on another socket.
    let Ok(mut conn) = connect(&Target::Unix(socket.to_path_buf())).await else {
        return Ok(false);
    };
    if conn.agreed.is_none_or(|a| a.caps & proto::CAP_VISIT == 0) {
        eprintln!(
            "owlterm: opening a new window, as the daemon here is an older owlterm; \
             after `owlterm daemon reload`, windows opened from then on can show it themselves"
        );
        return Ok(false);
    }
    // SAFETY: getpgrp cannot fail.
    let pgid = unsafe { libc::getpgrp() } as u32;
    let msg = ClientMsg::Visit {
        instance,
        pane,
        pgid,
        place,
    };
    proto::write_msg(&mut conn.wr, &msg).await?;
    match proto::read_msg::<_, ServerMsg>(&mut conn.rd).await? {
        Some(ServerMsg::Visiting(proto::Visiting::Here)) => Ok(true),
        Some(ServerMsg::Visiting(proto::Visiting::NoWindow)) => Ok(false),
        Some(ServerMsg::Visiting(proto::Visiting::OldWindow)) => {
            // It was typed in just now, so its session is the active one.
            let sessions = sessions(&mut conn).await.unwrap_or_default();
            let session = sessions.iter().find(|s| s.active).map(|s| s.id);
            eprintln!("{}", old_window(session));
            Ok(false)
        }
        Some(ServerMsg::Error(e)) => bail!("{e}"),
        Some(other) => bail!("unexpected reply: {other:?}"),
        None => bail!("daemon closed the connection"),
    }
}

/// What to do about a window whose process is too old to show another
/// daemon. It holds `session`, which nothing else can attach to it: that
/// takes a window of the new owlterm.
fn old_window(session: Option<proto::SessionId>) -> String {
    let (id, hint) = match session {
        Some(id) => (id.to_string(), ""),
        None => ("ID".to_owned(), "\n\n`owlterm ctl sessions` lists the IDs."),
    };
    format!(
        "owlterm: opening a new window, as this one still runs an older owlterm. \
         To bring its session to the new one, open another owlterm window, close this \
         one, and type there:\n\n  owlterm attach {id}{hint}\n"
    )
}

/// Why this owlterm and a daemon cannot talk, and what to update.
fn mismatch(target: &Target, peer: &Bootstrap) -> String {
    let ours = Bootstrap::OURS;
    let (place, older) = match target {
        Target::Unix(path) => (path.display().to_string(), peer.max < ours.min),
        Target::Quic { addr, .. } => (addr.to_string(), peer.max < ours.min),
    };
    let advice = match (target, older) {
        (Target::Quic { addr, .. }, true) => {
            format!(
                "update owlterm on {}; its sessions keep running meanwhile",
                addr.ip()
            )
        }
        (Target::Quic { .. }, false) => "update owlterm here".to_owned(),
        (Target::Unix(_), true) => {
            "it keeps its panes; a default socket would start a current daemon beside it".to_owned()
        }
        (Target::Unix(_), false) => "update this owlterm".to_owned(),
    };
    format!(
        "protocol mismatch: this owlterm speaks {}, the daemon at {place} speaks {}; {advice}",
        ours.range(),
        peer.range()
    )
}

/// Sends a control request to the daemon on a local socket and reads its
/// header and status.
pub async fn control(socket: &Path, request: Request) -> Result<(Bootstrap, Status)> {
    let mut conn = transport::connect(&Target::Unix(socket.to_path_buf())).await?;
    let mut opening = Bootstrap::OURS.encode().to_vec();
    opening.push(request as u8);
    conn.wr.write_all(&opening).await?;
    let peer = Bootstrap::read(&mut conn.rd).await?;
    let status = Status::read(&mut conn.rd).await?;
    Ok((peer, status))
}

/// What a reload left: the daemon as it answers afterwards.
pub struct Reloaded {
    pub pid: i32,
    pub panes: u32,
    pub protocol: u16,
}

fn peer_pid(stream: &tokio::net::UnixStream) -> Option<i32> {
    if let Some(pid) = stream.peer_cred().ok().and_then(|c| c.pid()) {
        return Some(pid);
    }
    #[cfg(target_os = "macos")]
    {
        let mut pid: libc::pid_t = 0;
        let mut len = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
        // SAFETY: pid is writable for len bytes.
        let rc = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_LOCAL,
                libc::LOCAL_PEERPID,
                std::ptr::from_mut(&mut pid).cast(),
                &mut len,
            )
        };
        if rc == 0 && len == std::mem::size_of::<libc::pid_t>() as libc::socklen_t && pid > 0 {
            return Some(pid);
        }
    }
    None
}

/// The pid of the daemon listening on `socket`.
async fn daemon_pid(socket: &Path) -> Result<i32> {
    let stream = tokio::net::UnixStream::connect(socket)
        .await
        .with_context(|| format!("no daemon on {}", socket.display()))?;
    peer_pid(&stream).context("the daemon's pid is not known")
}

/// Has the daemon on `socket` replace itself with the installed owlterm,
/// and looks at what answers afterwards: the same process with the same
/// panes, or it says what is different.
pub async fn reload(socket: &Path, force: bool) -> Result<Reloaded> {
    let before_pid = daemon_pid(socket).await?;
    let (_, before) = control(socket, Request::Status).await?;
    let mut conn = transport::connect(&Target::Unix(socket.to_path_buf())).await?;
    let mut opening = Bootstrap::OURS.encode().to_vec();
    opening.extend([Request::Reload as u8, u8::from(force)]);
    conn.wr.write_all(&opening).await?;
    let peer = Bootstrap::read(&mut conn.rd).await?;
    if peer.max < proto::RELOAD {
        bail!(
            "the daemon speaks protocol {}, from before reload: only `owlterm daemon stop` \
             and a new start replace it, which ends its shells",
            peer.range()
        );
    }
    match proto::ReloadReply::read(&mut conn.rd).await? {
        Some(reply) if reply.going => {}
        Some(refusal) => bail!("not reloaded: {}", refusal.note),
        None => bail!("the daemon closed the connection without an answer"),
    }
    // It is on its way: the connection closes with the old image, or the
    // daemon says why it is still the old one.
    if let Some(failure) = proto::ReloadReply::read(&mut conn.rd).await? {
        bail!("not reloaded: {}", failure.note);
    }
    // The listening socket was never closed, so this waits for the new
    // image instead of failing.
    let (peer, status) =
        tokio::time::timeout(Duration::from_secs(30), control(socket, Request::Status))
            .await
            .map_err(|_| anyhow::anyhow!("the new daemon does not answer"))?
            .context("the new daemon did not come up: its shells are lost")?;
    let pid = daemon_pid(socket).await?;
    if pid != before_pid {
        bail!("another daemon answers now: pid {pid}, not {before_pid}");
    }
    if status.panes != before.panes {
        eprintln!(
            "owlterm: the daemon had {} panes and has {} now",
            before.panes, status.panes
        );
    }
    Ok(Reloaded {
        pid,
        panes: status.panes,
        protocol: peer.max,
    })
}

pub struct Started {
    /// Not so if one was running, which knows nothing of the flags given.
    pub new: bool,
    /// About older daemons that still run panes elsewhere.
    pub notices: Vec<String>,
}

/// Starts a daemon on the local socket unless one answers, and replaces
/// one older than this build if it has neither panes nor windows: there
/// is nothing to lose, and the new one speaks the newest protocol.
pub async fn start_daemon(
    paths: &Paths,
    socket: Option<&Path>,
    flags: &[std::ffi::OsString],
) -> Result<Started> {
    let mut new = spawn_daemon(paths, socket, flags).await?;
    if let Ok((peer, status)) = control(&paths.socket, Request::Status).await
        && peer.max < proto::PROTOCOL
        && status.is_idle()
    {
        retire(&paths.socket).await;
        new = spawn_daemon(paths, socket, flags).await?;
    }
    let default = transport::runtime_dir().join(transport::socket_name());
    let notices = if paths.socket == default {
        older_daemons(&transport::runtime_dir()).await
    } else {
        Vec::new()
    };
    Ok(Started { new, notices })
}

/// Asks an idle daemon to exit and waits until its socket is gone.
async fn retire(socket: &Path) -> bool {
    match control(socket, Request::ShutdownIfIdle).await {
        Ok((_, status)) if status.is_idle() => {}
        _ => return false,
    }
    for _ in 0..100 {
        if tokio::net::UnixStream::connect(socket).await.is_err() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    false
}

/// Daemons of older protocol epochs in `dir`: idle ones are ended, busy
/// ones are reported, as their panes are not in this daemon.
async fn older_daemons(dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut notices = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let epoch = match name.as_str() {
            // Before the protocol handshake.
            "owlterm.sock" => Some(0),
            _ => name
                .strip_prefix("owlterm-p")
                .and_then(|n| n.strip_suffix(".sock"))
                .and_then(|n| n.parse::<u16>().ok()),
        };
        let Some(epoch) = epoch.filter(|&e| e < proto::MIN_PROTOCOL) else {
            continue;
        };
        let socket = entry.path();
        let Ok(stream) = tokio::net::UnixStream::connect(&socket).await else {
            continue;
        };
        let pid = peer_pid(&stream).map_or_else(|| "?".to_owned(), |p| p.to_string());
        drop(stream);
        if epoch == 0 {
            notices.push(format!(
                "older daemon, pid {pid}, from before protocol {}: its panes are not in this window",
                proto::MIN_PROTOCOL
            ));
            continue;
        }
        match control(&socket, Request::Status).await {
            Ok((_, status)) if status.is_idle() => {
                retire(&socket).await;
            }
            Ok((peer, status)) => notices.push(format!(
                "older daemon, pid {pid}, protocol {}: {} pane{} not in this window",
                peer.range(),
                status.panes,
                if status.panes == 1 { "" } else { "s" }
            )),
            Err(_) => {}
        }
    }
    notices
}

/// Starts `owlterm daemon run` detached from this process and waits until
/// its socket accepts connections. Output goes to
/// `$XDG_STATE_HOME/owlterm/daemon.log`. Returns whether it is a new one:
/// a daemon that answers already is left as it is.
pub async fn spawn_daemon(
    paths: &Paths,
    socket: Option<&Path>,
    flags: &[std::ffi::OsString],
) -> Result<bool> {
    let target = Target::Unix(paths.socket.clone());
    if transport::connect(&target).await.is_ok() {
        return Ok(false);
    }
    // The daemon does this too, but its reasons end up in the log.
    paths.ensure_dir()?;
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
        Ok(Ok(1)) => Ok(true),
        Ok(Ok(_)) => {
            let status = child.wait()?;
            // Another daemon started on the socket at the same moment and
            // this one made way: that one serves here too.
            if transport::connect(&target).await.is_ok() {
                return Ok(false);
            }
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
