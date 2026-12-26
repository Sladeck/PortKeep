<p align="center">
  <img src="desktop/icons/icon.svg" width="112" alt="">
</p>

<h1 align="center">PortKeep</h1>

<p align="center">
  One place to run your local dev servers, for you and your AI agents.
</p>

<p align="center">
  <a href="https://portkeep.gmmoulin.com">Website</a> ·
  <a href="#download">Download</a> ·
  <a href="#documentation">Documentation</a>
</p>

<p align="center">
  <a href="https://github.com/Sladeck/PortKeep/releases/latest"><img src="https://img.shields.io/github/v/release/Sladeck/PortKeep" alt="Latest release"></a>
  <a href="LICENSE"><img src="https://img.shields.io/github/license/Sladeck/PortKeep" alt="Apache 2.0 licence"></a>
</p>

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/app-dark.png">
  <img src="docs/images/app-light.png" alt="PortKeep's window: on the left, the services of two projects, shop and blog, with their ports; on the right, shop-web with its command, folder, port, environment and live log.">
</picture>

PortKeep starts, stops and watches local dev servers of any kind: plain processes, Docker
containers and Compose services. You see what is running, on which port, and why something
failed, without searching through terminal tabs.

## Download

| System | File | First opening |
|---|---|---|
| **Mac**, Apple silicon (M1 or later) | [PortKeep-Apple-silicon.dmg](https://github.com/Sladeck/PortKeep/releases/latest/download/PortKeep-Apple-silicon.dmg) | Move it to Applications, open it, then allow it in System Settings, Privacy & Security |
| **Mac**, Intel | [PortKeep-Intel.dmg](https://github.com/Sladeck/PortKeep/releases/latest/download/PortKeep-Intel.dmg) | The same |
| **Windows** 10 or later, x64 | [PortKeep-setup.exe](https://github.com/Sladeck/PortKeep/releases/latest/download/PortKeep-setup.exe) | In the warning, select More info, then Run anyway |
| **Linux** x86-64, Ubuntu 22.04 or as recent | [PortKeep.AppImage](https://github.com/Sladeck/PortKeep/releases/latest/download/PortKeep.AppImage) | `chmod +x PortKeep.AppImage`, then open it |

macOS 11 or later. The app is not notarized by Apple nor signed for Windows, which is why both
warn you the first time. After that, PortKeep [offers new versions itself](docs/app.md#updates).

> [!NOTE]
> The Windows and Linux versions are new and not tested yet: see [Known gaps](docs/known-gaps.md).

## Features

### Run everything from one list

- Start a project once: the API waits for the database, and the frontend waits for the API.
- Put services in groups, pin the ones you use most, and start or stop several at once.
- Change a command, a port or an environment variable in place. Your config file keeps its
  comments and layout.

### Add projects without writing config

- Point PortKeep at your code. It reads `package.json`, Compose files, Procfiles, Django, Rails,
  Go, Cargo and more, then [suggests a command and a port](docs/add-services.md) for each service.
- It also finds the dev servers and containers already running outside PortKeep.

### See what went wrong

- A failed service shows its error above its log.
- When a port is taken, you see which program has it.

### Keep your machine light

- Set a [memory limit](docs/memory-budget.md), and PortKeep stops the servers you used least
  recently to stay under it.
- After a quit, a reboot or a crash, it can [bring back what was running](docs/session-restore.md).

### Private

- No account and no analytics. By itself, the app only asks for the latest version number, and
  that request says nothing about you or your services.

## Quick start

1. Open PortKeep and select **Find services**, or **Choose a folder** to look in one project.
2. Tick the services you want and add them.
3. Press **Start** next to a project, or the start button of a single service.

Prefer a file? Services live in `~/.config/portkeep/config.toml`
(`%APPDATA%\portkeep\config.toml` on Windows):

```toml
[services.shop-db]
type = "docker"
container = "shop-postgres"
port = 5432

[services.shop-api]
dir = "~/code/shop/api"
cmd = ".venv/bin/python manage.py runserver 8000"
port = 8000
needs = ["shop-db"]

[groups]
shop = ["shop-db", "shop-api"]
```

Every setting is in [Configuration](docs/configuration.md).

## AI agents

PortKeep is also an MCP server, so an agent can run your servers without guessing or polling:
`start` answers once everything is ready. To connect Claude Code on a Mac, run this once for all your
projects, and keep PortKeep open while you work:

```bash
claude mcp add --scope user portkeep -- /Applications/PortKeep.app/Contents/MacOS/portkeep-desktop mcp
```

Agents get five tools: `status`, `start`, `stop`, `restart` and `logs`. They can only control the
services you configured, none of the tools runs other commands, and `ai = false` hides a service
from them. More in [AI agents](docs/ai-agents.md).

## Command line

With PortKeep open, you can also control it from a terminal. On a Mac, the app is its own command
line tool, so give it a short name:

```bash
alias portkeep=/Applications/PortKeep.app/Contents/MacOS/portkeep-desktop
```

```bash
portkeep status                        # one line per service
portkeep start shop                    # a service or a group; waits until ready
portkeep logs shop-api -n 50 --grep error
portkeep stop --all
```

All commands, and what to use on Windows, are in [CLI](docs/cli.md).

## Documentation

| | |
|---|---|
| [The app](docs/app.md) | The window, the tray, launch at login and updates |
| [Add services](docs/add-services.md) | What PortKeep finds in a project, and where it looks |
| [Configuration](docs/configuration.md) | The config file, readiness, and how services start and stop |
| [Session restore](docs/session-restore.md) | What comes back after a quit, a reboot or a crash |
| [Memory budget](docs/memory-budget.md) | What is measured, and what is stopped when |
| [CLI](docs/cli.md) | Every command, and running without the app |
| [AI agents](docs/ai-agents.md) | The MCP server and what agents can do |
| [API](docs/api.md) | The local HTTP API behind the CLI and the MCP server |
| [Known gaps](docs/known-gaps.md) | What does not work, or is not tested yet |

## Build from source

PortKeep is written in Rust, with [Tauri](https://tauri.app) for the app. With Rust 1.100 or
later, and on Linux [a few packages](docs/development.md):

```bash
git clone https://github.com/Sladeck/PortKeep.git
```

```bash
cd PortKeep && cargo run -p portkeep-desktop
```

The demo services, the tests and the release steps are in [Development](docs/development.md).

## Feedback

Found a bug, or missing something? [Open an issue](https://github.com/Sladeck/PortKeep/issues).

## Licence

[Apache 2.0](LICENSE). The app's fonts are under the
[SIL Open Font License](ui/fonts).
