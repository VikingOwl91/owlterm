//! Unix socket and QUIC transports. Both end up as a plain byte stream pair so
//! the daemon and clients speak the same framed protocol over either.

use std::net::SocketAddr;
#[cfg(target_os = "linux")]
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, ensure};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{UnixListener, UnixSocket, UnixStream};

use crate::proto::{Place, SessionId};

pub type BoxRead = Box<dyn AsyncRead + Send + Unpin>;
pub type BoxWrite = Box<dyn AsyncWrite + Send + Unpin>;

pub const ALPN: &[u8] = b"owlterm/1";
pub const DEFAULT_QUIC_ADDR: &str = "127.0.0.1:7271";
pub const QUIC_PORT: u16 = 7271;
pub const SERVER_NAME: &str = "localhost";

pub fn install_crypto_provider() {
    // Fails only if a provider is already installed, which is fine.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
}

/// The default daemon socket's name. It carries the protocol epoch, so a
/// daemon that newer clients cannot talk to keeps its own socket and its
/// panes, and a new one starts beside it.
pub fn socket_name() -> String {
    format!("owlterm-p{}.sock", crate::proto::MIN_PROTOCOL)
}

/// `$XDG_RUNTIME_DIR/owlterm`, falling back to `$TMPDIR/owlterm` on macOS
/// when it fits safely under the 104-byte `sun_path` limit, or `/tmp/owlterm-$UID`.
pub fn runtime_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR") {
        return PathBuf::from(dir).join("owlterm");
    }
    #[cfg(target_os = "macos")]
    if let Some(dir) = std::env::var_os("TMPDIR") {
        let candidate = PathBuf::from(dir).join("owlterm");
        if candidate.as_os_str().as_encoded_bytes().len() <= 70 {
            return candidate;
        }
    }
    fallback_dir()
}

/// Anyone can create this one first: see `vet`.
fn fallback_dir() -> PathBuf {
    PathBuf::from(format!("/tmp/owlterm-{}", uid()))
}

fn uid() -> u32 {
    // SAFETY: getuid cannot fail.
    unsafe { libc::getuid() }
}

/// Refuses a `path` in the fallback directory unless that is ours alone:
/// what is in it could be another user's, posing as our daemon.
fn vet(path: &Path) -> Result<()> {
    let fallback = fallback_dir();
    if path.starts_with(&fallback) {
        owned_by(&fallback, uid())?;
    }
    Ok(())
}

/// Whether `dir` is a directory, not a link to one, that belongs to user
/// `uid` and that nobody else can write to. One that is missing is not:
/// the next moment it could be anyone's.
fn owned_by(dir: &Path, uid: u32) -> Result<()> {
    let found = std::fs::symlink_metadata(dir).with_context(|| dir.display().to_string())?;
    ensure!(
        found.is_dir() && found.uid() == uid && found.mode() & 0o022 == 0,
        "{} is not a directory of yours alone; remove it or set XDG_RUNTIME_DIR",
        dir.display()
    );
    Ok(())
}

/// `$XDG_DATA_HOME/owlterm`, or `~/.local/share/owlterm`. Unlike the runtime
/// directory it survives a logout and a reboot, which the identity must.
pub fn data_dir() -> PathBuf {
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share")));
    match base {
        Some(base) => base.join("owlterm"),
        None => runtime_dir(),
    }
}

/// Where a daemon's files are kept. A `--socket` instance keeps everything
/// next to its socket, so one override moves the whole instance.
#[derive(Clone, Debug)]
pub struct Paths {
    pub socket: PathBuf,
    /// The directory of the identity and of the certificates trusted by
    /// `owlterm remote trust`.
    pub identity: PathBuf,
    pub cert: PathBuf,
    pub key: PathBuf,
    pub token: PathBuf,
}

