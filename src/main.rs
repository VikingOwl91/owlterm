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
mod proto;
mod ready;
mod transport;
#[cfg(feature = "wayland")]
mod ui;

use std::net::SocketAddr;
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
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Open a Wayland window attached to the daemon (the default).
    #[cfg(feature = "wayland")]
    Ui(UiArgs),
    /// Run or manage the daemon that owns the terminals.
    Daemon(DaemonArgs),
    /// Drive the daemon from the command line, without a window.
    Ctl {
        #[command(flatten)]
        conn: ConnArgs,
        #[command(subcommand)]
        cmd: ctl::CtlCmd,
    },
}

#[derive(Args, Clone)]
pub struct ConnArgs {
    /// Connect over QUIC to this address instead of the Unix socket.
    #[arg(long, value_name = "ADDR")]
    quic: Option<SocketAddr>,
    /// Daemon certificate to pin (default: next to the socket).
    #[arg(long, requires = "quic")]
    cert: Option<PathBuf>,
    /// QUIC access token (default: read from next to the socket).
    #[arg(long, env = "OWLTERM_TOKEN", requires = "quic")]
    token: Option<String>,
}

impl ConnArgs {
    fn target(&self, paths: &Paths) -> Target {
        match self.quic {
            None => Target::Unix(paths.socket.clone()),
            Some(addr) => Target::Quic {
                addr,
                cert: self.cert.clone().unwrap_or_else(|| paths.cert.clone()),
                token: self.token.clone(),
                token_file: paths.token.clone(),
            },
        }
    }
}

#[cfg(feature = "wayland")]
#[derive(Args)]
pub struct UiArgs {
    #[command(flatten)]
    conn: ConnArgs,
    /// Font size in pixels.
    #[arg(long, default_value_t = 16.0)]
    font_size: f32,
    /// Do not start a daemon when none is running.
    #[arg(long)]
    no_spawn: bool,
    /// Debug: write the first fully drawn frame as a PPM image to this path.
    #[arg(long, value_name = "PATH")]
    screenshot: Option<PathBuf>,
    /// Debug: exit after writing the screenshot.
    #[arg(long, requires = "screenshot")]
    exit_after_screenshot: bool,
}

#[cfg(feature = "wayland")]
impl UiArgs {
    fn from_cli_defaults() -> Result<Self> {
        use clap::FromArgMatches;
        let matches = Self::augment_args(clap::Command::new("ui")).try_get_matches_from(["ui"])?;
        Ok(Self::from_arg_matches(&matches)?)
    }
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
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let paths = Paths::new(cli.socket.clone());
    match cli.cmd {
        // Bare `owlterm` is `owlterm ui` with its defaults, parsed by clap so
        // the defaults live in one place.
        #[cfg(feature = "wayland")]
        None => ui::run(paths, UiArgs::from_cli_defaults()?),
        #[cfg(not(feature = "wayland"))]
        None => {
            Cli::parse_from(["owlterm", "--help"]);
            Ok(())
        }
        #[cfg(feature = "wayland")]
        Some(Cmd::Ui(args)) => ui::run(paths, args),
        Some(Cmd::Daemon(args)) => runtime()?.block_on(daemon_cmd(paths, cli.socket, args)),
        Some(Cmd::Ctl { conn, cmd }) => runtime()?.block_on(ctl::run(conn.target(&paths), cmd)),
    }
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

async fn daemon_cmd(paths: Paths, socket: Option<PathBuf>, args: DaemonArgs) -> Result<()> {
    let target = Target::Unix(paths.socket.clone());
    match args.action.unwrap_or(DaemonAction::Run) {
        DaemonAction::Run => {
            let shell = args
                .run
                .shell
                .or_else(|| std::env::var("SHELL").ok())
                .unwrap_or_else(|| "/bin/sh".into());
            let quic = (!args.run.no_quic).then_some(args.run.listen_quic);
            daemon::run(daemon::DaemonOpts { paths, quic, shell }).await
        }
        DaemonAction::Start => {
            client::spawn_daemon(&paths, socket.as_deref(), &daemon_run_flags(&args.run)).await?;
            outln!("daemon listening on {}", paths.socket.display());
            Ok(())
        }
        DaemonAction::Stop => {
            ctl::run(target, ctl::CtlCmd::Shutdown).await?;
            outln!("daemon stopped");
            Ok(())
        }
        DaemonAction::Status => match client::connect(&target).await {
            Ok(conn) => {
                conn.close().await;
                outln!("running on {}", paths.socket.display());
                ctl::run(target, ctl::CtlCmd::List).await
            }
            Err(e) => {
                outln!("not running ({e:#})");
                std::process::exit(3);
            }
        },
    }
}

fn daemon_run_flags(run: &DaemonRunArgs) -> Vec<String> {
    let mut flags = vec!["--listen-quic".to_owned(), run.listen_quic.to_string()];
    if run.no_quic {
        flags.push("--no-quic".into());
    }
    if let Some(shell) = &run.shell {
        flags.extend(["--shell".into(), shell.clone()]);
    }
    flags
}
