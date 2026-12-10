# TODO

What is open, as of 2026-12-10. Fixes come first, then features by area. Nothing
under [Features](#features) is scheduled: pick an area before starting one.

Remove an item in the commit that finishes it. What users should know about
missing things is in [docs/limits.md](docs/limits.md).

- [Fixes](#fixes)
- [To test](#to-test)
- [Project](#project)
- [Features](#features)

## Fixes

### Next

- [ ] **A synchronized update that never ends freezes the pane.** A program that
  sends `CSI ? 2026 h` and then crashes leaves the pane on its old screen, and
  everything after it stays hidden until something sends `CSI ? 2026 l`
  (reproduced). The PTY reader in `daemon/pane.rs` never looks at vte's
  `sync_timeout()`. alacritty's event loop does, and calls `stop_sync()`.
- [ ] **Holding Ctrl+Shift+W, E or O repeats the action.** With W that closes one
  pane after the other. `on_key` in `ui/mod.rs` only tells releases apart from
  presses, not repeats. The same branch ignores Alt and Super, so
  Ctrl+Shift+Alt+E splits too.
- [ ] **A QUIC client can stop the daemon.** Status, `ShutdownIfIdle` and reload are
  refused over QUIC, `ClientMsg::Shutdown` isn't. Refuse it as well, then update
  `docs/remote.md`.

### Security

- [ ] `--help` prints the value of `OWLTERM_TOKEN` (reproduced). clap's
  `hide_env_values` stops that.
- [ ] The fallback directory `/tmp/owlterm-<UID>` is used without checking who owns
  it, so another user could create it first and pose as the daemon. Only without
  `XDG_RUNTIME_DIR`.
- [ ] The QUIC token isn't compared in constant time, and failed attempts aren't
  limited.
- [ ] The socket gets mode 0600 only after it is bound. The 0700 directory covers
  that, but `--socket` can point anywhere.

### Robustness

- [ ] `owlterm` without a compositor fails, but leaves the daemon it started
  running. Connect to Wayland first.
- [ ] `quic-cert.der` is written before the QUIC address is bound, and the
  certificate and token are removed on exit even if this daemon runs without QUIC.
  Either can take them away from another daemon in the same directory.
- [ ] A panic while a lock is held poisons it, and every later `lock().unwrap()`
  panics too. The daemon is then stuck with its shells alive.
- [ ] vte keeps an OSC sequence that never ends in memory, without a limit.
- [ ] The queue of messages to a window has no limit.
- [ ] `add_span` looks through all spans of a screen for every styled cell. Slow for
  screens full of links or coloured underlines.
- [ ] A background job that keeps the PTY open after its shell exits also keeps the
  reader task and its file descriptor.
- [ ] `Pane::hangup` can signal a pid that was already reaped and reused.

All but the first two come from reading the code and haven't been reproduced.

### Small

- [ ] `ctl key` knows F1 to F12, the protocol F1 to F35.
- [ ] A config watch that fails later doesn't fall back to checking once a second,
  only to Ctrl+Shift+R.
- [ ] Drop the `catch_unwind` around the parser once an `alacritty_terminal` release
  fixes the panic after 4096 pushed keyboard modes.

## To test

- [ ] A window over QUIC across a `daemon reload`. Only `ctl` has been tried.
- [ ] The steps in `docs/remote.md` between two machines.
- [ ] Accessibility: a keyboard-only pass, and contrast with user colours.

## Project

- [ ] Before going public, check whether `search.rs`, `bindings.rs` and `select.rs`
  contain code from Alacritty or only follow its behaviour. Copied code needs an
  Apache-2.0 notice.
- [ ] CI: build with and without the window, tests, clippy, fmt, `cargo audit`.
- [ ] End-to-end tests in the repository. The scripts so far are kept outside it.

## Features

### Sessions and panes

- [ ] A command to end a detached session
- [ ] Resizing panes; splits are always half and half
- [ ] Named sessions and saved layouts
- [ ] New splits start in the directory of the pane they came from (OSC 7)
- [ ] Size follows the window in use; other windows get a view they can scroll
- [ ] Restoring layout and directories after a crash or reboot
- [ ] Offering a reload when a window meets an older daemon
- [ ] `owlterm lock` / `unlock`: the daemon withholds a session until you
  authenticate (PAM or a session password), by hand or when idle. Pane ids are
  global and any client can address any pane, so this needs a check per pane.

### Keyboard, mouse and clipboard

- [ ] Configurable shortcuts
- [ ] Primary selection and middle-click paste
- [ ] Opening links from the keyboard, and showing where an OSC 8 link leads

### Terminal standards

- [ ] Focus reporting (mode 1004); the mode is kept, but nothing is reported
- [ ] Prompt marks (OSC 133)
- [ ] Progress (OSC 9;4)
- [ ] Light or dark theme queries (`CSI ? 996 n`, mode 2031)
- [ ] Grapheme clusters (mode 2027)
- [ ] Maybe: in-band resize (mode 2048), kitty graphics, sixel

### Looks

- [ ] Colours for the cursor and the selection, built-in light and dark palettes
- [ ] A switch for bold text in bright colours (always on now), minimum contrast
- [ ] Own bold and italic families, a fallback list, line height, baseline offset
- [ ] Box-drawing characters that join between cells
- [ ] Separate horizontal and vertical padding
- [ ] Dimming panes without the focus
- [ ] A small tab or session bar

### Attention

- [ ] Marking panes that want attention (bell, OSC 9, OSC 777, OSC 133)
- [ ] Notifications when no window is in use

### Scripting

- [ ] `ctl wait-for` and `ctl expect PATTERN`, with a timeout
- [ ] `ctl events` as a JSON stream, `ctl state` as JSON
- [ ] Measuring input latency from inside owlterm

### Remote

- [ ] `owlterm deploy [USER@]HOST`: install a headless build over SSH, without root
- [ ] Permanent host keys (Ed25519 with ML-DSA-44) instead of a certificate per
  start, with `owlterm remote trust`
- [ ] `owlterm pair`: connect a device with a one-time QR code
- [ ] `owlterm doctor [--host HOST]`
- [ ] Sending only what changed on a screen, a QUIC stream per pane, connections that
  survive a change of network
- [ ] Showing typed text before the server answers, on slow connections
- [ ] `owlterm-client` as a library crate, for a mobile client
