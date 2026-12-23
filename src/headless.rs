//! `owlterm-headless`: owlterm without its window, built beside it so that
//! `owlterm deploy` has something to copy to a machine without a display.
//! It is `owlterm` built with `--no-default-features` in all but name.
//!
//! One build has one set of features for all its binaries, so `ui` is on here
//! too. What keeps the window out is that this file does not name its modules:
//! crates nobody refers to are not linked, nor are their libraries.

// What only the window uses. `owlterm` built without `ui` has the lint on.
#![allow(dead_code)]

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
// The daemon's tests check it.
#[cfg(test)]
mod select;
mod transport;

/// Whether this binary is one without a window, as `owlterm deploy` copies.
const HEADLESS: bool = true;

fn main() -> anyhow::Result<()> {
    cli::headless()
}
