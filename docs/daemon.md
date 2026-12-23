# Daemon

The daemon runs the shells, reads their output and keeps the screens, the history
and the layout. It needs no display and keeps running when windows close. A window
starts one if none is running, so you rarely have to think about it.

- [Commands](#commands)
- [Updating with `daemon reload`](#updating-with-daemon-reload)
- [Files](#files)
- [Protocol versions](#protocol-versions)

## Commands

```sh
owlterm daemon start     # start in the background
owlterm daemon status    # is it running, and with which panes?
owlterm daemon reload    # switch to a newly installed owlterm
owlterm daemon stop      # exit, and end every shell
owlterm daemon enable    # start at every boot (Linux with systemd)
owlterm daemon disable   # no longer do that
owlterm daemon           # run in the foreground
```

`daemon status` exits with 3 if no daemon is running.

| Option | Effect |
|---|---|
| `--cwd DIR` | start panes in `DIR` instead of your home directory |
| `--shell SHELL` | shell for new panes; `$SHELL` by default, then passwd, then `/bin/sh` (login shell on macOS) |
| `--listen-quic ADDR` | address for [remote windows](remote.md), `127.0.0.1:7271` by default |
| `--no-quic` | Unix socket only |
| `--socket PATH` | another socket, for a second daemon beside the first |
| `--standalone` | exit when the last pane or window goes |
| `-e CMD...` | run `CMD` in the first pane |

These count when the daemon starts. `daemon start` leaves a daemon that is already
running as it is, and says so. `daemon enable` takes them too, for the
[service it sets up](remote.md#after-a-reboot).

## Updating with `daemon reload`

Install the new build over the old one, then run:

```sh
owlterm daemon reload
```

The daemon replaces itself in place. It stays the same process with the same
shells, screens and scrollback. Windows reconnect by themselves and show the
session they showed before, and what you type in the meantime is sent afterwards.
Programs on the alternate screen, such as editors and pagers, are asked to redraw.
When the new daemon answers, the command prints its pid and pane count.

### Open windows

On Linux an open window switches to the new owlterm after the reload, too: a new
window opens on the same session and the old one closes. That happens once you use
the window. The one you type `daemon reload` in switches at once, the others when
they next get the keyboard, so that each stays on its workspace.

The new window has the size, `--title`, `--app-id` and `--font-size` of the old one.
It is maximized or full screen if that was, and has the text you copied there. One
that shows a [daemon elsewhere](remote.md#in-the-window-you-are-in) shows it again,
with your own session behind it.

If the new owlterm doesn't start, the old window stays and says why at its top.

These windows stay as they are:

- windows opened by an owlterm from before this was added. Open a new window, close
  the old one, and type `owlterm attach ID` in the new one. `owlterm ctl sessions`
  lists the IDs
- windows with no session of this daemon, as one opened with `--quic` and
  `--new-window`, until the daemon they show reloads
- windows on macOS. Close them and get them back with `owlterm attach`

### When it refuses

The daemon runs the file it was started from, as it is on disk now, and takes no
path from anyone. It checks first and refuses if

- the file isn't owned by you or root, or others can write to it
- the new build can't read the daemon's state. Only `daemon stop` and a new start
  help here
- the new build stores screens differently. `daemon reload --force` goes ahead
  anyway: the shells live on, with blank screens and no scrollback

The private daemons of `-e` and `--cwd` windows don't reload.

### What gets lost

- Selections, vi mode and character sets.
- The kitty keyboard stack, except for its top entry.
- Tab stops and scroll regions set by a program. Full-screen programs set theirs
  again when they redraw.
- The rest of a synchronized update that is under way: what there is of it shows
  right away, the remainder as it comes.
- Input a program hasn't read within a second. The log says for which pane.
- Possibly keys on their way to the daemon at the moment it lets its windows go.
- Where a floating window was: Wayland lets no window choose its place. In a tiling
  compositor the new window opens beside the old one and takes its tile when that
  closes. Rules for a single window, such as one you pinned by hand, are lost.
- Messages at the top of a window, and the process number of the window. A shell or
  script that waits for the old one goes on.
- The order in which sessions were last used. Those that had windows count as
  detached until the windows are back, ordered by number.

### Risks

If the new build fails to start after the old one is replaced, the shells are
gone. The checks above are there to prevent that, but they don't prove that the
build runs.

The QUIC certificate and the token stay the same. Windows are known to come back on a
local socket. Over QUIC on the same machine, only `ctl` has been tried.

## Files

| Path | What |
|---|---|
| `$XDG_RUNTIME_DIR/owlterm/owlterm-p<N>.sock` | the socket, readable only by you |
| `quic-token` next to it | for [remote windows](remote.md) |
| `quic-cert.der`, `quic-key.der`, `paired`, `trusted/` in `$XDG_DATA_HOME/owlterm` | the same, usually in `~/.local/share` |
| `$XDG_RUNTIME_DIR/owlterm/window-<PID>/` | private daemon of an `-e` or `--cwd` window |
| `$XDG_STATE_HOME/owlterm/daemon.log` | log of a background daemon, usually in `~/.local/state` |
| `~/.config/systemd/user/owlterm.service` | from `daemon enable`; its log is in `journalctl --user -u owlterm` |

`N` is the oldest protocol the build speaks, currently 9. Without
`XDG_RUNTIME_DIR`, macOS tries `$TMPDIR/owlterm` when it is short enough for
the 104-byte Unix socket path limit, and falls back to `/tmp/owlterm-<UID>`
(which Linux uses directly). The daemon creates it with mode 0700, and the
socket has mode 0600. Anyone could create the one in `/tmp` first, so owlterm
refuses it if it isn't yours, is a link, or others can write to it.

`--socket PATH` or `OWLTERM_SOCKET` picks another socket. The files for
remote windows are written next to it, so one option moves the whole instance.

## Protocol versions

Windows, `ctl` and the daemon agree on the newest protocol both sides speak. Run
`owlterm daemon status` to see which one is in use.

After an update, an old daemon may still be running. What happens depends on how
far apart the two are:

- **They share a version:** they work together. Features the older side doesn't
  know are missing. `daemon reload` brings the daemon up to date if it speaks
  protocol 14 or newer.
- **They don't:** the new build has another socket name. The old daemon keeps its
  socket and panes, and a window of the new build starts a current daemon beside it.

A feature works when both sides speak its protocol:

| Protocol | First with |
|---|---|
| 10 | sessions: every window its own panes, `attach` |
| 11 | `attach` in a window switches that window |
| 12 | `ctl watch` that leaves the session's size alone |
| 13 | the [mark of remote panes](configuration.md#remote-panes) |
| 14 | `daemon reload` |
| 15 | `o` opens a link in [vi mode](keys.md#vi-mode) |
| 16 | [`ctl wait-for`](usage.md#scripting-with-owlterm-ctl) |

Opening a window or running `owlterm daemon start` also cleans up:

- An older daemon on the same socket is replaced if it has no panes and no
  windows.
- Daemons of older, incompatible protocols are ended if idle. Busy ones are
  reported with their pid, on stderr and in the window.

If two sides have no version in common, the error says which one to update. A
remote daemon is never stopped because of a mismatch.

How the handshake looks on the wire is described under
[Development](development.md#protocol).
