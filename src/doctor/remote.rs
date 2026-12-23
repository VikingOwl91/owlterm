//! `owlterm doctor --host HOST`: why a daemon on another machine cannot be
//! reached, or does not let this computer in, and what to do about it.
//!
//! It only looks. From here that is a connection as a window makes it, given
//! up once the daemon has said yes, and where none comes about, what the
//! network says of the address. With `--ssh` it also logs in to the host and
//! reads what is going on there. Without that some causes look the same, and
//! then it says so.

use std::io::ErrorKind;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::Result;
use quinn::ConnectionError;

use super::login::{self, Build, Daemon, Seen};
use crate::cli::Place;
use crate::client;
use crate::deploy::shell_word;
use crate::proto::Bootstrap;
use crate::setup::{Firewall, hosts};
use crate::transport::{self, Paths, Target};

/// How long the daemon gets to answer, as in `owlterm setup`.
const PATIENCE: Duration = Duration::from_secs(8);
/// What is left of that once the network has said that it cannot.
const LAST_CHANCE: Duration = Duration::from_secs(1);
/// How long the SSH port gets, when the daemon's does not answer.
const KNOCK: Duration = Duration::from_secs(3);

struct Host {
    addr: SocketAddr,
    /// For `ssh`: the name it was set up by, else its IP address.
    ssh: String,
}

impl Host {
    /// The command that mends most things. It keeps a daemon that runs.
    fn setup(&self) -> String {
        format!("  owlterm setup {}", shell_word(&self.ssh))
    }

    fn doctor(&self) -> String {
        format!(
            "  owlterm doctor --host {} --ssh",
            shell_word(&self.ssh_or_addr())
        )
    }

    /// As `--host` takes it.
    fn ssh_or_addr(&self) -> String {
        match self.ssh.parse::<std::net::IpAddr>() {
            Ok(_) => self.addr.to_string(),
            Err(_) => self.ssh.clone(),
        }
    }
}

/// The report so far. A line is printed at once, as the next check may take
/// seconds; what to do comes at the end.
#[derive(Default)]
struct Report {
    failed: bool,
    /// The daemon is older than this owlterm.
    older: bool,
    advice: Vec<String>,
}

impl Report {
    fn ok(&mut self, name: &str, found: impl std::fmt::Display) {
        outln!("ok      {name:<12} {found}");
    }

    /// Something to know that is not in the way.
    fn note(&mut self, name: &str, found: impl std::fmt::Display) {
        outln!("note    {name:<12} {found}");
    }

    fn failed(&mut self, name: &str, problem: impl std::fmt::Display) {
        self.failed = true;
        outln!("failed  {name:<12} {problem}");
    }

    fn advise(&mut self, advice: String) {
        self.advice.push(advice);
    }
}

/// What came of the connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reach {
    /// A daemon answered, whatever it said.
    Answered,
    /// Nothing, and why as far as that shows from here.
    None(Silence),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Silence {
    /// This computer has no network that leads there.
    NoRoute,
    /// The computer there says that nothing listens on the port.
    Closed,
    /// The network says that the address cannot be reached. Some firewalls
    /// say that too, firewalld among them.
    Unreachable,
    /// Nothing at all, and whether its SSH port answers.
    Nothing { ssh: bool },
}

/// Runs every check, and returns whether all passed.
pub async fn run(paths: &Paths, place: &Place, ssh: bool) -> Result<bool> {
    let mut report = Report::default();
    let host = match place {
        Place::Host(name) => Host {
            addr: hosts::find(paths, name)?,
            ssh: name.clone(),
        },
        Place::Addr(addr) => Host {
            addr: *addr,
            ssh: hosts::name_of(paths, *addr)?.unwrap_or_else(|| addr.ip().to_string()),
        },
    };
    if let Place::Host(name) = place {
        report.ok("address", format!("{name} was set up at {}", host.addr));
    }

    let target = credentials(paths, &host, &mut report);
    let reach = connection(&host, target, &mut report).await;
    let seen = if ssh {
        let to = &host.ssh;
        outln!("        logging in to {to} over SSH, to look only");
        match login::look(to) {
            Ok(seen) => Some(seen),
            Err(e) => {
                report.failed("ssh", format!("{e:#}"));
                None
            }
        }
    } else {
        None
    };
    match (&seen, reach) {
        (Some(seen), _) => there(&host, seen, reach, &mut report),
        (None, Reach::None(silence)) => {
            let advice = from_here(&host, silence, ssh);
            report.advise(advice);
        }
        (None, Reach::Answered) => {}
    }
    // Not where a new one is installed and only has to be switched to.
    let installed = |seen: &Seen| seen.daemons.iter().any(|d| d.build == Build::Other);
    if report.older && !seen.as_ref().is_some_and(installed) {
        report.advise(update(&host));
    }

    for advice in &report.advice {
        outln!("\n{advice}");
    }
    Ok(!report.failed)
}

