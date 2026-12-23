//! The command line both binaries have: every command but those that open a
//! window, which `main.rs` adds.

use std::ffi::OsString;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;

use anyhow::Result;
use clap::{ArgMatches, Args, CommandFactory, FromArgMatches, Parser, Subcommand};

use crate::transport::{self, Paths, Target};
use crate::{client, ctl, daemon, deploy, doctor, pair, service, setup};

/// A daemon-backed tiling terminal, without its window: the daemon and the
/// commands that drive it.
#[derive(Parser)]
#[command(name = "owlterm", version)]
struct Headless {
    /// Daemon socket. The QUIC cert and token live in the same directory.
    #[arg(long, global = true, env = "OWLTERM_SOCKET")]
    socket: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
pub enum Cmd {
    /// Run or manage the daemon that owns the terminals.
    Daemon(DaemonArgs),
    /// Check what a window needs to reach its daemon, here or with --host on
    /// another machine, and say what to do about what is wrong. Changes
    /// nothing. Exits 1 when a check fails.
    Doctor(DoctorArgs),
    /// Drive the daemon from the command line, without a window.
    Ctl {
        #[command(flatten)]
        conn: ConnArgs,
        #[command(subcommand)]
        cmd: ctl::CtlCmd,
    },
    /// Give another computer access to this one with a code that works once:
    /// `owlterm pair` here prints it, `owlterm pair CODE` there uses it.
    Pair(pair::PairArgs),
    /// Install a headless build on a machine over SSH, without root.
    Deploy(deploy::DeployArgs),
    /// Set up a machine for windows from here, all over SSH: install a
    /// headless build, start its daemon, pair with it and check that it
    /// answers. Then `owlterm --quic HOST` opens one.
    Setup(setup::SetupArgs),
    /// Trust a daemon on another machine over QUIC.
    Remote {
        #[command(subcommand)]
        cmd: RemoteCmd,
    },
}

#[derive(Args)]
pub struct DoctorArgs {
    /// Check the connection to the daemon at an IP address, or on a HOST that
    /// `owlterm setup` set up, as given to --quic.
    #[arg(long, value_name = "ADDR|HOST")]
    host: Option<Place>,
    /// Also log in to the host over SSH and look there: whether its daemon
    /// runs, where it listens and if it is the installed owlterm.
    #[arg(long, requires = "host")]
    ssh: bool,
}

#[derive(Subcommand)]
pub enum RemoteCmd {
    /// Trust the certificate of a daemon, copied from its machine, for
    /// --quic at that address. Connects once to check it answers. Nothing
    /// is trusted on first use.
    Trust {
        /// The daemon's address, as for --quic.
        #[arg(long, value_name = "ADDR")]
        quic: SocketAddr,
        /// The daemon's certificate (quic-cert.der in its data directory).
        #[arg(long, value_name = "FILE")]
        cert: PathBuf,
        /// Trust a different certificate for ADDR, for example after the
        /// daemon's identity was removed.
        #[arg(long)]
        replace: bool,
    },
}

#[derive(Args, Clone)]
pub struct ConnArgs {
    /// Connect over QUIC instead of the Unix socket: to an IP address, with
    /// a port if it is not 7271, or to a HOST that `owlterm setup` set up.
    #[arg(long, value_name = "ADDR|HOST")]
    pub quic: Option<Place>,
    /// Daemon certificate to pin (default: the one `owlterm pair` or
    /// `owlterm remote trust` stored for ADDR, else this daemon's own).
    #[arg(long, requires = "quic")]
    cert: Option<PathBuf>,
    /// QUIC access token (default: the one from `owlterm pair` for ADDR,
    /// else read from next to the socket). That
    /// it needs --quic is checked in `check`: only for one given
    /// here, not for one that the environment holds.
    #[arg(long, env = "OWLTERM_TOKEN", hide_env_values = true)]
    token: Option<String>,
}

/// Where a daemon is, as given to `--quic`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Place {
    Addr(SocketAddr),
    /// As it was given to `owlterm setup`.
    Host(String),
}

