# Remote windows

A window on your machine can show sessions of a daemon on another one. The
connection uses QUIC.

> **A QUIC client has a shell on the daemon's machine.** That goes for whoever has
> the token. By default the daemon only listens on `127.0.0.1:7271`; open it up
> further only on purpose.

## Connecting

On the server, start the daemon on an address you can reach:

```sh
owlterm daemon start --listen-quic 192.0.2.10:7271
```

Copy its certificate and token, both next to the daemon's socket:

```sh
scp 'server:/run/user/1000/owlterm/quic-*' .
```

Then open a window:

```sh
export OWLTERM_TOKEN=$(cat quic-token)
owlterm --quic 192.0.2.10:7271 --cert quic-cert.der            # a new session
owlterm attach --quic 192.0.2.10:7271 --cert quic-cert.der 3   # one that is running
owlterm ctl --quic 192.0.2.10:7271 --cert quic-cert.der sessions
```

The address is an IP address with a port, not a host name.

| Option | Without it |
|---|---|
| `--quic ADDR` | the local socket is used |
| `--cert FILE` | `quic-cert.der` next to the local socket |
| `--token TOKEN` or `OWLTERM_TOKEN` | `quic-token` next to the local socket |

Prefer `OWLTERM_TOKEN`: other users can see command-line arguments in the process
list.

A remote window behaves like a local one, with a session of its own that stays
when the window closes. It never starts the remote daemon for you. Your local
config applies, and every pane is [marked](configuration.md#remote-panes) with the
address, unless you turned that off.

## Deploying a headless build

`owlterm deploy [USER@]HOST` copies a headless build to a machine over SSH and
installs it in `~/.local/bin/owlterm`, without root:

```sh
cargo build --release --no-default-features
target/release/owlterm deploy alice@192.0.2.10
```

- It runs `ssh` (or the program `OWLTERM_SSH` names), so the host's entry in
  `~/.ssh/config`, its keys and its host key checks all apply.
- It refuses a host whose platform (OS and CPU) is not the one this binary was
  built for. Copy a binary built for that platform with `--binary PATH`.
- Without `--binary` it copies the running owlterm, which must have been built
  with `--no-default-features`.
- `--dir DIR` installs elsewhere: an absolute path, or one under `~/`.
- The copy is written under a temporary name and renamed into place, and the
  installed binary's `--version` must match the local one.

## How it is secured

- The daemon makes a new self-signed certificate on every start. Clients accept
  exactly that one, and nothing skips verification. After a restart or a
  `daemon reload` you have to copy it again.
- Every connection must also present the token, a random value. It survives a
  reload but not a restart. After five wrong ones, an address has to wait until a
  minute after the first, even with the right token.
- Besides what a window shows, its daemon can set the clipboard of the window's
  machine and have an `http`, `https` or `mailto` link opened there, at most one
  for each key you press in that window.
- The daemon refuses to be stopped, reloaded or asked for its status over QUIC.
  That guards against mistakes, not against someone with the token: their shell runs
  on the daemon's machine, where `owlterm daemon stop` works.

If the address is already taken, the daemon logs it and runs without QUIC.
