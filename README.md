# PortKeep

Start, stop and watch local dev servers of any kind (plain processes, Docker
containers, Compose services) from one place.

PortKeep is a desktop app. There is no web app: its window is the only UI, and the
port it listens on is for the CLI and AI agents.

Done: core and UI (milestone 1), CLI and MCP server for AI agents (milestone 2),
session restore (milestone 3), memory budget (milestone 4), desktop app (milestone 5),
adding the services of your projects and the dev servers already running, and groups,
favourites, batch start and stop and service editing (milestone 6), updates from within
the app, and a window that shows the list and what you open from it side by side, with
everything edited in place.

## Download

**[Download the latest version](https://github.com/Sladeck/PortKeep/releases/latest)**:

- **Mac** (macOS 11 or later): open `PortKeep-Apple-silicon.dmg` (M1 or later) or
  `PortKeep-Intel.dmg` and move PortKeep to Applications. The app is not notarized by Apple, so macOS warns the first time you open
  it: allow it in System Settings, Privacy & Security.
- **Windows** (10 or later, x64): run `PortKeep-setup.exe`. It is not signed either: in the
  warning, select More info, then Run anyway.
- **Linux** (x86-64, Ubuntu 22.04 or as recent): `chmod +x PortKeep.AppImage` and open it.

The Windows and Linux versions are new and not tested yet (see [Known gaps](#known-gaps)). After
that, PortKeep offers new versions itself (see [Updates](#updates)).

## Run from source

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
  `claude mcp add portkeep -- /Applications/PortKeep.app/Contents/MacOS/portkeep-desktop mcp`.
  On Windows the app has no console, so use `portkeep.exe` for the CLI there.

The app is its own crate in a Cargo workspace (`desktop/`), not a feature of
`portkeep`: Tauri needs its own `build.rs`, `tauri.conf.json` and icons, and
`cargo build` and `cargo test` at the root never build Tauri. Test the app with
`cargo test -p portkeep-desktop`.

`portkeep serve` runs the core without the app, for the CLI and AI agents: it has no
window and no UI.

The window's fonts, Familjen Grotesk and JetBrains Mono, are in `ui/fonts/` with their
licence, the SIL Open Font License; the app carries both files.

## Updates

The app looks for a newer release shortly after launch and every six hours. When there is
one, a banner above the list says so, with **Update** and **Later** (hidden until the next
launch, or the next release). **Settings** shows the version you have, and **Check for
updates** there looks at once.

- An update is downloaded and its signature checked while your services keep running, and
  the banner shows how far it is. Then the app is replaced, stops the processes it
  started, and opens again. `restore_on_launch` decides whether they start again (see
  [Session restore](#session-restore)).
- If anything fails, the version you have stays, and the banner says why.
- A check asks `portkeep.gmmoulin.com` for `latest.json` of the latest release, and GitHub
  if that address does not answer. It sends nothing about you or your services.
- macOS cannot replace an app opened from its disk image or straight from Downloads: move
  it to Applications first.
- Only release builds update themselves. One built from source says so in Settings.

## Releases

A tag builds the app for macOS (one for Apple silicon, one for Intel), Windows and Linux into a draft
release (`.github/workflows/release.yml`). Publishing the draft is what offers it to
installed apps. They update from the files named `PortKeep-update` and `.app.tar.gz`, so that the
website can count the downloads of the others.

To try the builds without a tag or a signing key, run the workflow by hand: Actions,
Release, Run workflow. The apps are on the run's page; nothing is released.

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
3. Try the apps in the draft release, then publish it. Not as a pre-release: installed apps
   only see the latest full release.

The app is not signed with an Apple Developer ID or notarized, so macOS warns at the first
opening of a downloaded copy: allow it in System Settings, Privacy & Security.

## CLI

Talks to the running core; same plain-text output as the MCP tools.

```bash
portkeep status [NAME]                 # one line per service: shop-api running :8000 42 MB
portkeep start shop                    # service or group; waits until ready
portkeep stop shop                     # a group; keeps what another running group uses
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
  cannot add, change, remove or group services, change settings, or start or stop
  several at once: the MCP server has no way to ask for that (see [API](#api)).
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
discover_roots = ["~/code"]     # where Add looks for projects; see Add services
appearance = "system"           # colours of the app: system (default) | light | dark
```

Readiness (`ready`): `port`, `http` (any status below 500) and `log` (regex) can be combined; all
must pass. Without `ready`, a service is ready when its `port` answers, or after one
second alive if it has no port. Default timeout 60 s. A service that fails to get
ready is stopped and reported with its last 10 log lines.

Unknown keys are rejected, so typos fail loudly. The names of services and groups have
letters, digits, `-`, `_` and `.`, and start with a letter or digit.

Everything here but `include` and `type` can be changed in the app (see
[In the app](#in-the-app)), which writes it to this file and keeps your comments and
layout. To edit the file yourself, go to **Settings**: **Show file** opens the folder it is
in with the file selected (and makes the file, with an example in comments, if there is
none yet), and **Reload** loads what you changed. A new `api_port` set in the app is open at
once, and the old one closes when PortKeep quits; one set in the file counts from the next
launch.

Every service that PortKeep finds for you has a comment above it with its folder and what
runs there:

```toml
# shop/web: Vite, from web/package.json scripts.dev
[services.shop-web]
dir = "~/code/shop/web"
```

## Add services

There are three ways. An empty window starts with them; later they are behind **Add**:

- **Find services** looks in the folders where you keep code, and at the dev servers and
  containers running now outside PortKeep. **Add** does this at once.
- **Choose a folder** opens the system's folder dialog, where you can select several
  folders at once, and looks only in those.
- **Write one yourself** opens an empty form: a name and a command are enough.

What is found is one list by project, with a checkbox per service, what it is, its command
and port, what to do before you start it and the guesses to check. Those found in folders
you chose start ticked, the others do not. Looking only reads: it runs no project code, and
nothing is saved until you select **Add services**. Everything ticked is then added to your
config in one change, or nothing is, and PortKeep reloads. **Undo**, at the bottom of the
list for a few seconds, takes it back.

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
  a `shop` group, if that name is free (in the app, unless you untick **Make it a
  group**); a later save adds its services to that group when the group is in the file
  saved to. In the app's list, projects whose folders have the same name take their
  parent folder's too: `acme-web`, `beta-web`.

Each guess carries a `# check:` comment that says where it came from or what it
assumed. So does what has to be done before the first start, such as making a `.env` from
`.env.example`, setting `RAILS_MASTER_KEY` or building what serves a production build: the
app shows these in amber. A service already in the config (same folder and the same command
or port, or same Compose file and service) is not added again: `portkeep detect` shows it as
configured, and the app leaves it out. When a Compose service builds a folder whose dev
server was found too, both are proposed and the Docker one is left unticked: keep one.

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

Folders you choose are looked at as they are: a folder that is a project, or a git
repository, counts as one; in any other, PortKeep looks for projects inside, two levels
down. A folder with nothing to add is listed as such, with the reason where it is known.

Otherwise, for projects:

- It looks in `[settings] discover_roots` (**Project folders** in Settings), by default
  `~/code`, `~/dev`, `~/Projects`, `~/src`, `~/Documents` and `~/Developer`, those that
  exist. A relative root is relative to the config file's folder.
- At most two levels down: a root that is a project counts as one, else its
  subfolders that are projects, else theirs. A project is a folder with a
  `package.json`, a Compose file, `manage.py`, `pyproject.toml`, `requirements.txt`,
  `Procfile`, `go.mod`, `Cargo.toml`, `Gemfile` or `portkeep.toml`.
- Hidden folders, links, `node_modules`, `target`, virtualenvs and the like are not
  entered.
- Bounded: the walk stops after 20,000 entries or 3 seconds and says so; at most
  100 projects are read, within 5 seconds, and the rest are listed as not looked
  at (choose their folders).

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
- What you tick must still be there, unchanged, when you add it: otherwise nothing is
  added and you are asked to look again.
- Without `lsof` (macOS and most Linux distributions have it), only containers are
  listed, with a note.

`portkeep discover` prints each project with the `portkeep detect PATH --write`
command that adds it, and what runs outside PortKeep; running ones are added from
the app (their TOML is in `portkeep discover --json`).

## In the app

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

## Behaviour

- Starting a service or group starts its `needs` first, each waiting until ready.
- Stopping a group goes in reverse order, and keeps the members that another group with
  something else running uses: `kept shop-db: blog uses it`. Stopping one service stops
  only that one and says which running services still need it.
- Processes run in their own process group; stop sends SIGTERM to the whole tree,
  then SIGKILL after `stop_timeout`. Children that left the group (setsid, detached
  spawns) are found through the parent and stopped too. Leftover group members of a
  crashed process are cleaned up.
- A stop sent while a service is still starting, or waits for what it needs, cancels its
  start, and that of what waits for it. A restart does not: what waits goes on after it.
- For Docker and Compose services, a port counts as answering only when a server
  behind Docker's port proxy holds the connection open, and an image HEALTHCHECK
  must report healthy before the service is ready.
- Starting a process whose port is already taken fails at once and says which service or
  program has it.
- Quitting PortKeep (Ctrl-C, SIGTERM, closing its terminal, or Quit in the desktop
  app) stops every process it started; a second Ctrl-C quits at once. Docker containers are left running and are
  picked up again on the next launch.
- Docker is driven through the `docker` CLI; "Docker is not running" is reported, not crashed on.

## Session restore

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

## Memory budget

With `[settings] memory_budget_mb` (**Memory limit** in Settings, in GB), PortKeep keeps the
dev servers it runs within that much memory: when they use more, it stops the least
recently used ones until the total fits. Without the setting, memory is still measured and
shown, and nothing is ever stopped for it. MB here means MiB (1 MB = 1024 × 1024 bytes).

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

Shown in the app (the total against the limit below the list, and each running
service's on its page), in `/api/status` (`memory_bytes` and `last_used_secs` per service,
and `memory`), and in `portkeep status` and the MCP `status` tool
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

Every budget stop is one line, written to PortKeep's output (`memory budget: …`) and
added to a stopped process's own log:

```text
stopped demo-api to make room (24 MB, last used 5m ago)                # in the start reply
stopped demo-api to make room for demo-web (24 MB, last used 5m ago)   # in the output
stopped demo-static: over the memory budget (12 MB, last used 2h ago)  # after a sample
```

The reply to a start, restart or restore lists those lines before its own, so CLI
and MCP callers see what was stopped. The app says it below the list, whoever or whatever
caused the stop ("Stopped demo-api to free 24 MB"), until you select **OK**, and marks the
service as stopped to free memory until it starts again.

### When it cannot be met

If stopping everything allowed would still leave the total over the budget,
nothing is stopped: stopping services that would not get it under the budget
anyway only costs you work. PortKeep says so plainly instead:

- a start still starts, and its reply carries one line:
  `512 MB budget can't be met: about 700 MB expected, 600 MB of it can't be stopped; nothing was stopped`;
- a sample logs it once, when it becomes true, not every 10 seconds:
  `over the 512 MB budget: 700 MB in use, 600 MB of it can't be stopped; nothing was stopped`;
- while it lasts, the app says how much over the limit it is below the list, with a button
  to stop the largest service that nothing running needs, and `portkeep status` shows it as
  its memory line. It clears when a sample finds the total within budget.

Raise the budget (**Change limit**), stop something, or take `keep_alive` off something, to
resolve it.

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
| POST | `/api/stop/{name}` | service or group; a group keeps what another running one uses |
| POST | `/api/restart/{name}` | |
| GET | `/api/logs/{name}?lines=200&grep=error` | grep is a case-insensitive regex |
| POST | `/api/reload` | re-read config |
| POST | `/api/restore` | start the saved services not running yet; blocks until done |
| POST | `/api/start-all` | every service; blocks until done |
| POST | `/api/stop-all` | everything running |

The rest of what the app does (adding, changing, removing and grouping services, settings,
several at once, updates) is not in this API: the window asks the app for it directly,
inside the process, so no other program or web page can.

`/api/status` also returns `restore: { offer, restoring }`, `memory: { budget_mb,
used_bytes, over, freed, freed_bytes, events }`, `favourites`, and on each service, among
others, `error` and `cause` (why it failed: how it ended, and the last error in its output),
`held_by` (who has the port of one that does not run), `quiet` (it runs, but its port has
stopped answering), `changed` (its settings have changed since it last started, so the next
start uses others) and `freed` (it was stopped to free memory). Start, stop, restart and
restore results carry `budget: true` on memory budget lines, and `kept_for` on a service that
its group's stop kept.

Requests from the MCP server (they carry an `X-PortKeep-Agent` header) get 403
from `restore`, `start-all` and `stop-all`: agents keep their five tools.

## Known gaps

- Windows: code paths exist (cmd.exe, CREATE_NEW_PROCESS_GROUP, taskkill /T) but are
  not tested yet. Children that outlive their parent need a Job Object.
- Desktop app: tested on macOS only. Releases include Windows and Linux, but
  those are untested; on Linux the tray needs a desktop with tray support.
- Processes left by an earlier PortKeep that was killed with SIGKILL are stopped at the
  next launch, not adopted, so they restart (after a short gap) rather than carry on.
  On Windows they are not tracked yet.
- A detached grandchild whose parent already exited cannot be traced back and survives.
- Uptime of a container started outside PortKeep counts from when PortKeep first saw it.
- **Add** finds listening servers through `lsof`, so not on Windows yet, and not
  one on a port below 1024 or from 49152 up. A server added with the command it was
  started with (when detection finds nothing on its port) may name its
  interpreter by full path; it is marked as a guess.
- The app shows one `ready` check, and writes one: a service with several (say `http` and
  `log`) keeps them until you change **Ready when** there. `include`, and turning a process
  into a Docker or Compose service, are for the file.
- Memory: what a service used when it last ran is kept in memory only, so after a
  relaunch the first start of each service cannot make room for it in advance (the
  next sample does). Process memory is not measured on Windows yet. A request that
  opens and closes its connection between two 2-second samples is not seen as use.
