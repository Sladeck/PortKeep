//! Reading command lines (package.json scripts, Procfile entries, task runners):
//! the words, the program they run, and what that says about the port.
//! Nothing here runs a command.

/// What a dev server does with HTTP, ports and other services.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// Serves the browser side only (Vite, Angular): needs no database.
    Frontend,
    /// Renders on the server (Next.js, Nuxt): needs a database only if it has a client for one.
    Fullstack,
    /// An API or app server.
    Backend,
    /// A queue worker or scheduler: no port.
    Worker,
    /// Rebuilds assets on change: no port.
    Watcher,
}

/// A recognised dev server or tool.
#[derive(Debug, Clone, Copy)]
pub struct Tool {
    /// Short id, also used in service names: `vite`, `django`.
    pub id: &'static str,
    /// Shown in notes: `Vite`, `Django`.
    pub label: &'static str,
    /// The port it listens on when not told otherwise.
    pub port: Option<u16>,
    /// Takes its port from the `PORT` environment variable.
    pub port_env: bool,
    /// Its first start can take minutes (a compile or bundle), so `ready` waits longer.
    pub slow: bool,
    pub role: Role,
}

impl Tool {
    /// Answers HTTP on its port, so readiness can be an HTTP request. Generic runtimes
    /// (a Node or Python file, `go run`, `cargo run`) may serve anything.
    pub fn http(&self) -> bool {
        !matches!(self.id, "node" | "python" | "go" | "rust" | "worker" | "watch")
    }
}

const fn tool(id: &'static str, label: &'static str, port: Option<u16>, port_env: bool, slow: bool, role: Role) -> Tool {
    Tool { id, label, port, port_env, slow, role }
}

use Role::*;
pub(crate) const NEXT: Tool = tool("next", "Next.js", Some(3000), true, true, Fullstack);
pub(crate) const NEXT_START: Tool = tool("next", "Next.js (production build)", Some(3000), true, false, Fullstack);
pub(crate) const VITE: Tool = tool("vite", "Vite", Some(5173), false, false, Frontend);
pub(crate) const VITE_PREVIEW: Tool = tool("vite", "Vite preview", Some(4173), false, false, Frontend);
pub(crate) const CRA: Tool = tool("react", "Create React App", Some(3000), true, true, Frontend);
pub(crate) const ANGULAR: Tool = tool("angular", "Angular", Some(4200), false, true, Frontend);
pub(crate) const NUXT: Tool = tool("nuxt", "Nuxt", Some(3000), true, true, Fullstack);
pub(crate) const ASTRO: Tool = tool("astro", "Astro", Some(4321), false, false, Frontend);
pub(crate) const GATSBY: Tool = tool("gatsby", "Gatsby", Some(8000), false, true, Frontend);
pub(crate) const REMIX: Tool = tool("remix", "Remix", Some(3000), true, false, Fullstack);
pub(crate) const VUE_CLI: Tool = tool("vue", "Vue CLI", Some(8080), false, true, Frontend);
pub(crate) const WEBPACK: Tool = tool("webpack", "webpack dev server", Some(8080), false, true, Frontend);
pub(crate) const PARCEL: Tool = tool("parcel", "Parcel", Some(1234), false, false, Frontend);
pub(crate) const DOCUSAURUS: Tool = tool("docusaurus", "Docusaurus", Some(3000), false, true, Frontend);
pub(crate) const STORYBOOK: Tool = tool("storybook", "Storybook", Some(6006), false, true, Frontend);
pub(crate) const ELEVENTY: Tool = tool("eleventy", "Eleventy", Some(8080), false, false, Frontend);
pub(crate) const EXPO: Tool = tool("expo", "Expo", Some(8081), false, true, Frontend);
pub(crate) const WRANGLER: Tool = tool("wrangler", "Wrangler", Some(8787), false, false, Backend);
pub(crate) const NEST: Tool = tool("nest", "NestJS", None, false, false, Backend);
pub(crate) const NODE: Tool = tool("node", "Node.js", None, false, false, Backend);
pub(crate) const DJANGO: Tool = tool("django", "Django", Some(8000), false, false, Backend);
pub(crate) const UVICORN: Tool = tool("uvicorn", "Uvicorn", Some(8000), false, false, Backend);
pub(crate) const FASTAPI_CLI: Tool = tool("fastapi", "FastAPI CLI", Some(8000), false, false, Backend);
pub(crate) const ASGI: Tool = tool("asgi", "ASGI server", Some(8000), false, false, Backend);
pub(crate) const GUNICORN: Tool = tool("gunicorn", "Gunicorn", Some(8000), true, false, Backend);
pub(crate) const FLASK: Tool = tool("flask", "Flask", Some(5000), false, false, Backend);
pub(crate) const STREAMLIT: Tool = tool("streamlit", "Streamlit", Some(8501), false, false, Backend);
pub(crate) const HTTP_SERVER: Tool = tool("http", "python -m http.server", Some(8000), false, false, Backend);
pub(crate) const MKDOCS: Tool = tool("mkdocs", "MkDocs", Some(8000), false, false, Frontend);
pub(crate) const PYTHON: Tool = tool("python", "Python", None, false, false, Backend);
pub(crate) const RAILS: Tool = tool("rails", "Rails", Some(3000), true, true, Backend);
pub(crate) const RACK: Tool = tool("rack", "Rack server", Some(9292), false, false, Backend);
pub(crate) const HUGO: Tool = tool("hugo", "Hugo", Some(1313), false, false, Frontend);
pub(crate) const JEKYLL: Tool = tool("jekyll", "Jekyll", Some(4000), false, false, Frontend);
pub(crate) const GO: Tool = tool("go", "Go", None, false, true, Backend);
pub(crate) const RUST: Tool = tool("rust", "Rust", None, false, true, Backend);
pub(crate) const WORKER: Tool = tool("worker", "worker", None, false, false, Worker);
pub(crate) const WATCHER: Tool = tool("watch", "asset watcher", None, false, false, Watcher);