impl Paths {
    /// The default socket keeps its identity in the data directory: the
    /// runtime directory is cleared at logout or reboot, and a client that
    /// trusts the identity would have to be told again.
    pub fn new(socket: Option<PathBuf>) -> Self {
        let usual = runtime_dir().join(socket_name());
        let socket = socket.unwrap_or_else(|| usual.clone());
        // By its path: a daemon that reloads names its socket, and must not
        // look for its identity elsewhere than before.
        let default = socket == usual;
        let dir = socket.parent().map(Path::to_path_buf).unwrap_or_default();
        let identity = if default { data_dir() } else { dir.clone() };
        Self {
            cert: identity.join("quic-cert.der"),
            key: identity.join("quic-key.der"),
            identity,
            token: dir.join("quic-token"),
            socket,
        }
    }

    /// The certificate a client pins for `addr`: the one trusted for it by
    /// `owlterm remote trust`, else this daemon's own.
    pub fn cert_for(&self, addr: SocketAddr) -> PathBuf {
        let trusted = self.trusted_path(addr);
        if trusted.exists() {
            trusted
        } else {
            self.cert.clone()
        }
    }

    /// Where the certificate trusted for `addr` is kept.
    pub fn trusted_path(&self, addr: SocketAddr) -> PathBuf {
        let name: String = addr
            .to_string()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect();
        self.identity.join("trusted").join(format!("{name}.der"))
    }

    /// Where the token that pairing with `addr` gave is kept.
    pub fn paired_token(&self, addr: SocketAddr) -> PathBuf {
        self.trusted_path(addr).with_extension("token")
    }

    /// The file with the token for `addr`: the one from `owlterm pair`, else
    /// this daemon's own.
    pub fn token_for(&self, addr: SocketAddr) -> PathBuf {
        let paired = self.paired_token(addr);
        if paired.exists() {
            paired
        } else {
            self.token.clone()
        }
    }

    /// The computers paired with this daemon.
    pub fn paired(&self) -> PathBuf {
        self.identity.join("paired")
    }

    /// The same paths from the root, good in any working directory.
    pub fn absolute(self) -> std::io::Result<Self> {
        Ok(Self {
            socket: std::path::absolute(self.socket)?,
            identity: std::path::absolute(self.identity)?,
            cert: std::path::absolute(self.cert)?,
            key: std::path::absolute(self.key)?,
            token: std::path::absolute(self.token)?,
        })
    }

    /// The lock a daemon holds from before it binds the socket until it
    /// exits.
    pub fn lock(&self) -> PathBuf {
        let mut name = self.socket.clone().into_os_string();
        name.push(".lock");
        name.into()
    }

    /// A private instance for one window, removed when its daemon exits.
    #[cfg(feature = "ui")]
    pub fn standalone() -> Self {
        let dir = runtime_dir().join(format!("window-{}", std::process::id()));
        Self::new(Some(dir.join("owlterm.sock")))
    }

    /// Creates the socket's directory as 0700 if it is missing. An existing
    /// directory is left alone: it may be shared, like /tmp, or not ours.
    /// Only the fallback directory has to be.
    pub fn ensure_dir(&self) -> Result<()> {
        let Some(dir) = self.socket.parent().filter(|d| !d.as_os_str().is_empty()) else {
            return Ok(());
        };
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .with_context(|| format!("creating {}", dir.display()))?;
        vet(dir)
    }
}

/// Listens on a new socket at `path` that only this user can connect to.
pub fn listen(path: &Path) -> Result<UnixListener> {
    let socket = UnixSocket::new_stream()?;
    #[cfg(target_os = "linux")]
    // Linux gives the file the mode its socket has. Set on the file, it
    // would come too late for someone quick.
    // SAFETY: fchmod on our own fd.
    if unsafe { libc::fchmod(socket.as_raw_fd(), 0o600) } < 0 {
        return Err(std::io::Error::last_os_error()).context("making the socket private");
    }
    let listener = socket
        .bind(path)
        .and_then(|()| socket.listen(1024))
        .with_context(|| format!("binding {}", path.display()))?;
    #[cfg(not(target_os = "linux"))]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("making {} private", path.display()))?;
    }
    Ok(listener)
}

pub fn write_private(path: &Path, data: &[u8]) -> Result<()> {
    use std::io::Write;
    let _ = std::fs::remove_file(path);
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("writing {}", path.display()))?;
    f.write_all(data)?;
    Ok(())
}

