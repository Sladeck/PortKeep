# The app

PortKeep is a desktop app: the core and its UI in a native window (Tauri 2), with a tray icon.
There is no web app: its window is the only UI, and the port it listens on is for the
[CLI](cli.md) and [AI agents](ai-agents.md).

## In the window

The list is on the left, and what you open from it on the right.

- **The list** has each service under its group. One in several groups is listed under one
  of them (the first by name, or the one you choose under **Listed under**), and the others
  show it after "also uses". **By status** sorts them into failed, running and stopped
  instead. The search finds services by name, group or port. What needs you is said on the
  row: failed, port in use, not answering, restart to apply, stopped to free memory.
- **A service** shows its state, its settings and its log. One that failed says why, in the
  words of its last error if there are any, else with how it ended; **Try again** starts it.
  A stopped one whose port is taken says which program has it. The log follows what is
  new until you scroll up, and has a filter.
- **Changing it**: command, folder, port, environment, what it needs, its groups and
  whether it is kept running are in view; when it counts as ready, its time limits and
  whether AI agents see it are under **More settings**. Docker and Compose services have
  their container, or their Compose file and service. A change is saved as you make it, in
  the file that defines the service: what you type shortly after you stop, or when you leave
  the field or press Enter, and a field that you empty once you leave it. Escape takes back
  what you typed in a field. Only what you change is written, so an edit made to the file
  meanwhile is kept, and so are its comments and layout. A setting that you clear is taken
  out; if you wrote a comment about it, its line stays as a comment that begins with
  `# was:`, and is used again when you set it. A comment on one entry of a list goes with
  that entry, and a `# check:` note on a value goes with the guess. When the port
  changes, a `ready` check on the old port follows it. The config is checked first: what
  cannot work is not saved, and a bar says why. A running service keeps running: the bar
  offers **Restart** to use the change, and **Undo** to take it back.
- **Name**: select it to rename a service or a group. A service gets its new name in every
  group and `needs` too, and one that runs keeps running.
- **Removing** a service (the bin) stops it if it runs and takes it out of the config, its
  groups and the `needs` of others. Its files, or its container, stay. Deleting a group
  keeps its services. Neither asks first: **Undo** puts it back as it was, for a few seconds.
- **Groups**: **New group** is at the end of the list, and in the page of several selected
  services. A group's page says what starting it runs, what stopping it ends and what that
  keeps, and has a checkbox per service. A new group goes into your main config; a changed
  one stays in the file that defines it, which may be an included one. One left without
  services is deleted.
- **Pinned**: the star on a service lists it at the top. Stars, and what you choose under
  **Listed under**, are kept in PortKeep's state folder (`favourites-<hash>.json` and
  `listed-<hash>.json`, beside the session file), not in your config: they are how you like
  to see the list on this machine, so they never rewrite a config file you may share or keep
  in git.
- **Several at once**: point at a row and its dot becomes a checkbox. With some ticked,
  start or stop them, or make a group of them. One request starts them in dependency order,
  with what they need; a failure skips only what needs the failed service.
- **Start all** starts every service in dependency order; **Stop all** stops everything
  running, like Stop all in the tray. Both ask first when more than three services would be
  affected. While you search, they are for what is found.
- With a memory budget, several services started together count as one start, like a
  restore: they may stop services outside the batch to make room, never one they
  start, and when the batch cannot fit they say so once and start it anyway (the
  next samples then stop the least recently used, as usual).
- **By keyboard**: Cmd+F (Ctrl+F) goes to the search, where Enter opens the first service
  found. The arrow keys move through the list, Enter opens a row, and Enter again goes into
  it. Escape goes one step back.

## Window, tray and launch

- Options: `--config PATH` and `--port N`. Opened without them, it uses the default
  config and its port.
- The window has two sizes: full, with the list and what is open side by side, and
  compact, which shows one of them at a time. The button at the end of the search field's
  line switches; the app opens in the size you left it in. A window made narrow by hand
  works like the compact one.
- Light or dark follows the system, unless you choose one in Settings.
- Closing the window keeps PortKeep running in the tray. The tray menu shows how
  many services are running, and has Open PortKeep, Start group, Stop all,
  Launch at login and Quit PortKeep. On macOS the Dock icon also reopens the window.
- Quit, from the tray, the app menu (Cmd+Q), the Dock or at logout, stops every
  process PortKeep started, like Ctrl-C on `portkeep serve`. SIGINT, SIGTERM and
  SIGHUP do the same, and a second signal exits at once.
- Links to services open in your browser; the window shows only PortKeep's UI, which the
  app answers itself: no browser can open it.
- **Choose a folder** opens the system's own folder dialog. Settings is in the window and,
  on macOS, in the app menu (Cmd+,).
- Launch at login is off by default. Turned on, in the tray menu or in Settings, it adds a
  LaunchAgent (`~/Library/LaunchAgents/PortKeep.plist`) that starts the app in the tray,
  without its window, from where the app is and with the config file in use at that moment
  (and `--port`, if one was given). After moving the app or to use another config, turn it
  off and on again.
- One app at a time: launching it again brings the running app's window forward
  (at login it stays in the tray), and that launch's config and port are not
  used. The app and `portkeep serve` cannot share a config or a port; whichever
  starts second says so (the app in a dialog) and exits.
- Opened from Finder, the Dock or at login, the app takes PATH, and
  `PORTKEEP_CONFIG` if you export it, from your login shell (`$SHELL -ilc`), so
  services find the same tools as in a terminal and the app uses the same config.
  Started from a terminal, it keeps the terminal's environment.
- The app binary is also the CLI and MCP server: any command but `serve` runs as
  `portkeep` would, for example
  `claude mcp add --scope user portkeep -- /Applications/PortKeep.app/Contents/MacOS/portkeep-desktop mcp`.
  On Windows the app has no console, so use `portkeep.exe` for the CLI there.

## Updates

The app looks for a newer release shortly after launch and every six hours. When there is
one, a banner above the list says so, with **Update** and **Later** (hidden until the next
launch, or the next release). **Settings** shows the version you have, and **Check for
updates** there looks at once.

- An update is downloaded and its signature checked while your services keep running, and
  the banner shows how far it is. Then the app is replaced, stops the processes it
  started, and opens again. `restore_on_launch` decides whether they start again (see
  [Session restore](session-restore.md)).
- If anything fails, the version you have stays, and the banner says why.
- A check asks `portkeep.gmmoulin.com` for `latest.json` of the latest release, and GitHub
  if that address does not answer. It sends nothing about you or your services.
- macOS cannot replace an app opened from its disk image or straight from Downloads: move
  it to Applications first.
- Only release builds update themselves. One built from source says so in Settings.
