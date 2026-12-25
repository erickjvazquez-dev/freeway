//! Works out how to build and start an app from the files in its folder, so
//! most apps deploy with no configuration. A `Dockerfile` always wins.

use std::path::Path;

#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    /// `dockerfile`, `node`, `python`, `rust`, `go`, `static` or `custom`.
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
        &str,
        Option<String>,
        Option<String>,
        Option<String>,
        Vec<&str>,
    ) = if has(dir, "package.json") {
        let pkg: serde_json::Value = std::fs::read_to_string(dir.join("package.json"))
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        let script = |n: &str| pkg["scripts"][n].as_str().is_some();
        let install = if has(dir, "pnpm-lock.yaml") {
            "corepack enable && pnpm install --frozen-lockfile"
        } else if has(dir, "yarn.lock") {
            "corepack enable && yarn install --frozen-lockfile"
        } else if has(dir, "package-lock.json") {
            "npm ci"
        } else {
            "npm install"
        };
        let start = if script("start") {
            Some("npm start".to_string())
        } else if let Some(main) = pkg["main"].as_str() {
            Some(format!("node {main}"))
        } else {
            ["server.js", "index.js", "app.js"]
                .iter()
                .find(|f| has(dir, f))
                .map(|f| format!("node {f}"))
        };
        let build = script("build").then(|| "npm run build".to_string());
        (
            "node",
            "node:22-slim",
            Some(install.to_string()),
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
        let start = ["main.py", "app.py", "server.py"]
            .iter()
            .find(|f| has(dir, f))
            .map(|f| format!("python {f}"));
        (
            "python",
            "python:3.12-slim",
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
            "rust:1-slim",
            None,
            Some("cargo build --release".to_string()),
            Some(format!("./target/release/{name}")),
            vec![],
        )
    } else if has(dir, "go.mod") {
        (
            "go",
            "golang:1.23",
            None,
            Some("go build -o app .".to_string()),
            Some("./app".to_string()),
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
                 requirements.txt, pyproject.toml, Cargo.toml, go.mod or index.html"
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
    Ok(Plan {
        kind: kind.into(),
        dockerfile: Some(render(
            base,
            install.as_deref(),
            build.as_deref(),
            &start,
            &env,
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
