//! The window's connection to its daemon, on a thread of its own: what
//! the daemon says goes to the window, what the window says goes out,
//! and when the daemon replaces itself the window finds it again and
//! asks for the session it showed.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::sync::{mpsc, oneshot};

use crate::client;
use crate::proto::{self, ClientMsg, ServerMsg, SessionId, TermConfig};
use crate::transport::{BoxWrite, Conn, Target};

/// Sends `NetEvent`s from the network thread to the UI thread and wakes its
/// event loop.
#[derive(Clone)]
pub struct UiSender {
    tx: mpsc::UnboundedSender<NetEvent>,
    wake: Arc<dyn Fn() + Send + Sync>,
}

impl UiSender {
    pub fn new(
        tx: mpsc::UnboundedSender<NetEvent>,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        Self {
            tx,
            wake: Arc::new(wake),
        }
    }

    pub fn send(&self, event: NetEvent) -> bool {
        if self.tx.send(event).is_err() {
            return false;
        }
        (self.wake)();
        true
    }
}

pub enum NetEvent {
    Msg(ServerMsg),
    /// Something to tell in the banner.
    Notice(String),
    /// The daemon replaced itself and this window asked for its session
    /// again: the answer is on its way.
    Rejoined,
    Closed(String),
}

/// The QUIC connection a window has now: its first, or the one to the
/// daemon that came out of the last reload. None over a Unix socket.
#[derive(Clone, Default)]
pub struct Current(Arc<Mutex<Option<(quinn::Endpoint, quinn::Connection)>>>);

impl Current {
    pub fn new(conn: &Conn) -> Self {
        let current = Self::default();
        current.is(conn);
        current
    }

    fn is(&self, conn: &Conn) {
        let mut current = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        *current = conn.quic.clone();
    }

    /// Closes it and waits a moment for the close to go out: a QUIC peer
    /// that just vanishes counts as there for quinn's idle timeout (30 s),
    /// and its session would not show as detached until then. A daemon
    /// that does not answer is not waited for.
    pub async fn close(&self) {
        let current = self.0.lock().unwrap_or_else(PoisonError::into_inner).take();
        let Some((endpoint, conn)) = current else {
            return;
        };
        conn.close(0u32.into(), b"window closed");
        let _ = tokio::time::timeout(Duration::from_millis(500), endpoint.wait_idle()).await;
    }
}

/// How often a daemon that reloads is looked for, and how long apart.
/// Its socket stays open the whole time, so the first try waits for it;
/// the others are for a start that failed.
const TRIES: u32 = 30;
const PAUSE: Duration = Duration::from_millis(100);
/// How long one try waits for the daemon's answer.
const PATIENCE: Duration = Duration::from_secs(10);

/// What the window has told its daemon that the next one must hear too.
#[derive(Default)]
struct Said {
    config: Option<TermConfig>,
    size: Option<(u16, u16)>,
}

impl Said {
    /// Keeps `msg` if it is of that kind, and says whether it is.
    fn note(&mut self, msg: &ClientMsg) -> bool {
        match msg {
            ClientMsg::Config(config) => self.config = Some(config.clone()),
            ClientMsg::Attach { cols, rows }
            | ClientMsg::Join { cols, rows, .. }
            | ClientMsg::Resize { cols, rows } => self.size = Some((*cols, *rows)),
            _ => return false,
        }
        true
    }
}

/// What the window wants sent, and what it has said so far.
struct Outbox {
    out: mpsc::UnboundedReceiver<ClientMsg>,
    said: Said,
    /// What the last connection failed on: it goes first on the next.
    unsent: Option<ClientMsg>,
}

/// Sends what the window says until told to stop or the connection
/// fails, and gives the outbox back for the next connection. None once
/// the window is gone.
async fn send(
    mut wr: BoxWrite,
    mut outbox: Outbox,
    notices: UiSender,
    mut stop: oneshot::Receiver<()>,
) -> Option<Outbox> {
    loop {
        let msg = match outbox.unsent.take() {
            Some(msg) => msg,
            None => tokio::select! {
                msg = outbox.out.recv() => msg?,
                _ = &mut stop => break,
            },
        };
        let noted = outbox.said.note(&msg);
        match proto::write_msg(&mut wr, &msg).await {
            Ok(()) => {}
            // Not sent, and said so: dropping it quietly, or ending
            // here, would leave a window that takes no more input.
            Err(e) if e.is::<proto::FrameTooLarge>() => {
                let what = match msg {
                    ClientMsg::Paste(_) => "Not pasted: the clipboard is too large",
                    _ => "Not sent: too large for the daemon",
                };
                let _ = notices.send(NetEvent::Notice(what.to_owned()));
            }
            Err(_) => {
                // The next daemon hears what was noted anyway.
                outbox.unsent = (!noted).then_some(msg);
                break;
            }
        }
    }
    Some(outbox)
}

