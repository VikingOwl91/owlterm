# TODO

What is open, as of 2026-12-13. Fixes come first, then features by area. Nothing
under [Features](#features) is scheduled: pick an area before starting one.

Remove an item in the commit that finishes it. What users should know about
missing things is in [docs/limits.md](docs/limits.md).

- [Fixes](#fixes)
- [To test](#to-test)
- [Project](#project)
- [Features](#features)

## Fixes

### Small

- [ ] Drop the `catch_unwind` around the parser once an `alacritty_terminal` release
  fixes the panic after 4096 pushed keyboard modes. 0.26.0 is the newest and
  still has it; the fix is on their main branch.
- [ ] Take the `vte` release after 0.15.0. Until then a character can get lost after
  one that two reads split.
- [ ] A window over QUIC keeps the connection it started with for its last
  goodbye. After a reload that one is closed already, so the daemon may learn that
  the window is gone only when the connection times out. Read in `ui::run`, not
  tried.
- [ ] `search_keeps_focus_out_of_view_and_on_overlaps` failed once in about 700 runs
  of all tests under load: after 2 seconds the pane showed 4 of 30 lines. The
  cause is unknown.

## To test

- [ ] The steps in `docs/remote.md` between two machines.
- [ ] Accessibility: a keyboard-only pass, and contrast with user colours.

## Project

- [ ] More end-to-end tests with a window. `tests/window.rs` covers keys, sessions,
  a reload, scrolling, search, vi mode with copy and paste, and config reload.
  Open: what needs a pointer (selection, links, the wheel, a click on the message), for which a
  helper for the virtual pointer has to come into the repository, with a
  dependency for tests. What only shows in the picture (colours, cursor shapes,
  opacity) needs screenshots. The scripts for all of these are kept outside the
  repository.
- [ ] Running `tests/window.rs` on GitHub: cage and wtype in a job of their own.
- [ ] A reload into a build that keeps screens in another form, refused and forced,
  as an end-to-end test. It needs a second build, or a way to tell one build to
  claim another form.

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