/// Splits a command line into the commands it runs (at `&&`, `||`, `;`, `&` and `|`),
/// each as words with quotes and escapes removed. Enough to read a script, not to run one.
pub fn commands(line: &str) -> Vec<Vec<String>> {
    let mut out: Vec<Vec<String>> = vec![vec![]];
    let mut word = String::new();
    let mut in_word = false;
    let mut quote: Option<char> = None;
    let mut chars = line.chars().peekable();
    fn flush(out: &mut [Vec<String>], word: &mut String, in_word: &mut bool) {
        if *in_word {
            out.last_mut().expect("never empty").push(std::mem::take(word));
            *in_word = false;
        }
    }
    while let Some(c) = chars.next() {
        if let Some(q) = quote {
            match c {
                c if c == q => quote = None,
                '\\' if q == '"' => word.extend(chars.next()),
                c => word.push(c),
            }
            continue;
        }
        match c {
            '\'' | '"' => {
                quote = Some(c);
                in_word = true;
            }
            '\\' => {
                word.extend(chars.next());
                in_word = true;
            }
            // `2>&1` and `&>file` are redirections, not separators.
            '&' if word.ends_with('>') || chars.peek() == Some(&'>') => {
                word.push(c);
                in_word = true;
            }
            '&' | '|' | ';' => {
                flush(&mut out, &mut word, &mut in_word);
                if c != ';' && chars.peek() == Some(&c) {
                    chars.next();
                }
                if !out.last().expect("never empty").is_empty() {
                    out.push(vec![]);
                }
            }
            c if c.is_whitespace() => flush(&mut out, &mut word, &mut in_word),
            c => {
                word.push(c);
                in_word = true;
            }
        }
    }
    flush(&mut out, &mut word, &mut in_word);
    out.retain(|c| !c.is_empty());
    out
}

/// The file name of a program word: `node_modules/.bin/next` is `next`, `python3.12` is `python`.
pub fn base(word: &str) -> &str {
    let name = word.rsplit(['/', '\\']).next().unwrap_or(word);
    let name = name.strip_suffix(".exe").or_else(|| name.strip_suffix(".cmd")).unwrap_or(name);
    if name.starts_with("python") && name[6..].chars().all(|c| c.is_ascii_digit() || c == '.') {
        return "python";
    }
    name
}

fn assignment(word: &str) -> Option<(&str, &str)> {
    let (k, v) = word.split_once('=')?;
    let ok = k.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    ok.then_some((k, v))
}