impl std::str::FromStr for Place {
    type Err = std::convert::Infallible;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let ip = |s: &str| s.parse::<IpAddr>().ok();
        Ok(match s.parse() {
            Ok(addr) => Place::Addr(addr),
            Err(_) => match ip(s) {
                Some(ip) => Place::Addr(SocketAddr::new(ip, transport::QUIC_PORT)),
                None => Place::Host(s.to_owned()),
            },
        })
    }
}

impl ConnArgs {
    pub fn target(&self, paths: &Paths) -> Result<Target> {
        let addr = match &self.quic {
            None => return Ok(Target::Unix(paths.socket.clone())),
            Some(Place::Addr(addr)) => *addr,
            Some(Place::Host(name)) => setup::hosts::find(paths, name)?,
        };
        Ok(Target::Quic {
            addr,
            cert: self.cert.clone().unwrap_or_else(|| paths.cert_for(addr)),
            token: self.token.clone(),
            token_file: paths.token_for(addr),
        })
    }
}

#[derive(Args)]
pub struct DaemonArgs {
    #[command(subcommand)]
    action: Option<DaemonAction>,
    #[command(flatten)]
    run: DaemonRunArgs,
}

#[derive(Args, Clone)]
pub struct DaemonRunArgs {
    /// QUIC listen address. Loopback by default: QUIC is a remote shell.
    #[arg(long, global = true, value_name = "ADDR", default_value = transport::DEFAULT_QUIC_ADDR)]
    listen_quic: SocketAddr,
    /// Unix socket only.
    #[arg(long, global = true)]
    no_quic: bool,
    /// Shell for new panes (default: $SHELL, then /bin/sh).
    #[arg(long, global = true)]
    shell: Option<String>,
    /// Start panes in DIR.
    #[arg(long, global = true, visible_alias = "cwd", value_name = "DIR")]
    working_directory: Option<PathBuf>,
    /// Exit when the last pane closes or the last window detaches.
    #[arg(long, global = true)]
    standalone: bool,
    /// Take over from the daemon this process was before: its state is
    /// in this fd. Set by a daemon that reloads, never by hand.
    #[arg(long = "restore-fd", global = true, hide = true, value_name = "FD")]
    restore_fd: Option<i32>,
    /// For the tests of a reload: say that terminals are kept in form N.
    /// The binary that takes over is not told, and reads its own form.
    #[cfg(debug_assertions)]
    #[arg(long = "state-form", global = true, hide = true, value_name = "N")]
    state_form: Option<u32>,
    /// Run CMD in the first pane instead of the shell. Everything after
    /// -e belongs to the command.
    #[arg(
        short = 'e',
        long = "command",
        global = true,
        num_args = 1..,
        allow_hyphen_values = true,
        value_name = "CMD"
    )]
    command: Vec<String>,
}

#[derive(Subcommand, Clone, Copy)]
pub enum DaemonAction {
    /// Run in the foreground (the default).
    Run,
    /// Start in the background and return once it accepts connections.
    Start,
    /// Ask a running daemon to exit.
    Stop,
    /// Show whether a daemon is running and its panes.
    Status,
    /// Replace the running daemon with the installed owlterm. Its shells
    /// go on and its windows find it again.
    Reload {
        /// Go on although the installed owlterm keeps screens in another
        /// form: the shells go on, with blank screens and no history.
        #[arg(long)]
        force: bool,
    },
    /// Have systemd start the daemon at every boot, and now if none runs.
    /// With the options given, such as --listen-quic; one that runs keeps
    /// its own address. Turns on lingering, so that the daemon stays when
    /// you log out. Linux only.
    Enable,
    /// Undo `enable`. A daemon that runs goes on.
    Disable,
    /// The forms of saved state this build reads, for a daemon about to
    /// hand itself over to it.
    #[command(hide = true)]
    StateFormat,
}

