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

pub type BoxRead = Box<dyn AsyncRead + Send + Unpin>;
pub type BoxWrite = Box<dyn AsyncWrite + Send + Unpin>;

pub const ALPN: &[u8] = b"owlterm/1";
pub const DEFAULT_QUIC_ADDR: &str = "127.0.0.1:7271";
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

#[derive(Clone, Debug)]
pub struct Paths {
    pub socket: PathBuf,
    pub cert: PathBuf,
    pub token: PathBuf,
}

impl Paths {
    /// Everything lives next to the socket, so one `--socket` override moves
    /// the whole daemon instance.
    pub fn new(socket: Option<PathBuf>) -> Self {
        let socket = socket.unwrap_or_else(|| runtime_dir().join(socket_name()));
        let dir = socket.parent().map(Path::to_path_buf).unwrap_or_default();
        Self {
            cert: dir.join("quic-cert.der"),
            token: dir.join("quic-token"),
            socket,
        }
    }

    /// The same paths from the root, good in any working directory.
    pub fn absolute(self) -> std::io::Result<Self> {
        Ok(Self {
            socket: std::path::absolute(self.socket)?,
            cert: std::path::absolute(self.cert)?,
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
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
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
            let mut tls = rustls::ClientConfig::builder()
                .with_root_certificates(roots)
                .with_no_client_auth();
            tls.alpn_protocols = vec![ALPN.to_vec()];
            let quic_tls = quinn::crypto::rustls::QuicClientConfig::try_from(tls)?;
            let bind: SocketAddr = if addr.is_ipv6() {
                "[::]:0"
            } else {
                "0.0.0.0:0"
            }
            .parse()?;
            let mut endpoint = quinn::Endpoint::client(bind)?;
            let mut client_cfg = quinn::ClientConfig::new(Arc::new(quic_tls));
            // quinn drops a connection after 30s of silence; an idle shell is silent.
            let mut transport = quinn::TransportConfig::default();
            transport.keep_alive_interval(Some(std::time::Duration::from_secs(10)));
            client_cfg.transport_config(Arc::new(transport));
            endpoint.set_default_client_config(client_cfg);
            let conn = endpoint
                .connect(*addr, SERVER_NAME)?
                .await
                .with_context(|| format!("QUIC handshake with {addr}"))?;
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

fn hostname() -> Option<String> {
    let mut buf = [0u8; 256];
    // SAFETY: buf is writable for its length.
    if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } != 0 {
        return None;
    }
    let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    let host = std::str::from_utf8(&buf[..len]).ok()?.trim();
    (!host.is_empty()).then(|| host.to_owned())
}

/// A fresh self-signed cert per daemon start. Clients pin it by reading the
/// DER file, so no verification is ever skipped. Returns what is in that
/// file as well.
pub fn quic_server(addr: SocketAddr, paths: &Paths) -> Result<(quinn::Endpoint, Vec<u8>)> {
    install_crypto_provider();
    let mut names = vec![SERVER_NAME.to_owned()];
    if let Some(host) = hostname() {
        names.push(host);
    }
    let ck = rcgen::generate_simple_self_signed(names)?;
    let cert = ck.cert.der().clone();
    let key = rustls::pki_types::PrivateKeyDer::Pkcs8(ck.signing_key.serialize_der().into());

    let mut tls = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![cert.clone()], key)
        .map_err(|e| anyhow!("tls config: {e}"))?;
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let quic_tls = quinn::crypto::rustls::QuicServerConfig::try_from(tls)?;
    let cfg = quinn::ServerConfig::with_crypto(Arc::new(quic_tls));
    let endpoint =
        quinn::Endpoint::server(cfg, addr).with_context(|| format!("binding QUIC on {addr}"))?;
    // Not before the address is ours: the file may belong to the daemon
    // that has it.
    write_private(&paths.cert, &cert)?;
    Ok((endpoint, cert.to_vec()))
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

    #[tokio::test]
    async fn a_daemon_without_an_address_leaves_the_certificate_of_the_other() {
        let dir = std::env::temp_dir().join(format!("owlterm-cert-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let paths = Paths::new(Some(dir.join("s")));
        let any = "127.0.0.1:0".parse().unwrap();
        let (first, ours) = quic_server(any, &paths).unwrap();
        assert!(quic_server(first.local_addr().unwrap(), &paths).is_err());
        assert_eq!(std::fs::read(&paths.cert).unwrap(), ours);
        // Nor does one remove what another wrote.
        let (_second, theirs) = quic_server(any, &paths).unwrap();
        remove_own(&paths.cert, &ours);
        assert!(paths.cert.exists());
        remove_own(&paths.cert, &theirs);
        assert!(!paths.cert.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
