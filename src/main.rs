/// `print!`/`println!` for command output that may go into a pipe. A reader
/// that stops early (`| head`) ends the process quietly instead of making
/// it panic.
macro_rules! out {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        if let Err(e) = write!(std::io::stdout(), $($arg)*) {
            $crate::stdout_failed(e)
        }
    }};
}
macro_rules! outln {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        if let Err(e) = writeln!(std::io::stdout(), $($arg)*) {
            $crate::stdout_failed(e)
        }
    }};
}

mod client;
mod ctl;
mod daemon;
mod deploy;
mod doctor;
mod links;
mod pair;
mod palette;
mod proto;
mod ready;
// The window's drag preview, checked against the daemon in tests.
#[cfg(any(feature = "ui", test))]
mod select;
mod transport;
#[cfg(feature = "ui")]
mod ui;

use std::ffi::OsString;
use std::net::SocketAddr;
#[cfg(test)]
use std::path::Path;
use std::path::PathBuf;

use anyhow::Result;
use clap::{Args, Parser, Subcommand};

use transport::{Paths, Target};

/// A daemon-backed tiling terminal. The daemon runs the shells; `ui` is only
/// a window onto it.
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// Daemon socket. The QUIC cert and token live in the same directory.
    #[arg(long, global = true, env = "OWLTERM_SOCKET")]
    socket: Option<PathBuf>,
    /// Without a subcommand, owlterm opens a window: `owlterm ui`.
    #[cfg(feature = "ui")]
    #[command(flatten)]
    ui: UiArgs,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Open a Wayland window attached to the daemon (the default).
    #[cfg(feature = "ui")]
    Ui(UiArgs),
    /// Open a window on a session left running when its window closed:
    /// SESSION, or the one detached last. `owlterm ctl sessions` lists them.
    #[cfg(feature = "ui")]
    Attach {
        session: Option<proto::SessionId>,
        #[command(flatten)]
        ui: UiArgs,
    },
    /// Run or manage the daemon that owns the terminals.
    Daemon(DaemonArgs),
    /// Check this machine for what a window needs to reach its daemon: the
    /// socket, the certificate, the token and the protocol range. Exits 1
    /// when a check fails.
    Doctor,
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
    /// Trust a daemon on another machine over QUIC.
    Remote {
        #[command(subcommand)]
        cmd: RemoteCmd,
    },
}

#[derive(Subcommand)]
enum RemoteCmd {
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
    /// Connect over QUIC to this address instead of the Unix socket.
    #[arg(long, value_name = "ADDR")]
    quic: Option<SocketAddr>,
    /// Daemon certificate to pin (default: the one `owlterm pair` or
    /// `owlterm remote trust` stored for ADDR, else this daemon's own).
    #[arg(long, requires = "quic")]
    cert: Option<PathBuf>,
    /// QUIC access token (default: the one from `owlterm pair` for ADDR,
    /// else read from next to the socket). That
    /// it needs --quic is checked in `parse_cli`: only for one given
    /// here, not for one that the environment holds.
    #[arg(long, env = "OWLTERM_TOKEN", hide_env_values = true)]
    token: Option<String>,
}

impl ConnArgs {
    fn target(&self, paths: &Paths) -> Target {
        match self.quic {
            None => Target::Unix(paths.socket.clone()),
            Some(addr) => Target::Quic {
                addr,
                cert: self.cert.clone().unwrap_or_else(|| paths.cert_for(addr)),
                token: self.token.clone(),
                token_file: paths.token_for(addr),
            },
        }
    }
}

