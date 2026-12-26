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
}

impl Derived {
    pub fn is_empty(&self) -> bool {
        *self == Derived::default()
    }
}

/// Read the app's own settings from its folder. The second value holds one
/// line per setting found, and per file that could not be read, for the log.
pub fn read(dir: &Path) -> (Derived, Vec<String>) {
    let mut found = Derived::default();
    let mut notes = Vec::new();

    if let Ok(text) = std::fs::read_to_string(dir.join("Dockerfile")) {
        if let Some(port) = exposed_port(&text) {
            found.port = Some(port);
            notes.push(format!("port {port} (EXPOSE in the Dockerfile)"));
        }
    }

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
        if let Some(seconds) = deploy["healthcheckTimeout"].as_u64() {
            let seconds = seconds.clamp(1, MAX_HEALTH_TIMEOUT);
            found.healthcheck_timeout = Some(seconds);
            notes.push(format!("health check may take {seconds} s ({file})"));
        }
        // The first of the two files wins, as on Railway.
        break;
    }
    (found, notes)
}

/// The port of the last `EXPOSE` line that names one. Protocol suffixes such
/// as `/tcp` are accepted; ranges and variables are not.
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
        let (found, notes) = read(dir.path());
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
        let (found, notes) = read(dir.path());
        assert_eq!(
            found,
            Derived {
                port: Some(8080),
                healthcheck_path: Some("/v1/health".into()),
                healthcheck_timeout: Some(300),
            }
        );
        assert_eq!(notes.len(), 3, "{notes:?}");

        let json = r#"{ "deploy": { "healthcheckPath": "/up", "healthcheckTimeout": 999999 } }"#;
        let dir = app(&[("railway.json", json)]);
        let (found, _) = read(dir.path());
        assert_eq!(found.healthcheck_path.as_deref(), Some("/up"));
        assert_eq!(found.healthcheck_timeout, Some(MAX_HEALTH_TIMEOUT));

        // The toml file wins when both exist.
        let dir = app(&[("railway.toml", toml), ("railway.json", json)]);
        assert_eq!(
            read(dir.path()).0.healthcheck_path.as_deref(),
            Some("/v1/health")
        );
    }

    #[test]
    fn a_broken_or_hostile_railway_file_is_ignored_with_a_note() {
        let dir = app(&[("railway.toml", "[deploy\nhealthcheckPath = ")]);
        let (found, notes) = read(dir.path());
        assert!(found.is_empty());
        assert!(notes[0].contains("could not be read"), "{notes:?}");

        // A path that is not a plain path is not used for requests.
        let dir = app(&[(
            "railway.toml",
            "[deploy]\nhealthcheckPath = \"http://169.254.169.254/latest\"\nhealthcheckTimeout = \"soon\"\n",
        )]);
        let (found, notes) = read(dir.path());
        assert!(found.is_empty(), "{found:?}");
        assert!(notes[0].contains("not usable"), "{notes:?}");
    }
}
