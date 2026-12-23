//! The window's connection to its daemon, on a thread of its own: what
//! the daemon says goes to the window, what the window says goes out,
//! and when the daemon replaces itself the window finds it again and
//! asks for the session it showed. Over QUIC the connection also follows
//! this machine to another network, and one that is lost is replaced in
//! the same way. A window here can visit a daemon elsewhere and come back.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::sync::{Notify, mpsc, oneshot, watch};

use crate::client;
use crate::proto::{self, ClientMsg, KeyAction, Place, ServerMsg, SessionId, TermConfig};
use crate::transport::{self, BoxWrite, Conn, Target};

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
    /// The daemon does not answer (true), or does again. The connection
    /// still stands, and what is typed goes out once it can.
    Silent(bool),
    /// The connection is lost, and the daemon is looked for.
    Lost,
    /// This window asked for its session again, after the daemon replaced
    /// itself or the connection was lost: the answer is on its way.
    Rejoined,
    /// A daemon this window is connected to has replaced itself, and the
    /// connection to it stands again.
    Reloaded,
    /// What became of the process that was to go on for this window: it
    /// shows the session, or why it does not.
    Succeeded(Result<(), String>),
    /// The window shows another daemon from now on: one elsewhere that it
    /// visits, on `host` if that is another machine, or its own again.
    Moved {
        visiting: bool,
        host: Option<String>,
    },
    Closed(String),
}

/// The QUIC connection a window has now: its first, or the one to the
/// daemon that came out of the last reload. None over a Unix socket.
/// And what the window shows through its connection.
#[derive(Clone, Default)]
pub struct Current {
    quic: Arc<Mutex<Option<(quinn::Endpoint, quinn::Connection)>>>,
    shown: Arc<Mutex<Option<Shown>>>,
}

/// What a window shows: a session of a daemon, and on a visit the session
/// here that waits behind it.
#[derive(Clone)]
pub struct Shown {
    pub target: Target,
    /// The machine of the daemon, if that is another one.
    pub host: Option<String>,
    /// None until the daemon has named it.
    pub session: Option<SessionId>,
    home: Option<watch::Receiver<SessionId>>,
}

impl Shown {
    pub fn home(&self) -> Option<SessionId> {
        self.home.as_ref().map(|session| *session.borrow())
    }
}

impl Current {
    pub fn new(conn: &Conn, target: &Target, host: Option<String>, home: Option<&Home>) -> Self {
        let current = Self::default();
        current.is(conn);
        current.shows(Shown {
            target: target.clone(),
            host,
            session: None,
            home: home.map(|home| home.session.clone()),
        });
        current
    }

    fn is(&self, conn: &Conn) {
        let mut current = self.quic.lock().unwrap_or_else(PoisonError::into_inner);
        *current = conn.quic.clone();
    }

    pub fn shown(&self) -> Option<Shown> {
        let shown = self.shown.lock().unwrap_or_else(PoisonError::into_inner);
        shown.clone()
    }

    fn shows(&self, now: Shown) {
        let mut shown = self.shown.lock().unwrap_or_else(PoisonError::into_inner);
        *shown = Some(now);
    }

    fn shows_session(&self, session: SessionId) {
        let mut shown = self.shown.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(shown) = &mut *shown {
            shown.session = Some(session);
        }
    }

