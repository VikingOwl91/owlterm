//! `owlterm setup [USER@]HOST`: all it takes to open windows on another
//! machine, from here and over SSH: installs the headless build there, starts
//! its daemon, pairs with it, and checks that QUIC gets through. SSH vouches
//! for the pairing code, so nobody has to copy it.
//!
//! The daemon listens on the one address that ssh reached, not on all: who is
//! paired has a shell. A firewall is never changed, only named.

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use clap::Args;

use crate::deploy::{self, DeployArgs, Installed, sh_quote, shell_word};
use crate::transport::{self, Paths, Target};
use crate::{client, pair};

/// How long an address gets to answer. In one that does, all of it takes a
/// few round trips.
const PATIENCE: Duration = Duration::from_secs(8);
/// What the start script says of a user whose programs do not outlive the
/// login.
const NO_LINGER: &str = "owlterm-setup: no linger";

#[derive(Args)]
pub struct SetupArgs {
    #[command(flatten)]
    deploy: DeployArgs,
    /// The IP address this computer reaches HOST at [default: the one ssh
    /// reached]. For a server behind NAT, or an ssh that goes through a
    /// jump host.
    #[arg(long, value_name = "IP")]
    address: Option<IpAddr>,
}

pub async fn run(paths: &Paths, args: SetupArgs) -> Result<()> {
    let installed = deploy::install(&args.deploy)?;
    let host = &installed.destination;
    let owlterm = shell_word(&installed.path);

    let here = installed.ends.map(|ends| ends.server);
    let (Some(listen), Some(reach)) = (here.or(args.address), args.address.or(here)) else {
        bail!(
            "ssh reached {host} through a tunnel, which QUIC does not use: give the IP \
             address of {host} with --address"
        );
    };
    let listen = SocketAddr::new(listen, transport::QUIC_PORT);
    let reach = SocketAddr::new(reach, transport::QUIC_PORT);

    let said = deploy::on_host(host, &start_script(&installed.path, listen))
        .with_context(|| format!("starting the daemon on {host}"))?;
    let running = said
        .lines()
        .any(|l| l.starts_with("daemon already running"));
    if running {
        outln!("a daemon was already running there and stays as it is");
    } else {
        outln!("started its daemon on {listen}");
    }

    let addr = if gets_in(paths, reach).await {
        outln!("this computer was already paired with it");
        reach
    } else {
        // Its errors are on the screen already: they come from ssh's stderr.
        let printed = deploy::on_host(host, &format!("{} pair", sh_quote(&installed.path)))
            .with_context(|| {
                format!("{host} gave no pairing code. Once that is mended there, run `owlterm setup {host}` again")
            })?;
        let code = pair::code_in(&printed).context("no pairing code in the host's answer")?;
        let addr = redeem(paths, &installed, code, reach).await?;
        ensure!(
            gets_in(paths, addr).await,
            "paired with {addr}, but it does not let this computer in: `owlterm ctl --quic \
             {addr} list` says why"
        );
        outln!("paired with it at {addr}, and the connection works");
        addr
    };
    hosts::remember(paths, host, addr)?;

    outln!(
        "\nOpen a session there with:\n\n  owlterm --quic {}",
        shell_word(host)
    );
    if running && installed.replaced {
        outln!(
            "\nThe daemon there still runs the owlterm it was started from. This switches it to\n\
             the new one and keeps its shells:\n\n  ssh {host} {owlterm} daemon reload"
        );
    }
    if said.lines().any(|l| l == NO_LINGER) {
        outln!(
            "\nOnce you are logged out of {host}, systemd there removes the daemon's socket, and\n\
             on some systems ends the daemon. This keeps both:\n\n  ssh {host} loginctl enable-linger"
        );
    }
    Ok(())
}

/// Starts the daemon as from a login, for the PATH its shells inherit.
fn start_script(path: &str, listen: SocketAddr) -> String {
    let start = format!("{} daemon start --listen-quic {listen}", sh_quote(path));
    let start = sh_quote(&start);
    format!(
        r#"case "$SHELL" in
*/sh|*/bash|*/zsh|*/fish|*/dash|*/ksh) "$SHELL" -l -c {start} ;;
*) sh -c {start} ;;
esac || exit
if [ "$(loginctl show-user "$(id -un)" -p Linger --value 2>/dev/null)" = no ]; then
echo {}
fi"#,
        sh_quote(NO_LINGER)
    )
}

/// Whether the daemon at `addr` takes this computer as it is now.
async fn gets_in(paths: &Paths, addr: SocketAddr) -> bool {
    if !paths.paired_token(addr).exists() {
        return false;
    }
    let target = Target::Quic {
        addr,
        cert: paths.cert_for(addr),
        token: None,
        token_file: paths.token_for(addr),
    };
    match tokio::time::timeout(PATIENCE, client::connect(&target)).await {
        Ok(Ok(conn)) => {
            conn.close().await;
            true
        }
        _ => false,
    }
}

/// Uses the code at `reach`, or else at the address in it: a daemon that was
/// running before may listen elsewhere. A try that gets no answer leaves the
/// code good.
async fn redeem(
    paths: &Paths,
    installed: &Installed,
    code: pair::Code,
    reach: SocketAddr,
) -> Result<SocketAddr> {
    let mut places = vec![reach];
    if code.addr != reach {
        places.push(code.addr);
    }
    let mut failure = None;
    for addr in &places {
        let code = pair::Code {
            addr: *addr,
            ..code.clone()
        };
        // Another certificate trusted here before is no reason to ask: this
        // one comes from the host itself, over ssh.
        match tokio::time::timeout(PATIENCE, pair::redeem(paths, &code, true)).await {
            Ok(Ok(addr)) => return Ok(addr),
            Ok(Err(e)) => failure = Some(e),
            Err(_) => {}
        }
    }
    match failure {
        Some(e) => Err(e),
        None => bail!("{}", no_way_in(installed, code.addr, reach)),
    }
}

