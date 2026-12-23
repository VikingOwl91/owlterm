# Known limits

owlterm is a proof of concept. This is what is missing or may surprise you.

## Sessions and windows

- Scroll position, selection, vi mode and search belong to the pane, so all windows
  on a session share them.
- A window is at most 1000 by 500 cells. A larger one leaves the rest empty.
- A daemon from before sessions (protocol 9) shows the same panes in every window
  until it restarts. The windows say so.

## Input

- Shortcuts can't be configured.
- No primary selection, so no middle-click paste.
- Only the pointer underlines a link. Vi mode opens the one under its cursor
  with `o`, but nothing shows that the cursor is on one. Hovering an OSC 8 link
  doesn't show where it leads.
- If new output moves the current search match, it is no longer the current one.
  The other matches stay highlighted.

- Over a slow connection, only what you type at a prompt shows before the server
  answers, see [Remote windows](remote.md#typing-over-a-slow-connection). Characters
  other than Latin, Greek and Cyrillic ones wait for it too.

## Scripting

- `ctl expect` sees a pane's screen at the moments it looks, not its output:
  text that was there before matches, text that scrolled past is missed. The
  details are under [scripting](usage.md#scripting-with-owlterm-ctl).
- `ctl wait-for quiet` can't tell a program that is done from one that says
  nothing for a while.
- Neither waits from the pane it waits on, nor goes on after a `daemon reload`.
- A wait does not give the exit status of what ran in the pane. Have the pane
  print it and `expect` that.

## Drawing

- No ligatures.
- Box-drawing characters come from the font, so lines may not join between cells.
- On Linux, blur only works with `ext-background-effect-v1`, not with KDE's older
  `org_kde_kwin_blur`. On niri it needs a [window rule](configuration.md#niri).
  On macOS it uses `NSVisualEffectView`.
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
- Everything owlterm does itself has a key. What the keyboard lacks is a mark:
  a link is underlined under the pointer only, so before `o` opens one in vi mode
  you can't see that the cursor is on it.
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
