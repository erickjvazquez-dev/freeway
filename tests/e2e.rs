//! End-to-end tests. Each one starts a real `freeway server` (process runtime,
//! so nothing else needs to be installed), then drives it with the real CLI
//! and plain HTTP, the way a user would.

use serde_json::{json, Value};
use std::{
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    time::{Duration, Instant},
};

const BIN: &str = env!("CARGO_BIN_EXE_freeway");

struct Server {
    child: Child,
    dir: tempfile::TempDir,
    api: String,
    proxy: String,
    token: String,
    http: reqwest::blocking::Client,
}

/// Start a server on the given data folder; returns it with its API and proxy addresses.
fn spawn_server(data: &Path) -> (Child, String, String) {
    spawn_server_printing_to(data, Stdio::null)
}

/// As `spawn_server`, with its output and errors going where `to` says.
fn spawn_server_printing_to(data: &Path, to: fn() -> Stdio) -> (Child, String, String) {
    let _ = std::fs::remove_file(data.join("server.json"));
    let mut server = Command::new(BIN);
    // A folder of this name next to the data is where backups are copied to.
    let copies = data.with_file_name("copies");
    if copies.is_dir() {
        server.env("FREEWAY_COPY_BACKUPS_TO", copies);
    }
    let mut child = server
        .args([
            "server",
            "--api-addr",
            "127.0.0.1:0",
            "--proxy-addr",
            "127.0.0.1:0",
        ])
        .args([
            "--runtime",
            "process",
            "--health-timeout",
            "20",
            "--stop-on-stdin-close",
            "--data-dir",
        ])
        .arg(data)
        // Closing this pipe is how the test asks the server to shut down cleanly.
        .stdin(Stdio::piped())
        .stdout(to())
        .stderr(to())
        .spawn()
        .unwrap();
    // Where these are pipes, whoever reads them is gone at once.
    drop((child.stdout.take(), child.stderr.take()));
    let started = Instant::now();
    let info: Value = loop {
        if let Ok(text) = std::fs::read_to_string(data.join("server.json")) {
            if let Ok(v) = serde_json::from_str(&text) {
                break v;
            }
        }
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "the server did not start"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    (
        child,
        format!("http://{}", info["api"].as_str().unwrap()),
        format!("http://{}", info["proxy"].as_str().unwrap()),
    )
}

/// Ask a server to shut down and wait for it. Falls back to killing it.
fn stop_server(child: &mut Child) -> bool {
    drop(child.stdin.take());
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(15) {
        if let Ok(Some(_)) = child.try_wait() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();
    false
}

impl Server {
    fn start() -> Server {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let (child, api, proxy) = spawn_server(&data);
        Server {
            child,
            api,
            proxy,
            token: std::fs::read_to_string(data.join("admin-token")).unwrap(),
            http: reqwest::blocking::Client::new(),
            dir,
        }
    }

    /// Shut the server down cleanly and start it again on the same data.
    fn restart(&mut self) {
        assert!(
            stop_server(&mut self.child),
            "the server did not shut down when asked"
        );
        let (child, api, proxy) = spawn_server(&self.data());
        (self.child, self.api, self.proxy) = (child, api, proxy);
    }

    fn data(&self) -> PathBuf {
        self.dir.path().join("data")
    }

    /// A folder to deploy from, holding the given files.
    fn app(&self, name: &str, files: &[(&str, &str)]) -> PathBuf {
        let app = self.dir.path().join(name);
        std::fs::create_dir_all(&app).unwrap();
        for (file, body) in files {
            std::fs::write(app.join(file), body).unwrap();
        }
        app
    }

    fn cli(&self, cwd: &Path, args: &[&str]) -> Output {
        Command::new(BIN)
            .args(args)
            .current_dir(cwd)
            .env("FREEWAY_CONFIG_DIR", self.dir.path().join("config"))
            .env_remove("FREEWAY_SERVER")
            .env_remove("FREEWAY_TOKEN")
            .output()
            .unwrap()
    }

    /// Run a CLI command that must succeed; returns what it printed.
    fn ok(&self, cwd: &Path, args: &[&str]) -> String {
        let out = self.cli(cwd, args);
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            out.status.success(),
            "`freeway {}` failed:\n{text}",
            args.join(" ")
        );
        text
    }

    fn login(&self) {
        let data = self.data();
        self.ok(
            self.dir.path(),
            &["login", "--data-dir", data.to_str().unwrap()],
        );
    }

    fn api(&self, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        let mut req = self
            .http
            .request(
                method.parse().unwrap(),
                format!("{}/api/v1{path}", self.api),
            )
            .bearer_auth(&self.token);
        if let Some(b) = body {
            req = req.json(&b);
        }
        let res = req.send().unwrap();
        (res.status().as_u16(), res.json().unwrap_or(Value::Null))
    }

    /// Fetch a path through the proxy as if the browser had asked for `host`.
    fn site(&self, host: &str, path: &str) -> (u16, String) {
        let res = self
            .http
            .get(format!("{}{path}", self.proxy))
            .header("Host", host)
            .send()
            .unwrap();
        (res.status().as_u16(), res.text().unwrap())
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        // A clean shutdown stops the apps; killing the server would leave them running.
        let started = Instant::now();
        let clean = stop_server(&mut self.child);
        // Said out loud: a killed server leaves apps behind and writes no coverage data.
        if !clean || started.elapsed() > Duration::from_secs(5) {
            eprintln!(
                "SLOW STOP: the server took {:?} to stop (clean: {clean})",
                started.elapsed()
            );
        }
    }
}

#[test]
fn deploy_update_configure_and_stop() {
    let s = Server::start();
    s.login();
    let app = s.app(
        "site",
        &[("index.html", "version one"), ("about.html", "about")],
    );

    s.ok(&app, &["init", "demo"]);
    let out = s.ok(&app, &["up"]);
    assert!(out.contains("Detected a static app"), "{out}");
    assert!(out.contains("Live at http://site.demo.localhost"), "{out}");
    assert_eq!(
        s.site("site.demo.localhost", "/"),
        (200, "version one".into())
    );
    assert_eq!(
        s.site("SITE.demo.localhost:1234", "/about.html"),
        (200, "about".into())
    );
    assert_eq!(s.site("site.demo.localhost", "/.freeway.json").0, 404);
    assert_eq!(
        s.site("site.demo.localhost", "/%2e%2e/%2e%2e/data/admin-token")
            .0,
        404
    );

    // A second deploy replaces the first, which is then stopped.
    std::fs::write(app.join("index.html"), "version two").unwrap();
    s.ok(&app, &["up"]);
    assert_eq!(s.site("site.demo.localhost", "/").1, "version two");
    let link: Value =
        serde_json::from_str(&std::fs::read_to_string(app.join(".freeway.json")).unwrap()).unwrap();
    let service = link["service"].as_str().unwrap().to_string();
    let (_, deps) = s.api("GET", &format!("/services/{service}/deployments"), None);
    let statuses: Vec<&str> = deps
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["status"].as_str().unwrap())
        .collect();
    assert_eq!(statuses, ["active", "removed"]);
    let first = deps[1]["id"].as_str().unwrap().to_string();
    // The replaced build is kept, so that it can be rolled back to.
    // (Removal of older ones is covered by the rollback test.)
    assert!(s.data().join("builds").join(&first).is_dir());

    // Limits: set, shown by the API, cleared with 0, and checked.
    let link: Value =
        serde_json::from_str(&std::fs::read_to_string(app.join(".freeway.json")).unwrap()).unwrap();
    let service_path = format!("/services/{}", link["service"].as_str().unwrap());
    s.ok(&app, &["set", "--memory", "128", "--cpus", "1.5"]);
    let seen = s.api("GET", &service_path, None).1;
    assert_eq!(seen["service"]["memory_mb"], 128, "{seen}");
    assert_eq!(seen["service"]["cpu_milli"], 1500, "{seen}");
    s.ok(&app, &["set", "--memory", "0"]);
    let seen = s.api("GET", &service_path, None).1;
    assert!(seen["service"]["memory_mb"].is_null(), "{seen}");
    assert_eq!(
        seen["service"]["cpu_milli"], 1500,
        "one limit is cleared, not both"
    );
    for bad in [["--memory", "3"], ["--cpus", "0.001"], ["--cpus", "5000"]] {
        let out = s.cli(&app, &["set", bad[0], bad[1]]);
        assert!(!out.status.success(), "{bad:?}");
        assert!(
            printed(&out).contains("limit is between"),
            "{}",
            printed(&out)
        );
    }
    s.ok(&app, &["set", "--cpus", "0"]);
    // What the app's processes use, after what the proxy counted.
    let out = s.ok(&app, &["stats"]);
    assert!(out.starts_with("Requests   "), "{out}");
    assert!(out.contains("% of one core"), "{out}");
    assert!(out.contains("\nMemory     "), "{out}");
    assert!(!out.contains("\nMemory     0 MiB"), "{out}");
    assert!(!out.contains("Network"), "not known, so not said: {out}");
    assert_eq!(out.contains("Disk"), !cfg!(windows), "{out}");

    // Variables.
    let out = s.ok(&app, &["variables", "set", "GREETING=hello world", "A=1"]);
    assert!(out.contains("GREETING=hello world"), "{out}");
    s.ok(&app, &["variables", "unset", "A"]);
    // A command here gets them as the app does, and its exit code comes back.
    std::fs::write(
        app.join(".env.test"),
        "FROM_FILE='x y'\nREF=[${{FROM_FILE}}]\n",
    )
    .unwrap();
    let out = s.ok(&app, &["variables", "import", ".env.test"]);
    assert!(
        out.contains("FROM_FILE, REF") && !out.contains("x y"),
        "{out}"
    );
    let show = if cfg!(windows) {
        "echo %REF% %FREEWAY_SERVICE_NAME%"
    } else {
        "echo \"$REF $FREEWAY_SERVICE_NAME\""
    };
    let out = s.ok(&app, &["run", "--local", "--", show]);
    assert!(out.contains("[x y] "), "{out}");
    let git = s.ok(&app, &["run", "--local", "--", "git", "--version"]);
    assert!(git.contains("git version"), "{git}");
    let left = s.cli(&app, &["run", "--local", "--", "exit 7"]);
    assert_eq!(left.status.code(), Some(7));
    s.ok(&app, &["variables", "unset", "FROM_FILE", "REF"]);
    let out = s.ok(&app, &["variables"]);
    assert!(
        out.contains("GREETING=hello world") && !out.contains("A=1"),
        "{out}"
    );
    assert!(!s
        .cli(&app, &["variables", "set", "BAD-KEY=1"])
        .status
        .success());
    // The value is stored encrypted: no file in the data folder holds it as text.
    for file in ["freeway.db", "freeway.db-wal"] {
        let bytes = std::fs::read(s.data().join(file)).unwrap_or_default();
        assert!(
            !bytes.windows(11).any(|w| w == b"hello world"),
            "{file} holds a variable in plain text"
        );
    }
    assert!(s.data().join("secret.key").exists());

    // A custom domain reaches the same app.
    s.ok(&app, &["domain", "www.example.test"]);
    assert_eq!(s.site("www.example.test", "/").1, "version two");
    assert!(
        !s.cli(&app, &["domain", "other.demo.localhost"])
            .status
            .success(),
        "base-domain hosts are reserved"
    );
    s.ok(&app, &["domain", "www.example.test", "--remove"]);
    assert_eq!(s.site("www.example.test", "/").0, 404);

    let out = s.ok(&app, &["status"]);
    assert!(out.contains("site") && out.contains("active"), "{out}");
    assert!(s.ok(&app, &["logs"]).contains("Live at"));

    // Stop, then bring the same build back without uploading again.
    s.ok(&app, &["down"]);
    assert_eq!(s.site("site.demo.localhost", "/").0, 404);
    s.ok(&app, &["deploy"]);
    assert_eq!(s.site("site.demo.localhost", "/").1, "version two");

    // Deleting needs an explicit confirmation.
    // PHP is run by what is in its image, and there is none here.
    std::fs::write(app.join("index.php"), "<?php").unwrap();
    let out = s.cli(&app, &["up"]);
    assert!(!out.status.success());
    assert!(printed(&out).contains("needs the docker runtime"));

    assert!(!s.cli(&app, &["delete", "--project"]).status.success());
    s.ok(&app, &["delete", "--project", "--yes"]);
    assert_eq!(s.site("site.demo.localhost", "/").0, 404);
    assert_eq!(s.api("GET", "/projects", None).1, json!([]));
    // Deleting a project removes its builds and logs from disk.
    let leftovers = |sub: &str| std::fs::read_dir(s.data().join(sub)).unwrap().count();
    let started = Instant::now();
    while leftovers("builds") + leftovers("logs") > 0 {
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "builds or logs were left behind after the project was deleted"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn a_worker_needs_no_port_and_has_no_address() {
    let s = Server::start();
    s.login();
    let app = s.app("bot", &[("index.html", "x")]);
    let wait = if cfg!(windows) {
        "ping -n 120 127.0.0.1"
    } else {
        "sleep 120"
    };
    s.ok(&app, &["init", "jobs"]);
    s.ok(
        &app,
        &[
            "add",
            "bot",
            "--worker",
            "on",
            "--start",
            &format!("echo reading the queue && {wait}"),
        ],
    );
    let out = s.ok(&app, &["-s", "bot", "up"]);
    assert!(out.contains("reading the queue"), "{out}");
    assert!(out.contains("Live. It is a worker"), "{out}");
    let status = s.ok(&app, &["status"]);
    assert!(
        status.contains("active") && !status.contains("http"),
        "{status}"
    );
    assert_eq!(s.site("bot.jobs.localhost", "/").0, 404);
    let said = |args: &[&str]| {
        let out = s.cli(&app, args);
        assert!(!out.status.success(), "{args:?}");
        printed(&out)
    };
    assert!(said(&["-s", "bot", "domain", "bot.example"]).contains("takes no requests"));
    assert!(said(&["-s", "bot", "set", "--healthcheck", "/up"]).contains("no health check"));

    // One that ends at once does not take the place of the one that runs.
    s.ok(&app, &["-s", "bot", "set", "--start", "echo done"]);
    assert!(said(&["-s", "bot", "up"]).contains("exited within 5 seconds"));
    assert!(
        s.ok(&app, &["status"]).contains("active"),
        "the old one still runs"
    );
}

#[test]
fn an_app_that_is_done_is_finished_and_not_started_again() {
    let s = Server::start();
    s.login();
    let app = s.app("job", &[("index.html", "x")]);
    s.ok(&app, &["init", "jobs"]);
    s.ok(
        &app,
        &[
            "add",
            "job",
            "--worker",
            "on",
            "--restart",
            "never",
            "--start",
            "echo all done",
        ],
    );
    let state = |wanted: &str| {
        for _ in 0..100 {
            if s.ok(&app, &["status"]).contains(wanted) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        false
    };
    let out = s.ok(&app, &["-s", "job", "up"]);
    assert!(out.contains("all done"), "{out}");
    assert!(state("finished"), "{}", s.ok(&app, &["status"]));
    let log = s.ok(&app, &["-s", "job", "logs"]);
    assert_eq!(log.matches("all done").count(), 1, "{log}");
    assert!(log.contains("The app has finished"), "{log}");
    // What it ran from is kept: it can be run once more.
    s.ok(&app, &["-s", "job", "deploy"]);
    assert!(state("finished"));

    // One that fails later is not taken for one that is done.
    let slow = if cfg!(windows) {
        "ping -n 8 127.0.0.1"
    } else {
        "sleep 7"
    };
    s.ok(
        &app,
        &["-s", "job", "set", "--start", &format!("{slow} && exit 3")],
    );
    s.ok(&app, &["-s", "job", "up"]);
    assert!(state("crashed"), "{}", s.ok(&app, &["status"]));
    assert!(s.ok(&app, &["status"]).contains("ended with code 3"));
}

#[test]
fn two_services_come_from_two_folders_of_one_source() {
    let s = Server::start();
    s.login();
    let app = s.app("mono", &[("index.html", "top")]);
    for name in ["web", "docs"] {
        std::fs::create_dir_all(app.join("apps").join(name)).unwrap();
        std::fs::write(app.join("apps").join(name).join("index.html"), name).unwrap();
    }
    s.ok(&app, &["init", "mono"]);
    for name in ["web", "docs"] {
        s.ok(&app, &["add", name, "--root", &format!("/apps/{name}")]);
        let out = s.ok(&app, &["-s", name, "up"]);
        assert!(out.contains(&format!("The app is in apps/{name}")), "{out}");
    }
    assert_eq!(s.site("web.mono.localhost", "/").1, "web");
    assert_eq!(s.site("docs.mono.localhost", "/").1, "docs");
    // Nothing of the rest is there.
    assert_eq!(s.site("web.mono.localhost", "/apps/docs/").0, 404);

    let out = s.cli(&app, &["-s", "web", "set", "--root", "../secret"]);
    assert!(!out.status.success());
    assert!(printed(&out).contains("inside the app's source"));
    s.ok(&app, &["-s", "web", "set", "--root", "apps/gone"]);
    let out = s.cli(&app, &["-s", "web", "up"]);
    assert!(
        printed(&out).contains("no folder apps/gone"),
        "{}",
        printed(&out)
    );
    assert_eq!(s.site("web.mono.localhost", "/").1, "web", "still served");
    s.ok(&app, &["-s", "web", "set", "--root", ""]);
    s.ok(&app, &["-s", "web", "up"]);
    assert_eq!(s.site("web.mono.localhost", "/").1, "top");
}

#[test]
fn a_project_is_described_in_a_file() {
    let s = Server::start();
    s.login();
    let app = s.app("web", &[("index.html", "from the file")]);
    let file = app.join("freeway.toml");
    s.ok(&app, &["init", "shop"]);
    assert!(printed(&s.cli(&app, &["config", "plan"])).contains("config pull"));
    s.ok(&app, &["up"]);
    s.ok(&app, &["variables", "set", "TOKEN=s3cret", "OLD=1"]);

    // What is pulled is what is there, without the values.
    s.ok(&app, &["config", "pull"]);
    let text = std::fs::read_to_string(&file).unwrap();
    assert!(!text.contains("s3cret"), "{text}");
    let out = s.ok(&app, &["config", "plan", "--check"]);
    assert!(out.contains("The server matches the file."), "{out}");
    let again = s.cli(&app, &["config", "pull"]);
    assert!(printed(&again).contains("--force"));
    s.ok(&app, &["config", "pull", "--force"]);

    let text = "[services.web]\nhealthcheck = \"/index.html\"\ndomains = [\"www.shop.test\"]\n\
                crons = [{ schedule = \"0 3 * * *\", command = \"echo hi\" }]\n\
                [services.web.variables]\nTOKEN = { keep = true }\nPW = { generate = true }\n\
                [services.worker]\nstart = \"./work\"\n";
    std::fs::write(&file, text).unwrap();
    let out = s.cli(&app, &["config", "plan", "--check"]);
    assert_eq!(out.status.code(), Some(2), "{}", printed(&out));
    // Without --yes it is a plan too.
    let out = s.ok(&app, &["config", "apply"]);
    assert!(out.contains("Nothing was changed."), "{out}");
    assert!(out.contains("+ worker (new)"), "{out}");
    assert!(!s.ok(&app, &["status"]).contains("worker"));

    let out = s.ok(&app, &["config", "apply", "--yes"]);
    assert!(out.contains("Deploying web"), "{out}");
    assert_eq!(s.site("www.shop.test", "/").1, "from the file");
    let vars = s.ok(&app, &["variables"]);
    assert!(
        vars.contains("TOKEN=s3cret") && vars.contains("OLD=1"),
        "{vars}"
    );
    assert!(vars.contains("PW="), "{vars}");
    assert!(s.ok(&app, &["cron"]).contains("echo hi"));
    assert!(s.ok(&app, &["status"]).contains("worker"));
    let out = s.ok(&app, &["config", "plan", "--check"]);
    assert!(out.contains("variable OLD is not in the file"), "{out}");

    // Removing is asked for, and a service is never removed.
    std::fs::write(&file, "[services.web]\n").unwrap();
    let out = s.ok(
        &app,
        &["config", "apply", "--yes", "--remove", "--no-deploy"],
    );
    assert!(
        out.contains("worker (not in the file, left alone)"),
        "{out}"
    );
    assert!(out.contains("on its next deploy"), "{out}");
    assert_eq!(s.site("www.shop.test", "/").0, 404);
    assert!(!s.ok(&app, &["variables"]).contains("TOKEN"));
    assert!(!s.ok(&app, &["cron"]).contains("echo hi"));

    // A setting the server refuses is an error that says how far it got.
    std::fs::write(&file, "[services.web]\nport = 1\nvolume = \"no\"\n").unwrap();
    let out = s.cli(&app, &["config", "apply", "--yes"]);
    assert!(!out.status.success());
    assert!(
        printed(&out).contains("only partly changed"),
        "{}",
        printed(&out)
    );
}

#[test]
fn requests_are_counted_and_kept_across_a_restart() {
    let mut s = Server::start();
    s.login();
    let app = s.app("site", &[("index.html", "counted")]);
    s.ok(&app, &["init", "tally"]);
    s.ok(&app, &["up"]);
    // What `stats` says before it gets to usage.
    let stats = |s: &Server| {
        let all = s.ok(&app, &["stats"]);
        all.lines().next().unwrap_or_default().to_string()
    };
    // Waiting for the app to start is not a request from anyone.
    assert_eq!(stats(&s).trim_end(), "Requests   none in the last hour");

    for _ in 0..3 {
        assert_eq!(s.site("site.tally.localhost", "/").0, 200);
    }
    assert_eq!(s.site("site.tally.localhost", "/missing").0, 404);
    // An address nothing is deployed at belongs to no service.
    assert_eq!(s.site("nothing.tally.localhost", "/").0, 404);
    let counted = |text: &str, total: u32| {
        let start = format!(
            "Requests   {total} in the last hour; 1 refused (4xx), 0 failed (5xx); answered in "
        );
        assert!(text.starts_with(&start), "{text}");
        assert!(text.trim_end().ends_with(" ms at the slowest"), "{text}");
    };
    counted(&stats(&s), 4);

    // A new deployment of the service adds to the same count.
    s.ok(&app, &["up"]);
    assert_eq!(s.site("site.tally.localhost", "/").0, 200);
    counted(&stats(&s), 5);

    // What was not yet stored is stored on the way down.
    s.restart();
    s.login();
    counted(&stats(&s), 5);
}

#[test]
fn a_failed_deploy_leaves_the_old_version_serving() {
    let s = Server::start();
    s.login();
    let app = s.app("web", &[("index.html", "still here")]);
    s.ok(&app, &["init", "keep"]);
    s.ok(&app, &["up"]);

    // The next version's start command exits at once.
    s.ok(&app, &["set", "--start", "exit 3"]);
    let out = s.cli(&app, &["up"]);
    assert!(
        !out.status.success(),
        "a deploy that never starts must fail"
    );
    let text = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(text.contains("failed"), "{text}");
    let answer = s.site("web.keep.localhost", "/");
    assert!(
        answer == (200, "still here".into()),
        "the old version stopped serving: {answer:?}\nfailed deploy said:\n{text}\nstatus:\n{}\nlog:\n{}",
        printed(&s.cli(&app, &["status"])),
        printed(&s.cli(&app, &["logs"])),
    );
    let out = s.ok(&app, &["status"]);
    assert!(out.contains("exited while starting"), "{out}");
}

#[test]
fn environments_are_separate() {
    let s = Server::start();
    s.login();
    let app = s.app("web", &[("index.html", "prod")]);
    s.ok(&app, &["init", "multi"]);
    s.ok(&app, &["up"]);
    s.ok(&app, &["environment", "staging"]);
    std::fs::write(app.join("index.html"), "staging").unwrap();
    s.ok(&app, &["up"]);
    assert_eq!(s.site("web.multi.localhost", "/").1, "prod");
    assert_eq!(s.site("web.staging.multi.localhost", "/").1, "staging");
    s.ok(&app, &["variables", "set", "ONLY=staging"]);
    assert!(!s
        .ok(&app, &["-e", "production", "variables"])
        .contains("ONLY"));
}

#[test]
fn the_api_refuses_bad_requests() {
    let s = Server::start();
    let anon = |path: &str, token: Option<&str>| {
        let mut req = s.http.get(format!("{}{path}", s.api));
        if let Some(t) = token {
            req = req.bearer_auth(t);
        }
        req.send().unwrap().status().as_u16()
    };
    assert_eq!(anon("/health", None), 200);
    assert_eq!(anon("/api/v1/projects", None), 401);
    assert_eq!(anon("/api/v1/projects", Some("freeway_wrong")), 401);
    assert_eq!(anon("/api/v1/projects", Some("")), 401);

    // The dashboard page is public but carries no data, and locks itself down.
    let page = s.http.get(&s.api).send().unwrap();
    let csp = page.headers()["content-security-policy"]
        .to_str()
        .unwrap()
        .to_string();
    assert!(csp.contains("frame-ancestors 'none'") && csp.contains("default-src 'none'"));
    assert!(!page.text().unwrap().contains(&s.token));

    for bad in [
        "",
        "Has Caps",
        "-lead",
        "a/b",
        "../x",
        "a.b",
        &"x".repeat(41),
    ] {
        assert_eq!(
            s.api("POST", "/projects", Some(json!({ "name": bad }))).0,
            400,
            "name {bad:?}"
        );
    }
    let (code, project) = s.api("POST", "/projects", Some(json!({ "name": "p" })));
    assert_eq!(code, 200);
    assert_eq!(
        s.api("POST", "/projects", Some(json!({ "name": "p" }))).0,
        409
    );
    let pid = project["id"].as_str().unwrap();

    let service = |body: Value| {
        s.api("POST", &format!("/projects/{pid}/services"), Some(body))
            .0
    };
    assert_eq!(
        service(json!({ "name": "x", "image": "--privileged" })),
        400
    );
    assert_eq!(service(json!({ "name": "x", "repo": "file:///etc" })), 400);
    assert_eq!(
        service(json!({ "name": "x", "repo": "ext::sh -c id" })),
        400
    );
    assert_eq!(
        service(json!({ "name": "x", "start_command": "a\nb" })),
        400
    );
    assert_eq!(
        service(json!({ "name": "x", "volume_path": "/a:/etc" })),
        400
    );
    assert_eq!(service(json!({})), 400);
    let (code, svc) = s.api(
        "POST",
        &format!("/projects/{pid}/services"),
        Some(json!({ "name": "x" })),
    );
    assert_eq!(code, 200);
    let sid = svc["id"].as_str().unwrap();

    // Uploads must be gzip; garbage inside gzip fails the deployment, not the server.
    let upload = |body: Vec<u8>| {
        let res = s
            .http
            .post(format!("{}/api/v1/services/{sid}/upload", s.api))
            .bearer_auth(&s.token)
            .body(body)
            .send()
            .unwrap();
        (res.status().as_u16(), res.json::<Value>().unwrap())
    };
    assert_eq!(upload(b"definitely not a tarball".to_vec()).0, 400);
    let mut fake = vec![0x1f, 0x8b];
    fake.extend_from_slice(&[0u8; 64]);
    let (code, dep) = upload(fake);
    assert_eq!(code, 200);
    let dep_id = dep["id"].as_str().unwrap();
    let started = Instant::now();
    loop {
        let (_, d) = s.api("GET", &format!("/deployments/{dep_id}"), None);
        if d["status"] == "failed" {
            break;
        }
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "stuck in {}",
            d["status"]
        );
        std::thread::sleep(Duration::from_millis(100));
    }

    assert_eq!(
        s.api("POST", &format!("/services/{sid}/deploy"), None).0,
        400,
        "nothing built yet"
    );
    assert_eq!(s.api("GET", "/services/nope", None).0, 404);
    assert_eq!(s.api("GET", "/deployments/nope/logs", None).0, 404);
    assert_eq!(
        s.api("GET", &format!("/services/{sid}?environment=nope"), None)
            .0,
        404
    );
    assert_eq!(
        s.api(
            "PUT",
            &format!("/services/{sid}/variables"),
            Some(json!({ "set": { "A B": "1" } }))
        )
        .0,
        400
    );
    assert_eq!(s.api("GET", "/no-such-endpoint", None).0, 404);

    // The proxy answers unknown hosts itself and never forwards them anywhere.
    assert_eq!(s.site("unknown.localhost", "/").0, 404);
    assert_eq!(s.site("127.0.0.1", "/api/v1/projects").0, 404);
}

#[test]
fn deleting_a_service_stops_a_deployment_in_progress() {
    let s = Server::start();
    s.login();
    let app = s.app("web", &[("index.html", "never live")]);
    s.ok(&app, &["init", "gone"]);
    // The health check can never pass, so the deployment stays in progress
    // with its app already listening.
    s.ok(&app, &["up", "-d"]);
    s.ok(&app, &["set", "--healthcheck", "/missing"]);
    s.ok(&app, &["up", "-d"]);
    let link: Value =
        serde_json::from_str(&std::fs::read_to_string(app.join(".freeway.json")).unwrap()).unwrap();
    let service = link["service"].as_str().unwrap().to_string();
    let started = Instant::now();
    let port = loop {
        let (_, deps) = s.api("GET", &format!("/services/{service}/deployments"), None);
        let newest = &deps[0];
        if newest["status"] == "deploying" && newest["host_port"].is_u64() {
            break newest["host_port"].as_u64().unwrap() as u16;
        }
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "never reached deploying: {newest}"
        );
        std::thread::sleep(Duration::from_millis(100));
    };
    let listening = || std::net::TcpStream::connect(("127.0.0.1", port)).is_ok();
    let started = Instant::now();
    while !listening() {
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "the app never listened"
        );
        std::thread::sleep(Duration::from_millis(100));
    }

    s.ok(&app, &["delete", "--project", "--yes"]);
    let started = Instant::now();
    while listening() {
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "the app outlived its deleted service"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn a_restarted_server_brings_its_apps_back() {
    let mut s = Server::start();
    s.login();
    let app = s.app("web", &[("index.html", "survives restarts")]);
    s.ok(&app, &["init", "again"]);
    s.ok(&app, &["up"]);
    s.ok(&app, &["variables", "set", "KEPT=yes"]);
    let link: Value =
        serde_json::from_str(&std::fs::read_to_string(app.join(".freeway.json")).unwrap()).unwrap();
    let service = link["service"].as_str().unwrap().to_string();
    let port_of = |s: &Server| {
        s.api("GET", &format!("/services/{service}"), None).1["active"]["host_port"]
            .as_u64()
            .unwrap() as u16
    };
    let old_port = port_of(&s);

    s.restart();
    // Shutting down stopped the app: nothing listens on its old port any more...
    let started = Instant::now();
    while std::net::TcpStream::connect(("127.0.0.1", old_port)).is_ok() && port_of(&s) != old_port {
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "the app outlived the server"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    // ...and the new server started it again and routes to it. The address and
    // token changed with the restart, so log in again.
    s.login();
    let started = Instant::now();
    while s.site("web.again.localhost", "/") != (200, "survives restarts".into()) {
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "the app did not come back"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(s.ok(&app, &["status"]).contains("active"));
    assert!(
        s.ok(&app, &["variables"]).contains("KEPT=yes"),
        "variables must survive, readable with the same key file"
    );
    assert!(s.ok(&app, &["logs"]).contains("Restarting with the server"));
}

#[test]
fn unreadable_variables_fail_the_deploy_instead_of_being_dropped() {
    let mut s = Server::start();
    s.login();
    let app = s.app("web", &[("index.html", "v1")]);
    s.ok(&app, &["init", "keyed"]);
    s.ok(&app, &["up"]);
    s.ok(&app, &["variables", "set", "NEEDED=1"]);

    // The server comes back with a different key file: the stored value no longer opens.
    std::fs::write(s.data().join("secret.key"), "ab".repeat(32)).unwrap();
    s.restart();
    s.login();
    let out = s.cli(&app, &["up"]);
    let text = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(
        !out.status.success(),
        "a deploy without its variables must not go live"
    );
    assert!(text.contains("variables could not be read"), "{text}");
    assert!(!s.cli(&app, &["variables"]).status.success());
    assert_ne!(
        s.site("web.keyed.localhost", "/").0,
        200,
        "nothing may be served without its variables"
    );
}

/// Both streams of a finished CLI command as one string.
fn printed(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

#[test]
fn the_cli_lists_links_and_adds_services() {
    let s = Server::start();
    let root = s.dir.path().to_path_buf();

    // Not logged in yet: commands say so instead of failing obscurely.
    let out = s.cli(&root, &["list"]);
    assert!(!out.status.success());
    assert!(printed(&out).contains("freeway login"), "{}", printed(&out));

    // A wrong token is refused at login, and nothing is saved.
    let out = s.cli(
        &root,
        &["login", "--server", &s.api, "--token", "freeway_wrong"],
    );
    assert!(!out.status.success(), "{}", printed(&out));
    assert!(!s.cli(&root, &["list"]).status.success());
    // Half of the pair is not enough.
    assert!(!s
        .cli(&root, &["login", "--server", &s.api])
        .status
        .success());
    // A data folder no server has used.
    let out = s.cli(
        &root,
        &[
            "login",
            "--data-dir",
            root.join("nowhere").to_str().unwrap(),
        ],
    );
    assert!(
        printed(&out).contains("no freeway server has run"),
        "{}",
        printed(&out)
    );

    s.ok(&root, &["login", "--server", &s.api, "--token", &s.token]);
    assert!(s.ok(&root, &["list"]).contains("No projects yet"));

    // A folder that is not linked explains what to do.
    let out = s.cli(&root, &["status"]);
    assert!(!out.status.success());
    assert!(printed(&out).contains("freeway init"), "{}", printed(&out));

    let app = s.app("site", &[("index.html", "hello")]);
    s.ok(&app, &["init", "shop"]);
    // Linked to a project but to no service yet.
    let out = s.ok(&app, &["status"]);
    assert!(out.contains("No services yet"), "{out}");
    assert!(!s.cli(&app, &["logs"]).status.success());
    s.ok(&app, &["up"]);

    let listing = s.ok(&root, &["list"]);
    assert!(listing.contains("shop"), "{listing}");
    let row = listing
        .lines()
        .find(|l| l.trim_start().starts_with("site"))
        .expect("no row for the service");
    assert!(
        row.contains("active") && row.contains("http://site.shop.localhost"),
        "{row}"
    );

    // A second folder joins the same project and service by name.
    let other = s.app("elsewhere", &[("index.html", "from the second folder")]);
    let out = s.cli(&other, &["link", "shop", "nope"]);
    assert!(
        printed(&out).contains("has no service named nope"),
        "{}",
        printed(&out)
    );
    assert!(!s.cli(&other, &["link", "no-such-project"]).status.success());
    assert!(s
        .ok(&other, &["link", "shop", "site"])
        .contains("Linked this folder to shop / site"));
    s.ok(&other, &["up"]);
    assert_eq!(
        s.site("site.shop.localhost", "/"),
        (200, "from the second folder".into())
    );
    assert!(s
        .ok(&other, &["domain"])
        .contains("http://site.shop.localhost"));

    // `up --service` picks a service by name, creating it if it is new.
    let third = s.app("third", &[("index.html", "third")]);
    assert!(s
        .ok(&third, &["link", "shop"])
        .contains("Linked this folder to shop"));
    let out = s.ok(&third, &["up", "--service", "extra"]);
    assert!(out.contains("Created service extra."), "{out}");
    assert_eq!(s.site("extra.shop.localhost", "/"), (200, "third".into()));
    s.ok(&third, &["up", "--service", "site", "--detach"]);

    // `--service` works on another service of the project from any linked
    // folder, without changing what the folder is linked to.
    s.ok(
        &other,
        &["--service", "extra", "variables", "set", "ONLY_EXTRA=1"],
    );
    assert!(s
        .ok(&other, &["variables", "-s", "extra"])
        .contains("ONLY_EXTRA=1"));
    assert!(!s.ok(&other, &["variables"]).contains("ONLY_EXTRA"));
    assert!(s
        .ok(&other, &["domain", "--service", "extra"])
        .contains("http://extra.shop.localhost"));
    assert!(s
        .ok(&other, &["logs", "--service", "extra"])
        .contains("Live at http://extra.shop.localhost"));
    assert!(s
        .ok(&other, &["deploy", "--service", "extra"])
        .contains("Live at http://extra.shop.localhost"));
    assert!(s
        .ok(&other, &["domain"])
        .contains("http://site.shop.localhost"));
    let out = s.cli(&other, &["logs", "--service", "nope"]);
    assert!(!out.status.success());
    assert!(
        printed(&out).contains("no service named nope") && printed(&out).contains("extra, site")
            || printed(&out).contains("site, extra"),
        "{}",
        printed(&out)
    );

    // A plain service is created but has nothing to deploy yet.
    let out = s.ok(&third, &["add", "api"]);
    assert!(
        out.contains("Added service api.") && !out.contains("Live at"),
        "{out}"
    );
    let listing = s.ok(&root, &["list"]);
    let row = listing
        .lines()
        .find(|l| l.trim_start().starts_with("api"))
        .expect("no row for api");
    assert!(row.contains("not deployed"), "{row}");

    let out = s.cli(&third, &["add", "x", "--template", "oracle"]);
    assert!(
        printed(&out).contains("the templates are postgres, mysql, mongodb, redis and s3"),
        "{}",
        printed(&out)
    );

    // Templates set up the image, the port and the variables. This server
    // runs without containers, so the deployment itself is refused.
    let out = s.cli(&third, &["add", "db", "--template", "postgres"]);
    let text = printed(&out);
    assert!(text.contains("Added service db."), "{text}");
    assert!(text.contains("${{db.DATABASE_URL}}"), "{text}");
    assert!(text.contains("need the docker runtime"), "{text}");
    assert!(
        !out.status.success(),
        "a failed deployment must fail the command"
    );
    let text = printed(&s.cli(&third, &["add", "cache", "--template", "redis"]));
    assert!(text.contains("${{cache.REDIS_URL}}"), "{text}");

    let (_, detail) = s.api("GET", "/projects/shop", None);
    let find = |name: &str| {
        detail["services"]
            .as_array()
            .unwrap()
            .iter()
            .find(|x| x["service"]["name"] == name)
            .unwrap_or_else(|| panic!("no service {name}"))["service"]
            .clone()
    };
    let (db, cache) = (find("db"), find("cache"));
    assert_eq!(db["image"], "postgres:16");
    assert_eq!(db["port"], 5432);
    assert_eq!(db["volume_path"], "/var/lib/postgresql/data");
    assert_eq!(cache["image"], "redis:7");
    assert_eq!(cache["volume_path"], "/data");
    let (_, vars) = s.api(
        "GET",
        &format!("/services/{}/variables", db["id"].as_str().unwrap()),
        None,
    );
    let password = vars["POSTGRES_PASSWORD"]
        .as_str()
        .expect("no generated password");
    assert_eq!(password.len(), 32);
    assert_eq!(
        vars["DATABASE_URL"],
        format!("postgresql://postgres:{password}@db:5432/app")
    );
    let (_, vars) = s.api(
        "GET",
        &format!("/services/{}/variables", cache["id"].as_str().unwrap()),
        None,
    );
    let password = vars["REDIS_PASSWORD"]
        .as_str()
        .expect("no generated password");
    assert_eq!(password.len(), 32);
    assert_eq!(
        vars["REDIS_URL"],
        format!("redis://default:{password}@cache:6379")
    );
    assert!(cache["start_command"]
        .as_str()
        .is_some_and(|c| c.contains("requirepass") && !c.contains(password)));

    // Environments: list, create and switch.
    assert!(s.ok(&other, &["environment"]).contains("* production"));
    let out = s.ok(&other, &["environment", "staging"]);
    assert!(
        out.contains("Created environment staging.")
            && out.contains("now uses the staging environment"),
        "{out}"
    );
    let out = s.ok(&other, &["environment"]);
    assert!(
        out.contains("* staging") && out.contains("  production"),
        "{out}"
    );
    let out = s.ok(&other, &["environment", "production"]);
    assert!(!out.contains("Created"), "{out}");

    // One that starts with another's variables, and is deleted with its data.
    s.ok(&other, &["variables", "set", "WHERE=prod"]);
    s.ok(&other, &["variables", "--shared", "set", "ALL=shared"]);
    let out = s.ok(&other, &["environment", "trial", "--from", "production"]);
    assert!(out.contains("with the variables of production"), "{out}");
    assert!(s.ok(&other, &["variables"]).contains("WHERE=prod"));
    assert!(s
        .ok(&other, &["variables", "--shared"])
        .contains("ALL=shared"));
    s.ok(&other, &["variables", "set", "WHERE=trial"]);
    assert!(!s
        .cli(&other, &["environment", "trial", "--from", "production"])
        .status
        .success());
    assert!(!s
        .cli(&other, &["environment", "new", "--from", "nosuch"])
        .status
        .success());
    let out = printed(&s.cli(&other, &["environment", "trial", "--delete"]));
    assert!(out.contains("with --yes"), "{out}");
    let out = s.ok(&other, &["environment", "trial", "--delete", "--yes"]);
    assert!(out.contains("now uses the production"), "{out}");
    let listed = s.ok(&other, &["environment"]);
    assert!(
        !listed.contains("trial") && !listed.contains("new"),
        "{listed}"
    );
    assert!(s.ok(&other, &["variables"]).contains("WHERE=prod"));
    let out = printed(&s.cli(&other, &["environment", "production", "--delete", "--yes"]));
    assert!(out.contains("goes with the whole project"), "{out}");

    // Deleting needs --yes, then really deletes.
    // Another service of the project: this folder stays linked to its own.
    s.ok(&other, &["add", "spare"]);
    let out = printed(&s.cli(&other, &["-s", "spare", "delete"]));
    assert!(out.contains("the service named with -s"), "{out}");
    let before = std::fs::read_to_string(other.join(".freeway.json")).unwrap();
    s.ok(&other, &["-s", "spare", "delete", "--yes"]);
    let after = std::fs::read_to_string(other.join(".freeway.json")).unwrap();
    assert_eq!(before, after);

    let out = s.cli(&other, &["delete"]);
    assert!(
        printed(&out).contains("Run it again with --yes"),
        "{}",
        printed(&out)
    );
    assert_eq!(s.site("site.shop.localhost", "/").0, 200);
    assert!(s.ok(&other, &["delete", "--yes"]).contains("Deleted."));
    assert_eq!(s.site("site.shop.localhost", "/").0, 404);
    let out = s.cli(&other, &["delete", "--project"]);
    assert!(
        printed(&out).contains("the whole project"),
        "{}",
        printed(&out)
    );
    s.ok(&other, &["delete", "--project", "--yes"]);
    assert!(!other.join(".freeway.json").exists());
    assert!(s.ok(&root, &["list"]).contains("No projects yet"));
}

#[test]
fn tokens_can_be_created_listed_and_revoked() {
    let s = Server::start();
    s.login();
    let root = s.dir.path().to_path_buf();
    let with = |token: &str| {
        s.http
            .get(format!("{}/api/v1/projects", s.api))
            .bearer_auth(token)
            .send()
            .unwrap()
            .status()
            .as_u16()
    };

    // A fresh server has the admin token only, and will not give it up.
    let listing = s.ok(&root, &["token", "list"]);
    assert_eq!(listing.lines().count(), 1, "{listing}");
    assert!(listing.contains("admin"));
    assert!(
        !listing.contains("freeway_"),
        "a listing must never show a token"
    );
    let admin_id = listing.split_whitespace().next().unwrap().to_string();
    let out = s.cli(&root, &["token", "revoke", &admin_id]);
    assert!(!out.status.success());
    assert!(
        printed(&out).contains("the only token"),
        "{}",
        printed(&out)
    );
    assert_eq!(with(&s.token), 200);

    // A new token works straight away and is shown exactly once.
    let out = s.ok(&root, &["token", "create", "ci"]);
    let ci = out
        .split_whitespace()
        .find(|w| w.starts_with("freeway_"))
        .expect("the new token was not printed")
        .to_string();
    assert_ne!(ci, s.token);
    assert_eq!(with(&ci), 200);
    let listing = s.ok(&root, &["token", "list"]);
    assert_eq!(listing.lines().count(), 2, "{listing}");
    assert!(!listing.contains("freeway_"));
    let ci_id = listing
        .lines()
        .find(|l| l.ends_with("ci"))
        .and_then(|l| l.split_whitespace().next())
        .unwrap()
        .to_string();

    // Revoking cuts it off at once; the other token is untouched.
    assert!(s
        .ok(&root, &["token", "revoke", &ci_id])
        .contains("Revoked"));
    assert_eq!(with(&ci), 401);
    assert_eq!(with(&s.token), 200);
    assert!(!s.cli(&root, &["token", "revoke", &ci_id]).status.success());
    assert!(!s
        .cli(&root, &["token", "create", "bad name!"])
        .status
        .success());

    // One for a while only.
    let out = s.ok(&root, &["token", "create", "guest", "--expires", "2h"]);
    assert!(out.contains("expires in 2 h"), "{out}");
    let listing = s.ok(&root, &["token", "list"]);
    let of = |name: &str| listing.lines().find(|l| l.contains(name)).unwrap();
    assert!(of("guest").contains("never used"), "{listing}");
    assert!(of("guest").contains("(expires in"), "{listing}");
    assert!(of("admin ").contains("used "), "{listing}");
    let bad = s.cli(&root, &["token", "create", "guest2", "--expires", "soon"]);
    assert!(!bad.status.success());

    // Who did it is on record, and not what the tokens are.
    let done = s.ok(&root, &["activity", "--all"]);
    assert!(
        done.contains("admin          created the token ci"),
        "{done}"
    );
    assert!(
        done.contains("admin          revoked the token ci"),
        "{done}"
    );
    assert!(!done.contains("freeway_"), "{done}");
    let one = s.ok(&root, &["activity", "--all", "--limit", "1"]);
    assert_eq!(one.lines().count(), 1, "{one}");
    let app = s.app("noted", &[("index.html", "hi")]);
    s.ok(&app, &["init", "noted"]);
    s.ok(&app, &["up"]);
    let done = s.ok(&app, &["activity"]);
    let last = done.lines().next().unwrap();
    assert!(
        last.contains("admin") && last.contains("deployed noted"),
        "{done}"
    );
    assert!(!done.contains("token"), "only this project's: {done}");

    // The admin token can be replaced: make another, then revoke the admin one.
    let out = s.ok(&root, &["token", "create", "laptop"]);
    let laptop = out
        .split_whitespace()
        .find(|w| w.starts_with("freeway_"))
        .unwrap()
        .to_string();
    let revoke = s
        .http
        .delete(format!("{}/api/v1/tokens/{admin_id}", s.api))
        .bearer_auth(&laptop)
        .send()
        .unwrap();
    assert_eq!(revoke.status().as_u16(), 200);
    assert_eq!(with(&s.token), 401);
    assert_eq!(with(&laptop), 200);

    // Roles: a token that may only look, and one that may also deploy.
    let made = |name: &str, role: &str| -> (String, String) {
        let res = s
            .http
            .post(format!("{}/api/v1/tokens", s.api))
            .bearer_auth(&laptop)
            .json(&json!({ "name": name, "role": role }))
            .send()
            .unwrap();
        assert_eq!(res.status().as_u16(), 200);
        let v: Value = res.json().unwrap();
        assert_eq!(v["role"], role);
        (
            v["token"].as_str().unwrap().to_string(),
            v["id"].as_str().unwrap().to_string(),
        )
    };
    let ask = |token: &str, method: &str, path: &str, body: Option<Value>| -> u16 {
        let url = format!("{}/api/v1{path}", s.api);
        let req = match method {
            "GET" => s.http.get(url),
            "POST" => s.http.post(url),
            "PUT" => s.http.put(url),
            "PATCH" => s.http.patch(url),
            _ => s.http.delete(url),
        };
        let req = req.bearer_auth(token);
        let req = match body {
            Some(b) => req.json(&b),
            None => req,
        };
        req.send().unwrap().status().as_u16()
    };
    assert_eq!(
        ask(
            &laptop,
            "POST",
            "/projects",
            Some(json!({ "name": "roles" }))
        ),
        200
    );
    let res = s
        .http
        .post(format!("{}/api/v1/projects/roles/services", s.api))
        .bearer_auth(&laptop)
        .json(&json!({ "name": "web" }))
        .send()
        .unwrap();
    let svc = res.json::<Value>().unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let (reader, reader_id) = made("viewer", "read");
    let (deployer, _) = made("ci-deploy", "deploy");
    let vars = format!("/services/{svc}/variables");
    for token in [&reader, &deployer] {
        // Looking is allowed, but not at secrets or at who else has access.
        assert_eq!(ask(token, "GET", "/projects", None), 200);
        assert_eq!(ask(token, "GET", &format!("/services/{svc}"), None), 200);
        assert_eq!(ask(token, "GET", &vars, None), 403);
        assert_eq!(ask(token, "GET", "/tokens", None), 403);
        // Changing things is not.
        let name = json!({ "name": "more" });
        assert_eq!(ask(token, "POST", "/projects", Some(name.clone())), 403);
        assert_eq!(ask(token, "POST", "/tokens", Some(name)), 403);
        assert_eq!(
            ask(
                token,
                "PUT",
                &vars,
                Some(json!({ "set": { "A": "1" }, "unset": [] }))
            ),
            403
        );
        assert_eq!(
            ask(
                token,
                "PATCH",
                &format!("/services/{svc}"),
                Some(json!({ "port": 1 }))
            ),
            403
        );
        assert_eq!(
            ask(
                token,
                "POST",
                &format!("/services/{svc}/run"),
                Some(json!({ "command": "id" }))
            ),
            403
        );
        assert_eq!(
            ask(token, "POST", &format!("/services/{svc}/shell"), None),
            403
        );
        assert_eq!(ask(token, "DELETE", &format!("/services/{svc}"), None), 403);
        assert_eq!(ask(token, "DELETE", "/projects/roles", None), 403);
        assert_eq!(
            ask(token, "DELETE", &format!("/tokens/{reader_id}"), None),
            403
        );
    }
    // Deploying is for the deploy token only. (Nothing to deploy yet: the
    // request gets past the door and is turned down for that reason.)
    let deploy = format!("/services/{svc}/deploy");
    assert_eq!(ask(&reader, "POST", &deploy, None), 403);
    assert_ne!(ask(&deployer, "POST", &deploy, None), 403);
    assert_ne!(ask(&deployer, "POST", &deploy, None), 401);
    // An unknown role is refused, and the listing says who may do what.
    assert_eq!(
        ask(
            &laptop,
            "POST",
            "/tokens",
            Some(json!({ "name": "x", "role": "root" }))
        ),
        400
    );
    // A token for one project: everything in it, nothing outside it.
    let name = json!({ "name": "elsewhere" });
    assert_eq!(ask(&laptop, "POST", "/projects", Some(name)), 200);
    let res = s
        .http
        .post(format!("{}/api/v1/projects/elsewhere/services", s.api))
        .bearer_auth(&laptop)
        .json(&json!({ "name": "web" }))
        .send()
        .unwrap();
    let other_svc = res.json::<Value>().unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let res = s
        .http
        .post(format!("{}/api/v1/tokens", s.api))
        .bearer_auth(&laptop)
        .json(&json!({ "name": "roles-only", "role": "admin", "project": "roles" }))
        .send()
        .unwrap();
    assert_eq!(res.status().as_u16(), 200);
    let v: Value = res.json().unwrap();
    assert_eq!(v["project"], "roles");
    let scoped = v["token"].as_str().unwrap().to_string();
    let scoped_id = v["id"].as_str().unwrap().to_string();
    assert_eq!(ask(&scoped, "GET", &format!("/services/{svc}"), None), 200);
    assert_eq!(ask(&scoped, "GET", &vars, None), 200);
    assert_eq!(ask(&scoped, "GET", "/projects/roles", None), 200);
    for (method, path) in [
        ("GET", "/projects/elsewhere".to_string()),
        ("GET", "/projects/elsewher%65".to_string()),
        ("DELETE", "/projects/elsewhere".to_string()),
        ("GET", format!("/services/{other_svc}")),
        ("GET", format!("/services/{other_svc}/variables")),
        ("DELETE", format!("/services/{other_svc}")),
        ("GET", "/tokens".to_string()),
        ("DELETE", format!("/tokens/{scoped_id}")),
    ] {
        assert_eq!(ask(&scoped, method, &path, None), 403, "{method} {path}");
    }
    let more = json!({ "name": "more" });
    assert_eq!(ask(&scoped, "POST", "/projects", Some(more.clone())), 403);
    assert_eq!(ask(&scoped, "POST", "/tokens", Some(more)), 403);
    // It sees its own project in the list and no other.
    let listed: Value = s
        .http
        .get(format!("{}/api/v1/projects", s.api))
        .bearer_auth(&scoped)
        .send()
        .unwrap()
        .json()
        .unwrap();
    let names: Vec<&str> = listed
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["roles"]);
    // A token cannot be made for a project that is not there.
    let nowhere = json!({ "name": "x", "project": "nosuch" });
    assert_eq!(ask(&laptop, "POST", "/tokens", Some(nowhere)), 404);
    // It may do everything in its project, deleting it included; and it
    // goes with the project.
    assert_eq!(ask(&scoped, "DELETE", "/projects/roles", None), 200);
    assert_eq!(ask(&scoped, "GET", "/projects", None), 401);
    assert_eq!(ask(&laptop, "DELETE", "/projects/elsewhere", None), 200);

    // The last token that may do everything cannot go, however many others there are.
    let laptop_id = {
        let res = s
            .http
            .get(format!("{}/api/v1/tokens", s.api))
            .bearer_auth(&laptop)
            .send()
            .unwrap();
        let all: Value = res.json().unwrap();
        let all = all.as_array().unwrap().clone();
        assert!(all
            .iter()
            .any(|t| t["name"] == "viewer" && t["role"] == "read"));
        assert!(all
            .iter()
            .any(|t| t["name"] == "ci-deploy" && t["role"] == "deploy"));
        let mine = all.iter().find(|t| t["name"] == "laptop").unwrap();
        assert_eq!(mine["role"], "admin");
        mine["id"].as_str().unwrap().to_string()
    };
    assert_eq!(
        ask(&laptop, "DELETE", &format!("/tokens/{laptop_id}"), None),
        409
    );
    assert_eq!(
        ask(&laptop, "DELETE", &format!("/tokens/{reader_id}"), None),
        200
    );
    assert_eq!(ask(&reader, "GET", "/projects", None), 401);

    // Tokens are not readable from the database file.
    let db = std::fs::read(s.data().join("freeway.db")).unwrap();
    let wal = std::fs::read(s.data().join("freeway.db-wal")).unwrap_or_default();
    for secret in [&laptop, &ci] {
        let needle = secret.as_bytes();
        assert!(!db.windows(needle.len()).any(|w| w == needle));
        assert!(!wal.windows(needle.len()).any(|w| w == needle));
    }
}

/// The port of a service's active deployment.
fn active_port(s: &Server, project: &str, service: &str) -> u16 {
    let (_, detail) = s.api("GET", &format!("/projects/{project}"), None);
    detail["services"]
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["service"]["name"] == service)
        .and_then(|x| x["active"]["host_port"].as_u64())
        .unwrap_or_else(|| panic!("no active deployment with a port for {service}: {detail}"))
        as u16
}

fn listening(port: u16) -> bool {
    std::net::TcpStream::connect_timeout(
        &std::net::SocketAddr::from(([127, 0, 0, 1], port)),
        Duration::from_millis(500),
    )
    .is_ok()
}

#[test]
fn a_start_that_finds_its_port_taken_is_tried_once_more() {
    let s = Server::start();
    s.login();
    // The first start says what an app says when another program holds its
    // port, and exits. The second serves.
    let start = if cfg!(windows) {
        format!("if exist tried (\"{BIN}\" static-serve .) else (echo x> tried & echo error: Address already in use & exit 1)")
    } else {
        format!("if [ -f tried ]; then exec \"{BIN}\" static-serve .; else touch tried; echo 'error: Address already in use'; exit 1; fi")
    };
    let app = s.app("unlucky", &[("index.html", "second time lucky")]);
    std::fs::write(app.join("Procfile"), format!("web: {start}\n")).unwrap();
    s.ok(&app, &["init", "ports"]);
    let out = s.ok(&app, &["up"]);
    assert!(out.contains("was taken by another program"), "{out}");
    assert_eq!(
        s.site("unlucky.ports.localhost", "/").1,
        "second time lucky"
    );

    // An app that fails for any other reason is not started twice, and one
    // that keeps saying its port is taken is given up on after the second go.
    let broken = s.app("broken", &[("index.html", "never")]);
    s.ok(&broken, &["link", "ports"]);
    let up_says = |line: &str| {
        std::fs::write(broken.join("Procfile"), format!("web: {line}\n")).unwrap();
        let out = s.cli(&broken, &["up", "--service", "broken"]);
        assert!(!out.status.success());
        String::from_utf8_lossy(&out.stdout).to_string() + &String::from_utf8_lossy(&out.stderr)
    };
    let said = up_says("echo something else went wrong && exit 1");
    assert!(!said.contains("was taken by another program"), "{said}");
    let said = up_says("echo Address already in use && exit 1");
    assert_eq!(
        said.matches("was taken by another program").count(),
        1,
        "{said}"
    );
}

/// As in `freeway logs | head -1`: once the reader has what it wants, the
/// command ends without a word, and does not report success.
#[test]
fn a_command_whose_reader_has_left_ends_quietly() {
    let s = Server::start();
    s.login();
    let app = s.app("site", &[("index.html", "hello")]);
    s.ok(&app, &["init", "pipes"]);
    s.ok(&app, &["up"]);
    for args in [
        &["status"][..],
        &["logs"],
        &["list"],
        &["run", "--", "echo", "hello"],
    ] {
        let mut child = Command::new(BIN)
            .args(args)
            .current_dir(&app)
            .env("FREEWAY_CONFIG_DIR", s.dir.path().join("config"))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // Gone before the server has answered, so before anything is printed.
        drop(child.stdout.take());
        let out = child.wait_with_output().unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stderr), "", "{args:?}");
        assert_eq!(out.status.code(), Some(141), "{args:?}");
    }
}

/// A server goes on when whatever collected its output has gone, and still
/// shuts down cleanly.
#[test]
fn a_server_outlives_the_reader_of_its_output() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let (mut child, api, _) = spawn_server_printing_to(&data, Stdio::piped);
    std::thread::sleep(Duration::from_millis(500));
    let answer = reqwest::blocking::get(format!("{api}/health"));
    let status = answer.map(|r| r.status().as_u16()).ok();
    drop(child.stdin.take());
    let ended = child.wait().unwrap();
    assert_eq!(status, Some(200), "the server was gone: {ended:?}");
    assert!(ended.success(), "it did not shut down cleanly: {ended:?}");
}