/// `main` of a binary without a window.
#[cfg_attr(feature = "ui", allow(dead_code))]
pub fn headless() -> Result<()> {
    let cli = parse_headless(std::env::args_os()).unwrap_or_else(|e| e.exit());
    match cli.cmd {
        Some(cmd) => run(cmd, cli.socket),
        None => {
            Headless::parse_from(["owlterm", "--help"]);
            Ok(())
        }
    }
}

fn parse_headless<I, T>(args: I) -> Result<Headless, clap::Error>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let mut command = Headless::command();
    let matches = command.try_get_matches_from_mut(args)?;
    let cli = Headless::from_arg_matches(&matches)?;
    check(&mut command, &matches, cli.cmd.as_ref())?;
    Ok(cli)
}

/// What clap cannot be told about the options of `cmd`.
pub fn check(
    command: &mut clap::Command,
    matches: &ArgMatches,
    cmd: Option<&Cmd>,
) -> Result<(), clap::Error> {
    // A token in the environment is there for every command, also for
    // those that go to the local daemon and have no use for it.
    let mut given = Some(matches);
    while let Some(matches) = given {
        let typed = matches!(matches.try_get_one::<String>("token"), Ok(Some(_)))
            && matches.value_source("token") == Some(clap::parser::ValueSource::CommandLine);
        if typed && !matches!(matches.try_get_one::<Place>("quic"), Ok(Some(_))) {
            return Err(command.error(
                clap::error::ErrorKind::MissingRequiredArgument,
                "--token is for a connection over QUIC: give --quic <ADDR> too",
            ));
        }
        given = matches.subcommand().map(|(_, matches)| matches);
    }
    if let Some(Cmd::Ctl { cmd, .. }) = cmd
        && let Some(conflict) = cmd.conflict()
    {
        return Err(command.error(clap::error::ErrorKind::ArgumentConflict, conflict));
    }
    Ok(())
}

pub fn run(cmd: Cmd, socket: Option<PathBuf>) -> Result<()> {
    let paths = Paths::new(socket.clone());
    match cmd {
        Cmd::Daemon(args) => {
            // Started from an fd by the daemon it replaces, the process
            // would be named after that fd's number.
            if args.run.restore_fd.is_some() {
                daemon::name_process();
            }
            runtime()?.block_on(daemon_cmd(paths, socket, args))
        }
        Cmd::Doctor(args) => {
            let runtime = runtime()?;
            let well = match &args.host {
                None => runtime.block_on(doctor::run(&paths)),
                Some(place) => runtime.block_on(doctor::remote::run(&paths, place, args.ssh))?,
            };
            if !well {
                std::process::exit(1);
            }
            Ok(())
        }
        Cmd::Remote {
            cmd:
                RemoteCmd::Trust {
                    quic,
                    cert,
                    replace,
                },
        } => {
            let (path, stored) =
                runtime()?.block_on(transport::trust(quic, &cert, &paths, replace))?;
            let state = if stored { "trusted" } else { "already trusted" };
            outln!("{state} {quic}: {}", path.display());
            Ok(())
        }
        Cmd::Pair(args) => runtime()?.block_on(pair::run(&paths, args)),
        Cmd::Ctl { conn, cmd } => {
            let ended = runtime()?.block_on(ctl::run(conn.target(&paths)?, cmd))?;
            if ended != ctl::Ended::Done {
                std::process::exit(ended.status());
            }
            Ok(())
        }
        Cmd::Deploy(args) => deploy::run(args),
        Cmd::Setup(args) => runtime()?.block_on(setup::run(&paths, args)),
    }
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?)
}

fn default_shell() -> String {
    std::env::var("SHELL")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(passwd_shell)
        .unwrap_or_else(|| "/bin/sh".into())
}

