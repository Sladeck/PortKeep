# API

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
