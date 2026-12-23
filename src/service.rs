//! `owlterm daemon enable` and `disable`: a systemd user service that starts
//! the daemon when the machine does, and keeps it when its user logs out.
//!
//! Never at the cost of a shell: a daemon that is running stays, and the
//! service takes over at the next boot. Without lingering a service ends at
//! the last logout, so there is none without it.

use std::ffi::OsString;
use std::io::ErrorKind;
use std::net::{SocketAddr, UdpSocket};
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};

use crate::deploy::sh_quote;
use crate::proto::Request;
use crate::transport::{self, Paths};
use crate::{client, pair};

const UNIT: &str = "owlterm.service";
/// The first line of the unit, by which we know it as ours.
const MARK: &str = "# Written by `owlterm daemon enable`; `owlterm daemon disable` removes it.";

/// What `enable` starts a line with when a daemon was there before, as
/// `daemon start` does.
pub const RUNNING: &str = "daemon already running";

/// Runs `$1` with the login shell, for the PATH that a login has. One with
/// another syntax is passed over.
pub const IN_LOGIN_SHELL: &str = r#"case "$SHELL" in */sh|*/bash|*/zsh|*/fish|*/dash|*/ksh) exec "$SHELL" -l -c "$1" ;; *) exec sh -c "$1" ;; esac"#;

/// How long the service gets until its daemon answers: the login shell reads
/// its files first.
const PATIENCE: Duration = Duration::from_secs(15);

/// Has systemd start the daemon at boot, and now if none runs. `flags` makes
/// the options of `daemon run` for the address to listen on.
pub async fn enable(
    paths: &Paths,
    quic: Option<SocketAddr>,
    flags: impl Fn(SocketAddr) -> Vec<OsString>,
) -> Result<()> {
    usual(paths)?;
    ensure!(
        quiet("systemctl", &["--user", "show-environment"]),
        "there is no systemd here that runs services for this user"
    );
    let file = unit_file()?;
    ensure!(
        ours(&file)?,
        "{} is there already and not from owlterm: remove it first",
        file.display()
    );
    let running = client::control(&paths.socket, Request::Status)
        .await
        .is_ok();
    // One that runs keeps its address after the next boot too: others know
    // it by that. On loopback nobody does.
    let kept = match running {
        true => pair::listens(&paths.socket).await.ok(),
        false => None,
    };
    let listen = quic.map(|given| kept.filter(|a| !a.ip().is_loopback()).unwrap_or(given));
    let taken = !running && !free(listen)?;
    let lingered = linger()?;

    // Without QUIC the address in the flags is not used.
    let flags = flags(listen.unwrap_or(transport::DEFAULT_QUIC_ADDR.parse()?));
    let own = std::env::current_exe().context("finding the running owlterm")?;
    let mut words = vec![own.into_os_string(), "daemon".into(), "run".into()];
    words.extend(flags);
    std::fs::create_dir_all(file.parent().context("no directory for the unit")?)?;
    std::fs::write(&file, unit(&words, &locale())?)
        .with_context(|| format!("writing {}", file.display()))?;
    systemctl(&["daemon-reload"])?;
    systemctl(&["enable", UNIT])?;

    if !running && !taken {
        // It may be waiting for an address that was wrong. An active one is
        // on its way: a restart could cost it shells.
        if !active() {
            systemctl(&["restart", UNIT])?;
        }
        if !answers(paths).await {
            remove(&file)?;
            bail!(
                "the service did not start the daemon and is removed again; \
                 `journalctl --user -u {UNIT}` says why"
            );
        }
    }

    match listen {
        Some(addr) => outln!("the daemon starts at boot, on {addr}: {}", file.display()),
        None => outln!("the daemon starts at boot: {}", file.display()),
    }
    if lingered {
        outln!("turned on lingering, so that your services run while you are not logged in");
    }
    if running {
        outln!("{RUNNING} on {}", paths.socket.display());
        if !active() {
            outln!("It stays as it is, with its shells. The service takes over at the next boot.");
        }
    } else if taken {
        outln!("{RUNNING}, it seems");
        eprintln!(
            "owlterm: something has the UDP port of {} already, most likely a daemon whose \
             socket went away at a logout. It is left alone, and the service takes over at \
             the next boot",
            listen.map_or_else(String::new, |a| a.to_string())
        );
    } else {
        outln!("daemon listening on {}", paths.socket.display());
    }
    Ok(())
}