/// A command with its leading `VAR=value` words and wrappers (`cross-env`, `npx`,
/// `dotenv --`, `uv run`, `bundle exec`...) taken off.
pub struct Prog<'a> {
    pub env: Vec<(String, String)>,
    /// The program, then its arguments. Empty for a line of assignments only.
    pub args: &'a [String],
}

pub fn program(words: &[String]) -> Prog<'_> {
    let mut env = Vec::new();
    let mut i = 0;
    let skip_flags = |mut i: usize| {
        while words.get(i).is_some_and(|w| w.starts_with('-')) {
            i += 1;
        }
        i
    };
    while let Some(w) = words.get(i) {
        if let Some((k, v)) = assignment(w) {
            env.push((k.to_string(), v.to_string()));
            i += 1;
            continue;
        }
        let next = words.get(i + 1).map(String::as_str);
        i = match (base(w), next) {
            ("env" | "cross-env" | "cross-env-shell" | "exec" | "time" | "nice" | "nohup", _) => skip_flags(i + 1),
            ("npx" | "pnpx" | "bunx", _) => skip_flags(i + 1),
            ("dotenv" | "dotenvx" | "env-cmd", _) => match words[i..].iter().position(|w| w == "--") {
                Some(p) => i + p + 1,
                None => break,
            },
            ("npm" | "pnpm" | "yarn" | "bun", Some("exec" | "dlx" | "x")) => {
                let j = skip_flags(i + 2);
                if words.get(j).is_some_and(|w| w == "--") { j + 1 } else { j }
            }
            ("uv" | "poetry" | "pipenv" | "pdm" | "rye" | "hatch", Some("run")) => skip_flags(i + 2),
            ("bundle", Some("exec")) => i + 2,
            _ => break,
        };
    }
    Prog { env, args: &words[i.min(words.len())..] }
}

fn has(args: &[String], flag: &str) -> bool {
    args.iter().any(|a| a == flag)
}

/// The first argument after the program that is not a flag.
fn first_arg(args: &[String]) -> Option<&str> {
    args.iter().skip(1).map(String::as_str).find(|a| !a.starts_with('-'))
}

/// The dev server or tool a command runs, if it is one PortKeep knows.
pub fn classify(args: &[String]) -> Option<Tool> {
    let prog = base(args.first()?);
    let sub = args.get(1).map(String::as_str);
    let t = match (prog, sub) {
        ("next", Some("start")) => NEXT_START,
        ("next", Some("build" | "lint" | "export" | "info" | "telemetry" | "typegen")) => return None,
        ("next", _) => NEXT,
        ("vite", Some("build" | "optimize")) => return None,
        ("vite", Some("preview")) => VITE_PREVIEW,
        ("vite", _) => VITE,
        ("react-scripts" | "craco" | "react-app-rewired", Some("start")) => CRA,
        ("ng", Some("serve" | "s" | "dev")) => ANGULAR,
        ("nuxt" | "nuxi", Some("dev")) => NUXT,
        ("astro", Some("dev") | None) => ASTRO,
        ("gatsby", Some("develop")) => GATSBY,
        ("remix", Some("dev")) => REMIX,
        ("remix", Some("vite:dev")) => VITE,
        ("vue-cli-service", Some("serve")) => VUE_CLI,
        ("webpack", Some("serve")) | ("webpack-dev-server", _) => WEBPACK,
        ("parcel", Some("build")) => return None,
        ("parcel", _) => PARCEL,
        ("docusaurus", Some("start")) => DOCUSAURUS,
        ("storybook", Some("dev")) | ("start-storybook", _) => STORYBOOK,
        ("eleventy" | "@11ty/eleventy", _) if has(args, "--serve") => ELEVENTY,
        ("wrangler", Some("dev")) => WRANGLER,
        ("expo", Some("start")) => EXPO,
        ("nest", Some("start")) => NEST,
        ("node" | "nodemon" | "tsx" | "ts-node" | "ts-node-dev" | "node-dev" | "bun" | "deno" | "supervisor", _) => {
            // `bun run dev` names a script; `bun run server.ts` and `node server.js` a file.
            let file = args.iter().skip(1).find(|a| !a.starts_with('-') && *a != "run" && *a != "watch")?;
            if !is_source_file(file) && !matches!(prog, "node" | "nodemon") {
                return None;
            }
            NODE
        }
        ("python", _) => return python(args),
        ("uvicorn" | "granian", _) => UVICORN,
        ("hypercorn" | "daphne", _) => ASGI,
        ("gunicorn", _) => GUNICORN,
        ("flask", _) if has(args, "run") => FLASK,
        ("fastapi", Some("dev" | "run")) => FASTAPI_CLI,
        ("streamlit", Some("run")) => STREAMLIT,
        ("mkdocs", Some("serve")) => MKDOCS,
        ("celery" | "rq" | "dramatiq" | "huey_consumer" | "arq" | "sidekiq" | "good_job" | "jobs", _) => WORKER,
        ("rails", Some("server" | "s")) => RAILS,
        ("rails", Some(task)) if task.ends_with(":watch") => WATCHER,
        ("puma" | "rackup", _) => RACK,
        ("hugo", Some("server" | "serve")) => HUGO,
        ("jekyll", Some("serve" | "s")) => JEKYLL,
        ("go", Some("run")) | ("air", _) => GO,
        ("cargo", Some("run" | "watch")) => RUST,
        ("tailwindcss" | "esbuild" | "tsc" | "sass" | "postcss" | "tsup" | "rollup", _)
            if has(args, "--watch") || has(args, "-w") =>
        {
            WATCHER
        }
        _ => return None,
    };
    Some(t)
}

