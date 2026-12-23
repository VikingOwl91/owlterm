//! `owlterm pair`: gives another computer access to this one's daemon with
//! a code that works once. The code names the address, the fingerprint of the
//! daemon's certificate and a secret. The other computer checks the
//! certificate against the fingerprint before it says the secret, and gets a
//! token of its own for it. Nothing is trusted without the code.

use std::io::{ErrorKind, Read};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail, ensure};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::WebPkiSupportedAlgorithms;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;
use tokio::io::AsyncWriteExt;

use crate::proto::{self, Bootstrap, Request};
use crate::transport::{self, Conn, Paths, Target};

/// How long a code works.
pub const LIFETIME: Duration = Duration::from_secs(5 * 60);

/// The start of a certificate's SHA-256. The daemon makes its certificate
/// itself, so posing as it takes a second preimage, 2^128 tries.
pub type Fingerprint = [u8; 16];
/// Only ever tried against a daemon, which stops an address that guesses.
pub type Secret = [u8; 10];

fn sha256(data: &[u8]) -> [u8; 32] {
    let digest = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, data);
    digest.as_ref().try_into().expect("SHA-256 has 32 bytes")
}

pub fn fingerprint(cert: &[u8]) -> Fingerprint {
    let mut print = Fingerprint::default();
    print.copy_from_slice(&sha256(cert)[..16]);
    print
}

/// The daemon's answer to `Request::PairCode`, or why there is none. Like
/// the requests, its shape and those below never change: they are read
/// before the two sides agree on a protocol.
pub type PairCodeReply = Result<NewCode, String>;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct NewCode {
    pub listen: SocketAddr,
    pub fingerprint: Fingerprint,
    pub secret: Secret,
}

/// What a computer sends after `Request::Pair`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct PairRequest {
    pub secret: Secret,
    /// What the server lists it as.
    pub name: String,
}

/// The computer's token, or why it gets none.
pub type PairReply = Result<String, String>;

/// The code that works now, if one does. There is one at a time.
#[derive(Default)]
pub struct Offer(Option<(Secret, Instant)>);

impl Offer {
    /// A new secret, in place of the one before.
    pub fn renew(&mut self, now: Instant) -> Secret {
        use rand::Rng;
        let secret = rand::rng().random();
        self.0 = Some((secret, now + LIFETIME));
        secret
    }

    /// Whether `secret` is the one that works. If so, it no longer does.
    pub fn redeem(&mut self, secret: &Secret, now: Instant) -> bool {
        let right = self
            .0
            .is_some_and(|(ours, until)| now < until && ours.ct_eq(secret).into());
        if right {
            self.0 = None;
        }
        right
    }
}

/// What a code says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Code {
    pub addr: SocketAddr,
    pub fingerprint: Fingerprint,
    pub secret: Secret,
}

/// Base 32 without the letters that look like digits (Crockford's).
const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
/// The first byte: the code's form, by the kind of address in it.
const FORM_V4: u8 = 1;
const FORM_V6: u8 = 2;
const CHECKSUM: usize = 2;

impl Code {
    /// Groups of eight characters. With an IPv4 address there are seven.
    pub fn encode(&self) -> String {
        let mut bytes = Vec::new();
        match self.addr.ip() {
            IpAddr::V4(ip) => {
                bytes.push(FORM_V4);
                bytes.extend(ip.octets());
            }
            IpAddr::V6(ip) => {
                bytes.push(FORM_V6);
                bytes.extend(ip.octets());
            }
        }
        bytes.extend(self.addr.port().to_be_bytes());
        bytes.extend(self.fingerprint);
        bytes.extend(self.secret);
        let sum = sha256(&bytes);
        bytes.extend(&sum[..CHECKSUM]);

        let mut text = String::new();
        for (i, c) in base32(&bytes).chars().enumerate() {
            if i > 0 && i % 8 == 0 {
                text.push('-');
            }
            text.push(c);
        }
        text
    }

