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

`.cargo/config.toml` builds aws-lc without CPU jitter entropy, so it seeds
from `getrandom(2)` instead of spending ~30 ms per process on it. Cargo
only reads that file for builds started inside this repository; elsewhere
(`cargo install --git`, other workspaces) set
`AWS_LC_SYS_NO_JITTER_ENTROPY=1` yourself.

## Use

```sh
owlterm                  # opens a window; starts a daemon if none is running
owlterm attach           # reopens the session whose window closed last
owlterm attach 3         # ... or session 3 (`owlterm ctl sessions` lists them)
owlterm -e btop          # a window of its own running btop (also: owlterm -- btop)
owlterm --cwd ~/src      # a window of its own with a shell in ~/src
owlterm --app-id float --title notes   # for compositor window rules
owlterm daemon           # run the daemon in the foreground
owlterm daemon start     # ... or in the background (log: $XDG_STATE_HOME/owlterm/daemon.log)
owlterm daemon status
owlterm daemon reload    # take up a newly installed owlterm, shells and windows stay
owlterm daemon stop

owlterm ctl sessions
owlterm ctl list
owlterm ctl split right          # or: down
owlterm ctl focus left
owlterm ctl send 'ls -la\n'
owlterm ctl key up --ctrl
owlterm ctl dump --pane 2
owlterm ctl watch --frames 3     # print a session's layout and screens as a window gets them
```

Keys in the window:

| Keys | Action |
|---|---|
| Ctrl+Shift+Enter / Ctrl+Shift+E | split, new pane to the right |
| Ctrl+Shift+O | split, new pane below |
| Ctrl+Shift+W | close focused pane |
| Shift+PageUp / PageDown | scroll the history by a page |
| Shift+Home / End | scroll to the top or bottom of the history |
| Ctrl+Shift+F / B | search forward / backward (regex) |
| Ctrl+Shift+Space | vi mode: move, select and copy with the keyboard |
| Ctrl+Shift+C | copy the selection |
| Ctrl+Shift+V | paste the clipboard (bracketed when the program asks for it) |
| Ctrl+Shift+arrows / H J K L | move focus |
| Ctrl+click on a link | open it with `xdg-open` |
| Ctrl+Shift+R | read the config file again |

Panes are divided by a thin grey line; the focused pane's lines are blue
and its cursor is solid, the others show a hollow block.

Every window has a session of its own in the daemon: its panes, splits,
focus and size. Closing the window only detaches it; the shells keep
running, and `owlterm attach` opens the session again (the one detached
last, or the one named). A new `owlterm` window always starts a new
session, except that the first window takes the shell a freshly started
daemon runs. Typing `exit` in a session's last pane ends the session and
closes its windows, no others. Two windows on one session (`attach` to one
that is shown) show the same panes; the last to resize sets the size.

A window's shell starts in the home directory, wherever the window or the
daemon was started: the daemon serves every window and keeps no directory
of its own (`owlterm daemon --cwd DIR` sets another for all its panes).
`-e` and `--cwd` windows, below, start where they were opened or in the
directory named.

`owlterm attach` typed at the prompt of an owlterm window opens no new
window: that window switches to the session, and the command returns. The
session it was typed in is ended if it was a lone shell running nothing
but the attach (no background job, no split); otherwise it stays,
detached. Panes know their daemon by `OWLTERM_PANE` and `OWLTERM_DAEMON`.
Run in the background, from a pane of another daemon (or one from before
protocol 11) or outside owlterm, `attach` opens a window as before.

`owlterm ctl` commands without `--pane` go to the session a window last
used (marked `*` in `ctl sessions`). `ctl watch` shows that session
without being a window of it: the session keeps its size and stays
detached if it was. It also prints each pane's foreground programs. A daemon from before protocol 12 knows windows only,
and there `ctl watch` sets the session to 80x24 and says so.

`-e` and `--cwd` windows are different: they get a private daemon (socket
in `$XDG_RUNTIME_DIR/owlterm/window-PID/`) that exits with the command or
when the window closes, as app launchers and file managers expect. Splits
in such a window run the shell. `--title` fixes the title; programs in the
terminal cannot change it.

## Transports

- Unix socket: `$XDG_RUNTIME_DIR/owlterm/owlterm-p<N>.sock` (dir 0700,
  socket 0600), or `--socket PATH` / `OWLTERM_SOCKET`. `N` is the oldest
  protocol the build speaks, see below. The QUIC cert and token are
  written next to it, so one `--socket` moves a whole instance.
