//! Works out how to build and start an app from the files in its folder, so
//! most apps deploy with no configuration. A `Dockerfile` always wins.

use std::path::Path;

#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    /// `dockerfile`, `node`, `python`, `rust`, `go`, `ruby`, `deno`, `static`
    /// or `custom`.
    pub kind: String,
    pub install: Option<String>,
    pub build: Option<String>,
    /// `None` for a static site (served by freeway itself) or a user Dockerfile.
    pub start: Option<String>,
    /// A generated Dockerfile. `None` means: use the app's own Dockerfile.
    pub dockerfile: Option<String>,
}

fn has(dir: &Path, file: &str) -> bool {
    dir.join(file).is_file()
}

/// What is used when an app does not say which version it needs, or says one
/// that this satisfies.
const NODE: u32 = 24;
const PYTHON: u32 = 13; // 3.13
const GO: u32 = 27; // 1.27
const RUBY: &str = "3.4";

fn read(dir: &Path, file: &str) -> Option<String> {
    std::fs::read_to_string(dir.join(file)).ok()
}

/// The version to use for a requirement such as `>=18 <21`, `^20.1`, `20.x` or
/// `18 || 20`: the default if it fits, and else the newest that is asked for.
/// Only one part of a version counts, the `nth`: the first for Node, the
/// second for Python. The answer is a number, so nothing an app writes there
/// can get into a Dockerfile.
fn version(asked: &str, nth: usize, default: u32) -> u32 {
    let one = |asked: &str| {
        let (mut exact, mut least, mut most) = (None, 0, u32::MAX);
        let mut rest = asked;
        while let Some(at) = rest.find(|c: char| c.is_ascii_digit()) {
            let before = rest[..at].trim_end().trim_end_matches('v').trim_end();
            let end = rest[at..]
                .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '*')))
                .map_or(rest.len(), |n| at + n);
            let parts: Vec<&str> = rest[at..end].split('.').collect();
            rest = &rest[end..];
            let Some(n) = parts.get(nth).and_then(|p| p.parse::<u32>().ok()) else {
                continue;
            };
            let nothing_after = parts[nth + 1..].iter().all(|p| *p == "0");
            if before.ends_with("!=") {
            } else if before.ends_with(">=") || before.ends_with('>') {
                least = n;
            } else if before.ends_with("<=") {
                most = n;
            } else if before.ends_with('<') {
                most = if nothing_after {
                    n.saturating_sub(1)
                } else {
                    n
                };
            } else if before.ends_with("~=") && parts.len() == nth + 1 {
                least = n; // Python: this or any later one.
            } else {
                exact = Some(n);
            }
        }
        exact.unwrap_or_else(|| default.max(least).min(most))
    };
    asked.split("||").map(one).max().unwrap_or(default)
}

fn node_version(dir: &Path, pkg: &serde_json::Value) -> u32 {
    let asked = [".node-version", ".nvmrc"]
        .iter()
        .find_map(|f| read(dir, f))
        .or_else(|| pkg["engines"]["node"].as_str().map(str::to_string));
    version(&asked.unwrap_or_default(), 0, NODE)
}

fn python_version(dir: &Path) -> u32 {
    let asked = [".python-version", "runtime.txt"]
        .iter()
        .find_map(|f| read(dir, f))
        .or_else(|| {
            let project: toml::Table = read(dir, "pyproject.toml")?.parse().ok()?;
            let asked = project.get("project")?.get("requires-python")?;
            asked.as_str().map(str::to_string)
        });
    version(&asked.unwrap_or_default(), 1, PYTHON)
}

/// A newer Go builds what was written for an older one, not the reverse.
fn go_version(dir: &Path) -> u32 {
    let text = read(dir, "go.mod").unwrap_or_default();
    let asked = text.lines().filter_map(|l| {
        let l = l.trim();
        let at = l.strip_prefix("go ").or(l.strip_prefix("toolchain go"))?;
        at.trim().split('.').nth(1)?.parse().ok()
    });
    asked.max().unwrap_or(0).max(GO)
}