    pub fn decode(text: &str) -> Result<Code> {
        let bytes = unbase32(text).context("this is not a pairing code")?;
        let damaged = "the pairing code is incomplete or mistyped";
        let (body, sum) = bytes
            .split_at_checked(bytes.len().saturating_sub(CHECKSUM))
            .context(damaged)?;
        ensure!(
            !body.is_empty() && sha256(body)[..CHECKSUM] == *sum,
            damaged
        );
        let (form, mut rest) = (body[0], &body[1..]);
        let mut take = |n: usize| -> Result<&[u8]> {
            let (head, tail) = rest.split_at_checked(n).context(damaged)?;
            rest = tail;
            Ok(head)
        };
        let ip: IpAddr = match form {
            FORM_V4 => Ipv4Addr::from(<[u8; 4]>::try_from(take(4)?)?).into(),
            FORM_V6 => Ipv6Addr::from(<[u8; 16]>::try_from(take(16)?)?).into(),
            _ => bail!("this pairing code is from a newer owlterm; update this one"),
        };
        let port = u16::from_be_bytes(take(2)?.try_into()?);
        let code = Code {
            addr: SocketAddr::new(ip, port),
            fingerprint: take(16)?.try_into()?,
            secret: take(10)?.try_into()?,
        };
        ensure!(rest.is_empty(), damaged);
        Ok(code)
    }
}

fn base32(bytes: &[u8]) -> String {
    let mut text = String::new();
    let (mut held, mut bits) = (0u32, 0);
    for byte in bytes {
        held = held << 8 | u32::from(*byte);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            text.push(char::from(ALPHABET[(held >> bits) as usize & 31]));
        }
    }
    if bits > 0 {
        text.push(char::from(ALPHABET[(held << (5 - bits)) as usize & 31]));
    }
    text
}

/// None for a character that is in no code. Dashes and blanks are skipped,
/// and letters taken for the digits they look like.
fn unbase32(text: &str) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    let (mut held, mut bits) = (0u32, 0);
    for c in text.chars().filter(|c| *c != '-' && !c.is_whitespace()) {
        let c = match c.to_ascii_uppercase() {
            'O' => '0',
            'I' | 'L' => '1',
            c => c,
        };
        let value = ALPHABET.iter().position(|a| char::from(*a) == c)?;
        held = held << 5 | value as u32;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            bytes.push((held >> bits) as u8);
        }
    }
    Some(bytes)
}

/// The computers that were paired with a daemon, in a file beside its
/// identity: a line each, with the hash of its token, when it was paired and
/// its name. The daemon reads it for every connection, so one that is removed
/// is refused from then on.
pub struct Paired(PathBuf);

struct Entry {
    hash: String,
    since: u64,
    name: String,
}

impl Paired {
    pub fn new(path: PathBuf) -> Self {
        Self(path)
    }