/// Undoes `enable`, but for the daemon that runs and for lingering, which
/// other services may need.
pub fn disable(paths: &Paths) -> Result<()> {
    usual(paths)?;
    let file = unit_file()?;
    if !file.exists() {
        outln!("the daemon does not start at boot");
        return Ok(());
    }
    ensure!(
        ours(&file)?,
        "{} is not from owlterm, so it stays",
        file.display()
    );
    let runs = active();
    remove(&file)?;
    outln!("the daemon no longer starts at boot");
    if runs {
        outln!("The one that runs stays, with its shells, until `owlterm daemon stop`.");
    }
    if lingers() {
        outln!(
            "Lingering is still on for you, as other services may need it. This turns it off,\n\
             and a daemon that the service started then ends when you log out:\n\n  \
             loginctl disable-linger"
        );
    }
    Ok(())
}

/// The service is for the daemon every window and `ctl` finds.
fn usual(paths: &Paths) -> Result<()> {
    let usual = Paths::new(None).socket;
    ensure!(
        paths.socket == usual,
        "the service is only for the daemon on {}, not for one on another socket",
        usual.display()
    );
    Ok(())
}

fn unit_file() -> Result<PathBuf> {
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .context("HOME is not set")?;
    Ok(config.join("systemd/user").join(UNIT))
}

/// Whether the unit may be written: it is missing, or `enable` made it.
fn ours(file: &std::path::Path) -> Result<bool> {
    match std::fs::read_to_string(file) {
        Ok(text) => Ok(text.starts_with(MARK)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(true),
        Err(e) => Err(e).with_context(|| format!("reading {}", file.display())),
    }
}

/// Takes the service away. A daemon it runs stays; one it only tries to
/// start does not.
fn remove(file: &std::path::Path) -> Result<()> {
    if !active() {
        systemctl(&["stop", UNIT])?;
    }
    systemctl(&["disable", UNIT])?;
    std::fs::remove_file(file).with_context(|| format!("removing {}", file.display()))?;
    systemctl(&["daemon-reload"])
}

/// Whether the QUIC address can be had. An error if it is not one of this
/// machine: the service would wait for it for ever.
fn free(listen: Option<SocketAddr>) -> Result<bool> {
    let Some(addr) = listen else { return Ok(true) };
    match UdpSocket::bind(addr) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == ErrorKind::AddrInUse => Ok(false),
        Err(e) => Err(e).with_context(|| format!("listening on {addr}")),
    }
}