/// Bundler refuses any other version than the one a Gemfile names, so it is
/// used to the last digit.
fn ruby_version(dir: &Path) -> String {
    let asked = read(dir, ".ruby-version").or_else(|| {
        let gemfile = read(dir, "Gemfile")?;
        let line = gemfile
            .lines()
            .find_map(|l| l.trim().strip_prefix("ruby "))?;
        line.split(['"', '\'']).nth(1).map(str::to_string)
    });
    let asked = asked.unwrap_or_default();
    let asked = asked.trim().trim_start_matches("ruby-");
    let (loose, asked) = match asked.strip_prefix("~>") {
        Some(rest) => (true, rest.trim()),
        None => (false, asked),
    };
    let parts: Vec<&str> = asked.split('.').collect();
    let plain = |p: &&str| !p.is_empty() && p.len() < 4 && p.bytes().all(|b| b.is_ascii_digit());
    if !(2..=3).contains(&parts.len()) || !parts.iter().all(plain) {
        return RUBY.into();
    }
    parts[..if loose { 2 } else { parts.len() }].join(".")
}

fn first_of(dir: &Path, files: &[&str]) -> Option<String> {
    let found = files.iter().find(|f| has(dir, f));
    found.map(|f| f.to_string())
}

/// The `web:` line of a Procfile, if there is one.
fn procfile_web(dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(dir.join("Procfile")).ok()?;
    text.lines()
        .find_map(|l| l.trim().strip_prefix("web:"))
        .map(|c| c.trim().to_string())
        .filter(|c| !c.is_empty())
}

fn one_line(s: &str) -> bool {
    !s.bytes().any(|b| matches!(b, b'\n' | b'\r' | 0))
}

fn render(
    base: &str,
    install: Option<&str>,
    build: Option<&str>,
    start: &str,
    env: &[&str],
) -> String {
    let mut d = format!("FROM {base}\nWORKDIR /app\nCOPY . .\n");
    for step in [install, build].into_iter().flatten() {
        d.push_str(&format!("RUN {step}\n"));
    }
    for e in env {
        d.push_str(&format!("ENV {e}\n"));
    }
    d.push_str(&format!("CMD {start}\n"));
    d
}

const RAILS_ASSETS: &str = "bundle exec rails assets:precompile";

const NO_START: &str = "could not work out how to start this app: set a start command \
                        (`freeway set --start \"...\"`), or add a Procfile or a Dockerfile";