    fn read(&self) -> Result<Vec<Entry>> {
        let text = match std::fs::read_to_string(&self.0) {
            Ok(text) => text,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e).with_context(|| format!("reading {}", self.0.display())),
        };
        let entry = |line: &str| {
            let mut fields = line.split(' ');
            Some(Entry {
                hash: fields.next()?.to_owned(),
                since: fields.next()?.parse().ok()?,
                name: fields.next()?.to_owned(),
            })
        };
        text.lines()
            .map(|line| entry(line).with_context(|| format!("{} is damaged", self.0.display())))
            .collect()
    }

    /// Changes the list with nobody else changing it: the daemon adds to
    /// it, `owlterm pair --remove` takes away.
    fn change<T>(&self, change: impl FnOnce(&mut Vec<Entry>) -> T) -> Result<T> {
        transport::ensure_private_dir(self.0.parent().unwrap_or(Path::new(".")))?;
        let lock = std::fs::File::create(self.0.with_extension("lock"))?;
        lock.lock()?;
        let mut entries = self.read()?;
        let result = change(&mut entries);
        let text: String = entries
            .iter()
            .map(|e| format!("{} {} {}\n", e.hash, e.since, e.name))
            .collect();
        let new = self.0.with_extension("new");
        transport::write_private(&new, text.as_bytes())?;
        std::fs::rename(&new, &self.0)?;
        Ok(result)
    }

    /// Adds a computer. Returns its token, which is kept nowhere here, and
    /// the name it is listed as: its own, with a number if that is taken.
    pub fn add(&self, name: &str) -> Result<(String, String)> {
        let token = transport::random_hex();
        let hash = hex(&sha256(token.as_bytes()));
        let since = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let wanted = plain(name);
        let name = self.change(|entries| {
            let free = |name: &String| entries.iter().all(|e| e.name != *name);
            let name = std::iter::once(wanted.clone())
                .chain((2..).map(|n: u32| format!("{wanted}-{n}")))
                .find(free)
                .expect("some number is free");
            entries.push(Entry {
                hash,
                since,
                name: name.clone(),
            });
            name
        })?;
        Ok((token, name))
    }

    /// Whether `token` is a paired computer's.
    pub fn has(&self, token: &str) -> bool {
        let hash = hex(&sha256(token.as_bytes()));
        match self.read() {
            Ok(entries) => entries
                .iter()
                .any(|e| e.hash.as_bytes().ct_eq(hash.as_bytes()).into()),
            Err(e) => {
                eprintln!("owlterm daemon: paired computers: {e:#}");
                false
            }
        }
    }

    /// Whether there was a computer called `name` to remove.
    fn remove(&self, name: &str) -> Result<bool> {
        self.change(|entries| {
            let before = entries.len();
            entries.retain(|e| e.name != name);
            entries.len() < before
        })
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// `name` as it can go into the list and onto a screen: it is whatever the
/// other computer sent.
fn plain(name: &str) -> String {
    let name: String = name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        .take(64)
        .collect();
    if name.is_empty() {
        "computer".into()
    } else {
        name
    }
}

#[derive(clap::Args)]
pub struct PairArgs {
    /// The code that `owlterm pair` printed on the server; `-` reads it from
    /// standard input. Without one, this computer is the server: prints a
    /// code for another.
    code: Option<String>,
    /// The address the other computer reaches this one at (default: the one
    /// the daemon listens on).
    #[arg(long, value_name = "ADDR", conflicts_with_all = ["code", "list", "remove"])]
    address: Option<SocketAddr>,
    /// Trust the code's certificate although another one is trusted for its
    /// address.
    #[arg(long, requires = "code")]
    replace: bool,
    /// List the computers paired with this one.
    #[arg(long, conflicts_with_all = ["code", "remove"])]
    list: bool,
    /// Take away the access of the paired computer NAME.
    #[arg(long, value_name = "NAME", conflicts_with = "code")]
    remove: Option<String>,
}

pub async fn run(paths: &Paths, args: PairArgs) -> Result<()> {
    if args.list {
        let entries = Paired::new(paths.paired()).read()?;
        if entries.is_empty() {
            outln!("no computers are paired with this one");
        }
        for entry in entries {
            outln!("{}\tpaired {}", entry.name, ago(entry.since));
        }
        return Ok(());
    }
    if let Some(name) = args.remove {
        ensure!(
            Paired::new(paths.paired()).remove(&name)?,
            "no paired computer is called {name}; `owlterm pair --list` lists them"
        );
        outln!("removed {name}; windows it has open stay until they close");
        return Ok(());
    }
    match args.code {
        None => {
            let code = offer(&paths.socket, args.address).await?;
            outln!("On the other computer, run:\n");
            outln!("{CODE_LINE}{}\n", code.encode());
            outln!(
                "The code works once, in the next {} minutes, and gives a shell on this\n\
                 computer. It connects to {}; if the other computer reaches this one\n\
                 at another address, use --address.",
                LIFETIME.as_secs() / 60,
                code.addr
            );
        }
        Some(mut text) => {
            if text == "-" {
                text.clear();
                std::io::stdin().take(1024).read_to_string(&mut text)?;
            }
            let addr = redeem(paths, &Code::decode(&text)?, args.replace).await?;
            outln!("paired with {addr}. To open a session there:\n\n  owlterm --quic {addr}");
        }
    }
    Ok(())
}

/// The start of the line that has the code.
const CODE_LINE: &str = "  owlterm pair ";

/// The code in what `owlterm pair` printed on another computer.
pub fn code_in(printed: &str) -> Result<Code> {
    let text = printed
        .lines()
        .find_map(|line| line.strip_prefix(CODE_LINE))
        .context("no code")?;
    Code::decode(text)
}

fn ago(since: u64) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    match now.saturating_sub(since) / 86400 {
        0 => "in the last day".into(),
        1 => "1 day ago".into(),
        days => format!("{days} days ago"),
    }
}