/// What to do when the daemon runs and nothing comes back from it.
fn no_way_in(installed: &Installed, listens: SocketAddr, reach: SocketAddr) -> String {
    let host = &installed.destination;
    let from = installed
        .ends
        .map_or_else(|| "YOUR-IP".to_owned(), |ends| ends.client.to_string());
    let family = if reach.is_ipv4() { "ipv4" } else { "ipv6" };
    let port = reach.port();
    let mut text = format!(
        "the daemon runs on {host}, but {reach} does not answer. Most likely a firewall \
         there\nkeeps UDP port {port} closed. With ufw, this lets this computer in:\n\n  \
         sudo ufw allow from {from} to any port {port} proto udp\n\n\
         With firewalld:\n\n  \
         sudo firewall-cmd --permanent --add-rich-rule='rule family={family} source \
         address={from} port port={port} protocol=udp accept'\n  \
         sudo firewall-cmd --reload\n\n\
         Then run `owlterm setup {}` again.",
        shell_word(host)
    );
    if listens.ip() != reach.ip() {
        text.push_str(&format!(
            "\n\nThe daemon was running before and listens on {listens}, not where ssh reached {host}.\n\
             If the firewall is not it, stop that daemon, which ends its shells, and run setup \
             again:\n\n  ssh {host} {} daemon stop",
            shell_word(&installed.path)
        ));
    }
    text
}

/// The hosts that were set up, so that `--quic` takes their names. A line
/// each: the address, a blank, the name as it was given.
pub mod hosts {
    use super::*;

    fn file(paths: &Paths) -> std::path::PathBuf {
        paths.identity.join("hosts")
    }

    fn read(paths: &Paths) -> Result<Vec<(SocketAddr, String)>> {
        let file = file(paths);
        let text = match std::fs::read_to_string(&file) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e).with_context(|| format!("reading {}", file.display())),
        };
        text.lines()
            .map(|line| {
                let (addr, name) = line.split_once(' ')?;
                Some((addr.parse().ok()?, name.to_owned()))
            })
            .collect::<Option<_>>()
            .with_context(|| format!("{} is damaged", file.display()))
    }

    pub fn remember(paths: &Paths, name: &str, addr: SocketAddr) -> Result<()> {
        transport::ensure_private_dir(&paths.identity)?;
        let mut hosts = read(paths)?;
        hosts.retain(|(_, known)| known != name);
        hosts.push((addr, name.to_owned()));
        let text: String = hosts.iter().map(|(a, n)| format!("{a} {n}\n")).collect();
        let new = paths.identity.join("hosts.new");
        transport::write_private(&new, text.as_bytes())?;
        std::fs::rename(&new, file(paths))?;
        Ok(())
    }

    pub fn find(paths: &Paths, name: &str) -> Result<SocketAddr> {
        let hosts = read(paths)?;
        if let Some((addr, _)) = hosts.iter().find(|(_, known)| known == name) {
            return Ok(*addr);
        }
        bail!(
            "no host called {name} was set up. `owlterm setup {name}` does it over SSH; \
             an address works too, such as 192.0.2.10:7271"
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::SshEnds;

    fn installed() -> Installed {
        Installed {
            destination: "server".into(),
            path: "/home/a/.local/bin/owlterm".into(),
            version: "owlterm 0.1.0".into(),
            ends: SshEnds::parse("192.0.2.7 5 192.0.2.222 22"),
            replaced: false,
        }
    }

    #[test]
    fn a_closed_port_names_the_rule_to_add() {
        let at = |s: &str| s.parse().unwrap();
        let text = no_way_in(&installed(), at("192.0.2.222:7271"), at("192.0.2.222:7271"));
        assert!(
            text.contains("\n  sudo ufw allow from 192.0.2.7 to any port 7271 proto udp\n"),
            "{text}"
        );
        assert!(!text.contains("daemon stop"), "{text}");
        let text = no_way_in(&installed(), at("192.0.2.10:7271"), at("192.0.2.222:7271"));
        assert!(text.contains("listens on 192.0.2.10:7271"), "{text}");
        assert!(
            text.ends_with("ssh server /home/a/.local/bin/owlterm daemon stop"),
            "{text}"
        );
    }

    #[test]
    fn hosts_are_found_by_name() {
        let dir = std::env::temp_dir().join(format!("owlterm-hosts-{}", std::process::id()));
        let paths = Paths::new(Some(dir.join("owlterm.sock")));
        assert!(hosts::find(&paths, "server").is_err());
        let addr = |n: u8| SocketAddr::from(([192, 0, 2, n], 7271));
        hosts::remember(&paths, "server", addr(1)).unwrap();
        hosts::remember(&paths, "a@other", addr(2)).unwrap();
        hosts::remember(&paths, "server", addr(3)).unwrap();
        assert_eq!(hosts::find(&paths, "server").unwrap(), addr(3));
        assert_eq!(hosts::find(&paths, "a@other").unwrap(), addr(2));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
