# Programs and shells

What programs in a pane see, and what they can rely on.

## Environment

| Variable | Value |
|---|---|
| `TERM` | `xterm-256color` |
| `COLORTERM` | `truecolor` |
| `TERM_PROGRAM` | `owlterm` |
| `TERM_PROGRAM_VERSION` | the version |
| `OWLTERM_PANE`, `OWLTERM_DAEMON` | which pane and daemon this is, used by `owlterm attach` and `owlterm --quic`; `ctl expect` and `ctl wait-for` know their own pane by the first |

The daemon also answers XTVERSION (`CSI > q`) with `owlterm <version>`.

## fish

owlterm reflows wrapped lines when a window is resized. fish doesn't know that yet
and redraws its prompt as well, so resizing slowly leaves pieces of the prompt
behind. Tell it in `config.fish`:

```fish
if test "$TERM_PROGRAM" = owlterm
    set -g fish_handle_reflow 0
end
```

## What is supported

| Feature | Notes |
|---|---|
| Kitty keyboard protocol | all five enhancements, [details below](#kitty-keyboard-protocol) |
| Underlines (`CSI 4:x m`) | single, double, curly, dotted, dashed; own colour with `SGR 58`, else the text's |
| Hyperlinks (OSC 8) | [which ones open](keys.md#links) |
| Copying (OSC 52) | writing only, [details](keys.md#clipboard) |
| Colours (OSC 4, 10, 11) | set and query; queries get the configured colours |
| Mouse | modes 1000, 1002 and 1003, with default, UTF-8 or SGR encoding |
| Wheel as arrow keys (1007) | on the alternate screen |
| Cursor style (DECSCUSR) | overrides the config |
| Bracketed paste | |

## Kitty keyboard protocol

Editors and shells that ask for it, such as fish, Neovim and Helix, can tell Ctrl+I
from Tab and Esc from Alt, and see key releases.

For people writing such programs:

- Keys are named by what they type without modifiers in the active layout. The
  alternate key is the Shift level. No base-layout key is sent.
- Flag sets that include disambiguate (1) or report all keys (8) encode like kitty
  0.51.
- With neither of them, keys left in legacy form use owlterm's own legacy encoding.
  It differs from kitty's in a few corners, such as Alt with non-ASCII letters and
  lock modifiers.
- [Shortcuts](keys.md#shortcuts) owlterm handles itself never reach the program,
  and neither do their releases.
