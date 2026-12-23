# TODO

What is open, as of 2026-12-21. Fixes come first, then features by area. Nothing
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
  still has it; the fix is on their main branch since 2026-10-16 ("Fix Kitty
  keyboard mode stack size limit"), which is 0.26.1-dev.
- [ ] Take the `vte` release after 0.15.0. Until then a character can get lost after
  one that two reads split. The fix is on their main branch since 2026-11-28
  ("Fix partial utf8 parsing"), under Unreleased in their changelog.
- [ ] `search_keeps_focus_out_of_view_and_on_overlaps` failed once in about 700 runs
  of all tests under load: after 2 seconds the pane showed 4 of 30 lines. The
  cause is unknown. Showing the 30 lines alone did not fail in 15000 runs, 48 at
  a time: it takes more than that step.
- [ ] Combining characters (`cell.zerowidth()`) are dropped when building the
  wire `Cell` in `src/daemon/pane.rs`, so decomposed accents and emoji
  ZWJ/VS16 sequences lose their trailing codepoints.

## To test

- [ ] The steps in `docs/remote.md` between two machines. The tests follow them on
  one, from a place that only has copies of the certificate and the token; a
  network between two machines is what they leave out.
- [ ] A window over QUIC while its computer really changes from one Wi-Fi to another
  or sleeps, on Linux and macOS. Tried so far between network namespaces on one
  Linux machine; `cargo test` covers it on loopback only.
- [ ] A window over QUIC that the compositor closes after a reload of its daemon:
  the daemon should hear of it at once. The window closes the connection it has
  now, but no test shows that it matters: cage closes no window, and a window
  whose compositor left was heard at once after a reload before as well.
- [ ] Accessibility with a person: a session by keyboard alone, a magnifier, a
  light theme. What reading the code and the contrast of the built-in colours gave
  is in [docs/limits.md](docs/limits.md#accessibility).

- [ ] `owlterm doctor --host HOST --ssh` against a server with firewalld, and with
  other firewalls that turn a packet away instead of dropping it. Tried between
  network namespaces on one Linux machine.
- [ ] `ctl expect` and `ctl wait-for` over QUIC, and `wait-for` against a daemon
  older than protocol 16. The tests run them on the local socket of a current
  daemon.
- [ ] That a window opens no more links than keys were pressed in it. The key
  that opens one is tested, the limit is not.
- [ ] A window that updates itself after `daemon reload` on GNOME and KDE. Tried on
  cage and sway, without a screen.
- [ ] macOS UI on real Intel and Apple Silicon hardware: international keyboard
  layouts, `keyboard.option_as_alt`, IME and dead keys, Retina scaling,
  `NSVisualEffectView` blur, `Owlterm.app` login-shell startup and `daemon reload`.

## Project

- [ ] The test of an output with a scale does not run on GitHub: the cage 0.1.5 of
  Ubuntu 24.04 ends when it is given one. It runs once the job has a newer cage.
- [ ] Mention supported terminal protocols (kitty keyboard, styled underlines,
  OSC 8/52) in `README.md` so they are visible before opening `docs/programs.md`.

## Features

### Sessions and panes

- [ ] Resizing panes; splits are always half and half
- [ ] Named sessions and saved layouts
- [ ] New splits start in the directory of the pane they came from (OSC 7)
- [ ] Size follows the window in use; other windows get a view they can scroll
- [ ] Restoring layout and directories after a crash or reboot
- [ ] Offering a reload when a window meets an older daemon
- [ ] On macOS, open windows that update themselves after `daemon reload`, as on Linux
- [ ] `owlterm lock` / `unlock`: the daemon withholds a session until you
  authenticate (PAM or a session password), by hand or when idle. Pane ids are
  global and any client can address any pane, so this needs a check per pane.

### Keyboard, mouse and clipboard

- [ ] Configurable shortcuts
- [ ] Primary selection and middle-click paste
- [ ] A mark for the link under the vi cursor, and showing where an OSC 8 link
  leads
- [ ] Kitty keyboard protocol base-layout key (flag 4 third field, for
  physical key bindings on QWERTZ and non-Latin layouts)

### Terminal standards

- [ ] Focus reporting (mode 1004); the mode is kept, but nothing is reported
- [ ] Prompt marks (OSC 133)
- [ ] Progress (OSC 9;4)
- [ ] Light or dark theme queries (`CSI ? 996 n`, mode 2031)
- [ ] Grapheme clusters (mode 2027)
- [ ] Maybe: in-band resize (mode 2048), pointer shapes (OSC 22), text sizing
  (OSC 66), clipboard (OSC 5522), kitty graphics (needs daemon-side image
  storage and cached wire transfer), sixel

### Looks

- [ ] Colours for the cursor and the selection, built-in light and dark palettes
- [ ] Named themes (e.g. reading `owlnest` theme TOMLs, or optional
  `owlkit::theme` if split from its `ui` feature with a 16-colour ANSI table)
- [ ] An app icon (`AppIcon.icns`) for `Owlterm.app`
- [ ] A switch for bold text in bright colours (always on now), minimum contrast
- [ ] Own bold and italic families, a fallback list, line height, baseline offset
- [ ] Box-drawing characters that join between cells
- [ ] Separate horizontal and vertical padding
- [ ] Dimming panes without the focus
- [ ] A small tab or session bar

### Attention

- [ ] Marking panes that want attention (bell, OSC 9, OSC 99, OSC 777, OSC 133)
- [ ] Notifications when no window is in use

### Scripting

- [ ] `ctl events` as a JSON stream, `ctl state` as JSON
- [ ] Measuring input latency from inside owlterm

### Remote

- [ ] Permanent host keys (Ed25519 with ML-DSA-44) instead of a certificate per
  start, with `owlterm remote trust`
- [ ] A QR code of `owlterm pair`, for a client with a camera
- [ ] Sending only what changed on a screen, a QUIC stream per pane
- [ ] `owlterm-client` as a library crate, for a mobile client