fn passwd_shell() -> Option<String> {
    let uid = unsafe { libc::getuid() };
    let mut size = 1024usize;
    loop {
        let mut buf = vec![0u8; size];
        let mut pwd = std::mem::MaybeUninit::<libc::passwd>::uninit();
        let mut result = std::ptr::null_mut();
        let rc = unsafe {
            libc::getpwuid_r(
                uid,
                pwd.as_mut_ptr(),
                buf.as_mut_ptr().cast(),
                buf.len(),
                &mut result,
            )
        };
        if rc == libc::ERANGE && size < 65536 {
            size *= 2;
            continue;
        }
        if rc != 0 || result.is_null() {
            return None;
        }
        let pwd = unsafe { pwd.assume_init() };
        if pwd.pw_shell.is_null() {
            return None;
        }
        let s = unsafe { std::ffi::CStr::from_ptr(pwd.pw_shell) }
            .to_str()
            .ok()?;
        return (!s.is_empty()).then(|| s.to_owned());
    }
}

async fn daemon_cmd(paths: Paths, socket: Option<PathBuf>, args: DaemonArgs) -> Result<()> {
    let target = Target::Unix(paths.socket.clone());
    match args.action.unwrap_or(DaemonAction::Run) {
        DaemonAction::Run => {
            let shell = args.run.shell.clone().unwrap_or_else(default_shell);
            let quic = (!args.run.no_quic).then_some(args.run.listen_quic);
            #[cfg(debug_assertions)]
            if let Some(form) = args.run.state_form {
                daemon::says_state_form(form);
            }
            daemon::run(daemon::DaemonOpts {
                paths,
                quic,
                shell,
                command: args.run.command,
                cwd: args.run.working_directory,
                standalone: args.run.standalone,
                restore: args.run.restore_fd,
            })
            .await
        }
        DaemonAction::Start => {
            let flags = daemon_run_flags(&args.run);
            let started = client::start_daemon(&paths, socket.as_deref(), &flags).await?;
            for notice in started.notices {
                eprintln!("owlterm: {notice}");
            }
            if started.new {
                outln!("daemon listening on {}", paths.socket.display());
                return Ok(());
            }
            outln!("daemon already running on {}", paths.socket.display());
            if flags
                != [
                    OsString::from("--listen-quic"),
                    transport::DEFAULT_QUIC_ADDR.into(),
                ]
            {
                outln!(
                    "It stays as it is: the options given now, such as --listen-quic, do not\n\
                     apply to it. `owlterm pair` names the address it listens on. To start it\n\
                     with other options, stop it first, which ends its shells:\n\n  \
                     owlterm daemon stop"
                );
            }
            Ok(())
        }
        DaemonAction::Stop => {
            ctl::run(target, ctl::CtlCmd::Shutdown).await?;
            outln!("daemon stopped");
            Ok(())
        }
        DaemonAction::Enable => {
            if args.run.standalone {
                anyhow::bail!("--standalone is not for a daemon that starts at boot");
            }
            let quic = (!args.run.no_quic).then_some(args.run.listen_quic);
            let mut run = args.run;
            // Good for the directory systemd starts it in.
            run.working_directory = run.working_directory.map(std::path::absolute).transpose()?;
            service::enable(&paths, quic, |listen_quic| {
                daemon_run_flags(&DaemonRunArgs {
                    listen_quic,
                    ..run.clone()
                })
            })
            .await
        }
        DaemonAction::Disable => service::disable(&paths),
        DaemonAction::Reload { force } => {
            let done = client::reload(&paths.socket, force).await?;
            outln!(
                "daemon reloaded: pid {}, {} pane{}, protocol {}",
                done.pid,
                done.panes,
                if done.panes == 1 { "" } else { "s" },
                done.protocol
            );
            Ok(())
        }
        DaemonAction::StateFormat => {
            let (header, terminal) = daemon::state_forms();
            outln!("{header} {terminal}");
            Ok(())
        }
        DaemonAction::Status => match client::connect(&target).await {
            Ok(conn) => {
                let protocol = conn.agreed.map_or(0, |a| a.version);
                conn.close().await;
                outln!(
                    "running on {} (protocol {protocol})",
                    paths.socket.display()
                );
                ctl::run(target, ctl::CtlCmd::List).await.map(drop)
            }
            Err(e) => {
                outln!("not running ({e:#})");
                std::process::exit(3);
            }
        },
    }
}

