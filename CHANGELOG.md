# Changelog

Notable changes to Kil. The download is always the latest build
([`Kil-arm64.dmg`](https://raw.githubusercontent.com/timwuhaotian/kil/main/releases/Kil-arm64.dmg)); the
versions below are how we track releases, and match `Cargo.toml` and the app's Info.plist.

## Unreleased

## 0.3.0 — 2026-12-31

- **Kil Mobile: several phones, several desktops.** Pairing is now a per-device registry
  (up to 8 devices, up to 4 unspent one-time codes): each phone pairs with its own QR and
  stays paired until revoked, and a v=1 pairing file migrates without rotating the
  certificate. The Settings ▸ Kil Mobile panel (was Agent on Edge) lists every device with
  when it paired and was last seen, with a **Revoke** button each; **Add device** mints a new
  one-time QR on the same certificate and port without disturbing the paired phones;
  **Reset pairing** still revokes every phone and rotates the certificate, code and port.
  The QR also carries the Mac's name (`&name=`), and phones pair with `KIL4 <code> <name>`
  and reconnect with `KIL3 <id>`.
- **Open a new tab from the phone.** A phone can ask the desktop to adopt a session it
  spawned: Kil opens it in a new tab, or splits the active tab right or down, and the new tab
  appears in the sidebar like any desktop tab.
- **Richer tab info for the phone.** Published tabs now carry the focused pane's foreground
  `job` and the tab's last notice (class done/error/blocked, title, body, time), and the
  session roster carries each session's `job`. Against an older session server (one that
  does not answer `PendingAdopts`) the app publishes its tabs in the old base-only shape,
  so every tab still syncs instead of the server misreading one tab's extras as the next
  tab's start.
- **Safer remote sessions.** A paired phone can no longer stop every desktop job (`StopAll`
  is refused for remote connections), and ending a session from the phone now sends a clean
  exit to every attached client so the desktop closes the tab instead of showing a failed
  pane.
- **Safer `config.toml`.** `~/.config/kil/config.toml` is kept owner-only (`0600`), since it
  can hold the Cloudflare Tunnel token: it is tightened on load if it was looser, and after
  every write.

## 0.2.4 — 2026-12-27

- **New Tab in Group.** A tab group's right-click menu now opens a new tab at the end of the
  group and selects it, leaving the group's fold as it was.

## 0.2.3 — 2026-12-26

- **Smoother update progress.** The bar now moves at your display’s refresh rate while Kil
  checks for updates, downloads a file of unknown size, or verifies the update.

## 0.2.2 — 2026-12-26

- **An empty paste no longer blocks typing.** Kil ignores empty input both locally and when
  sending to a session server, including one still running from an earlier release.
- **Close split panes in quick succession** without leaving an unresponsive pane behind.
  Quitting during a close animation now restores focus to the right pane on relaunch.
- **Keyboard shortcuts survive edits.** Recording a backslash or quote no longer invalidates
  `keymap.toml`. Changing a command again leaves its old shortcut alone if you've reassigned it.
- **Less copying and lower memory use.** Large pastes no longer move all remaining text on each
  partial write. A client reading a steady stream of output no longer makes the server keep
  everything it has already sent.

## 0.2.1 — 2026-12-20

- **Group headers stand out.** A tab group's header in the sidebar was set smaller and dimmer
  than the tab titles under it. It is now a 36 px line with the name in 14 pt bold in the
  title color, and the tab count it shows when folded in 12 pt.

## 0.2.0 — 2026-12-03

- **Opt-in hooks for coding agents.** A pane running killi, Claude Code or OMP now keeps a
  small **Integrate** banner while Kil's hooks are absent. **Install** preserves existing settings
  and adds done, error and input-needed notifications; **Dismiss** remembers the choice. Hooks
  write OSC 777 to their pane's terminal, so a notification still belongs to Kil and its click
  returns to that pane. killi and OMP integrations start with their next launch.

## 0.1.3 — 2026-12-02

- **Panes show their shell without a click.** A tab fades in when it opens or is switched to,
  and a pane cached during the fade kept replaying its nearly transparent first frame, so an
  idle shell (every restored tab at launch) stayed blank until clicked. A cached pane now draws
  again whenever the opacity around it changes, and replays once the fade is over.

## 0.1.2 — 2026-12-02

- **No more crash at launch.** Kil 0.1.1 could abort a few seconds after opening, and panes
  could stay blank until clicked: a sidebar row cached inside the sidebar could replay drawing
  recorded two frames back. A cached view now replays only what it drew in the frame just
  before, and draws itself again otherwise.

## 0.1.1 — 2026-12-02

- **A split animation that re-shapes nothing.** A pane that is settling into place is now laid
  out at the box it lands in and slides to the divider at paint time, clipped to the divider's
  own half of the split; the clip and the slide both reach hit-testing, so the two halves meet
  at the divider under the pointer. Splitting, closing and equalizing a tab move no layout, so
  a terminal's shaped rows and a cached pane's cached frame hold still while the divider
  sweeps, and each pane's grid still resizes exactly once when the animation settles.

## 0.1.0 — 2026-12-02

- **Faster rendering and streaming (performance pass, part 1).** Glyph runs now break only on
  font face and character width instead of every colour or underline change, so coloured,
  underlined and syntax-highlighted rows shape as one run instead of one per cell; the
  terminal element keeps its buffers between frames, and unchanged rows share their text
  with the shaped-line cache. A 64 KiB notification scan is now a memchr pass (~38× faster
  on plain output), the pane loop caps a single read pass at 256 KiB so a keystroke never
  waits behind a megabyte of output, and a stalled client's queues shrink back after
  flushing instead of keeping megabytes. Scrollback state is now copied in bands with the
  terminal lock released between them, so attaching no longer freezes a busy shell, and the
  bundle no longer drags in the AV1 encoder, the unused image decoder stack, or gpui's
  Linux backends.

- **A quieter sidebar (performance pass, part 2).** Each row and group header is now its own
  cached view, rebuilt only when what it draws changes (title, status, hover, rename, the
  pill), instead of on every redraw: a cursor blink, new output or a hover crossing rebuilds
  no rows at all, and the selection pill rebuilds only the two rows it touches. A dragged
  row's preview is built when the drag starts, not on every render; the rows' group summaries
  and the New Tab key label are computed once per change. Typing and resize read the terminal
  under one lock instead of three, and a live resize runs at most 30 times a second. The
  remote bridge pumps its tunnels in 64 KiB records instead of 8 KiB and handshakes new
  connections concurrently instead of one at a time.

- **Faster launch and restore (performance pass, part 3).** The window now paints before
  the launch's slow path runs: the session server's connect-or-launch (up to 3 s cold) and
  the first session list run in the background, and the panes fill in when the answer lands
  (a muted **Connecting to Kil's session server…** line shows first); the Agent on Edge
  bridge starts after the window is open. The server claims a pane's id before spawning it,
  so restoring many panes at once no longer queues behind one slow spawn, and a selection
  drag runs once per move instead of twice, redrawing only when the cell under the pointer
  changes. The server's sockets get 64 KiB buffers (macOS defaults to 8 KiB), its roster
  probes each session's kernel state once per listing, and a wheel notch takes one terminal
  lock.

- **A cheaper save, quit and restore (performance pass, part 4).** Quitting no longer
  freezes the window for up to a second: the stop-all round trip and the save's file
  writes run in the background and the app quits when they land. A save tick asks each
  pane for its state once per change instead of walking its processes every 2 s, saves
  run one at a time so overlapping ones can't skip each other's screens, and a slow disk
  write no longer blocks the UI. A launch that reattaches no longer reads the saved
  screens it would throw away, and the rest are read when the pane spawns, not on the UI
  thread. The memory figures now count both of a pane's terminals and the history parked
  behind the alternate screen (they under-reported up to ~2×), a cursor shape change is
  one lock instead of a full snapshot, and typing through an IME allocates nothing per
  keystroke.

- **A lighter wire and a bounded event queue (performance pass, part 5).** A frame now
  reads from the socket straight into the wire buffer without a copy, and a large paste
  reaches the program in protocol-sized chunks instead of one frame that could exceed the
  limit. A restored session whose saved screens are too large to replay is dropped with a
  warning instead of exhausting memory, and the settings clamp `scrollback_lines` at
  100 000 lines wherever it is written. The sidebar's memory reading — grid and process
  walk alike — now runs entirely on a background thread, and waits while the window is
  minimized or wholly covered, the state its display link already stops in. A program that
  sets its title in a loop queues one event instead of thousands (the pane reads the latest
  title), and the pane's event channel is bounded: past 4096 waiting events a spamming
  program's notifications and clipboard writes drop, while exit news never does.

- **Fewer wakeups and sockets (performance pass, part 6).** The presence round trip —
  the sidebar's tabs and the phone's watching/driving marks — now runs on one connection
  instead of three every two seconds, publishes the tabs only when the sidebar changed,
  and stops entirely while the Agent on Edge bridge is off (no phone can be there). A pane
  nobody draws probes its job's state at 1 Hz instead of 4, and the bridge runs on one
  runtime worker instead of one per core, with its WebSocket shim reusing its frame
  buffers. The update window's waiting sweep is stepped by its 100 ms poll instead of an
  endless animation that kept the display link running while the window showed, and the
  Settings panel's bridge poll stops once the pairing is steady (its QR bitmap is drawn
  off the UI thread). In gpui, a `notify` during a draw now marks the window dirty instead
  of being dropped, a dropped display link no longer leaks its dispatch source, and the
  pause-to-first-frame gap is logged; the ProMotion trade-off of the idle display link —
  one frame after a wake against 0% idle CPU — is documented and accepted.

## 0.0.44 — 2026-11-30

- **New app icon.** The `>_` of a prompt drawn in grains on a night plate, in the style of Tap's
  icon; the tile from killi's logo is gone.

## 0.0.43 — 2026-11-23

- **Fewer freezes.** Quitting, or switching Agent on Edge off or on, while the bridge was still
  starting (a tunnel that takes up to 30 s to register) held the window until the setup ended;
  it now gives way at once. A window whose display link failed to start (display asleep or
  reconfiguring) kept waiting for frames that never came; the next change to the window starts
  it again. The sidebar's memory figures are read off the UI thread, so a slow process query
  no longer stalls the window every 2 s.

## 0.0.42 — 2026-11-20

- **Tab groups in the sidebar.** Right-click a tab for **New Group from Tab**, name the group in
  place, and drag other tabs into it: a dragged row joins the group of the row it passes, and
  leaves it out past the header or below the last row. Click a header to fold the group away
  (it then shows how many tabs it holds and their most urgent status mark), double-click to
  rename it, right-click for **Rename Group…** and **Ungroup**, or drag the header to move the
  whole group. The active tab stays visible under a folded header, `⌘1`…`⌘9` and
  previous/next tab skip folded tabs, and a tab let go on a folded header joins that group.
  Groups live below the pinned tabs; pinning a tab takes it out of its group. Groups, names and
  folds reopen with everything else.
- **A resizable sidebar.** Drag the border between the sidebar and the terminal to make the
  sidebar 160–400 px wide; double-click the border to go back to 220 px. The width reopens at
  the next launch.

## 0.0.41 — 2026-11-15

- **Pair once, reconnect from anywhere.** The first phone still spends the one-time QR code,
  but its device key and the bridge identity now survive Kil and bridge restarts. Reconnects
  use a certificate-bound challenge-response, the Mac stores only the key verifier, and
  **Reset pairing** explicitly revokes the old phone. The enabled and Public internet switches
  are remembered too. Authentication is bounded and throttled, and public WebSocket relays
  retain the pinned TLS connection, so Cloudflare still sees only ciphertext.
- **The phone follows Kil's whole sidebar.** Kil publishes tab titles, folders, order, active
  and pinned state alongside their live panes, letting Agent on Edge stay on the full tab list
  and keep it in sync instead of dropping straight into an arbitrary pane. Older servers still
  use the roster fallback.

## 0.0.40 — 2026-11-15

- **Public internet runs on your own Cloudflare Tunnel now.** Instead of an
  anonymous Quick Tunnel with a random hostname, the Agent on Edge bridge
  connects a tunnel from your Cloudflare account: put its public hostname and
  token in Settings ▸ Agent on Edge (`tunnel_hostname`/`tunnel_token` in
  `config.toml`), point the tunnel's ingress at `http://127.0.0.1:48242`, and
  the QR names your domain — stable across restarts, still ciphertext-only to
  Cloudflare, and the QR still carries the LAN address for at home.
- **The session server can describe its panes.** A new roster query answers
  with each session's title, working directory and busy state, so Agent on
  Edge opens onto every tab by name instead of landing in one pane. Older
  clients and servers are unaffected; a server that doesn't know the query
  just hangs up that one connection.

## 0.0.39 — 2026-11-15

- **Public internet no longer asks the router for anything.** The Agent on Edge
  bridge's public mode used to set up a UPnP port mapping, which simply does not
  exist on routers with UPnP off, behind CGNAT, or behind a second NAT — the QR
  never worked there. It now opens a Cloudflare Quick Tunnel instead:
  `cloudflared` dials out (no account, no router setup), the pinned TLS stream
  rides inside it as ciphertext, and the QR also carries the LAN address, which
  the phone prefers at home. Needs `cloudflared` (`brew install cloudflared`);
  the tunnel closes when the bridge stops.

## 0.0.38 — 2026-11-13

- **The command line is strict.** `kil --help` (`-h`) and `kil --version` (`-V`)
  print help and the version. Any other argument — a typo, a path, `-e` — is
  rejected with exit code 2 instead of opening the window. `kil --server` still
  takes exactly its directory, `kil --remote` keeps its `--host`/`--port`/`--public`
  flags with errors instead of silently ignoring leftovers, and `kil-remote`
  learned `--version`.

## 0.0.37 — 2026-11-11

- **Notifications show the current app icon.** The in-place update swapped the bundle
  without telling the system, so notifications kept showing the previous icon; staged
  downloads also lingered as dead records under Kil's id. Kil now re-registers the new
  bundle after installing, and unregisters staged copies.

## 0.0.36 — 2026-11-10

- **Pin shortcuts.** `⌘⇧P` pins the active tab and `⌥⌘⇧P` unpins it. Both commands appear in
  Settings ▸ Keyboard and can be rebound as `pin_tab` and `unpin_tab` in `keymap.toml`.

## 0.0.35 — 2026-11-10

- **Pin important sidebar tabs.** Right-click a tab for **Pin Tab** / **Unpin Tab**. Pinned tabs
  stay together at the top, dragging reorders within each group, the active tab stays selected,
  and pinned state and order are restored on the next launch.

## 0.0.34 — 2026-11-09

- **The pairing code no longer expires.** It is spent by the first phone, and that phone's token
  reconnects for as long as the bridge runs — so the QR stays good until you switch the bridge
  off, however long you take to scan it. **New QR** is for a second phone or a re-pair.
- **The bridge belongs to Kil, not to the Settings panel.** Closing Settings leaves the tunnel up;
  only the switch, or quitting Kil, stops it — and quitting stops it even from a terminal
  (`kil --remote`), so a public port mapping never outlives Kil.
- **The Remote panel says when the server is too old to mark a phone.** A session server started by
  an older Kil reports no phone at all, and the panel used to show nothing about it. Settings ▸ Agent
  on Edge now says so under the QR, with the remedy: **Kil ▸ Restart** brings up the new server. The
  bridge probes the server once when it starts instead of once per connection.

## 0.0.33 — 2026-11-09

- **A phone on a pane reads at a glance.** The tab's row in the sidebar is outlined in the
  theme's accent and carries a phone badge while Agent on Edge is attached; when the phone
  types, the outline and badge turn solid. This replaces the dots on the tab row and in the
  pane's corner, and the red driving mark that read like an error.
- **A pane no longer shows itself ended while its job runs on.** A client that kept up was
  still dropped by the session server whenever a megabyte of output arrived in one read, or
  when the scrollback it attached to was over a megabyte — a wide pane's full history is —
  and the window then showed "ended" with a `!`, and its later resizes went nowhere, so the
  program kept drawing at its old size in a corner of the pane. Clients now get output as it
  is read, the state an attach starts with is not counted as falling behind, and the limit is
  4 MB. If the server does drop the window's connection, the pane attaches again at once from
  the full state, with its own size and theme.
- **The phone follows the window.** The server sends a phone the window's theme colors when
  it attaches and when the theme changes, and the window's grid when it is resized. Older
  phones skip the frames.
- A session server started by an older Kil keeps running its own code until Kil ▸ Restart
  or Kil ▸ Quit and Stop All Jobs: before 0.0.31 it handed a session to the phone and cut
  the window off, and before 0.0.32 it reports no phone at all.

## 0.0.32 — 2026-11-09

- **See when your phone is on a pane.** A phone attached through Agent on Edge now
  marks the panes it watches: a small dot on the tab row and in the pane's corner.
  When the phone types, the mark turns red instead — it is driving, not just
  watching — and falls back to the dot 10 s after its last keystroke. The app polls
  the server every 2 s, detaching clears both marks, and nothing is ever locked: a
  marked pane stays fully usable. The frames are additive and the protocol stays 2,
  so old and new servers, bridges and apps mix.

## 0.0.31 — 2026-11-09

- **A session can have several clients at once.** Attaching a second client (Agent on
  Edge on the phone) used to evict the first (the Kil window), which then showed an
  exit banner for a session that was still running. Output is now fanned out to every
  attached client and input is taken from any; a client that stops reading or falls
  more than a megabyte behind is dropped on its own, and the program never waits for
  a terminal. No protocol change: old and new sides interoperate.

## 0.0.30 — 2026-11-09

- **Agent on Edge in the Settings window.** Settings ▸ Agent on Edge now shows the pairing
  QR code in the app — no terminal command needed. Enable the bridge, tick Public internet
  for a `UPnP` port mapping to the public IP, and the mapping is removed when you switch it
  off or close the window.

- **Agent on Edge over the internet, still no cloud.** `kil --remote --public` asks the
  router (UPnP) for a port mapping to the Mac's public IP and prints a QR that pairs an
  iPhone from anywhere. The bridge throttles failed pairing attempts, so the one-time code
  is safe on a public port, and the mapping is removed when the bridge stops.

## 0.0.29 — 2026-11-09

- **Themes now match killi.** The nine themes are killi's `/theme` skins — Batman, Iced
  Coffee, Creamery Station, Pastel Tweencore, Cappuccino, Shades of Gray, Off White, Red
  Orange and Snow and Ice — each painted from the skin's own palette. Night, Fjord, Ember and
  Dusk are gone: `theme = "night"` no longer parses; use one of the nine names above.
- **Remote panes for Agent on Edge.** `kil --remote` (or the standalone `kil-remote` binary)
  wraps the session server's Unix socket in a paired TLS tunnel: the Mac prints a QR code
  carrying the address, a one-time pairing code and the certificate's fingerprint, and after
  pairing the bridge only pumps bytes between the TLS stream and the socket — the server's
  wire protocol and its `peer_uid` trust check are untouched.

## 0.0.28 — 2026-11-09

- **The sidebar follows the active tab.** With more tabs than fit, `⌘1…9`, `⌘⇧[` / `]`
  and notification clicks scroll the selected row into view. Long folder paths shorten
  from the front, so the current folder stays visible instead of being cut off.
- **The exit banner moved to the top of the pane**, so a crashed program's last lines
  stay readable, and it says `exited 1` / `killed: SIGKILL` as documented. Clicking
  it closes the pane.
- **Selection drags past the pane edge**, with autoscroll, and shift-click extends the
  selection from its anchor.
- **Steady cursors stay steady.** A program that asks for one (vim) no longer blinks,
  and the blink itself fades over 100 ms.
- **Settings fixes.** Recording a shortcut no longer swallows typing in terminals,
  Escape cancels it, and bare letters are refused. Validation errors pin to the
  bottom instead of hiding below the fold, keymap file errors show here too, and
  **Check Now** says **Checking…** while it works. Toggles show their knob on every
  theme, and fields support shift-select, drag-select, word-select, copy and cut.
- **Rebinding fully moves a command.** Both defaults of next/previous tab unbind, all
  bound chords display, and the display matches the menus (`^⌥⇧⌘` order, `⌫ ⌦ ⎋`
  glyphs). The file tolerates `[bindings]` comments and single quotes, and keeps
  trailing comments.
- **Links.** A URL wrapped across rows opens whole, Chinese punctuation no longer
  glues onto URLs, and markdown links with parentheses open whole.
- **Menus.** Quit is last again, the Window menu has Minimize (`⌘M`) and Zoom, and
  the Kil menu has About Kil.
- **Notifications.** Dismissing one no longer jumps to its pane, and repeats from
  the same pane coalesce instead of stacking.
- **Update window.** A background check opens without stealing focus, failures no
  longer paint over the buttons, and offline failures say so plainly.
- **Contrast.** Muted text meets AA on every theme, menu hover and toggle knobs use
  dark-on-accent, and input borders show at rest.
- **F13–F20 work**, double-clicking **New Tab** opens one tab, notices no longer
  click through to the terminal, and a `Motion::scale` of 0 disables animations.

## 0.0.27 — 2026-11-08

- **Updates download again.** GitHub's `github.com/<repo>/raw/<branch>/<file>` link answers
  **504**, so the updater could not download a release (**Kil can't update right now**), and
  the README's download link was dead too. Every file Kil fetches now comes from
  `raw.githubusercontent.com`, which serves the same bytes, and a failure no longer says
  `curl: curl:`.

## 0.0.26 — 2026-11-08

- **A new release now asks.** The periodic check used to download a release silently and
  install it when Kil quit, so a Kil left open for days never said anything. Once a release
  is downloaded and checked, the update window opens on its own — **Update to Kil x.y.z?** —
  with the changelog entries for every version since the running one. **Restart Now**
  updates at once; **Later** keeps the old behavior and installs on quit, and the ask comes
  once per run, not at every check.

## 0.0.25 — 2026-11-08

- **A new app icon.** Kil's icon is now the terminal tile from killi's logo, taken
  whole: the light-blue rounded square with the `>_` prompt. Nothing else changes.

## 0.0.24 — 2026-11-07

- **Cmd-click opens links.** A bare URL, a markdown link's span, or a program's
  OSC 8 hyperlink opens in the default browser (`http`, `https` and `file`
  only), even when a full-screen program owns the mouse. A plain click still
  selects.

## 0.0.23 — 2026-11-04

- **Kil ▸ Restart.** The Kil menu has a **Restart** item: it stops every running job, saves
  the layout, quits and opens Kil again, so a fresh window comes back on the same tabs. A job
  that was running is typed into its new shell again, as after any other ending.

## 0.0.22 — 2026-11-01

- **Batman replaces the Paper theme.** Black background, cream text and the logo's palette,
  with the logo yellow (`#ffff36`) as the accent: the focused pane's border, tab marks and
  Settings controls now use it. `theme = "paper"` no longer parses; use `theme = "batman"`.

## 0.0.21 — 2026-10-31

- **The focused pane's border stays visible beside split dividers.** In side-by-side or
  stacked splits, dividers no longer cover its left or top edge. The border sits 1px
  inward, keeping the same color and thickness and leaving divider drag areas unchanged.

## 0.0.20 — 2026-10-31

- **The focused pane gets a thin accent border.** With several panes, the focused one is
  outlined by a 1px line in the theme's accent color, fading in as focus moves, so it
  shows even on dark themes where the dim alone is faint.

## 0.0.19 — 2026-10-27

- **Programs that ask for drag reports own the selection.** Under 1002/1003
  (killi's fullscreen mode, killi 0.6.7), the press, drags and release reach
  the program as reports — clamped to the grid past the pane's edge, so its
  edge autoscroll keeps moving — and Kil selects nothing. Shift+drag stays
  Kil's own selection, as in xterm; 1000-only programs are untouched.

## 0.0.18 — 2026-10-25

- **Clicking a killi notification no longer opens Script Editor after an upgrade.** The
  session server outlives app upgrades, and it kept stamping new shells with its own old
  `TERM_PROGRAM_VERSION`, so killi judged Kil too old for OSC 9 and fell back to
  `osascript` — whose notifications belong to Script Editor. The app now stamps its own
  name and version into every spawn, over whatever server runs it, so new panes get Kil's
  own notifications again (shells already running keep their env until restarted).
- **Notifications say where they came from.** A program's bare "Done" now shows with the
  foreground job as its title and the tab and folder as a subtitle, instead of a lone
  "Done" with no clue which pane finished.

## 0.0.17 — 2026-10-25

- **Drag a file onto a pane.** Its path is typed where it lands, shell-escaped with a space
  after it, as Terminal.app does; several files come as a run. A program in bracketed-paste
  mode gets them as one paste, so killi 0.4.10 attaches a dropped image as `[Image #N]` and
  names any other file with `@`. Before, a drop did nothing.

## 0.0.16 — 2026-10-24

- **The New Tab button lines up with the tabs.** Its plus is drawn centered in the status
  column where the rows' ring and dot go, and "New Tab" starts where the tab titles do, so
  the button reads as the row that would come next. Hovering it shows the keys that do the
  same (`⌘T`, or whatever `keymap.toml` binds).

## 0.0.15 — 2026-10-24

- **A `/kil-config` skill for coding agents working in the repo.** Asked where Kil's config
  lives, what a key accepts or how to rebind a key, an agent used to answer from memory. The
  skill reads `settings.rs`, `keymap.rs` and the user's own `config.toml`, `keymap.toml` and
  Application Support files, and reports paths, every key with its default, range and current
  value, the keymap, how changes apply, and the repo version against the installed app. No
  change to the app itself.

## 0.0.14 — 2026-10-22

- **Clicking a notification goes to the tab and pane that sent it.** It used to open Script
  Editor: the notification was posted through `osascript`, so macOS counted it as Script
  Editor's. Kil now posts its own, so it shows under Kil, and a click brings Kil forward on
  the pane that sent that notification, not the latest one. The first notification asks macOS
  for permission to show them.

## 0.0.13 — 2026-10-22

- **Cmd-V with an image on the clipboard reaches coding agents.** A program in
  bracketed-paste mode gets an empty paste, so killi attaches the image; before, Kil sent
  nothing and only Ctrl-V worked.

## 0.0.12 — 2026-10-22

- **Restart to Update works from the Kil menu.** Choosing it with the terminal window in
  front did nothing; it now quits, installs the update and reopens Kil, as the update
  window's Restart Now button already did.
- Quitting no longer installs a staged update over a newer Kil that was put in Applications
  by hand since the download.

## 0.0.11 — 2026-10-22

- **Notifications from programs.** A program that posts one (OSC 9 or OSC 777, as killi,
  Claude Code and others do when a long job ends) shows a macOS notification when its tab
  isn't in view, and the tab gets the finished dot. Clicking the notification brings Kil
  forward and goes to that pane. A program in the tab you're looking at stays quiet.

## 0.0.10 — 2026-10-21

- **Dragging a tab shows it moving.** The row lifts off the sidebar and follows the pointer
  up and down, an open slot shows where it will land, the rows it passes slide out of its
  way, and when you let go it settles into place.
- **Split buttons** at the top right of the tab split the focused pane right or down, the
  same as `⌘⇧D` and `⌘D`.
- Tab titles are semibold, so they stand out from the folder line under them.
- A new tab is named for its folder at once, instead of “shell” until its shell started.
- A split made right after another, before the pane it split had its shell, opened in your
  home folder; it now opens where that pane is.
- A pane split off below had its first prompt at the bottom of the pane instead of the top.
  It grew in from nothing, and its shell started one row high: growing pulled the blank
  screen back from scrollback above the prompt. A new pane now takes its size once the
  split has settled.

## 0.0.9 — 2026-10-21

- **Check for Updates shows what it's doing.** A small window opens at once and follows the
  check: a sweeping bar while it asks for the latest version, a bar that fills with the
  download (“1.8 MB of 4.6 MB”), then the signature checks. When the new Kil is ready it
  offers **Restart Now** or **Later**; later, it installs when you quit, so the next launch is
  the new version. **Hide** closes the window and it comes back with the outcome. **Check Now**
  in Settings opens the same window.

## 0.0.8 — 2026-10-20

- **An idle Kil uses no CPU.** A window with nothing to draw stops asking macOS for frames: it
  used to wake 60–120 times a second, 0.4% CPU on an M4 Pro, and now measures 0.0%. A blinking
  cursor redraws only itself instead of the whole pane (1.2% to 0.7%), output in one pane no
  longer lays the sidebar out again, and the memory figures redraw the sidebar only when one it
  shows changes.
- **Less writing to disk.** The session is saved when it changes, not at every redraw: a
  blinking cursor used to rewrite `session.toml` every 2 s. Screens are saved at most every
  30 s while output continues, and only when they changed; the session server keeps them
  through a crash of Kil, and quitting still saves everything at once. Saving a long colored
  scrollback holds its pane half as long.
- The session server sleeps until a session or a client comes or goes, instead of waking
  every second.

## 0.0.7 — 2026-10-20

- The sidebar says what each tab's panes cost: the memory of the program running in it and
  everything that program started, next to the tab's title, and the total for every tab at
  the bottom. Under memory pressure the bottom line also shows how much swap is in use. A
  program that grows to gigabytes — an agent with its own subprocesses — used to be invisible
  until macOS named Kil as the app at fault.

## 0.0.6 — 2026-10-19

- **Kil updates itself.** It checks at launch and every six hours, downloads a new release in
  the background, checks its checksum, Developer ID signature and notarization, and installs
  it when Kil quits; jobs keep running. **Kil ▸ Check for Updates…** checks now and offers
  **Restart Now**. Turn it off with **Settings ▸ Updates** or `auto_update = false`. This
  release has to be installed by hand once; later ones arrive on their own.
- Drag a tab up or down the sidebar to reorder it; the new order is saved with the session.
- Double-click the top of the sidebar to fill the screen, and again to go back (or whatever
  System Settings ▸ Desktop & Dock says a title-bar double-click does).
- **Settings ▸ Theme ▸ Sidebar opacity** (`sidebar_opacity` in `config.toml`, 0–1) sets how
  much of the blurred desktop shows through the sidebar; **Reset** goes back to the theme's.
- The wheel sends mouse wheel events to programs that ask for mouse reporting, as Claude
  Code's full-screen view does, instead of arrow keys that barely scrolled it.

## 0.0.5 — 2026-10-18

- `⇧↩` inserts a newline in Claude Code, kimi and other TUIs instead of sending the line: it
  sends ESC CR, like `⌥↩`.
- The README's download link fetches the DMG directly, and `scripts/release.sh` refuses to
  build a release unless the README links it.
- Open-source project files: contributing guide, code of conduct, security policy, issue and
  pull request templates, CI on Apple silicon, and Dependabot.

## 0.0.4 — 2026-10-18

- A pane reopened after a restart runs the command line its zsh ran, as typed (e.g.
  `kimi -r <session>`). Programs that set their title, like Node's `process.title`, overwrite
  their own arguments, which used to reopen as `kimi-code '' ''`.
- IME composition and the candidate window follow the cursor even when the program hides it
  to draw its own, as TUIs like `kimi` do. They used to fall to the screen's bottom-left.
- Every pane in a tab gets an equal share: `1 | 2 | 3` gets thirds however it was split.
  Double-clicking any divider shares the tab equally again.
- Releases are a single `releases/Kil-arm64.dmg`, replaced by each release.

## 0.0.3 — 2026-10-18

- A tab whose panes change shares its space evenly again.
- **Settings ▸ Keyboard** lists every command: click a shortcut and press a chord to rebind
  it; **Reset** restores the default.
- New default keys: `⌘⇧D` splits right, `⌘D` splits down, `⌘⇧C` closes the pane.
- Settings rows truncate instead of overflowing.

## 0.0.2 — 2026-10-18

- Five themes: Night, Paper (light), Fjord, Ember and Dusk. Programs asking for the
  terminal's colors (OSC 10/11/4) get the theme's.
- A default directory for new tabs.
- Double-click a tab to rename it.
- The menu bar shows the keys actually bound; **Kil ▸ Keyboard Shortcuts…** opens
  `keymap.toml`.
- Session server protocol 2, which still talks to 0.0.1's server so running jobs survive the
  upgrade.

## 0.0.1 — 2026-10-18

- First public build: vertical tabs, animated split panes, rebindable keys, jobs that outlive
  the window through the session server, and a restored layout after a restart.
- Signed with a Developer ID and notarized by Apple. MIT license.
