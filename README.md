# owlterm

A tiling terminal for Wayland and macOS whose shells outlive their windows.

A daemon runs the shells and keeps their screens. The window only draws them,
so you can close it, reopen it later and find everything where you left it.

> **Status:** proof of concept. It works, but it isn't pretty or complete.
> See [known limits](docs/limits.md).

## What it does

- Close a window and get it back with `owlterm attach`, shells still running.
- Split windows into panes, with keys or from a script.
- Script a pane: type into it, then wait for its answer, its end or its silence
  (`owlterm ctl`).
- Install a new build and switch to it without losing a shell
  (`owlterm daemon reload`).
- Open windows on a daemon on another machine, over QUIC.
- See which panes are on another machine: a badge names the `ssh` host.
- Select, copy and search from the keyboard, with vi mode and regexes.
- Save `config.toml` and open windows change at once.

## Build

On Linux you need a Rust toolchain, `libxkbcommon` and fontconfig (`fc-match`).
`xdg-open` is used to open links.

On macOS you only need a Rust toolchain; CoreText, AppKit and `open` are part
of the system.

```sh
cargo build --release     # the binary is target/release/owlterm
```

Next to it is `owlterm-headless`, the same without the window. `owlterm setup HOST`
puts that one [on a server](docs/remote.md#setting-up-a-server), so keep the two
together.

On macOS you can also wrap the binary in an `.app` bundle:

```sh
scripts/package-macos-app.sh target/release/owlterm target/macos
```

For a server without a display, leave out the window and its libraries:

```sh
cargo build --release --no-default-features   # no libxkbcommon or fontconfig needed
```

Building from outside this repository, for example with `cargo install --git`?
Read the [build note](docs/development.md#building) first.

## First steps

```sh
owlterm                  # open a window; starts the daemon if needed
owlterm attach           # bring back the window you closed last
owlterm ctl sessions     # list what is running
owlterm attach 3         # open session 3
owlterm ctl end 3        # end it without opening it
owlterm -e btop          # run one command in a window of its own
owlterm setup server     # over SSH, once; then: owlterm --quic server
```

Typing `exit` in the last pane ends the session. Closing the window doesn't.

## Keys

| Keys | Action |
|---|---|
| Ctrl+Shift+E | new pane to the right |
| Ctrl+Shift+O | new pane below |
| Ctrl+Shift+W | close the pane |
| Ctrl+Shift+arrows | move between panes |
| Ctrl+Shift+C / V | copy / paste |
| Ctrl+Shift+F | search |
| Ctrl+Shift+Space | vi mode |
| Shift+PageUp / PageDown | scroll |
| Ctrl+click, `o` in vi mode | open a link (`Cmd+click` on macOS) |

On macOS, `Cmd+D` / `Cmd+Shift+D`, `Cmd+W`, `Cmd+C` / `V`, `Cmd+F` and `Cmd+R`
work alongside `Ctrl+Shift+*`. The full list, with vi mode, search and the
mouse, is in [docs/keys.md](docs/keys.md).

## Config

Put a `config.toml` in `~/.config/owlterm/`. Every key is optional:

```toml
[font]
family = "JetBrains Mono"
size = 14

[window]
opacity = 0.9
```

[`config.example.toml`](config.example.toml) shows every key, and
[docs/configuration.md](docs/configuration.md) explains them.

## Documentation

| Page | What's in it |
|---|---|
| [Usage](docs/usage.md) | windows, sessions, `attach`, scripting with `owlterm ctl` |
| [Keys and mouse](docs/keys.md) | shortcuts, vi mode, search, selecting, links, clipboard |
| [Configuration](docs/configuration.md) | every config key, live reload, fonts, remote badge |
| [Daemon](docs/daemon.md) | start, stop, reload, files, protocol versions |
| [Remote windows](docs/remote.md) | pairing two computers, connecting over QUIC |
| [Programs and shells](docs/programs.md) | what programs in a pane see, fish setup |
| [Known limits](docs/limits.md) | what is missing or behaves oddly |
| [Development](docs/development.md) | building, how the parts fit, debugging |
| [TODO](TODO.md) | open fixes and ideas |

## License

GNU General Public License v3.0 or later. See [LICENSE](LICENSE).

Search (`src/daemon/search.rs`) and the selection preview (`src/select.rs`) are
adapted from [Alacritty](https://github.com/alacritty/alacritty), Copyright 2020
The Alacritty Project, under the [Apache License 2.0](LICENSES/Apache-2.0.txt).
