# PortKeep

Start, stop and watch local dev servers of any kind (plain processes, Docker
containers, Compose services) from one place.

Done: core daemon + local web UI (milestone 1), CLI and MCP server for AI
agents (milestone 2), session restore (milestone 3). Memory budget and the
native Tauri shell come next.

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

## CLI

Talks to the running core; same plain-text output as the MCP tools.

```bash
portkeep status [NAME]                 # one line per service: shop-api running :8000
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
`stop`, `restart`, `logs`. It needs the core running (`portkeep serve`).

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
- Quitting PortKeep (Ctrl-C, SIGTERM, or closing its terminal) stops every process it
  started; a second Ctrl-C quits at once. Docker containers are left running and are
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

`/api/status` also returns `restore: { offer, restoring }`.

## Build note (this Mac)

The Command Line Tools linker cannot read the MacOSX27.0 SDK, so
`.cargo/config.toml` (git-ignored) pins `SDKROOT` to the 26.5 SDK. Delete it once
the Command Line Tools are updated.

## Known gaps

- Windows: code paths exist (cmd.exe, CREATE_NEW_PROCESS_GROUP, taskkill /T) but are
  not compiled or tested yet. Children that outlive their parent need a Job Object.
- Processes left by an earlier PortKeep that was killed with SIGKILL are stopped at the
  next launch, not adopted, so they restart (after a short gap) rather than carry on.
  On Windows they are not tracked yet.
- A detached grandchild whose parent already exited cannot be traced back and survives.
- Uptime of a container started outside PortKeep counts from when PortKeep first saw it.
