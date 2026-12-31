//! Settings an app carries in its own files, used when the service has none of
//! its own: the port a `Dockerfile` exposes, and the health check a Railway
//! project declares in `railway.toml` or `railway.json`. A project that
//! already deploys on Railway then deploys here without retyping them.

use serde::{Deserialize, Serialize};
use std::path::Path;

/// The longest health-check wait an app's own file may ask for.
pub const MAX_HEALTH_TIMEOUT: u64 = 3600;

/// What the app's files say. A setting on the service always wins over these.
#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
pub struct Derived {
    /// The port the app listens on inside its container.
    pub port: Option<u16>,
    pub healthcheck_path: Option<String>,
    /// Seconds the app gets to pass its health check.
    pub healthcheck_timeout: Option<u64>,
    /// The command that starts the app, in place of the image's own.
    #[serde(default)]
    pub start_command: Option<String>,
    /// A command run in the new build before it takes over, such as a
    /// database migration. If it fails, the deployment does.
    #[serde(default)]
    pub pre_deploy: Option<String>,
    /// Paths that matter to the running app, as gitignore-style patterns. A
    /// new commit that changes none of them is not deployed. Empty: every
    /// commit is.
    #[serde(default)]
    pub watch_patterns: Vec<String>,
    /// The command that builds the app.
    #[serde(default)]
    pub build_command: Option<String>,
    /// The app's Dockerfile, when it is not `Dockerfile`.
    #[serde(default)]
    pub dockerfile: Option<String>,
    /// `never`, for an app that is not started again when it ends.
    #[serde(default)]
    pub restart: Option<String>,
}

/// The most watch patterns taken from an app's file, and their longest length.
const MAX_WATCH_PATTERNS: usize = 200;
const MAX_WATCH_PATTERN_LEN: usize = 300;

/// True if any of the changed paths matches the watch patterns.
/// Patterns are read as in a `.gitignore` at the top of the repository.
pub fn touches_watched(patterns: &[String], changed: &[String]) -> bool {
    let mut builder = ignore::gitignore::GitignoreBuilder::new("/");
    for pattern in patterns {
        // A pattern that cannot be read is left out; the others still count.
        let _ = builder.add_line(None, pattern);
    }
    let Ok(watched) = builder.build() else {
        return true;
    };
    changed.iter().any(|path| {
        watched
            .matched_path_or_any_parents(std::path::Path::new("/").join(path), false)
            .is_ignore()
    })
}

impl Derived {
    pub fn is_empty(&self) -> bool {
        *self == Derived::default()
    }
}