#[cfg(feature = "ui")]
#[derive(Args)]
pub struct UiArgs {
    #[command(flatten)]
    conn: ConnArgs,
    /// Font size in pixels [default: font.size from config.toml, or 16].
    #[arg(long)]
    font_size: Option<f32>,
    /// Do not start a daemon when none is running.
    #[arg(long)]
    no_spawn: bool,
    /// Open a window of its own also when typed in an owlterm window, which
    /// would show the session itself with --quic or `owlterm attach`.
    #[arg(long)]
    new_window: bool,
    /// Debug: write the first fully drawn frame as a PPM image to this path.
    #[arg(long, value_name = "PATH")]
    screenshot: Option<PathBuf>,
    /// Debug: exit after writing the screenshot.
    #[arg(long, requires = "screenshot")]
    exit_after_screenshot: bool,
    /// Run CMD instead of the shell, in a window of its own that closes
    /// with it. Everything after -e belongs to the command.
    #[arg(
        short = 'e',
        long = "command",
        num_args = 1..,
        allow_hyphen_values = true,
        value_name = "CMD",
        conflicts_with = "quic"
    )]
    exec: Vec<String>,
    /// Same as -e: `owlterm -- CMD [ARGS]...`.
    #[arg(last = true, value_name = "CMD", conflicts_with_all = ["exec", "quic"])]
    trailing: Vec<String>,
    /// Start the shell (or CMD) in DIR, in a window of its own.
    #[arg(
        long = "working-directory",
        visible_alias = "cwd",
        value_name = "DIR",
        conflicts_with = "quic"
    )]
    dir: Option<PathBuf>,
    /// Wayland app_id, for compositor window rules.
    #[arg(long, value_name = "ID", default_value = ui::APP_ID)]
    app_id: String,
    /// Fixed window title, which programs in the terminal cannot change.
    #[arg(long)]
    title: Option<String>,
    /// Set by `owlterm attach`: the session to show, or None for the one
    /// detached last.
    #[arg(skip)]
    attach: Option<Option<proto::SessionId>>,
}

#[derive(Args)]
struct DaemonArgs {
    #[command(subcommand)]
    action: Option<DaemonAction>,
    #[command(flatten)]
    run: DaemonRunArgs,
}

#[derive(Args, Clone)]
struct DaemonRunArgs {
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
enum DaemonAction {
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
    /// The forms of saved state this build reads, for a daemon about to
    /// hand itself over to it.
    #[command(hide = true)]
    StateFormat,
}

fn main() -> Result<()> {
    let cli = parse_cli(std::env::args_os()).unwrap_or_else(|e| e.exit());
    let paths = Paths::new(cli.socket.clone());
    match cli.cmd {
        #[cfg(feature = "ui")]
        None => ui::run(paths, cli.ui),
        #[cfg(not(feature = "ui"))]
        None => {
            Cli::parse_from(["owlterm", "--help"]);
            Ok(())
        }
        #[cfg(feature = "ui")]
        Some(Cmd::Ui(args)) => ui::run(paths, args),
        #[cfg(feature = "ui")]
        Some(Cmd::Attach { session, mut ui }) => {
            ui.attach = Some(session);
            ui::run(paths, ui)
        }
        Some(Cmd::Daemon(args)) => {
            // Started from an fd by the daemon it replaces, the process
            // would be named after that fd's number.
            if args.run.restore_fd.is_some() {
                daemon::name_process();
            }
            runtime()?.block_on(daemon_cmd(paths, cli.socket, args))
        }
        Some(Cmd::Doctor) => {
            if !runtime()?.block_on(doctor::run(&paths)) {
                std::process::exit(1);
            }
            Ok(())
        }
        Some(Cmd::Remote {
            cmd:
                RemoteCmd::Trust {
                    quic,
                    cert,
                    replace,
                },
        }) => {
            let (path, stored) =
                runtime()?.block_on(transport::trust(quic, &cert, &paths, replace))?;
            let state = if stored { "trusted" } else { "already trusted" };
            outln!("{state} {quic}: {}", path.display());
            Ok(())
        }
        Some(Cmd::Pair(args)) => runtime()?.block_on(pair::run(&paths, args)),
        Some(Cmd::Ctl { conn, cmd }) => {
            let ended = runtime()?.block_on(ctl::run(conn.target(&paths), cmd))?;
            if ended == ctl::Ended::TimedOut {
                std::process::exit(ctl::Ended::TIMED_OUT);
            }
            Ok(())
        }
        Some(Cmd::Deploy(args)) => deploy::run(args),
    }
}

/// Parses the command line. Window options belong to bare `owlterm` (or
/// `owlterm ui`); given before another subcommand they would be ignored,
/// so that is an error.
fn parse_cli<I, T>(args: I) -> Result<Cli, clap::Error>
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    use clap::{CommandFactory, FromArgMatches};
    let mut command = Cli::command();
    let matches = command.try_get_matches_from_mut(args)?;
    #[cfg(feature = "ui")]
    if let Some((name, _)) = matches.subcommand() {
        let window_args = UiArgs::augment_args(clap::Command::new("ui"));
        if let Some(arg) = window_args.get_arguments().find(|arg| {
            matches.value_source(arg.get_id().as_str())
                == Some(clap::parser::ValueSource::CommandLine)
        }) {
            let flag = arg.get_long().unwrap_or(arg.get_id().as_str());
            return Err(command.error(
                clap::error::ErrorKind::ArgumentConflict,
                format!("--{flag} is a window option and cannot be used with `{name}`"),
            ));
        }
    }
    // A token in the environment is there for every command, also for
    // those that go to the local daemon and have no use for it.
    let mut given = Some(&matches);
    while let Some(matches) = given {
        let typed = matches!(matches.try_get_one::<String>("token"), Ok(Some(_)))
            && matches.value_source("token") == Some(clap::parser::ValueSource::CommandLine);
        if typed && !matches!(matches.try_get_one::<SocketAddr>("quic"), Ok(Some(_))) {
            return Err(command.error(
                clap::error::ErrorKind::MissingRequiredArgument,
                "--token is for a connection over QUIC: give --quic <ADDR> too",
            ));
        }
        given = matches.subcommand().map(|(_, matches)| matches);
    }
    let cli = Cli::from_arg_matches(&matches)?;
    if let Some(Cmd::Ctl { cmd, .. }) = &cli.cmd
        && let Some(conflict) = cmd.conflict()
    {
        return Err(command.error(clap::error::ErrorKind::ArgumentConflict, conflict));
    }
    Ok(cli)
}

