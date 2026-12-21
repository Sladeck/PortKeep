# PortKeep

Start, stop and watch local dev servers of any kind (plain processes, Docker
containers, Compose services) from one place.

Done: core daemon + local web UI (milestone 1), CLI and MCP server for AI
agents (milestone 2), session restore (milestone 3), memory budget (milestone 4),
desktop app (milestone 5).

## Run

```bash
cargo run -- --config examples/demo.toml     # demo stack, UI on http://127.0.0.1:17717
cargo run                                    # your config, UI on http://127.0.0.1:7717
cargo run -- check                           # validate config, print start order
```

Config path: `--config`, else `$PORTKEEP_CONFIG`, else `~/.config/portkeep/config.toml`
(`%APPDATA%\portkeep\config.toml` on Windows). A missing file starts with no services.

The demo's Docker service needs the container once:
`docker create --name portkeep-demo-cache -p 18080:80 nginx:stable-alpine`.

## Desktop app

The same core and web UI in a native window (Tauri 2), with a tray icon.

```bash
cargo run -p portkeep-desktop -- --config examples/demo.toml   # run it from source

cargo install tauri-cli --version "^2" --locked                # once
cd desktop && cargo tauri build                                # PortKeep.app and a .dmg in the repo's target/release/bundle/
```

The DMG step lays out its Finder window through AppleScript, so macOS asks once
to let your terminal control Finder. With `CI=true` it skips the layout instead.

- Takes the same options as `portkeep serve` (`--config`, `--port`). Opened
  without them, it uses the default config.
- Closing the window keeps PortKeep running in the tray. The tray menu shows how
  many services are running, and has Open PortKeep, Start group, Stop all,
  Launch at login and Quit PortKeep. On macOS the Dock icon also reopens the window.
- Quit, from the tray, the app menu (Cmd+Q), the Dock or at logout, stops every
  process PortKeep started, like Ctrl-C on `portkeep serve`. SIGINT, SIGTERM and
  SIGHUP do the same, and a second signal exits at once.
- Links to services open in your browser; the window shows only PortKeep's UI.
- Launch at login is off by default. Turned on, it adds a LaunchAgent
  (`~/Library/LaunchAgents/PortKeep.plist`) that starts the app in the tray,
  without its window, from where the app is and with the config file in use at
  that moment (and `--port`, if one was given). After moving the app or to use
  another config, turn it off and on again.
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
  `claude mcp add portkeep -- /Applications/PortKeep.app/Contents/MacOS/portkeep-desktop mcp`.
  On Windows the app has no console, so use `portkeep.exe` for the CLI there.
- The builds are not signed or notarized. Distributing the app needs an Apple
  Developer ID certificate (`APPLE_SIGNING_IDENTITY`) and notarization credentials
  for `cargo tauri build`; none are set up yet.

The app is its own crate in a Cargo workspace (`desktop/`), not a feature of
`portkeep`: Tauri needs its own `build.rs`, `tauri.conf.json` and icons, and
`cargo build` and `cargo test` at the root never build Tauri. Test the app with
`cargo test -p portkeep-desktop`.

## CLI

Talks to the running core; same plain-text output as the MCP tools.

```bash
portkeep status [NAME]                 # one line per service: shop-api running :8000 42 MB
portkeep start shop                    # service or group; waits until ready
portkeep stop shop-web
portkeep restart shop-api
portkeep logs shop-api -n 50 --grep error
portkeep restore                       # start what was running before the last quit or crash
portkeep status --json                 # raw JSON for scripts
```

Exit codes: 0 ok, 1 failed or PortKeep not running, 2 bad usage. A failed start
prints the reason and the service's last log lines.

## AI agents (MCP)

`portkeep mcp` is an MCP server on stdio with five tools: `status`, `start`,
`stop`, `restart`, `logs`. It needs the core running (`portkeep serve` or the
desktop app).

```bash
claude mcp add portkeep -- /path/to/portkeep mcp
```

- Replies are plain text; `start` blocks until ready, so agents never poll.
- `logs` returns 20 lines by default (at most 200, lines cut at 300 characters).
- Only configured services can be controlled; there is no exec tool.
- Services with `ai = false` are invisible to agents. Starting a visible service
  still starts the hidden services it needs, without naming them. This keeps a
  service out of an agent's way; it is not a security boundary (an agent with a
  shell can use the CLI, which shows everything).
- Speaks MCP 2026-07-28 (per-request version, `server/discover`) and the older
  `initialize` handshake (2025-11-25, 2025-06-18, 2025-03-26, 2024-11-05).

## Config

