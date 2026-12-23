//! `owlterm deploy [USER@]HOST`: installs a headless build on another machine
//! over SSH, in the user's home directory, without root.
//!
//! The binary is copied through the `ssh` program, so the user's ssh
//! configuration, keys and host key checks all apply. Nothing here turns a
//! check off, and nothing runs `sudo`.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use clap::Args;

use crate::transport::{self, SshEnds};

/// Where the binary goes on the host when `--dir` is not given, relative to
/// its home directory.
const DEFAULT_DIR: &str = ".local/bin";
const BINARY_NAME: &str = "owlterm";
/// The name on this machine of the build without a window, on the host
/// BINARY_NAME.
const HEADLESS_NAME: &str = "owlterm-headless";
/// Prints the host's platform, its home directory and the two ends of the SSH
/// connection.
const PROBE: &str = r#"uname -s -m && echo "$HOME" && echo "$SSH_CONNECTION""#;
/// What the install script says when there was another build before.
const REPLACED: &str = "replaced";

#[derive(Args)]
pub struct DeployArgs {
    /// Machine to install on. Port, key and jump host come from ~/.ssh/config.
    #[arg(value_name = "[USER@]HOST")]
    pub host: String,
    /// The headless build to copy [default: owlterm-headless next to this
    /// owlterm, or this owlterm if it has no window].
    #[arg(long, value_name = "PATH")]
    pub binary: Option<PathBuf>,
    /// Directory on the host for the binary: an absolute path, or one
    /// starting with ~/ [default: ~/.local/bin].
    #[arg(long, value_name = "DIR")]
    pub dir: Option<String>,
}

/// What `deploy` put where, for the message at the end.
pub struct Installed {
    pub destination: String,
    pub path: String,
    pub version: String,
    /// The connection ssh made, unless it went through a tunnel.
    pub ends: Option<SshEnds>,
    /// Whether there was another build before.
    pub replaced: bool,
}

pub fn run(args: DeployArgs) -> Result<()> {
    let installed = install(&args)?;
    outln!("\n{}", next_steps(&installed));
    Ok(())
}

/// Finds the binary, installs it and says so.
pub fn install(args: &DeployArgs) -> Result<Installed> {
    let binary = match &args.binary {
        Some(path) => path.clone(),
        None => {
            let own = std::env::current_exe().context("finding the running owlterm")?;
            if crate::HEADLESS { own } else { beside(&own)? }
        }
    };
    let installed = deploy(&args.host, &binary, args.dir.as_deref(), &ssh_program())?;
    outln!(
        "installed {} at {}:{}",
        installed.version,
        installed.destination,
        installed.path
    );
    Ok(installed)
}

/// Runs a script on the host with `sh` and returns what it prints.
pub fn on_host(host: &str, script: &str) -> Result<String> {
    ssh_run(&ssh_program(), &Target::parse(host)?, &sh_c(script), None)
}

/// How to get from an installed owlterm to a window on it.
fn next_steps(installed: &Installed) -> String {
    let Installed {
        destination,
        path,
        ends,
        replaced,
        ..
    } = installed;
    let owlterm = shell_word(path);
    let addr = transport::example_listen(ends.map(|ends| ends.server));
    let which = if ends.is_some() {
        "the address ssh reached it at"
    } else {
        "put its IP address here, not a host name"
    };
    let mut text = format!(
        "To open its terminals in a window here, `owlterm setup {destination}` does the rest.\n\
         By hand:\n\n\
         1. Log in there and start the daemon ({which}):\n\n  \
         ssh {destination}\n  \
         {owlterm} daemon start --listen-quic {addr}\n\n\
         2. Still there, print a pairing code:\n\n  \
         {owlterm} pair\n\n\
         3. Back here, use the code, then open the window:\n\n  \
         owlterm pair CODE\n  \
         owlterm --quic {addr}\n\n\
         A firewall there has to let UDP port {} in.",
        addr.port()
    );
    if *replaced {
        text.push_str(&format!(
            "\n\nThere was an owlterm before. If its daemon is running, `daemon start` leaves\n\
             it as it is. This switches it to the new build and keeps its shells:\n\n  \
             {owlterm} daemon reload\n\n\
             It goes on listening where it did. For another address, stop it, which ends its\n\
             shells, before step 1:\n\n  \
             {owlterm} daemon stop"
        ));
    }
    text
}

