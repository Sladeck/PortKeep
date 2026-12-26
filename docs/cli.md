# CLI

Talks to the running core; same plain-text output as the MCP tools.

On a Mac, the app is also the CLI. Give it a short name:

```bash
alias portkeep=/Applications/PortKeep.app/Contents/MacOS/portkeep-desktop
```

On Windows the app has no console, so use the separate `portkeep.exe` there (see
[Without the app](#without-the-app)).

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
portkeep check                         # validate the config and print the start order
portkeep mcp                           # the MCP server (see AI agents)
```

Exit codes: 0 ok, 1 failed or PortKeep not running, 2 bad usage. A failed start
prints the reason and the service's last log lines.

## Without the app

There is also a `portkeep` binary without the app in it. Build it from the source code:

```bash
cargo build --release                  # target/release/portkeep, or portkeep.exe on Windows
```

It has the same commands, and `portkeep serve` runs the core without the app, for the CLI and
AI agents: it has no window and no UI. The app's own binary has no `serve`: it opens the app.
