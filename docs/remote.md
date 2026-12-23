# Remote windows

A window on your machine can show sessions of a daemon on another one. The
connection uses QUIC.

> **A QUIC client has a shell on the daemon's machine.** That goes for whoever has
> the token. By default the daemon only listens on `127.0.0.1:7271`; open it up
> further only on purpose.

## Setting up a server

If you can log in to it with `ssh`, one command does everything:

```sh
owlterm setup homeserver       # as for ssh: [USER@]HOST, also from ~/.ssh/config
owlterm --quic homeserver      # open a session there, from then on
```

It [installs a headless build](#deploying-a-headless-build), starts the daemon,
[pairs](#connecting) the two computers and checks that a connection gets through. You
can run it again at any time.

- The daemon listens only on the address that `ssh` reached, UDP port 7271.
- If the server is behind NAT, or `ssh` goes through a jump host, give the IP address
  it is reached at with `--address IP`.
- A firewall is never changed. If nothing answers, you get the rule to add.
- A daemon that is already running stays as it is, with its shells.
- On a server with systemd the daemon [starts again after a reboot](#after-a-reboot)
  and stays when you log out. Elsewhere, run the command again after a reboot.

The name works wherever `--quic` does, as for `owlterm attach` and `owlterm ctl`.

### After a reboot

`owlterm setup` makes the daemon a systemd service of your user on the server. Shells
don't survive a reboot, but the daemon is back without anyone logging in, and paired
computers get in as before. By hand, on the server:

```sh
owlterm daemon enable --listen-quic 192.0.2.10:7271    # start at boot, and now if none runs
owlterm daemon disable                                 # no longer start at boot
```

- **A daemon that is already running** keeps its shells and its address. The service
  takes over at the next boot. Until then a logout can still end that daemon on systems
  that end all programs of a login.
- **It needs lingering**, which lets your services run while you are not logged in.
  Most systems let you turn it on yourself, and setup does. If not, the daemon is
  started as on a server without systemd, and setup names the command for an
  administrator: `sudo loginctl enable-linger USER`.
- **`owlterm daemon reload`** works as always and keeps the shells.
- **After `owlterm daemon stop`** it stays off until the next boot.
  `systemctl --user start owlterm` starts it before that.
- **If it crashes** or its address isn't there yet at boot, systemd tries again every
  five seconds. Its log is in `journalctl --user -u owlterm`.
- **`owlterm daemon disable`** leaves a running daemon and lingering as they are.
  `loginctl disable-linger` turns lingering off; the service's daemon then ends, with
  its shells, when you log out.

The service is `~/.config/systemd/user/owlterm.service`. It keeps the options given to
`owlterm daemon enable`, such as `--shell`. To change them or the address, stop the
daemon and enable it again.

## Connecting

By hand, it goes like this. On the server, start the daemon on an address you can reach:

```sh
owlterm daemon start --listen-quic 192.0.2.10:7271
```

Then pair the two computers. On the server, `owlterm pair` prints a code:

```sh
owlterm pair
```

Use it on the other computer, and open a window:

```sh
owlterm pair 070000G2-...                       # the code from the server
owlterm --quic 192.0.2.10:7271                 # a new session
owlterm attach --quic 192.0.2.10:7271 3        # one that is running
owlterm ctl --quic 192.0.2.10:7271 sessions
```

The code works once and for five minutes; a newer one replaces it, and a reload of
the daemon ends it. It is as good as a login until then, so send it only over a
channel you trust. Other users of the computer can see it in the process list while
the command runs; `owlterm pair -` reads it from standard input instead.

| On the server | |
|---|---|
| `owlterm pair --address ADDR` | puts another address in the code, for when the other computer doesn't reach the server at the one it listens on |
| `owlterm pair --list` | the paired computers |
| `owlterm pair --remove NAME` | takes one's access away; windows it has open stay until they close |

Paired computers stay paired when the daemon restarts.

The address is an IP address, with a port if it isn't 7271. Of host names, only those
given to `owlterm setup` work.

**No answer?** QUIC is UDP, so SSH getting through says nothing about it. The
server's firewall has to let the port in. [`owlterm doctor --host
ADDR`](#a-server-that-doesnt-answer) helps to find out if that is it. With ufw, for one
network only:

```sh
sudo ufw allow from 192.0.2.0/24 to any port 7271 proto udp
```

A server with several addresses answers only at the one its daemon listens on. To
change it, `owlterm daemon stop`, which ends its shells, and start it again.

| Option | Without it |
|---|---|
| `--quic ADDR` or `--quic HOST` | the local socket is used |
| `--cert FILE` | the certificate `owlterm pair` or `owlterm remote trust` stored for ADDR, else the local daemon's |
| `--token TOKEN` or `OWLTERM_TOKEN` | the token `owlterm pair` stored for ADDR, else `quic-token` next to the local socket |

Prefer `OWLTERM_TOKEN`: other users can see command-line arguments in the process
list.

### In the window you are in

Typed in an owlterm window, `owlterm --quic` and `owlterm attach --quic` open no
second window, with an address or with the name of a server that was set up. The one you are in shows the remote session, and your own
session waits, with everything in it still running. It comes back when

- the last shell of the remote session exits,
- you press Ctrl+Shift+D, which leaves the remote session running, detached, or
- the connection is lost for good or the daemon there stops. A message at the top
  then says why.

Closing the window closes only the window: both sessions keep running.

For a second window on purpose, add `--new-window`. You also get one with an option
that is about a window (`--title`, `--app-id`, `--font-size`), when you run the
command in the background or outside owlterm, and in a pane of a daemon on another
socket, such as one opened with `-e` or `--cwd`.

This needs the owlterm on your computer only to be new enough, not the one on the
server. After an update, run `owlterm daemon reload`: open windows
[switch to the new owlterm](daemon.md#open-windows) with it.

### What a remote window does

A remote window behaves like a local one, with a session of its own that stays
when the window closes. It never starts the remote daemon for you. Your local
config applies, and every pane is [marked](configuration.md#remote-panes) with the
address, unless you turned that off.

### Typing over a slow connection

When the server takes 20 ms or more to answer, a remote window shows what you type
right away, and Backspace too, without waiting for the server. On a faster connection
you see no difference: there the server's own answer is as good as instant.

- **The first letter still waits.** After Enter, Tab, an arrow key or a click, the
  window waits until the program has shown a letter you typed, and only then goes
  ahead. So a password stays hidden at a prompt that shows nothing or only `*`.
- **A wrong guess** goes away with the server's next answer. That can happen where a
  shell puts something else in place of what you typed, such as an abbreviation.
- **Not in full-screen programs** such as vim, less or tmux, in vi mode, in scrolled
  text, in the middle of a line, or for text that a line has no room for. There
  everything appears when the server sends it, as before.
- **While the pane shows `No connection`**, what you type at a prompt shows too, on a
  fast network as well. It has not reached the server yet.

The server needs no update for this.

### Sessions you left there

Every `owlterm --quic ADDR` starts a new session, and leaving or closing the window
keeps the one it showed. If there are detached ones when you start another, a message
at the top of the window says how many. See what they are, go back to one, or
[end them](usage.md#ending-sessions):

```sh
owlterm ctl --quic homeserver sessions
owlterm attach --quic homeserver 5
owlterm ctl --quic homeserver end 1 2 3
```

`end`, and what runs in each session, need this version on the server too: update it
there and run `owlterm daemon reload` on it.

## When the network changes

A remote window stays open when this computer changes networks, for example from
Wi-Fi to a phone's hotspot, or loses the network for a while:

- **A short gap, up to about 30 seconds:** the connection moves to the new network
  and goes on. What you typed meanwhile arrives. After about 3 seconds without an
  answer the focused pane shows `No connection` in its top right corner, until the
  daemon answers again. An idle session does not show it: the window asks the daemon
  every few seconds whether it is there.
- **A longer one:** the window shows `Connection lost, reconnecting...` and tries for
  60 more seconds. Once it reaches the daemon it shows the same session again. What
  you type while that line is there is dropped, so that the shell never gets half a
  command, and the window tells you when something may be missing.
- **After that** the window goes back to your own session if it showed one before,
  and closes otherwise. The remote session keeps running: open it with
  `owlterm attach --quic ADDR`.

The same happens at once when the daemon refuses it, for example because its
token was removed, or when the daemon was stopped.

If the daemon's machine crashed and its daemon is up again within that time, the
window shows the session that has the same number there now, with a new shell. This
is for windows only: `owlterm ctl` ends with an error when its connection is lost.

## Without pairing

Copy the daemon's certificate from its data directory, and its token from next to
its socket:

```sh
scp 'server:~/.local/share/owlterm/quic-cert.der' .
scp 'server:/run/user/1000/owlterm/quic-token' .
```

Then trust the certificate for that address. Trust is never given on first use: the
command connects once with the certificate, and stores it only if the daemon answers
with it:

```sh
owlterm remote trust --quic 192.0.2.10:7271 --cert quic-cert.der
export OWLTERM_TOKEN=$(cat quic-token)
owlterm --quic 192.0.2.10:7271
```

This token is a new one after every start of the daemon. Set, `OWLTERM_TOKEN` also
goes before the token from pairing.

## Deploying a headless build

`owlterm deploy [USER@]HOST` copies a headless build to a machine over SSH and
installs it in `~/.local/bin/owlterm`, without root:

```sh
owlterm deploy alice@192.0.2.10
```

It only installs. [`owlterm setup`](#setting-up-a-server) does the rest too.

- It runs `ssh` (or the program `OWLTERM_SSH` names), so the host's entry in
  `~/.ssh/config`, its keys and its host key checks all apply.
- It refuses a host whose platform (OS and CPU) is not the one this binary was
  built for. Copy a binary built for that platform with `--binary PATH`.
- Without `--binary` it copies `owlterm-headless`, which `cargo build` and
  `cargo install` put next to `owlterm`. If you copy `owlterm` somewhere else by
  hand, copy that one too. An owlterm built with `--no-default-features` has no
  window and copies itself.
- `--dir DIR` installs elsewhere: an absolute path, or one under `~/`.
- The copy is written under a temporary name and renamed into place, and the
  installed binary's `--version` must match the local one.

## Checking

`owlterm doctor` checks this machine: the daemon's socket answers, the certificate
and the token are there and private, and the protocol ranges of this owlterm and the
daemon overlap. It prints one line per check and exits with 1 when one fails.

### A server that doesn't answer

```sh
owlterm doctor --host homeserver          # or an address, as for --quic
owlterm doctor --host homeserver --ssh    # also logs in there and looks
```

This finds out why a connection fails and prints the commands that mend it. It only
looks and changes nothing, here or there.

Without `--ssh` it connects as a window would. It tells apart

- a computer that isn't paired, or whose access was taken away
- a server with another key than the one this computer trusts
- an owlterm there that is too old or too new for this one, or lacks features
- a server that says nothing listens on the port, one that is silent there but
  answers on the SSH port (22), and one that doesn't answer at all.

From outside, a port that a firewall keeps closed looks the same whether or not a
daemon runs behind it. `--ssh` settles that. It logs in with `ssh`, which may ask for
your password, and looks at

- whether your daemon runs there, and on which addresses it listens
- whether it still runs an older owlterm than the one installed there
- whether ufw or firewalld is on. It can't see their rules, as that takes root.

A server that was set up is logged in to by the name you gave to `owlterm setup`,
another one by its IP address. `--ssh` can look around on Linux servers only.

## How it is secured

- The daemon keeps one Ed25519 key and the self-signed certificate made for it,
  in `quic-key.der` and `quic-cert.der` in its data directory
  (`$XDG_DATA_HOME/owlterm`, or `~/.local/share/owlterm`). The runtime directory
  is cleared at logout, so they are not kept there. They survive a restart and a
  `daemon reload`, so a client that trusts the certificate keeps connecting. A
  `--socket` instance keeps its files next to its socket instead.
- A client accepts exactly the certificate it trusts, and nothing skips
  verification. A daemon with another key is refused until you run
  `owlterm pair --replace` with a new code, or `owlterm remote trust --replace`
  with its new certificate.
- A pairing code holds the address, the start of the certificate's SHA-256 (128
  bits) and a random secret (80 bits). The client checks that the daemon has that
  certificate and its key before it sends the secret.
- Every connection must also present a token, a random value: the daemon's own,
  which survives a reload but not a restart, or the one a computer got when it was
  paired, which works until you remove it. The daemon keeps only hashes of those, in
  `paired` in its data directory; the client keeps its in `trusted/` in its own.
- After five wrong tokens or codes, an address has to wait until a minute after the
  first, even with the right one.
- Besides what a window shows, its daemon can set the clipboard of the window's
  machine and have an `http`, `https` or `mailto` link opened there, at most one
  for each key you press in that window.
- Only the daemon on your own computer can send a window to another daemon. One
  elsewhere can't, and a window doesn't follow it if it tries.
- The daemon refuses to be stopped, reloaded or asked for its status over QUIC.
  That guards against mistakes, not against someone with the token: their shell runs
  on the daemon's machine, where `owlterm daemon stop` works.

If the address is already taken, the daemon logs it and runs without QUIC.