- QUIC: on `127.0.0.1:7271` by default (`--listen-quic ADDR`, `--no-quic`).
  The daemon makes a fresh self-signed cert on every start and writes it to
  `quic-cert.der`; clients pin that cert, nothing skips verification. A QUIC
  connection carries one stream, which must present the random token from
  `quic-token` in its Hello.
  Clients: `--quic ADDR [--cert FILE] [--token T | OWLTERM_TOKEN]`. A
  remote window starts a session of its own like a local one;
  `owlterm attach --quic ADDR [ID]` shows one that is already running.
  QUIC gives shell access, so only bind it beyond loopback on purpose.
  If the address is taken, the daemon logs it and runs without QUIC.

### Protocol versions

Every connection starts with a fixed 16-byte header in both directions:
`OWLT`, the oldest and newest protocol the side speaks, and a capability
bitmask. A connection uses the newest version both speak; builds with no
version in common say which side to update, including over QUIC, and
never stop a remote daemon.

A change older builds cannot read raises the oldest version, and with it
the socket name, so the daemon of an older build keeps its socket and its
panes while a window of the new one starts a current daemon beside it.
Starting a window or `owlterm daemon start` also:

- replaces an older daemon on the same socket that has no pane and no
  window (`exit` in every shell);
- ends idle daemons of older protocols, and reports busy ones (with their
  pid) on stderr.

`owlterm daemon status` shows the protocol in use.

### Reload

After installing a new build, `owlterm daemon reload` has the running
daemon replace itself with it: the same process, the same shells. Screens
and scrollback come along, programs on the alternate screen (an editor, a
pager) are asked to draw again, and every window finds the daemon again
and shows the session it showed. What is typed while the daemon is away is
sent afterwards. The command reports the daemon's pid and pane count once the
new one answers.

The daemon runs the file it was started from, as that is on disk now. It
takes no path from anyone, and refuses a file that is not its user's or
root's, or that others can write. Before it gives anything up it asks the
new build what it can read:

- another form of the daemon's own state: refused, only `daemon stop` and
  a new start get there;
- another form of screens: refused, unless `--force`, where the shells go
  on with blank screens and no scrollback.

Limits:

- Not kept: a selection, vi mode, character sets, all of the kitty
  keyboard stack but its top, and tab stops and scroll regions a program
  set. Programs on the alternate screen set theirs again when they redraw.
- Input a program has not read within a second of the reload is dropped,
  and the log says for which pane. Keys on their way to the daemon in the
  moment it lets its windows go can be lost.
- The sessions that had windows count as detached until those windows are
  back, in the order of their numbers, not of their last use.
- If the new build fails to start after the old one is replaced, the
  shells are gone. The checks before (owner, mode, what it reads) are
  there to keep that from happening; they do not prove the build runs.
- A window's daemon of its own (`-e`, `--cwd`) does not reload.
- QUIC gets a new certificate with every start, so a window on another
  machine closes and needs the new one. Its token stays.
- Windows are known to come back on a local socket; over QUIC on the same
  machine only `ctl` was tried.

## Shells

Panes get `TERM=xterm-256color`, `COLORTERM=truecolor`,
`TERM_PROGRAM=owlterm` and `TERM_PROGRAM_VERSION`, and the daemon answers
XTVERSION (`CSI > q`) with `owlterm <version>`.

Underlines come in the styles programs ask for with `CSI 4:x m`
(single, double, curly, dotted, dashed), in the colour set with `SGR 58`
or else the text's, so editors can mark spelling and diagnostics.

