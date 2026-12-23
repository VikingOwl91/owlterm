//! What `owlterm doctor --host HOST --ssh` finds out on the host itself, with
//! a script that only reads. It needs no owlterm there, or any version of it.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use anyhow::Result;

use crate::deploy;
use crate::setup::Firewall;
use crate::transport::SshEnds;

/// Prints a line for each thing it sees, its kind first. A daemon's own lines
/// follow its `daemon` line. Private daemons of single windows are left out.
///
/// The sockets are read from `/proc` and not asked of the daemon: it names its
/// address only with a new pairing code, which ends the one before.
const LOOK: &str = r#"echo "os $(uname -s)"
echo "ssh $SSH_CONNECTION"
for p in /proc/[0-9]*; do
[ -O "$p" ] || continue
exe=$(readlink "$p/exe" 2>/dev/null) || continue
case $exe in *owlterm*) ;; *) continue ;; esac
args=$(tr '\0' ' ' < "$p/cmdline" 2>/dev/null)
case $args in *' --standalone '*) continue ;; esac
case $args in *' daemon run '*|*' daemon '|*' daemon --'*) ;; *) continue ;; esac
file=${exe% (deleted)}
echo "daemon ${p#/proc/}"
echo "file $file"
if [ ! -e "$file" ]; then echo "build gone"
elif cmp -s "$p/exe" "$file"; then echo "build same"
else echo "build other"; fi
ls -l "$p/fd" 2>/dev/null | sed -n 's/.* socket:\[\([0-9]*\)\]$/socket \1/p'
done
sed 's/^/udp /' /proc/net/udp /proc/net/udp6 2>/dev/null
ip -o addr 2>/dev/null | sed -n 's/.* inet6* \([^ /]*\).*/ip \1/p'
if grep -qi '^ENABLED=yes' /etc/ufw/ufw.conf 2>/dev/null; then echo "firewall ufw"; fi
if systemctl is-active --quiet firewalld 2>/dev/null; then echo "firewall firewalld"; fi
exit 0"#;