#[allow(clippy::type_complexity)]
pub fn detect(
    dir: &Path,
    start_override: Option<&str>,
    build_override: Option<&str>,
) -> Result<Plan, String> {
    let custom_start = start_override
        .map(str::to_string)
        .or_else(|| procfile_web(dir));
    let pick_build = |detected: Option<String>| build_override.map(str::to_string).or(detected);

    if has(dir, "Dockerfile") {
        return Ok(Plan {
            kind: "dockerfile".into(),
            install: None,
            build: None,
            start: start_override.map(str::to_string),
            dockerfile: None,
        });
    }

    let (kind, base, install, build, start, env): (
        &str,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        Vec<&str>,
    ) = if has(dir, "Gemfile")
        && (has(dir, "config.ru") || has(dir, "config/application.rb") || !has(dir, "package.json"))
    {
        // Before Node: a Rails app often has a package.json for its scripts,
        // and a Node app can have a Gemfile for a tool.
        let rails = has(dir, "config/application.rb");
        let puma = read(dir, "Gemfile").is_some_and(|g| g.contains("puma"));
        let start = if rails {
            Some("bundle exec rails server -b 0.0.0.0 -p ${PORT:-8080}".to_string())
        } else if has(dir, "config.ru") && puma {
            Some("bundle exec puma -b tcp://0.0.0.0:${PORT:-8080}".to_string())
        } else if has(dir, "config.ru") {
            Some("bundle exec rackup -o 0.0.0.0 -p ${PORT:-8080}".to_string())
        } else {
            first_of(dir, &["main.rb", "app.rb", "server.rb"])
                .map(|f| format!("bundle exec ruby {f}"))
        };
        (
            "ruby",
            format!("ruby:{}", ruby_version(dir)),
            Some("bundle install".to_string()),
            (rails && dir.join("app/assets").is_dir()).then(|| RAILS_ASSETS.to_string()),
            start,
            vec![
                "RACK_ENV=production",
                "RAILS_ENV=production",
                "RAILS_LOG_TO_STDOUT=1",
                "RAILS_SERVE_STATIC_FILES=1",
            ],
        )
    } else if has(dir, "package.json") {
        let pkg: serde_json::Value = std::fs::read_to_string(dir.join("package.json"))
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        let script = |n: &str| pkg["scripts"][n].as_str().is_some();
        let node = node_version(dir, &pkg);
        // Node 25 and later come without it.
        let corepack = if node < 25 {
            "corepack enable"
        } else {
            "npm install -g corepack && corepack enable"
        };
        let install = if has(dir, "pnpm-lock.yaml") {
            format!("{corepack} && pnpm install --frozen-lockfile")
        } else if has(dir, "yarn.lock") {
            format!("{corepack} && yarn install --frozen-lockfile")
        } else if has(dir, "package-lock.json") {
            "npm ci".to_string()
        } else {
            "npm install".to_string()
        };
        let start = if script("start") {
            Some("npm start".to_string())
        } else if let Some(main) = pkg["main"].as_str() {
            Some(format!("node {main}"))
        } else {
            first_of(dir, &["server.js", "index.js", "app.js"]).map(|f| format!("node {f}"))
        };
        let build = script("build").then(|| "npm run build".to_string());
        (
            "node",
            format!("node:{node}-slim"),
            Some(install),
            build,
            start,
            vec!["NODE_ENV=production"],
        )
    } else if has(dir, "requirements.txt") || has(dir, "pyproject.toml") {
        let install = if has(dir, "requirements.txt") {
            "pip install --no-cache-dir -r requirements.txt"
        } else {
            "pip install --no-cache-dir ."
        };
        let start =
            first_of(dir, &["main.py", "app.py", "server.py"]).map(|f| format!("python {f}"));
        (
            "python",
            format!("python:3.{}-slim", python_version(dir)),
            Some(install.to_string()),
            None,
            start,
            vec!["PYTHONUNBUFFERED=1"],
        )
    } else if has(dir, "Cargo.toml") {
        let name = std::fs::read_to_string(dir.join("Cargo.toml"))
            .ok()
            .and_then(|t| {
                t.lines().find_map(|l| {
                    let (k, v) = l.split_once('=')?;
                    (k.trim() == "name").then(|| v.trim().trim_matches('"').to_string())
                })
            })
            .unwrap_or_else(|| "app".into());
        (
            "rust",
            "rust:1-slim".to_string(),
            None,
            Some("cargo build --release".to_string()),
            Some(format!("./target/release/{name}")),
            vec![],
        )
    } else if has(dir, "go.mod") {
        (
            "go",
            format!("golang:1.{}", go_version(dir)),
            None,
            Some("go build -o app .".to_string()),
            Some("./app".to_string()),
            vec![],
        )
    } else if let Some(config) = read(dir, "deno.json").or_else(|| read(dir, "deno.jsonc")) {
        // Whole lines of comment are left out; what is more than that is not
        // understood, and the file names below then decide.
        let plain: Vec<&str> = config
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect();
        let config: serde_json::Value = serde_json::from_str(&plain.join("\n")).unwrap_or_default();
        let task = |n: &str| !config["tasks"][n].is_null();
        let main = first_of(
            dir,
            &["main.ts", "main.js", "server.ts", "index.ts", "mod.ts"],
        );
        let start = if task("start") {
            Some("deno task start".to_string())
        } else {
            main.as_ref().map(|f| format!("deno run -A {f}"))
        };
        (
            "deno",
            "denoland/deno:debian".to_string(),
            Some(match &main {
                Some(f) => format!("deno install --entrypoint {f}"),
                None => "deno install".to_string(),
            }),
            task("build").then(|| "deno task build".to_string()),
            start,
            vec![],
        )
    } else if has(dir, "index.html") {
        let start = custom_start.clone();
        if let Some(s) = &start {
            if !one_line(s) {
                return Err("the start command must be a single line".into());
            }
        }
        let cmd = start
            .clone()
            .unwrap_or_else(|| "httpd -f -p ${PORT:-8080} -h /app".into());
        return Ok(Plan {
            kind: "static".into(),
            install: None,
            build: pick_build(None),
            // A static site serves every file it holds, so hidden files
            // (.env, .git and the like) are removed from the image first.
            dockerfile: Some(
                render("busybox:1.36", None, pick_build(None).as_deref(), &cmd, &[]).replacen(
                    "COPY . .\n",
                    "COPY . .\nRUN find /app -mindepth 1 -name '.*' -prune -exec rm -rf {} +\n",
                    1,
                ),
            ),
            start,
        });
    } else if let Some(start) = custom_start.clone() {
        return Ok(Plan {
            kind: "custom".into(),
            install: None,
            build: pick_build(None),
            start: Some(start),
            dockerfile: None,
        });
    } else {
        return Err(
            "could not tell what kind of app this is: expected a Dockerfile, package.json, \
                 requirements.txt, pyproject.toml, Cargo.toml, go.mod, Gemfile, deno.json or \
                 index.html"
                .into(),
        );
    };

    let start = custom_start.or(start).ok_or(NO_START)?;
    let build = pick_build(build);
    for cmd in [Some(&start), build.as_ref(), install.as_ref()]
        .into_iter()
        .flatten()
    {
        if !one_line(cmd) {
            return Err("build and start commands must each be a single line".into());
        }
    }
    let dockerfile = render(&base, install.as_deref(), build.as_deref(), &start, &env);
    Ok(Plan {
        kind: kind.into(),
        // Rails wants its secret even to build this. A stand-in is given to
        // that one step, and is not there when the app runs.
        dockerfile: Some(dockerfile.replace(
            &format!("RUN {RAILS_ASSETS}\n"),
            &format!("RUN SECRET_KEY_BASE_DUMMY=1 RAILS_ENV=production {RAILS_ASSETS}\n"),
        )),
        install,
        build,
        start: Some(start),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn dir(files: &[(&str, &str)]) -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        for (name, body) in files {
            fs::write(d.path().join(name), body).unwrap();
        }
        d
    }

    #[test]
    fn dockerfile_wins() {
        let d = dir(&[("Dockerfile", "FROM scratch"), ("package.json", "{}")]);
        let p = detect(d.path(), None, None).unwrap();
        assert_eq!(p.kind, "dockerfile");
        assert!(p.dockerfile.is_none());
    }

    #[test]
    fn node_with_scripts() {
        let d = dir(&[
            (
                "package.json",
                r#"{"scripts":{"start":"node s.js","build":"tsc"}}"#,
            ),
            ("package-lock.json", "{}"),
        ]);
        let p = detect(d.path(), None, None).unwrap();
        assert_eq!(p.kind, "node");
        assert_eq!(p.install.as_deref(), Some("npm ci"));
        assert_eq!(p.build.as_deref(), Some("npm run build"));
        assert_eq!(p.start.as_deref(), Some("npm start"));
        let df = p.dockerfile.unwrap();
        assert!(df.contains("RUN npm ci\nRUN npm run build\n"));
        assert!(df.ends_with("CMD npm start\n"));
    }

    #[test]
    fn node_falls_back_to_main_then_known_files() {
        let d = dir(&[("package.json", r#"{"main":"src/x.js"}"#)]);
        assert_eq!(
            detect(d.path(), None, None).unwrap().start.as_deref(),
            Some("node src/x.js")
        );
        let d = dir(&[("package.json", "{}"), ("index.js", "")]);
        assert_eq!(
            detect(d.path(), None, None).unwrap().start.as_deref(),
            Some("node index.js")
        );
        let d = dir(&[("package.json", "not json")]);
        assert!(detect(d.path(), None, None).unwrap_err().contains("start"));
    }

    #[test]
    fn python_rust_go() {
        let d = dir(&[("requirements.txt", "flask"), ("app.py", "")]);
        let p = detect(d.path(), None, None).unwrap();
        assert_eq!(
            (p.kind.as_str(), p.start.as_deref()),
            ("python", Some("python app.py"))
        );

        let d = dir(&[(
            "Cargo.toml",
            "[package]\nname = \"api\"\nversion = \"0.1.0\"",
        )]);
        let p = detect(d.path(), None, None).unwrap();
        assert_eq!(
            (p.kind.as_str(), p.start.as_deref()),
            ("rust", Some("./target/release/api"))
        );

        let d = dir(&[("go.mod", "module x")]);
        assert_eq!(detect(d.path(), None, None).unwrap().kind, "go");
    }

    #[test]
    fn a_version_is_read_from_what_an_app_asks_for() {
        for (asked, wanted) in [
            ("", 24),
            ("*", 24),
            ("lts/*", 24),
            ("20", 20),
            ("v20.11.1\n", 20),
            ("20.x", 20),
            ("^20.1.0", 20),
            ("~18", 18),
            (">=18", 24),
            (">= 18.0.0", 24),
            (">=26", 26),
            (">=18 <21", 20),
            (">=18.0.0 <21.0.0", 20),
            ("<=22", 22),
            ("<22.5", 22),
            ("18 || 20 || 22", 22),
            ("^18 || >=20", 24),
            ("18 - 20", 20),
            ("20\nRUN evil", 20),
            ("99999999999999999999", 24),
        ] {
            assert_eq!(version(asked, 0, 24), wanted, "{asked:?}");
        }
        for (asked, wanted) in [
            ("3", 13),
            ("3.11", 11),
            ("python-3.11.4", 11),
            (">=3.9", 13),
            (">=3.10,<3.13", 12),
            (">=3.9,<4", 13),
            (">=3.9,!=3.9.1", 13),
            ("~=3.11", 13),
            ("~=3.11.2", 11),
            ("==3.12.*", 12),
            (">3.13", 13),
        ] {
            assert_eq!(version(asked, 1, 13), wanted, "{asked:?}");
        }
    }

    #[test]
    fn each_language_is_built_with_the_version_the_app_names() {
        let base = |files: &[(&str, &str)]| {
            let made = detect(dir(files).path(), Some("run"), None).unwrap();
            let text = made.dockerfile.unwrap();
            let first = text.lines().next().unwrap();
            first.strip_prefix("FROM ").unwrap().to_string()
        };
        let node = r#"{"engines":{"node":">=20 <23"}}"#;
        assert_eq!(base(&[("package.json", "{}")]), "node:24-slim");
        assert_eq!(base(&[("package.json", node)]), "node:22-slim");
        assert_eq!(
            base(&[("package.json", node), (".nvmrc", "v20\n")]),
            "node:20-slim"
        );
        let new = [
            ("package.json", "{}"),
            (".node-version", "26"),
            ("yarn.lock", ""),
        ];
        assert_eq!(base(&new), "node:26-slim");
        let install = |files| {
            detect(dir(files).path(), Some("run"), None)
                .unwrap()
                .install
        };
        assert!(install(&new).unwrap().contains("install -g corepack"));
        assert!(!install(&[("package.json", "{}"), ("yarn.lock", "")])
            .unwrap()
            .contains("-g"));

        let py = "[project]\nname = \"a\"\nrequires-python = \">=3.14\"\n";
        assert_eq!(base(&[("requirements.txt", "")]), "python:3.13-slim");
        assert_eq!(base(&[("pyproject.toml", py)]), "python:3.14-slim");
        assert_eq!(
            base(&[("requirements.txt", ""), (".python-version", "3.11.4")]),
            "python:3.11-slim"
        );

        assert_eq!(
            base(&[("go.mod", "module x\n\ngo 1.21.3\n")]),
            "golang:1.27"
        );
        assert_eq!(base(&[("go.mod", "module x\ngo 1.28\n")]), "golang:1.28");
        let later = "module x\ngo 1.21\ntoolchain go1.29.1\n";
        assert_eq!(base(&[("go.mod", later)]), "golang:1.29");

        for (gemfile, file, wanted) in [
            ("", None, "ruby:3.4"),
            ("ruby \"3.3.6\"\n", None, "ruby:3.3.6"),
            ("  ruby '~> 3.2.1'\n", None, "ruby:3.2"),
            ("ruby \">= 3.1\"\n", None, "ruby:3.4"),
            (
                "ruby file: \".ruby-version\"\n",
                Some("ruby-3.3.1\n"),
                "ruby:3.3.1",
            ),
            ("", Some("3.4\nRUN evil"), "ruby:3.4"),
            ("", Some("jruby-9.4"), "ruby:3.4"),
        ] {
            let mut files = vec![("Gemfile", gemfile)];
            files.extend(file.map(|f| (".ruby-version", f)));
            assert_eq!(base(&files), wanted, "{gemfile:?} {file:?}");
        }
    }

    #[test]
    fn ruby_and_deno() {
        let plan = |files: &[(&str, &str)]| detect(dir(files).path(), None, None).unwrap();
        let start = |files: &[(&str, &str)]| plan(files).start.unwrap();
        let p = plan(&[("Gemfile", "gem \"puma\""), ("config.ru", "")]);
        assert_eq!((p.kind.as_str(), p.build), ("ruby", None));
        assert!(p.start.unwrap().starts_with("bundle exec puma -b tcp://"));
        assert!(start(&[("Gemfile", ""), ("config.ru", "")]).contains("rackup"));
        assert_eq!(
            start(&[("Gemfile", ""), ("app.rb", "")]),
            "bundle exec ruby app.rb"
        );
        // A tool's Gemfile does not make a Node app a Ruby one.
        let mixed = [("Gemfile", ""), ("package.json", r#"{"main":"x.js"}"#)];
        assert_eq!(plan(&mixed).kind, "node");

        let d = dir(&[("Gemfile", ""), ("package.json", "{}")]);
        fs::create_dir_all(d.path().join("app/assets")).unwrap();
        fs::create_dir_all(d.path().join("config")).unwrap();
        fs::write(d.path().join("config/application.rb"), "").unwrap();
        let p = detect(d.path(), None, None).unwrap();
        assert!(p.start.unwrap().contains("rails server"));
        let text = p.dockerfile.unwrap();
        assert!(text.contains("RUN SECRET_KEY_BASE_DUMMY=1 RAILS_ENV=production bundle"));
        assert!(!text.contains("ENV SECRET"), "{text}");

        let p = plan(&[("deno.json", "{}"), ("main.ts", "")]);
        assert_eq!(p.kind, "deno");
        assert_eq!(
            p.install.as_deref(),
            Some("deno install --entrypoint main.ts")
        );
        assert_eq!(p.start.as_deref(), Some("deno run -A main.ts"));
        let tasks = "{\n  // how it runs\n  \"tasks\": {\"start\": \"x\", \"build\": \"y\"}\n}";
        let p = plan(&[("deno.jsonc", tasks)]);
        assert_eq!(p.start.as_deref(), Some("deno task start"));
        assert_eq!(p.build.as_deref(), Some("deno task build"));
        assert_eq!(p.install.as_deref(), Some("deno install"));
        assert!(detect(dir(&[("deno.json", "{}")]).path(), None, None).is_err());
    }

    #[test]
    fn static_site_has_no_start_command() {
        let d = dir(&[("index.html", "<h1>hi</h1>")]);
        let p = detect(d.path(), None, None).unwrap();
        assert_eq!(p.kind, "static");
        assert!(p.start.is_none());
        let dockerfile = p.dockerfile.unwrap();
        assert!(dockerfile.contains("httpd"));
        assert!(
            dockerfile.contains(
                "COPY . .\nRUN find /app -mindepth 1 -name '.*' -prune -exec rm -rf {} +\n"
            ),
            "hidden files must be removed before the site is served: {dockerfile}"
        );
    }

    #[test]
    fn overrides_and_procfile() {
        let d = dir(&[
            ("package.json", r#"{"scripts":{"start":"x"}}"#),
            ("Procfile", "worker: w\nweb: node web.js\n"),
        ]);
        assert_eq!(
            detect(d.path(), None, None).unwrap().start.as_deref(),
            Some("node web.js")
        );
        let p = detect(d.path(), Some("node other.js"), Some("make")).unwrap();
        assert_eq!(p.start.as_deref(), Some("node other.js"));
        assert_eq!(p.build.as_deref(), Some("make"));
    }

    #[test]
    fn unknown_app_needs_a_start_command() {
        let d = dir(&[("notes.txt", "")]);
        assert!(detect(d.path(), None, None).is_err());
        assert_eq!(
            detect(d.path(), Some("./run"), None).unwrap().kind,
            "custom"
        );
    }

    #[test]
    fn commands_cannot_add_dockerfile_lines() {
        let d = dir(&[("package.json", "{}")]);
        assert!(detect(d.path(), Some("x\nRUN evil"), None).is_err());
        let d = dir(&[("index.html", "")]);
        assert!(detect(d.path(), Some("x\nRUN evil"), None).is_err());
    }
}