/// Opens `request`, and fails if the daemon does not know pairing.
async fn ask(conn: &mut Conn, request: Request, place: &str) -> Result<()> {
    let mut opening = Bootstrap::OURS.encode().to_vec();
    opening.push(request as u8);
    conn.wr.write_all(&opening).await?;
    let peer = Bootstrap::read(&mut conn.rd).await?;
    ensure!(
        peer.caps & proto::CAP_PAIR != 0,
        "the daemon {place} is from before pairing: update owlterm there, then \
         `owlterm daemon reload`"
    );
    Ok(())
}

async fn new_code(conn: &mut Conn) -> Result<PairCodeReply> {
    ask(conn, Request::PairCode, "here").await?;
    proto::read_msg(&mut conn.rd)
        .await?
        .context("the daemon closed the connection")
}

/// The address the daemon on `socket` listens on. It says so with a code
/// only, so one that was made before no longer works.
pub async fn listens(socket: &Path) -> Result<SocketAddr> {
    let mut conn = transport::connect(&Target::Unix(socket.to_path_buf())).await?;
    let new = new_code(&mut conn).await?.map_err(|why| anyhow!(why))?;
    Ok(new.listen)
}

/// Has the daemon on `socket` make a code.
async fn offer(socket: &Path, address: Option<SocketAddr>) -> Result<Code> {
    let mut conn = match transport::connect(&Target::Unix(socket.to_path_buf())).await {
        Ok(conn) => conn,
        Err(e) if not_running(&e) => bail!(
            "no daemon is running here to pair with. Start one, then run `owlterm pair` again:\n\n\
             {}",
            how_to_listen()
        ),
        Err(e) => return Err(e.context("the daemon here does not answer")),
    };
    let new = new_code(&mut conn)
        .await?
        .map_err(|why| anyhow!("{why}. {}", restart_to_listen()))?;
    Ok(Code {
        addr: reachable(new.listen, address)?,
        fingerprint: new.fingerprint,
        secret: new.secret,
    })
}

/// Whether connecting failed because nobody listens on the socket.
fn not_running(e: &anyhow::Error) -> bool {
    e.downcast_ref::<std::io::Error>()
        .is_some_and(|e| matches!(e.kind(), ErrorKind::NotFound | ErrorKind::ConnectionRefused))
}

fn restart_to_listen() -> String {
    format!(
        "To have it reached from others, stop it, which ends its shells, and start it on \
         this computer's address:\n\n  owlterm daemon stop\n{}",
        how_to_listen()
    )
}

/// The command that starts a daemon other computers reach, with this one's
/// address: the one it was logged in to at, or the one it sends from.
fn how_to_listen() -> String {
    let ip = std::env::var("SSH_CONNECTION")
        .ok()
        .and_then(|c| transport::SshEnds::parse(&c))
        .map(|ends| ends.server)
        .or_else(|| own_address(false));
    let which = if ip.is_some() {
        "That is this computer's address as far as owlterm can tell. If the other computer\n\
         reaches it at another one, use that: an IP address with a port, not a host name."
    } else {
        "Put this computer's own address there: an IP address with a port, not a host name."
    };
    format!(
        "  owlterm daemon start --listen-quic {}\n\n{which}",
        transport::example_listen(ip)
    )
}

