# Known limits

owlterm is a proof of concept. This is what is missing or may surprise you.

## Sessions and windows

- No command ends a detached session. Attach to it and type `exit`.
- Scroll position, selection, vi mode and search belong to the pane, so all windows
  on a session share them.
- A window is at most 1000 by 500 cells. A larger one leaves the rest empty.
- A daemon from before sessions (protocol 9) shows the same panes in every window
  until it restarts. The windows say so.

## Input

- Shortcuts can't be configured.
- No primary selection, so no middle-click paste.
- Links open only with the pointer. From the keyboard, select one in vi mode and
  copy it. Hovering an OSC 8 link doesn't show where it leads.
- If new output moves the current search match, it is no longer the current one.
  The other matches stay highlighted.

## Drawing

- No ligatures.
- Box-drawing characters come from the font, so lines may not join between cells.
- Blur only works with `ext-background-effect-v1`, not with KDE's older
  `org_kde_kwin_blur`. On niri it needs a [window rule](configuration.md#niri).
- Each change sends a pane's whole screen, not just the difference. Changes in quick
  succession are combined.

## Remote panes

The [remote mark](configuration.md#remote-panes) goes by the program in the pane's
foreground, not by where the shell really runs:

- `ssh` inside a local tmux or screen isn't marked.
- A daemon reached through a forwarded loopback port isn't marked either.
- A second `ssh`, typed on the remote host, isn't seen. The badge keeps the first
  host.

## Accessibility

- No screen reader can read a window. owlterm draws its own pixels and tells the
  desktop nothing about the text in them.
- Everything owlterm does itself has a key, but for one thing: links open only
  with the pointer.
- The lines of the focused pane differ from the others by their colour alone, blue
  beside grey, at a contrast of 1.5 to 1. The cursor says it too, solid or hollow,
  but not while a program hides it.
- Nothing checks the colours you configure against each other. With the built-in
  ones plain text has a contrast of 12 to 1 and coloured text at least 4.5 to 1,
  but for black, which is the background's colour. The message and the search
  matches have more, the lines between panes at least 3 to 1.
- The mark of a remote pane is orange, which has 2.4 to 1 on a white background.
  [`remote.color`](configuration.md#remote-panes) changes it; the text on the badge
  is black or white, whichever reads better.

## Reload

`owlterm daemon reload` loses a few things, see
[what gets lost](daemon.md#what-gets-lost).