fn stdout_failed(e: std::io::Error) -> ! {
    if e.kind() == std::io::ErrorKind::BrokenPipe {
        std::process::exit(0);
    }
    eprintln!("owlterm: writing to stdout: {e}");
    std::process::exit(1);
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
            for notice in client::start_daemon(&paths, socket.as_deref(), &flags).await? {
                eprintln!("owlterm: {notice}");
            }
            outln!("daemon listening on {}", paths.socket.display());
            Ok(())
        }
        DaemonAction::Stop => {
            ctl::run(target, ctl::CtlCmd::Shutdown).await?;
            outln!("daemon stopped");
            Ok(())
        }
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
    use super::*;

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        parse_cli(std::iter::once("owlterm").chain(args.iter().copied()))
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
        let hidden = tokens(&<Cli as clap::CommandFactory>::command());
        assert!(!hidden.is_empty());
        assert!(hidden.iter().all(|&h| h), "{hidden:?}");
    }

    #[cfg(feature = "ui")]
    #[test]
    fn exec_takes_everything_after_it() {
        let cli = parse(&["--title", "t", "-e", "nvim", "-c", "foo", "--title", "x"]).unwrap();
        assert!(cli.cmd.is_none());
        assert_eq!(cli.ui.title.as_deref(), Some("t"));
        assert_eq!(cli.ui.exec, ["nvim", "-c", "foo", "--title", "x"]);
    }

    #[cfg(feature = "ui")]
    #[test]
    fn double_dash_and_cwd() {
        let cli = parse(&["--cwd", "/tmp", "--app-id", "float", "--", "btop", "--help"]).unwrap();
        assert_eq!(cli.ui.trailing, ["btop", "--help"]);
        assert_eq!(cli.ui.dir.as_deref(), Some(Path::new("/tmp")));
        assert_eq!(cli.ui.app_id, "float");
        assert_eq!(parse(&[]).unwrap().ui.app_id, ui::APP_ID);
    }

    #[cfg(feature = "ui")]
    #[test]
    fn window_options_rejected_before_subcommands() {
        assert!(parse(&["--title", "t", "daemon"]).is_err());
        assert!(parse(&["-e", "true", "--", "x"]).is_ok_and(|c| c.ui.exec == ["true", "--", "x"]));
        assert!(parse(&["--quic", "127.0.0.1:1", "-e", "true"]).is_err());
        assert!(parse(&["--socket", "/s", "ctl", "list"]).is_ok());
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
        let again = parse_cli(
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