/// Where another computer finds a daemon that listens on `listen`: at
/// `asked`, if the user knows better.
fn reachable(listen: SocketAddr, asked: Option<SocketAddr>) -> Result<SocketAddr> {
    if let Some(asked) = asked {
        ensure!(
            !asked.ip().is_unspecified() && asked.port() != 0,
            "{asked} is not an address to connect to"
        );
        return Ok(asked);
    }
    ensure!(
        !listen.ip().is_loopback(),
        "the daemon listens on {listen}, which only this computer reaches. {}\n\n\
         If something forwards that port, give the address it is reached at with --address.",
        restart_to_listen()
    );
    if !listen.ip().is_unspecified() {
        return Ok(listen);
    }
    let ip = own_address(listen.is_ipv6())
        .context("this computer's address is not known; give it with --address")?;
    Ok(SocketAddr::new(ip, listen.port()))
}

/// The address this computer sends from. Connecting a UDP socket only picks
/// a route, nothing is sent; the targets are addresses for documentation.
fn own_address(v6: bool) -> Option<IpAddr> {
    let from = |bind: &str, to: &str| {
        let socket = UdpSocket::bind(bind).ok()?;
        socket.connect(to).ok()?;
        Some(socket.local_addr().ok()?.ip()).filter(|ip| !ip.is_loopback())
    };
    let v4 = || from("0.0.0.0:0", "192.0.2.1:9");
    if v6 {
        // Usually takes IPv4 too, and that is reached more often.
        v4().or_else(|| from("[::]:0", "[2001:db8::1]:9"))
    } else {
        v4()
    }
}

/// Pairs with the daemon a code is from: checks its certificate, trades the
/// secret for a token and keeps both for `--quic`. Returns the address.
pub async fn redeem(paths: &Paths, code: &Code, replace: bool) -> Result<SocketAddr> {
    let addr = code.addr;
    let (endpoint, quic) = transport::dial(addr, only(code.fingerprint)?)
        .await
        .map_err(|e| match e.downcast_ref::<quinn::ConnectionError>() {
            Some(quinn::ConnectionError::TransportError(_)) => {
                e.context(format!("{addr} is not the daemon this code is from"))
            }
            _ => e,
        })?;
    let cert = quic
        .peer_identity()
        .and_then(|id| id.downcast::<Vec<CertificateDer>>().ok())
        .and_then(|chain| chain.first().cloned())
        .context("the daemon showed no certificate")?;

    // All that can fail here goes before the secret, which works once.
    let trusted = paths.trusted_path(addr);
    if std::fs::read(&trusted).is_ok_and(|old| old != *cert) {
        ensure!(
            replace,
            "{addr} is trusted with another certificate; pass --replace to trust this one"
        );
    }
    transport::ensure_private_dir(trusted.parent().unwrap_or(Path::new(".")))?;

    let (send, recv) = quic.open_bi().await?;
    let mut conn = Conn {
        rd: Box::new(recv),
        wr: Box::new(send),
        token: None,
        quic: Some((endpoint, quic)),
        agreed: None,
    };
    ask(&mut conn, Request::Pair, &format!("at {addr}")).await?;
    let request = PairRequest {
        secret: code.secret,
        name: transport::hostname().unwrap_or_default(),
    };
    proto::write_msg(&mut conn.wr, &request).await?;
    let reply = proto::read_msg::<_, PairReply>(&mut conn.rd)
        .await?
        .context("the daemon closed the connection")?;
    let token = reply.map_err(|why| anyhow!("not paired: {why}"))?;
    conn.close().await;
    transport::write_private(&trusted, &cert)?;
    transport::write_private(&paths.paired_token(addr), token.as_bytes())?;
    Ok(addr)
}

/// A TLS client that takes the certificate with this fingerprint and no
/// other.
fn only(fingerprint: Fingerprint) -> Result<rustls::ClientConfig> {
    transport::install_crypto_provider();
    let provider =
        rustls::crypto::CryptoProvider::get_default().context("no crypto provider installed")?;
    let verifier = Only {
        fingerprint,
        algorithms: provider.signature_verification_algorithms,
    };
    Ok(rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth())
}

#[derive(Debug)]
struct Only {
    fingerprint: Fingerprint,
    algorithms: WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for Only {
    fn verify_server_cert(
        &self,
        cert: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        if fingerprint(cert).ct_eq(&self.fingerprint).into() {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::CertificateError::ApplicationVerificationFailure.into())
        }
    }

