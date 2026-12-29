# Add services

There are three ways. An empty window starts with them; later they are behind **Add**:

- **Find services** looks in the folders where you keep code, and at the dev servers and
  containers running now outside PortKeep. **Add** does this at once.
- **Choose a folder** opens the system's folder dialog, where you can select several
  folders at once, and looks only in those.
- **Write one yourself** opens an empty form: a name and a command are enough.

What is found is one list by project, with a checkbox per service, what it is, its command
and port, what to do before you start it and the guesses to check. Those found in folders
you chose start ticked, the others do not. Looking only reads: it runs no project code, and
nothing is saved until you select **Add** at the bottom. Everything ticked is then added to your
config in one change, or nothing is, and PortKeep reloads. **Undo**, at the bottom of the
list for a few seconds, takes it back.

From a terminal, one project at a time:

```bash
portkeep detect ~/code/shop            # print the proposal as TOML (default: the current folder)
portkeep detect ~/code/shop --write    # add it to the config, then reload a running PortKeep
portkeep detect ~/code/shop --json     # the proposal as JSON
```

## What it finds in a project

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

## Saving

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

## Where it looks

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
  starts and stops but does not create. So is one started under another project name
  (`docker compose -p`), since from its Compose file PortKeep would start a second
  copy, and one whose Compose file cannot be loaded.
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
