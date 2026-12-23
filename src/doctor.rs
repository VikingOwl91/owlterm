//! `owlterm doctor`: checks on this machine that a window and its daemon
//! need before they can reach each other: the socket, the certificate, the
//! token and the protocol range. All checks are local. `--host` would ask the
//! same questions of a daemon elsewhere, and is not built yet.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use crate::client;
use crate::proto::{Bootstrap, Request, Status};
use crate::transport::Paths;

/// What the local daemon said to a `Status` request, or why it did not.
type Answer = Result<(Bootstrap, Status), String>;

/// One line of the report: `Ok` with what was found, `Err` with what is
/// wrong and what to do about it.
struct Check {
    name: &'static str,
    outcome: Result<String, String>,
}

/// Runs every check, prints one line each, and returns whether all passed.
pub async fn run(paths: &Paths) -> bool {
    let answer = client::control(&paths.socket, Request::Status)
        .await
        .map_err(|e| format!("{e:#}"));
    let checks = [
        socket_check(paths, &answer),
        certificate_check(&paths.cert),
        token_check(paths),
        protocol_check(&answer),
    ];
    for check in &checks {
        match &check.outcome {
            Ok(found) => outln!("ok      {:<12} {found}", check.name),
            Err(problem) => outln!("failed  {:<12} {problem}", check.name),
        }
    }
    checks.iter().all(|check| check.outcome.is_ok())
}

fn socket_check(paths: &Paths, answer: &Answer) -> Check {
    let outcome = match answer {
        Ok((_, status)) => Ok(format!(
            "daemon at {} answers with {} and {}",
            paths.socket.display(),
            plural(status.panes, "pane"),
            plural(status.windows, "window"),
        )),
        Err(e) => Err(format!(
            "no daemon answers: {e}. Start one with `owlterm daemon start`."
        )),
    };
    Check {
        name: "socket",
        outcome,
    }
}

fn plural(count: u32, noun: &str) -> String {
    format!("{count} {noun}{}", if count == 1 { "" } else { "s" })
}

/// The certificate the daemon with these paths writes: in its data directory
/// for the default socket, beside the socket for one given with `--socket`.
fn certificate_check(cert: &Path) -> Check {
    let outcome = match std::fs::read(cert) {
        Err(e) => Err(format!(
            "no certificate at {}: {e}. The daemon writes it when it listens over QUIC.",
            cert.display()
        )),
        Ok(der) => {
            // The same test a client applies when it pins the certificate.
            let mut roots = rustls::RootCertStore::empty();
            match roots.add(rustls::pki_types::CertificateDer::from(der.clone())) {
                Ok(()) => Ok(format!(
                    "{} is a certificate of {} bytes that clients can pin",
                    cert.display(),
                    der.len()
                )),
                Err(e) => Err(format!(
                    "{} is not a certificate clients can pin: {e}",
                    cert.display()
                )),
            }
        }
    };
    Check {
        name: "certificate",
        outcome,
    }
}

fn token_check(paths: &Paths) -> Check {
    let outcome = token_problem(&paths.token).map_or_else(
        || {
            Ok(format!(
                "{} holds a token, readable only by you",
                paths.token.display()
            ))
        },
        Err,
    );
    Check {
        name: "token",
        outcome,
    }
}

/// Why the token file at `path` cannot be used, if it cannot.
fn token_problem(path: &Path) -> Option<String> {
    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(e) => {
            return Some(format!(
                "no token at {}: {e}. The daemon writes it when it listens over QUIC.",
                path.display()
            ));
        }
    };
    let mode = meta.permissions().mode() & 0o777;
    if mode & 0o077 != 0 {
        return Some(format!(
            "{} is readable by others (mode {mode:o}); make it private with `chmod 600`",
            path.display()
        ));
    }
    match std::fs::read_to_string(path) {
        Err(e) => Some(format!("cannot read the token at {}: {e}", path.display())),
        Ok(text) if text.trim().is_empty() => Some(format!(
            "the token at {} is empty; restart the daemon to make a new one",
            path.display()
        )),
        Ok(_) => None,
    }
}