#[test]
fn apps_do_not_outlive_a_server_that_was_killed() {
    let mut s = Server::start();
    s.login();
    // One app the server runs itself, and one started through a shell
    // command, which puts a shell between the server and the app.
    let site = s.app("site", &[("index.html", "plain site")]);
    s.ok(&site, &["init", "orphans"]);
    s.ok(&site, &["up"]);
    let custom = s.app("custom", &[("index.html", "through a shell")]);
    s.ok(&custom, &["link", "orphans"]);
    std::fs::write(
        custom.join("Procfile"),
        format!("web: \"{BIN}\" static-serve .\n"),
    )
    .unwrap();
    s.ok(&custom, &["up", "--service", "custom"]);
    assert_eq!(s.site("custom.orphans.localhost", "/").1, "through a shell");
    let ports = [
        active_port(&s, "orphans", "site"),
        active_port(&s, "orphans", "custom"),
    ];
    for (port, app, name) in [(ports[0], &site, "site"), (ports[1], &custom, "custom")] {
        let tried = Instant::now();
        let first = std::net::TcpStream::connect_timeout(
            &std::net::SocketAddr::from(([127, 0, 0, 1], port)),
            Duration::from_millis(500),
        );
        // Seen to fail once (2026-12-30), so a failure says what it can.
        if let Err(e) = first {
            let took = tried.elapsed();
            let again = listening(port);
            let answer = s.site(&format!("{name}.orphans.localhost"), "/");
            panic!(
                "{name} did not accept a connection on port {port}: {e} after {took:?}; \
                 tried again: {again}; through the proxy: {answer:?}; port now: {}; log:\n{}",
                active_port(&s, "orphans", name),
                printed(&s.cli(app, &["logs"]))
            );
        }
    }

    // Kill the server with no chance to clean up.
    s.child.kill().unwrap();
    s.child.wait().unwrap();
    let started = Instant::now();
    while ports.iter().any(|p| listening(*p)) {
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "apps were still running after the server was killed: ports {ports:?}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }

    // A new server on the same data brings both back.
    let (child, api, proxy) = spawn_server(&s.data());
    (s.child, s.api, s.proxy) = (child, api, proxy);
    let started = Instant::now();
    loop {
        if s.site("site.orphans.localhost", "/") == (200, "plain site".into())
            && s.site("custom.orphans.localhost", "/") == (200, "through a shell".into())
        {
            break;
        }
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "the apps did not come back"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn a_plain_process_that_is_asleep_is_started_by_the_next_requests() {
    let mut s = Server::start();
    s.login();
    let app = s.app("web", &[("index.html", "good morning")]);
    s.ok(&app, &["init", "naps"]);
    s.ok(&app, &["up"]);
    s.ok(&app, &["set", "--sleep-after", "1"]);
    let id = active_id(&s, "naps", "web");

    // A minute without a request, without waiting for it: what putting it to
    // sleep leaves behind is a stopped app and this word.
    assert!(stop_server(&mut s.child));
    let db = rusqlite::Connection::open(s.data().join("freeway.db")).unwrap();
    let noted = db.execute("UPDATE deployments SET status='asleep' WHERE id=?1", [&id]);
    assert_eq!(noted.unwrap(), 1);
    drop(db);
    (s.child, s.api, s.proxy) = spawn_server(&s.data());

    s.login();

    // A new server leaves it asleep.
    let status = s.ok(&app, &["status"]);
    assert!(status.contains("asleep"), "{status}");
    // Nor does a deploy of the service elsewhere take its build away.
    let other = s.app("elsewhere", &[("index.html", "staging")]);
    std::fs::copy(app.join(".freeway.json"), other.join(".freeway.json")).unwrap();
    s.ok(&other, &["environment", "staging"]);
    s.ok(&other, &["up"]);
    // Several requests at once wake it once, and all of them are answered.
    let answers: Vec<(u16, String)> = std::thread::scope(|all| {
        let ask = || s.site("web.naps.localhost", "/");
        let asked: Vec<_> = (0..6).map(|_| all.spawn(ask)).collect();
        asked.into_iter().map(|a| a.join().unwrap()).collect()
    });
    for answer in answers {
        assert_eq!(answer, (200, "good morning".to_string()));
    }
    assert_eq!(
        active_id(&s, "naps", "web"),
        id,
        "nothing was deployed again"
    );
    let log = s.ok(&app, &["logs"]);
    assert_eq!(log.matches("==> Waking for a request").count(), 1, "{log}");
    assert_eq!(log.matches("==> Awake in").count(), 1, "{log}");
}

/// The process of each copy of a deployment's app, by the note its
/// supervisor keeps, once there are `many`.
fn copies_running(s: &Server, id: &str, many: usize) -> std::collections::BTreeMap<String, u32> {
    let began = Instant::now();
    loop {
        let found: std::collections::BTreeMap<_, _> = std::fs::read_dir(s.data().join("logs"))
            .unwrap()
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "pid"))
            .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path()))
            .filter(|(name, _)| name.starts_with(id))
            .filter_map(|(name, at)| {
                let pid = std::fs::read_to_string(at).ok()?.parse().ok()?;
                Some((name, pid))
            })
            .collect();
        if found.len() == many {
            return found;
        }
        assert!(
            began.elapsed() < Duration::from_secs(20),
            "{many} copies wanted, there are {found:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn a_plain_process_runs_as_several_copies() {
    let mut s = Server::start();
    s.login();
    let app = s.app("web", &[("index.html", "one of us")]);
    s.ok(&app, &["init", "crowd"]);
    s.ok(&app, &["up"]);
    s.ok(&app, &["set", "--replicas", "3"]);
    s.ok(&app, &["up"]);
    let id = active_id(&s, "crowd", "web");
    let answers = |s: &Server| s.site("web.crowd.localhost", "/") == (200, "one of us".into());
    let before = copies_running(&s, &id, 3);
    let second = format!("{id}-r2.pid");
    assert!(answers(&s));

    // One dies: the others answer, and it is started again by itself.
    let pid = before[&second].to_string();
    let killed = if cfg!(windows) {
        Command::new("taskkill").args(["/F", "/PID", &pid]).output()
    } else {
        Command::new("kill").args(["-9", &pid]).output()
    };
    assert!(killed.unwrap().status.success());
    let began = Instant::now();
    loop {
        assert!(answers(&s), "a request failed while one copy was away");
        let now = s.data().join("logs").join(&second);
        let now = std::fs::read_to_string(now).unwrap_or_default();
        if !now.is_empty() && now != pid {
            break;
        }
        assert!(began.elapsed() < Duration::from_secs(20), "it stayed away");
        std::thread::sleep(Duration::from_millis(20));
    }
    let after = copies_running(&s, &id, 3);
    for (name, pid) in &before {
        assert_eq!(after[name] == *pid, *name != second, "{name}");
    }
    let log = s.ok(&app, &["logs"]);
    assert!(
        log.contains("Copy 2 exited. Restarting it in 1 s (attempt 1 of 5)"),
        "{log}"
    );

    // All of them come back with the server, and out of sleep.
    for asleep in [false, true] {
        assert!(stop_server(&mut s.child));
        if asleep {
            let db = rusqlite::Connection::open(s.data().join("freeway.db")).unwrap();
            let noted = db.execute("UPDATE services SET sleep_after=1", []);
            assert_eq!(noted.unwrap(), 1);
            let noted = db.execute("UPDATE deployments SET status='asleep' WHERE id=?1", [&id]);
            assert_eq!(noted.unwrap(), 1);
        }
        (s.child, s.api, s.proxy) = spawn_server(&s.data());
        s.login();
        if asleep {
            copies_running(&s, &id, 0);
            assert!(answers(&s), "the first request wakes it");
        }
        copies_running(&s, &id, 3);
        let began = Instant::now();
        while !answers(&s) {
            assert!(began.elapsed() < Duration::from_secs(20));
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    // Back to one, and then none is left.
    s.ok(&app, &["set", "--replicas", "1"]);
    s.ok(&app, &["up"]);
    copies_running(&s, &active_id(&s, "crowd", "web"), 1);
    copies_running(&s, &id, 0);
}

#[test]
fn an_app_wakes_also_when_the_one_who_asked_has_left() {
    let mut s = Server::start();
    s.login();
    let app = s.app("web", &[("index.html", "up at last")]);
    s.ok(&app, &["init", "left"]);
    s.ok(&app, &["up"]);
    s.ok(&app, &["set", "--sleep-after", "1"]);
    let id = active_id(&s, "left", "web");
    for round in 0..3 {
        assert!(stop_server(&mut s.child));
        let db = rusqlite::Connection::open(s.data().join("freeway.db")).unwrap();
        let noted = db.execute("UPDATE deployments SET status='asleep' WHERE id=?1", [&id]);
        assert_eq!(noted.unwrap(), 1);
        drop(db);
        (s.child, s.api, s.proxy) = spawn_server(&s.data());
        s.login();

        // Asks and hangs up, at a different moment each time.
        let mut asker =
            std::net::TcpStream::connect(s.proxy.trim_start_matches("http://")).unwrap();
        std::io::Write::write_all(
            &mut asker,
            b"GET / HTTP/1.1\r\nHost: web.left.localhost\r\n\r\n",
        )
        .unwrap();
        std::thread::sleep(Duration::from_millis(5 + 15 * round));
        drop(asker);
        let began = Instant::now();
        while !s.ok(&app, &["status"]).contains("active") {
            assert!(
                began.elapsed() < Duration::from_secs(15),
                "round {round}: still asleep. {}",
                s.ok(&app, &["logs"])
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    assert_eq!(
        s.site("web.left.localhost", "/"),
        (200, "up at last".into())
    );
}

#[test]
fn a_project_is_deleted_also_when_the_one_who_asked_has_left() {
    let s = Server::start();
    s.login();
    let app = s.app("web", &[("index.html", "here")]);
    s.ok(&app, &["init", "cut"]);
    s.ok(&app, &["up"]);
    for name in ["two", "three", "four"] {
        s.ok(&app, &["add", name]);
        s.ok(&app, &["link", "cut", name]);
        s.ok(&app, &["up"]);
    }
    let token = std::fs::read_to_string(s.data().join("admin-token")).unwrap();
    let mut asker = std::net::TcpStream::connect(s.api.trim_start_matches("http://")).unwrap();
    let request = format!(
        "DELETE /api/v1/projects/cut HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {}\r\n\r\n",
        token.trim()
    );
    std::io::Write::write_all(&mut asker, request.as_bytes()).unwrap();
    // Stopping four apps takes longer than this.
    std::thread::sleep(Duration::from_millis(15));
    drop(asker);
    let began = Instant::now();
    while s.ok(&app, &["list"]).contains("cut") {
        assert!(began.elapsed() < Duration::from_secs(15), "half deleted");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn a_plain_process_is_held_to_its_limits_or_its_log_says_why_not() {
    let s = Server::start();
    s.login();
    let app = s.app("busy", &[("readme.txt", "takes all it gets")]);
    s.ok(&app, &["init", "limits"]);
    let round = if cfg!(windows) {
        "for /L %i in (0,0,1) do @rem"
    } else {
        "while :; do :; done"
    };
    s.cli(&app, &["up", "--detach"]);
    let limits = ["--memory", "256", "--cpus", "0.2"];
    s.ok(&app, &["set", "--start", round, "--worker", "on"]);
    s.ok(&app, &[&["set"], &limits[..]].concat());
    s.ok(&app, &["up"]);
    let log = s.ok(&app, &["logs"]);
    let stats = s.ok(&app, &["stats"]);
    let used: f64 = stats
        .lines()
        .find_map(|l| l.strip_prefix("Processor")?.trim().split('%').next())
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| panic!("{stats}"));
    let applied = !log.contains("limits are not applied");
    assert!(applied || cfg!(unix), "{log}");
    if !applied {
        assert!(!stats.contains("of 256 MiB"), "{stats}");
        assert!(used > 50.0, "{stats}");
    } else {
        assert!(stats.contains("of 256 MiB"), "{stats}");
        assert!((5.0..40.0).contains(&used), "{stats}");
    }
}

#[test]
fn health_checks_volumes_and_rollback() {
    let s = Server::start();
    s.login();
    let app = s.app("web", &[("index.html", "one"), ("ok.html", "healthy")]);
    s.ok(&app, &["init", "extras"]);
    s.ok(&app, &["up"]);
    let link: Value =
        serde_json::from_str(&std::fs::read_to_string(app.join(".freeway.json")).unwrap()).unwrap();
    let service = link["service"].as_str().unwrap().to_string();
    let first = active_id(&s, "extras", "web");

    // A health check path that answers lets the deployment go live; the
    // service also gets a folder that outlives its deployments.
    s.ok(
        &app,
        &["set", "--healthcheck", "/ok.html", "--volume", "/data"],
    );
    std::fs::write(app.join("index.html"), "two").unwrap();
    let out = s.ok(&app, &["up"]);
    assert!(out.contains("Live at"), "{out}");
    assert_eq!(s.site("web.extras.localhost", "/").1, "two");
    let volume = s
        .data()
        .join("volumes")
        .join(format!("{service}-production"));
    assert!(volume.is_dir(), "no volume folder at {}", volume.display());

    // Going back: the replaced build is still stored, so the first
    // deployment can be brought back by its id.
    let out = s.ok(&app, &["deploy", &first]);
    assert!(out.contains("Live at"), "{out}");
    assert_eq!(s.site("web.extras.localhost", "/").1, "one");
    assert!(volume.is_dir(), "a rollback must not lose the volume");

    // Only the last few replaced builds are kept. After four more versions
    // the first one is gone, and going back to it is refused with a reason
    // while the current version keeps serving.
    for version in ["three", "four", "five", "six"] {
        std::fs::write(app.join("index.html"), version).unwrap();
        s.ok(&app, &["up"]);
    }
    assert_eq!(s.site("web.extras.localhost", "/").1, "six");
    let old_build = s.data().join("builds").join(&first);
    let started = Instant::now();
    while old_build.exists() {
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "a build older than the kept ones was never removed"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    let builds = std::fs::read_dir(s.data().join("builds")).unwrap().count();
    assert_eq!(
        builds, 4,
        "the active build and the three before it are kept"
    );
    let out = s.cli(&app, &["deploy", &first]);
    let text = printed(&out);
    assert!(!out.status.success(), "{text}");
    assert!(text.contains("no longer stored"), "{text}");
    assert_eq!(s.site("web.extras.localhost", "/").1, "six");

    // Unknown ids are an error, not a crash.
    assert!(!s.cli(&app, &["deploy", "no-such-id"]).status.success());
}

/// Not a test: the app that the tests below deploy, so that they need no other
/// program on the machine. It holds the port in `lock.txt` and answers every
/// request with `version.txt`, one for `/slow` after three seconds, and one
/// for `/data` with what is in its volume.
#[test]
#[ignore = "an app for another test"]
fn app_that_locks_its_data() {
    use std::io::{Read, Write};
    let Ok(port) = std::env::var("PORT") else {
        return;
    };
    let read = |file: &str| std::fs::read_to_string(file).unwrap();
    let Ok(_held) = std::net::TcpListener::bind(format!("127.0.0.1:{}", read("lock.txt"))) else {
        println!("the data is in use");
        std::process::exit(1);
    };
    let version = read("version.txt");
    if version == "broken" {
        std::process::exit(1);
    }
    std::thread::sleep(Duration::from_millis(700));
    let listener = std::net::TcpListener::bind(format!("127.0.0.1:{port}")).unwrap();
    for mut client in listener.incoming().flatten() {
        let version = version.clone();
        std::thread::spawn(move || {
            let mut asked = [0; 4096];
            let n = client.read(&mut asked).unwrap_or(0);
            if asked[..n].starts_with(b"GET /slow") {
                std::thread::sleep(Duration::from_secs(3));
            }
            let version = match std::env::var("FREEWAY_VOLUME_DIR") {
                Ok(dir) if asked[..n].starts_with(b"GET /data") => {
                    std::fs::read_to_string(PathBuf::from(dir).join("data.txt")).unwrap_or_default()
                }
                _ => version,
            };
            let _ = write!(
                client,
                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{version}",
                version.len()
            );
        });
    }
}

/// A folder with that app in it.
fn locking_app(s: &Server, name: &str, lock: u16) -> PathBuf {
    let this = std::env::current_exe().unwrap();
    s.app(
        name,
        &[
            (
                "Procfile",
                &format!(
                    "web: \"{}\" app_that_locks_its_data --exact --ignored --nocapture\n",
                    this.display()
                ),
            ),
            ("lock.txt", &lock.to_string()),
            ("version.txt", "one"),
        ],
    )
}

/// Deleting an environment stops what runs in it and takes its data, and
/// touches nothing of the others.
#[test]
fn deleting_an_environment_leaves_the_others_running() {
    let s = Server::start();
    s.login();
    let app = locking_app(&s, "web", 0);
    s.ok(&app, &["init", "envs"]);
    s.ok(&app, &["add", "web"]);
    s.ok(&app, &["link", "envs", "web"]);
    s.ok(&app, &["set", "--volume", "/data"]);
    s.ok(&app, &["up"]);
    s.ok(&app, &["environment", "trial", "--from", "production"]);
    s.ok(&app, &["up"]);
    let folders = || -> Vec<String> {
        let all = std::fs::read_dir(s.data().join("volumes")).unwrap();
        all.map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect()
    };
    assert_eq!(folders().len(), 2, "{:?}", folders());
    assert_eq!(s.site("web.trial.envs.localhost", "/").1, "one");
    s.ok(&app, &["environment", "trial", "--delete", "--yes"]);
    assert_eq!(s.site("web.trial.envs.localhost", "/").0, 404);
    assert_eq!(s.site("web.envs.localhost", "/").1, "one");
    let left = folders();
    assert!(
        left.len() == 1 && left[0].ends_with("-production"),
        "{left:?}"
    );
}

/// The version that is replaced finishes what it was answering.
#[test]
fn a_request_in_progress_survives_a_deploy() {
    let s = Server::start();
    s.login();
    // Any free port: these two versions may run side by side.
    let app = locking_app(&s, "web", 0);
    s.ok(&app, &["init", "drain"]);
    s.ok(&app, &["up"]);
    std::fs::write(app.join("version.txt"), "two").unwrap();
    let (slow, during) = std::thread::scope(|scope| {
        let slow = scope.spawn(|| s.site("web.drain.localhost", "/slow"));
        std::thread::sleep(Duration::from_millis(200));
        s.ok(&app, &["up"]);
        let during = s.site("web.drain.localhost", "/").1;
        (slow.join().unwrap(), during)
    });
    assert_eq!(slow, (200, "one".to_string()));
    assert_eq!(
        during,
        "two",
        "new requests do not wait for the old one; a second try says {:?}\n{}\n{}",
        s.site("web.drain.localhost", "/"),
        printed(&s.cli(&app, &["status"])),
        printed(&s.cli(&app, &["logs"]))
    );
}

/// Two versions of an app must never have the same data open: a database
/// would refuse to start, or damage it. The port this app holds stands for
/// the lock on its data.
#[test]
fn versions_that_share_a_volume_never_run_at_the_same_time() {
    let lock = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let s = Server::start();
    s.login();
    let app = locking_app(&s, "store", lock);
    s.ok(&app, &["init", "keep"]);
    s.ok(&app, &["add", "store"]);
    s.ok(&app, &["link", "keep", "store"]);
    s.ok(&app, &["set", "--volume", "/data"]);
    s.ok(&app, &["up"]);
    assert_eq!(s.site("store.keep.localhost", "/").1, "one");

    // Requests that arrive in between wait for the new version.
    std::fs::write(app.join("version.txt"), "two").unwrap();
    let done = std::sync::atomic::AtomicBool::new(false);
    let answers = std::thread::scope(|scope| {
        let asking = scope.spawn(|| {
            let mut answers = Vec::new();
            while !done.load(std::sync::atomic::Ordering::Relaxed) {
                answers.push(s.site("store.keep.localhost", "/"));
                std::thread::sleep(Duration::from_millis(20));
            }
            answers
        });
        let slow = scope.spawn(|| s.site("store.keep.localhost", "/slow"));
        std::thread::sleep(Duration::from_millis(200));
        let out = s.cli(&app, &["up"]);
        let slow = slow.join();
        // Before anything can fail here: the other thread runs until told.
        done.store(true, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(slow.unwrap(), (200, "one".to_string()));
        assert!(out.status.success(), "{}", printed(&out));
        asking.join().unwrap()
    });
    assert_eq!(s.site("store.keep.localhost", "/").1, "two");
    let refused: Vec<_> = answers.iter().filter(|a| a.0 != 200).collect();
    assert!(
        refused.is_empty(),
        "{} of {}: {refused:?}",
        refused.len(),
        answers.len()
    );

    // A version that does not start: the one before it comes back.
    let before = active_id(&s, "keep", "store");
    std::fs::write(app.join("version.txt"), "broken").unwrap();
    assert!(!s.cli(&app, &["up"]).status.success());
    assert_eq!(s.site("store.keep.localhost", "/").1, "two");
    assert_eq!(active_id(&s, "keep", "store"), before);
}

/// Backups without a container engine: the volume is a folder.
#[test]
fn a_server_whose_disk_is_lost_is_rebuilt_from_the_copies() {
    let mut s = Server::start();
    let copies = s.data().with_file_name("copies");
    s.login();
    let app = locking_app(&s, "store", 0);
    s.ok(&app, &["init", "lost"]);
    s.ok(&app, &["add", "store"]);
    s.ok(&app, &["link", "lost", "store"]);
    s.ok(&app, &["set", "--volume", "/data"]);
    s.ok(&app, &["variables", "set", "COLOUR=blue"]);
    s.ok(&app, &["up"]);
    let link: Value =
        serde_json::from_str(&std::fs::read_to_string(app.join(".freeway.json")).unwrap()).unwrap();
    let id = link["service"].as_str().unwrap().to_string();
    let volume = |s: &Server| s.data().join("volumes").join(format!("{id}-production"));
    std::fs::write(volume(&s).join("precious.txt"), "years of work").unwrap();
    s.ok(&app, &["backup"]);

    // Copied from the start of the server that is told to, what was there
    // before too.
    std::fs::create_dir(&copies).unwrap();
    s.restart();
    s.login();
    let folder = copies.join("backups").join(format!("lost-store-{id}"));
    let copy = {
        let began = Instant::now();
        loop {
            let found = std::fs::read_dir(&folder).ok().and_then(|files| {
                files
                    .flatten()
                    .map(|f| f.path())
                    .find(|p| p.to_string_lossy().ends_with(".tar.gz"))
            });
            let database = copies.join("server").read_dir().ok().and_then(|files| {
                files
                    .flatten()
                    .map(|f| f.path())
                    .find(|p| p.extension().is_some_and(|e| e == "db"))
            });
            if let (Some(backup), Some(database)) = (found, database) {
                break (backup, database);
            }
            assert!(began.elapsed() < Duration::from_secs(20), "nothing copied");
            std::thread::sleep(Duration::from_millis(50));
        }
    };

    // The disk is gone. What is left: the copies and the key, kept elsewhere.
    let key = std::fs::read(s.data().join("secret.key")).unwrap();
    assert!(stop_server(&mut s.child));
    std::fs::rename(s.data(), s.data().with_file_name("lost")).unwrap();
    std::fs::create_dir(s.data()).unwrap();
    std::fs::write(s.data().join("secret.key"), key).unwrap();
    std::fs::copy(&copy.1, s.data().join("freeway.db")).unwrap();
    (s.child, s.api, s.proxy) = spawn_server(&s.data());
    // The tokens are in the database, so the one in use still works.
    let login = [
        "login",
        "--server",
        s.api.as_str(),
        "--token",
        s.token.trim(),
    ];
    s.ok(&app, &login);
    s.ok(&app, &["up"]);
    let variables = s.ok(&app, &["variables"]);
    assert!(variables.contains("blue"), "{variables}");
    let said = s.ok(&app, &["backup", "upload", copy.0.to_str().unwrap()]);
    let backup = said
        .split_whitespace()
        .skip_while(|w| *w != "backup")
        .nth(1)
        .unwrap()
        .trim_matches(|c: char| !c.is_ascii_hexdigit())
        .to_string();
    s.ok(&app, &["backup", "restore", &backup]);
    let back = ["", ".b"].iter().any(|end| {
        let volume = s.data().join("volumes");
        let file = volume.join(format!("{id}-production{end}/precious.txt"));
        std::fs::read_to_string(file).is_ok_and(|text| text == "years of work")
    });
    assert!(back, "the data did not come back: {said}");
}

#[test]
fn a_volume_is_backed_up_and_restored_on_the_process_runtime() {
    let s = Server::start();
    s.login();
    let app = locking_app(&s, "store", 0);
    s.ok(&app, &["init", "safe"]);
    s.ok(&app, &["add", "store"]);
    s.ok(&app, &["link", "safe", "store"]);
    s.ok(&app, &["set", "--volume", "/data"]);
    s.ok(&app, &["up"]);
    let link: Value =
        serde_json::from_str(&std::fs::read_to_string(app.join(".freeway.json")).unwrap()).unwrap();
    let id = link["service"].as_str().unwrap().to_string();
    let volumes = s.data().join("volumes");
    let first = volumes.join(format!("{id}-production"));
    let second = volumes.join(format!("{id}-production.b"));
    let data = || s.site("store.safe.localhost", "/data").1;

    std::fs::write(first.join("data.txt"), "monday").unwrap();
    assert_eq!(data(), "monday");
    let made = s.ok(&app, &["backup"]);
    let backup = made
        .split_whitespace()
        .skip_while(|w| *w != "backup")
        .nth(1)
        .unwrap()
        .to_string();
    assert_eq!(data(), "monday", "it runs again after the backup");

    // Damaged since, and put back: the app is started on the other folder.
    std::fs::write(first.join("data.txt"), "damaged").unwrap();
    assert_eq!(data(), "damaged");
    s.ok(&app, &["backup", "restore", &backup]);
    assert_eq!(data(), "monday");
    assert!(second.is_dir() && !first.exists(), "one folder is in use");
    // A new version keeps to that folder.
    std::fs::write(app.join("version.txt"), "two").unwrap();
    s.ok(&app, &["up"]);
    assert_eq!(data(), "monday");

    // What the restore replaced was saved, and can be had back.
    let list = s.ok(&app, &["backup", "list"]);
    let before = list
        .lines()
        .find(|l| l.contains("before restoring"))
        .and_then(|l| l.split_whitespace().next())
        .unwrap_or_else(|| panic!("{list}"));
    s.ok(&app, &["backup", "restore", before]);
    assert_eq!(data(), "damaged");
    assert!(first.is_dir() && !second.exists());

    // Downloaded and taken in again, as on another server.
    let file = app.join("saved.tar.gz");
    s.ok(&app, &["backup", "download", &backup, "saved.tar.gz"]);
    assert!(file.is_file());
    s.ok(&app, &["backup", "upload", "saved.tar.gz"]);
    let list = s.ok(&app, &["backup", "list"]);
    let uploaded = list
        .lines()
        .find(|l| l.contains("uploaded"))
        .and_then(|l| l.split_whitespace().next())
        .unwrap_or_else(|| panic!("{list}"));
    s.ok(&app, &["backup", "restore", uploaded]);
    assert_eq!(data(), "monday");

    // Deleting the service deletes its data, in either folder.
    s.ok(&app, &["delete", "--yes"]);
    let started = Instant::now();
    while first.exists() || second.exists() {
        assert!(started.elapsed() < Duration::from_secs(15), "data is left");
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The id of a service's active deployment.
fn active_id(s: &Server, project: &str, service: &str) -> String {
    let (_, detail) = s.api("GET", &format!("/projects/{project}"), None);
    detail["services"]
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["service"]["name"] == service)
        .and_then(|x| x["active"]["id"].as_str())
        .unwrap_or_else(|| panic!("no active deployment for {service}: {detail}"))
        .to_string()
}

#[test]
fn an_app_that_dies_is_started_again() {
    let s = Server::start();
    s.login();
    let app = s.app("web", &[("index.html", "still here")]);
    s.ok(&app, &["init", "phoenix"]);
    s.ok(&app, &["up"]);
    let id = active_id(&s, "phoenix", "web");
    let before = active_port(&s, "phoenix", "web");

    // Kill the app from outside, as a crash would.
    kill_app("static-serve", &id);
    let started = Instant::now();
    while listening(before) {
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "the app was not killed"
        );
        std::thread::sleep(Duration::from_millis(50));
    }

    // It comes back by itself, as the same deployment.
    let started = Instant::now();
    loop {
        let (status, body) = s.site("web.phoenix.localhost", "/");
        if status == 200 {
            assert_eq!(body, "still here");
            break;
        }
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "the app did not come back: {status} {}",
            printed(&s.cli(&app, &["logs"]))
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(active_id(&s, "phoenix", "web"), id);
    let logs = s.ok(&app, &["logs"]);
    assert!(
        logs.contains("The app exited. Restarting in 1 s (attempt 1 of 5)."),
        "{logs}"
    );
}

/// Kill the process that runs a deployment's app, without telling the server.
/// `role` picks the process: `static-serve` is the app, `supervise` its supervisor.
fn kill_app(role: &str, dep_id: &str) {
    #[cfg(windows)]
    {
        let script = format!(
            "Get-CimInstance Win32_Process | Where-Object {{ $_.Name -eq 'freeway.exe' -and $_.CommandLine -like '* {role} *{dep_id}*' }} | ForEach-Object {{ Stop-Process -Id $_.ProcessId -Force }}"
        );
        let out = Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", printed(&out));
    }
    #[cfg(not(windows))]
    {
        let out = Command::new("pkill")
            .args(["-9", "-f", &format!(" {role} .*{dep_id}")])
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", printed(&out));
    }
}

#[test]
fn an_app_is_not_left_running_when_its_supervisor_is_killed() {
    let s = Server::start();
    s.login();
    let app = s.app("web", &[("index.html", "watched")]);
    s.ok(&app, &["init", "orphan"]);
    s.ok(&app, &["up"]);
    let id = active_id(&s, "orphan", "web");
    let before = active_port(&s, "orphan", "web");

    // Kill only the supervisor. It gets no chance to stop its app.
    kill_app("supervise", &id);

    // The server stops the app that was left behind...
    let started = Instant::now();
    while listening(before) {
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "the app kept running with nobody watching it"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    // ...and starts the deployment again.
    let started = Instant::now();
    while s.site("web.orphan.localhost", "/").0 != 200 {
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "the app did not come back: {}",
            printed(&s.cli(&app, &["logs"]))
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(active_id(&s, "orphan", "web"), id);
    let notes = std::fs::read_dir(s.data().join("logs"))
        .unwrap()
        .filter(|f| {
            f.as_ref()
                .unwrap()
                .path()
                .extension()
                .is_some_and(|e| e == "pid")
        })
        .count();
    assert_eq!(notes, 1, "one note, for the app that is running now");
}

#[test]
fn a_railway_project_deploys_with_its_own_health_check() {
    let s = Server::start();
    s.login();
    // The health check path comes from the app's railway.toml, not from a setting.
    let railway = "[deploy]\nhealthcheckPath = \"/ok.html\"\nhealthcheckTimeout = 30\n";
    let app = s.app(
        "web",
        &[
            ("index.html", "from railway"),
            ("ok.html", "healthy"),
            ("railway.toml", railway),
        ],
    );
    s.ok(&app, &["init", "moved"]);
    let out = s.ok(&app, &["up"]);
    assert!(
        out.contains("From the app's files: health check on /ok.html (railway.toml)"),
        "{out}"
    );
    assert!(out.contains("health check may take 30 s"), "{out}");
    assert!(out.contains("Live at"), "{out}");
    assert_eq!(s.site("web.moved.localhost", "/").1, "from railway");

    // A path that does not answer fails the deploy, which shows the path is used...
    std::fs::write(
        app.join("railway.toml"),
        "[deploy]\nhealthcheckPath = \"/missing\"\nhealthcheckTimeout = 2\n",
    )
    .unwrap();
    std::fs::write(app.join("index.html"), "second").unwrap();
    let out = s.cli(&app, &["up"]);
    let text = printed(&out);
    assert!(!out.status.success(), "{text}");
    assert!(
        text.contains("the health check on /missing did not pass within 2 seconds"),
        "{text}"
    );
    assert_eq!(s.site("web.moved.localhost", "/").1, "from railway");

    // ...and a setting on the service wins over the file.
    s.ok(&app, &["set", "--healthcheck", "/ok.html"]);
    let out = s.ok(&app, &["up"]);
    assert!(out.contains("Live at"), "{out}");
    assert_eq!(s.site("web.moved.localhost", "/").1, "second");

    // Deleting the project leaves no settings file behind.
    s.ok(&app, &["delete", "--project", "--yes"]);
    let started = Instant::now();
    loop {
        let left = std::fs::read_dir(s.data().join("logs")).unwrap().count();
        if left == 0 {
            break;
        }
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "{left} file(s) left in logs"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn a_pre_deploy_command_runs_before_the_new_version_and_can_stop_it() {
    let s = Server::start();
    s.login();
    // The command runs in the new build: what it writes is served by it.
    let app = s.app(
        "web",
        &[
            ("index.html", "one"),
            (
                "railway.toml",
                "[deploy]\npreDeployCommand = \"echo migrated> migrated.txt\"\n",
            ),
        ],
    );
    s.ok(&app, &["init", "pre"]);
    let out = s.ok(&app, &["up"]);
    assert!(
        out.contains("From the app's files: pre-deploy command `echo migrated> migrated.txt`"),
        "{out}"
    );
    let ran = out.find("Running the pre-deploy command").expect(&out);
    assert!(ran < out.find("==> Starting").expect(&out), "{out}");
    assert_eq!(
        s.site("web.pre.localhost", "/migrated.txt").1.trim(),
        "migrated"
    );

    // A command that fails stops the deployment; the old version keeps serving.
    std::fs::write(app.join("index.html"), "two").unwrap();
    std::fs::write(
        app.join("railway.toml"),
        "[deploy]\npreDeployCommand = [\"echo first\", \"exit 3\"]\n",
    )
    .unwrap();
    let out = s.cli(&app, &["up"]);
    let text = printed(&out);
    assert!(!out.status.success(), "{text}");
    assert!(text.contains("the pre-deploy command failed"), "{text}");
    assert!(text.contains("first"), "its output is in the log: {text}");
    assert!(!text.contains("==> Starting"), "{text}");
    assert_eq!(s.site("web.pre.localhost", "/").1, "one");

    // One-off commands run in the live build and bring their output back.
    let out = s.ok(&app, &["run", "--", "echo", "hello-from-run"]);
    assert!(out.contains("hello-from-run"), "{out}");
    let out = s.cli(&app, &["run", "exit", "4"]);
    assert!(!out.status.success());
    assert!(
        printed(&out).contains("the command failed"),
        "{}",
        printed(&out)
    );
    // Output is shown while the command is still running, not at its end.
    {
        use std::io::{BufRead, BufReader};
        let slow = if cfg!(windows) {
            "echo first& ping -n 4 127.0.0.1 >nul& echo second"
        } else {
            "echo first; sleep 3; echo second"
        };
        let mut child = Command::new(BIN)
            .args(["run", slow])
            .current_dir(&app)
            .env("FREEWAY_CONFIG_DIR", s.dir.path().join("config"))
            .env_remove("FREEWAY_SERVER")
            .env_remove("FREEWAY_TOKEN")
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let first = lines.next().unwrap().unwrap();
        let seen = Instant::now();
        assert_eq!(first.trim(), "first");
        let second = lines.next().unwrap().unwrap();
        assert_eq!(second.trim(), "second");
        assert!(
            seen.elapsed() > Duration::from_millis(1500),
            "the first line only came with the second, after {:?}",
            seen.elapsed()
        );
        assert!(child.wait().unwrap().success());
    }
    // A command whose reader goes away is stopped, with what it started.
    {
        use std::io::{BufRead, BufReader};
        let late = s.dir.path().join("late.txt");
        let shown = late.display().to_string();
        let slow = if cfg!(windows) {
            format!("echo started& ping -n 7 127.0.0.1 >nul& echo x> \"{shown}\"")
        } else {
            format!("echo started; sleep 6; echo x > '{shown}'")
        };
        let mut child = Command::new(BIN)
            .args(["run", &slow])
            .current_dir(&app)
            .env("FREEWAY_CONFIG_DIR", s.dir.path().join("config"))
            .env_remove("FREEWAY_SERVER")
            .env_remove("FREEWAY_TOKEN")
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        assert_eq!(lines.next().unwrap().unwrap().trim(), "started");
        child.kill().unwrap();
        child.wait().unwrap();
        std::thread::sleep(Duration::from_secs(10));
        assert!(!late.exists(), "the command went on after its reader left");
    }
    // A shell keeps what one line did for the next, and ends with its input.
    for leave in ["exit\n", ""] {
        use std::io::Write;
        let mut child = Command::new(BIN)
            .arg("shell")
            .current_dir(&app)
            .env("FREEWAY_CONFIG_DIR", s.dir.path().join("config"))
            .env_remove("FREEWAY_SERVER")
            .env_remove("FREEWAY_TOKEN")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let set = if cfg!(windows) {
            "set KEPT=shell-kept\necho it is %KEPT%\n"
        } else {
            "KEPT=shell-kept\necho it is $KEPT\n"
        };
        let mut typing = child.stdin.take().unwrap();
        typing
            .write_all(format!("{set}{leave}").as_bytes())
            .unwrap();
        drop(typing);
        let out = child.wait_with_output().unwrap();
        let text = printed(&out);
        assert!(out.status.success(), "{text}");
        assert!(text.contains("it is shell-kept"), "{text}");
    }
    a_shell_in_a_terminal(&s, &app);
    // Searching the log: only the lines with the text, whole.
    let all = s.ok(&app, &["logs"]);
    // (The latest deployment here is the one its pre-deploy command stopped.)
    let found = s.ok(&app, &["logs", "--grep", "pre-deploy command"]);
    assert!(all.lines().count() > found.lines().count(), "{all}");
    assert!(found.lines().count() >= 2, "{all}");
    assert!(
        found.lines().all(|l| l.contains("pre-deploy command")),
        "{found}"
    );
    assert_eq!(s.ok(&app, &["logs", "--grep", "PRE-deploy COMMAND"]), "");
    assert_eq!(
        s.ok(&app, &["logs", "--grep", "PRE-deploy COMMAND", "-i"]),
        found
    );
    assert!(!s.cli(&app, &["logs", "-i"]).status.success());
    // A shell inside the running container needs containers; this server
    // runs apps as processes and says so.
    let out = s.cli(&app, &["shell", "--running"]);
    assert!(!out.status.success());
    assert!(
        printed(&out).contains("no container to open a shell in"),
        "{}",
        printed(&out)
    );
    let (code, body) = s.api(
        "POST",
        "/shells/nosuchshell/input",
        Some(json!({ "text": "ls\n" })),
    );
    assert_eq!(code, 404, "{body}");
    assert!(
        body["error"].as_str().unwrap().contains("has ended"),
        "{body}"
    );
    // Following the log goes on into the deployment that replaces the one followed.
    {
        use std::io::{BufRead, BufReader};
        // The newest deployment is the one that failed above: put a live one in its place.
        std::fs::write(app.join("index.html"), "one").unwrap();
        std::fs::write(app.join("railway.toml"), "").unwrap();
        let began = Instant::now();
        s.ok(&app, &["up"]);
        assert!(
            began.elapsed() < Duration::from_secs(12),
            "a deploy waited on its log after going live: {:?}",
            began.elapsed()
        );
        let mut child = Command::new(BIN)
            .args(["logs", "-f"])
            .current_dir(&app)
            .env("FREEWAY_CONFIG_DIR", s.dir.path().join("config"))
            .env_remove("FREEWAY_SERVER")
            .env_remove("FREEWAY_TOKEN")
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let (lines, seen) = std::sync::mpsc::channel();
        let out = child.stdout.take().unwrap();
        std::thread::spawn(move || {
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                let _ = lines.send(line);
            }
        });
        std::thread::sleep(Duration::from_secs(2));
        s.ok(&app, &["up"]);
        let newest = active_id(&s, "pre", "web");
        let marker = format!("--- deployment {newest} ---");
        let mut shown: Vec<String> = Vec::new();
        let from = Instant::now();
        let done = |shown: &[String]| {
            shown
                .iter()
                .position(|l| *l == marker)
                .is_some_and(|at| shown[at..].iter().any(|l| l.contains("Live at")))
        };
        while !done(&shown) && from.elapsed() < Duration::from_secs(25) {
            if let Ok(line) = seen.recv_timeout(Duration::from_millis(500)) {
                shown.push(line);
            }
        }
        child.kill().unwrap();
        child.wait().unwrap();
        let at = shown
            .iter()
            .position(|l| *l == format!("--- deployment {newest} ---"))
            .unwrap_or_else(|| panic!("the follower stayed on the old deployment: {shown:?}"));
        assert!(
            shown[at..].iter().any(|l| l.contains("Live at")),
            "the new deployment's log was not shown: {shown:?}"
        );
    }
    // A request for a log that has nothing new is held, and answered when asked not to wait.
    {
        let id = active_id(&s, "pre", "web");
        let (_, first) = s.api("GET", &format!("/deployments/{id}/logs"), None);
        let end = first["next_offset"].as_u64().unwrap();
        let asked = Instant::now();
        let (code, held) = s.api(
            "GET",
            &format!("/deployments/{id}/logs?offset={end}&wait=2"),
            None,
        );
        assert_eq!(code, 200, "{held}");
        assert_eq!(held["data"], "", "{held}");
        assert!(
            asked.elapsed() >= Duration::from_millis(1800),
            "{:?}",
            asked.elapsed()
        );
        // A status the client has not seen yet is news, and is not waited on.
        let asked = Instant::now();
        let (_, told) = s.api(
            "GET",
            &format!("/deployments/{id}/logs?offset={end}&wait=20&seen=deploying"),
            None,
        );
        assert_eq!(told["status"], "active", "{told}");
        assert!(
            asked.elapsed() < Duration::from_millis(1000),
            "{:?}",
            asked.elapsed()
        );
        let asked = Instant::now();
        s.api("GET", &format!("/deployments/{id}/logs?offset={end}"), None);
        assert!(
            asked.elapsed() < Duration::from_millis(1000),
            "{:?}",
            asked.elapsed()
        );
    }
    // A port of its own: plain TCP from outside reaches the service.
    {
        use std::io::{Read, Write};
        let free = || {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let asked = |port: u16| -> Option<String> {
            let mut c = std::net::TcpStream::connect(("127.0.0.1", port)).ok()?;
            c.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
            c.write_all(b"GET / HTTP/1.0\r\nHost: web.pre.localhost\r\n\r\n")
                .ok()?;
            let mut said = String::new();
            c.read_to_string(&mut said).ok()?;
            Some(said)
        };
        let until = |want: &dyn Fn() -> bool| {
            let from = Instant::now();
            while !want() && from.elapsed() < Duration::from_secs(10) {
                std::thread::sleep(Duration::from_millis(200));
            }
            want()
        };
        let port = free();
        let out = s.ok(&app, &["set", "--tcp-port", &port.to_string()]);
        assert!(
            !out.contains("freeway deploy"),
            "no deploy is needed: {out}"
        );
        assert!(
            out.contains(&format!("Port {port} on the server now reaches")),
            "{out}"
        );
        assert!(
            until(&|| asked(port).is_some_and(|said| said.ends_with("one"))),
            "the service did not answer on its public port: {:?}",
            asked(port)
        );
        // Low ports, a port in use and a port another service has are refused.
        let out = s.cli(&app, &["set", "--tcp-port", "80"]);
        assert!(
            printed(&out).contains("1024 or higher"),
            "{}",
            printed(&out)
        );
        let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let busy = held.local_addr().unwrap().port().to_string();
        let out = s.cli(&app, &["set", "--tcp-port", &busy]);
        assert!(
            printed(&out).contains("cannot be opened"),
            "{}",
            printed(&out)
        );
        let (code, body) = s.api(
            "POST",
            "/projects/pre/services",
            Some(json!({ "name": "other", "tcp_port": port })),
        );
        assert_eq!(code, 409, "{body}");
        // Setting something else leaves the port as it is; 0 closes it.
        s.ok(&app, &["set", "--healthcheck", "/"]);
        assert!(asked(port).is_some_and(|said| said.ends_with("one")));
        let out = s.ok(&app, &["set", "--tcp-port", "0"]);
        assert!(out.contains("is closed"), "{out}");
        assert!(
            until(&|| std::net::TcpStream::connect(("127.0.0.1", port)).is_err()),
            "the public port stayed open"
        );
    }
    // Nothing is left of a run.
    let left: Vec<_> = std::fs::read_dir(s.data().join("logs"))
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("run-"))
        .collect();
    assert!(left.is_empty(), "{left:?}");

    // Schedules: added, listed, checked, removed.
    assert!(s.ok(&app, &["cron"]).contains("No schedules"));
    let out = s.ok(
        &app,
        &["cron", "add", "0  3 * * *", "--", "echo", "nightly job"],
    );
    assert!(
        out.contains("0 3 * * * (UTC) runs echo 'nightly job'"),
        "{out}"
    );
    let id = out
        .split_whitespace()
        .nth(2)
        .unwrap()
        .trim_end_matches(':')
        .to_string();
    let out = s.ok(&app, &["cron"]);
    assert!(out.contains(&id) && out.contains("not run yet"), "{out}");
    for bad in ["every day", "61 * * * *", "* * * *"] {
        let out = s.cli(&app, &["cron", "add", bad, "--", "echo", "x"]);
        assert!(!out.status.success(), "{bad}");
    }
    assert!(!s.cli(&app, &["cron", "remove", "nope"]).status.success());
    s.ok(&app, &["cron", "remove", &id]);
    assert!(s.ok(&app, &["cron"]).contains("No schedules"));

    // A service that is not running has nothing to run a command in.
    s.ok(&app, &["down"]);
    let out = s.cli(&app, &["run", "echo", "x"]);
    assert!(!out.status.success());
    assert!(printed(&out).contains("not running"), "{}", printed(&out));
}

#[test]
fn a_unit_can_be_printed_without_starting_a_server() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let print = |extra: &[&str]| {
        Command::new(BIN)
            .args(["server", "--proxy-addr", "0.0.0.0:80", "--data-dir"])
            .arg(&data)
            .args(extra)
            .arg("--print-unit")
            .output()
            .unwrap()
    };
    let out = print(&[]);
    if cfg!(target_os = "linux") {
        assert!(out.status.success(), "{}", printed(&out));
        let unit = String::from_utf8_lossy(&out.stdout).into_owned();
        let start = unit
            .lines()
            .find(|l| l.starts_with("ExecStart="))
            .expect("no ExecStart line");
        assert!(start.contains(r#" "--proxy-addr=0.0.0.0:80""#), "{unit}");
        assert!(start.contains(r#" "--data-dir=/"#), "{unit}");
        for line in ["[Unit]", "Restart=always", "WantedBy=multi-user.target"] {
            assert!(unit.lines().any(|l| l == line), "{line}: {unit}");
        }

        assert!(!print(&["--acme", "nonsense"]).status.success());
        let out = print(&["--base-domain", "a\nUser=root"]);
        assert!(!out.status.success(), "{}", printed(&out));
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(!stdout.lines().any(|l| l == "User=root"), "{stdout}");
    } else {
        assert!(out.status.success(), "{}", printed(&out));
        let unit = String::from_utf8_lossy(&out.stdout).into_owned();
        let tag = if cfg!(windows) {
            "<Arguments>server "
        } else {
            "<key>KeepAlive</key>"
        };
        assert!(unit.contains(tag), "{unit}");
        assert!(unit.contains("--proxy-addr=0.0.0.0:80"), "{unit}");
        assert!(unit.contains("--log-file="), "{unit}");
        assert!(!print(&["--acme", "nonsense"]).status.success());
        assert!(!print(&["--base-domain", "a\nb"]).status.success());
    }
    assert!(!data.exists(), "nothing may be started or written");
}

#[test]
fn on_windows_an_app_ends_with_its_supervisor_even_when_that_is_killed() {
    // Windows only, and nothing is done elsewhere: there the supervisor's note
    // and `stop_left_behind` cover this case.
    if cfg!(windows) {
        let dir = tempfile::tempdir().unwrap();
        let late = dir.path().join("late.txt");
        let path = late.to_str().unwrap();
        assert!(!path.contains(' '), "the test cannot quote {path}");
        // A middle shell starts a worker and ends at once; the worker writes
        // its file about 3 s later.
        let line = format!(
            "cmd /C start /B cmd /C \"ping -n 4 127.0.0.1 >nul & echo x> {path}\" \
             & ping -n 30 127.0.0.1 >nul"
        );
        // The input is kept open, so the supervisor does not stop by itself.
        let mut child = Command::new(BIN)
            .args(["supervise", "--shell", &line])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(1500));
        assert!(
            child.try_wait().unwrap().is_none(),
            "the supervisor ended by itself"
        );
        child.kill().unwrap();
        child.wait().unwrap();
        std::thread::sleep(std::time::Duration::from_secs(5));
        assert!(!late.exists(), "the app went on without its supervisor");
    }
}

/// A receiver for alerts on this machine: it accepts every message and keeps
/// its body.
fn alert_receiver() -> (String, std::sync::Arc<std::sync::Mutex<Vec<Value>>>) {
    use std::io::{BufRead, BufReader, Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!(
        "http://{}/hooks/s3cret-path",
        listener.local_addr().unwrap()
    );
    let got = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let kept = got.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut reader = BufReader::new(stream.unwrap());
            let mut length = 0;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = n.trim().parse().unwrap();
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            kept.lock()
                .unwrap()
                .push(serde_json::from_slice(&body).unwrap());
            let _ = reader
                .get_mut()
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
        }
    });
    (url, got)
}

#[test]
fn alerts_tell_of_a_failed_deploy_and_a_crash_and_of_nothing_else() {
    let mut s = Server::start();
    s.login();
    let app = s.app("web", &[("index.html", "v1")]);
    s.ok(&app, &["init", "shop"]);
    let (url, got) = alert_receiver();
    // Exactly this many messages: waited for, and then no more arrive.
    let messages = |count: usize| -> Vec<Value> {
        let started = Instant::now();
        while got.lock().unwrap().len() < count {
            assert!(started.elapsed() < Duration::from_secs(20), "no alert");
            std::thread::sleep(Duration::from_millis(50));
        }
        std::thread::sleep(Duration::from_secs(1));
        let got = got.lock().unwrap();
        assert_eq!(got.len(), count, "{got:?}");
        got.clone()
    };

    assert!(s.ok(&app, &["alerts"]).contains("No alerts are set."));
    assert!(!s.cli(&app, &["alerts", "test"]).status.success());
    let out = s.ok(&app, &["alerts", "set", &url]);
    assert!(out.contains("Alerts go to 127.0.0.1."), "{out}");
    let out = s.ok(&app, &["alerts"]);
    assert!(
        out.contains("127.0.0.1") && !out.contains("s3cret"),
        "{out}"
    );

    // A deploy that succeeds is no news.
    s.ok(&app, &["up"]);
    messages(0);
    let out = s.ok(&app, &["alerts", "test"]);
    assert!(out.contains("delivered (200)"), "{out}");
    let test = messages(1).pop().unwrap();
    assert_eq!(test["status"], "test", "{test}");

    // One that fails is one message.
    s.ok(&app, &["set", "--start", "exit 3"]);
    let live = active_id(&s, "shop", "web");
    assert!(!s.cli(&app, &["up"]).status.success());
    let failed = messages(2).pop().unwrap();
    assert_eq!(failed["status"], "failed", "{failed}");
    assert_eq!(failed["project"], "shop", "{failed}");
    assert_eq!(failed["environment"], "production", "{failed}");
    assert_eq!(failed["service"], "web", "{failed}");
    assert_ne!(failed["deployment"], live.as_str(), "{failed}");
    let line = failed["text"].as_str().unwrap();
    assert!(
        line.starts_with("shop/web (production): deployment "),
        "{line}"
    );
    assert_eq!(failed["content"], line);

    // A crash for good: the server comes back and the build of the live
    // deployment is gone, so it cannot be started again. This also happens
    // before the server has finished starting.
    assert!(
        stop_server(&mut s.child),
        "the server did not shut down when asked"
    );
    let build = s.data().join("builds").join(&live);
    let started = Instant::now();
    while std::fs::remove_dir_all(&build).is_err() {
        assert!(started.elapsed() < Duration::from_secs(10), "{build:?}");
        std::thread::sleep(Duration::from_millis(100));
    }
    (s.child, s.api, s.proxy) = spawn_server(&s.data());
    s.login();
    let crashed = messages(3).pop().unwrap();
    assert_eq!(crashed["status"], "crashed", "{crashed}");
    assert_eq!(crashed["service"], "web", "{crashed}");
    assert_eq!(crashed["deployment"], live.as_str(), "{crashed}");
    assert_eq!(
        crashed["text"],
        "shop/web (production) crashed: could not be restarted with the server"
    );

    s.ok(&app, &["alerts", "remove"]);
    assert!(s.ok(&app, &["alerts"]).contains("No alerts are set."));
    assert!(!s.cli(&app, &["up"]).status.success());
    messages(3);
}

/// What a terminal's shell has said so far, and how to type into it.
struct Typing<'a> {
    s: &'a Server,
    session: String,
    parts: std::sync::mpsc::Receiver<Value>,
    said: String,
}

impl Typing<'_> {
    fn open<'a>(s: &'a Server, service: &str) -> Typing<'a> {
        let (tell, parts) = std::sync::mpsc::channel();
        let answer = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(60))
            .build()
            .unwrap()
            .post(format!(
                "{}/api/v1/services/{service}/shell?rows=40&cols=120",
                s.api
            ))
            .bearer_auth(&s.token)
            .send()
            .unwrap();
        assert!(answer.status().is_success(), "{}", answer.status());
        std::thread::spawn(move || {
            use std::io::BufRead;
            for line in std::io::BufReader::new(answer).lines() {
                let Ok(line) = line else { return };
                if tell.send(serde_json::from_str(&line).unwrap()).is_err() {
                    return;
                }
            }
        });
        let first: Value = parts.recv_timeout(Duration::from_secs(20)).unwrap();
        assert_eq!(first["terminal"], true, "{first}");
        Typing {
            s,
            session: first["session"].as_str().unwrap().into(),
            parts,
            said: String::new(),
        }
    }

    fn send(&self, what: Value) {
        let path = format!("/shells/{}/input", self.session);
        assert_eq!(self.s.api("POST", &path, Some(what)).0, 200);
    }

    /// Read until what was said since the last call passes, or the shell ends;
    /// returns its last word if it did.
    fn until(&mut self, enough: impl Fn(&str) -> bool) -> Option<Value> {
        self.said.clear();
        loop {
            let part = self.parts.recv_timeout(Duration::from_secs(20));
            let part = part.unwrap_or_else(|e| panic!("{e}; it said {:?}", self.said));
            if part["ok"].is_boolean() {
                return Some(part);
            }
            let text = part["out"].as_str().unwrap();
            // What a console asks the terminal it is shown in, and waits for.
            for (asked, answer) in [("\x1b[6n", "\x1b[1;1R"), ("\x1b[c", "\x1b[?62c")] {
                if text.contains(asked) {
                    self.send(json!({ "text": answer }));
                }
            }
            self.said.push_str(text);
            if enough(&self.said) {
                return None;
            }
        }
    }
}

/// The shell of an app that runs as a plain process: in a terminal that knows
/// its size, follows it, and takes what it started along when it is left.
fn a_shell_in_a_terminal(s: &Server, app: &Path) {
    let link = std::fs::read_to_string(app.join(".freeway.json")).unwrap();
    let link: Value = serde_json::from_str(&link).unwrap();
    let service = link["service"].as_str().unwrap();
    let ask = if cfg!(windows) {
        "mode con"
    } else {
        "stty size"
    };
    let mut shell = Typing::open(s, service);
    shell.send(json!({ "text": format!("{ask}\r") }));
    assert_eq!(
        shell.until(|said| said.contains("40") && said.contains("120")),
        None
    );
    // It opens where the build is.
    let list = if cfg!(windows) { "dir /b" } else { "ls" };
    shell.send(json!({ "text": format!("{list}\r") }));
    assert_eq!(shell.until(|said| said.contains("index.html")), None);
    shell.send(json!({ "size": [31, 97] }));
    std::thread::sleep(Duration::from_millis(300));
    shell.send(json!({ "text": format!("{ask}\r") }));
    assert_eq!(
        shell.until(|said| said.contains("31") && said.contains("97")),
        None
    );
    // Ctrl+C ends what runs in it and not the shell.
    let wait = if cfg!(windows) {
        "ping -n 60 127.0.0.1"
    } else {
        "sleep 60"
    };
    shell.send(json!({ "text": format!("{wait}\r") }));
    std::thread::sleep(Duration::from_millis(1000));
    let stopped = Instant::now();
    shell.send(json!({ "text": "\u{3}" }));
    std::thread::sleep(Duration::from_millis(500));
    let sum = if cfg!(windows) {
        "set /a 6*7000"
    } else {
        "echo $((6*7000))"
    };
    shell.send(json!({ "text": format!("{sum}\r") }));
    assert_eq!(shell.until(|said| said.contains("42000")), None);
    let took = stopped.elapsed();
    assert!(took < Duration::from_secs(15), "Ctrl+C took {took:?}");
    shell.send(json!({ "text": "exit\r" }));
    let end = shell.until(|_| false).unwrap();
    assert_eq!(end["ok"], true, "{end}");

    // Left in the middle of something: that is stopped as well.
    let late = s.dir.path().join("late-terminal.txt");
    let shown = late.display();
    let slow = if cfg!(windows) {
        format!("echo be^gun& ping -n 5 127.0.0.1 >nul& echo x> \"{shown}\"")
    } else {
        format!("echo be''gun; sleep 4; echo x > '{shown}'")
    };
    let mut shell = Typing::open(s, service);
    shell.send(json!({ "text": format!("{slow}\r") }));
    assert_eq!(shell.until(|said| said.contains("begun")), None);
    shell.send(json!({ "end": true }));
    assert!(shell.until(|_| false).is_some());
    std::thread::sleep(Duration::from_secs(6));
    assert!(!late.exists(), "it went on after the terminal was left");
}