```toml
include = ["~/code/shop/portkeep.toml"]   # per-project files; paths in them are relative to that file

[services.shop-db]
type = "docker"                 # process (default) | docker | compose
container = "shop-postgres"
port = 5432
keep_alive = true

[services.shop-api]
dir = "~/code/shop/api"
cmd = ".venv/bin/python manage.py runserver 8000"
env = { DJANGO_DEBUG = "1" }
port = 8000
needs = ["shop-db"]
ready = { http = "http://localhost:8000/health", timeout = 60 }
stop_timeout = 5                # seconds between SIGTERM and SIGKILL
ai = false                      # hide from AI agents (MCP)

[services.shop-mail]
type = "compose"
file = "~/code/shop/compose.yaml"
service = "mailpit"

[groups]
shop = ["shop-db", "shop-api"]

[settings]
api_port = 7717
restore_on_launch = "ask"       # always | ask (default) | never
memory_budget_mb = 4096         # optional; see Memory budget
```

Readiness (`ready`): `port`, `http` (any status below 500) and `log` (regex) can be combined; all
must pass. Without `ready`, a service is ready when its `port` answers, or after one
second alive if it has no port. Default timeout 60 s. A service that fails to get
ready is stopped and reported with its last 10 log lines.

Unknown keys are rejected, so typos fail loudly.

## Behaviour

- Starting a service or group starts its `needs` first, each waiting until ready.
- Stopping a group goes in reverse order. Stopping one service stops only that one
  and says which running services still need it.
- Processes run in their own process group; stop sends SIGTERM to the whole tree,
  then SIGKILL after `stop_timeout`. Children that left the group (setsid, detached
  spawns) are found through the parent and stopped too. Leftover group members of a
  crashed process are cleaned up.
- A stop sent while a service is still starting cancels the start.
- For Docker and Compose services, a port counts as answering only when a server
  behind Docker's port proxy holds the connection open, and an image HEALTHCHECK
  must report healthy before the service is ready.
- Starting a process whose port is already taken fails at once.
- Quitting PortKeep (Ctrl-C, SIGTERM, closing its terminal, or Quit in the desktop
  app) stops every process it started; a second Ctrl-C quits at once. Docker containers are left running and are
  picked up again on the next launch.
- Docker is driven through the `docker` CLI; "Docker is not running" is reported, not crashed on.

## Session restore

After a quit, reboot or crash, PortKeep can bring back the services that were
running. `restore_on_launch` decides how:

- `always`: start them at launch, in dependency order, in the background (the UI
  and API are up at once).
- `ask`: the web UI shows a banner with Restore and Dismiss; `portkeep status` adds a
  line, and `portkeep restore` accepts it.
- `never`: nothing is restored and the saved set is forgotten.

Saved services no longer in the config are skipped (and dropped).

What is saved is what you asked for, not what was observed:

- A start, restart or restore marks the service and everything it needs as wanted,
  whoever asked (UI, CLI, MCP). A start that fails still counts.
- A stop marks it (or the group's members) as no longer wanted; so does Clear on a
  failed service. A service that crashes or exits on its own stays wanted.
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

## Memory budget

With `[settings] memory_budget_mb`, PortKeep keeps the dev servers it runs within
that much memory: when they use more, it stops the least recently used ones until
the total fits. Without the setting, memory is still measured and shown, and
nothing is ever stopped for it. MB here means MiB (1 MB = 1024 × 1024 bytes).

### Measuring

- A process: the resident memory (RSS) of its whole tree, meaning its process group
  plus descendants that left the group, the same set a stop reaches. One
  `ps -A -o pid=,ppid=,pgid=,rss=` covers all services. Shared pages are counted once
  per process, so a tree of many workers reads higher than it really costs.
- Docker: the container's usage from `docker stats --no-stream --no-trunc`, the same
  figure Docker Desktop shows (on Linux, page cache excluded).
- Compose: the sum of its running containers (several when scaled), found through
  `docker compose ps`.
- Sampled every 10 seconds in the background, never on a status request:
  `docker stats` alone takes about two seconds. Docker is only asked when a docker or
  compose service is running. Off Unix, processes are not measured yet.
- Only services PortKeep sees as running, starting or stopping count; containers
  of yours outside the config never do.

Shown in the web UI (a Memory column, the total against the budget above the
table, and a hover with when each was last used), in `/api/status`
(`memory_bytes` and `last_used_secs` per service; `memory: { budget_mb,
used_bytes, over, events }`), and in `portkeep status` and the MCP `status` tool
as a short `42 MB` on each running service plus, with a budget, one last line:
`memory: 420 MB of 512 MB budget`.

### Last used

A service counts as used when it is started or restarted (also when already
running), when its logs are read (web UI, CLI or MCP), and whenever a sample of the
TCP table (every 2 seconds, `netstat` on macOS, `/proc/net/tcp` on Linux) shows an
established connection to its port: a browser tab with a dev server's live-reload
socket open keeps it in use, and so does another service talking to it. PortKeep's
own port probes are closed before that sample is taken, so they never count. A
service not used since PortKeep started (a container that was already running)
counts as the least recently used. Status requests do not count.

### When it acts

1. **Before a start** (or restart, or each service a restore brings back): if what
   runs now, plus what the services about to start used when they last ran, is
   over the budget, it stops services until that fits, then starts. A service that
   has never run in this PortKeep is expected to need nothing, so its first start
   only makes room if the total is already over the budget; the next sample
   catches up. A restore counts as one start: making room for a later service
   never stops one the same restore brought back.
2. **After each sample**: if what runs is over the budget, it stops services
   until it fits. The first check waits until the connection table has been read
   once, so a container that was already busy when PortKeep started is not taken
   for unused.

Order: least recently used first; among equals the one using more memory, then
by name. It stops only as many as needed.

Never stopped by the budget:

- a service with `keep_alive = true`;
- anything a running or starting service needs, directly or not, as long as that
  service keeps running (once a dependent is stopped by the same plan, what it
  needed may go next, dependents always first);
- the service being started and everything it needs, and the services of any
  other start still in progress;
- on a sample, the most recently used service (several if used at the same
  moment, such as two with open connections), so the one you just started or are
  using is not the one stopped;
- a service that is starting, stopping or failed, or that has no measurement at
  all (one restarted since its last sample counts with that sample);
- a service whose budget stop failed, until its state changes, so a stop that
  keeps failing is reported once instead of every 10 seconds;
- anything once PortKeep is shutting down.

A plan is checked again before each stop: a service that a start claimed, or
that stopped, since the plan was made is skipped.

Hidden services (`ai = false`) are treated like any other: the budget is your
policy, whoever started the service that needed room. An agent's reply names only
what it can see and says `stopped 1 other service to make room` for the rest. The
memory total and the "can't be met" figures an agent sees include hidden services
(never their names); like the rest of `ai = false`, this is not a security boundary.

### What it says

Every budget stop is one line, written to PortKeep's output (`memory budget: …`),
added to a stopped process's own log, and shown by the web UI as a toast (amber,
also for stops no click caused):

