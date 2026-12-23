//! Detection against fixture projects written to a temporary folder: one per detector,
//! a monorepo, naming, and saving.

use super::*;
use crate::config::Config;

/// A project folder named `shop` (unless the files say otherwise), removed when dropped.
struct Fixture {
    top: PathBuf,
    root: PathBuf,
}

impl Fixture {
    fn new(test: &str, files: &[(&str, &str)]) -> Fixture {
        Self::named(test, "shop", files)
    }

    fn named(test: &str, project: &str, files: &[(&str, &str)]) -> Fixture {
        let top = std::env::temp_dir().join(format!("pk-detect-{}-{test}", std::process::id()));
        let _ = std::fs::remove_dir_all(&top);
        let root = top.join(project);
        std::fs::create_dir_all(&root).unwrap();
        for (path, text) in files {
            let p = root.join(path);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        }
        Fixture { root: root.canonicalize().unwrap(), top }
    }

    fn detect(&self) -> Proposal {
        detect(&self.root, &Config::empty(&self.top.join("config.toml"))).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.top);
    }
}

fn get<'a>(p: &'a Proposal, name: &str) -> &'a Found {
    p.services.iter().find(|f| f.name == name).unwrap_or_else(|| {
        panic!("no {name} in {:?}", p.services.iter().map(|f| &f.name).collect::<Vec<_>>())
    })
}

fn names(p: &Proposal) -> Vec<&str> {
    p.services.iter().map(|f| f.name.as_str()).collect()
}

/// What saving the default selection would write, loaded as PortKeep loads it.
fn load_rendered(p: &Proposal, root: &Path) -> Config {
    let (text, _) = p.render_into(None, &p.default_selection(), true).unwrap();
    Config::parse_str(&text, root).unwrap_or_else(|e| panic!("{e:#}\n{text}"))
}

/// Save under a change of its own, as the CLI and the API do.
fn save_p(main: &Path, p: &Proposal, names: &[String]) -> Result<save::Saved> {
    save::save(crate::config_edit::Change::begin(main)?, p, names)
}

fn has_check(f: &Found, needle: &str) -> bool {
    f.checks.iter().any(|c| c.contains(needle))
}

#[test]
fn compose_services_with_ports_needs_and_merge_keys() {
    let fx = Fixture::new(
        "compose",
        &[
            (
                "compose.yaml",
                "x-common: &common\n  restart: unless-stopped\nservices:\n  postgres:\n    <<: *common\n    image: postgres:16-alpine\n    \
                 ports: [\"5432:5432\"]\n  cache:\n    image: redis:7\n    ports:\n      - \"${REDIS_PORT:-6380}:6379\"\n  mail:\n    \
                 image: axllent/mailpit\n    ports: [\"1025:1025\", \"8025:8025\"]\n  api:\n    build: ./api\n    ports: [\"8000:8000\"]\n    \
                 depends_on:\n      postgres:\n        condition: service_healthy\n      cache:\n        condition: service_started\n",
            ),
            (".env", "REDIS_PORT=6390\nSECRET=do-not-show\n"),
            ("docker-compose.override.yml", "services: {}\n"),
            ("api/requirements.txt", "fastapi\nuvicorn\n"),
            ("api/main.py", "from fastapi import FastAPI\n\napp = FastAPI()\n"),
        ],
    );
    let p = fx.detect();
    assert_eq!(names(&p), ["shop-postgres", "shop-cache", "shop-mail", "shop-api-2", "shop-api"]);
    let pg = get(&p, "shop-postgres");
    assert_eq!((pg.kind, pg.port, pg.checks.len()), (Kind::Compose, Some(5432), 0));
    let cache = get(&p, "shop-cache");
    assert_eq!(cache.port, Some(6390));
    assert!(has_check(cache, "${REDIS_PORT:-6380}:6379"), "{:?}", cache.checks);
    assert!(has_check(get(&p, "shop-mail"), "also 8025"));
    // The compose `api` builds ./api, where a FastAPI app was found: same app, unticked.
    let docker_api = get(&p, "shop-api-2");
    assert!(!docker_api.selected && has_check(docker_api, "same app as shop-api"));
    assert!(docker_api.toml.contains("needs = [\"shop-postgres\", \"shop-cache\"]\n"), "{}", docker_api.toml);
    let api = get(&p, "shop-api");
    assert!(api.selected);
    assert_eq!(api.port, Some(8000));
    assert!(api.toml.contains("needs = [\"shop-postgres\", \"shop-cache\"]"), "{}", api.toml);
    assert!(has_check(api, "the databases in compose.yaml"));
    assert!(p.notes.iter().any(|n| n.contains("docker-compose.override.yml")), "{:?}", p.notes);
    assert!(!p.preview().contains("do-not-show"));

    let cfg = load_rendered(&p, &fx.root);
    let pg = &cfg.services["shop-postgres"];
    assert_eq!(pg.compose_file.as_deref(), Some(fx.root.join("compose.yaml").as_path()));
    assert_eq!(pg.compose_service.as_deref(), Some("postgres"));
    assert!(!cfg.services.contains_key("shop-api-2"), "unticked services are not written");
    assert_eq!(cfg.groups["shop"].len(), 4);
}