/// The headless build that was built and installed together with `own`, the
/// running owlterm. A link to `own` is followed: they lie where it leads.
fn beside(own: &Path) -> Result<PathBuf> {
    let own = own.canonicalize().unwrap_or_else(|_| own.to_owned());
    let headless = own.with_file_name(HEADLESS_NAME);
    if !headless.is_file() {
        bail!(
            "there is no {}, the build without a window that goes to the host: \
             `cargo build` and `cargo install` make it together with owlterm, so \
             copy it there too, or give its path as --binary",
            headless.display()
        );
    }
    Ok(headless)
}

/// The ssh program: `ssh`, or what `OWLTERM_SSH` names.
fn ssh_program() -> String {
    std::env::var("OWLTERM_SSH")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "ssh".into())
}

/// Copies `binary` to `host` and checks that the copy reports the same
/// version as the local one.
pub fn deploy(host: &str, binary: &Path, dir: Option<&str>, ssh: &str) -> Result<Installed> {
    let target = Target::parse(host)?;
    if !std::fs::metadata(binary)
        .with_context(|| format!("reading {}", binary.display()))?
        .is_file()
    {
        bail!("{} is not a file", binary.display());
    }
    let expected = local_version(binary)?;

    let probe = parse_probe(&ssh_run(ssh, &target, &sh_c(PROBE), None)?)?;
    let local = Platform::local();
    if probe.platform != local {
        bail!(
            "{} is {}, and this owlterm is for {local}: a build for {} has to come from a \
             machine of that kind",
            target.destination(),
            probe.platform,
            probe.platform
        );
    }

    let dir = resolve_dir(dir, &probe.home)?;
    let file = File::open(binary).with_context(|| format!("opening {}", binary.display()))?;
    let said = ssh_run(ssh, &target, &sh_c(&install_script(&dir)), Some(file))?;

    let path = format!("{dir}/{BINARY_NAME}");
    let reported = ssh_run(
        ssh,
        &target,
        &sh_c(&format!("{} --version", sh_quote(&path))),
        None,
    )?;
    let reported = reported.trim();
    if reported != expected {
        bail!(
            "{path} on {} is installed but reports {reported:?}, not {expected:?}",
            target.destination()
        );
    }
    Ok(Installed {
        destination: target.destination(),
        path,
        version: expected,
        ends: probe.ends,
        replaced: said.trim() == REPLACED,
    })
}

