//! Window UI entry point: connects to the daemon, spawns the network thread,
//! and hands off to the platform window backend.

mod app;
mod config;
mod fonts;
mod handover;
mod host;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(all(test, not(target_os = "macos")))]
#[path = "macos/keyboard.rs"]
mod macos_keyboard;
mod net;
mod pointer;
mod render;
mod shortcuts;
mod typed;
#[cfg(target_os = "linux")]
mod wayland;

use std::ffi::OsString;

use anyhow::Result;
use tokio::sync::mpsc;

use crate::UiArgs;
use crate::cli::Place;
use crate::client;
use crate::daemon;
use crate::proto::{self, ClientMsg, SessionId};
use crate::transport::{Conn, Paths, Target};

pub const APP_ID: &str = "dev.owlterm.Owlterm";

/// Font size without --font-size or a config, in logical pixels.
pub const FONT_SIZE: f32 = 16.0;

/// The session `owlterm attach` asked for, or the one detached last.
async fn pick_session(conn: &mut Conn, wanted: Option<SessionId>) -> Result<SessionId> {
    let sessions = client::sessions(conn).await?;
    let found = match wanted {
        Some(id) => sessions.iter().find(|s| s.id == id),
        None => sessions
            .iter()
            .filter(|s| s.detached.is_some())
            .max_by_key(|s| s.detached),
    };
    match (found, wanted) {
        (Some(s), _) => Ok(s.id),
        (None, Some(id)) => anyhow::bail!("no session {id}; `owlterm ctl sessions` lists them"),
        (None, None) => anyhow::bail!("no detached session; `owlterm ctl sessions` lists them"),
    }
}

/// Tells the daemon that the window goes, when it does: at its end, and
/// when something ended it before, as a compositor that left.
struct Goodbye<'a> {
    rt: &'a tokio::runtime::Runtime,
    current: net::Current,
}

impl Drop for Goodbye<'_> {
    fn drop(&mut self) {
        self.rt.block_on(self.current.close());
    }
}