fn daemon_run_flags(run: &DaemonRunArgs) -> Vec<OsString> {
    let mut flags: Vec<OsString> = vec!["--listen-quic".into(), run.listen_quic.to_string().into()];
    if run.no_quic {
        flags.push("--no-quic".into());
    }
    if let Some(shell) = &run.shell {
        flags.extend(["--shell".into(), shell.into()]);
    }
    if let Some(dir) = &run.working_directory {
        flags.extend(["--working-directory".into(), dir.into()]);
    }
    if run.standalone {
        flags.push("--standalone".into());
    }
    // Last: everything after -e is the command.
    if !run.command.is_empty() {
        flags.push("-e".into());
        flags.extend(run.command.iter().map(OsString::from));
    }
    flags
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    fn parse(args: &[&str]) -> Result<Headless, clap::Error> {
        parse_headless(std::iter::once("owlterm").chain(args.iter().copied()))
    }

    /// Help and errors go to the screen, into logs and bug reports.
    #[test]
    fn the_token_is_not_in_the_help() {
        fn tokens(command: &clap::Command) -> Vec<bool> {
            let own = command.get_arguments().filter(|a| a.get_id() == "token");
            let mut hidden: Vec<bool> = own.map(|a| a.is_hide_env_values_set()).collect();
            hidden.extend(command.get_subcommands().flat_map(tokens));
            hidden
        }
        let hidden = tokens(&<Headless as clap::CommandFactory>::command());
        assert!(!hidden.is_empty());
        assert!(hidden.iter().all(|&h| h), "{hidden:?}");
    }

    #[test]
    fn a_daemon_has_an_address_or_a_name() {
        let place = |s: &str| s.parse::<Place>().unwrap();
        let addr = |s: &str| Place::Addr(s.parse().unwrap());
        assert_eq!(place("192.0.2.10:7000"), addr("192.0.2.10:7000"));
        assert_eq!(place("192.0.2.10"), addr("192.0.2.10:7271"));
        assert_eq!(place("2001:db8::1"), addr("[2001:db8::1]:7271"));
        assert_eq!(place("me@server"), Place::Host("me@server".into()));
    }

    #[test]
    fn daemon_flags_round_trip() {
        let cli = parse(&[
            "daemon",
            "start",
            "--no-quic",
            "--cwd",
            "/tmp",
            "--standalone",
            "-e",
            "htop",
            "-d",
            "10",
        ])
        .unwrap();
        let Some(Cmd::Daemon(args)) = cli.cmd else {
            panic!("not a daemon command")
        };
        assert!(matches!(args.action, Some(DaemonAction::Start)));
        assert_eq!(args.run.command, ["htop", "-d", "10"]);
        let flags = daemon_run_flags(&args.run);
        let again = parse_headless(
            ["owlterm", "daemon", "run"]
                .map(OsString::from)
                .into_iter()
                .chain(flags),
        )
        .unwrap();
        let Some(Cmd::Daemon(again)) = again.cmd else {
            panic!("not a daemon command")
        };
        assert_eq!(again.run.command, ["htop", "-d", "10"]);
        assert!(again.run.standalone && again.run.no_quic);
        assert_eq!(
            again.run.working_directory.as_deref(),
            Some(Path::new("/tmp"))
        );
    }

    #[test]
    fn passwd_shell_returns_absolute_path() {
        assert!(
            passwd_shell()
                .as_deref()
                .is_some_and(|s| s.starts_with('/'))
        );
    }
}