/// The certificate and the token this computer has for the host. None if one
/// is missing: then the daemon can be found, but not entered.
fn credentials(paths: &Paths, host: &Host, report: &mut Report) -> Option<Target> {
    let addr = host.addr;
    let first = |files: [(PathBuf, bool); 2]| {
        let found = files
            .into_iter()
            .find(|(file, use_it)| *use_it && file.exists());
        found.map(|(file, _)| file)
    };
    // The daemon's own files serve only for the daemon on this computer.
    // Elsewhere `--quic` would try them too, for a refusal that says little.
    let own = addr.ip().is_loopback() || transport::route(addr) == Some(addr.ip());
    let cert = first([(paths.trusted_path(addr), true), (paths.cert.clone(), own)]);
    let token_file = first([(paths.paired_token(addr), true), (paths.token.clone(), own)]);
    let token = env_token();
    let missing = match (&cert, token.is_some() || token_file.is_some()) {
        (Some(cert), true) => {
            report.ok(
                "pairing",
                "this computer has a certificate and a token for it",
            );
            return Some(Target::Quic {
                addr,
                cert: cert.clone(),
                token,
                token_file: token_file.unwrap_or_default(),
            });
        }
        (None, _) => "this computer is not paired with it",
        (Some(_), false) => "this computer trusts its certificate, but has no token for it",
    };
    report.failed("pairing", missing);
    let advice = pair_again(host, "");
    report.advise(advice);
    None
}

fn env_token() -> Option<String> {
    std::env::var("OWLTERM_TOKEN").ok()
}

/// How to pair, with SSH and without. `replace` is an option for the second.
fn pair_again(host: &Host, replace: &str) -> String {
    format!(
        "To pair with it, where ssh gets you in:\n\n{}\n\n\
         Without ssh, run `owlterm pair` there, and here `owlterm pair {replace}CODE` with the\n\
         code it prints.",
        host.setup()
    )
}

/// Connects like a window, and reports each step of it. Without a `target`
/// only whether a daemon is there.
async fn connection(host: &Host, target: Option<Target>, report: &mut Report) -> Reach {
    let addr = host.addr;
    let paired = target.is_some();
    let start = tokio::time::Instant::now();
    let dialed = tokio::select! {
        dialed = dial(addr, target) => dialed,
        silence = silence(addr) => {
            report.failed("connection", describe(silence, addr));
            return Reach::None(silence);
        }
    };
    let mut conn = match dialed {
        Ok(conn) => conn,
        Err(e) => match e.downcast_ref::<ConnectionError>() {
            // From our side of the handshake, about the certificate: with none
            // to compare it with, that is as far as it goes.
            Some(ConnectionError::TransportError(_)) if !paired => {
                report.ok("connection", format!("a daemon answers at {addr}"));
                return Reach::Answered;
            }
            Some(ConnectionError::TransportError(_)) => {
                report.ok("connection", format!("something answers at {addr}"));
                report.failed(
                    "identity",
                    "it has another key than the one this computer trusts",
                );
                report.advise(format!(
                    "Its key changes only if owlterm's data directory there was removed or the\n\
                     machine is a new one. If neither is so, another machine has the address, and\n\
                     you should find out which before you trust it.\n\n{}",
                    pair_again(host, "--replace ")
                ));
                return Reach::Answered;
            }
            Some(ConnectionError::ConnectionClosed(_)) => {
                report.failed(
                    "connection",
                    format!("{addr} answers, but takes no connection: {e:#}"),
                );
                report.advise(
                    "A daemon does that for a moment while it reloads: try again. If it stays so,\n\
                     something other than owlterm has the port."
                        .to_owned(),
                );
                return Reach::Answered;
            }
            _ => {
                report.failed("connection", format!("{e:#}"));
                return Reach::Answered;
            }
        },
    };
    let took = start.elapsed().as_millis();
    report.ok("connection", format!("{addr} answers, after {took} ms"));
    report.ok("identity", "it has the key this computer trusts");

    match tokio::time::timeout(PATIENCE, session(host, &mut conn, report)).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => report.failed("access", format!("{e:#}")),
        Err(_) => report.failed("access", "the daemon says nothing more"),
    }
    conn.close().await;
    Reach::Answered
}