fn is_source_file(w: &str) -> bool {
    [".js", ".mjs", ".cjs", ".ts", ".mts", ".cts", ".jsx", ".tsx"].iter().any(|e| w.ends_with(e))
}

fn python(args: &[String]) -> Option<Tool> {
    if let Some(i) = args.iter().position(|a| a == "-m") {
        let rest = &args[i + 1..];
        return match rest.first().map(String::as_str)? {
            "uvicorn" | "granian" => Some(UVICORN),
            "hypercorn" | "daphne" => Some(ASGI),
            "gunicorn" => Some(GUNICORN),
            "flask" if has(rest, "run") => Some(FLASK),
            "fastapi" => Some(FASTAPI_CLI),
            "streamlit" => Some(STREAMLIT),
            "http.server" => Some(HTTP_SERVER),
            "django" if has(rest, "runserver") => Some(DJANGO),
            "celery" | "rq" | "dramatiq" | "arq" => Some(WORKER),
            "mkdocs" if has(rest, "serve") => Some(MKDOCS),
            _ => None,
        };
    }
    let file = first_arg(args)?;
    if base(file) == "manage.py" {
        return has(args, "runserver").then_some(DJANGO);
    }
    file.ends_with(".py").then_some(PYTHON)
}

fn parse_port(s: &str) -> Option<u16> {
    s.parse::<u16>().ok().filter(|p| *p > 0)
}

/// `host:port`, `:port` or `port`.
fn port_of_addr(s: &str) -> Option<u16> {
    parse_port(s.rsplit(':').next()?)
}

/// What a command says about its port.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PortIn {
    /// Given on the command line (`--port 3001`, `PORT=3001`, `runserver 8001`).
    Fixed(u16),
    /// Taken from the environment (`$PORT`).
    FromEnv,
    Unknown,
}

/// The port a command line gives its server.
pub fn port_in(prog: &Prog, tool: Option<&Tool>) -> PortIn {
    let args = prog.args;
    let value = |i: usize| args.get(i + 1).map(String::as_str);
    for (i, a) in args.iter().enumerate() {
        let found = match a.as_str() {
            "--port" | "--server.port" | "--http-port" | "--listen" | "-l" | "-p" => value(i).and_then(parse_port),
            "--bind" | "-b" => value(i).and_then(port_of_addr),
            _ => ["--port=", "--server.port=", "-p=", "--listen="]
                .iter()
                .find_map(|f| a.strip_prefix(f))
                .and_then(parse_port)
                .or_else(|| a.strip_prefix("--bind=").and_then(port_of_addr)),
        };
        if let Some(p) = found {
            return PortIn::Fixed(p);
        }
    }
    // Positional ports: `manage.py runserver 0.0.0.0:8001`, `-m http.server 8001`.
    let positional = |after: &str| {
        let i = args.iter().position(|a| a == after)?;
        args.get(i + 1).filter(|a| !a.starts_with('-')).and_then(|a| port_of_addr(a))
    };
    let pos = match tool.map(|t| t.id) {
        Some("django") => positional("runserver"),
        Some("http") => positional("http.server"),
        _ => None,
    };
    if let Some(p) = pos {
        return PortIn::Fixed(p);
    }
    if let Some((_, v)) = prog.env.iter().rev().find(|(k, _)| k == "PORT")
        && let Some(p) = parse_port(v)
    {
        return PortIn::Fixed(p);
    }
    if args.iter().any(|a| a.contains("$PORT") || a.contains("${PORT")) {
        return PortIn::FromEnv;
    }
    PortIn::Unknown
}