pub fn run(paths: Paths, args: UiArgs) -> Result<()> {
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (paths, args);
        anyhow::bail!("window UI is not implemented for this platform yet")
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        if !args.take_over {
            return run_platform(paths, args, None);
        }
        daemon::name_process();
        let taken = handover::Taken::read()?;
        let old = taken.old.try_clone()?;
        let done = run_platform(paths, args, Some(taken));
        if let Err(e) = &done {
            old.fails(e);
        }
        done
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn run_platform(mut paths: Paths, mut args: UiArgs, taken: Option<handover::Taken>) -> Result<()> {
    if let Some(taken) = &taken {
        let state = &taken.state;
        paths = Paths::new(Some(state.socket.clone()));
        args.app_id.clone_from(&state.app_id);
        args.title.clone_from(&state.title);
        args.font_size = state.font_size;
        args.attach = Some(Some(state.session));
        args.new_window = true;
    }
    let command = if args.exec.is_empty() {
        args.trailing
    } else {
        args.exec
    };
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()?;
    let standalone = !command.is_empty() || args.dir.is_some();
    if standalone && args.attach.is_some() {
        anyhow::bail!("attach opens a session as it is, without a command or a directory");
    }
    #[cfg(target_os = "linux")]
    // Before a daemon is started for it. What may be shown in the window it
    // is typed in needs no display.
    let prepared = match (&args.attach, &args.conn.quic) {
        (None, None) => Some(wayland::prepare()?),
        _ => None,
    };
    #[cfg(target_os = "macos")]
    let prepared = macos::prepare()?;

    let mut notices = Vec::new();
    let paths = if !standalone {
        if args.conn.quic.is_none() && !args.no_spawn && args.attach.is_none() {
            notices = rt
                .block_on(client::start_daemon(&paths, Some(&paths.socket), &[]))?
                .notices;
        }
        paths
    } else {
        let paths = Paths::standalone();
        let mut flags: Vec<OsString> = vec!["--no-quic".into(), "--standalone".into()];
        if let Some(dir) = &args.dir {
            let dir = std::path::absolute(dir)?;
            if !dir.is_dir() {
                anyhow::bail!("{} is not a directory", dir.display());
            }
            flags.extend(["--working-directory".into(), dir.into_os_string()]);
        }
        if !command.is_empty() {
            flags.push("-e".into());
            flags.extend(command.into_iter().map(OsString::from));
        }
        rt.block_on(client::spawn_daemon(&paths, Some(&paths.socket), &flags))?;
        paths
    };
    for notice in &notices {
        eprintln!("owlterm: {notice}");
    }
    let mut notices: Vec<String> = notices
        .into_iter()
        .map(|n| n.replacen("older", "Older", 1))
        .collect();
    let there = taken.as_ref().and_then(|taken| taken.state.there.clone());
    let named = there.as_ref().and_then(|place| place.host.clone());
    let target = match there {
        Some(place) => place.into(),
        None => args.conn.target(&paths)?,
    };
    let daemon_host = match (&args.conn.quic, &target) {
        _ if taken.is_some() => named,
        // Without the user, as for a pane with ssh.
        (Some(Place::Host(name)), _) => Some(name.rsplit('@').next().unwrap_or(name).to_owned()),
        (_, Target::Quic { addr, .. }) if !addr.ip().is_loopback() => Some(addr.ip().to_string()),
        _ => None,
    };
    let mut conn = rt.block_on(client::connect(&target))?;
    let join = match args.attach {
        Some(wanted) => {
            if !args.new_window
                && rt
                    .block_on(client::switch_here(&mut conn, wanted))?
                    .is_some()
            {
                rt.block_on(conn.close());
                return Ok(());
            }
            Some(rt.block_on(pick_session(&mut conn, wanted))?)
        }
        None => None,
    };
    // Options for a window ask for one.
    let own_window = args.new_window
        || args.font_size.is_some()
        || args.title.is_some()
        || args.screenshot.is_some()
        || args.app_id != APP_ID;
    if !own_window && let Some(place) = target.place(join, daemon_host.clone())? {
        // It answered: what is wrong with it has been said in the pane.
        if rt.block_on(client::visit_here(&paths.socket, place))? {
            rt.block_on(conn.close());
            return Ok(());
        }
    }
    #[cfg(target_os = "linux")]
    let (ui_tx, ui_rx, ping_rx) = wayland::make_ui_channel()?;
    #[cfg(target_os = "macos")]
    let (ui_tx, ui_rx) = macos::make_ui_channel()?;

    let loaded = config::Config::load();
    let home = match taken.as_ref().and_then(|t| Some((t.state.home?, t))) {
        Some((session, taken)) => {
            let here = Target::Unix(paths.socket.clone());
            let said = net::Said {
                config: Some(loaded.config.term()),
                size: Some(taken.state.grid),
            };
            Some(rt.block_on(net::Home::open(here, session, said, ui_tx.clone()))?)
        }
        None => None,
    };
    let current = net::Current::new(&conn, &target, daemon_host.clone(), home.as_ref());
    let remote = matches!(target, Target::Quic { .. });
    let _goodbye = Goodbye {
        rt: &rt,
        current: current.clone(),
    };
    let runtime = rt.handle().clone();
    let version = conn.agreed.map_or(0, |a| a.version);
    if version < proto::SESSIONS {
        eprintln!(
            "owlterm: the daemon speaks protocol {version}, from before sessions: every \
             window shows the same panes until it restarts (`owlterm daemon stop` ends them)"
        );
        notices.push("Older daemon: windows share panes until it restarts".to_owned());
    }

    let visiting = home.is_some();
    let options = handover::Options {
        socket: std::path::absolute(&paths.socket)?,
        app_id: args.app_id.clone(),
        title: args.title.clone(),
        font_size: args.font_size,
    };
    let (ui, shown) = (ui_tx.clone(), current.clone());
    let (net_tx, net_rx) = mpsc::unbounded_channel::<ClientMsg>();
    let (leave_tx, leave_rx) = mpsc::unbounded_channel();
    std::thread::Builder::new()
        .name("owlterm-net".into())
        .spawn(move || {
            runtime.block_on(net::network(
                conn, target, ui_tx, net_rx, leave_rx, current, home,
            ))
        })?;

    #[cfg(target_os = "linux")]
    let (maximized, fullscreen) = taken
        .as_ref()
        .map_or((false, false), |t| (t.state.maximized, t.state.fullscreen));
    let init = app::Init {
        config: loaded,
        options,
        taken,
        ui,
        shown,
        remote,
        visiting,
        daemon_host,
        notices,
        count_detached: remote && join.is_none() && version >= proto::SESSIONS,
        join,
        standalone,
        fixed_title: args.title.is_some(),
        net: net_tx,
        leave: leave_tx,
        screenshot: args.screenshot,
        exit_after_screenshot: args.exit_after_screenshot,
    };

    #[cfg(target_os = "linux")]
    {
        let wl = prepared.map_or_else(wayland::prepare, Ok)?;
        let opts = wayland::WindowOpts {
            app_id: args.app_id,
            title: args.title.unwrap_or_else(|| "owlterm".to_owned()),
            maximized,
            fullscreen,
        };
        wayland::run_loop(wl, init, ui_rx, ping_rx, opts)
    }
    #[cfg(target_os = "macos")]
    {
        let opts = macos::WindowOpts {
            title: args.title.unwrap_or_else(|| "owlterm".to_owned()),
        };
        macos::run_loop(prepared, init, ui_rx, opts)
    }
}