/// Where a client connects to.
#[derive(Clone, Debug)]
pub enum Target {
    Unix(PathBuf),
    Quic {
        addr: SocketAddr,
        cert: PathBuf,
        token: Option<String>,
        token_file: PathBuf,
    },
}

#[cfg_attr(not(feature = "ui"), allow(dead_code))]
impl Target {
    /// The daemon's address, over QUIC.
    pub fn addr(&self) -> Option<SocketAddr> {
        match self {
            Target::Quic { addr, .. } => Some(*addr),
            Target::Unix(_) => None,
        }
    }

    /// `session` of this daemon, for a window to show and mark as on `host`;
    /// None for one on a local socket.
    pub fn place(
        &self,
        session: Option<SessionId>,
        host: Option<String>,
    ) -> std::io::Result<Option<Place>> {
        let Target::Quic {
            addr,
            cert,
            token,
            token_file,
        } = self
        else {
            return Ok(None);
        };
        Ok(Some(Place {
            addr: *addr,
            cert: std::path::absolute(cert)?,
            token: token.clone(),
            token_file: std::path::absolute(token_file)?,
            session,
            host,
        }))
    }
}

impl From<Place> for Target {
    fn from(place: Place) -> Target {
        Target::Quic {
            addr: place.addr,
            cert: place.cert,
            token: place.token,
            token_file: place.token_file,
        }
    }
}

pub struct Conn {
    pub rd: BoxRead,
    pub wr: BoxWrite,
    /// Present for QUIC: the token to send in `Hello`, and the endpoint to
    /// drain on shutdown so the last frames are not lost.
    pub token: Option<String>,
    pub quic: Option<(quinn::Endpoint, quinn::Connection)>,
    /// The protocol of the session, once the handshake is done.
    pub agreed: Option<crate::proto::Agreed>,
}

impl Conn {
    /// Graceful close: finish our side and wait for the daemon to finish
    /// its side. Over QUIC the daemon then closes the connection; closing
    /// it from here instead would cost QUIC's closing period (3 PTO, about
    /// 80 ms even on loopback).
    pub async fn close(mut self) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        const PATIENCE: std::time::Duration = std::time::Duration::from_secs(1);
        let _ = self.wr.shutdown().await;
        if let Some((endpoint, conn)) = self.quic.take() {
            if tokio::time::timeout(PATIENCE, conn.closed()).await.is_err() {
                conn.close(0u32.into(), b"bye");
                endpoint.wait_idle().await;
            }
            return;
        }
        let mut sink = [0u8; 4096];
        let drain = async { while matches!(self.rd.read(&mut sink).await, Ok(n) if n > 0) {} };
        let _ = tokio::time::timeout(PATIENCE, drain).await;
    }
}

/// Where the socket of a connection to `addr` is bound: any local address
/// and port.
fn any_local(addr: SocketAddr) -> SocketAddr {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
    let ip = match addr {
        SocketAddr::V4(_) => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        SocketAddr::V6(_) => IpAddr::V6(Ipv6Addr::UNSPECIFIED),
    };
    SocketAddr::new(ip, 0)
}

/// Both ends of the connection that ssh made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SshEnds {
    pub client: std::net::IpAddr,
    pub server: std::net::IpAddr,
}

impl SshEnds {
    /// Reads an `SSH_CONNECTION`: `CLIENT PORT SERVER PORT`. None if other
    /// computers do not reach the server there, as through a tunnel.
    pub fn parse(connection: &str) -> Option<Self> {
        let words: Vec<&str> = connection.split_whitespace().collect();
        let ip = |at: usize| -> Option<std::net::IpAddr> {
            let ip: std::net::IpAddr = words.get(at)?.parse().ok()?;
            Some(ip.to_canonical())
        };
        let (client, server) = (ip(0)?, ip(2)?);
        (!server.is_loopback() && !server.is_unspecified()).then_some(Self { client, server })
    }
}

/// What to show after `--listen-quic`: `ip`, or else an address that stands
/// for one.
pub fn example_listen(ip: Option<std::net::IpAddr>) -> SocketAddr {
    let ip = ip.unwrap_or(std::net::Ipv4Addr::new(192, 0, 2, 10).into());
    SocketAddr::new(ip, QUIC_PORT)
}

