# Keys and mouse

- [Shortcuts](#shortcuts)
- [Vi mode](#vi-mode)
- [Search](#search)
- [Mouse](#mouse)
- [Links](#links)
- [Clipboard](#clipboard)

Shortcuts are not configurable.

## Shortcuts

**Panes**

| Keys | Action |
|---|---|
| Ctrl+Shift+E, Ctrl+Shift+Enter | split, new pane to the right |
| Ctrl+Shift+O | split, new pane below |
| Ctrl+Shift+W | close the focused pane |
| Ctrl+Shift+arrows, Ctrl+Shift+H J K L | move the focus |

**Scrolling and finding**

| Keys | Action |
|---|---|
| Shift+PageUp / PageDown | scroll by a page |
| Shift+Home / End | jump to the top or bottom of the history |
| Ctrl+Shift+F / B | search forward / backward |
| Ctrl+Shift+Space | vi mode on or off |

**Everything else**

| Keys | Action |
|---|---|
| Ctrl+Shift+C / V | copy the selection / paste |
| Ctrl+Shift+R | read the config file again |
| Ctrl+Shift+D | leave a [remote session shown in this window](remote.md#in-the-window-you-are-in) and go back to your own; otherwise the program gets it |
| Ctrl+Shift+Esc | dismiss the message at the top of the window |

Full-screen programs such as editors and pagers get Shift+PageUp, PageDown, Home
and End themselves. Typing brings a scrolled view back to the bottom. A marker
in the corner shows how far up you are.

Thin grey lines divide the panes. The focused pane has blue ones, twice as thick,
and a solid cursor; in the others the cursor is a hollow block.

### macOS

The `Ctrl+Shift+*` shortcuts work on macOS too, alongside these `Cmd` bindings:

| Keys | Action |
|---|---|
| Cmd+D, Cmd+Shift+E | split, new pane to the right |
| Cmd+Shift+D, Cmd+Shift+O | split, new pane below |
| Cmd+W | close the focused pane |
| Cmd+Shift+arrows, Cmd+Shift+H J K L | move the focus |
| Cmd+C / V | copy the selection / paste |
| Cmd+F | search forward |
| Cmd+R | read the config file again |
| Cmd+Esc | dismiss the message at the top of the window |
| Cmd+Q / H | quit / hide (from the app menu) |

To use Option as Alt/Meta instead of composing characters on macOS, set
`keyboard.option_as_alt` (`"none"`, `"left"`, `"right"`, or `"both"`) in
`config.toml`.

## Vi mode

Ctrl+Shift+Space gives you a cursor that moves through the screen and history.
The program gets no keys until you leave.

| Keys | Action |
|---|---|
| `h` `j` `k` `l`, arrows | move |
| `w` `b` `e`, `W` `B` `E` | by word |
| `0` `^` `$`, Home, End | start, first character, end of the line |
| `H` `M` `L` | top, middle, bottom of the view |
| `{` `}` `%` | paragraph up, down, matching bracket |
| `g` `G` | top, bottom of the history |
| Ctrl+B / F, PageUp / PageDown | a page up / down |
| Ctrl+U / D | half a page up / down |
| Ctrl+Y / E | a line up / down |
| `v`, `V`, Ctrl+V, Alt+V | select characters, lines, a block, words |
| `y` | copy the selection |
| `o` | open the link under the cursor |
| `/` `?` | search forward, backward |
| `n` `N` | next, previous match |
| Esc | drop the selection |
| `i`, Ctrl+C, Ctrl+Shift+Space | leave vi mode |

Letters and symbols follow your keyboard layout.

## Search

Start with Ctrl+Shift+F or Ctrl+Shift+B, or with `/` and `?` in vi mode. The
query is a regex. The view jumps to the nearest match as you type, matches in
view are highlighted and the current one is underlined.

| Keys | Action |
|---|---|
| Enter / Shift+Enter | next / previous match (not in vi mode) |
| Esc, Ctrl+C | end the search |
| Ctrl+U | clear the query |
| Ctrl+W | delete a word |

Ending a search selects the current match, so Ctrl+Shift+C copies it.

Vi mode differs: Enter puts the cursor on the match and `n` / `N` go on from
there. Esc selects nothing and takes the cursor back to where the search started.

While you type, owlterm looks through the nearest 1000 lines, to stay quick with
a long history. Enter searches all of it. The search runs in the daemon, so a
remote window only receives the screen.

## Mouse

| Action | Effect |
|---|---|
| Click | focus the pane |
| Drag | select |
| Double-click / triple-click | select a word / a line |
| Ctrl+drag | select a block |
| Drag past the top or bottom edge | scroll, faster the farther out |
| Wheel | scroll the history |
| Ctrl+click | open a link (`Cmd+click` on macOS) |

Typing drops the selection.

**Programs that use the mouse** get clicks, drags, motion and the wheel. Hold
Shift to select or scroll with owlterm anyway.

**Full-screen programs that don't,** such as `less`, get arrow keys from the
wheel, unless they turn that off (mode 1007).

While you drag, the window draws the selection itself and only tells the daemon
where it ended. That keeps selecting smooth over a slow connection.

## Links

Links are underlined when the pointer is over them, and the pointer turns into a
hand. owlterm knows two kinds:

- `http://`, `https://` and `mailto:` addresses in the text, also across wrapped
  lines
- hyperlinks set by programs (OSC 8), such as the ones GCC prints to its docs

Ctrl+click (`Cmd+click` on macOS) opens a link with `xdg-open` (or `open` on
macOS), and so does `o` in
[vi mode](#vi-mode) for the link under its cursor. A search is a quick way there:
`?https` and Enter put the cursor on the last address. `o` needs a daemon with
protocol 15 or newer; an older one takes the key and does nothing.

Only links with those three schemes open. A program could otherwise hide a
`file:` link or another handler behind harmless text and have your click run it.
`file:` links, as printed by `ls --hyperlink`, are underlined but don't open; a
message at the top of the window says so.

The line under a link follows the pointer only. Nothing marks the link the vi
cursor is on.

## Clipboard

Ctrl+Shift+C copies and Ctrl+Shift+V pastes. Pasted text is bracketed if the
program asks for it.

Programs can copy to the clipboard too, with OSC 52, which also works over SSH:

- The copy goes to windows showing that program's session, and to no others.
- Reading the clipboard this way is refused.
- Wayland only lets the focused window set the clipboard. A copy made while
  owlterm is in the background is lost. On macOS the clipboard uses
  `NSPasteboard`.

There is no primary selection, so middle-click doesn't paste.
