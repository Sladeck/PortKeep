# PortKeep

Start, stop and watch local dev servers of any kind (plain processes, Docker
containers, Compose services) from one place.

PortKeep is a desktop app. There is no web app: its window is the only UI, and the
port it listens on is for the CLI and AI agents.

Done: core and UI (milestone 1), CLI and MCP server for AI agents (milestone 2),
session restore (milestone 3), memory budget (milestone 4), desktop app (milestone 5),
adding the services of your projects and the dev servers already running, and groups,
favourites, batch start and stop and service editing (milestone 6), and updates from
within the app.

## Run

```bash
cargo run -p portkeep-desktop -- --config examples/demo.toml   # demo stack
cargo run -p portkeep-desktop                                  # your config
cargo run -- check                                             # validate config, print start order
```

Config path: `--config`, else `$PORTKEEP_CONFIG`, else `~/.config/portkeep/config.toml`
(`%APPDATA%\portkeep\config.toml` on Windows). A missing file starts with no services:
add them in the app (see [Add services](#add-services)), or write the file by hand.

The demo's Docker service needs the container once:
`docker create --name portkeep-demo-cache -p 18080:80 nginx:stable-alpine`.

## Desktop app

The core and its UI in a native window (Tauri 2), with a tray icon.

```bash
cargo install tauri-cli --version "^2" --locked                # once
cd desktop && cargo tauri build                                # PortKeep.app and a .dmg in the repo's target/release/bundle/
```

The DMG step lays out its Finder window through AppleScript, so macOS asks once
to let your terminal control Finder. With `CI=true` it skips the layout instead.

- Options: `--config PATH` and `--port N`. Opened without them, it uses the default
  config and its port.
- Closing the window keeps PortKeep running in the tray. The tray menu shows how
  many services are running, and has Open PortKeep, Start group, Stop all,
  Launch at login and Quit PortKeep. On macOS the Dock icon also reopens the window.
- Quit, from the tray, the app menu (Cmd+Q), the Dock or at logout, stops every
  process PortKeep started, like Ctrl-C on `portkeep serve`. SIGINT, SIGTERM and
  SIGHUP do the same, and a second signal exits at once.
- Links to services open in your browser; the window shows only PortKeep's UI, which the
  app answers itself: no browser can open it.
- Select folders opens the system's own folder dialog. Settings is in the window and,
  on macOS, in the app menu (Cmd+,).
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

The app is its own crate in a Cargo workspace (`desktop/`), not a feature of
`portkeep`: Tauri needs its own `build.rs`, `tauri.conf.json` and icons, and
`cargo build` and `cargo test` at the root never build Tauri. Test the app with
`cargo test -p portkeep-desktop`.

`portkeep serve` runs the core without the app, for the CLI and AI agents: it has no
window and no UI.

## Updates

The app looks for a newer release shortly after launch and every six hours. When there is
one, a banner says so, with **Update and restart** and **Later** (hidden until the next
launch, or the next release). **Settings**, then **Check for updates**, looks at once and
shows the version you have.

- An update is downloaded and its signature checked while your services keep running. Then
  the app is replaced, stops the processes it started, and opens again. `restore_on_launch`
  decides whether they start again (see [Session restore](#session-restore)).
- If anything fails, the version you have stays, and the banner says why.
- A check is one request to GitHub for `latest.json` of the latest release. It sends
  nothing about you or your services.
- macOS cannot replace an app opened from its disk image or straight from Downloads: move
  it to Applications first.
- Only release builds update themselves. One built from source says so in Settings.

## Releases

A tag builds the macOS app, for Apple silicon and Intel, into a draft release
(`.github/workflows/release.yml`). Publishing the draft is what offers it to installed
apps.

Once, before the first release, make the key pair that signs updates:

```bash
npx @tauri-apps/cli@2.13.1 signer generate -w ~/.tauri/portkeep.key
```

- Put the content of `portkeep.key.pub` in `desktop/tauri.release.conf.json`, as
  `plugins.updater.pubkey`, and commit it.
- Add the content of `portkeep.key` and its password to the repository's Actions secrets, as
  `TAURI_SIGNING_PRIVATE_KEY` and `TAURI_SIGNING_PRIVATE_KEY_PASSWORD`.
- Keep a backup of both. Installed apps accept only updates signed with this key: without
  it, their users have to install the next version by hand.

Then, for each release:

1. Set the version in `desktop/Cargo.toml` and `Cargo.toml`, run `cargo check --workspace`
   to update `Cargo.lock`, and commit.
2. Tag that commit with the version, like `v0.2.0`, and push the tag to GitHub.
3. Try the app in the draft release, then publish it. Not as a pre-release: installed apps
   only see the latest full release.

The app is not signed with an Apple Developer ID or notarized, so macOS warns at the first
opening of a downloaded copy: allow it in System Settings, Privacy & Security.

## CLI

Talks to the running core; same plain-text output as the MCP tools.

```bash
portkeep status [NAME]                 # one line per service: shop-api running :8000 42 MB
portkeep start shop                    # service or group; waits until ready
portkeep stop shop-web
portkeep restart shop-api
portkeep logs shop-api -n 50 --grep error
portkeep restore                       # start what was running before the last quit or crash
portkeep start --all                   # every service, in dependency order
portkeep stop --all                    # everything running
portkeep detect ~/code/shop --write    # add a project's services (see Add services)
portkeep discover                      # projects and running servers you could add
portkeep status --json                 # raw JSON for scripts
```

Exit codes: 0 ok, 1 failed or PortKeep not running, 2 bad usage. A failed start
prints the reason and the service's last log lines.

## AI agents (MCP)

`portkeep mcp` is an MCP server on stdio with five tools: `status`, `start`,
`stop`, `restart`, `logs`. It needs PortKeep running: the app, or `portkeep serve`.

```bash
claude mcp add portkeep -- /path/to/portkeep mcp
```

- Replies are plain text; `start` blocks until ready, so agents never poll.
- `logs` returns 20 lines by default (at most 200, lines cut at 300 characters).
- Only configured services can be controlled; there is no exec tool. Agents
  cannot add, edit or group services, star them, or start or stop several at
  once: the MCP server has no way to ask for that (see [API](#api)).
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
discover_roots = ["~/code"]     # where Auto-discover looks for projects; see Add services
```

Readiness (`ready`): `port`, `http` (any status below 500) and `log` (regex) can be combined; all
must pass. Without `ready`, a service is ready when its `port` answers, or after one
second alive if it has no port. Default timeout 60 s. A service that fails to get
ready is stopped and reported with its last 10 log lines.

Unknown keys are rejected, so typos fail loudly.

The app does not show this file. **Settings**, then **Config**, opens the folder it
is in with the file selected (and makes the file, with an example in comments, if there
is none yet); **Reload config** there loads what you changed. Every service PortKeep adds
has a comment above it with its folder and what runs there:

```toml
# shop/web: Vite, from web/package.json scripts.dev
[services.shop-web]
dir = "~/code/shop/web"
```

## Add services

The app has two buttons, in the empty window and above the list:

- **Select folders** opens the system's folder dialog, where you can select several
  folders at once, and finds the services in them.
- **Auto-discover** looks in the folders where you keep code, and at the dev servers and
  containers running now outside PortKeep.

Both show one list, with a checkbox per service, what it is, its port, folder and
command, and the guesses to check. Those found in folders you selected start ticked, the
others do not. Looking only reads: it runs no project code, and nothing is saved until
you select **Add**. Everything ticked is then added to your config in one change, or
nothing is, and PortKeep reloads.

From a terminal, one project at a time:

```bash
portkeep detect ~/code/shop            # print the proposal as TOML (default: the current folder)
portkeep detect ~/code/shop --write    # add it to the config, then reload a running PortKeep
portkeep detect ~/code/shop --json     # the proposal as JSON
```

### What it finds in a project

It looks in the folder, in each subfolder one level down (hidden folders,
`node_modules`, `vendor`, build output and the like are skipped), and in the
packages of a JavaScript workspace (`apps/*`). A git repository with no project file at
its top (`package.json`, a Compose file and the like) is one project too: it looks the
same way in each project found inside, up to two levels down (`services/api`). At most
400 folders are looked at in one project; a note says when there are more.

| Files | Proposed |
|---|---|
| `compose.yaml`, `compose.yml`, `docker-compose.yaml` or `docker-compose.yml` | a `compose` service for each of its services |
| `package.json` | its `dev` script, else `start`, else `serve`, run with the package manager of the lockfile (pnpm, yarn, bun, npm), else of `packageManager`, else npm |
| `manage.py` | Django's `runserver` |
| `pyproject.toml` | a `dev`, `start` or `serve` task of PDM, Poe, Rye, Hatch or Taskipy, or an entry point with a server-like name |
| a FastAPI or Flask app in the Python files of the folder or its packages | `uvicorn` or `flask run` |
| `Procfile.dev`, else `Procfile` | one service per process type, `release` left out |
| `go.mod`, with an HTTP server in `main.go` or `cmd/*/main.go` | `go run .` or `go run ./cmd/NAME` |
| `Cargo.toml`, with a web framework among its dependencies | `cargo run` |
| `config/application.rb` (Rails) | `bin/rails server` |

Python runs from the project's virtualenv (`.venv`, `venv` and the like), else
through uv, Poetry, PDM or Pipenv when their lockfile is there, else `python3`. The
closest folder that has one of these decides, from the service's own up to the project's.

What it fills in:

- **Port**: from the command (`--port 5180`, `-p`, `PORT=...`, also through
  `npm run` calls), the tool's config file (`vite.config.ts`, `angular.json`, ...),
  `PORT` in `.env` when the app reads it (then also set in `env`: PortKeep reads no
  `.env`), a `PORT || 4000` default in the entry file, the first published port of
  a Compose service (`${VAR:-default}` resolved from `.env`), else the framework's
  default port. A Procfile process that reads `$PORT` gets the one foreman would
  give it (5000, 5100, ...).
- **Readiness**: an `http` check for frameworks that serve HTTP, else the default
  port check. Where the first start compiles, a longer timeout: 120 s (Next.js,
  webpack-based tools, Rails, Go), 600 s for `cargo run`.
- **Needs**: a backend or worker needs the databases and caches of the project's
  Compose file (Postgres, MySQL, Redis and the like); a frontend whose dev proxy
  points to another found service's port needs that service; Compose `depends_on`
  is kept.
- **Names**: the project folder's name for a single service, else `shop-api`,
  `shop-web` after the subfolder or the kind of server; never a name already in the
  config, as a service or a group. Two services or more from one project also get
  a `shop` group, if that name is free; a later save adds its services to that
  group when the group is in the file saved to. In the app's list, projects whose
  folders have the same name take their parent folder's too: `acme-web`, `beta-web`.

Each guess carries a `# check:` comment that says where it came from or what it
assumed. A service already in the config (same folder and the same command or port, or
same Compose file and service) is shown as such and not added again. When a Compose service
builds a folder whose dev server was found too, both are proposed and the Docker
one is left unticked: keep one.

### Saving

- From the app, services go to your main config, with full paths. If your config
  already includes the project's `portkeep.toml`, they are appended to that file instead.
- `portkeep detect --write` adds every service ticked by default. They go to
  `portkeep.toml` in the project folder, and its path is added to `include` in your
  config; if your config already includes that file, they are appended to it.
- What was in the file stays as it is, with its comments and layout.
- A `portkeep.toml` your config does not include, or one that is a link, is never
  written or loaded (its own `include` could pull in any file): the services go to
  your main config, and the proposal says so. To use that file, add it to `include`
  yourself.
- Text from the project cannot add lines to your config: control characters are
  dropped from comments, and a script, module or folder name that would need
  quoting in a command is left out, with a note, as is a Compose service whose
  name is not a plain word (letters, digits, `_`, `.`, `-`, not starting with `-`).
- Reading is bounded: files over 1 MiB are not read, a YAML file that would expand
  past 200,000 nodes or 16 MiB of text through its aliases is left out, and
  `npm run` calls are followed at most 3 deep, each script once.
- A service already configured is never overwritten. The result is checked first:
  if the config would not load with it, nothing is written, and if writing fails
  halfway, the files already written are put back.
- One change to the config at a time, also between PortKeep processes (a lock file
  in the state folder).
- A running PortKeep on that config reloads it; nothing needs a restart.
- Agents cannot add services: that is only in the app and the CLI, and the MCP server
  keeps its five tools.

### Where it looks

Folders you select are looked at as they are: a folder that is a project, or a git
repository, counts as one; in any other, PortKeep looks for projects inside, two levels
down. A folder with nothing to add is listed as such, with the reason where it is known.

Auto-discover, for projects:

- It looks in `[settings] discover_roots`, by default `~/code`, `~/dev`,
  `~/Projects`, `~/src`, `~/Documents` and `~/Developer`, those that exist. A
  relative root is relative to the config file's folder.
- At most two levels down: a root that is a project counts as one, else its
  subfolders that are projects, else theirs. A project is a folder with a
  `package.json`, a Compose file, `manage.py`, `pyproject.toml`, `requirements.txt`,
  `Procfile`, `go.mod`, `Cargo.toml`, `Gemfile` or `portkeep.toml`.
- Hidden folders, links, `node_modules`, `target`, virtualenvs and the like are not
  entered.
- Bounded: the walk stops after 20,000 entries or 3 seconds and says so; at most
  100 projects are read, within 5 seconds, and the rest are listed as not looked
  at (select their folders).

And for what runs outside PortKeep:

- Containers, from `docker ps` with Compose's labels (project, service, files and
  folder): one entry per Compose service, proposed as a `compose` service. The
  labels give what `docker compose ls` would, and the services too, in one call. A
  container outside Compose is proposed as a `docker` service, which PortKeep
  starts and stops but does not create.
- Dev servers: processes listening on TCP (`lsof`) that PortKeep did not start.
  Left out: ports below 1024 or from 49152 up (where systems put temporary ports),
  Docker's port forwarders, ports a container publishes, processes whose folder is
  unknown, `/`, your home folder or a temporary folder, and processes that are
  neither a known runtime (node, python, ruby, java, go and the like) nor in a
  project folder.
- A server that is one of the services found, in its folder and on its port, is that
  service, marked as running now; of several that fit, the one whose folder is closest.
  Processes that share a port in one folder (a server and its workers) are one server.
- Another server in a project folder is proposed with the script, readiness and timeout
  detection finds there for its port; else with the command it was started with, its
  words quoted for the shell, marked as a guess. It is left out, with a note, when the
  process has written a title over its words (as Node's `process.title` does), or when
  the words cannot be read (only the line `ps` prints) and that line has characters a
  shell would read differently.
- Ones already in the config (same Compose file and service, same container, or a
  service in the same folder on the same port) are not offered again.
- Adding does not take them over: they keep running outside PortKeep until you stop
  them; then start them from PortKeep.
- What you tick must still be there, unchanged, when you select Add: otherwise nothing is
  added and you are asked to look again.
- Without `lsof` (macOS and most Linux distributions have it), only containers are
  listed, with a note.

`portkeep discover` prints each project with the `portkeep detect PATH --write`
command that adds it, and what runs outside PortKeep; running ones are added from
the app (their TOML is in `portkeep discover --json`).

## In the app

Besides Start, Stop, Restart and Logs on each service:

- **Groups**: New group, or Edit on a group's card, sets its name and members;
  Delete group removes the group, not its services. A new group goes into your
  main config; a changed or renamed one stays in the file that defines it, which
  may be an included one. No other file is touched, comments and layout are kept,
  and PortKeep reloads at once. Each service shows the groups it is in. Starting a
  group starts its members and what they need; each service keeps its own Start
  and Stop.
- **Favourites**: the star on a row. Favourites sort to the top, and Favourites
  only shows just them. They are kept in PortKeep's state folder
  (`favourites-<hash>.json`, beside the session file), not in your config: a star
  is how you like to see the list on this machine, so starring never rewrites a
  config file you may share or keep in git.
- **Several at once**: tick rows (the box in the header ticks every row shown),
  then Start selected or Stop selected. One request starts them in dependency
  order, with what they need; a failure skips only what needs the failed service,
  and each result shows as for a single start.
- **Start all** starts every service in dependency order; **Stop all** stops
  everything running, like Stop all in the tray. Both ask first when
  more than three services would be affected. The CLI has `portkeep start --all`
  and `portkeep stop --all`.
- With a memory budget, Start selected and Start all count as one start, like a
  restore: they may stop services outside the batch to make room, never one they
  start, and when the batch cannot fit they say so once and start it anyway (the
  next samples then stop the least recently used, as usual).
- **Edit** on a row changes a process service's command, folder, port and
  environment, in the file that defines it, keeping its comments and layout. Only
  the fields you change are sent and rewritten, so an edit made to the file while
  the form is open is kept, and a `# check:` note on one goes with the guess. When the port changes, a `ready` check on the old port follows it. The
  config is checked before anything is written; an error shows in the form. A
  running service keeps running: the change applies at its next start, and the
  form offers Restart now. Docker and Compose services are shown read-only: edit
  their file.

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

- `always`: start them at launch, in dependency order, in the background (the app
  and API are up at once).
- `ask`: the app shows a banner with Restore and Dismiss; `portkeep status` adds a
  line, and `portkeep restore` accepts it.
- `never`: nothing is restored and the saved set is forgotten.

Saved services no longer in the config are skipped (and dropped).

What is saved is what you asked for, not what was observed:

- A start, restart or restore marks the service and everything it needs as wanted,
  whoever asked (app, CLI, MCP). A start that fails still counts.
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

Shown in the app (a Memory column, the total against the budget above the
table, and a hover with when each was last used), in `/api/status`
(`memory_bytes` and `last_used_secs` per service; `memory: { budget_mb,
used_bytes, over, events }`), and in `portkeep status` and the MCP `status` tool
as a short `42 MB` on each running service plus, with a budget, one last line:
`memory: 420 MB of 512 MB budget`.

### Last used

A service counts as used when it is started or restarted (also when already
running), when its logs are read (app, CLI or MCP), and whenever a sample of the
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
added to a stopped process's own log, and shown by the app as a toast (amber,
also for stops no click caused):

```text
stopped demo-api to make room (24 MB, last used 5m ago)            # in the start reply
stopped demo-api to make room for demo-web (24 MB, last used 5m ago)   # log and toast
stopped demo-static: over the memory budget (12 MB, last used 2h ago)  # after a sample
```

The reply to a start, restart or restore lists those lines before its own, so CLI
and MCP callers see what was stopped (the app leaves them to the toast).

### When it cannot be met

If stopping everything allowed would still leave the total over the budget,
nothing is stopped: stopping services that would not get it under the budget
anyway only costs you work. PortKeep says so plainly instead:

- a start still starts, and its reply carries one line:
  `512 MB budget can't be met: about 700 MB expected, 600 MB of it can't be stopped; nothing was stopped`;
- a sample logs and toasts it once, when it becomes true, not every 10 seconds:
  `over the 512 MB budget: 700 MB in use, 600 MB of it can't be stopped; nothing was stopped`;
- while it lasts, the app shows it as a banner and `portkeep status` shows it as
  its memory line. It clears when a sample finds the total within budget.

Raise the budget, or take `keep_alive` off something, to resolve it.

### Session restore

A budget stop is not a stop by you, but the service still leaves the wanted set:
the session restored after a quit or crash is the one that fit in the budget, not
one that would go over it at once and stop things again. Its dependencies stay
wanted (they were started for it, and are stopped by the budget in turn when
idle). A service you start again is wanted again, as usual.

## API

What the CLI and the MCP server use. Loopback only. Requests with a foreign `Host` or `Origin` are refused, and every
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
| POST | `/api/start-all` | every service; blocks until done |
| POST | `/api/stop-all` | everything running |

The rest of what the app does (adding, editing and grouping services, favourites, several
at once, updates) is not in this API: the window asks the app for it directly, inside the
process, so no other program or web page can.

`/api/status` also returns `restore: { offer, restoring }`, `memory: { budget_mb,
used_bytes, over, events }` and `favourites`. Start, stop, restart and restore
results carry `budget: true` on memory budget lines.

Requests from the MCP server (they carry an `X-PortKeep-Agent` header) get 403
from `restore`, `start-all` and `stop-all`: agents keep their five tools.

## Known gaps

- Windows: code paths exist (cmd.exe, CREATE_NEW_PROCESS_GROUP, taskkill /T) but are
  not compiled or tested yet. Children that outlive their parent need a Job Object.
- Desktop app: tested on macOS only. The Windows and Linux bundles are configured
  but untested, and releases do not include them; on Linux the tray needs a desktop with
  tray support.
- Processes left by an earlier PortKeep that was killed with SIGKILL are stopped at the
  next launch, not adopted, so they restart (after a short gap) rather than carry on.
  On Windows they are not tracked yet.
- A detached grandchild whose parent already exited cannot be traced back and survives.
- Uptime of a container started outside PortKeep counts from when PortKeep first saw it.
- Auto-discover finds listening servers through `lsof`, so not on Windows yet, and not
  one on a port below 1024 or from 49152 up. A server added with the command it was
  started with (when detection finds nothing on its port) may name its
  interpreter by full path; it is marked as a guess.
- Edit covers a process service's command, folder, port and environment; other
  keys (`needs`, `ready`, Docker and Compose fields) are edited in the file.
- Memory: what a service used when it last ran is kept in memory only, so after a
  relaunch the first start of each service cannot make room for it in advance (the
  next sample does). Process memory is not measured on Windows yet. A request that
  opens and closes its connection between two 2-second samples is not seen as use.