```text
stopped demo-api to make room (24 MB, last used 5m ago)            # in the start reply
stopped demo-api to make room for demo-web (24 MB, last used 5m ago)   # log and toast
stopped demo-static: over the memory budget (12 MB, last used 2h ago)  # after a sample
```

The reply to a start, restart or restore lists those lines before its own, so CLI
and MCP callers see what was stopped (the web UI leaves them to the toast).

### When it cannot be met

If stopping everything allowed would still leave the total over the budget,
nothing is stopped: stopping services that would not get it under the budget
anyway only costs you work. PortKeep says so plainly instead:

- a start still starts, and its reply carries one line:
  `512 MB budget can't be met: about 700 MB expected, 600 MB of it can't be stopped; nothing was stopped`;
- a sample logs and toasts it once, when it becomes true, not every 10 seconds:
  `over the 512 MB budget: 700 MB in use, 600 MB of it can't be stopped; nothing was stopped`;
- while it lasts, the web UI shows it as a banner and `portkeep status` shows it as
  its memory line. It clears when a sample finds the total within budget.

Raise the budget, or take `keep_alive` off something, to resolve it.

### Session restore

A budget stop is not a stop by you, but the service still leaves the wanted set:
the session restored after a quit or crash is the one that fit in the budget, not
one that would go over it at once and stop things again. Its dependencies stay
wanted (they were started for it, and are stopped by the budget in turn when
idle). A service you start again is wanted again, as usual.

## API

Loopback only. Requests with a foreign `Host` or `Origin` are refused, and every
POST needs an `X-PortKeep: 1` header.

| Method | Path | |
|---|---|---|
| GET | `/api/status` | all services and groups |
| POST | `/api/start/{name}` | service or group; blocks until ready |
| POST | `/api/stop/{name}` | |
| POST | `/api/restart/{name}` | |
| GET | `/api/logs/{name}?lines=200&grep=error` | grep is a case-insensitive regex |
| POST | `/api/reload` | re-read config |
| POST | `/api/restore` | start the saved services not running yet; blocks until done |
| POST | `/api/restore/dismiss` | drop the restore offer |

`/api/status` also returns `restore: { offer, restoring }` and `memory: { budget_mb,
used_bytes, over, events }`. Start, stop, restart and restore results carry
`budget: true` on memory budget lines.

## Known gaps

- Windows: code paths exist (cmd.exe, CREATE_NEW_PROCESS_GROUP, taskkill /T) but are
  not compiled or tested yet. Children that outlive their parent need a Job Object.
- Desktop app: tested on macOS only. The Windows and Linux bundles are configured
  but untested; on Linux the tray needs a desktop with tray support.
- Processes left by an earlier PortKeep that was killed with SIGKILL are stopped at the
  next launch, not adopted, so they restart (after a short gap) rather than carry on.
  On Windows they are not tracked yet.
- A detached grandchild whose parent already exited cannot be traced back and survives.
- Uptime of a container started outside PortKeep counts from when PortKeep first saw it.
- Memory: what a service used when it last ran is kept in memory only, so after a
  relaunch the first start of each service cannot make room for it in advance (the
  next sample does). Process memory is not measured on Windows yet. A request that
  opens and closes its connection between two 2-second samples is not seen as use.