/// The local address this machine reaches `addr` from now; None without a
/// network that leads there. Sends nothing: connecting a UDP socket only
/// looks up the route.
pub fn route(addr: SocketAddr) -> Option<std::net::IpAddr> {
    let socket = std::net::UdpSocket::bind(any_local(addr)).ok()?;
    socket.connect(addr).ok()?;
    Some(socket.local_addr().ok()?.ip())
}

/// Moves the connections of `endpoint`, all to `addr`, to a new socket. They
/// tell their peer at once, which answers to the new address from then on.
#[cfg_attr(not(feature = "ui"), allow(dead_code))]
pub fn rebind(endpoint: &quinn::Endpoint, addr: SocketAddr) -> std::io::Result<()> {
    endpoint.rebind(std::net::UdpSocket::bind(any_local(addr))?)
}

/// A QUIC connection to `addr`, whose certificate `tls` has to accept.
pub async fn dial(
    addr: SocketAddr,
    mut tls: rustls::ClientConfig,
) -> Result<(quinn::Endpoint, quinn::Connection)> {
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let quic_tls = quinn::crypto::rustls::QuicClientConfig::try_from(tls)?;
    let mut endpoint = quinn::Endpoint::client(any_local(addr))?;
    let mut client_cfg = quinn::ClientConfig::new(Arc::new(quic_tls));
    // quinn drops a connection after 30s of silence; an idle shell is silent.
    let mut transport = quinn::TransportConfig::default();
    transport.keep_alive_interval(Some(std::time::Duration::from_secs(10)));
    client_cfg.transport_config(Arc::new(transport));
    endpoint.set_default_client_config(client_cfg);
    let conn = endpoint.connect(addr, SERVER_NAME)?.await.map_err(|e| {
        let why = match e {
            quinn::ConnectionError::TimedOut => no_answer(addr),
            _ => format!("QUIC handshake with {addr}"),
        };
        anyhow::Error::new(e).context(why)
    })?;
    Ok((endpoint, conn))
}

/// UDP says nothing about why: a closed port and a firewall look the same.
fn no_answer(addr: SocketAddr) -> String {
    format!(
        "no answer from {addr}. Check on that computer that\n  \
         - its daemon runs and listens on this address: `owlterm pair` there names it, \
         and\n    `owlterm daemon stop` ends it, with its shells, to start it on another one\n  \
         - its firewall lets UDP port {} in; that SSH gets through does not show it, SSH \
         is TCP\n\
         `owlterm doctor --host {addr}` narrows it down",
        addr.port()
    )
}

pub async fn connect(target: &Target) -> Result<Conn> {
    match target {
        Target::Unix(path) => {
            vet(path)?;
            let stream = UnixStream::connect(path)
                .await
                .with_context(|| format!("connecting to {}", path.display()))?;
            let (rd, wr) = stream.into_split();
            Ok(Conn {
                rd: Box::new(rd),
                wr: Box::new(wr),
                token: None,
                quic: None,
                agreed: None,
            })
        }
        Target::Quic {
            addr,
            cert,
            token,
            token_file,
        } => {
            install_crypto_provider();
            let token = match token {
                Some(t) => t.clone(),
                None => {
                    vet(token_file)?;
                    std::fs::read_to_string(token_file)
                        .with_context(|| format!("reading token {}", token_file.display()))?
                        .trim()
                        .to_owned()
                }
            };
            vet(cert)?;
            let cert_der =
                std::fs::read(cert).with_context(|| format!("reading cert {}", cert.display()))?;
            let mut roots = rustls::RootCertStore::empty();
            roots.add(rustls::pki_types::CertificateDer::from(cert_der))?;
            let tls = rustls::ClientConfig::builder()
                .with_root_certificates(roots)
                .with_no_client_auth();
            let (endpoint, conn) = dial(*addr, tls).await?;
            // The server's accept_bi only fires once we write, and the
            // bootstrap header always goes first, so opening here is enough.
            let (send, recv) = conn.open_bi().await?;
            Ok(Conn {
                rd: Box::new(recv),
                wr: Box::new(send),
                token: Some(token),
                quic: Some((endpoint, conn)),
                agreed: None,
            })
        }
    }
}