/// The protocol, and whether the daemon lets this computer in.
async fn session(host: &Host, conn: &mut transport::Conn, report: &mut Report) -> Result<()> {
    let peer = client::hail(conn).await?;
    let ours = Bootstrap::OURS;
    let Some(agreed) = ours.agree(&peer) else {
        report.failed(
            "protocol",
            format!(
                "this owlterm speaks {}, the daemon {}: none in common",
                ours.range(),
                peer.range()
            ),
        );
        report.advise(if peer.max < ours.min {
            format!(
                "The owlterm there is too old for this one.\n\n{}",
                update(host)
            )
        } else {
            "The owlterm there is too new for this one: update owlterm here.".to_owned()
        });
        return Ok(());
    };
    let both = format!("both speak {}", agreed.version);
    let lacks = |a: &Bootstrap, b: &Bootstrap| a.max < b.max || b.caps & !a.caps != 0;
    if lacks(&peer, &ours) {
        report.note(
            "protocol",
            format!("{both}, but the daemon is an older owlterm that lacks some features"),
        );
        report.older = true;
    } else if lacks(&ours, &peer) {
        report.note(
            "protocol",
            format!("{both}, but this owlterm is older and lacks some features of the daemon"),
        );
    } else {
        report.ok("protocol", both);
    }

    match client::welcome(conn, &peer).await {
        Ok(()) => report.ok("access", "the daemon lets this computer in"),
        Err(e) if e.is::<client::Refused>() => {
            report.failed("access", &e);
            // The daemon says so itself when it is only a matter of waiting.
            if e.to_string().ends_with(crate::daemon::WRONG_TOKEN) {
                report.advise(if env_token().is_some() {
                    "The token is the one in OWLTERM_TOKEN, which goes before the one from pairing.\n\
                     A daemon's own token is a new one after every start of it. Unset it to use the\n\
                     pairing."
                        .to_owned()
                } else {
                    format!(
                        "The daemon no longer knows this computer: it was removed there with\n\
                         `owlterm pair --remove`, or the daemon lost its list.\n\n{}",
                        pair_again(host, "")
                    )
                });
            }
        }
        Err(e) => return Err(e),
    }
    Ok(())
}

/// Installs the new owlterm there and has the daemon switch to it.
fn update(host: &Host) -> String {
    format!(
        "To update it: the first command installs this owlterm there, the second switches the\n\
         daemon to it and keeps its shells.\n\n\
         {}\n  ssh {} .local/bin/owlterm daemon reload",
        host.setup(),
        shell_word(&host.ssh)
    )
}

async fn dial(addr: SocketAddr, target: Option<Target>) -> Result<transport::Conn> {
    if let Some(target) = target {
        return transport::connect(&target).await;
    }
    // Trusts nothing, so it always ends with an error, but not the same one
    // if a daemon is there: that has to speak our protocol to get as far as
    // its certificate.
    transport::install_crypto_provider();
    let tls = rustls::ClientConfig::builder()
        .with_root_certificates(rustls::RootCertStore::empty())
        .with_no_client_auth();
    transport::dial(addr, tls).await?;
    anyhow::bail!("{addr} was trusted without a certificate")
}