fn protocol_check(answer: &Answer) -> Check {
    let ours = Bootstrap::OURS;
    let outcome = match answer {
        Err(_) => Err(format!(
            "not compared, as no daemon answered; this owlterm speaks {}",
            ours.range()
        )),
        Ok((peer, _)) => match ours.agree(peer) {
            Some(agreed) => Ok(format!(
                "this owlterm speaks {}, the daemon {}; they use {}",
                ours.range(),
                peer.range(),
                agreed.version
            )),
            None => Err(format!(
                "this owlterm speaks {}, the daemon {}: no version in common. Update the older one.",
                ours.range(),
                peer.range()
            )),
        },
    };
    Check {
        name: "protocol",
        outcome,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::{MIN_PROTOCOL, PROTOCOL};
    use crate::transport;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// A fresh directory for one test, so the tests can run side by side.
    fn scratch(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("owlterm-doctor-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A daemon that answers one `Status` request with `peer` as its header.
    fn fake_daemon(socket: &Path, peer: Bootstrap) -> tokio::task::JoinHandle<()> {
        let listener = transport::listen(socket).unwrap();
        tokio::spawn(async move {
            let (mut conn, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 17];
            conn.read_exact(&mut request).await.unwrap();
            conn.write_all(&peer.encode()).await.unwrap();
            Status {
                panes: 2,
                windows: 1,
            }
            .write(&mut conn)
            .await
            .unwrap();
        })
    }

    fn private_file(path: &Path, data: &[u8]) {
        std::fs::write(path, data).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    fn answer_from(peer: Bootstrap) -> Answer {
        Ok((
            peer,
            Status {
                panes: 0,
                windows: 0,
            },
        ))
    }

    #[tokio::test]
    async fn the_socket_is_ok_when_a_daemon_answers() {
        let dir = scratch("socket-ok");
        let paths = Paths::new(Some(dir.join("s")));
        let daemon = fake_daemon(&paths.socket, Bootstrap::OURS);
        let answer = client::control(&paths.socket, Request::Status)
            .await
            .map_err(|e| format!("{e:#}"));
        let check = socket_check(&paths, &answer);
        daemon.await.unwrap();
        assert!(check.outcome.is_ok(), "{:?}", check.outcome);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn the_socket_fails_without_a_daemon() {
        let dir = scratch("socket-missing");
        let paths = Paths::new(Some(dir.join("s")));
        let answer = client::control(&paths.socket, Request::Status)
            .await
            .map_err(|e| format!("{e:#}"));
        let check = socket_check(&paths, &answer);
        assert!(check.outcome.is_err(), "{:?}", check.outcome);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_certificate_is_ok_when_it_can_be_pinned() {
        let dir = scratch("cert-ok");
        let paths = Paths::new(Some(dir.join("s")));
        let key = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
        private_file(&paths.cert, key.cert.der());
        assert!(certificate_check(&paths.cert).outcome.is_ok());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_default_daemon_keeps_its_certificate_in_the_data_directory() {
        // Only where the paths are worked out: nothing is written there.
        let paths = Paths::new(None);
        assert_eq!(paths.cert, transport::data_dir().join("quic-cert.der"));
        assert_eq!(paths.key, transport::data_dir().join("quic-key.der"));
        let beside = Paths::new(Some(scratch("cert-beside").join("s")));
        assert_eq!(beside.cert.parent(), beside.socket.parent());
        std::fs::remove_dir_all(beside.socket.parent().unwrap()).unwrap();
    }

    #[test]
    fn the_certificate_fails_when_missing_or_garbage() {
        let dir = scratch("cert-bad");
        let paths = Paths::new(Some(dir.join("s")));
        assert!(certificate_check(&paths.cert).outcome.is_err(), "missing");
        private_file(&paths.cert, b"not a certificate");
        assert!(certificate_check(&paths.cert).outcome.is_err(), "garbage");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_token_is_ok_when_private_and_present() {
        let dir = scratch("token-ok");
        let paths = Paths::new(Some(dir.join("s")));
        private_file(&paths.token, b"0123abcd\n");
        assert!(token_check(&paths).outcome.is_ok());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_token_fails_when_missing_empty_or_readable_by_others() {
        let dir = scratch("token-bad");
        let paths = Paths::new(Some(dir.join("s")));
        assert!(token_check(&paths).outcome.is_err(), "missing");
        private_file(&paths.token, b" \n");
        assert!(token_check(&paths).outcome.is_err(), "empty");
        private_file(&paths.token, b"0123abcd");
        std::fs::set_permissions(&paths.token, std::fs::Permissions::from_mode(0o644)).unwrap();
        let check = token_check(&paths);
        assert!(check.outcome.is_err(), "{:?}", check.outcome);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn the_protocol_is_ok_when_the_ranges_overlap() {
        let dir = scratch("protocol-ok");
        let paths = Paths::new(Some(dir.join("s")));
        let daemon = fake_daemon(&paths.socket, Bootstrap::OURS);
        let answer = client::control(&paths.socket, Request::Status)
            .await
            .map_err(|e| format!("{e:#}"));
        daemon.await.unwrap();
        let check = protocol_check(&answer);
        assert!(check.outcome.is_ok(), "{:?}", check.outcome);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_protocol_fails_when_the_ranges_are_apart() {
        let older = Bootstrap {
            min: 1,
            max: MIN_PROTOCOL - 1,
            caps: 0,
        };
        assert!(protocol_check(&answer_from(older)).outcome.is_err());
        let newer = Bootstrap {
            min: PROTOCOL + 1,
            max: PROTOCOL + 3,
            caps: 0,
        };
        assert!(protocol_check(&answer_from(newer)).outcome.is_err());
        assert!(protocol_check(&Err("no daemon".into())).outcome.is_err());
    }
}