    /// Closes it and waits a moment for the close to go out: a QUIC peer
    /// that just vanishes counts as there for quinn's idle timeout (30 s),
    /// and its session would not show as detached until then. A daemon
    /// that does not answer is not waited for.
    pub async fn close(&self) {
        let current = {
            let mut quic = self.quic.lock().unwrap_or_else(PoisonError::into_inner);
            quic.take()
        };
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

/// How long a window whose connection was lost looks for its daemon. It
/// counts from when QUIC gives the connection up, which is after half a
/// minute of silence.
const WINDOW: Duration = Duration::from_secs(60);
/// How long one try to reach it may take. Short: QUIC repeats an unanswered
/// hello at ever longer intervals, and a new try starts over.
const TRY: Duration = Duration::from_secs(5);
/// How long after a try that failed, or without a network, the next is.
const RETRY: Duration = Duration::from_millis(500);
/// How often a window looks whether this machine has changed networks.
const LOOK: Duration = Duration::from_secs(1);

/// After how much silence the daemon is asked whether it is there: an idle
/// session has nothing else to say.
const ASK: Duration = Duration::from_secs(2);
/// How long it has for the answer before the window says that it is silent.
const ANSWER: Duration = Duration::from_secs(1);
/// How often a window looks whether it heard something.
const LISTEN: Duration = Duration::from_millis(250);

/// What to tell when input may not have reached the shell.
const INPUT_LOST: &str = "Reconnected: what you typed meanwhile may be missing";

/// What the window has told its daemon that the next one must hear too.
#[derive(Default, Clone)]
pub struct Said {
    pub config: Option<TermConfig>,
    pub size: Option<(u16, u16)>,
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

/// Whether the user would miss `msg` if it got lost.
fn is_input(msg: &ClientMsg) -> bool {
    match msg {
        ClientMsg::Key(key) => key.action != KeyAction::Release,
        ClientMsg::Input { .. }
        | ClientMsg::Paste(_)
        | ClientMsg::Split(_)
        | ClientMsg::Focus(_)
        | ClientMsg::Close => true,
        _ => false,
    }
}

/// How many datagrams the daemon has sent on this connection.
fn received(conn: &quinn::Connection) -> u64 {
    conn.stats().udp_rx.datagrams
}

/// What the window wants sent, and what it has said so far.
struct Outbox {
    out: mpsc::UnboundedReceiver<ClientMsg>,
    said: Said,
    /// What the last connection failed on: it goes first on the next.
    unsent: Option<ClientMsg>,
    /// What had been `received` when the last input went out over QUIC.
    /// Nothing more since then: nobody knows whether it arrived.
    input_at: Option<u64>,
}

impl Outbox {
    fn new(out: mpsc::UnboundedReceiver<ClientMsg>) -> Self {
        Self {
            out,
            said: Said::default(),
            unsent: None,
            input_at: None,
        }
    }

    /// Drops what waits to be sent, except what the next connection must
    /// hear, and says whether input was among it. What was typed before may
    /// be lost with the old connection, and the shell must not get the end
    /// of a command without its middle.
    fn skip(&mut self) -> bool {
        let mut input = false;
        while let Some(msg) = self.unsent.take().or_else(|| self.out.try_recv().ok()) {
            input |= !self.said.note(&msg) && is_input(&msg);
        }
        input
    }
}

/// The pings on their way over one connection, and whether the window sent
/// each: it gets the answers to its own only.
#[derive(Clone, Default)]
struct Pings(Arc<Mutex<VecDeque<bool>>>);

impl Pings {
    fn sent(&self, by_window: bool) {
        let mut pings = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        pings.push_back(by_window);
    }

    /// Whether the window sent the one answered now.
    fn answered(&self) -> bool {
        let mut pings = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        pings.pop_front().unwrap_or(false)
    }
}

/// Sends what the window says, and a ping when `ask` wants one, until told
/// to stop or the connection fails, and gives the outbox back for the next
/// connection, with `wr`. None once the window is gone.
async fn send(
    mut wr: BoxWrite,
    quic: Option<quinn::Connection>,
    mut outbox: Outbox,
    ask: Arc<Notify>,
    pings: Pings,
    notices: UiSender,
    mut stop: oneshot::Receiver<()>,
) -> Option<(Outbox, BoxWrite)> {
    loop {
        let msg = match outbox.unsent.take() {
            Some(msg) => msg,
            None => tokio::select! {
                msg = outbox.out.recv() => {
                    let msg = msg?;
                    if matches!(msg, ClientMsg::Ping) {
                        pings.sent(true);
                    }
                    msg
                }
                () = ask.notified() => {
                    pings.sent(false);
                    ClientMsg::Ping
                }
                _ = &mut stop => break,
            },
        };
        let noted = outbox.said.note(&msg);
        if let Some(conn) = &quic
            && is_input(&msg)
        {
            outbox.input_at = Some(received(conn));
        }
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
    Some((outbox, wr))
}

/// Asks for `session` on a new connection, or for a new one, as this window
/// showed its last.
async fn open(conn: &mut Conn, session: Option<SessionId>, said: &Said) -> anyhow::Result<()> {
    if let Some(config) = &said.config {
        proto::write_msg(&mut conn.wr, &ClientMsg::Config(config.clone())).await?;
    }
    let (cols, rows) = said.size.unwrap_or((80, 24));
    let ask = match session {
        Some(session) => ClientMsg::Join {
            session,
            cols,
            rows,
        },
        None => ClientMsg::Attach { cols, rows },
    };
    proto::write_msg(&mut conn.wr, &ask).await
}

/// Connects to the daemon that took over and asks it for `session`.
async fn rejoin(target: &Target, session: SessionId, said: &Said) -> anyhow::Result<Conn> {
    let mut failure = None;
    // A connection that fails while it asks is one more try: over QUIC
    // the daemon that leaves may still have answered.
    let ask = async || {
        let mut conn = client::connect(target).await?;
        open(&mut conn, Some(session), said).await?;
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

/// Whether another try would fail in the same way: the daemon answered
/// and refused, or it is not the one this machine trusts. A wrong token
/// tried over and over would also lock this address out.
fn is_final(e: &anyhow::Error) -> bool {
    e.is::<client::Refused>()
        || matches!(
            e.downcast_ref(),
            Some(quinn::ConnectionError::TransportError(_))
        )
}

/// Connects to the daemon at `addr` again after the connection was lost,
/// for as long as `window`, and asks it for `session`. Also says whether
/// input was dropped. The daemon may not have noticed yet that the old
/// connection is gone: the session then has two windows until it does.
async fn regain(
    target: &Target,
    addr: SocketAddr,
    session: SessionId,
    outbox: &mut Outbox,
    window: Duration,
) -> anyhow::Result<(Conn, bool)> {
    let until = tokio::time::Instant::now() + window;
    let mut skipped = false;
    let mut failure = anyhow::anyhow!("no network");
    loop {
        if transport::route(addr).is_some() {
            let ask = async {
                let mut conn = client::connect(target).await?;
                skipped |= outbox.skip();
                open(&mut conn, Some(session), &outbox.said).await?;
                anyhow::Ok(conn)
            };
            match tokio::time::timeout(TRY, ask).await {
                Ok(Ok(conn)) => return Ok((conn, skipped)),
                Ok(Err(e)) if is_final(&e) => return Err(e),
                Ok(Err(e)) => failure = e,
                Err(_) => failure = anyhow::anyhow!("it does not answer"),
            }
        }
        if tokio::time::Instant::now() + RETRY >= until {
            let secs = window.as_secs();
            return Err(failure.context(format!("not reached within {secs} seconds")));
        }
        tokio::time::sleep(RETRY).await;
    }
}

/// Keeps a QUIC connection to `addr` alive over a change of network: once
/// this machine reaches the daemon from another address, or again after it
/// had no network, the connection moves to a new socket. Without that the
/// daemon would hear of the new address only with the next packet, which an
/// idle window sends within ten seconds. Never returns.
async fn follow(endpoint: &quinn::Endpoint, addr: SocketAddr) {
    let mut from = transport::route(addr);
    loop {
        tokio::time::sleep(LOOK).await;
        let now = transport::route(addr);
        if now == from {
            continue;
        }
        from = now;
        if now.is_some()
            && let Err(e) = transport::rebind(endpoint, addr)
        {
            eprintln!("owlterm: the connection stays on its old socket: {e}");
        }
    }
}

/// Tells the window when the daemon falls silent, and when it is heard
/// again. An idle session is silent too, so it has to answer a ping first.
/// Any datagram counts, also one that only confirms the ping. Never returns.
async fn listen(conn: &quinn::Connection, ask: &Notify, ui: &UiSender) {
    use tokio::time::Instant;
    let mut heard = (received(conn), Instant::now());
    let mut asked: Option<Instant> = None;
    let mut silent = false;
    loop {
        tokio::time::sleep(LISTEN).await;
        let now = received(conn);
        if now != heard.0 {
            heard = (now, Instant::now());
            asked = None;
            if std::mem::take(&mut silent) {
                ui.send(NetEvent::Silent(false));
            }
        } else if let Some(asked) = asked {
            if !silent && asked.elapsed() >= ANSWER {
                silent = true;
                ui.send(NetEvent::Silent(true));
            }
        } else if heard.1.elapsed() >= ASK {
            ask.notify_one();
            asked = Some(Instant::now());
        }
    }
}

/// The session a window goes back to when it is done with a daemon
/// elsewhere. Its connection stays open meanwhile, unread by the window: the
/// session keeps its place, and does not count as detached. That daemon can
/// replace itself meanwhile: then it is asked for the session again.
pub struct Home {
    target: Target,
    session: watch::Receiver<SessionId>,
    kept: tokio::task::JoinHandle<()>,
}

impl Home {
    /// For a window that starts on a visit: connects to the daemon here and
    /// asks for `session`, to come back to.
    pub async fn open(
        target: Target,
        session: SessionId,
        said: Said,
        ui: UiSender,
    ) -> anyhow::Result<Self> {
        let conn = go(&target, Some(session), &said).await?;
        Ok(Self::new(conn, target, session, said, ui))
    }

    fn new(conn: Conn, target: Target, session: SessionId, said: Said, ui: UiSender) -> Self {
        let (now, session) = watch::channel(session);
        let here = target.clone();
        let kept = tokio::spawn(async move {
            // Both ends: it closes with them.
            let mut conn = conn;
            loop {
                let mut reloading = false;
                while let Ok(Some(msg)) = proto::read_msg::<_, ServerMsg>(&mut conn.rd).await {
                    match msg {
                        // An `owlterm attach` can switch it meanwhile.
                        ServerMsg::Session(id) => {
                            now.send_replace(id);
                        }
                        ServerMsg::Reloading => reloading = true,
                        _ => {}
                    }
                }
                if !reloading {
                    return;
                }
                let session = *now.borrow();
                // What is wrong with it is told on the way back.
                let Ok(new) = rejoin(&here, session, &said).await else {
                    return;
                };
                conn = new;
                if !ui.send(NetEvent::Reloaded) {
                    return;
                }
            }
        });
        Self {
            target,
            session,
            kept,
        }
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        self.kept.abort();
    }
}

/// The task that sends what the window says.
struct Sender {
    stop: oneshot::Sender<()>,
    task: tokio::task::JoinHandle<Option<(Outbox, BoxWrite)>>,
}

impl Sender {
    fn new(
        wr: BoxWrite,
        quic: Option<quinn::Connection>,
        outbox: Outbox,
        ask: Arc<Notify>,
        pings: Pings,
        ui: &UiSender,
    ) -> Self {
        let (stop, stopped) = oneshot::channel();
        let task = tokio::spawn(send(wr, quic, outbox, ask, pings, ui.clone(), stopped));
        Self { stop, task }
    }

    /// Ends it. None if the window is gone.
    async fn stop(self) -> Option<(Outbox, BoxWrite)> {
        let _ = self.stop.send(());
        self.task.await.ok().flatten()
    }
}

/// Why the window is done with a connection.
enum End {
    /// There is no window any more.
    Window,
    Connection(String),
    /// Of a visit: its session has ended.
    Session,
    /// Of a visit: the daemon did not show the session asked for.
    Refused(String),
    /// Of a visit: the user wants to go back.
    Left,
    /// The daemon here sends the window to another one.
    Visit(Place),
}

/// Connects to `target` and asks for `session` there, or a new one.
async fn go(target: &Target, session: Option<SessionId>, said: &Said) -> anyhow::Result<Conn> {
    let ask = async {
        let mut conn = client::connect(target).await?;
        open(&mut conn, session, said).await?;
        // The window tells of those left there, when it starts one more.
        if session.is_none() && conn.agreed.is_some_and(|a| a.version >= proto::SESSIONS) {
            proto::write_msg(&mut conn.wr, &ClientMsg::Sessions).await?;
        }
        anyhow::Ok(conn)
    };
    tokio::time::timeout(TRY, ask)
        .await
        .unwrap_or_else(|_| Err(anyhow::anyhow!("it does not answer")))
}

/// Carries the window's connection until it is over. `leave` brings the
/// window back from a daemon elsewhere, to `home` if it starts there.
pub async fn network(
    mut conn: Conn,
    mut target: Target,
    ui: UiSender,
    out: mpsc::UnboundedReceiver<ClientMsg>,
    mut leave: mpsc::UnboundedReceiver<()>,
    current: Current,
    mut home: Option<Home>,
) {
    let mut outbox = Outbox::new(out);
    let mut session = None;
    // The connection kept there, until the one that replaces it shows the
    // session: a window's own daemon ends when no window is left.
    let mut kept: Option<Home> = None;
    loop {
        // The daemon's address, over QUIC.
        let remote = target.addr();
        let visiting = home.is_some();
        let quic = conn.quic.as_ref().map(|(_, conn)| conn.clone());
        let ask = Arc::new(Notify::new());
        let pings = Pings::default();
        let sender = Sender::new(conn.wr, quic, outbox, ask.clone(), pings.clone(), &ui);
        let mut reloading = false;
        let mut showed = false;
        // Until the connection or the visit ends.
        let read = async {
            loop {
                let msg = match proto::read_msg::<_, ServerMsg>(&mut conn.rd).await {
                    Ok(Some(msg)) => msg,
                    Ok(None) => return End::Connection("daemon closed the connection".to_owned()),
                    Err(e) => return End::Connection(format!("connection lost: {e:#}")),
                };
                match msg {
                    ServerMsg::Session(id) => {
                        session = Some(id);
                        current.shows_session(id);
                    }
                    ServerMsg::Reloading => reloading = true,
                    ServerMsg::Pong if !pings.answered() => {}
                    // Only the daemon here has a say in where to connect to.
                    ServerMsg::Visit(place) => {
                        if remote.is_none() {
                            return End::Visit(place);
                        }
                    }
                    ServerMsg::Layout(layout) if visiting && layout.panes.is_empty() => {
                        return End::Session;
                    }
                    ServerMsg::Error(e) if visiting && !showed => return End::Refused(e),
                    msg => {
                        if matches!(msg, ServerMsg::Layout(_)) {
                            showed = true;
                            kept = None;
                        }
                        if !ui.send(NetEvent::Msg(msg)) {
                            return End::Window;
                        }
                    }
                }
            }
        };
        let moves = async {
            match (&conn.quic, remote) {
                // The way to this machine itself never changes.
                (Some((endpoint, _)), Some(addr)) if !addr.ip().is_loopback() => {
                    follow(endpoint, addr).await;
                }
                _ => std::future::pending().await,
            }
        };
        let hears = async {
            match &conn.quic {
                Some((_, conn)) => listen(conn, &ask, &ui).await,
                None => std::future::pending().await,
            }
        };
        let ended = tokio::select! {
            ended = read => ended,
            () = hears => unreachable!("listens until the connection ends"),
            () = moves => unreachable!("follows until the connection ends"),
            Some(()) = leave.recv(), if visiting => End::Left,
        };

        // What to tell about a visit that is over.
        let why = match ended {
            End::Window => return,
            End::Visit(place) => {
                let Some((back, wr)) = sender.stop().await else {
                    return;
                };
                outbox = back;
                conn.wr = wr;
                let Some(here) = session else { continue };
                let (wanted, host) = (place.session, place.host.clone());
                let there = Target::from(place);
                match go(&there, wanted, &outbox.said).await {
                    Ok(new) => {
                        let old = std::mem::replace(&mut conn, new);
                        let old_target = std::mem::replace(&mut target, there);
                        let said = outbox.said.clone();
                        let back = Home::new(old, old_target, here, said, ui.clone());
                        session = None;
                        current.is(&conn);
                        current.shows(Shown {
                            target: target.clone(),
                            host: host.clone(),
                            session: None,
                            home: Some(back.session.clone()),
                        });
                        home = Some(back);
                        // Pressed too late for the last visit.
                        while leave.try_recv().is_ok() {}
                        let visiting = true;
                        if !ui.send(NetEvent::Moved { visiting, host }) {
                            return;
                        }
                    }
                    Err(e) => {
                        let _ = ui.send(NetEvent::Notice(format!("Not connected: {e:#}")));
                    }
                }
                continue;
            }
            End::Session | End::Left => {
                outbox = match part(&conn.quic, sender).await {
                    Some(outbox) => outbox,
                    None => return,
                };
                None
            }
            End::Refused(e) => {
                outbox = match part(&conn.quic, sender).await {
                    Some(outbox) => outbox,
                    None => return,
                };
                Some(e)
            }
            End::Connection(reason) => {
                // Gone silent, or the daemon does not know the connection any
                // more, as after this machine slept: nobody ended it on
                // purpose.
                let lost = conn.quic.as_ref().map(|(_, conn)| conn).filter(|conn| {
                    use quinn::ConnectionError::{Reset, TimedOut};
                    matches!(conn.close_reason(), Some(TimedOut | Reset))
                });
                match (lost, remote, session) {
                    (Some(old), Some(addr), Some(id)) if !reloading => {
                        if !ui.send(NetEvent::Lost) {
                            return;
                        }
                        let Some((back, _)) = sender.stop().await else {
                            return;
                        };
                        outbox = back;
                        let unsure = outbox.input_at.take() == Some(received(old));
                        let regained = tokio::select! {
                            regained = regain(&target, addr, id, &mut outbox, WINDOW) => {
                                Some(regained)
                            }
                            Some(()) = leave.recv(), if visiting => None,
                        };
                        match regained {
                            Some(Ok((new, skipped))) => {
                                conn = new;
                                current.is(&conn);
                                if !ui.send(NetEvent::Rejoined) {
                                    return;
                                }
                                if unsure || skipped {
                                    let _ = ui.send(NetEvent::Notice(INPUT_LOST.to_owned()));
                                }
                                continue;
                            }
                            Some(Err(e)) => {
                                Some(format!("connection to {addr} lost, session {id}: {e:#}"))
                            }
                            None => None,
                        }
                    }
                    // Only a daemon that said so comes back, and only a
                    // session it named can be asked for.
                    (_, _, Some(id)) if reloading => {
                        let Some((back, _)) = sender.stop().await else {
                            return;
                        };
                        outbox = back;
                        // Heard: the daemon waits for this before it goes.
                        if let Some((_, old)) = &conn.quic {
                            old.close(0u32.into(), b"reloading");
                        }
                        // Keeps the QUIC endpoint of the old connection until
                        // the new one stands.
                        let rejoined = tokio::select! {
                            rejoined = rejoin(&target, id, &outbox.said) => Some(rejoined),
                            Some(()) = leave.recv(), if visiting => None,
                        };
                        match rejoined {
                            Some(Ok(new)) => {
                                conn = new;
                                current.is(&conn);
                                if !ui.send(NetEvent::Rejoined) || !ui.send(NetEvent::Reloaded) {
                                    return;
                                }
                                continue;
                            }
                            Some(Err(e)) => Some(format!(
                                "the daemon did not come back from its reload: {e:#}"
                            )),
                            None => None,
                        }
                    }
                    _ if visiting => {
                        outbox = match part(&conn.quic, sender).await {
                            Some(outbox) => outbox,
                            None => return,
                        };
                        Some(reason)
                    }
                    _ => {
                        let _ = ui.send(NetEvent::Closed(reason));
                        return;
                    }
                }
            }
        };

        let Some(back) = home.take() else {
            let _ = ui.send(NetEvent::Closed(why.unwrap_or_default()));
            return;
        };
        // Typed for the shell over there, not for the one here.
        outbox.skip();
        outbox.input_at = None;
        let here = *back.session.borrow();
        conn = match rejoin(&back.target, here, &outbox.said).await {
            Ok(conn) => conn,
            Err(e) => {
                let why = why.map(|why| format!("{why}; ")).unwrap_or_default();
                let reason = format!("{why}the daemon here is not reached: {e:#}");
                let _ = ui.send(NetEvent::Closed(reason));
                return;
            }
        };
        target = back.target.clone();
        session = Some(here);
        kept = Some(back);
        current.is(&conn);
        current.shows(Shown {
            target: target.clone(),
            host: None,
            session,
            home: None,
        });
        let moved = NetEvent::Moved {
            visiting: false,
            host: None,
        };
        if !ui.send(moved) {
            return;
        }
        if let Some(why) = why {
            let _ = ui.send(NetEvent::Notice(format!("Back here: {why}")));
        }
    }
}

/// Ends a visit's connection, so that the daemon there knows at once, and
/// gives the outbox back; None once the window is gone.
async fn part(
    conn: &Option<(quinn::Endpoint, quinn::Connection)>,
    sender: Sender,
) -> Option<Outbox> {
    // First: the sender may wait for a daemon that takes nothing.
    if let Some((_, quic)) = conn {
        quic.close(0u32.into(), b"left");
    }
    sender.stop().await.map(|(outbox, _)| outbox)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::{Bootstrap, Request};
    use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
    use tokio::net::{UnixListener, UnixStream};

    /// The daemon's side of a window's opening.
    async fn welcome(listener: &UnixListener) -> UnixStream {
        let (mut stream, _) = listener.accept().await.unwrap();
        let (mut rd, mut wr) = stream.split();
        greet(&mut rd, &mut wr, &ServerMsg::Welcome).await;
        stream
    }

    /// Reads a window's opening and gives it `answer`.
    async fn greet(
        rd: &mut (impl AsyncRead + Unpin),
        wr: &mut (impl AsyncWrite + Unpin),
        answer: &ServerMsg,
    ) {
        let mut opening = [0; 17];
        rd.read_exact(&mut opening).await.unwrap();
        assert_eq!(opening[16], Request::Session as u8);
        let hello = proto::read_msg::<_, ClientMsg>(rd).await.unwrap();
        assert!(matches!(hello, Some(ClientMsg::Hello { .. })));
        wr.write_all(&Bootstrap::OURS.encode()).await.unwrap();
        proto::write_msg(wr, answer).await.unwrap();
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
    async fn said(stream: &mut (impl AsyncRead + Unpin)) -> Vec<u8> {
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
        leave: mpsc::UnboundedSender<()>,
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
        let (leave, left) = mpsc::unbounded_channel();
        let current = Current::default();
        tokio::spawn(network(conn.unwrap(), target, ui, out, left, current, None));
        Window {
            leave,
            listener,
            daemon,
            events,
            say,
            dir,
        }
    }

    #[tokio::test]
    async fn a_window_finds_its_daemon_again_after_a_reload() {
        let copied = || ServerMsg::Clipboard("copied".into());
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
        for msg in [ServerMsg::Session(7), copied(), ServerMsg::Reloading] {
            proto::write_msg(&mut w.daemon, &msg).await.unwrap();
        }
        close(w.daemon);
        // What the window is not shown: its session and the reload.
        assert!(matches!(
            heard(&mut w.events).await,
            NetEvent::Msg(ServerMsg::Clipboard(_))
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
        assert!(matches!(heard(&mut w.events).await, NetEvent::Reloaded));
        // And it goes on as before.
        proto::write_msg(&mut daemon, &copied()).await.unwrap();
        assert!(matches!(
            heard(&mut w.events).await,
            NetEvent::Msg(ServerMsg::Clipboard(_))
        ));
        std::fs::remove_dir_all(w.dir).unwrap();
    }

    #[tokio::test]
    async fn what_a_closed_connection_did_not_take_goes_to_the_next() {
        let (say, out) = mpsc::unbounded_channel();
        let (tx, _events) = mpsc::unbounded_channel();
        let ui = UiSender::new(tx, || {});
        let outbox = Outbox::new(out);
        let paste = |text: &str| ClientMsg::Paste(text.into());
        // The daemon has closed, and the window does not know yet.
        let (gone, daemon) = UnixStream::pair().unwrap();
        close(daemon);
        say.send(paste("typed")).unwrap();
        let (_stop, stopped) = oneshot::channel();
        let ask = Arc::new(Notify::new());
        let outbox = send(
            Box::new(gone),
            None,
            outbox,
            ask.clone(),
            Pings::default(),
            ui.clone(),
            stopped,
        )
        .await;

        let (next, mut daemon) = UnixStream::pair().unwrap();
        say.send(paste("later")).unwrap();
        let (_stop, stopped) = oneshot::channel();
        tokio::spawn(send(
            Box::new(next),
            None,
            outbox.unwrap().0,
            ask,
            Pings::default(),
            ui,
            stopped,
        ));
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

    /// A daemon of this test over QUIC. It gives a connection up after
    /// `idle` of silence, and so does the window then: with a second, a
    /// window that has nothing to say loses its connection.
    struct Remote {
        endpoint: quinn::Endpoint,
        target: Target,
        addr: SocketAddr,
        dir: std::path::PathBuf,
    }

    /// The daemon's side of one connection.
    struct Served {
        conn: quinn::Connection,
        rd: quinn::RecvStream,
        wr: quinn::SendStream,
    }

    impl Remote {
        fn new(name: &str) -> Self {
            Self::with_idle(name, Duration::from_secs(1))
        }

        fn with_idle(name: &str, idle: Duration) -> Self {
            transport::install_crypto_provider();
            let dir =
                std::env::temp_dir().join(format!("owlterm-net-{}-{name}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let pair = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap();
            let params = rcgen::CertificateParams::new(vec![transport::SERVER_NAME.to_owned()]);
            let made = params.unwrap().self_signed(&pair).unwrap();
            let cert = dir.join("cert");
            transport::write_private(&cert, made.der()).unwrap();
            let key = rustls::pki_types::PrivateKeyDer::Pkcs8(pair.serialize_der().into());
            let mut tls = rustls::ServerConfig::builder()
                .with_no_client_auth()
                .with_single_cert(vec![made.der().clone()], key)
                .unwrap();
            tls.alpn_protocols = vec![transport::ALPN.to_vec()];
            let tls = quinn::crypto::rustls::QuicServerConfig::try_from(tls).unwrap();
            let mut config = quinn::ServerConfig::with_crypto(Arc::new(tls));
            let mut quic = quinn::TransportConfig::default();
            quic.max_idle_timeout(Some(idle.try_into().unwrap()));
            config.transport_config(Arc::new(quic));
            let any = "127.0.0.1:0".parse().unwrap();
            let endpoint = quinn::Endpoint::server(config, any).unwrap();
            let addr = endpoint.local_addr().unwrap();
            let target = Target::Quic {
                addr,
                cert,
                token: Some("token".into()),
                token_file: dir.join("token"),
            };
            Self {
                endpoint,
                target,
                addr,
                dir,
            }
        }

        async fn serve(&self, answer: &ServerMsg) -> Served {
            let conn = self.endpoint.accept().await.unwrap().await.unwrap();
            let (mut wr, mut rd) = conn.accept_bi().await.unwrap();
            greet(&mut rd, &mut wr, answer).await;
            Served { conn, rd, wr }
        }
    }

    impl Drop for Remote {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    async fn moved(events: &mut mpsc::UnboundedReceiver<NetEvent>) -> bool {
        match heard(events).await {
            NetEvent::Moved { visiting, host } => {
                assert_eq!(host.as_deref(), visiting.then_some("server"));
                visiting
            }
            NetEvent::Notice(notice) => panic!("notice: {notice}"),
            NetEvent::Closed(reason) => panic!("closed: {reason}"),
            _ => panic!("something else"),
        }
    }

    /// A layout with one pane, or of a session that ended.
    fn layout(ended: bool) -> ServerMsg {
        let pane = proto::PaneRect {
            id: 1,
            x: 0,
            y: 0,
            cols: 80,
            rows: 24,
        };
        ServerMsg::Layout(proto::Layout {
            cols: 80,
            rows: 24,
            focused: Some(1),
            panes: if ended { Vec::new() } else { vec![pane] },
        })
    }

    #[tokio::test]
    async fn a_window_visits_another_daemon_and_comes_back() {
        let remote = Remote::new("visit");
        let mut w = window("visit").await;
        let (cols, rows) = (80, 24);
        let attach = ClientMsg::Attach { cols, rows };
        w.say.send(attach.clone()).unwrap();
        assert_eq!(said(&mut w.daemon).await, bytes(&attach));
        let place = remote
            .target
            .place(None, Some("server".into()))
            .unwrap()
            .unwrap();
        for msg in [ServerMsg::Session(7), ServerMsg::Visit(place.clone())] {
            proto::write_msg(&mut w.daemon, &msg).await.unwrap();
        }
        let home = ClientMsg::Join {
            session: 7,
            cols,
            rows,
        };

        // Left with the shortcut: the daemon there hears of it, and the
        // session here is asked for again.
        let mut there = remote.serve(&ServerMsg::Welcome).await;
        assert_eq!(said(&mut there.rd).await, bytes(&attach));
        assert_eq!(said(&mut there.rd).await, bytes(&ClientMsg::Sessions));
        assert!(moved(&mut w.events).await);
        let typed = ClientMsg::Paste("typed".into());
        w.say.send(typed.clone()).unwrap();
        assert_eq!(said(&mut there.rd).await, bytes(&typed));
        w.leave.send(()).unwrap();
        let mut again = welcome(&w.listener).await;
        assert_eq!(said(&mut again).await, bytes(&home));
        assert!(!moved(&mut w.events).await);
        let closed = tokio::time::timeout(Duration::from_secs(1), there.conn.closed()).await;
        closed.expect("the daemon there was not told");
        // The first connection is kept until this one shows the session.
        let mut byte = [0];
        assert!(w.daemon.try_read(&mut byte).is_err(), "closed too early");
        proto::write_msg(&mut again, &layout(false)).await.unwrap();
        assert!(matches!(heard(&mut w.events).await, NetEvent::Msg(_)));
        let end = tokio::time::timeout(Duration::from_secs(1), w.daemon.read(&mut byte)).await;
        assert_eq!(end.expect("still open").unwrap(), 0);

        // The session there ends: back, and nothing to tell. One that is
        // refused, or whose daemon goes, says why.
        for ending in ["ends", "refused", "closed"] {
            let visit = ServerMsg::Visit(place.clone());
            proto::write_msg(&mut again, &visit).await.unwrap();
            let mut there = remote.serve(&ServerMsg::Welcome).await;
            assert_eq!(said(&mut there.rd).await, bytes(&attach));
            assert_eq!(said(&mut there.rd).await, bytes(&ClientMsg::Sessions));
            assert!(moved(&mut w.events).await);
            match ending {
                "ends" => proto::write_msg(&mut there.wr, &layout(true))
                    .await
                    .unwrap(),
                "refused" => {
                    let no = ServerMsg::Error("no session".into());
                    proto::write_msg(&mut there.wr, &no).await.unwrap();
                }
                _ => there.conn.close(0u32.into(), b"gone"),
            }
            again = welcome(&w.listener).await;
            assert_eq!(said(&mut again).await, bytes(&home));
            assert!(!moved(&mut w.events).await);
            if ending != "ends" {
                let NetEvent::Notice(notice) = heard(&mut w.events).await else {
                    panic!("{ending}: not told");
                };
                assert!(notice.starts_with("Back here: "), "{notice}");
            }
            proto::write_msg(&mut again, &layout(false)).await.unwrap();
            assert!(matches!(heard(&mut w.events).await, NetEvent::Msg(_)));
        }
        std::fs::remove_dir_all(w.dir).unwrap();
    }

    #[tokio::test]
    async fn a_connection_moves_to_another_socket() {
        let remote = Remote::new("moves");
        let (conn, mut daemon) = tokio::join!(
            client::connect(&remote.target),
            remote.serve(&ServerMsg::Welcome)
        );
        let mut conn = conn.unwrap();
        let before = daemon.conn.remote_address();
        let (endpoint, _) = conn.quic.as_ref().unwrap();
        transport::rebind(endpoint, remote.addr).unwrap();
        // Heard without the window saying anything.
        let moved = async {
            while daemon.conn.remote_address() == before {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        let moved = tokio::time::timeout(Duration::from_millis(900), moved).await;
        moved.expect("the daemon did not hear of the new address");
        // The same connection goes on in both directions.
        proto::write_msg(&mut daemon.wr, &ServerMsg::Pong)
            .await
            .unwrap();
        let heard = proto::read_msg::<_, ServerMsg>(&mut conn.rd).await.unwrap();
        assert!(matches!(heard, Some(ServerMsg::Pong)));
        let typed = ClientMsg::Paste("typed".into());
        proto::write_msg(&mut conn.wr, &typed).await.unwrap();
        assert_eq!(said(&mut daemon.rd).await, bytes(&typed));
    }

    #[tokio::test]
    async fn a_lost_connection_is_replaced() {
        let remote = Remote::new("lost");
        let (conn, mut daemon) = tokio::join!(
            client::connect(&remote.target),
            remote.serve(&ServerMsg::Welcome)
        );
        let (tx, mut events) = mpsc::unbounded_channel();
        let ui = UiSender::new(tx, || {});
        let (say, out) = mpsc::unbounded_channel();
        let target = remote.target.clone();
        let (_leave, left) = mpsc::unbounded_channel();
        let current = Current::default();
        tokio::spawn(network(conn.unwrap(), target, ui, out, left, current, None));
        say.send(ClientMsg::Attach { cols: 80, rows: 24 }).unwrap();
        said(&mut daemon.rd).await;
        proto::write_msg(&mut daemon.wr, &ServerMsg::Session(7))
            .await
            .unwrap();

        assert!(matches!(heard(&mut events).await, NetEvent::Lost));
        // While it is away, input is dropped, and a new size is not.
        say.send(ClientMsg::Paste("typed".into())).unwrap();
        let (cols, rows) = (132, 43);
        say.send(ClientMsg::Resize { cols, rows }).unwrap();
        let mut daemon = remote.serve(&ServerMsg::Welcome).await;
        let join = ClientMsg::Join {
            session: 7,
            cols,
            rows,
        };
        assert_eq!(said(&mut daemon.rd).await, bytes(&join));
        assert!(matches!(heard(&mut events).await, NetEvent::Rejoined));
        let NetEvent::Notice(notice) = heard(&mut events).await else {
            panic!("the dropped input was not told");
        };
        assert_eq!(notice, INPUT_LOST);
        // And it goes on as before.
        let later = ClientMsg::Paste("later".into());
        say.send(later.clone()).unwrap();
        assert_eq!(said(&mut daemon.rd).await, bytes(&later));

        // A daemon that ends the connection itself is not looked for.
        daemon.conn.close(0u32.into(), b"daemon shutdown");
        assert!(matches!(heard(&mut events).await, NetEvent::Closed(_)));
    }

    /// Passes datagrams between a window and the daemon at `to` while
    /// `open` holds true, and drops them otherwise. Returns its address.
    async fn relay(to: SocketAddr, open: tokio::sync::watch::Receiver<bool>) -> SocketAddr {
        let front = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let back = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        back.connect(to).await.unwrap();
        let addr = front.local_addr().unwrap();
        tokio::spawn(async move {
            let mut window = None;
            let (mut a, mut b) = ([0; 65536], [0; 65536]);
            loop {
                tokio::select! {
                    Ok((n, from)) = front.recv_from(&mut a) => {
                        window = Some(from);
                        if *open.borrow() {
                            let _ = back.send(&a[..n]).await;
                        }
                    }
                    Ok(n) = back.recv(&mut b) => {
                        if let Some(window) = window && *open.borrow() {
                            let _ = front.send_to(&b[..n], window).await;
                        }
                    }
                }
            }
        });
        addr
    }

    #[tokio::test]
    async fn a_silent_daemon_is_told_and_an_idle_one_is_not() {
        let mut remote = Remote::with_idle("silent", Duration::from_secs(20));
        let (open, opened) = tokio::sync::watch::channel(true);
        let through = relay(remote.addr, opened).await;
        if let Target::Quic { addr, .. } = &mut remote.target {
            *addr = through;
        }
        let (conn, mut daemon) = tokio::join!(
            client::connect(&remote.target),
            remote.serve(&ServerMsg::Welcome)
        );
        let (tx, mut events) = mpsc::unbounded_channel();
        let ui = UiSender::new(tx, || {});
        let (say, out) = mpsc::unbounded_channel();
        let (_leave, left) = mpsc::unbounded_channel();
        let target = remote.target.clone();
        let current = Current::default();
        tokio::spawn(network(conn.unwrap(), target, ui, out, left, current, None));

        // Idle, it is asked now and then, and QUIC confirms that by itself.
        for _ in 0..2 {
            assert_eq!(said(&mut daemon.rd).await, bytes(&ClientMsg::Ping));
        }
        // The window hears the answer to its own ping, not those to these.
        say.send(ClientMsg::Ping).unwrap();
        assert_eq!(said(&mut daemon.rd).await, bytes(&ClientMsg::Ping));
        for _ in 0..3 {
            proto::write_msg(&mut daemon.wr, &ServerMsg::Pong)
                .await
                .unwrap();
        }
        assert!(matches!(
            heard(&mut events).await,
            NetEvent::Msg(ServerMsg::Pong)
        ));
        assert_eq!(said(&mut daemon.rd).await, bytes(&ClientMsg::Ping));
        assert!(events.try_recv().is_err(), "an idle session was told");

        open.send(false).unwrap();
        assert!(matches!(heard(&mut events).await, NetEvent::Silent(true)));
        let typed = ClientMsg::Paste("typed".into());
        say.send(typed.clone()).unwrap();
        open.send(true).unwrap();
        // The same connection goes on, with what was typed meanwhile.
        assert!(matches!(heard(&mut events).await, NetEvent::Silent(false)));
        while said(&mut daemon.rd).await != bytes(&typed) {}
    }

    #[tokio::test]
    async fn a_refused_window_does_not_ask_again() {
        let remote = Remote::new("refused");
        let no = ServerMsg::Error("wrong token".into());
        let (_say, out) = mpsc::unbounded_channel();
        let mut outbox = Outbox::new(out);
        let limit = Duration::from_secs(20);
        let (tried, _daemon) = tokio::join!(
            regain(&remote.target, remote.addr, 7, &mut outbox, limit),
            remote.serve(&no)
        );
        let e = tried.err().expect("refused");
        assert_eq!(format!("{e:#}"), "daemon refused: wrong token");
    }

    #[tokio::test]
    async fn a_daemon_that_stays_away_is_given_up() {
        let remote = Remote::new("away");
        remote.endpoint.close(0u32.into(), b"");
        let (_say, out) = mpsc::unbounded_channel();
        let mut outbox = Outbox::new(out);
        let limit = Duration::from_secs(1);
        let tried = regain(&remote.target, remote.addr, 7, &mut outbox, limit).await;
        let e = format!("{:#}", tried.err().expect("nobody there"));
        assert!(e.starts_with("not reached within 1 seconds"), "{e}");
    }
}