/// `owlterm --version` of a local binary, as printed.
fn local_version(binary: &Path) -> Result<String> {
    let out = Command::new(binary)
        .arg("--version")
        .stderr(Stdio::inherit())
        .output()
        .with_context(|| format!("running {} --version", binary.display()))?;
    if !out.status.success() {
        bail!("{} --version failed ({})", binary.display(), out.status);
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// Runs `remote` on the host with `ssh` and returns its standard output. With
/// `stdin`, that file is the input. Errors and prompts go to the terminal.
fn ssh_run(ssh: &str, target: &Target, remote: &str, stdin: Option<File>) -> Result<String> {
    let destination = target.destination();
    let child = Command::new(ssh)
        .arg("--")
        .arg(&destination)
        .arg(remote)
        .stdin(match stdin {
            Some(file) => Stdio::from(file),
            None => Stdio::inherit(),
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .with_context(|| format!("running {ssh}"))?;
    let out = child
        .wait_with_output()
        .with_context(|| format!("waiting for {ssh}"))?;
    if !out.status.success() {
        bail!("ssh to {destination} failed ({})", out.status);
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The installation: create the directory, write the binary to a temporary
/// name, make it executable and rename it over the old one. A running copy
/// keeps going, and the temporary file goes if anything fails.
fn install_script(dir: &str) -> String {
    let d = sh_quote(dir);
    format!(
        r#"set -e; mkdir -p -- {d}; t={d}/.owlterm-new.$$; trap 'rm -f -- "$t"' EXIT; cat > "$t"; chmod 755 "$t"; if [ -e {d}/{BINARY_NAME} ]; then cmp -s "$t" {d}/{BINARY_NAME} || echo {REPLACED}; fi; mv -f -- "$t" {d}/{BINARY_NAME}; trap - EXIT"#
    )
}

/// Runs `script` under `sh -c` on the far side, whatever its login shell is.
fn sh_c(script: &str) -> String {
    format!("sh -c {}", sh_quote(script))
}

/// A string that one POSIX shell reads back as exactly `s`.
pub fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// `s` for a command line to copy: quoted only if it has to be.
pub fn shell_word(s: &str) -> String {
    let safe = |c: char| c.is_ascii_alphanumeric() || "/._-+@%:,=".contains(c);
    if !s.is_empty() && s.chars().all(safe) {
        s.to_owned()
    } else {
        sh_quote(s)
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Target {
    user: Option<String>,
    host: String,
}

impl Target {
    /// Accepts `HOST` and `USER@HOST`. Anything starting with `-` is refused,
    /// because ssh would read it as an option.
    fn parse(spec: &str) -> Result<Self> {
        let (user, host) = match spec.rsplit_once('@') {
            Some((user, host)) => (Some(user), host),
            None => (None, spec),
        };
        if user.is_some_and(str::is_empty) {
            bail!("no user before the @ in {spec:?}");
        }
        if !plausible(host) || user.is_some_and(|u| !plausible(u)) {
            bail!("{spec:?} is not a host to deploy to: give [USER@]HOST");
        }
        Ok(Target {
            user: user.map(str::to_owned),
            host: host.to_owned(),
        })
    }

    fn destination(&self) -> String {
        match &self.user {
            Some(user) => format!("{user}@{}", self.host),
            None => self.host.clone(),
        }
    }
}

fn plausible(s: &str) -> bool {
    !s.is_empty() && !s.starts_with('-') && s.chars().all(|c| !c.is_whitespace() && !c.is_control())
}

/// A platform as `uname` names it, with the spellings of the two kinds of
/// machine owlterm runs on made the same.
#[derive(Debug, PartialEq, Eq)]
struct Platform {
    os: String,
    arch: String,
}

impl Platform {
    fn new(os: &str, arch: &str) -> Self {
        let os = match os.to_ascii_lowercase().as_str() {
            "darwin" | "macos" => "macos".to_owned(),
            other => other.to_owned(),
        };
        let arch = match arch.to_ascii_lowercase().as_str() {
            "amd64" | "x86_64" => "x86_64".to_owned(),
            "arm64" | "aarch64" => "aarch64".to_owned(),
            other => other.to_owned(),
        };
        Platform { os, arch }
    }

    fn local() -> Self {
        Platform::new(std::env::consts::OS, std::env::consts::ARCH)
    }

    /// `uname -s -m` output, such as `Linux x86_64` or `Darwin arm64`.
    fn from_uname(line: &str) -> Option<Self> {
        let mut words = line.split_whitespace();
        let os = words.next()?;
        let arch = words.next()?;
        Some(Platform::new(os, arch))
    }
}

impl std::fmt::Display for Platform {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {}", self.os, self.arch)
    }
}

struct Probe {
    platform: Platform,
    home: String,
    ends: Option<SshEnds>,
}

/// Reads what PROBE printed.
fn parse_probe(out: &str) -> Result<Probe> {
    let mut lines = out.lines();
    let platform = lines
        .next()
        .and_then(Platform::from_uname)
        .with_context(|| format!("no platform in the host's answer {out:?}"))?;
    let home = lines
        .next()
        .map(str::trim)
        .filter(|h| h.starts_with('/'))
        .with_context(|| format!("no home directory in the host's answer {out:?}"))?;
    Ok(Probe {
        platform,
        home: home.trim_end_matches('/').to_owned(),
        ends: lines.next().and_then(SshEnds::parse),
    })
}

/// The directory on the host for the binary: `--dir` as given, or the
/// default under the home directory.
fn resolve_dir(dir: Option<&str>, home: &str) -> Result<String> {
    let resolved = match dir {
        None => format!("{home}/{DEFAULT_DIR}"),
        Some("~") => home.to_owned(),
        Some(d) if d.starts_with("~/") => format!("{home}{}", &d[1..]),
        Some(d) if d.starts_with('/') => d.to_owned(),
        Some(d) => bail!("--dir {d:?} must be an absolute path or start with ~/"),
    };
    Ok(resolved.trim_end_matches('/').to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets() {
        let t = Target::parse("host.example").unwrap();
        assert_eq!(t.destination(), "host.example");
        let t = Target::parse("alice@192.0.2.10").unwrap();
        assert_eq!(t.user.as_deref(), Some("alice"));
        assert_eq!(t.destination(), "alice@192.0.2.10");
        for bad in [
            "",
            "@host",
            "alice@",
            "-oProxyCommand=x",
            "a b",
            "u@-h",
            "h\nx",
        ] {
            assert!(Target::parse(bad).is_err(), "{bad:?} accepted");
        }
    }

    #[test]
    fn platforms_match_across_spellings() {
        assert_eq!(
            Platform::from_uname("Linux x86_64\n"),
            Some(Platform::new("linux", "amd64"))
        );
        assert_eq!(
            Platform::from_uname("Darwin arm64"),
            Some(Platform::new("macos", "aarch64"))
        );
        assert_ne!(
            Platform::new("linux", "aarch64"),
            Platform::new("linux", "x86_64")
        );
        assert_eq!(Platform::from_uname(""), None);
        assert_eq!(Platform::from_uname("Linux"), None);
    }

    #[test]
    fn probe_needs_platform_and_absolute_home() {
        let p = parse_probe("Linux x86_64\n/home/alice\n").unwrap();
        assert_eq!(p.platform, Platform::new("linux", "x86_64"));
        assert_eq!(p.home, "/home/alice");
        assert_eq!(p.ends, None);
        let p = parse_probe("Linux x86_64\n/root\n192.0.2.7 50000 192.0.2.10 22\n").unwrap();
        assert_eq!(p.ends.unwrap().server.to_string(), "192.0.2.10");
        assert!(parse_probe("Linux x86_64\nalice\n").is_err());
        assert!(parse_probe("Linux x86_64\n").is_err());
        assert!(parse_probe("").is_err());
    }

    #[test]
    fn dir_defaults_and_expands() {
        assert_eq!(resolve_dir(None, "/home/a").unwrap(), "/home/a/.local/bin");
        assert_eq!(resolve_dir(Some("~"), "/home/a").unwrap(), "/home/a");
        assert_eq!(
            resolve_dir(Some("~/bin/"), "/home/a").unwrap(),
            "/home/a/bin"
        );
        assert_eq!(resolve_dir(Some("/opt/x/"), "/home/a").unwrap(), "/opt/x");
        assert!(resolve_dir(Some("bin"), "/home/a").is_err());
        assert!(resolve_dir(Some("~bob/bin"), "/home/a").is_err());
    }

    #[test]
    fn quoting_reads_back_exactly() {
        assert_eq!(sh_quote("plain"), "'plain'");
        assert_eq!(sh_quote("it's"), r"'it'\''s'");
        assert_eq!(sh_quote("a b;$(x)"), "'a b;$(x)'");
    }

    #[test]
    fn install_script_quotes_the_directory() {
        let spaced = install_script("/home/a b/.local/bin");
        assert!(
            spaced.contains("mkdir -p -- '/home/a b/.local/bin'"),
            "{spaced}"
        );
        let quoted = install_script("/home/it's");
        assert!(quoted.contains(r"'/home/it'\''s'/owlterm"), "{quoted}");
        // Through sh_c, the script survives one more round of quoting.
        assert!(sh_c(&quoted).starts_with("sh -c '"));
    }

    #[test]
    fn next_steps_can_be_copied() {
        let mut installed = Installed {
            destination: "alice@server".into(),
            path: "/home/alice/.local/bin/owlterm".into(),
            version: "owlterm 0.1.0".into(),
            ends: SshEnds::parse("192.0.2.7 5 192.0.2.77 22"),
            replaced: false,
        };
        let text = next_steps(&installed);
        let lines: Vec<&str> = text
            .lines()
            .filter_map(|line| line.strip_prefix("  "))
            .collect();
        assert_eq!(
            lines,
            [
                "ssh alice@server",
                "/home/alice/.local/bin/owlterm daemon start --listen-quic 192.0.2.77:7271",
                "/home/alice/.local/bin/owlterm pair",
                "owlterm pair CODE",
                "owlterm --quic 192.0.2.77:7271",
            ]
        );
        assert!(!text.contains("reload"));

        installed.path = "/home/a b/owlterm".into();
        installed.ends = None;
        installed.replaced = true;
        let text = next_steps(&installed);
        assert!(
            text.contains("  '/home/a b/owlterm' daemon reload"),
            "{text}"
        );
        assert!(text.contains("not a host name"), "{text}");
    }

    /// The whole flow, with a fake `ssh` that runs the remote command in this
    /// machine's shell: no server needed.
    #[cfg(unix)]
    #[test]
    fn deploys_through_ssh() {
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!(
            "owlterm-deploy-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let write = |name: &str, body: &str, mode: u32| {
            let path = root.join(name);
            std::fs::write(&path, body).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            path
        };
        // Arguments: `--`, the destination, the remote command.
        let fake_ssh = write(
            "ssh",
            "#!/bin/sh\n[ \"$1\" = -- ] && shift\n[ \"$1\" = alice@test ] || exit 9\nexec sh -c \"$2\"\n",
            0o755,
        );
        let binary = write("owlterm", "#!/bin/sh\necho \"owlterm 0.0.0-test\"\n", 0o755);
        let dir = root.join("installed bin");

        let done = deploy(
            "alice@test",
            &binary,
            Some(dir.to_str().unwrap()),
            fake_ssh.to_str().unwrap(),
        )
        .unwrap();
        assert_eq!(done.version, "owlterm 0.0.0-test");
        assert_eq!(done.destination, "alice@test");
        assert!(!done.replaced);
        let installed = dir.join("owlterm");
        assert_eq!(done.path, installed.to_str().unwrap());
        let mode = std::fs::metadata(&installed).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o755);
        assert_eq!(
            std::fs::read(&installed).unwrap(),
            std::fs::read(&binary).unwrap()
        );
        // Nothing is left behind by the temporary file.
        let leftovers = std::fs::read_dir(&dir)
            .unwrap()
            .filter(|e| e.as_ref().unwrap().file_name() != "owlterm")
            .count();
        assert_eq!(leftovers, 0);

        let again = deploy(
            "alice@test",
            &binary,
            Some(dir.to_str().unwrap()),
            fake_ssh.to_str().unwrap(),
        );
        assert!(!again.unwrap().replaced, "it is the same one");
        std::fs::write(&installed, "an older one").unwrap();
        let again = deploy(
            "alice@test",
            &binary,
            Some(dir.to_str().unwrap()),
            fake_ssh.to_str().unwrap(),
        );
        assert!(again.unwrap().replaced);

        // Not a file: refused before anything is sent.
        assert!(deploy("alice@test", &root, None, fake_ssh.to_str().unwrap()).is_err());
        // Refused by ssh: the error says so.
        assert!(deploy("bob@test", &binary, None, fake_ssh.to_str().unwrap()).is_err());

        std::fs::remove_dir_all(&root).unwrap();
    }
}
