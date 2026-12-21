# PortKeep

Start, stop and watch local dev servers of any kind (plain processes, Docker
containers, Compose services) from one place.

Done: core daemon + local web UI (milestone 1), CLI and MCP server for AI
agents (milestone 2). Session restore, memory budget and the native Tauri shell
come next.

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

## Build note (this Mac)

The Command Line Tools linker cannot read the MacOSX27.0 SDK, so
`.cargo/config.toml` (git-ignored) pins `SDKROOT` to the 26.5 SDK. Delete it once
the Command Line Tools are updated.

## Known gaps

- Windows: code paths exist (cmd.exe, CREATE_NEW_PROCESS_GROUP, taskkill /T) but are
  not compiled or tested yet. Children that outlive their parent need a Job Object.
- Processes started by an earlier PortKeep that was killed with SIGKILL are not adopted.
- A detached grandchild whose parent already exited cannot be traced back and survives.
- Uptime of a container started outside PortKeep counts from when PortKeep first saw it.