/// The script a package-manager call runs: `npm run dev`, `pnpm dev`, `yarn dev` and
/// `bun run dev` all give `dev`.
pub fn script_call(words: &[String]) -> Option<&str> {
    let pm = base(words.first()?);
    let rest: Vec<&str> = words[1..].iter().map(String::as_str).filter(|w| !w.starts_with('-')).collect();
    match (pm, rest.as_slice()) {
        ("npm" | "pnpm" | "yarn" | "bun", ["run" | "run-script", s, ..]) => Some(s),
        ("pnpm" | "yarn", [s, ..]) if !matches!(*s, "install" | "add" | "exec" | "dlx" | "build" | "test") => Some(s),
        ("npm", ["start"]) => Some("start"),
        _ => None,
    }
}

/// The first source file a Node command runs (`node --watch src/server.js`).
pub fn node_entry(args: &[String]) -> Option<&str> {
    args.iter().skip(1).map(String::as_str).find(|a| is_source_file(a))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(s: &str) -> Vec<Vec<String>> {
        commands(s)
    }

    #[test]
    fn splits_commands_and_keeps_redirections() {
        assert_eq!(w("prisma generate && next dev -p 3001"), [vec!["prisma", "generate"], vec!["next", "dev", "-p", "3001"]]);
        assert_eq!(w("node server.js 2>&1 | pino-pretty"), [vec!["node", "server.js", "2>&1"], vec!["pino-pretty"]]);
        assert_eq!(w(r#"cross-env PORT="4000" node 'my app.js'"#), [vec!["cross-env", "PORT=4000", "node", "my app.js"]]);
        assert_eq!(w("a & b; c"), [vec!["a"], vec!["b"], vec!["c"]]);
    }

    #[test]
    fn strips_wrappers_and_reads_ports() {
        let c = &w("cross-env NODE_ENV=development PORT=4001 next dev")[0];
        let p = program(c);
        assert_eq!(p.args[0], "next");
        assert_eq!(classify(p.args).unwrap().id, "next");
        assert_eq!(port_in(&p, None), PortIn::Fixed(4001));

        let c = &w("uv run python manage.py runserver 0.0.0.0:8001")[0];
        let p = program(c);
        let t = classify(p.args).unwrap();
        assert_eq!((t.id, port_in(&p, Some(&t))), ("django", PortIn::Fixed(8001)));

        let c = &w("gunicorn shop.wsgi --bind 0.0.0.0:$PORT")[0];
        let p = program(c);
        assert_eq!(port_in(&p, classify(p.args).as_ref()), PortIn::FromEnv);

        let c = &w("vite --port=5180 --host")[0];
        assert_eq!(port_in(&program(c), None), PortIn::Fixed(5180));
        // `tsc -p tsconfig.json` is not a port.
        let c = &w("tsc -p tsconfig.json --watch")[0];
        assert_eq!(port_in(&program(c), None), PortIn::Unknown);
        assert_eq!(classify(program(c).args).unwrap().role, Role::Watcher);
    }

    #[test]
    fn recognises_script_calls_and_entries() {
        assert_eq!(script_call(&w("pnpm run dev:web")[0]), Some("dev:web"));
        assert_eq!(script_call(&w("yarn start")[0]), Some("start"));
        assert_eq!(script_call(&w("npm install")[0]), None);
        assert_eq!(node_entry(&w("node --watch src/server.mjs")[0]), Some("src/server.mjs"));
        assert!(classify(&w("bun run dev")[0]).is_none());
        assert_eq!(base("/x/.venv/bin/python3.12"), "python");
    }
}
