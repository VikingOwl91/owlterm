# Development

## Building

```sh
cargo build --release                        # everything
cargo build --release --no-default-features  # daemon and ctl only, no display libraries
cargo test
```

The first one makes two binaries: `owlterm`, and `owlterm-headless` without the
window, which [`owlterm deploy`](remote.md#deploying-a-headless-build) copies to
servers. Both have the `ui` feature on, as one build has one set of features. The
second links no display library because `src/headless.rs` doesn't name the window's
modules, so **a module both use must not refer to `ui` or its crates**.

**Building outside this repository?** Set `AWS_LC_SYS_NO_JITTER_ENTROPY=1`, for
example for `cargo install --git`. It saves about 30 ms at the start of every
process that needs random numbers, because aws-lc then seeds from `getrandom(2)`
instead of CPU jitter. Inside the repository `.cargo/config.toml` does it for you,
but Cargo only reads that file for builds started here.

### Checks

GitHub runs these for every push to `main` and every pull request, with the window
and without:

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings   # and with --no-default-features
cargo test --locked                                  # and with --no-default-features
cargo audit
```

They also fail if any dependency, direct or not, comes from
[waycrate](https://github.com/waycrate): owlterm uses nothing from there.

A `macOS` job runs `cargo clippy --locked --all-targets -- -D warnings`,
`cargo test --locked`, and `scripts/package-macos-app.sh` on `macos-26-intel`, both
with default features and with `--no-default-features`. It skips pull requests and
runs on `main`. It is an Intel Mac because GitHub is short of arm64 ones; only the
release build uses those. When GitHub has no runner for a job on `main`, or loses
it, `rerun.yml` starts the job again, up to three times.

A job of its own runs the [tests with a window](#end-to-end-tests), with the cage,
the wtype and the grim of Ubuntu 24.04.

Every Monday it runs them again, because a new Rust release or security advisory can
break what passed before. It also tests owlterm with the newest versions of its
dependencies and lists those that are behind.

### End-to-end tests

`tests/` holds tests that start real owlterm processes. `cargo test` runs them with
the rest, also in the build without the window.

| Where | What |
|---|---|
| `tests/common/mod.rs` | a daemon on a socket of its own, and waiting for what a pane shows |
| `tests/ctl.rs` | start, stop, reload (also refused and forced), QUIC and the steps of `docs/remote.md`, through `owlterm ctl`; `ctl expect` and `ctl wait-for` |
| `tests/deploy.rs` | `owlterm deploy` with a stand-in for `ssh`, `owlterm daemon enable` with one for systemd, and what the headless binary links |
| `tests/window.rs` | windows: keys, sessions, a reload under them (also over QUIC), an update under them, windows from elsewhere, scrolling, search, vi mode and its links, config reload |
| `tests/pointer.rs` | windows under a pointer: focus, the wheel, selections, links, the message, programs that take the mouse |
| `tests/picture.rs` | what only the picture shows: colours, the cursor's shape, opacity, the line under a link, the lines of the focused pane, an output with a scale, typed text ahead of the daemon |
| `tests/common/output.rs` | gives the output a scale: a client of the compositor that asks for it |
| `tests/common/slow.rs` | a slow network, or one that lets nothing through, in front of a daemon |
| `tests/common/pointer.rs` | the pointer: a client of the compositor that asks for a virtual one |

The tests in `tests/window.rs`, `tests/pointer.rs` and `tests/picture.rs` start a
compositor, so they only run when you ask:

```sh
OWLTERM_E2E_COMPOSITOR=cage cargo test --test window --test pointer --test picture -- --ignored
```

They need [cage](https://github.com/cage-kiosk/cage),
[wtype](https://github.com/atx/wtype) and, for the pictures,
[grim](https://gitlab.freedesktop.org/emersion/grim). Each test gets a cage of its own without a
screen. Its display is in the test's directory, and it knows neither your session
bus nor your display, so it cannot reach your desktop. On GitHub they run in a job
of their own, with cage 0.1.5: keep to what that one can do. It ends when its
output is given a scale, so the test of that leaves itself out there
(`Display::takes_a_scale`) and only runs with a newer cage, as on your machine.

A reload into a build that keeps terminals in another form needs two builds. The
tests have one, so a debug build takes `daemon run --state-form N` and then says
that its terminals have form N. The binary it reloads into is not told. A release
build has no such flag, and `cargo test --release` leaves those two tests out.

A window takes another file at the path of its program for an update. The tests of
that copy owlterm with `Scratch::installs` and open windows with
`Display::installed`; a second `Scratch::installs` is the update.

When you write one:

- **Start owlterm with `Scratch::owlterm` only.** It takes the socket, the display,
  the config and the home directory of your own session out of the environment. You
  may run the tests in a pane of the owlterm you work in: a test that reaches your
  daemon can reload or stop it, and a shell with your home writes into your history.
- **Wait for what you expect, never for a time.** `Scratch::shows` and
  `Scratch::line` look at a pane until it shows something, `eventually` does the
  same for anything else. The one exception is a test that a command still
  waits: start it with `Scratch::starts`, let half a second pass, and ask
  `Running::runs`.
- **Put a stand-in in the test's `bin/`** for a program owlterm starts. It is
  first in the path; `Scratch::xdg_open` puts one there that writes down what it
  was asked to open.
- **Look for text the typed line does not hold**, such as `42-ok` for
  `echo $((6*7))-ok`, and anywhere on a line. An answer does not always get a line
  of its own: after a split, one was seen behind a command line that bash had drawn
  a second time.
- **Call `Display::reaches` before you type into a window.** A window takes a
  moment to learn of the keyboard, and keys typed before that are lost.
- **Make the pointer before the window**, with `Display::pointer`. Its events
  carry a clock of their own: `clicks` and `drags` let a second go by on it first,
  so they never count as one more click of the press before.
- **Aim inside a cell.** A selection takes a cell from its middle on: start a drag
  left of the middle and end it right of it.
- **Hold a key with `Display::held`**, and wait for the two keys it types: a key
  that wtype holds is down some time after wtype started.
- **A typed key is on its way, not there.** It goes through the window to the
  daemon. Wait for what it does before you type into the same pane with
  `Scratch::send`, which gets there by a shorter road.
- **Ask the daemon, not the picture.** A scrolled view shows in `ctl dump`, a
  message at the top of the window or another font in the size `ctl list` gives.
- **Take a picture only of what nothing else shows**, with `Display::sees`, which
  looks again until the picture is as it should be: the window draws after the
  daemon knows, and the compositor shows it later still. Keep no pictures to
  compare with, the font is another one elsewhere. Name the colours in the test's
  config and look at cells without a letter.
- **A run you interrupt cleans up nothing.** Its daemons stay, with their shells;
  cage and the keyboard end after ten minutes. All of them have `/tmp/owlterm-e2e-`
  in their arguments or in `XDG_RUNTIME_DIR`.
- **Stop only what the test started.** `Scratch::daemon` gives a daemon whose pid
  you have; `Scratch::daemons` finds those on the test's socket. Do not look for
  processes by name: your own owlterm has the same one.

## How the parts fit

```text
 shell ── PTY ── daemon ──┬── Unix socket ──┬── window
                          └── QUIC ─────────┴── ctl
```

- **The daemon** owns every PTY, parses the output with `alacritty_terminal` and
  keeps the screens and the tiling layout.
- **The window** uses a Wayland client (`smithay-client-toolkit`) on Linux or
  AppKit (`objc2-app-kit`) and CoreText on macOS. It draws on the CPU with
  glyphs from `swash`, shows the screens the daemon sends and forwards keys.
  It holds no terminal state of its own.
- **`ctl`** speaks the same protocol from the command line. That makes it handy for
  testing without a display.

| Where | What |
|---|---|
| `src/main.rs`, `src/headless.rs` | the two binaries: with the window and without |
| `src/cli.rs` | command line of both |
| `src/window.rs` | command line of the window |
| `src/deploy.rs`, `src/setup.rs` | `owlterm deploy`; `owlterm setup` and the hosts it knows |
| `src/service.rs` | `owlterm daemon enable` and `disable`: the systemd service |
| `src/proto.rs` | protocol: messages, frames, versions |
| `src/transport.rs` | Unix socket, QUIC, file paths |
| `src/pair.rs` | `owlterm pair`: the code, both sides of the exchange, the paired computers |
| `src/client.rs` | connecting and starting a daemon, for `ctl` and the window |
| `src/ctl.rs` | `owlterm ctl`, and its waits |
| `src/links.rs` | links on a screen: the daemon finds them, the window opens them |
| `src/daemon/mod.rs` | sessions, windows, requests |
| `src/daemon/pane.rs` | one pane: its PTY and terminal state |
| `src/daemon/layout.rs` | the split tree |
| `src/daemon/keys.rs`, `mouse.rs` | keys and mouse as bytes for programs |
| `src/daemon/bindings.rs`, `search.rs` | scrolling, vi mode, search |
| `src/daemon/reload.rs`, `state.rs` | `daemon reload`: replacing the process, saving the screens |
| `src/ui/mod.rs` | window entry point and shared channel setup |
| `src/ui/app.rs`, `shortcuts.rs`, `pointer.rs` | platform-independent UI core, shortcuts and pointer logic |
| `src/ui/net.rs` | the window's connection |
| `src/ui/typed.rs` | typed text shown before a slow daemon answers |
| `src/ui/handover.rs` | a window that goes on as a process of the installed owlterm |
| `src/ui/render.rs` | drawing |
| `src/ui/config.rs` | the config file |
| `src/ui/fonts/` | font discovery (`fontconfig.rs` on Linux, `coretext.rs` on macOS) |
| `src/ui/wayland/` | Linux Wayland backend, clipboard, keyboard, pointer, scale, config watcher |
| `src/ui/macos/` | macOS AppKit backend and keyboard mapping |

Nearly every file starts with a comment that says more.

## Protocol

Every connection starts with a fixed 16-byte header in both directions: `OWLT`, the
oldest and newest protocol that side speaks, and a capability bitmask. The client
adds a byte for what it wants: a session, or a request such as status or reload.
Sessions then exchange length-prefixed [postcard](https://docs.rs/postcard) frames,
the same over both transports. A QUIC connection carries one stream, and its first
message must present the token. Only a request to pair needs none: it brings the
secret of a pairing code.

When you change the protocol in `src/proto.rs`:

- **Something new that older builds can do without:** raise `PROTOCOL`, and check the
  agreed version before using it.
- **A new request beside the session, such as pairing:** a capability bit is enough.
- **Something older builds can't read:** raise `MIN_PROTOCOL` as well. That changes
  the socket name, so old daemons keep running beside the new ones. Any change to an
  existing message's fields counts.

## Debugging

| | |
|---|---|
| `OWLTERM_DEBUG_KEYS=1` | log key events, including what you type, to stderr |
| `--screenshot FILE.ppm` | write the first complete frame to a file |
| `--exit-after-screenshot` | and then exit |
| `owlterm ctl watch` | print what a window would receive |
| `--socket PATH` | run a test daemon beside your real one; add `--no-quic` to leave the port alone |