/// Read the app's own settings from its folder. The second value holds one
/// line per setting found, and per file that could not be read, for the log.
/// `dockerfile` is the one the service names, if it does.
pub fn read(dir: &Path, dockerfile: Option<&str>) -> (Derived, Vec<String>) {
    let mut found = Derived::default();
    let mut notes = Vec::new();

    for file in ["railway.toml", "railway.json"] {
        let Ok(text) = std::fs::read_to_string(dir.join(file)) else {
            continue;
        };
        let parsed: Result<serde_json::Value, String> = if file.ends_with(".toml") {
            toml::from_str(&text).map_err(|e| e.to_string())
        } else {
            serde_json::from_str(&text).map_err(|e| e.to_string())
        };
        let config = match parsed {
            Ok(config) => config,
            Err(e) => {
                let first = e.lines().next().unwrap_or_default().to_string();
                notes.push(format!("{file} could not be read and is ignored: {first}"));
                continue;
            }
        };
        let deploy = &config["deploy"];
        if let Some(path) = deploy["healthcheckPath"].as_str() {
            // Only a plain path: this ends up in a request the server makes.
            if crate::validate::http_path(path).is_ok() {
                found.healthcheck_path = Some(path.to_string());
                notes.push(format!("health check on {path} ({file})"));
            } else {
                notes.push(format!(
                    "the health check path in {file} is not usable and is ignored"
                ));
            }
        }
        // "on_failure" is what Railway has when nothing is said, so it is not
        // taken for a wish: an app that ends is started again, as always.
        let policy = deploy["restartPolicyType"].as_str().unwrap_or_default();
        if policy.eq_ignore_ascii_case("never") {
            found.restart = Some("never".into());
            notes.push(format!("not started again when it ends ({file})"));
        }
        if let Some(start) = deploy["startCommand"].as_str() {
            if crate::validate::command(start).is_ok() {
                found.start_command = Some(start.to_string());
                notes.push(format!("start command `{start}` ({file})"));
            } else {
                notes.push(format!(
                    "the start command in {file} is not usable and is ignored"
                ));
            }
        }
        // One command, or a list of them run in order.
        let before = match &deploy["preDeployCommand"] {
            serde_json::Value::String(one) => Some(one.clone()),
            serde_json::Value::Array(many) => {
                let parts: Vec<&str> = many.iter().filter_map(|p| p.as_str()).collect();
                (!parts.is_empty() && parts.len() == many.len()).then(|| parts.join(" && "))
            }
            _ => None,
        };
        if let Some(before) = before {
            if crate::validate::command(&before).is_ok() {
                notes.push(format!("pre-deploy command `{before}` ({file})"));
                found.pre_deploy = Some(before);
            } else {
                notes.push(format!(
                    "the pre-deploy command in {file} is not usable and is ignored"
                ));
            }
        }
        if let Some(seconds) = deploy["healthcheckTimeout"].as_u64() {
            let seconds = seconds.clamp(1, MAX_HEALTH_TIMEOUT);
            found.healthcheck_timeout = Some(seconds);
            notes.push(format!("health check may take {seconds} s ({file})"));
        }
        let build = &config["build"];
        if let Some(command) = build["buildCommand"].as_str() {
            if crate::validate::command(command).is_ok() {
                found.build_command = Some(command.to_string());
                notes.push(format!("build command `{command}` ({file})"));
            } else {
                notes.push(format!(
                    "the build command in {file} is not usable and is ignored"
                ));
            }
        }
        if let Some(path) = build["dockerfilePath"].as_str() {
            let path = path.trim_start_matches("./").trim_matches('/');
            if crate::validate::source_path(path).is_ok() {
                found.dockerfile = Some(path.to_string());
                notes.push(format!("Dockerfile at {path} ({file})"));
            } else {
                notes.push(format!(
                    "the Dockerfile's path in {file} is not usable and is ignored"
                ));
            }
        }
        if let Some(list) = build["watchPatterns"].as_array() {
            let patterns: Vec<String> = list
                .iter()
                .filter_map(|p| p.as_str())
                .filter(|p| !p.is_empty() && p.len() <= MAX_WATCH_PATTERN_LEN && !p.contains('\n'))
                .take(MAX_WATCH_PATTERNS)
                .map(str::to_string)
                .collect();
            if !patterns.is_empty() {
                notes.push(format!(
                    "a new commit is deployed only if it changes one of {} watched paths ({file})",
                    patterns.len()
                ));
                found.watch_patterns = patterns;
            }
        }
        // The first of the two files wins, as on Railway.
        break;
    }
    let dockerfile = dockerfile.or(found.dockerfile.as_deref());
    let dockerfile = dir.join(dockerfile.unwrap_or("Dockerfile"));
    if let Ok(text) = std::fs::read_to_string(dockerfile) {
        if let Some(port) = exposed_port(&text) {
            found.port = Some(port);
            notes.push(format!("port {port} (EXPOSE in the Dockerfile)"));
        }
    }
    (found, notes)
}

/// The port of the last `EXPOSE` line that names one. Protocol suffixes such
/// as `/tcp` are accepted; ranges and variables are not.
/// Folders the app's Dockerfile says it keeps data in: `VOLUME` lines, and
/// `ENV` settings named like a data folder (`…DATA_DIR=/data`). Without a
/// volume mounted there, what the app writes is gone after the next deploy.
pub fn data_folders(dockerfile: &Path) -> Vec<String> {
    let text = std::fs::read_to_string(dockerfile).unwrap_or_default();
    let mut found: Vec<String> = Vec::new();
    let mut add = |path: &str| {
        let path = path.trim_matches(|c| matches!(c, '"' | '\'' | '[' | ']' | ','));
        let plain = path.len() > 1
            && path.len() <= 200
            && path.starts_with('/')
            && path
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '_' | '-' | '.'));
        if plain && !found.iter().any(|f| f == path) {
            found.push(path.to_string());
        }
    };
    for line in text.lines() {
        let mut words = line.split_whitespace();
        let Some(first) = words.next() else {
            continue;
        };
        if first.eq_ignore_ascii_case("VOLUME") {
            words.for_each(&mut add);
        } else if first.eq_ignore_ascii_case("ENV") {
            let rest: Vec<&str> = words.collect();
            // Both forms: `ENV NAME=value …` and `ENV NAME value`.
            let pairs: Vec<(&str, &str)> = match rest.as_slice() {
                [name, value] if !name.contains('=') => vec![(*name, *value)],
                pairs => pairs.iter().filter_map(|p| p.split_once('=')).collect(),
            };
            for (name, value) in pairs {
                let name = name.to_ascii_uppercase();
                if name.ends_with("DATA_DIR") || name.ends_with("DATA_PATH") {
                    add(value);
                }
            }
        }
    }
    found.truncate(5);
    found
}