    // Anyone can show the certificate; these prove that the daemon has the
    // key for it.
    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code(addr: &str) -> Code {
        Code {
            addr: addr.parse().unwrap(),
            fingerprint: fingerprint(b"a certificate"),
            secret: *b"0123456789",
        }
    }

    #[test]
    fn a_code_says_what_went_into_it() {
        for (addr, groups) in [("192.0.2.10:7271", 7), ("[2001:db8::1]:7271", 10)] {
            let code = code(addr);
            let text = code.encode();
            assert_eq!(text.split('-').count(), groups, "{text}");
            assert_eq!(Code::decode(&text).unwrap(), code);
            // As typed by hand, or pasted from two lines.
            let typed = text.to_lowercase().replace('0', "o").replace('1', "l");
            assert_eq!(Code::decode(&typed.replace('-', " \n")).unwrap(), code);
        }
    }

    #[test]
    fn a_damaged_code_is_refused() {
        let text = code("192.0.2.10:7271").encode();
        for at in (0..text.len()).filter(|at| text.as_bytes()[*at] != b'-') {
            let other = if text.as_bytes()[at] == b'7' {
                "8"
            } else {
                "7"
            };
            let mut wrong = text.clone();
            wrong.replace_range(at..=at, other);
            assert!(Code::decode(&wrong).is_err(), "{wrong}");
            assert!(Code::decode(&text[..at]).is_err(), "{}", &text[..at]);
        }
        for text in ["", "-", "hello!", &format!("{text}{text}")] {
            assert!(Code::decode(text).is_err(), "{text}");
        }
    }

    #[test]
    fn a_secret_works_once_and_not_for_long() {
        let (mut offer, now) = (Offer::default(), Instant::now());
        assert!(!offer.redeem(&Secret::default(), now), "none was made");
        let secret = offer.renew(now);
        let mut wrong = secret;
        wrong[9] ^= 1;
        assert!(!offer.redeem(&wrong, now));
        assert!(offer.redeem(&secret, now), "after a wrong one");
        assert!(!offer.redeem(&secret, now), "twice");
        let secret = offer.renew(now);
        assert!(!offer.redeem(&secret, now + LIFETIME), "expired");
        let old = offer.renew(now);
        let new = offer.renew(now);
        assert!(!offer.redeem(&old, now), "replaced");
        assert!(offer.redeem(&new, now));
    }

    #[test]
    fn a_removed_computer_loses_its_token_and_no_other_does() {
        let dir = std::env::temp_dir().join(format!("owlterm-paired-{}", std::process::id()));
        let paired = Paired::new(dir.join("paired"));
        assert!(!paired.has(""), "nobody is paired");
        let (one, first) = paired.add("laptop").unwrap();
        let (two, second) = paired.add("laptop").unwrap();
        assert_eq!((first.as_str(), second.as_str()), ("laptop", "laptop-2"));
        // What another computer calls itself cannot forge a line.
        let (_, odd) = paired.add("a b\nc\x1b[1m").unwrap();
        assert_eq!(odd, "abc1m");
        assert_eq!(paired.add("\n").unwrap().1, "computer");
        assert!(paired.has(&one) && paired.has(&two));
        assert!(!paired.has("") && !paired.has(&one[1..]));
        let kept = std::fs::read_to_string(dir.join("paired")).unwrap();
        assert!(!kept.contains(&one), "only its hash is kept");

        assert!(paired.remove("laptop").unwrap());
        assert!(!paired.remove("laptop").unwrap());
        assert!(!paired.has(&one) && paired.has(&two));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_address_in_a_code_is_one_to_connect_to() {
        let at = |s: &str| s.parse::<SocketAddr>().unwrap();
        let (here, lan) = (at("127.0.0.1:7271"), at("192.0.2.10:7271"));
        assert_eq!(reachable(lan, None).unwrap(), lan);
        assert!(reachable(here, None).is_err());
        assert_eq!(reachable(here, Some(lan)).unwrap(), lan);
        assert!(reachable(lan, Some(at("0.0.0.0:7271"))).is_err());
    }
}
