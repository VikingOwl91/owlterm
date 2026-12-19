# Configuration

owlterm reads `$XDG_CONFIG_HOME/owlterm/config.toml`, which is usually
`~/.config/owlterm/config.toml`. Every key is optional.
[`config.example.toml`](../config.example.toml) is a commented file to start
from.

- [All keys](#all-keys)
- [Live reload](#live-reload)
- [When something is wrong](#when-something-is-wrong)
- [Fonts](#fonts)
- [Transparency and blur](#transparency-and-blur)
- [Remote panes](#remote-panes)
- [Several windows, several configs](#several-windows-several-configs)

## All keys

Sizes are in logical pixels, colours are written `"#rrggbb"`.

| Key | Default | Meaning |
|---|---|---|
| `font.family` | `"monospace"` | font family name |
| `font.size` | `16` | 4 to 200; `--font-size` overrides it |
| `window.padding` | `4` | space around the panes, 0 to 200 |
| `window.opacity` | `1.0` | background opacity, 0 to 1 |
| `window.blur` | `false` | blur what shows through |
| `colors.foreground` | `"#d8d8d8"` | text |
| `colors.background` | `"#1c1c1c"` | background |
| `colors.normal.*` | see example | `black`, `red`, `green`, `yellow`, `blue`, `magenta`, `cyan`, `white` |
| `colors.bright.*` | see example | the same eight, bright |
| `scrollback.lines` | `10000` | history per pane, up to 100000 |
| `cursor.style` | `"block"` | `"block"`, `"beam"` or `"underline"` |
| `cursor.blink` | `false` | blink; stops 5 seconds after the last key or output |
| `keyboard.option_as_alt` | `"none"` | macOS only: treat Option as Alt/Meta (`"none"`, `"left"`, `"right"`, `"both"`) |
| `remote.indicator` | `"badge"` | `"badge"`, `"frame"`, `"both"` or `"none"` |
| `remote.color` | `"#ff8700"` | badge and frame |
| `remote.programs` | `ssh`, `slogin`, `mosh-client`, `et`, `telnet`, `rlogin`, `rsh` | programs that put a pane on another machine, by process name |

Two details:

- The padding and the gaps between panes are a darker `#101010` until you set
  `colors.background`. After that they use your colour.
- Programs can ask for another cursor style or blinking (DECSCUSR), and theirs
  wins. A pane without the focus, or a window without the keyboard, always shows a
  hollow block.

## Live reload

Save the file and open windows pick it up within a moment. Saves that replace the file
count, and so do a config directory you create later and a `config.toml` that is
a symlink. Ctrl+Shift+R reads the file by hand.

Everything applies to running windows, with one exception. `scrollback.lines`
only ever gives running panes *more* history. A smaller value applies to new
panes.

If inotify isn't available or stops working (and always on macOS), owlterm
checks the file once a second instead. `Cmd+R` reloads it by hand on macOS.

## When something is wrong

A mistake never keeps a window from opening. The window shows the error in a line
across its top, with the line number or the name of the key, and the full message goes
to stderr. Unknown keys count as mistakes, so typos get noticed.

- **At startup** the whole file is ignored and the defaults are used.
- **On reload** the settings in use stay. Fix the file and the message goes away.

Click the message or press Ctrl+Shift+Esc to dismiss it. If it ends in
`(+N more)`, the next one follows. Messages about older daemons show up in the
same place.

## Fonts

owlterm asks fontconfig on Linux, or CoreText on macOS, for `font.family` and
its bold and italic faces. If the family isn't installed you get the system
monospace font, with a note on stderr. Characters the font lacks come from the
platform's fallback fonts, and missing bold or italic styles are synthesized.

To use a font file directly, set `OWLTERM_FONT=/path/to/font.ttf`. Its bold and
italic are always synthesized.

Text is drawn at the output's real scale, fractional scales included, so it stays
sharp on HiDPI displays.

## Transparency and blur

`window.opacity` affects the background and padding. Text, the cursor and
coloured cell backgrounds stay opaque.

On Linux, `window.blur` needs a compositor with `ext-background-effect-v1`, such
as niri or Hyprland, and an opacity below 1. Elsewhere it does nothing. How
strong the blur is, and whether it's applied at all, is up to the compositor.
On macOS, `window.blur` enables `NSVisualEffectView` behind the window.

### niri

niri fills the space behind a window with its focus ring colour, and that is what
shows through. A window rule fixes it:

```kdl
window-rule {
    match app-id="dev.owlterm.Owlterm"
    draw-border-with-background false
    // Blur the windows below, not just the wallpaper:
    background-effect {
        xray false
    }
}
```

## Remote panes

A pane that runs on another machine is marked, so you don't take a server's shell
for your own.

- `"badge"` names the host in the pane's top right corner. It moves down a row
  while the scroll marker is there.
- `"frame"` draws a line around the pane.

**When is a pane remote?** While one of `remote.programs` is in its foreground and
reads the terminal. `ssh host` counts, also under `sudo` or in a wrapper script.
The `ssh` that `git fetch` runs doesn't. The mark appears as the program starts
and goes when your local prompt is back.

**Which host is shown?** The one you typed, without the user: `build` for
`ssh -p 2222 me@build`, also if `build` is a name from `~/.ssh/config`. If
owlterm can't tell the host, or doesn't know the program's arguments, the badge
shows the program's name.

In a window on a daemon elsewhere (`--quic` to an address that isn't loopback)
every pane is marked with that address.

The mark needs a daemon with protocol 13 or newer. What it can't detect is listed
under [known limits](limits.md#remote-panes).

## Several windows, several configs

Each window draws with its own colours, so two windows on the same pane can show
it in two themes. Colours set by a program (OSC 4, 10, 11) win in every window.

History and the answers to colour queries live in the daemon. Each window sends
its settings when it attaches, so a remote daemon follows your local file. With
several windows:

- Programs that ask for the colours get those of the last window to attach with a
  `[colors]` section.
- The history length comes from the last window that sets `scrollback.lines`.
- A window without these settings changes nothing.
- A colour you remove from the file stays in the daemon's answers until the
  daemon restarts.