Links are underlined under the pointer, which turns into a hand: OSC 8
hyperlinks (such as GCC's links from a warning to its docs) and `http://`,
`https://` and `mailto:` URLs in the text, also across wrapped lines.
Ctrl+click opens one, but only those three schemes: a program cannot get
a `file:` or other handler run by a click, whatever the link's text shows.
`file:` links, as `ls --hyperlink` prints them, are underlined but do not
open; the banner says so.

The kitty keyboard protocol (`CSI > flags u`, all five enhancements) is
supported, so editors and shells that ask for it (fish, Neovim, Helix and
others) can tell Ctrl+I from Tab, Esc from Alt, and see key releases.
Keys are named by what they type unmodified in the active layout, the
alternate key is the Shift level, and no base-layout key is sent. Every
flag set that includes disambiguate (1) or report all keys (8) encodes
like kitty 0.51 does; for the rare sets without either, keys left in
legacy form use owlterm's legacy encoding, which differs from kitty's in
some corners (Alt with non-ASCII letters, lock modifiers). Shortcuts
owlterm handles itself never reach the program, releases included.

The wheel scrolls through the last 10000 lines; a marker in the corner
shows how far. Typing brings the view back to the bottom. Full-screen
programs keep Shift+PageUp and friends for themselves.

Vi mode (Ctrl+Shift+Space) takes the keyboard: `hjkl`, `w b e`, `W B E`,
`0 ^ $`, `H M L`, `{ }`, `%` and the arrows move; `g`/`G`, Ctrl+B/F/U/D,
Ctrl+Y/E and PageUp/PageDown scroll; `v`, `V`, Ctrl+V and Alt+V select
characters, lines, a block or words; `y` copies; Esc drops the selection;
`i`, Ctrl+C or Ctrl+Shift+Space leave. Letters and symbols follow the
keyboard layout.

Search (Ctrl+Shift+F, Ctrl+Shift+B, or `/` and `?` in vi mode) takes a
regex and jumps to the nearest match while you type; matches in view are
highlighted, the current one underlined. Enter and Shift+Enter go to the
next and previous match, Esc ends the search and selects the current
match, so Ctrl+Shift+C copies it. In vi mode Enter puts the cursor on the
match and `n`/`N` go on from there. Ctrl+U clears the query, Ctrl+W
deletes a word. The daemon searches, so remote clients only get the
screen.

On HiDPI outputs the window renders at the output's scale, fractional
scales included (`wp_fractional_scale_v1`), so text stays sharp.

Drag with the left button to select, double-click for a word, triple-click
for a line, hold Ctrl for a block. Dragging past the top or bottom of a
pane scrolls it, faster the farther out. The window follows the drag
itself and tells the daemon only where it ended, so selecting over a slow
connection keeps up with the pointer. Typing drops the selection. Programs
that ask for the mouse (xterm modes 1000, 1002, 1003 with the default,
UTF-8 or SGR encoding) get clicks, drags, motion and the wheel; hold Shift
to select anyway. On the alternate screen (full-screen programs like
`less`) the wheel sends arrow keys, unless the program turns that off
(mode 1007). A click focuses the pane under the pointer.

Programs can copy to the clipboard with OSC 52 (also over SSH); reading it
that way is refused. A copy goes to the windows that show the program's
session and to no other. Wayland only lets the focused window set the
clipboard, so a copy made while owlterm is unfocused is lost.

owlterm reflows wrapped lines on resize. fish does not know that yet and
redraws its prompt as well, which leaves prompt fragments behind while a
window is resized slowly. Tell it in `config.fish`:

```fish
if test "$TERM_PROGRAM" = owlterm
    set -g fish_handle_reflow 0
end
```

## Config

The window reads `$XDG_CONFIG_HOME/owlterm/config.toml`
(`~/.config/owlterm/config.toml`). Every key is optional;
[`config.example.toml`](config.example.toml) lists them with their
defaults. What works:

| Key | |
|---|---|
| `font.family` | family name, `monospace` by default and if not installed |
| `font.size` | logical pixels; `--font-size` overrides it |
| `window.padding` | space around the grid, logical pixels |
| `window.opacity` | of the background and padding, 0 to 1; text, the cursor and coloured cell backgrounds stay opaque |
| `window.blur` | `true` blurs what shows through a translucent background, on compositors with `ext-background-effect-v1` (niri, Hyprland); elsewhere it does nothing |
| `colors.foreground`, `colors.background` | `"#rrggbb"`; a set background also fills the padding and the gaps between panes (`#101010` otherwise) |
| `colors.normal.*`, `colors.bright.*` | the 16 ANSI colours, `black` to `white` |
| `scrollback.lines` | history per pane, up to 100000 |
| `cursor.style` | `"block"`, `"beam"` or `"underline"`, unless a program asks for another (DECSCUSR, `CSI Ps SP q`) |
| `cursor.blink` | blink, unless a program says otherwise; it stops 5 seconds after the last key or output |
| `remote.indicator` | how a pane on another machine is marked: `"badge"` (the default), `"frame"`, `"both"` or `"none"` |
| `remote.color` | of the badge and the frame, `#ff8700` by default |
| `remote.programs` | the programs that put a pane on another machine, by process name |

A pane without the focus, or a window without the keyboard, shows the
cursor as a hollow block.

A pane that runs on another machine is marked, so a shell on a server is
not taken for a local one. It counts as remote while one of
`remote.programs` (`ssh`, `mosh-client`, `telnet` and a few more) is in
its foreground job and reads the terminal: `ssh host`, also under `sudo`
or a wrapper script, but not the `ssh` that `git fetch` runs. The badge
names the host in the pane's top right corner, a row lower while the
scroll marker is there; the frame is a line around the pane. The host is
the one the program was started with, as typed and without the user:
`build` for `ssh -p 2222 me@build`, also when `build` is a name from
`~/.ssh/config`. For a program in `remote.programs` whose arguments
owlterm does not know, or that names no host, the badge has the
program's name. In a window
on a daemon elsewhere (`--quic` to an address other than loopback) every
pane is marked, with that address. The daemon looks at the foreground job
when the pane prints and a quarter of a second later, so the mark comes
as the program starts and goes with the local prompt. It needs a daemon of
protocol 13.

An unknown key or a wrong type
prints the error with its line, a value out of range names the key; either
way the window opens with the defaults and shows the error in a line
across its top, with the full message on stderr. A click on that line or
Ctrl+Shift+Esc dismisses it. Notices about older daemons show there too.
Keybindings are not configurable.

Windows watch the config directory (with inotify, so a save that renames
a new file over the old one counts, and a directory made later is found)
and apply the file 50 ms after it stops changing: font, padding, colours,
opacity, blur and cursor at once, `scrollback.lines` as described below.
Ctrl+Shift+R reads it again by hand. A file that no longer loads keeps
the settings in use and shows why; a fixed one clears that line. Where
inotify is not available the window looks at the file once a second.

Each window draws with its own colours: two windows on one pane may show
it in two themes. Colours a program sets (OSC 4, 10, 11) win in every
window. History lives in the daemon: each window sends its file's
settings when it attaches, so a remote daemon follows the local file.
Programs asking for the colours (OSC 4, 10, 11) get the configured ones.

## PoC limits

- A remote shell is known by the program in the pane's foreground, not by
  where the shell runs: `ssh` inside a local tmux or screen is not marked,
  nor is a daemon reached through a forwarded loopback port. The badge
  has the host `ssh` was started with: a second `ssh` typed on that host
  runs there and is not seen, so the badge stays.

- A detached session ends only with its last shell: attach and `exit`, as
  there is no command to end one. A daemon from before sessions (protocol
  9) keeps showing every window the same panes until it restarts; windows
  say so.
- Full-screen snapshots per pane on change (coalesced, latest wins), no diffs.
- A window is at most 1000 by 500 cells; a larger one leaves the rest
  empty.
- Scroll position, selection, vi mode and search are per pane and shared
  by all windows on its session.
- Programs asking for the colours get those of the last window to attach
  with a `[colors]` section, history length comes from the last one that
  sets `scrollback.lines`; a window without them changes nothing. Running
  panes only ever get more history, a smaller value applies to new panes.
  Removing a colour from the file keeps the daemon's answer to queries
  until it restarts.
- New output moving a focused search match drops the focus (the other
  matches stay highlighted).
- No primary selection (middle-click paste).
- Blur uses only `ext-background-effect-v1`, not KDE's older
  `org_kde_kwin_blur`. How strong the blur is, and whether the compositor
  applies it at all, is the compositor's choice.
- niri fills the space behind a window with its focus ring colour, so
  `window.opacity` shows that colour, blurred or not, until a window rule
  sets `draw-border-with-background false` (match `app-id="dev.owlterm.Owlterm"`).
  Its blur then shows the wallpaper, not the windows below, unless the rule
  also has `background-effect { xray false; }`.
- Hovering an OSC 8 link does not show where it leads, and a link opens
  only with the pointer; from the keyboard, select it in vi mode and copy
  it.
- Fonts come from fontconfig: the `font.family` font (`monospace` unless
  configured) with its bold and italic faces, and fontconfig's fallback order for missing glyphs. Styles
  the family lacks are synthesized, as are all styles with `OWLTERM_FONT`.
  No ligatures, and box-drawing characters come from the font, so lines
  may not join between cells.
- `OWLTERM_DEBUG_KEYS=1` logs key events; `owlterm ui --screenshot F.ppm`
  writes the first complete frame.