fn exposed_port(dockerfile: &str) -> Option<u16> {
    dockerfile
        .lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            if !words.next()?.eq_ignore_ascii_case("EXPOSE") {
                return None;
            }
            let first = words.next()?;
            let number = first.split('/').next()?;
            number.parse::<u16>().ok().filter(|p| *p > 0)
        })
        .next_back()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (name, text) in files {
            std::fs::write(dir.path().join(name), text).unwrap();
        }
        dir
    }

    #[test]
    fn an_app_without_such_files_has_no_settings() {
        let dir = app(&[("index.html", "hi")]);
        let (found, notes) = read(dir.path(), None);
        assert!(found.is_empty());
        assert!(notes.is_empty());
    }

    #[test]
    fn the_exposed_port_is_read_from_the_dockerfile() {
        assert_eq!(exposed_port("FROM x\nEXPOSE 8080\n"), Some(8080));
        assert_eq!(exposed_port("expose 3000/tcp 3001/udp"), Some(3000));
        // The last one counts, as the final stage is what runs.
        assert_eq!(
            exposed_port("EXPOSE 80\nFROM y\n  EXPOSE 9000\n"),
            Some(9000)
        );
        for none in [
            "FROM x",
            "EXPOSE $PORT",
            "EXPOSE 0",
            "EXPOSE 70000",
            "# EXPOSE 80",
            "EXPOSE",
        ] {
            assert_eq!(exposed_port(none), None, "{none}");
        }
    }

    #[test]
    fn a_railway_file_gives_the_health_check() {
        let toml = "[build]\nbuilder = \"dockerfile\"\n\n[deploy]\nhealthcheckPath = \"/v1/health\"\nhealthcheckTimeout = 300\nrestartPolicyType = \"on_failure\"\n";
        let dir = app(&[
            ("railway.toml", toml),
            ("Dockerfile", "FROM x\nEXPOSE 8080\n"),
        ]);
        let (found, notes) = read(dir.path(), None);
        assert_eq!(
            found,
            Derived {
                port: Some(8080),
                healthcheck_path: Some("/v1/health".into()),
                healthcheck_timeout: Some(300),
                ..Derived::default()
            }
        );
        assert_eq!(notes.len(), 3, "{notes:?}");

        let json = r#"{ "deploy": { "healthcheckPath": "/up", "healthcheckTimeout": 999999 } }"#;
        let dir = app(&[("railway.json", json)]);
        let (found, _) = read(dir.path(), None);
        assert_eq!(found.healthcheck_path.as_deref(), Some("/up"));
        assert_eq!(found.healthcheck_timeout, Some(MAX_HEALTH_TIMEOUT));

        // The toml file wins when both exist.
        let dir = app(&[("railway.toml", toml), ("railway.json", json)]);
        assert_eq!(
            read(dir.path(), None).0.healthcheck_path.as_deref(),
            Some("/v1/health")
        );
    }

    #[test]
    fn a_railway_file_can_say_never_to_restart() {
        for (said, wanted) in [
            ("NEVER", Some("never")),
            ("never", Some("never")),
            ("ON_FAILURE", None),
            ("ALWAYS", None),
        ] {
            let text = format!("[deploy]\nrestartPolicyType = \"{said}\"\n");
            let dir = app(&[("railway.toml", &text)]);
            let (found, notes) = read(dir.path(), None);
            assert_eq!(found.restart.as_deref(), wanted, "{said}");
            assert_eq!(notes.len(), usize::from(wanted.is_some()));
        }
    }

    #[test]
    fn a_railway_file_says_how_to_build() {
        let file =
            |path: &str| format!("[build]\nbuildCommand = \"make\"\ndockerfilePath = \"{path}\"\n");
        for path in ["docker.api", "/docker.api", "./docker.api"] {
            let dir = app(&[
                ("railway.toml", &file(path)),
                ("Dockerfile", "EXPOSE 1\n"),
                ("docker.api", "EXPOSE 2\n"),
                ("docker.own", "EXPOSE 3\n"),
            ]);
            let (found, notes) = read(dir.path(), None);
            assert_eq!(found.build_command.as_deref(), Some("make"));
            assert_eq!(found.dockerfile.as_deref(), Some("docker.api"));
            assert_eq!(found.port, Some(2), "{notes:?}");
            // The service's own setting wins.
            assert_eq!(read(dir.path(), Some("docker.own")).0.port, Some(3));
        }
        for wrong in ["../x", "a/../../x", "C:/x", ""] {
            let dir = app(&[("railway.toml", &file(wrong).replace("make", ""))]);
            let (found, notes) = read(dir.path(), None);
            assert_eq!((found.dockerfile, found.build_command), (None, None));
            assert_eq!(notes.len(), 2, "{notes:?}");
        }
    }

    #[test]
    fn start_and_pre_deploy_commands_are_read() {
        let dir = app(&[(
            "railway.toml",
            "[deploy]\nstartCommand = \"node server.js\"\npreDeployCommand = [\"npm run migrate\", \"npm run seed\"]\n",
        )]);
        let (found, notes) = read(dir.path(), None);
        assert_eq!(found.start_command.as_deref(), Some("node server.js"));
        assert_eq!(
            found.pre_deploy.as_deref(),
            Some("npm run migrate && npm run seed")
        );
        assert_eq!(notes.len(), 2, "{notes:?}");

        let dir = app(&[(
            "railway.json",
            r#"{"deploy":{"preDeployCommand":"./migrate.sh"}}"#,
        )]);
        assert_eq!(
            read(dir.path(), None).0.pre_deploy.as_deref(),
            Some("./migrate.sh")
        );

        // More than one line, a list with something that is not text, nothing at all.
        for bad in [
            "[deploy]\nstartCommand = \"a\\nb\"\npreDeployCommand = \"a\\nb\"\n",
            "[deploy]\npreDeployCommand = [\"ok\", 7]\n",
            "[deploy]\npreDeployCommand = []\nstartCommand = \"\"\n",
        ] {
            let dir = app(&[("railway.toml", bad)]);
            let (found, _) = read(dir.path(), None);
            assert_eq!(
                (found.start_command, found.pre_deploy),
                (None, None),
                "{bad}"
            );
        }
    }

    #[test]
    fn data_folders_are_found_in_a_dockerfile() {
        let dockerfile = "FROM python:3.12\n\
            ENV APP_DATA_DIR=/data OTHER=/x\n\
            ENV MODEL_DIR=/data/models\n\
            env cache_data_path /var/cache/app\n\
            VOLUME [\"/srv/files\", \"/data\"]\n\
            volume /a /b\n\
            ENV BAD_DATA_DIR=relative\n\
            ENV EVIL_DATA_DIR=/x;rm\n\
            VOLUME /\n\
            RUN echo VOLUME /not-this\n";
        let dir = app(&[("Dockerfile", dockerfile)]);
        assert_eq!(
            data_folders(&dir.path().join("Dockerfile")),
            ["/data", "/var/cache/app", "/srv/files", "/a", "/b"]
        );
        assert!(data_folders(Path::new("no-such/Dockerfile")).is_empty());
        assert!({
            let d = app(&[("Dockerfile", "FROM scratch\nEXPOSE 80\n")]);
            data_folders(&d.path().join("Dockerfile")).is_empty()
        });
    }

    #[test]
    fn watch_patterns_decide_whether_a_commit_matters() {
        let toml = "[build]\nwatchPatterns = [\"api/**\", \"requirements*.txt\", \"Dockerfile\", \"!api/README.md\", \"\", 7]\n";
        let dir = app(&[("railway.toml", toml)]);
        let (found, notes) = read(dir.path(), None);
        let patterns = found.watch_patterns;
        assert_eq!(
            patterns,
            [
                "api/**",
                "requirements*.txt",
                "Dockerfile",
                "!api/README.md"
            ]
        );
        assert!(notes[0].contains("4 watched paths"), "{notes:?}");

        let changed = |paths: &[&str]| paths.iter().map(|p| p.to_string()).collect::<Vec<_>>();
        for yes in [
            &["api/server.py"][..],
            &["docs/x.md", "api/deep/er/file.py"],
            &["requirements-ml.txt"],
            &["Dockerfile"],
        ] {
            assert!(touches_watched(&patterns, &changed(yes)), "{yes:?}");
        }
        for no in [
            &["GOAL.md"][..],
            &["tests/test_api.py", "docs/api/notes.md"],
            &["api/README.md"],
            &["scripts/Dockerfile.old"],
            &[],
        ] {
            assert!(!touches_watched(&patterns, &changed(no)), "{no:?}");
        }
        // No patterns were declared: this function is not asked, but says no.
        assert!(!touches_watched(&[], &changed(&["api/server.py"])));
    }

    #[test]
    fn a_broken_or_hostile_railway_file_is_ignored_with_a_note() {
        let dir = app(&[("railway.toml", "[deploy\nhealthcheckPath = ")]);
        let (found, notes) = read(dir.path(), None);
        assert!(found.is_empty());
        assert!(notes[0].contains("could not be read"), "{notes:?}");

        // A path that is not a plain path is not used for requests.
        let dir = app(&[(
            "railway.toml",
            "[deploy]\nhealthcheckPath = \"http://169.254.169.254/latest\"\nhealthcheckTimeout = \"soon\"\n",
        )]);
        let (found, notes) = read(dir.path(), None);
        assert!(found.is_empty(), "{found:?}");
        assert!(notes[0].contains("not usable"), "{notes:?}");
    }
}