/// What the script saw.
#[derive(Debug, Default)]
pub struct Seen {
    /// Only there does the script find daemons.
    pub linux: bool,
    pub ends: Option<SshEnds>,
    /// Those of the user ssh logged in as.
    pub daemons: Vec<Daemon>,
    /// All UDP sockets there, whoever has them.
    pub udp: Vec<SocketAddr>,
    /// The host's own addresses; empty if they are not known.
    pub ips: Vec<IpAddr>,
    pub firewall: Option<Firewall>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Daemon {
    pub pid: u32,
    /// The file it was started from.
    pub file: String,
    pub build: Build,
    /// Where it listens over QUIC.
    pub listens: Vec<SocketAddr>,
}

/// The file a daemon was started from, as it is now.
#[derive(Debug, Default, PartialEq, Eq)]
pub enum Build {
    /// What the daemon runs.
    #[default]
    Same,
    /// Another one, installed since.
    Other,
    Gone,
}

impl Daemon {
    /// Whether what is sent to `addr`, one of the host's, gets to it.
    pub fn hears(&self, addr: SocketAddr) -> bool {
        self.listens.iter().any(|at| {
            // One for all IPv6 addresses usually takes IPv4 too.
            let all = at.ip().is_unspecified() && (at.is_ipv6() || addr.is_ipv4());
            at.port() == addr.port() && (all || at.ip() == addr.ip())
        })
    }
}

/// Logs in to `host` and looks. Prompts and errors of ssh go to the terminal.
pub fn look(host: &str) -> Result<Seen> {
    Ok(read(&deploy::on_host(host, LOOK)?))
}

fn read(said: &str) -> Seen {
    let mut seen = Seen::default();
    // The sockets of each daemon, by the numbers the kernel gives them.
    let mut sockets: Vec<Vec<&str>> = Vec::new();
    let mut udp: Vec<(&str, SocketAddr)> = Vec::new();
    for line in said.lines() {
        let (kind, rest) = line.split_once(' ').unwrap_or((line, ""));
        match kind {
            "os" => seen.linux = rest == "Linux",
            "ssh" => seen.ends = SshEnds::parse(rest),
            "daemon" => {
                seen.daemons.push(Daemon {
                    pid: rest.parse().unwrap_or_default(),
                    ..Daemon::default()
                });
                sockets.push(Vec::new());
            }
            "socket" => sockets.last_mut().into_iter().for_each(|s| s.push(rest)),
            "udp" => udp.extend(udp_socket(rest)),
            "ip" => seen.ips.extend(rest.parse::<IpAddr>()),
            "firewall" => {
                seen.firewall = match rest {
                    "ufw" => Some(Firewall::Ufw),
                    _ => Some(Firewall::Firewalld),
                }
            }
            "file" | "build" => {
                let Some(daemon) = seen.daemons.last_mut() else {
                    continue;
                };
                match rest {
                    _ if kind == "file" => daemon.file = rest.to_owned(),
                    "other" => daemon.build = Build::Other,
                    "gone" => daemon.build = Build::Gone,
                    _ => {}
                }
            }
            _ => {}
        }
    }
    for (daemon, sockets) in seen.daemons.iter_mut().zip(sockets) {
        let own = udp.iter().filter(|(inode, _)| sockets.contains(inode));
        daemon.listens = own.map(|(_, addr)| *addr).collect();
    }
    seen.udp = udp.into_iter().map(|(_, addr)| addr).collect();
    seen
}

/// The inode and the local address of a line of `/proc/net/udp` or `udp6`.
fn udp_socket(line: &str) -> Option<(&str, SocketAddr)> {
    let words: Vec<&str> = line.split_whitespace().collect();
    let (ip, port) = words.get(1)?.split_once(':')?;
    // Words of 32 bits, each as a little-endian machine reads it.
    let mut octets = Vec::new();
    for at in (0..ip.len()).step_by(8) {
        let word = u32::from_str_radix(ip.get(at..at + 8)?, 16).ok()?;
        octets.extend(word.to_le_bytes());
    }
    let ip: IpAddr = match octets.len() {
        4 => Ipv4Addr::from(<[u8; 4]>::try_from(octets).ok()?).into(),
        _ => Ipv6Addr::from(<[u8; 16]>::try_from(octets).ok()?).into(),
    };
    let port = u16::from_str_radix(port, 16).ok()?;
    Some((words.get(9)?, SocketAddr::new(ip.to_canonical(), port)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_daemon_is_seen_with_its_addresses() {
        let seen = read(
            "os Linux\nssh 192.0.2.7 50000 192.0.2.222 22\ndaemon 812\n\
             file /home/a b/owlterm\nbuild other\nsocket 7\nsocket 4242\n\
             daemon 900\nfile /x/owlterm\nbuild gone\n\
             udp   sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode ref pointer drops\n\
             udp  123: 0A0200C0:1C67 00000000:0000 07 00000000:00000000 00:00000000 00000000  1000        0 4242 2 0000000000000000 0\n\
             udp  124: 00000000:0044 00000000:0000 07 00000000:00000000 00:00000000 00000000     0        0 55 2 0000000000000000 0\n\
             udp  125: B80D0120000000000000000001000000:1C67 00000000000000000000000000000000:0000 07 00000000:00000000 00:00000000 00000000 1000 0 7 2 0 0\n\
             ip 192.0.2.10\nip 2001:db8::1\nfirewall ufw\n",
        );
        assert!(seen.linux);
        assert_eq!(seen.ends.unwrap().client.to_string(), "192.0.2.7");
        let addr = |s: &str| s.parse::<SocketAddr>().unwrap();
        assert_eq!(
            seen.daemons,
            [
                Daemon {
                    pid: 812,
                    file: "/home/a b/owlterm".into(),
                    build: Build::Other,
                    listens: vec![addr("192.0.2.10:7271"), addr("[2001:db8::1]:7271")],
                },
                Daemon {
                    pid: 900,
                    file: "/x/owlterm".into(),
                    build: Build::Gone,
                    listens: vec![],
                }
            ]
        );
        assert!(seen.daemons[0].hears(addr("192.0.2.10:7271")));
        assert!(!seen.daemons[0].hears(addr("192.0.2.222:7271")));
        assert_eq!(seen.udp.len(), 3);
        assert_eq!(seen.ips.len(), 2);
        assert_eq!(seen.firewall, Some(Firewall::Ufw));
    }

    #[test]
    fn nothing_is_made_of_what_is_not_understood() {
        let seen = read("Welcome!\nos Darwin\nssh \nsocket 5\nbuild other\nudp x y\nip z\n");
        assert!(!seen.linux && seen.ends.is_none() && seen.daemons.is_empty());
        assert!(seen.udp.is_empty() && seen.ips.is_empty() && seen.firewall.is_none());
    }
}
