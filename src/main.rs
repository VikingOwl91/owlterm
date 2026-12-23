//! `owlterm`: the window, the daemon and the commands that drive it. Built
//! without the `ui` feature it has no window, like `owlterm-headless`.

#[macro_use]
mod out;

mod cli;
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
mod service;
mod setup;
// The window's drag preview, checked against the daemon in tests.
#[cfg(any(feature = "ui", test))]
mod select;
mod transport;
#[cfg(feature = "ui")]
mod ui;
#[cfg(feature = "ui")]
mod window;

#[cfg(feature = "ui")]
use window::UiArgs;

/// Whether this binary is one without a window, as `owlterm deploy` copies.
const HEADLESS: bool = cfg!(not(feature = "ui"));

fn main() -> anyhow::Result<()> {
    #[cfg(feature = "ui")]
    return window::main();
    #[cfg(not(feature = "ui"))]
    return cli::headless();
}