/// Ends when there is no more hope for an answer from `addr`, with what the
/// network says about it. QUIC keeps that to itself, so this sends bytes of
/// its own, which a daemon ignores.
async fn silence(addr: SocketAddr) -> Silence {
    if transport::route(addr).is_none() {
        return Silence::NoRoute;
    }
    let start = tokio::time::Instant::now();
    if let Ok(e) = tokio::time::timeout(PATIENCE, complaint(addr)).await {
        let said = match e.kind() {
            ErrorKind::ConnectionRefused => Some(Silence::Closed),
            ErrorKind::HostUnreachable | ErrorKind::NetworkUnreachable => {
                Some(Silence::Unreachable)
            }
            _ => None,
        };
        if let Some(said) = said {
            tokio::time::sleep(LAST_CHANCE).await;
            return said;
        }
    }
    tokio::time::sleep_until(start + PATIENCE).await;
    // Only knocks: one that refuses is there as well.
    let ssh = SocketAddr::new(addr.ip(), 22);
    let knock = tokio::time::timeout(KNOCK, tokio::net::TcpStream::connect(ssh)).await;
    Silence::Nothing {
        ssh: match knock {
            Ok(Ok(_)) => true,
            Ok(Err(e)) => e.kind() == ErrorKind::ConnectionRefused,
            Err(_) => false,
        },
    }
}

/// The error that comes back for what is sent to `addr`, if one ever does.
async fn complaint(addr: SocketAddr) -> std::io::Error {
    let any = if addr.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    };
    let asked = async {
        let socket = tokio::net::UdpSocket::bind(any).await?;
        socket.connect(addr).await?;
        loop {
            socket.send(&[0]).await?;
            let mut answer = [0];
            let wait = Duration::from_millis(500);
            if let Ok(received) = tokio::time::timeout(wait, socket.recv(&mut answer)).await {
                received?;
            }
        }
    };
    let result: std::io::Result<std::convert::Infallible> = asked.await;
    match result {
        Err(e) => e,
        Ok(never) => match never {},
    }
}

fn describe(silence: Silence, addr: SocketAddr) -> String {
    let (ip, port) = (addr.ip(), addr.port());
    match silence {
        Silence::NoRoute => format!("this computer has no network that leads to {ip}"),
        Silence::Closed => {
            format!("{ip} is there, but says that nothing listens on UDP port {port}")
        }
        Silence::Unreachable => format!("the network says that {ip} cannot be reached"),
        Silence::Nothing { ssh: true } => {
            format!("{ip} is there, as its SSH port answers, but UDP port {port} does not")
        }
        Silence::Nothing { ssh: false } => {
            format!("nothing answers at {ip}, neither UDP port {port} nor the SSH port")
        }
    }
}

/// What to do about a silent address as far as it can be told from here.
/// `tried` says that ssh was, and did not get in.
fn from_here(host: &Host, silence: Silence, tried: bool) -> String {
    let port = host.addr.port();
    let look = if tried {
        String::new()
    } else {
        format!(
            "\n\nTo find out which it is, this logs in there with ssh and looks, without changing\n\
             anything:\n\n{}",
            host.doctor()
        )
    };
    match silence {
        Silence::NoRoute => {
            "Connect this computer to a network, or turn on the VPN that leads there.".to_owned()
        }
        Silence::Closed => format!(
            "Either no daemon runs there, or it listens on another address of that computer. A\n\
             firewall can answer like this too, but most don't. This starts a daemon if there is\n\
             none, and else finds the address it listens on:\n\n{}{look}",
            host.setup()
        ),
        Silence::Unreachable => format!(
            "The computer is off or asleep, or has another address now. Or it is on and its\n\
             firewall turns UDP port {port} away, as firewalld does. These look the same from here.\n\
             If the address is a new one, this finds it:\n\n{}{look}",
            host.setup()
        ),
        Silence::Nothing { ssh: true } => format!(
            "Most likely a firewall there keeps UDP port {port} closed. SSH gets through because it\n\
             is TCP.\n\n{}\n\n\
             From here a closed port looks the same whether or not a daemon runs behind it, and on\n\
             which address it listens.{look}",
            let_in(host, None)
        ),
        Silence::Nothing { ssh: false } => format!(
            "The computer is off or asleep, on a network this one does not reach, or has another\n\
             address now. If it is on, a firewall may keep both ports closed. If the address is a\n\
             new one and ssh finds it, this does too:\n\n{}{look}",
            host.setup()
        ),
    }
}