/// Connects to the daemon that took over and asks it for `session`, as
/// this window showed it.
async fn rejoin(target: &Target, session: SessionId, said: &Said) -> anyhow::Result<Conn> {
    let mut failure = None;
    let (cols, rows) = said.size.unwrap_or((80, 24));
    let join = ClientMsg::Join {
        session,
        cols,
        rows,
    };
    // A connection that fails while it asks is one more try: over QUIC
    // the daemon that leaves may still have answered.
    let ask = async || {
        let mut conn = client::connect(target).await?;
        if let Some(config) = &said.config {
            proto::write_msg(&mut conn.wr, &ClientMsg::Config(config.clone())).await?;
        }
        proto::write_msg(&mut conn.wr, &join).await?;
        anyhow::Ok(conn)
    };
    for _ in 0..TRIES {
        match tokio::time::timeout(PATIENCE, ask()).await {
            Ok(Ok(conn)) => return Ok(conn),
            Ok(Err(e)) => failure = Some(e),
            Err(_) => failure = Some(anyhow::anyhow!("it does not answer")),
        }
        tokio::time::sleep(PAUSE).await;
    }
    Err(failure.unwrap_or_else(|| anyhow::anyhow!("not tried")))
}

pub async fn network(
    mut conn: Conn,
    target: Target,
    ui: UiSender,
    out: mpsc::UnboundedReceiver<ClientMsg>,
    current: Current,
) {
    let mut outbox = Outbox {
        out,
        said: Said::default(),
        unsent: None,
    };
    let mut session = None;
    loop {
        let (stop, stopped) = oneshot::channel();
        let sender = tokio::spawn(send(conn.wr, outbox, ui.clone(), stopped));
        let mut reloading = false;
        let reason = loop {
            match proto::read_msg::<_, ServerMsg>(&mut conn.rd).await {
                Ok(Some(ServerMsg::Session(id))) => session = Some(id),
                Ok(Some(ServerMsg::Reloading)) => reloading = true,
                Ok(Some(msg)) => {
                    if !ui.send(NetEvent::Msg(msg)) {
                        return;
                    }
                }
                Ok(None) => break "daemon closed the connection".to_owned(),
                Err(e) => break format!("connection lost: {e:#}"),
            }
        };
        // Only a daemon that said so comes back, and only a session it
        // named can be asked for.
        let Some(session) = session.filter(|_| reloading) else {
            let _ = ui.send(NetEvent::Closed(reason));
            return;
        };
        let _ = stop.send(());
        let Ok(Some(back)) = sender.await else { return };
        outbox = back;
        // Heard: the daemon waits for this before it goes.
        if let Some((_, old)) = &conn.quic {
            old.close(0u32.into(), b"reloading");
        }
        // Keeps the QUIC endpoint of the old connection until the new
        // one stands.
        conn = match rejoin(&target, session, &outbox.said).await {
            Ok(conn) => conn,
            Err(e) => {
                let reason = format!("the daemon did not come back from its reload: {e:#}");
                let _ = ui.send(NetEvent::Closed(reason));
                return;
            }
        };
        current.is(&conn);
        if !ui.send(NetEvent::Rejoined) {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::{Bootstrap, Request};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{UnixListener, UnixStream};

    /// The daemon's side of a window's opening.
    async fn welcome(listener: &UnixListener) -> UnixStream {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut opening = [0; 17];
        stream.read_exact(&mut opening).await.unwrap();
        assert_eq!(opening[16], Request::Session as u8);
        let hello = proto::read_msg::<_, ClientMsg>(&mut stream).await.unwrap();
        assert!(matches!(hello, Some(ClientMsg::Hello { .. })));
        stream.write_all(&Bootstrap::OURS.encode()).await.unwrap();
        proto::write_msg(&mut stream, &ServerMsg::Welcome)
            .await
            .unwrap();
        stream
    }

    /// Ends the daemon's side for good. Dropped alone it lives on for a
    /// moment in any child another test is just starting.
    fn close(daemon: UnixStream) {
        let daemon = daemon.into_std().unwrap();
        daemon.shutdown(std::net::Shutdown::Both).unwrap();
    }

    fn bytes(msg: &ClientMsg) -> Vec<u8> {
        postcard::to_stdvec(msg).unwrap()
    }

    /// The next message of the window, as it is on the wire.
    async fn said(stream: &mut UnixStream) -> Vec<u8> {
        let msg = proto::read_msg::<_, ClientMsg>(stream);
        let msg = tokio::time::timeout(Duration::from_secs(5), msg).await;
        bytes(&msg.expect("in time").unwrap().expect("a message"))
    }

    async fn heard(events: &mut mpsc::UnboundedReceiver<NetEvent>) -> NetEvent {
        tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .expect("the window heard nothing")
            .expect("channel closed")
    }

    /// A window's connection to a daemon of this test.
    struct Window {
        listener: UnixListener,
        daemon: UnixStream,
        events: mpsc::UnboundedReceiver<NetEvent>,
        say: mpsc::UnboundedSender<ClientMsg>,
        dir: std::path::PathBuf,
    }

    async fn window(name: &str) -> Window {
        let dir = std::env::temp_dir().join(format!("owlterm-net-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("s");
        let listener = UnixListener::bind(&socket).unwrap();
        let target = Target::Unix(socket);
        let (conn, daemon) = tokio::join!(client::connect(&target), welcome(&listener));
        let (tx, events) = mpsc::unbounded_channel();
        let ui = UiSender::new(tx, || {});
        let (say, out) = mpsc::unbounded_channel();
        tokio::spawn(network(conn.unwrap(), target, ui, out, Current::default()));
        Window {
            listener,
            daemon,
            events,
            say,
            dir,
        }
    }

    #[tokio::test]
    async fn a_window_finds_its_daemon_again_after_a_reload() {
        let mut w = window("again").await;
        let config = TermConfig {
            scrollback: Some(4321),
            ..TermConfig::default()
        };
        w.say.send(ClientMsg::Config(config.clone())).unwrap();
        w.say
            .send(ClientMsg::Attach { cols: 80, rows: 24 })
            .unwrap();
        let resize = ClientMsg::Resize {
            cols: 132,
            rows: 43,
        };
        w.say.send(resize).unwrap();
        for _ in 0..3 {
            said(&mut w.daemon).await;
        }
        for msg in [ServerMsg::Session(7), ServerMsg::Pong, ServerMsg::Reloading] {
            proto::write_msg(&mut w.daemon, &msg).await.unwrap();
        }
        close(w.daemon);
        // What the window is not shown: its session and the reload.
        assert!(matches!(
            heard(&mut w.events).await,
            NetEvent::Msg(ServerMsg::Pong)
        ));
        // Typed while the daemon is away.
        w.say.send(ClientMsg::Paste("typed".into())).unwrap();

        let mut daemon = welcome(&w.listener).await;
        // First what makes this connection the window it was, with the
        // size it has now; then what was typed.
        assert_eq!(said(&mut daemon).await, bytes(&ClientMsg::Config(config)));
        let join = ClientMsg::Join {
            session: 7,
            cols: 132,
            rows: 43,
        };
        assert_eq!(said(&mut daemon).await, bytes(&join));
        let typed = ClientMsg::Paste("typed".into());
        assert_eq!(said(&mut daemon).await, bytes(&typed));
        assert!(matches!(heard(&mut w.events).await, NetEvent::Rejoined));
        // And it goes on as before.
        proto::write_msg(&mut daemon, &ServerMsg::Pong)
            .await
            .unwrap();
        assert!(matches!(
            heard(&mut w.events).await,
            NetEvent::Msg(ServerMsg::Pong)
        ));
        std::fs::remove_dir_all(w.dir).unwrap();
    }

    #[tokio::test]
    async fn what_a_closed_connection_did_not_take_goes_to_the_next() {
        let (say, out) = mpsc::unbounded_channel();
        let (tx, _events) = mpsc::unbounded_channel();
        let ui = UiSender::new(tx, || {});
        let outbox = Outbox {
            out,
            said: Said::default(),
            unsent: None,
        };
        let paste = |text: &str| ClientMsg::Paste(text.into());
        // The daemon has closed, and the window does not know yet.
        let (gone, daemon) = UnixStream::pair().unwrap();
        close(daemon);
        say.send(paste("typed")).unwrap();
        let (_stop, stopped) = oneshot::channel();
        let outbox = send(Box::new(gone), outbox, ui.clone(), stopped).await;

        let (next, mut daemon) = UnixStream::pair().unwrap();
        say.send(paste("later")).unwrap();
        let (_stop, stopped) = oneshot::channel();
        tokio::spawn(send(Box::new(next), outbox.unwrap(), ui, stopped));
        assert_eq!(said(&mut daemon).await, bytes(&paste("typed")));
        assert_eq!(said(&mut daemon).await, bytes(&paste("later")));
    }

    #[tokio::test]
    async fn a_daemon_that_just_ends_closes_the_window() {
        let mut w = window("ends").await;
        proto::write_msg(&mut w.daemon, &ServerMsg::Session(7))
            .await
            .unwrap();
        close(w.daemon);
        let NetEvent::Closed(reason) = heard(&mut w.events).await else {
            panic!("not closed");
        };
        assert_eq!(reason, "daemon closed the connection");
        std::fs::remove_dir_all(w.dir).unwrap();
    }

    #[tokio::test]
    async fn a_daemon_that_does_not_come_back_closes_the_window() {
        let mut w = window("gone").await;
        for msg in [ServerMsg::Session(7), ServerMsg::Reloading] {
            proto::write_msg(&mut w.daemon, &msg).await.unwrap();
        }
        close(w.daemon);
        drop(w.listener);
        let closed = async {
            loop {
                if let NetEvent::Closed(reason) = heard(&mut w.events).await {
                    return reason;
                }
            }
        };
        let reason = tokio::time::timeout(Duration::from_secs(20), closed).await;
        let reason = reason.expect("in time");
        assert!(reason.contains("did not come back"), "{reason}");
        std::fs::remove_dir_all(w.dir).unwrap();
    }
}
