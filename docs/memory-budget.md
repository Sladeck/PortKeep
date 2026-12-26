# Memory budget

With `[settings] memory_budget_mb` (**Memory limit** in Settings, in GB), PortKeep keeps the
dev servers it runs within that much memory: when they use more, it stops the least
recently used ones until the total fits. Without the setting, memory is still measured and
shown, and nothing is ever stopped for it. MB here means MiB (1 MB = 1024 × 1024 bytes).

## Measuring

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

## Last used

A service counts as used when it is started or restarted (also when already
running), when its logs are read (app, CLI or MCP), and whenever a sample of the
TCP table (every 2 seconds, `netstat` on macOS, `/proc/net/tcp` on Linux) shows an
established connection to its port: a browser tab with a dev server's live-reload
socket open keeps it in use, and so does another service talking to it. PortKeep's
own port probes are closed before that sample is taken, so they never count. A
service not used since PortKeep started (a container that was already running)
counts as the least recently used. Status requests do not count.

## When it acts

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

## What it says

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

## When it cannot be met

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

## Session restore

A budget stop is not a stop by you, but the service still leaves the wanted set:
the session restored after a quit or crash is the one that fit in the budget, not
one that would go over it at once and stop things again. Its dependencies stay
wanted (they were started for it, and are stopped by the budget in turn when
idle). A service you start again is wanted again, as usual.
