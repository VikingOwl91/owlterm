//! The command line of `owlterm` with a window: the commands of `cli.rs`,
//! and those that open one.

use std::ffi::OsString;
use std::path::PathBuf;

use anyhow::Result;
use clap::{Args, CommandFactory, FromArgMatches, Parser, Subcommand};

use crate::cli::{self, ConnArgs};
use crate::transport::Paths;
use crate::{proto, ui};

/// A daemon-backed tiling terminal. The daemon runs the shells; `ui` is only
/// a window onto it.
#[derive(Parser)]
#[command(name = "owlterm", version)]
struct Cli {
    /// Daemon socket. The QUIC cert and token live in the same directory.
    #[arg(long, global = true, env = "OWLTERM_SOCKET")]
    socket: Option<PathBuf>,
    /// Without a subcommand, owlterm opens a window: `owlterm ui`.
    #[command(flatten)]
    ui: UiArgs,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Open a Wayland window attached to the daemon (the default).
    Ui(UiArgs),
    /// Open a window on a session left running when its window closed:
    /// SESSION, or the one detached last. `owlterm ctl sessions` lists them.
    Attach {
        session: Option<proto::SessionId>,
        #[command(flatten)]
        ui: UiArgs,
    },
    #[command(flatten)]
    Other(cli::Cmd),
}

#[derive(Args)]
pub struct UiArgs {
    #[command(flatten)]
    pub conn: ConnArgs,
    /// Font size in pixels [default: font.size from config.toml, or 16].
    #[arg(long)]
    pub font_size: Option<f32>,
    /// Do not start a daemon when none is running.
    #[arg(long)]
    pub no_spawn: bool,
    /// Open a window of its own also when typed in an owlterm window, which
    /// would show the session itself with --quic or `owlterm attach`.
    #[arg(long)]
    pub new_window: bool,
    /// Debug: write the first fully drawn frame as a PPM image to this path.
    #[arg(long, value_name = "PATH")]
    pub screenshot: Option<PathBuf>,
    /// Debug: exit after writing the screenshot.
    #[arg(long, requires = "screenshot")]
    pub exit_after_screenshot: bool,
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
    pub exec: Vec<String>,
    /// Same as -e: `owlterm -- CMD [ARGS]...`.
    #[arg(last = true, value_name = "CMD", conflicts_with_all = ["exec", "quic"])]
    pub trailing: Vec<String>,
    /// Start the shell (or CMD) in DIR, in a window of its own.
    #[arg(
        long = "working-directory",
        visible_alias = "cwd",
        value_name = "DIR",
        conflicts_with = "quic"
    )]
    pub dir: Option<PathBuf>,
    /// Wayland app_id, for compositor window rules.
    #[arg(long, value_name = "ID", default_value = ui::APP_ID)]
    pub app_id: String,
    /// Fixed window title, which programs in the terminal cannot change.
    #[arg(long)]
    pub title: Option<String>,
    /// Go on for a window of an older owlterm, which says on stdin what it
    /// shows. Set by that window after an update, never by hand.
    #[arg(long, hide = true)]
    pub take_over: bool,
    /// Set by `owlterm attach`: the session to show, or None for the one
    /// detached last.
    #[arg(skip)]
    pub attach: Option<Option<proto::SessionId>>,
}

pub fn main() -> Result<()> {
    let cli = parse_cli(std::env::args_os()).unwrap_or_else(|e| e.exit());
    let args = match cli.cmd {
        None => cli.ui,
        Some(Cmd::Ui(args)) => args,
        Some(Cmd::Attach { session, mut ui }) => {
            ui.attach = Some(session);
            ui
        }
        Some(Cmd::Other(cmd)) => return cli::run(cmd, cli.socket),
    };
    ui::run(Paths::new(cli.socket), args)
}

/// Parses the command line. Window options belong to bare `owlterm` (or
/// `owlterm ui`); given before another subcommand they would be ignored,
/// so that is an error.
fn parse_cli<I, T>(args: I) -> Result<Cli, clap::Error>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let mut command = Cli::command();
    let matches = command.try_get_matches_from_mut(args)?;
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
    let cli = Cli::from_arg_matches(&matches)?;
    let other = match &cli.cmd {
        Some(Cmd::Other(cmd)) => Some(cmd),
        _ => None,
    };
    cli::check(&mut command, &matches, other)?;
    Ok(cli)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        parse_cli(std::iter::once("owlterm").chain(args.iter().copied()))
    }

    #[test]
    fn exec_takes_everything_after_it() {
        let cli = parse(&["--title", "t", "-e", "nvim", "-c", "foo", "--title", "x"]).unwrap();
        assert!(cli.cmd.is_none());
        assert_eq!(cli.ui.title.as_deref(), Some("t"));
        assert_eq!(cli.ui.exec, ["nvim", "-c", "foo", "--title", "x"]);
    }

    #[test]
    fn double_dash_and_cwd() {
        let cli = parse(&["--cwd", "/tmp", "--app-id", "float", "--", "btop", "--help"]).unwrap();
        assert_eq!(cli.ui.trailing, ["btop", "--help"]);
        assert_eq!(cli.ui.dir.as_deref(), Some(Path::new("/tmp")));
        assert_eq!(cli.ui.app_id, "float");
        assert_eq!(parse(&[]).unwrap().ui.app_id, ui::APP_ID);
    }

    #[test]
    fn window_options_rejected_before_subcommands() {
        assert!(parse(&["--title", "t", "daemon"]).is_err());
        assert!(parse(&["-e", "true", "--", "x"]).is_ok_and(|c| c.ui.exec == ["true", "--", "x"]));
        assert!(parse(&["--quic", "127.0.0.1:1", "-e", "true"]).is_err());
        assert!(parse(&["--socket", "/s", "ctl", "list"]).is_ok());
        assert!(parse(&["--quic", "server"]).is_ok());
    }
}