pub fn hostname() -> Option<String> {
    let mut buf = [0u8; 256];
    // SAFETY: buf is writable for its length.
    if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } != 0 {
        return None;
    }
    let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    let host = std::str::from_utf8(&buf[..len]).ok()?.trim();
    (!host.is_empty()).then(|| host.to_owned())
}

/// The daemon's identity: an Ed25519 key and the self-signed certificate
/// made for it. Both stay next to the socket, so a restart presents the same
/// certificate and a client that pinned it keeps connecting. Returns the key,
/// the certificate's DER, and whether they were made just now.
fn identity(paths: &Paths) -> Result<(rcgen::KeyPair, Vec<u8>, bool)> {
    if let (Ok(key), Ok(cert)) = (std::fs::read(&paths.key), std::fs::read(&paths.cert))
        && let Ok(pair) = rcgen::KeyPair::try_from(key.as_slice())
    {
        return Ok((pair, cert, false));
    }
    let mut names = vec![SERVER_NAME.to_owned()];
    if let Some(host) = hostname() {
        names.push(host);
    }
    let pair = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519)?;
    let cert = rcgen::CertificateParams::new(names)?.self_signed(&pair)?;
    Ok((pair, cert.der().to_vec(), true))
}

/// A QUIC endpoint with the identity of `paths`, made on the first start and
/// kept after. Clients pin the certificate by reading the DER file, so no
/// verification is ever skipped; a changed key is refused by them.
pub fn quic_server(addr: SocketAddr, paths: &Paths) -> Result<quinn::Endpoint> {
    install_crypto_provider();
    let (pair, cert, fresh) = identity(paths)?;
    let cert = rustls::pki_types::CertificateDer::from(cert);
    let key_der = pair.serialize_der();
    let key = rustls::pki_types::PrivateKeyDer::Pkcs8(key_der.clone().into());

    let mut tls = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![cert.clone()], key)
        .map_err(|e| anyhow!("tls config: {e}"))?;
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let quic_tls = quinn::crypto::rustls::QuicServerConfig::try_from(tls)?;
    let cfg = quinn::ServerConfig::with_crypto(Arc::new(quic_tls));
    let endpoint =
        quinn::Endpoint::server(cfg, addr).with_context(|| format!("binding QUIC on {addr}"))?;
    // Not before the address is ours: the files may belong to the daemon
    // that has it. The certificate goes first, so a key on disk always has
    // its certificate beside it.
    if fresh {
        ensure_private_dir(&paths.identity)?;
        write_private(&paths.cert, &cert)?;
        write_private(&paths.key, &key_der)?;
    }
    Ok(endpoint)
}

/// Creates `dir` as 0700 if missing; an existing one must be ours alone.
pub fn ensure_private_dir(dir: &Path) -> Result<()> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .with_context(|| format!("creating {}", dir.display()))?;
    owned_by(dir, uid())
}

/// Trusts the certificate in `cert` for `addr`, the one `owlterm remote trust`
/// stores. Nothing is trusted on first use: the file is one the user copied
/// from the daemon's machine, and a handshake with it must succeed before it
/// is kept. Another certificate already trusted for `addr` is kept too, unless
/// `replace`. Returns the stored path and whether it was stored just now.
pub async fn trust(
    addr: SocketAddr,
    cert: &Path,
    paths: &Paths,
    replace: bool,
) -> Result<(PathBuf, bool)> {
    let der = std::fs::read(cert).with_context(|| format!("reading {}", cert.display()))?;
    let conn = connect(&Target::Quic {
        addr,
        cert: cert.to_path_buf(),
        token: Some(String::new()),
        token_file: paths.token.clone(),
    })
    .await
    .with_context(|| format!("{addr} does not answer with this certificate"))?;
    drop(conn);
    let path = paths.trusted_path(addr);
    if let Ok(old) = std::fs::read(&path) {
        if old == der {
            return Ok((path, false));
        }
        ensure!(
            replace,
            "{addr} is trusted with another certificate; pass --replace to trust this one"
        );
    }
    ensure_private_dir(path.parent().unwrap_or(Path::new(".")))?;
    // A token from pairing was for the daemon trusted before, not this one.
    let _ = std::fs::remove_file(paths.paired_token(addr));
    write_private(&path, &der)?;
    Ok((path, true))
}

