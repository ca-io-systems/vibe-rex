# Vibe Rex

A fork of [Vibe](https://github.com/govijr/Vibe) that keeps Vibe's look and
hosts every terminal in [Rex](https://superlogical.com/rex)'s server.

## What changes

- Each terminal tab is a block in a Rex session labelled `vibe` (blocks are
  labelled `vibe-<tab id>`, windows are named after the program).
- The shell lives in the Rex server. Quit Vibe, reboot, or update Rex, and the
  tab reconnects to the same block on the next launch, with its screen and
  scrollback repainted from Rex.
- The same terminals show up in Rex for Mac, Rex for iOS, and the `rex` CLI:
  `rex block ls -s vibe`, `rex capture`, `rex send`, the Rex agent skill.
- Vibe still draws the terminal (alacritty parser, Vibe themes and fonts).

## Switches

- Rex is used whenever its server socket is there
  (`~/Library/Application Support/rex/server.sock`, or `REX_SERVER`).
- `GX_TERMINAL_HOST=vibe` uses the original Vibe Host instead.
- If Rex can't be reached when a tab opens, that tab falls back to Vibe Host.
- A shell ends only when you close its tab. Tabs Vibe can't bring back at
  launch (for example in a window with no folder) keep running in Rex's `vibe`
  session. `GX_REX_RETAIN=close` ends them at launch instead, as upstream does.

## Known limits

- If the Rex server restarts while Vibe is open, open tabs show as ended. Rex
  brings the blocks back; reopen Vibe (or the tab) to reconnect.
- When Rex for Mac or iOS shows the same block, the last client to take it
  sets its size.
- Rex sets `TERM` itself; Vibe's `TERM=xterm-256color` is not passed through.
- The data stream handshake is not documented by Rex (worked out by
  [rexa](https://github.com/Clete2/rexattach)), so a Rex update can break it.

## Code

- `src/rex_host.rs`: the Rex backend.
- `src/pty_host.rs`: routes the tab's host calls to Rex when it's active.
- Live tests: `cargo test rex_host -- --ignored` with a Rex server running.

## Builds

`.github/workflows/rex-mac.yml` builds an unsigned Apple silicon DMG on every
push to `rex-backend`. The app is named Vibe Rex (`dev.gx.rex`) and updates
only from this fork.
