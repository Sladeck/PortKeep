# Session restore

After a quit, reboot or crash, PortKeep can bring back the services that were
running. `restore_on_launch` (**Last session** in Settings) decides how:

- `always`: start them at launch, in dependency order, in the background (the app
  and API are up at once).
- `ask`: the app shows a banner with **Restore** and **Dismiss**; `portkeep status` adds a
  line, and `portkeep restore` accepts it.
- `never`: nothing is restored and the saved set is forgotten.

Saved services no longer in the config are skipped (and dropped).

What is saved is what you asked for, not what was observed:

- A start, restart or restore marks the service and everything it needs as wanted,
  whoever asked (app, CLI, MCP). A start that fails still counts.
- A stop marks it (or the members of a group that it stopped) as no longer wanted; so does
  a stop of a failed service. A service that crashes or exits on its own stays wanted.
- Quitting PortKeep stops the processes but keeps the set: that is what gets restored.
- A container stopped outside PortKeep (`docker stop`) stays wanted.

Details:

- The state lives in `$XDG_STATE_HOME/portkeep/` or `~/.local/state/portkeep/`
  (`%LOCALAPPDATA%\portkeep\` on Windows), one `session-<hash>.json` per config file,
  so the demo config and your own never mix. It is rewritten atomically
  (temporary file, fsync, rename) on every change. An unreadable file is ignored
  with a note.
- Only one PortKeep can use a config at a time: a second one, even on another
  `--port`, refuses to start.
- The file also lists the processes PortKeep spawned, with their start time. If
  PortKeep was killed (SIGKILL, crash), the next launch stops those that are still
  alive, whatever `restore_on_launch` says, so they no longer hold their ports; a
  restore then starts them fresh, with logs. A pid whose start time does not match
  belongs to someone else and is left alone.
- Restore starts services one by one in dependency order. A failure skips only the
  services that need the failed one; the others still start.
  A service you stop while a restore is still running is not started by it.
- With `ask`, the offer lists only saved services that are not running. Starting or
  stopping one of them answers it for that service. Dismiss forgets the ones that
  are not running. An unanswered offer is offered again on the next launch.
- Agents (MCP) are not offered a restore and cannot call it; the five tools are
  unchanged.