pub fn random_hex() -> String {
    use rand::Rng;
    let bytes: [u8; 16] = rand::rng().random();
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Removes the file at `path` if it still holds `data`: another daemon in
/// the same directory may have put its own there.
pub fn remove_own(path: &Path, data: &[u8]) {
    if std::fs::read(path).is_ok_and(|found| found == data) {
        let _ = std::fs::remove_file(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn an_ssh_connection_names_the_server() {
        let server = |s| SshEnds::parse(s).map(|ends| ends.server.to_string());
        assert_eq!(
            server("192.0.2.7 50000 192.0.2.10 22").unwrap(),
            "192.0.2.10"
        );
        assert_eq!(
            server("2001:db8::7 5 2001:db8::10 22").unwrap(),
            "2001:db8::10"
        );
        for none in [
            "",
            "::1 5 ::1 22",
            "127.0.0.1 5 127.0.0.1 22",
            "a b fe80::1%eth0 22",
        ] {
            assert_eq!(server(none), None, "{none:?}");
        }
        assert_eq!(example_listen(None).port(), QUIC_PORT);
        assert!(DEFAULT_QUIC_ADDR.ends_with(&format!(":{QUIC_PORT}")));
    }

    #[test]
    fn the_fallback_directory_must_be_ours() {
        let base = std::env::temp_dir().join(format!("owlterm-vet-{}", std::process::id()));
        let dir = base.join("new/window");
        Paths::new(Some(dir.join("s"))).ensure_dir().unwrap();
        let parent = base.join("new");
        // Made on the way, and as private.
        for made in [&dir, &parent] {
            assert_eq!(std::fs::metadata(made).unwrap().mode() & 0o777, 0o700);
            owned_by(made, uid()).unwrap();
        }
        assert!(owned_by(&dir, uid() + 1).is_err(), "another user's");
        assert!(owned_by(&base.join("none"), uid()).is_err(), "missing");
        std::os::unix::fs::symlink(&dir, base.join("link")).unwrap();
        assert!(owned_by(&base.join("link"), uid()).is_err(), "a link");
        std::fs::write(base.join("file"), b"").unwrap();
        assert!(owned_by(&base.join("file"), uid()).is_err(), "a file");
        for mode in [0o720, 0o702] {
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(mode)).unwrap();
            assert!(owned_by(&dir, uid()).is_err(), "{mode:o}");
        }
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn the_default_socket_by_its_path_keeps_the_identity_where_it_is() {
        let usual = Paths::new(None);
        // As a daemon that reloads finds its files again.
        let named = Paths::new(Some(usual.socket.clone()));
        assert_eq!(named.identity, usual.identity);
        assert_eq!(named.cert, usual.cert);
        let other = Paths::new(Some("/elsewhere/s".into()));
        assert_eq!(other.identity, Path::new("/elsewhere"));
    }

    #[tokio::test]
    async fn a_socket_is_never_open_to_others() {
        let dir = std::env::temp_dir().join(format!("owlterm-listen-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("s");
        let _listener = listen(&path).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "{mode:o}");
        UnixStream::connect(&path).await.unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Completes the handshakes of `ep`, as the daemon's accept loop does.
    fn serve(ep: &quinn::Endpoint) {
        let ep = ep.clone();
        tokio::spawn(async move {
            while let Some(incoming) = ep.accept().await {
                tokio::spawn(async move {
                    let _ = incoming.await;
                });
            }
        });
    }

    fn pinned_client(addr: SocketAddr, cert: &Path, token: &Path) -> Target {
        Target::Quic {
            addr,
            cert: cert.to_path_buf(),
            token: Some("test".into()),
            token_file: token.to_path_buf(),
        }
    }

    #[tokio::test]
    async fn a_daemon_without_an_address_leaves_the_identity_of_the_other() {
        let dir = std::env::temp_dir().join(format!("owlterm-cert-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let paths = Paths::new(Some(dir.join("s")));
        let any = "127.0.0.1:0".parse().unwrap();
        let first = quic_server(any, &paths).unwrap();
        let (ours, our_key) = (
            std::fs::read(&paths.cert).unwrap(),
            std::fs::read(&paths.key).unwrap(),
        );
        assert!(quic_server(first.local_addr().unwrap(), &paths).is_err());
        assert_eq!(std::fs::read(&paths.cert).unwrap(), ours);
        assert_eq!(std::fs::read(&paths.key).unwrap(), our_key);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_restart_keeps_the_identity_and_a_pinned_client_reconnects() {
        let dir = std::env::temp_dir().join(format!("owlterm-restart-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let paths = Paths::new(Some(dir.join("s")));
        let any: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let first = quic_server(any, &paths).unwrap();
        serve(&first);
        let pin = dir.join("pinned.der");
        std::fs::copy(&paths.cert, &pin).unwrap();
        let target = pinned_client(first.local_addr().unwrap(), &pin, &paths.token);
        connect(&target).await.expect("before the restart");
        // The daemon goes; the next one starts from the same files.
        drop(first);
        let second = quic_server(any, &paths).unwrap();
        serve(&second);
        assert_eq!(
            std::fs::read(&pin).unwrap(),
            std::fs::read(&paths.cert).unwrap()
        );
        let target = pinned_client(second.local_addr().unwrap(), &pin, &paths.token);
        connect(&target).await.expect("after the restart");
        drop(second);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_changed_key_is_refused_by_a_client_that_trusts_the_old_one() {
        let dir = std::env::temp_dir().join(format!("owlterm-changed-{}", std::process::id()));
        for sub in ["a", "b"] {
            std::fs::create_dir_all(dir.join(sub)).unwrap();
        }
        let (a, b) = (
            Paths::new(Some(dir.join("a/s"))),
            Paths::new(Some(dir.join("b/s"))),
        );
        let any: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let server_a = quic_server(any, &a).unwrap();
        let server_b = quic_server(any, &b).unwrap();
        serve(&server_a);
        serve(&server_b);
        let pin = dir.join("pinned.der");
        std::fs::copy(&a.cert, &pin).unwrap();
        connect(&pinned_client(
            server_a.local_addr().unwrap(),
            &pin,
            &a.token,
        ))
        .await
        .expect("the trusted identity");
        let refused = connect(&pinned_client(
            server_b.local_addr().unwrap(),
            &pin,
            &a.token,
        ))
        .await;
        assert!(refused.is_err(), "a different key must not be accepted");
        drop((server_a, server_b));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn trust_stores_a_certificate_that_answers_and_keeps_the_one_trusted() {
        let dir = std::env::temp_dir().join(format!("owlterm-trust-{}", std::process::id()));
        for sub in ["server", "client"] {
            std::fs::create_dir_all(dir.join(sub)).unwrap();
        }
        let server_paths = Paths::new(Some(dir.join("server/s")));
        let any: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let server = quic_server(any, &server_paths).unwrap();
        serve(&server);
        let addr = server.local_addr().unwrap();
        let cert = dir.join("cert.der");
        std::fs::copy(&server_paths.cert, &cert).unwrap();
        let client = Paths::new(Some(dir.join("client/s")));

        let (path, stored) = trust(addr, &cert, &client, false).await.unwrap();
        assert!(stored);
        assert_eq!(path, client.trusted_path(addr));
        assert_eq!(client.cert_for(addr), path, "the trusted one is pinned");
        // The same certificate again is not stored anew.
        assert!(!trust(addr, &cert, &client, false).await.unwrap().1);
        // Another certificate for that address is refused unless replaced.
        std::fs::write(&path, b"another").unwrap();
        assert!(trust(addr, &cert, &client, false).await.is_err());
        assert!(trust(addr, &cert, &client, true).await.unwrap().1);
        assert_eq!(std::fs::read(&path).unwrap(), std::fs::read(&cert).unwrap());
        // Nothing is stored for an address that does not answer with it.
        let nobody = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let silent = nobody.local_addr().unwrap();
        drop(nobody);
        assert!(trust(silent, &cert, &client, false).await.is_err());
        assert!(!client.trusted_path(silent).exists());
        drop(server);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
