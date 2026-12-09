# owlterm

Proof of concept for a terminal where the terminal lives in a daemon and the
window is only a shell around it. Not pretty, not complete.

- **Daemon** (`owlterm daemon`): owns every PTY, parses the VT stream
  (`alacritty_terminal`), keeps the screen state and the tiling layout. Runs
  headless; it needs no display and keeps running when windows close.
- **UI** (`owlterm ui`, or plain `owlterm`): an sctk Wayland window with
  software rendering (wl_shm + fontdue). It draws the cell snapshots the
  daemon sends and forwards keys. No terminal state of its own.
- **ctl** (`owlterm ctl`): the same protocol from the command line. Useful for
  scripting and for testing without a display.

Clients reach the daemon over a Unix socket or QUIC. Both carry the same
length-prefixed postcard frames (`src/proto.rs`).

## Build

```sh
cargo build --release                        # daemon + ctl + Wayland UI
cargo build --release --no-default-features  # headless: no UI, no libxkbcommon
```

## Use

```sh
owlterm                  # opens a window; starts a daemon if none is running
owlterm daemon           # run the daemon in the foreground
owlterm daemon start     # ... or in the background (log: $XDG_STATE_HOME/owlterm/daemon.log)
owlterm daemon status
owlterm daemon stop

owlterm ctl list
owlterm ctl split right          # or: down
owlterm ctl focus left
owlterm ctl send 'ls -la\n'
owlterm ctl key up --ctrl
owlterm ctl dump --pane 2
owlterm ctl watch --frames 3     # attach like a UI and print updates
```

Keys in the window:

| Keys | Action |
|---|---|
| Ctrl+Shift+Enter / Ctrl+Shift+E | split, new pane to the right |
| Ctrl+Shift+O | split, new pane below |
| Ctrl+Shift+W | close focused pane |
| Ctrl+Shift+arrows / H J K L | move focus |

Closing the window only detaches; the shells keep running. Typing `exit` in
the last pane closes the window.

## Transports

- Unix socket: `$XDG_RUNTIME_DIR/owlterm/owlterm.sock` (dir 0700, socket
  0600), or `--socket PATH` / `OWLTERM_SOCKET`. The QUIC cert and token are
  written next to it, so one `--socket` moves a whole instance.
- QUIC: on `127.0.0.1:7271` by default (`--listen-quic ADDR`, `--no-quic`).
  The daemon makes a fresh self-signed cert on every start and writes it to
  `quic-cert.der`; clients pin that cert, nothing skips verification. Every
  QUIC stream must present the random token from `quic-token` in its Hello.
  Clients: `--quic ADDR [--cert FILE] [--token T | OWLTERM_TOKEN]`.
  QUIC gives shell access, so only bind it beyond loopback on purpose.

## PoC limits

- One layout shared by all clients; the last client to resize sets the size.
- Full-screen snapshots per pane on change (coalesced, latest wins), no diffs.
- No scrollback view, selection, clipboard, mouse, or HiDPI scaling.
- One font, no bold face, no ligatures or fallback fonts.
- `OWLTERM_DEBUG_KEYS=1` logs key events; `owlterm ui --screenshot F.ppm`
  writes the first complete frame.