#[test]
fn node_package_managers_scripts_and_ports() {
    let fx = Fixture::new(
        "node",
        &[
            ("vite/package.json", r#"{"scripts": {"dev": "vite", "build": "vite build"}}"#),
            ("vite/pnpm-lock.yaml", ""),
            ("next/package.json", r#"{"scripts": {"dev": "next dev -p 3001", "start": "next start"}}"#),
            ("next/yarn.lock", ""),
            ("server/package.json", r#"{"scripts": {"start": "node server.js"}, "dependencies": {"express": "5"}}"#),
            ("server/bun.lockb", ""),
            ("server/server.js", "const port = Number(process.env.PORT || 4000);\n"),
            ("server/.env", "PORT=4100\n"),
            ("corepack/package.json", r#"{"packageManager": "yarn@4.1.0", "scripts": {"serve": "vue-cli-service serve"}}"#),
            ("bare/package.json", r#"{"scripts": {"dev": "npm run dev:web", "dev:web": "cross-env NODE_ENV=dev vite --port 5180"}}"#),
            ("configured/package.json", r#"{"scripts": {"dev": "vite"}}"#),
            ("configured/package-lock.json", "{}"),
            (
                "configured/vite.config.ts",
                "export default { server: { port: 3005, proxy: { '/api': 'http://localhost:8000' } }, preview: { port: 9 } }\n",
            ),
        ],
    );
    let p = fx.detect();
    assert_eq!(names(&p), ["shop-bare", "shop-configured", "shop-corepack", "shop-next", "shop-server", "shop-vite"]);

    let vite = get(&p, "shop-vite");
    assert!(vite.toml.contains("cmd = \"pnpm run dev\""), "{}", vite.toml);
    assert_eq!(vite.port, Some(5173));
    assert!(has_check(vite, "Vite's default port"));
    assert!(vite.toml.contains("ready = { http = \"http://localhost:5173/\" }"), "{}", vite.toml);

    let next = get(&p, "shop-next");
    assert!(next.toml.contains("cmd = \"yarn run dev\""));
    assert_eq!((next.port, next.checks.len()), (Some(3001), 0), "{:?}", next.checks);
    assert!(next.toml.contains("timeout = 120"), "first compile is slow: {}", next.toml);

    // PORT in .env wins over the source default, and is passed on: PortKeep reads no .env.
    let server = get(&p, "shop-server");
    assert!(server.toml.contains("cmd = \"bun run start\""));
    assert_eq!(server.port, Some(4100));
    assert!(server.toml.contains("env = { PORT = \"4100\" }"), "{}", server.toml);
    assert!(has_check(server, "PORT in server/.env"));

    let corepack = get(&p, "shop-corepack");
    assert!(corepack.toml.contains("cmd = \"yarn run serve\""));
    assert_eq!(corepack.port, Some(8080));

    // `npm run dev:web` is followed to the script that sets the port.
    let bare = get(&p, "shop-bare");
    assert!(bare.toml.contains("cmd = \"npm run dev\""));
    assert!(has_check(bare, "no lockfile"));
    assert_eq!((bare.port, has_check(bare, "port")), (Some(5180), false));

    let configured = get(&p, "shop-configured");
    assert_eq!(configured.port, Some(3005));
    assert!(has_check(configured, "from configured/vite.config.ts"));
    load_rendered(&p, &fx.root);
}

#[test]
fn python_django_fastapi_flask_and_pyproject_scripts() {
    let fx = Fixture::new(
        "python",
        &[
            ("django/manage.py", "import django\n"),
            ("django/requirements.txt", "django\n"),
            ("django/.venv/bin/python", ""),
            ("fastapi/pyproject.toml", "[project]\nname = \"api\"\n"),
            ("fastapi/uv.lock", ""),
            ("fastapi/app/__init__.py", ""),
            (
                "fastapi/app/main.py",
                "import uvicorn\nfrom fastapi import FastAPI\n\napi: FastAPI = FastAPI(title=\"x\")\n\nif __name__ == \"__main__\":\n    uvicorn.run(api, host=\"0.0.0.0\", port=8100)\n",
            ),
            ("flask/requirements.txt", "flask\n"),
            ("flask/app.py", "from flask import Flask\napp = Flask(__name__)\n"),
            ("flask/.flaskenv", "FLASK_RUN_PORT=5050\n"),
            ("pdm/pyproject.toml", "[tool.pdm.scripts]\ndev = \"uvicorn shop.main:app --reload --port 8200\"\nlint = \"ruff check\"\n"),
            ("pdm/shop/__init__.py", ""),
            ("pdm/shop/main.py", "from fastapi import FastAPI\napp = FastAPI()\n"),
            ("entry/pyproject.toml", "[project]\nname = \"svc\"\n[project.scripts]\nsvc-migrate = \"svc.db:migrate\"\nsvc-serve = \"svc.cli:serve\"\n"),
            ("entry/svc/__init__.py", ""),
            ("entry/svc/cli.py", "import uvicorn\ndef serve():\n    uvicorn.run(\"svc.app:app\", port=8300)\n"),
            ("legacy/manage.py", ""),
            ("legacy/.virtualenv/bin/python", ""),
            ("srclayout/requirements.txt", "flask\n"),
            ("srclayout/src/web/__init__.py", "from flask import Flask\n\ndef create_app():\n    return Flask(__name__)\n"),
        ],
    );
    let p = fx.detect();
    let django = get(&p, "shop-django");
    assert!(django.toml.contains("cmd = \".venv/bin/python manage.py runserver\""), "{}", django.toml);
    assert_eq!(django.port, Some(8000));
    assert!(has_check(django, "Django's default port"));

    let legacy = get(&p, "shop-legacy");
    assert!(legacy.toml.contains("cmd = \".virtualenv/bin/python manage.py runserver\""), "{}", legacy.toml);

    let fastapi = get(&p, "shop-fastapi");
    assert!(
        fastapi.toml.contains("cmd = \"uv run python -m uvicorn app.main:api --reload --port 8100\""),
        "{}",
        fastapi.toml
    );
    assert!(has_check(fastapi, "from fastapi/app/main.py"));

    let flask = get(&p, "shop-flask");
    assert!(flask.toml.contains("cmd = \"python3 -m flask --app app run --debug --port 5050\""), "{}", flask.toml);
    assert!(has_check(flask, "FLASK_RUN_PORT in flask/.flaskenv"));
    assert!(has_check(flask, "no virtualenv"));

    // A task runner's dev script is preferred over the app it runs.
    let pdm = get(&p, "shop-pdm");
    assert!(pdm.from.contains("[tool.pdm.scripts] dev"));
    assert!(pdm.toml.contains("cmd = \"pdm run dev\""));
    assert_eq!((pdm.port, has_check(pdm, "port")), (Some(8200), false));

    let entry = get(&p, "shop-entry");
    assert!(entry.toml.contains("cmd = \"svc-serve\""), "{}", entry.toml);
    assert_eq!(entry.port, Some(8300));

    let src = get(&p, "shop-srclayout");
    assert!(src.toml.contains("--app src/web/__init__.py run --debug\""), "{}", src.toml);
    assert_eq!(src.port, Some(5000));
    load_rendered(&p, &fx.root);
}

#[test]
fn procfile_and_procfile_dev() {
    let fx = Fixture::new(
        "procfile",
        &[
            (
                "heroku/Procfile",
                "# processes\nrelease: python manage.py migrate\nweb: gunicorn app:app --bind 0.0.0.0:$PORT\nworker: celery -A app worker\n",
            ),
            ("rails/config/application.rb", "module Shop; end\n"),
            ("rails/bin/rails", ""),
            ("rails/Procfile.dev", "web: bin/rails server -p 3000\ncss: bin/rails tailwindcss:watch\n"),
            ("node/package.json", r#"{"scripts": {"start": "node index.js"}}"#),
            ("node/Procfile", "web: node index.js\nclock: node clock.js\n"),
        ],
    );
    let p = fx.detect();
    let web = get(&p, "shop-heroku-web");
    assert_eq!(web.port, Some(5000));
    assert!(web.toml.contains("env = { PORT = \"5000\" }"), "{}", web.toml);
    assert!(has_check(web, "as foreman would"));
    assert!(web.toml.contains("ready = { http"), "gunicorn speaks HTTP: {}", web.toml);
    let worker = get(&p, "shop-heroku-worker");
    assert_eq!(worker.port, None);
    assert!(!worker.toml.contains("needs"));
    assert!(p.notes.iter().any(|n| n.contains("heroku/Procfile release")));

    // Procfile.dev describes the dev processes: the Rails server is not proposed twice.
    let rails = get(&p, "shop-rails-web");
    assert_eq!((rails.port, rails.checks.len()), (Some(3000), 0));
    assert!(get(&p, "shop-rails-css").port.is_none());
    assert_eq!(p.services.iter().filter(|f| f.name.starts_with("shop-rails")).count(), 2);

    // The Procfile's web runs what the package's start script runs: only the latter.
    assert!(p.notes.iter().any(|n| n.contains("node/Procfile web not proposed")), "{:?}", p.notes);
    get(&p, "shop-node-node");
    get(&p, "shop-node-clock");
    load_rendered(&p, &fx.root);
}

#[test]
fn go_rust_and_rails() {
    let fx = Fixture::new(
        "native",
        &[
            ("go/go.mod", "module example.com/shop\n"),
            ("go/main.go", "package main\n\nimport \"net/http\"\n\nfunc main() { http.ListenAndServe(\":8080\", nil) }\n"),
            ("go/cmd/migrate/main.go", "package main\n\nfunc main() {}\n"),
            ("go/cmd/api/main.go", "package main\n\nimport \"github.com/gin-gonic/gin\"\n\nfunc main() { r := gin.Default(); r.Run(\":9090\") }\n"),
            ("rust/Cargo.toml", "[package]\nname = \"api\"\n[dependencies]\naxum = \"0.8\"\ntokio = \"1\"\n"),
            ("rust/src/main.rs", "let l = tokio::net::TcpListener::bind(\"0.0.0.0:3000\").await?;\n"),
            ("cli/Cargo.toml", "[package]\nname = \"tool\"\n[dependencies]\nclap = \"4\"\n"),
            ("cli/src/main.rs", "fn main() {}\n"),
            ("rails/config/application.rb", "module Shop; end\n"),
            ("rails/bin/rails", ""),
            ("rails/.env", "PORT=3100\n"),
        ],
    );
    let p = fx.detect();
    assert_eq!(names(&p), ["shop-go-go", "shop-go-api", "shop-rails", "shop-rust"]);
    let go = get(&p, "shop-go-go");
    assert!(go.toml.contains("cmd = \"go run .\""));
    assert_eq!(go.port, Some(8080));
    let api = get(&p, "shop-go-api");
    assert!(api.toml.contains("cmd = \"go run ./cmd/api\""));
    assert_eq!(api.port, Some(9090));
    let rust = get(&p, "shop-rust");
    assert!(rust.toml.contains("cmd = \"cargo run\""));
    assert_eq!(rust.port, Some(3000));
    assert!(rust.toml.contains("timeout = 600"), "{}", rust.toml);
    let rails = get(&p, "shop-rails");
    assert!(rails.toml.contains("cmd = \"bin/rails server\""));
    assert_eq!(rails.port, Some(3100));
    assert!(rails.toml.contains("env = { PORT = \"3100\" }"));
    load_rendered(&p, &fx.root);
}

#[test]
fn what_to_do_before_the_first_start_is_told_apart_from_guesses() {
    let vite = r#"{"scripts": {"dev": "vite"}}"#;
    let fx = Fixture::new(
        "first",
        &[
            ("api/config/application.rb", "module Shop; end\n"),
            ("api/bin/rails", ""),
            ("api/config/credentials.yml.enc", "x"),
            ("web/package.json", vite),
            ("web/.env.example", "KEY=\n"),
            ("site/package.json", vite),
            ("site/.env.example", "KEY=\n"),
            ("site/.env.local", "KEY=1\n"),
        ],
    );
    let p = fx.detect();
    assert_eq!(get(&p, "shop-api").first, ["set RAILS_MASTER_KEY before you start it"]);
    let web = get(&p, "shop-web");
    assert_eq!(web.first, ["make a .env from .env.example before you start it"]);
    assert!(has_check(web, "service: make a .env") && has_check(web, "cmd: no lockfile found"), "{:?}", web.checks);
    assert!(web.toml.contains("\n# check: make a .env from .env.example before you start it\n[services.shop-web]\n"), "{}", web.toml);
    assert!(get(&p, "shop-site").first.is_empty());
    load_rendered(&p, &fx.root);
}

#[test]
fn a_script_is_the_same_however_it_is_run() {
    for (a, b) in [("npm start", "npm run start"), ("pnpm dev", "npm run dev"), ("yarn dev", "yarn run dev"), ("bun dev", "npm run dev")] {
        assert_eq!(plain_command(a), plain_command(b));
    }
    assert_ne!(plain_command("npm install"), plain_command("npm run install"));
}

#[test]
fn monorepo_one_level_deep_and_workspace_packages() {
    let fx = Fixture::new(
        "monorepo",
        &[
            ("package.json", r#"{"private": true, "workspaces": ["apps/*", "!apps/skip"], "scripts": {"dev": "turbo run dev"}}"#),
            ("pnpm-lock.yaml", ""),
            ("compose.yaml", "services:\n  db:\n    image: postgres:16\n    ports: [\"5432:5432\"]\n"),
            ("apps/web/package.json", r#"{"scripts": {"dev": "next dev"}, "dependencies": {"next": "15", "@prisma/client": "6"}}"#),
            ("apps/docs/package.json", r#"{"scripts": {"dev": "next dev --port 3001"}, "dependencies": {"next": "15"}}"#),
            ("api/requirements.txt", "fastapi\n"),
            ("api/main.py", "from fastapi import FastAPI\napp = FastAPI()\n"),
            ("frontend/package.json", r#"{"scripts": {"dev": "vite"}, "proxy": "http://localhost:8000"}"#),
            ("node_modules/x/package.json", r#"{"scripts": {"dev": "vite"}}"#),
            (".hidden/package.json", r#"{"scripts": {"dev": "vite"}}"#),
            ("deep/a/b/package.json", r#"{"scripts": {"dev": "vite"}}"#),
            ("lib/__init__.py", "from fastapi import FastAPI\napp = FastAPI()\n"),
        ],
    );
    let p = fx.detect();
    assert_eq!(names(&p), ["shop-db", "shop-api", "shop-frontend", "shop-docs", "shop-web"]);
    assert!(p.notes.iter().any(|n| n.contains("package.json scripts.dev not proposed")), "{:?}", p.notes);
    let web = get(&p, "shop-web");
    assert!(web.from.starts_with("apps/web/package.json"));
    // One lockfile at the top serves the whole workspace.
    assert!(web.toml.contains("dir = \"apps/web\"\ncmd = \"pnpm run dev\""), "{}", web.toml);
    assert!(web.toml.contains("needs = [\"shop-db\"]"), "a database client: {}", web.toml);
    assert!(!has_check(get(&p, "shop-docs"), "port"), "docs: port given");
    assert!(!get(&p, "shop-docs").toml.contains("needs"), "docs: no database client");
    assert!(get(&p, "shop-api").toml.contains("needs = [\"shop-db\"]"));
    let frontend = get(&p, "shop-frontend");
    assert!(frontend.toml.contains("needs = [\"shop-api\"]"), "{}", frontend.toml);
    assert!(has_check(frontend, "frontend/package.json proxies to :8000"));

    let cfg = load_rendered(&p, &fx.root);
    assert_eq!(cfg.services["shop-web"].dir, fx.root.join("apps/web"));
    assert_eq!(cfg.start_order(&["shop-frontend".into()]), ["shop-db", "shop-api", "shop-frontend"]);
    assert_eq!(cfg.groups["shop"], ["shop-db", "shop-api", "shop-frontend", "shop-docs", "shop-web"]);
}

#[test]
fn names_are_valid_unique_and_avoid_the_config() {
    // One service: the project's own name, made valid.
    let fx = Fixture::named("single", "My Shop!", &[("package.json", r#"{"scripts": {"dev": "vite"}}"#)]);
    assert_eq!(names(&fx.detect()), ["my-shop"]);

    let fx = Fixture::new(
        "taken",
        &[
            ("web/package.json", r#"{"scripts": {"dev": "vite"}}"#),
            ("api/package.json", r#"{"scripts": {"dev": "vite --port 5174"}}"#),
        ],
    );
    let cfg = Config::parse_str(
        &format!(
            "[services.shop-web]\ncmd = \"true\"\n[services.mine]\ndir = {}\ncmd = \"npm  run dev\"\nport = 5174\n[groups]\nshop = [\"shop-web\"]\n",
            quote(&fx.root.join("api").display().to_string())
        ),
        &fx.top,
    )
    .unwrap();
    let p = detect(&fx.root, &cfg).unwrap();
    // `shop-web` is someone else's; api/ is `mine` already (same folder and command).
    assert_eq!(names(&p), ["mine", "shop-web-2"]);
    let mine = get(&p, "mine");
    assert_eq!((mine.existing.as_deref(), mine.selected), (Some("mine"), false));
    assert_eq!(p.default_selection(), ["shop-web-2"]);
    assert!(p.preview().contains("already configured as mine"));
    // The group name is taken too: no group.
    let (text, _) = p.render(&p.default_selection(), true);
    assert!(!text.contains("[groups]"), "{text}");
}

#[test]
fn a_service_whose_command_was_edited_is_still_the_configured_one() {
    let server = "package main\nimport \"net/http\"\nfunc main() { http.ListenAndServe(\":8080\", nil) }\n";
    let fx = Fixture::new(
        "edited",
        &[
            ("web/package.json", r#"{"scripts": {"dev": "vite"}}"#),
            ("api/go.mod", "module api\n"),
            ("api/cmd/admin/main.go", server),
            ("api/cmd/public/main.go", server),
        ],
    );
    let service = |name: &str, dir: &str, cmd: &str, port: u16| {
        format!("[services.{name}]\ndir = {}\ncmd = \"{cmd}\"\nport = {port}\n", quote(&fx.root.join(dir).display().to_string()))
    };
    let existing = |text: String| -> Vec<Option<String>> {
        let p = detect(&fx.root, &Config::parse_str(&text, &fx.top).unwrap()).unwrap();
        p.services.iter().map(|f| f.existing.clone()).collect()
    };
    // Two servers of one folder on one port: only the one configured is.
    let public = service("public", "api", "go run ./cmd/public", 8080);
    assert_eq!(existing(public.clone()), [None, Some("public".into()), None]);
    // Same folder and port, another command; but not the same port alone.
    let web = service("front", "web", "npm run dev -- --host", 5173);
    assert_eq!(existing(format!("{public}{web}")), [None, Some("public".into()), Some("front".into())]);
    assert_eq!(existing(service("other", "api", "npm run dev", 5173)), [None, None, None]);
    // Edited, and either could be it: neither is hidden.
    assert_eq!(existing(service("public", "api", "go run ./cmd/public -v", 8080)), [None, None, None]);
    // Another lockfile or virtualenv does not make it another command, but another script does.
    for same in ["npm run dev", "pnpm run dev", "yarn  run dev"] {
        assert_eq!(plain_command(same), "npm run dev");
    }
    for same in ["../.venv/bin/python -m x", "uv run python -m x", "python3 -m x", ".venv\\Scripts\\python -m x"] {
        assert_eq!(plain_command(same), "python -m x");
    }
    assert_ne!(plain_command("./a/bin/serve"), plain_command("./b/bin/serve"));
}

#[test]
fn a_part_of_a_repository_runs_with_the_closest_environment_and_none_is_lost_to_the_cap() {
    let mut files: Vec<(String, &str)> = vec![
        (".git/HEAD".into(), ""),
        ("uv.lock".into(), ""),
        (".venv/bin/python".into(), ""),
        ("apps/a/poetry.lock".into(), ""),
        ("apps/a/manage.py".into(), ""),
        ("apps/b/manage.py".into(), ""),
    ];
    // More folders than are looked at; the projects themselves come first.
    for i in 0..60 {
        files.push((format!("services/s{i:02}/manage.py"), ""));
        files.extend((0..8).map(|k| (format!("services/s{i:02}/d{k}/x"), "")));
    }
    let files: Vec<(&str, &str)> = files.iter().map(|(p, t)| (p.as_str(), *t)).collect();
    let p = Fixture::new("closest", &files).detect();
    assert_eq!(get(&p, "shop-a").cmd.as_deref(), Some("poetry run python manage.py runserver"));
    assert_eq!(get(&p, "shop-b").cmd.as_deref(), Some("../../.venv/bin/python manage.py runserver"));
    assert_eq!(p.services.len(), 62);
    assert!(p.notes.iter().any(|n| n.starts_with("There are too many folders")), "{:?}", p.notes);
}

#[test]
fn preview_marks_guesses_and_comments_out_unticked_services() {
    let fx = Fixture::new(
        "preview",
        &[
            ("compose.yaml", "services:\n  web:\n    build: web\n    ports: [\"5173:5173\"]\n"),
            ("web/package.json", r#"{"scripts": {"dev": "vite"}}"#),
        ],
    );
    let p = fx.detect();
    let text = p.preview();
    // Guesses are marked at the end of their line, the marks of a service in one column.
    assert!(text.contains("cmd = \"npm run dev\"  # check: no lockfile found, so npm\nport = 5173          # check: Vite's default port"), "{text}");
    assert!(text.contains("# Not added unless you choose it:\n# shop: web, from compose.yaml service web\n# check: runs the same app as shop-web"), "{text}");
    assert!(text.contains("\n# [services.shop-web-2]\n# type = \"compose\""), "{text}");
    // A preview is valid TOML: what is not added is all comments.
    let cfg = Config::parse_str(&text, &fx.root).unwrap();
    assert_eq!(cfg.services.keys().collect::<Vec<_>>(), ["shop-web"]);
}

// ---- saving ----------------------------------------------------------------------

#[test]
fn save_writes_the_project_file_and_includes_it() {
    let fx = Fixture::new(
        "save",
        &[
            ("compose.yaml", "services:\n  db:\n    image: postgres\n    ports: [\"5432:5432\"]\n"),
            ("manage.py", ""),
        ],
    );
    let main = fx.top.join("cfg").join("config.toml");
    let p = detect(&fx.root, &Config::empty(&main)).unwrap();
    let saved = save_p(&main, &p, &p.default_selection()).unwrap();
    assert_eq!(saved.added, ["shop-db", "shop-django"]);
    assert!(saved.included_in.is_some());
    let main_text = std::fs::read_to_string(&main).unwrap();
    let include = format!("include = [{}]\n", quote(&tilde(&fx.root.join("portkeep.toml"))));
    assert!(main_text.starts_with(crate::config_edit::HEADER) && main_text.ends_with(&include), "{main_text}");
    let cfg = Config::load(&main).unwrap();
    assert_eq!(cfg.services["shop-django"].needs, ["shop-db"]);
    assert_eq!(cfg.groups["shop"], ["shop-db", "shop-django"]);

    // Again: everything is configured, nothing is written.
    let again = detect(&fx.root, &cfg).unwrap();
    assert!(again.services.iter().all(|f| f.existing.is_some() && !f.selected));
    assert!(save_p(&main, &again, &again.default_selection()).is_err());
    let err = save_p(&main, &again, &["shop-db".into()]).unwrap_err();
    assert!(err.to_string().contains("nothing to add"), "{err}");
    assert_eq!(std::fs::read_to_string(&main).unwrap(), main_text);
}

#[test]
fn save_appends_to_a_project_file_the_config_loads_without_changing_it() {
    let own = "# my notes\n[services.shop-tool]\ncmd = \"make watch\"   # keep me\n";
    let fx = Fixture::new(
        "append",
        &[("portkeep.toml", own), ("package.json", r#"{"scripts": {"dev": "vite"}}"#), ("manage.py", "")],
    );
    let main = fx.top.join("config.toml");
    std::fs::write(&main, format!("include = [{}] # projects\n[settings]\napi_port = 7999\n", quote(&tilde(&fx.root.join("portkeep.toml")))))
        .unwrap();
    let p = detect(&fx.root, &Config::load(&main).unwrap()).unwrap();
    assert_eq!(p.target, Target::Project);
    let saved = save_p(&main, &p, &p.default_selection()).unwrap();
    assert_eq!(saved.added, ["shop-vite", "shop-django"]);
    assert!(saved.included_in.is_none());
    let text = std::fs::read_to_string(fx.root.join("portkeep.toml")).unwrap();
    assert!(text.starts_with(own), "{text}");
    assert!(text.contains("[services.shop-vite]\ncmd = \"npm run dev\""), "{text}");
    // A group goes in an existing file too, after the services.
    assert!(text.ends_with("\n[groups]\nshop = [\"shop-vite\", \"shop-django\"]\n"), "{text}");
    let cfg = Config::load(&main).unwrap();
    assert_eq!(cfg.settings.api_port, 7999);
    assert_eq!(cfg.services.keys().collect::<Vec<_>>(), ["shop-django", "shop-tool", "shop-vite"]);
    assert!(std::fs::read_to_string(&main).unwrap().contains("] # projects\n"));
}

#[test]
fn the_app_saves_to_the_main_config_under_a_comment_that_names_folder_and_app() {
    let fx = Fixture::new(
        "labels",
        &[
            ("compose.yaml", "services:\n  db:\n    image: postgres:16\n    ports: [\"5432:5432\"]\n"),
            ("manage.py", ""),
            ("web/package.json", r#"{"scripts": {"dev": "vite", "worker": "node worker.js"}}"#),
        ],
    );
    let main = fx.top.join("config.toml");
    std::fs::write(&main, "# mine\n").unwrap();
    let ask = Ask { in_main: true, ..Default::default() };
    let p = detect_as(&fx.root, &Config::load(&main).unwrap(), &ask).unwrap();
    assert_eq!((p.target, p.file.as_str()), (Target::Main, tilde(&main).as_str()));
    let web = get(&p, "shop-web");
    assert_eq!((web.app.as_str(), web.dir.as_str(), web.cmd.as_deref()), ("Vite", tilde(&fx.root.join("web")).as_str(), Some("npm run dev")));
    save_p(&main, &p, &p.default_selection()).unwrap();
    let text = std::fs::read_to_string(&main).unwrap();
    assert!(text.starts_with("# mine\n"), "{text}");
    for (label, name) in [
        ("# shop: postgres:16, from compose.yaml service db", "shop-db"),
        ("# shop: Django, from manage.py", "shop-django"),
        ("# shop/web: Vite, from web/package.json scripts.dev", "shop-web"),
    ] {
        assert!(text.contains(&format!("\n{label}\n[services.{name}]\n")), "{label}: {text}");
    }
    assert!(!text.contains("include") && !fx.root.join(PROJECT_FILE).exists(), "{text}");
    let cfg = Config::load(&main).unwrap();
    assert_eq!(cfg.services["shop-web"].dir, fx.root.join("web"));
    assert_eq!(cfg.groups["shop"].len(), 3);
}

#[test]
fn a_later_save_extends_the_projects_group() {
    let fx = Fixture::new("extend", &[("manage.py", ""), ("web/package.json", r#"{"scripts": {"dev": "vite"}}"#)]);
    let main = fx.top.join("config.toml");
    let p = detect(&fx.root, &Config::empty(&main)).unwrap();
    save_p(&main, &p, &["shop-django".into(), "shop-web".into()]).unwrap();
    std::fs::write(fx.root.join("Procfile"), "worker: celery -A shop worker\n").unwrap();
    let p = detect(&fx.root, &Config::load(&main).unwrap()).unwrap();
    let saved = save_p(&main, &p, &p.default_selection()).unwrap();
    assert_eq!(saved.added, ["shop-worker"]);
    assert!(saved.notes.iter().any(|n| n == "added them to group shop"), "{:?}", saved.notes);
    assert_eq!(Config::load(&main).unwrap().groups["shop"], ["shop-django", "shop-web", "shop-worker"]);
}

#[test]
fn an_unlisted_project_file_is_left_alone_and_never_loaded() {
    // Its include would read a file outside the project, whose text must not show up.
    let own = "include = [\"../secret.toml\"]\n[services.shop-tool]\ncmd = \"make watch\"\n";
    let fx = Fixture::new("unlisted", &[("portkeep.toml", own), ("package.json", r#"{"scripts": {"dev": "vite"}}"#)]);
    std::fs::write(fx.top.join("secret.toml"), "SECRET-LINE = = =\n").unwrap();
    let main = fx.top.join("config.toml");
    std::fs::write(&main, "[settings]\napi_port = 7999\n").unwrap();
    let p = detect(&fx.root, &Config::load(&main).unwrap()).unwrap();
    assert_eq!((p.target, p.file.as_str()), (Target::Main, tilde(&main).as_str()));
    assert!(p.notes.iter().any(|n| n.contains("is not in your config") && n.contains("(it defines: shop-tool)")), "{:?}", p.notes);
    assert!(!serde_json::to_string(&p).unwrap().contains("SECRET"));
    // Its names are avoided, so including it later does not clash.
    assert_eq!(names(&p), ["shop"]);
    let saved = save_p(&main, &p, &p.default_selection()).unwrap();
    assert_eq!((saved.added.as_slice(), saved.included_in.as_deref()), (&["shop".to_string()][..], None));
    assert_eq!(std::fs::read_to_string(fx.root.join("portkeep.toml")).unwrap(), own);
    let text = std::fs::read_to_string(&main).unwrap();
    assert!(text.starts_with("[settings]\napi_port = 7999\n\n# "), "{text}");
    assert!(!text.contains("include"), "{text}");
    let cfg = Config::load(&main).unwrap();
    assert_eq!(cfg.services["shop"].dir, fx.root, "a full path, from the main config");
}

#[test]
fn a_compose_service_named_like_an_option_is_left_out() {
    let fx = Fixture::new(
        "optname",
        &[("compose.yaml", "services:\n  --remove-orphans:\n    image: nginx\n  db:\n    image: postgres:16\n")],
    );
    let p = fx.detect();
    assert_eq!(names(&p), ["shop"]);
    assert!(p.notes.iter().any(|n| n.contains("`--remove-orphans` left out")), "{:?}", p.notes);
}

#[cfg(unix)]
#[test]
fn linked_workspace_folders_are_not_followed() {
    let fx = Fixture::new("wslink", &[("package.json", r#"{"private": true, "workspaces": ["apps/*", "tools"]}"#)]);
    let outside = fx.top.join("outside");
    std::fs::create_dir_all(outside.join("web")).unwrap();
    std::fs::write(outside.join("web/package.json"), r#"{"scripts": {"dev": "vite"}}"#).unwrap();
    std::os::unix::fs::symlink(&outside, fx.root.join("apps")).unwrap();
    std::os::unix::fs::symlink(outside.join("web"), fx.root.join("tools")).unwrap();
    assert!(fx.detect().services.is_empty());
}

#[cfg(unix)]
#[test]
fn a_linked_project_file_is_never_written() {
    let fx = Fixture::new("linked", &[("package.json", r#"{"scripts": {"dev": "vite"}}"#)]);
    let outside = fx.top.join("elsewhere.toml");
    std::fs::write(&outside, "# not the project's\n").unwrap();
    std::os::unix::fs::symlink(&outside, fx.root.join("portkeep.toml")).unwrap();
    let main = fx.top.join("cfg").join("config.toml");
    // Even when the config includes it.
    std::fs::create_dir_all(main.parent().unwrap()).unwrap();
    std::fs::write(&main, format!("include = [{}]\n", quote(&tilde(&fx.root.join("portkeep.toml"))))).unwrap();
    let p = detect(&fx.root, &Config::load(&main).unwrap()).unwrap();
    assert_eq!(p.target, Target::Main);
    assert!(p.notes.iter().any(|n| n.contains("is a link")), "{:?}", p.notes);
    save_p(&main, &p, &p.default_selection()).unwrap();
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "# not the project's\n");
    let cfg = Config::load(&main).unwrap();
    assert_eq!((cfg.services["shop"].dir.as_path(), cfg.services["shop"].source.as_path()), (fx.root.as_path(), file_key(&main).as_path()));
}

#[cfg(unix)]
#[test]
fn project_text_cannot_add_lines_to_the_toml() {
    let evil = "web\n[services.evil]\ncmd = \"touch pwned\"\n#";
    let fx = Fixture::new(
        "inject",
        &[
            (
                "compose.yaml",
                "services:\n  \"db\\n[services.evil2]\\ncmd = 'x'\":\n    image: postgres\n    ports: [\"5432:5432\"]\n  cache:\n    image: redis\n",
            ),
            (&format!("{evil}/package.json"), r#"{"scripts": {"dev": "vite --port 5174"}}"#),
        ],
    );
    let p = fx.detect();
    for f in &p.services {
        assert!(!f.from.contains('\n') && f.checks.iter().all(|c| !c.contains('\n')), "{f:?}");
    }
    assert_eq!(p.services.len(), 2, "{:?}", p.services);
    // A compose key that is not a plain word is left out altogether.
    assert!(p.notes.iter().any(|n| n.contains("left out: its name is not a plain word")), "{:?}", p.notes);
    let (text, _) = p.render_into(None, &p.default_selection(), true).unwrap();
    let cfg = load_rendered(&p, &fx.root);
    assert!(cfg.services.keys().all(|n| n.starts_with("shop-")), "{:?}\n{text}", cfg.services.keys());
    assert!(text.lines().all(|l| !l.starts_with("cmd = \"touch") && !l.starts_with("cmd = 'x'")), "{text}");
    assert_eq!(cfg.services.len(), p.default_selection().len(), "{text}");
    let preview = p.preview();
    assert!(preview.lines().filter(|l| l.starts_with('[')).all(|l| l.starts_with("[services.shop-") || l == "[groups]"), "{preview}");
    assert!(cfg.services.values().any(|s| s.dir == fx.root.join(evil)), "the folder name is kept, quoted");
}

#[test]
fn names_a_command_line_would_need_quoted_are_left_out() {
    let fx = Fixture::new(
        "quoting",
        &[
            ("go.mod", "module shop\n"),
            ("cmd/a b/main.go", "package main\nfunc main() { http.ListenAndServe(\":8080\", nil) }\n"),
            ("cmd/api/main.go", "package main\nfunc main() { http.ListenAndServe(\":8081\", nil) }\n"),
            ("tools/pyproject.toml", "[project]\nname = \"t\"\n[project.scripts]\n\"serve;rm -rf ~\" = \"t.cli:serve\"\n"),
        ],
    );
    let p = fx.detect();
    assert_eq!(names(&p), ["shop"], "{:?}", p.notes);
    assert_eq!(get(&p, "shop").cand.cmd.as_deref(), Some("go run ./cmd/api"));
    assert!(p.notes.iter().any(|n| n.contains("cmd/a b/main.go: a Go server, left out")), "{:?}", p.notes);
    assert!(p.notes.iter().any(|n| n.contains("script `serve;rm -rf ~`: left out")), "{:?}", p.notes);
}

#[test]
fn save_leaves_out_needs_on_unticked_services_and_refuses_unknown_names() {
    let fx = Fixture::new(
        "untick",
        &[("compose.yaml", "services:\n  db:\n    image: postgres\n"), ("manage.py", "")],
    );
    let main = fx.top.join("config.toml");
    let p = detect(&fx.root, &Config::empty(&main)).unwrap();
    assert!(save_p(&main, &p, &["rm-rf".into()]).unwrap_err().to_string().contains("not among"));
    assert!(!main.exists() && !fx.root.join("portkeep.toml").exists());
    let saved = save_p(&main, &p, &["shop-django".into()]).unwrap();
    assert!(saved.notes.iter().any(|n| n.contains("left out `needs` shop-db")), "{:?}", saved.notes);
    let cfg = Config::load(&main).unwrap();
    assert!(cfg.services["shop-django"].needs.is_empty());
    assert!(cfg.groups.is_empty(), "one service: no group");
}

#[test]
fn save_refuses_a_config_with_errors_and_writes_nothing() {
    let fx = Fixture::new("broken", &[("manage.py", "")]);
    let main = fx.top.join("config.toml");
    std::fs::write(&main, "[services.x]\nport = 1\n").unwrap();
    let p = detect(&fx.root, &Config::empty(&main)).unwrap();
    let err = save_p(&main, &p, &p.default_selection()).unwrap_err();
    assert!(format!("{err:#}").contains("fix it first"), "{err:#}");
    assert_eq!(std::fs::read_to_string(&main).unwrap(), "[services.x]\nport = 1\n");
    assert!(!fx.root.join("portkeep.toml").exists());
}

#[cfg(unix)]
#[test]
fn save_writes_through_a_symlinked_config() {
    let fx = Fixture::new("symlink", &[("manage.py", "")]);
    let real = fx.top.join("dotfiles").join("portkeep.toml");
    std::fs::create_dir_all(real.parent().unwrap()).unwrap();
    std::fs::write(&real, "# shared\n").unwrap();
    let link = fx.top.join("config.toml");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let p = detect(&fx.root, &Config::load(&link).unwrap()).unwrap();
    save_p(&link, &p, &p.default_selection()).unwrap();
    assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
    assert!(std::fs::read_to_string(&real).unwrap().contains("include = ["));
    assert!(Config::load(&link).unwrap().services.contains_key("shop"));
}

#[test]
fn nothing_found_and_not_a_folder() {
    let fx = Fixture::new("empty", &[("README.md", "# hi\n")]);
    assert!(fx.detect().services.is_empty());
    let e = detect(&fx.root.join("README.md"), &Config::default()).unwrap_err();
    assert!(e.to_string().contains("not a folder"), "{e}");
    assert!(detect(&fx.root.join("missing"), &Config::default()).is_err());
}
