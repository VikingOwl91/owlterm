# Usage

- [Windows](#windows)
- [Sessions](#sessions)
- [Attaching](#attaching)
- [Windows of their own: `-e` and `--cwd`](#windows-of-their-own--e-and---cwd)
- [Scripting with `owlterm ctl`](#scripting-with-owlterm-ctl)

## Windows

```sh
owlterm                                # a new window with a new session
owlterm attach                         # the session whose window closed last
owlterm attach 3                       # session 3
owlterm -e btop                        # run a command (also: owlterm -- btop)
owlterm --cwd ~/src                    # a shell in ~/src
owlterm --app-id float --title notes   # for compositor window rules
```

| Option | Effect |
|---|---|
| `-e CMD...`, `-- CMD...` | run `CMD` instead of the shell; everything after it belongs to the command |
| `--cwd DIR`, `--working-directory DIR` | start in `DIR` |
| `--title TITLE` | fixed window title; programs can't change it |
| `--app-id ID` | Wayland app id, `dev.owlterm.Owlterm` by default |
| `--font-size N` | overrides `font.size` from the config |
| `--no-spawn` | don't start a daemon if none is running |
| `--socket PATH` | use the daemon on this socket (or set `OWLTERM_SOCKET`) |
| `--quic ADDR` | use a daemon elsewhere, see [Remote windows](remote.md); in an owlterm window, that window shows it |
| `--new-window` | open a new window where `--quic` or `attach` would use the one you are in |

`owlterm --help` has the complete list.

## Sessions

Every window has a session in the daemon. The session holds its panes, splits,
focus and size.

- **Close the window** and the session is *detached*. The shells keep running.
- **Type `exit` in the last pane** and the session ends. Its windows close, no
  others do. To end sessions without opening them, use
  [`owlterm ctl end`](#ending-sessions).
- **Open a new window** and you get a new session. The one exception is the
  first window after the daemon starts, which takes the shell the daemon
  already runs.

Two windows can show the same session: attach to one that is already open.
Both show the same panes, and the window resized last sets the size.

New shells start in your home directory, wherever you ran `owlterm`. One
daemon serves every window, so it has no directory of its own. To change that
for all panes, start it with `owlterm daemon start --cwd DIR`.

## Attaching

`owlterm attach` opens the session detached last. `owlterm attach ID` opens a
specific one; `owlterm ctl sessions` lists them. The daemon has to be running
already, as `attach` doesn't start one.

**Inside an owlterm window** no second window opens. The current window switches
to the other session and the command returns. What happens to the session you
left depends on what was in it:

- a lone shell running nothing but the attach: it ends
- anything else, such as a split or a background job: it stays, detached

`attach` opens a new window as usual with `--new-window`, when you run it in the
background, outside owlterm, or in a pane that belongs to another daemon or one older than
protocol 11.

## Ending sessions

`owlterm ctl sessions` lists the sessions with what runs in them and where, so that
you can tell them apart:

```
   1  1 pane   detached   zsh in ~
   2  2 panes  detached   vim todo.md in ~/notes, zsh in ~
*  7  1 pane   1 window   zsh in ~
```

A shell's name alone means it is at its prompt with nothing running. A title that a
program set comes last.

```sh
owlterm ctl end 1 2          # these
owlterm ctl end --detached   # every session that no window shows
```

It prints each session it ended. It keeps a session in which a program runs, also a
stopped one or one in the background, and a session that a window shows, and says so.
With `--force` it ends those too; with `--detached --force` still none that a window
shows. The exit status is 1 if a session you named wasn't ended.

Ending a session is like closing its panes: programs get a hangup, and one that
ignores it (`nohup`) goes on without a terminal.

## Windows of their own: `-e` and `--cwd`

App launchers and file managers expect a terminal to end when its command does.
Windows opened with `-e` or `--cwd` therefore get a private daemon, which exits
with the command or when the window closes. You can't attach to them later.

They start where you opened them, or in the directory you named. Splits in such
a window run your shell.

## Scripting with `owlterm ctl`

`ctl` talks to the daemon without opening a window.

```sh
owlterm ctl split right
owlterm ctl send 'ls -la\n'
owlterm ctl key up --ctrl
owlterm ctl dump --pane 2
```

| Command | What it does |
|---|---|
| `sessions` | list sessions and what runs in them; `*` marks the one a window used last |
| `end ID...` or `end --detached` `[--force]` | [end sessions](#ending-sessions) |
| `list` | list panes with id, size and title; `*` marks the focused one |
| `split [right\|down]` | split the focused pane, to the right by default |
| `focus left\|right\|up\|down` | move the focus |
| `close` | close the focused pane |
| `resize COLS ROWS` | set the session's size in cells |
| `send TEXT [--pane ID]` | type text; knows `\n`, `\r`, `\t`, `\e` and `\\` |
| `key NAME [--ctrl] [--alt] [--shift]` | press a named key |
| `dump [--pane ID]` | print a pane's visible text |
| `expect PATTERN [--pane ID] [--timeout SECS]` | wait until a pane shows text the pattern matches, and print its line |
| `wait-for end [--pane ID] [--timeout SECS]` | wait until a pane is gone |
| `wait-for quiet [--for SECS] [--pane ID] [--timeout SECS]` | wait until a pane's programs have written nothing for a while |
| `watch [--frames N] [--timeout SECS]` | print layout, screens and foreground programs as a window gets them |

**Which pane?** Commands without `--pane` go to the session a window used last,
the one marked `*` in `ctl sessions`.

Run `expect` and `wait-for` from another pane than the one they wait on, or from
outside owlterm. In its own pane the shell is busy with the wait and reads what
you sent only after it, so the answer never comes. owlterm refuses such a wait
with status 1; `expect` still finds what its own pane shows already.

**Key names** for `ctl key`: `enter`, `backspace`, `tab`, `esc`, `up`, `down`,
`left`, `right`, `home`, `end`, `pageup`, `pagedown`, `insert`, `delete` and
`f1` to `f35`. From `f13` on they only reach programs that use the kitty keyboard
protocol. Use `ctl send` for letters.

**`ctl expect`** looks at what `ctl dump` would print, twenty times a second,
until the pattern matches or 5 seconds have passed, unless `--timeout` says
otherwise. The pattern is a regex as in the [search](keys.md#search): any case
unless it has a capital letter, and the classes `\S`, `\D` and `\W` count as one.
`^` and `$` are the ends of a line. A line the pane wraps is two lines to the
pattern.

```sh
run=$RANDOM
owlterm ctl send "make; echo made-$run-\$?\n"
owlterm ctl expect "made-$run-[0-9]" --timeout 600
```

| Status | Meaning |
|---|---|
| 0 | found; the line is on stdout |
| 124 | not found in time; what the pane shows is on stderr |
| 1 | no such pane, the pane closed, a wait for the pane it runs in, or the daemon stopped or was reloaded |
| 2 | the pattern is no regex, or options that can't be together |

It sees the screen, not the output:

- Text that is on the screen already matches at once: the command line you just
  sent, and the answer of an earlier run. The example waits for a digit where the
  line typed has `$?`, behind a number that every run draws anew.
- Text that scrolls out of view between two looks is missed.
- A pane whose view is scrolled up, with the wheel or in vi mode, shows that
  view. New output doesn't match until the view is back at the bottom.

Without `--pane` it waits on the pane that has the focus when it starts, and
stays with it.

**`ctl wait-for`** waits for what a screen doesn't tell. It has no time limit
unless you give `--timeout`, and prints nothing to stdout. The statuses are those
of `expect`, and so is the choice of the pane. Seconds can be parts, as `0.5`,
here and for `expect`. It needs a daemon with protocol 16 or newer; after an
update, `owlterm daemon reload` gets you there.

A `daemon reload` ends a wait of either kind with status 1: the pane lives on,
but the wait does not look for the daemon again.

```sh
owlterm ctl send --pane 2 'make test; exit\n' &&
    owlterm ctl wait-for end --pane 2 &&
    notify-send 'tests are through'
```

`owlterm ctl list` names the panes there are. Chain the commands with `&&` as
above: a `send` to a pane that isn't there fails, and the wait is not started.

- **`end`** waits until the pane is gone: its program ended or the pane was
  closed. A pane that went before you asked counts as well, so there is no race
  with a quick command; stderr then says that it had ended before. That also
  holds for the id of a pane long gone. An id no pane ever had is an error. If
  the daemon stops, its panes end with it; over QUIC a connection that breaks is
  an error instead.
- **`quiet`** waits until the programs in the pane have written nothing for
  `--for` seconds, 1 by default, counted from the start of the wait. It counts
  what is written, not what shows: a spinner that redraws the same line is not
  quiet. The echo of what you type is output too. A build step that says nothing
  for that long looks quiet, so this fits a prompt better than a compiler. A pane
  that ends meanwhile is an error.

**`ctl watch`** stops after one screen update, or gives up after 5 seconds,
unless told otherwise. It doesn't count as a window: the session keeps its size
and stays detached if it was. Only a daemon older than protocol 12 can't do
that. There, `watch` resizes the session to 80x24 and says so.
