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

## How it is secured

- The daemon keeps one Ed25519 key and the self-signed certificate made for it,
  in `quic-key.der` and `quic-cert.der` next to the socket. They survive a restart
  and a `daemon reload`, so a client that has the certificate keeps connecting.
  Clients accept exactly that one, and nothing skips verification. A new key,
  for example from a fresh runtime directory, is refused until you copy its
  certificate again.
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