async fn answers(paths: &Paths) -> bool {
    let deadline = tokio::time::Instant::now() + PATIENCE;
    while tokio::time::Instant::now() < deadline {
        if client::control(&paths.socket, Request::Status)
            .await
            .is_ok()
        {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

/// Turns lingering on unless it is. Returns whether it was off.
fn linger() -> Result<bool> {
    if lingers() {
        return Ok(false);
    }
    // Often allowed for oneself. Never asks for a password.
    quiet("loginctl", &["--no-ask-password", "enable-linger"]);
    if !lingers() {
        bail!(
            "a service only runs while you are not logged in if lingering is on for you, and \
             that needs an administrator here:\n\n  sudo loginctl enable-linger {}\n\n\
             Nothing was changed. Once that is done, run this again",
            user()
        );
    }
    Ok(true)
}

fn lingers() -> bool {
    let said = Command::new("loginctl")
        .args(["show-user", &user(), "-p", "Linger", "--value"])
        .stderr(Stdio::null())
        .output();
    said.is_ok_and(|out| out.stdout.trim_ascii() == b"yes")
}

fn user() -> String {
    let said = Command::new("id").arg("-un").output();
    said.map_or_else(
        |_| "USER".into(),
        |out| String::from_utf8_lossy(&out.stdout).trim().to_owned(),
    )
}

/// Whether the service has a process. Not so while systemd waits to try
/// again.
fn active() -> bool {
    quiet("systemctl", &["--user", "--quiet", "is-active", UNIT])
}

fn systemctl(args: &[&str]) -> Result<()> {
    let done = Command::new("systemctl")
        .args(["--user", "--quiet"])
        .args(args)
        .stdout(Stdio::null())
        .status()
        .context("running systemctl")?;
    ensure!(
        done.success(),
        "systemctl --user {} failed ({done})",
        args.join(" ")
    );
    Ok(())
}

fn quiet(program: &str, args: &[&str]) -> bool {
    let done = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    done.is_ok_and(|status| status.success())
}

/// The language and encoding of this login: a service may have none, and the
/// programs in the shells would then show no umlauts.
fn locale() -> Vec<(&'static str, String)> {
    ["LANG", "LC_CTYPE", "LC_ALL"]
        .into_iter()
        .filter_map(|name| Some((name, std::env::var(name).ok()?)))
        .filter(|(_, value)| !value.is_empty())
        .collect()
}

/// The unit that runs `words`.
///
/// - The address may come later than the service does at boot, so it tries
///   for as long as it takes.
/// - What was started in a shell and outlives the daemon does so here too
///   (`KillMode`), and one program that takes too much memory does not cost
///   all the others (`OOMPolicy`).
/// - `daemon stop` exits with 0 and is not undone; a `daemon reload` stays
///   the same process.
fn unit(words: &[OsString], locale: &[(&str, String)]) -> Result<String> {
    let mut line = String::from("exec");
    for word in words {
        let word = std::str::from_utf8(word.as_bytes())
            .ok()
            .filter(|w| !w.contains(char::is_control))
            .with_context(|| format!("{word:?} cannot be in a unit"))?;
        line.push(' ');
        line.push_str(&sh_quote(word));
    }
    let locale: String = locale
        .iter()
        .filter(|(_, value)| !value.contains(char::is_control))
        .map(|(name, value)| format!("Environment={}\n", quoted(&format!("{name}={value}"))))
        .collect();
    Ok(format!(
        "{MARK}\n\
         [Unit]\n\
         Description=owlterm daemon\n\
         StartLimitIntervalSec=0\n\
         \n\
         [Service]\n\
         Type=exec\n\
         ExecStart=/bin/sh -c {} sh {}\n\
         {locale}\
         UnsetEnvironment=INVOCATION_ID JOURNAL_STREAM\n\
         Restart=on-failure\n\
         RestartSec=5\n\
         KillMode=process\n\
         OOMPolicy=continue\n\
         TasksMax=infinity\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n",
        dollars(&quoted(IN_LOGIN_SHELL)),
        dollars(&quoted(&line)),
    ))
}

/// One word of a unit's setting.
fn quoted(s: &str) -> String {
    let s = s
        .replace('\\', r"\\")
        .replace('"', "\\\"")
        .replace('%', "%%");
    format!("\"{s}\"")
}

/// Keeps systemd from putting in variables, which it does in ExecStart only.
fn dollars(s: &str) -> String {
    s.replace('$', "$$")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_unit_keeps_every_word() {
        let words = ["/home/a b/50%/it's/owl$term", "daemon", "run"].map(OsString::from);
        let text = unit(&words, &[("LANG", "de_DE.UTF-8".into())]).unwrap();
        assert!(text.starts_with(MARK), "{text}");
        assert!(
            text.contains(r#" sh "exec '/home/a b/50%%/it'\\''s/owl$$term' 'daemon' 'run'""#),
            "{text}"
        );
        assert!(text.contains(r#"-c "case \"$$SHELL\" in"#), "{text}");
        assert!(
            text.contains("\nEnvironment=\"LANG=de_DE.UTF-8\"\n"),
            "{text}"
        );
        assert!(unit(&["a\nExecStart=b".into()], &[]).is_err());
    }
}
