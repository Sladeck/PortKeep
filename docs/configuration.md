# Configuration

## Where the file is

Config path: `--config`, else `$PORTKEEP_CONFIG`, else `~/.config/portkeep/config.toml`
(`%APPDATA%\portkeep\config.toml` on Windows). A missing file starts with no services:
add them in the app (see [Add services](add-services.md)), or write the file by hand.

## The file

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
[In the app](app.md#in-the-window)), which writes it to this file and keeps your comments and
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

## How services start and stop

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