/// The rule that lets this computer in, for the firewall that is there or for
/// each it could be.
fn let_in(host: &Host, seen: Option<&Seen>) -> String {
    let from = seen
        .and_then(|seen| seen.ends)
        .map(|ends| ends.client)
        .or_else(|| transport::route(host.addr))
        .map_or_else(|| "YOUR-IP".to_owned(), |ip| ip.to_string());
    let rule = |firewall: Firewall| firewall.rule(&from, host.addr);
    match seen.and_then(|seen| seen.firewall) {
        Some(one) => format!("To let this computer in, run there:\n\n{}", rule(one)),
        None => format!(
            "To let this computer in, run there, with ufw:\n\n{}\n\nOr with firewalld:\n\n{}",
            rule(Firewall::Ufw),
            rule(Firewall::Firewalld)
        ),
    }
}

/// Reports what ssh saw, and what follows from it and from what came of the
/// connection.
fn there(host: &Host, seen: &Seen, reach: Reach, report: &mut Report) {
    if !seen.linux {
        report.note("ssh", "logged in, but it can only look around on Linux");
        if let Reach::None(silence) = reach {
            let advice = from_here(host, silence, true);
            report.advise(advice);
        }
        return;
    }
    let addr = host.addr;
    let answered = reach == Reach::Answered;
    let hears = |d: &&Daemon| d.hears(addr);
    // There may be several, on sockets of their own.
    let daemon = seen.daemons.iter().find(hears).or(seen.daemons.first());
    let Some(daemon) = daemon else {
        if answered {
            report.note(
                "daemon",
                format!("the one at {addr} is not of the user ssh logs in as"),
            );
            return;
        }
        report.failed("daemon", "none runs there for the user ssh logs in as");
        if seen.udp.iter().any(|at| at.port() == addr.port()) {
            report.advise(format!(
                "Something else there has UDP port {}: another program, or the daemon of another\n\
                 user. A daemon of yours needs another port or address.",
                addr.port()
            ));
        } else {
            report.advise(format!(
                "This starts one, and has it start again after a reboot where that is possible:\n\n{}",
                host.setup()
            ));
        }
        return;
    };

    report.ok("daemon", format!("runs there, pid {}", daemon.pid));
    let owlterm = shell_word(&daemon.file);
    let ssh = shell_word(&host.ssh);
    let places: Vec<String> = daemon.listens.iter().map(ToString::to_string).collect();
    let places = places.join(" and ");
    // Behind NAT the host does not know the address it is reached at.
    let foreign = !seen.ips.is_empty() && !seen.ips.contains(&addr.ip());
    // An address can go while a daemon listens on it, as when a router gives
    // the computer another one.
    let lost = |at: &SocketAddr| !at.ip().is_unspecified() && !seen.ips.contains(&at.ip());
    let stale = !seen.ips.is_empty() && daemon.listens.iter().all(lost);
    let restart = format!(
        "For that the daemon has to be started anew, which ends its shells:\n\n  \
         ssh {ssh} {owlterm} daemon stop\n{}",
        host.setup()
    );
    if answered {
        // Then it does not matter where: this one was reached.
        if !places.is_empty() {
            report.ok("listens", format!("on {places}"));
        }
    } else if daemon.listens.is_empty() {
        report.failed(
            "listens",
            "only for windows on that computer, not over QUIC",
        );
        report.advise(format!(
            "It was started with --no-quic, or its address was taken or missing then. It has to listen\n\
             where others reach it.\n{restart}"
        ));
    } else if daemon.listens.iter().all(|at| at.ip().is_loopback()) {
        report.failed(
            "listens",
            format!("on {places}, which only that computer reaches"),
        );
        report.advise(format!(
            "It has to listen where others reach it.\n{restart}"
        ));
    } else if stale {
        report.failed(
            "listens",
            format!("on {places}, an address that computer no longer has"),
        );
        report.advise(format!(
            "It has to listen on the address the computer has now.\n{restart}"
        ));
    } else if daemon.hears(addr) {
        report.ok("listens", format!("on {places}"));
        let blocked = match seen.firewall {
            Some(Firewall::Ufw) => "ufw is on there and most likely keeps",
            Some(Firewall::Firewalld) => "firewalld is on there and most likely keeps",
            None => "Most likely a firewall there, or one on the way, keeps",
        };
        report.advise(format!(
            "The daemon is fine, but nothing gets to it.\n{blocked} UDP port {} closed.\n\n{}",
            addr.port(),
            let_in(host, Some(seen))
        ));
    } else if foreign {
        report.failed(
            "listens",
            format!(
                "on {places}, and {} is not an address of its own",
                addr.ip()
            ),
        );
        report.advise(format!(
            "If the computer has a new address, this finds it:\n\n{}\n\n\
             If it is behind a router that has {}, the router has to pass UDP port {} on.",
            host.setup(),
            addr.ip(),
            addr.port()
        ));
    } else {
        report.failed("listens", format!("on {places}, not on {addr}"));
        report.advise(format!(
            "This has this computer use the address it listens on, if it gets there:\n\n{}\n\n\
             If not, it has to listen on {addr}.\n{restart}",
            host.setup()
        ));
    }

    match daemon.build {
        Build::Same => report.ok("version", "it runs the owlterm that is installed there"),
        Build::Other => {
            report.note(
                "version",
                "it still runs another owlterm than the one installed there",
            );
            report.advise(format!(
                "This switches the daemon to the installed owlterm and keeps its shells:\n\n  \
                 ssh {ssh} {owlterm} daemon reload"
            ));
        }
        Build::Gone => report.note(
            "version",
            format!("the owlterm it was started from is gone: {}", daemon.file),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::SshEnds;

    /// What is advised for a silent 192.0.2.222 when ssh sees a daemon that
    /// listens at `listens`, on a host that has the addresses `ips`.
    fn advice(listens: &str, ips: &[&str], firewall: Option<Firewall>) -> String {
        let host = Host {
            addr: "192.0.2.222:7271".parse().unwrap(),
            ssh: "server".into(),
        };
        let seen = Seen {
            linux: true,
            ends: SshEnds::parse("192.0.2.7 5 192.0.2.222 22"),
            daemons: vec![Daemon {
                pid: 5,
                file: "/home/a/.local/bin/owlterm".into(),
                build: Build::Same,
                listens: vec![listens.parse().unwrap()],
            }],
            udp: Vec::new(),
            ips: ips.iter().map(|ip| ip.parse().unwrap()).collect(),
            firewall,
        };
        let mut report = Report::default();
        let silence = Reach::None(Silence::Nothing { ssh: true });
        there(&host, &seen, silence, &mut report);
        report.advice.join("\n\n")
    }

    #[test]
    fn a_firewall_is_named_only_if_the_daemon_listens_where_it_should() {
        let ips = ["192.0.2.10", "192.0.2.222"];
        for listens in ["192.0.2.222:7271", "0.0.0.0:7271", "[::]:7271"] {
            let text = advice(listens, &ips, Some(Firewall::Ufw));
            assert!(
                text.ends_with("\n  sudo ufw allow from 192.0.2.7 to any port 7271 proto udp"),
                "{text}"
            );
            assert!(!text.contains("firewall-cmd"), "{text}");
        }
        let text = advice("192.0.2.222:7271", &ips, None);
        assert!(text.contains("ufw") && text.contains("firewall-cmd"));

        for (listens, ips) in [
            ("192.0.2.10:7271", &ips[..]),
            ("192.0.2.222:7000", &ips[..]),
            ("127.0.0.1:7271", &ips[..]),
            // The computer has another address than when the daemon started.
            ("192.0.2.222:7271", &["192.0.2.10"][..]),
            ("192.0.2.10:7271", &["192.0.2.10"][..]),
        ] {
            let text = advice(listens, ips, Some(Firewall::Ufw));
            assert!(!text.contains("sudo"), "{listens}: {text}");
            assert!(text.contains("\n  owlterm setup server"), "{text}");
        }
    }

    #[test]
    fn shells_are_ended_only_where_nothing_else_helps() {
        let stops = |listens, ips: &[&str]| {
            let text = advice(listens, ips, None);
            text.find("daemon stop")
                .map(|at| (at, text.find("owlterm setup")))
        };
        assert_eq!(stops("192.0.2.222:7271", &["192.0.2.222"]), None);
        assert_eq!(stops("192.0.2.10:7271", &["192.0.2.10"]), None);
        assert!(stops("192.0.2.222:7271", &["192.0.2.10"]).is_some());
        // First what keeps them, setup at the other address.
        let (stop, setup) = stops("192.0.2.10:7271", &["192.0.2.10", "192.0.2.222"]).unwrap();
        assert!(setup.unwrap() < stop);
    }
}
