//! Where deployments actually run. Two runtimes share one interface:
//!
//! - `docker`: each deployment is a container (any CLI compatible with
//!   `docker`, such as podman, works). This is the runtime for real use.
//! - `process`: each deployment is a plain child process on the host, with no
//!   isolation. It needs nothing installed, which makes it right for trying
//!   freeway out and for the test suite.

use super::limits::{self, Limiter, Limits};
use std::{
    collections::HashMap,
    io::Write,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::{Child, Command},
    sync::mpsc::UnboundedSender,
    task::JoinHandle,
};

const BUILD_TIMEOUT: Duration = Duration::from_secs(30 * 60);

pub struct Runtime {
    docker: bool,
    cli: String,
    /// Process runtime only: the folder that holds the volumes, each of which
    /// is a folder.
    volumes: PathBuf,
    /// Process runtime only: deployment id to process id.
    procs: Arc<Mutex<HashMap<String, Proc>>>,
    /// Receives the id of a deployment whose process exited on its own.
    exits: UnboundedSender<String>,
    /// The most output stored for one deployment.
    max_log_bytes: u64,
    /// Containers this server stopped to put a service to sleep: their
    /// stopping is neither a crash nor somebody else's doing.
    paused: Arc<Mutex<std::collections::HashSet<String>>>,
    /// Process runtime only: deployment id to the code its app ended with.
    codes: Arc<Mutex<HashMap<String, i32>>>,
    /// Process runtime only: what holds an app to its limits.
    pub limiter: Limiter,
}

/// A running app of the process runtime. The server does not run the app
/// directly: it runs `freeway supervise`, which runs the app and stops it the
/// moment `stdin` closes. Closing it is how the server stops an app, and it
/// also closes by itself if the server dies, so no app is left running alone.
struct Proc {
    pid: u32,
    stdin: Option<tokio::process::ChildStdin>,
    /// Becomes true when the supervisor has exited.
    gone: tokio::sync::watch::Receiver<bool>,
    /// The most memory it may use, in bytes, where that is enforced.
    memory_limit: Option<u64>,
}

/// How long a stopped app gets before it is killed outright.
const STOP_GRACE: Duration = Duration::from_secs(5);

/// How a supervisor holds its app to its limits: itself, or by starting it in
/// a control group the server made.
#[derive(Clone, Debug, Default)]
pub struct Held {
    pub limits: Limits,
    pub group: Option<PathBuf>,
}

/// The body of `freeway supervise`: run one app, pass its exit code on, and
/// stop it and everything it started when standard input closes.
pub async fn supervise(
    static_dir: Option<PathBuf>,
    line: Option<String>,
    pid_file: Option<PathBuf>,
    held: Held,
) -> Result<i32, String> {
    let parent_gone = async {
        let mut stdin = tokio::io::stdin();
        let mut buf = [0u8; 64];
        while matches!(stdin.read(&mut buf).await, Ok(n) if n > 0) {}
    };
    supervise_until(static_dir, line, pid_file, held, parent_gone).await
}

/// `supervise`, with the signal to stop given by the caller.
async fn supervise_until(
    static_dir: Option<PathBuf>,
    line: Option<String>,
    pid_file: Option<PathBuf>,
    held: Held,
    parent_gone: impl std::future::Future<Output = ()>,
) -> Result<i32, String> {
    let mut c = match (static_dir, line) {
        (Some(dir), _) => {
            let exe = std::env::current_exe()
                .map_err(|e| format!("cannot find the freeway binary: {e}"))?;
            let mut c = Command::new(exe);
            c.arg("static-serve").arg(dir);
            c
        }
        (None, Some(line)) => shell(&line),
        (None, None) => return Err("nothing to run".into()),
    };
    c.stdin(Stdio::null());
    #[cfg(unix)]
    {
        c.process_group(0);
        if let Some(group) = &held.group {
            limits::start_in(&mut c, group)
                .map_err(|e| format!("could not start the app within its limits: {e}"))?;
        }
    }
    let mut child = c
        .spawn()
        .map_err(|e| format!("could not start the app: {e}"))?;
    // Everything the app starts is in this job, and the job ends with this
    // supervisor, however it ends: no app is left running alone.
    #[cfg(windows)]
    let job = match child.raw_handle() {
        Some(h) => match super::job::Job::limited(h, held.limits) {
            Ok(job) => Some(job),
            // Never on without the limits it was given.
            Err(e) if held.limits.any() => {
                let _ = child.kill().await;
                return Err(format!("could not hold the app to its limits: {e}"));
            }
            Err(_) => None,
        },
        None => None,
    };
    let pid = child.id();
    // Noted for the server: if this supervisor is killed outright it cannot
    // stop the app, and the server then stops it from this note.
    if let (Some(path), Some(pid)) = (&pid_file, pid) {
        let _ = std::fs::write(path, pid.to_string());
    }
    let code = tokio::select! {
        status = child.wait() => status.ok().and_then(|s| s.code()).unwrap_or(1),
        _ = parent_gone => {
            #[cfg(windows)]
            if let Some(job) = &job {
                job.stop();
            }
            if let Some(pid) = pid {
                kill_tree(pid).await;
            }
            if tokio::time::timeout(STOP_GRACE + Duration::from_secs(1), child.wait()).await.is_err() {
                let _ = child.kill().await;
            }
            1
        }
    };
    // The app is gone, so there is nothing left for the server to stop.
    if let Some(path) = &pid_file {
        let _ = std::fs::remove_file(path);
    }
    Ok(code)
}

/// Stop the app a supervisor left behind. A supervisor removes its note when
/// its app has ended, so a note that is still there after the supervisor has
/// exited means the supervisor was killed and the app may still be running.
async fn stop_left_behind(pid_file: &std::path::Path) {
    let Ok(text) = std::fs::read_to_string(pid_file) else {
        return;
    };
    let _ = std::fs::remove_file(pid_file);
    if let Ok(pid) = text.trim().parse::<u32>() {
        kill_tree(pid).await;
    }
}

#[derive(Clone)]
pub struct Launch {
    pub dep_id: String,
    /// An image reference (docker) or the app's folder (process).
    pub artifact: String,
    pub start: Option<String>,
    /// Process runtime: serve the folder as a static site.
    pub static_site: bool,
    pub env: Vec<(String, String)>,
    pub host_port: u16,
    pub internal_port: u16,
    pub network: String,
    pub alias: String,
    /// Volume name and mount path.
    pub volume: Option<(String, String)>,
    /// The most memory, in MiB, and processor time, in thousandths of a core.
    pub memory_mb: Option<u32>,
    pub cpu_milli: Option<u32>,
    pub log: PathBuf,
    /// For a one-off command: run it inside this running container (by the
    /// id it was started under) and not in a new one.
    pub inside: Option<String>,
    pub restart: Restart,
}

/// Whether an app that ended is started again.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Restart {
    Always,
    OnFailure,
    Never,
}

impl Restart {
    pub fn named(name: Option<&str>) -> Self {
        match name {
            Some("never") => Restart::Never,
            Some("on-failure") => Restart::OnFailure,
            _ => Restart::Always,
        }
    }

    /// What the container engine calls it.
    fn engine(self) -> &'static str {
        match self {
            Restart::Always => "unless-stopped",
            Restart::OnFailure => "on-failure",
            Restart::Never => "no",
        }
    }

    /// Whether an app that ended with this code is left as it is.
    pub fn is_over(self, code: i32) -> bool {
        self == Restart::Never || (self == Restart::OnFailure && code == 0)
    }
}

/// A shell script that stops every process whose environment holds `mark`.
/// It reads `/proc`, so it needs no `ps` in the image.
fn sweep(mark: &str) -> String {
    format!(
        "for p in /proc/[0-9]*; do tr '\\0' '\\n' < $p/environ 2>/dev/null | grep -qx '{mark}' \
         && kill -9 ${{p#/proc/}}; done; true"
    )
}

/// Add a launch's volume, limits and variables to an engine command. Returns
/// the private file the variables were written to, to remove afterwards.
fn with_settings(c: &mut Command, l: &Launch) -> Result<PathBuf, String> {
    if built_here(&l.artifact) {
        // Never fetched: a registry could hold somebody else's image under
        // the name of a build that is no longer on this machine.
        c.args(["--pull", "never"]);
    }
    if let Some((volume, mount)) = &l.volume {
        c.args(["-v", &format!("{volume}:{mount}")]);
    }
    if let Some(mb) = l.memory_mb {
        // Swap is capped at the same figure, so the limit is a real one.
        c.args([
            "--memory",
            &format!("{mb}m"),
            "--memory-swap",
            &format!("{mb}m"),
        ]);
    }
    if let Some(milli) = l.cpu_milli {
        c.args(["--cpus", &format!("{:.3}", f64::from(milli) / 1000.0)]);
    }
    // Values are kept off the command line, which other users of the
    // machine can read while the command runs.
    let env = ContainerEnv::plan(&l.env);
    let env_file = l.log.with_extension("env");
    if !env.file.is_empty() {
        crate::fsutil::write_private(&env_file, &env.file)
            .map_err(|e| format!("could not write the variables: {e}"))?;
        c.arg("--env-file").arg(&env_file);
    }
    for (k, v) in &env.inherited {
        c.arg("-e").arg(k).env(k, v);
    }
    for (k, v) in &env.visible {
        c.arg("-e").arg(format!("{k}={v}"));
    }
    Ok(env_file)
}

/// The run an engine's `running restarting started-at` line speaks of.
fn run_of(line: &str) -> Option<String> {
    let line = line.trim();
    line.starts_with("true ").then(|| line.to_string())
}

/// The names in one of an image's lists (volumes, ports), which the engine
/// prints as a map with empty values, or `null`.
fn names_of(json: &str) -> Vec<String> {
    let listed: Option<std::collections::BTreeMap<String, serde_json::Value>> =
        serde_json::from_str(json).unwrap_or_default();
    listed.unwrap_or_default().into_keys().collect()
}

/// The TCP ports in an image's port list, such as `{"5432/tcp":{}}` or `null`.
fn tcp_ports_of(json: &str) -> Vec<u16> {
    let mut ports: Vec<u16> = names_of(json)
        .iter()
        .filter_map(|p| match p.split_once('/') {
            Some((port, "tcp")) => port.parse().ok(),
            Some(_) => None,
            None => p.parse().ok(),
        })
        .collect();
    ports.sort_unstable();
    ports
}

/// Whether an app was up all the time from `before` to `after`. The engine
/// calls a container running while it waits to start it again; it is not up.
pub fn same_run(before: &str, after: Option<&str>) -> bool {
    after == Some(before) && !before.starts_with("true true")
}

/// The size the container engine prints, such as `788MiB` or `1.5GiB`, in bytes.
fn size_in_bytes(text: &str) -> Option<u64> {
    let text = text.trim();
    let split = text.find(|c: char| c.is_ascii_alphabetic())?;
    let number: f64 = text[..split].trim().parse().ok()?;
    let factor: f64 = match &text[split..] {
        "B" => 1.0,
        "kB" | "KB" => 1e3,
        "MB" => 1e6,
        "GB" => 1e9,
        "TB" => 1e12,
        "KiB" => 1024.0,
        "MiB" => 1024.0 * 1024.0,
        "GiB" => 1024.0 * 1024.0 * 1024.0,
        "TiB" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        _ => return None,
    };
    (number >= 0.0).then_some((number * factor).round() as u64)
}

/// One line of `stats --format '{{json .}}'` as figures.
fn parse_usage(line: &str) -> Option<crate::model::Usage> {
    let row: serde_json::Value = serde_json::from_str(line.trim()).ok()?;
    let cpu_percent = row["CPUPerc"]
        .as_str()?
        .trim_end_matches('%')
        .parse()
        .ok()?;
    let (used, limit) = row["MemUsage"].as_str()?.split_once('/')?;
    // An engine that leaves these out, or writes them another way, still
    // gets its processor and memory figures through.
    let pair = |key: &str| {
        row[key]
            .as_str()
            .and_then(|both| both.split_once('/'))
            .and_then(|(a, b)| Some((size_in_bytes(a)?, size_in_bytes(b)?)))
            .unzip()
    };
    let (network_in_bytes, network_out_bytes) = pair("NetIO");
    let (disk_read_bytes, disk_write_bytes) = pair("BlockIO");
    Some(crate::model::Usage {
        cpu_percent,
        memory_bytes: size_in_bytes(used)?,
        memory_limit_bytes: size_in_bytes(limit)?,
        network_in_bytes,
        network_out_bytes,
        disk_read_bytes,
        disk_write_bytes,
    })
}

fn open_log(path: &Path) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
}

/// Append one line to a deployment's log.
pub fn logline(path: &Path, line: &str) {
    if let Ok(mut f) = open_log(path) {
        let _ = writeln!(f, "{line}");
    }
}

/// Append program output to a log that may hold at most `cap` bytes of it.
/// What does not fit is dropped; a notice is written once when the limit is
/// reached. Without this, an app could fill the disk just by printing.
pub fn append_capped(file: &mut std::fs::File, chunk: &[u8], cap: u64) {
    let len = file.metadata().map(|m| m.len()).unwrap_or(cap);
    if len < cap {
        let room = usize::try_from(cap - len).unwrap_or(usize::MAX);
        let _ = file.write_all(&chunk[..chunk.len().min(room)]);
        if chunk.len() <= room {
            return;
        }
    } else if len > cap {
        // Longer than the cap means the notice is already there.
        return;
    }
    let _ = writeln!(
        file,
        "\n==> Log limit of {} KiB reached. Further output is not stored.",
        cap / 1024
    );
}

/// Copy everything a program prints into the log, within the cap. It keeps
/// reading after the cap is reached, so the program never blocks on a full pipe.
fn pump(
    mut from: impl AsyncRead + Unpin + Send + 'static,
    log: PathBuf,
    cap: u64,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let Ok(mut file) = open_log(&log) else { return };
        let mut buf = vec![0u8; 16 * 1024];
        while let Ok(n) = from.read(&mut buf).await {
            if n == 0 {
                break;
            }
            append_capped(&mut file, &buf[..n], cap);
        }
    })
}

/// Send a command's output through pipes instead of straight to a file.
/// True for the name of an image freeway built itself
/// (`freeway/<service>:<deployment>`), as opposed to one a service asks for.
pub fn built_here(artifact: &str) -> bool {
    let id = |s: &str| s.len() == 12 && s.bytes().all(|b| b.is_ascii_hexdigit());
    artifact
        .strip_prefix("freeway/")
        .and_then(|rest| rest.split_once(':'))
        .is_some_and(|(service, deployment)| id(service) && id(deployment))
}

/// What is typed into a running command, a piece at a time.
pub type Typed = tokio::sync::mpsc::Receiver<Vec<u8>>;

fn piped(cmd: &mut Command) {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
}

/// Start copying a spawned program's output into the log.
fn capture(child: &mut Child, log: &Path, cap: u64) -> Vec<JoinHandle<()>> {
    let mut pumps = Vec::new();
    if let Some(out) = child.stdout.take() {
        pumps.push(pump(out, log.to_path_buf(), cap));
    }
    if let Some(err) = child.stderr.take() {
        pumps.push(pump(err, log.to_path_buf(), cap));
    }
    pumps
}

/// A command line run by the platform's shell.
fn shell(line: &str) -> Command {
    #[cfg(windows)]
    {
        let mut c = Command::new("cmd");
        c.args(["/D", "/S", "/C"]).raw_arg(format!("\"{line}\""));
        c
    }
    #[cfg(not(windows))]
    {
        let mut c = Command::new("sh");
        c.arg("-c").arg(line);
        c
    }
}

/// Stop a process and everything it started.
async fn kill_tree(pid: u32) {
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
    }
    #[cfg(not(windows))]
    {
        // The child leads its own process group, so the negative id reaches all of it.
        let group = format!("-{pid}");
        signal_group("-TERM", &group).await;
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(5)).await;
            signal_group("-KILL", &group).await;
        });
    }
}

#[cfg(not(windows))]
async fn signal_group(signal: &str, group: &str) {
    let _ = Command::new("kill")
        .args([signal, "--", group])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await;
}

/// As `in_image`, for an app that is to be told when it has to end.
fn app_in_image(c: &mut Command, image: &str, command: Option<&str>) {
    if let Some(command) = command {
        c.args(["--stop-signal", "SIGTERM"]);
        in_image(c, image, Some(crate::detect::START));
        c.arg(command);
    } else {
        in_image(c, image, None);
    }
}

/// The last part of an engine's `run`: the image, and the command to run in
/// it. That takes the place of the image's own entry point, as on Railway: one
/// that is a program and not a script would take the command for its options.
fn in_image(c: &mut Command, image: &str, command: Option<&str>) {
    match command {
        Some(command) => c.args(["--entrypoint", "sh", image, "-c", command]),
        None => c.arg(image),
    };
}

fn container_name(dep_id: &str) -> String {
    format!("freeway-{dep_id}")
}

impl Runtime {
    pub fn new(
        docker: bool,
        cli: String,
        volumes: PathBuf,
        exits: UnboundedSender<String>,
        max_log_bytes: u64,
    ) -> Self {
        Runtime {
            docker,
            cli,
            volumes,
            procs: Arc::default(),
            exits,
            max_log_bytes,
            paused: Arc::default(),
            codes: Arc::default(),
            limiter: Limiter::default(),
        }
    }

    /// Whether an app is held to the limits its service has.
    pub fn limits_apply(&self) -> bool {
        self.docker || self.limiter.why_not().is_none()
    }

    /// Run a command to the end with its output in the log. An error if it
    /// cannot start, exits unsuccessfully, or runs longer than `limit`.
    pub async fn run_logged(
        &self,
        cmd: Command,
        log: &Path,
        what: &str,
        limit: Duration,
    ) -> Result<(), String> {
        self.run_logged_until(cmd, log, what, limit, std::future::pending())
            .await
    }

    /// As `run_logged`, and also stopped, with all it started, as soon as
    /// `stop` completes.
    pub async fn run_logged_until(
        &self,
        cmd: Command,
        log: &Path,
        what: &str,
        limit: Duration,
        stop: impl std::future::Future<Output = ()>,
    ) -> Result<(), String> {
        self.run_fed_until(cmd, log, what, limit, stop, None).await
    }

    /// As `run_logged_until`, and what arrives on `input` is written to the
    /// program's input. When `input` closes, so does the program's input.
    pub async fn run_fed_until(
        &self,
        mut cmd: Command,
        log: &Path,
        what: &str,
        limit: Duration,
        stop: impl std::future::Future<Output = ()>,
        input: Option<Typed>,
    ) -> Result<(), String> {
        piped(&mut cmd);
        if input.is_some() {
            cmd.stdin(Stdio::piped());
        }
        cmd.kill_on_drop(true);
        // Its own process group, so a timeout can stop all of it.
        #[cfg(unix)]
        cmd.process_group(0);
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("could not run {what}: {e}"))?;
        // What the shell starts in the instant before it is put in the job is
        // not in it, so the old stop stays as a second step.
        #[cfg(windows)]
        let job = child
            .raw_handle()
            .and_then(|h| super::job::Job::holding(h).ok());
        let pumps = capture(&mut child, log, self.max_log_bytes);
        if let (Some(mut typed), Some(mut stdin)) = (input, child.stdin.take()) {
            tokio::spawn(async move {
                use tokio::io::AsyncWriteExt;
                while let Some(bytes) = typed.recv().await {
                    if stdin.write_all(&bytes).await.is_err() || stdin.flush().await.is_err() {
                        break;
                    }
                }
                // Dropped here: the program reads the end of its input.
            });
        }
        let pid = child.id();
        let ended = tokio::select! {
            ended = tokio::time::timeout(limit, child.wait()) => Some(ended),
            _ = stop => None,
        };
        let Some(ended) = ended else {
            #[cfg(windows)]
            if let Some(job) = &job {
                job.stop();
            }
            if let Some(pid) = pid {
                kill_tree(pid).await;
            }
            let _ = child.kill().await;
            return Err(format!("{what} was stopped"));
        };
        let status = match ended {
            Ok(status) => status.map_err(|e| format!("could not run {what}: {e}"))?,
            Err(_) => {
                // Stop everything the command started, not just the command.
                #[cfg(windows)]
                if let Some(job) = &job {
                    job.stop();
                }
                if let Some(pid) = pid {
                    kill_tree(pid).await;
                }
                let _ = child.kill().await;
                let shown = if limit.as_secs() >= 120 {
                    format!("{} minutes", limit.as_secs() / 60)
                } else {
                    format!("{:.1} seconds", limit.as_secs_f64())
                };
                return Err(format!("{what} timed out after {shown}"));
            }
        };
        // Let the last output land in the log before anything is written after it.
        // Bounded, because something the command started may still hold the pipe.
        for pump in pumps {
            let _ = tokio::time::timeout(Duration::from_secs(2), pump).await;
        }
        if status.success() {
            Ok(())
        } else {
            Err(format!("{what} failed ({status})"))
        }
    }

    /// Docker only: copy a running container's output into its log.
    pub fn follow_container(&self, dep_id: &str, log: &Path, from: OutputFrom) {
        let (cli, name, log, limit) = (
            self.cli.clone(),
            container_name(dep_id),
            log.to_path_buf(),
            self.max_log_bytes,
        );
        let (exits, dep_id) = (self.exits.clone(), dep_id.to_string());
        let paused = self.paused.clone();
        tokio::spawn(async move {
            let mut flaps = Flaps::default();
            // The copy ends whenever the container stops. The engine starts a
            // crashed container again, so the copy is picked up from where it
            // ended, until the container is removed.
            //
            // Where it ended is asked of the engine. The time now is too late:
            // by then the app has started again and said its first lines.
            let mut stopped = last_stop(&cli, &name).await;
            let mut since = match from {
                OutputFrom::Start => None,
                OutputFrom::LastStop => stopped.clone().or_else(|| Some(now_stamp())),
                OutputFrom::Time(at) => Some(stamp(at)),
            };
            loop {
                let mut follow = Command::new(&cli);
                follow.args(["logs", "-f"]);
                if let Some(since) = &since {
                    follow.args(["--since", since]);
                }
                follow.arg(&name);
                piped(&mut follow);
                // It ends with this server. Left alone it runs for as long as
                // the container does, and on Windows the server waited for it.
                follow.kill_on_drop(true);
                let Ok(mut child) = follow.spawn() else {
                    return;
                };
                capture(&mut child, &log, limit);
                let started = std::time::Instant::now();
                let _ = child.wait().await;
                // Put to sleep by this server: nothing to say, and whoever
                // wakes it copies its output again.
                if paused.lock().unwrap().remove(&name) {
                    return;
                }
                // Left to end: neither the engine nor this server starts it again.
                if final_code(&cli, &name).await.is_some() {
                    let _ = exits.send(dep_id);
                    return;
                }
                let short_lived = flaps.stopped(started.elapsed());
                let stop = last_stop(&cli, &name).await;
                since = match &stop {
                    Some(at) if stop != stopped => Some(at.clone()),
                    // It did not stop: only the copying did.
                    _ => Some(now_stamp()),
                };
                stopped = stop;
                tokio::time::sleep(Duration::from_secs(1)).await;
                match restart_count(&cli, &name).await {
                    Some(n) => logline(
                        &log,
                        &format!(
                            "==> The container stopped. The engine starts it again (restart {n})."
                        ),
                    ),
                    // The engine itself was away, as while it is updated. The
                    // container may well be there: go on from where this ended.
                    None if engine_was_away(&cli).await => continue,
                    // Removed: there is nothing more to copy.
                    None if restart_count(&cli, &name).await.is_none() => return,
                    None => continue,
                }
                // Stopped from outside, with "docker stop": the engine will
                // not start it again, so there is nothing to wait for.
                // Asked twice, so the moment between an exit and the
                // engine's restart is not taken for it.
                if stays_stopped(&cli, &name).await {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    if stays_stopped(&cli, &name).await {
                        logline(
                            &log,
                            "==> The container was stopped from outside and is not being started again.",
                        );
                        let _ = exits.send(dep_id);
                        return;
                    }
                }
                if short_lived {
                    // It keeps stopping soon after it starts. The server
                    // takes it out of service; restarting for ever helps nobody.
                    let _ = exits.send(dep_id);
                    return;
                }
            }
        });
    }

    pub fn is_docker(&self) -> bool {
        self.docker
    }

    /// What a deployment's container, or its processes, are using right now.
    /// `None` if it is not running.
    pub async fn usage(&self, dep_id: &str) -> Option<crate::model::Usage> {
        if !self.docker {
            let (supervisor, limit) = {
                let found = self.procs.lock().unwrap();
                found.get(dep_id).map(|p| (p.pid, p.memory_limit))?
            };
            let mut usage = super::procs::usage(supervisor).await?;
            if let Some(limit) = limit {
                usage.memory_limit_bytes = limit;
            }
            return Some(usage);
        }
        let mut c = Command::new(&self.cli);
        c.args(["stats", "--no-stream", "--format", "{{json .}}"])
            .arg(format!("freeway-{dep_id}"))
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        let out = tokio::time::timeout(Duration::from_secs(15), c.output())
            .await
            .ok()?
            .ok()?;
        parse_usage(String::from_utf8_lossy(&out.stdout).lines().next()?)
    }

    pub fn name(&self) -> &'static str {
        if self.docker {
            "docker"
        } else {
            "process"
        }
    }

    /// True if the container CLI can reach a running engine.
    /// Whether the container engine answers.
    pub async fn engine(cli: &str) -> Engine {
        let probe = Command::new(cli)
            .arg("info")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .status();
        match tokio::time::timeout(Duration::from_secs(10), probe).await {
            Ok(Ok(status)) if status.success() => Engine::Answers,
            Ok(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => Engine::NoCommand,
            _ => Engine::Silent,
        }
    }

    pub async fn build_image(
        &self,
        context: &Path,
        dockerfile: &Path,
        tag: &str,
        log: &Path,
    ) -> Result<(), String> {
        let mut c = Command::new(&self.cli);
        c.arg("build")
            .arg("-t")
            .arg(tag)
            .arg("-f")
            .arg(dockerfile)
            .arg(context);
        self.run_logged(c, log, "image build", BUILD_TIMEOUT).await
    }

    /// Where the engine keeps images and volumes, if it says so.
    #[cfg(unix)]
    pub async fn engine_folder(&self) -> Option<std::path::PathBuf> {
        if !self.docker {
            return None;
        }
        let asked = Command::new(&self.cli)
            .args(["info", "--format", "{{.DockerRootDir}}"])
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output();
        let out = tokio::time::timeout(Duration::from_secs(10), asked);
        let out = out.await.ok()?.ok().filter(|o| o.status.success())?;
        let path = String::from_utf8_lossy(&out.stdout).trim().to_string();
        path.starts_with('/').then(|| path.into())
    }

    /// Remove the oldest of the engine's build cache until it is under `gb`,
    /// and say how much went. Layers that an image still uses are not counted
    /// and not removed. One at a time: a second one waits for the first.
    pub async fn trim_build_cache(&self, gb: u64) -> Result<Option<String>, String> {
        static ONE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        let _one = ONE.lock().await;
        let mut c = Command::new(&self.cli);
        c.args(["builder", "prune", "--force", "--max-used-space"])
            .arg(format!("{gb}GB"))
            .stdin(Stdio::null())
            .kill_on_drop(true);
        let out = tokio::time::timeout(Duration::from_secs(600), c.output())
            .await
            .map_err(|_| "it took more than ten minutes".to_string())?
            .map_err(|e| e.to_string())?;
        if !out.status.success() {
            let said = String::from_utf8_lossy(&out.stderr);
            return Err(said.lines().next().unwrap_or("no reason given").to_string());
        }
        Ok(freed(&String::from_utf8_lossy(&out.stdout)))
    }

    /// Run one build step of the process runtime in the app's folder.
    pub async fn run_step(
        &self,
        line: &str,
        cwd: &Path,
        env: &[(String, String)],
        log: &Path,
    ) -> Result<(), String> {
        let mut c = shell(line);
        c.current_dir(cwd).envs(env.iter().cloned());
        self.run_logged(c, log, "build step", BUILD_TIMEOUT).await
    }

    pub async fn launch(&self, l: Launch) -> Result<(), String> {
        if self.docker {
            self.launch_container(l).await
        } else {
            self.launch_process(l)
        }
    }

    /// Refuse, in plain words, a build of freeway's own whose image is no
    /// longer on this machine (removed from outside, or by a clean-up).
    async fn build_is_here(&self, artifact: &str) -> Result<(), String> {
        if !built_here(artifact) {
            return Ok(());
        }
        let found = Command::new(&self.cli)
            .args(["image", "inspect", artifact])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
        match found {
            Ok(status) if !status.success() => Err(
                "the build of this deployment is no longer on this machine (its image was \
                 removed); deploy the service again to build it"
                    .into(),
            ),
            // Found, or the engine could not be asked: starting it will tell.
            _ => Ok(()),
        }
    }

    /// Run one command to its end in the service's build, with the service's
    /// variables, volume, network and limits, and its output in `l.log`.
    /// Nothing is published and nothing is restarted.
    pub async fn run_once(&self, l: Launch, command: &str, limit: Duration) -> Result<(), String> {
        self.run_once_until(l, command, limit, std::future::pending())
            .await
    }

    /// As `run_once`, and also stopped as soon as `stop` completes.
    pub async fn run_once_until(
        &self,
        l: Launch,
        command: &str,
        limit: Duration,
        stop: impl std::future::Future<Output = ()>,
    ) -> Result<(), String> {
        self.run_once_fed(l, command, limit, stop, None).await
    }

    /// The command that gives a shell where `run_once` runs commands.
    pub fn shell_command(&self) -> &'static str {
        if !self.docker && cfg!(windows) {
            "cmd /Q /D"
        } else {
            "sh"
        }
    }

    /// Open a terminal for a shell: in the running container `l` names, or
    /// else in a new one, which waits beside it. `close_terminal` ends it.
    pub async fn open_terminal(
        &self,
        l: &Launch,
        program: Option<&str>,
        size: super::engine::Size,
    ) -> Result<super::engine::Terminal, String> {
        if !self.docker {
            let folder = Path::new(&l.artifact);
            return super::engine::Terminal::here(folder, &l.env, size);
        }
        let container = match &l.inside {
            Some(target) => container_name(target),
            None => {
                self.build_is_here(&l.artifact).await?;
                let name = format!("freeway-run-{}", l.dep_id);
                let mut c = Command::new(&self.cli);
                c.args(["run", "-d", "--rm", "--init", "--name", &name]);
                c.args(["--label", "freeway=1", "--network", &l.network]);
                let env_file = with_settings(&mut c, l)?;
                // Longer than any shell may stay open.
                in_image(&mut c, &l.artifact, Some("exec sleep 4000"));
                let limit = Duration::from_secs(120);
                let ran = self.run_logged(c, &l.log, "the shell's container", limit);
                let ran = ran.await;
                let _ = std::fs::remove_file(&env_file);
                let _ = std::fs::remove_file(&l.log);
                ran?;
                name
            }
        };
        let mark = format!("FREEWAY_SHELL={}", l.dep_id);
        super::engine::Terminal::open(&self.cli, &container, &mark, program, size).await
    }

    /// Stop everything a terminal's shell started. One on this machine ends
    /// with its stream.
    pub async fn close_terminal(&self, l: &Launch) {
        if !self.docker {
            return;
        }
        let mut c = Command::new(&self.cli);
        match &l.inside {
            Some(target) => c
                .args(["exec", container_name(target).as_str(), "sh", "-c"])
                .arg(sweep(&format!("FREEWAY_SHELL={}", l.dep_id))),
            None => c.args(["rm", "-f", "-v", &format!("freeway-run-{}", l.dep_id)]),
        };
        let _ = c
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
    }

    /// As `run_once_until`, with what arrives on `input` written to the
    /// command's input.
    pub async fn run_once_fed(
        &self,
        l: Launch,
        command: &str,
        limit: Duration,
        stop: impl std::future::Future<Output = ()>,
        input: Option<Typed>,
    ) -> Result<(), String> {
        if !self.docker {
            let mut c = shell(command);
            c.current_dir(&l.artifact).envs(l.env.iter().cloned());
            return self
                .run_fed_until(c, &l.log, "the command", limit, stop, input)
                .await;
        }
        let _ = Command::new(&self.cli)
            .args(["network", "create", &l.network])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
        if let Some(target) = &l.inside {
            // In the running container itself: its files, its processes, and
            // the variables it was started with.
            let mark = format!("FREEWAY_SHELL={}", l.dep_id);
            let mut c = Command::new(&self.cli);
            c.arg("exec");
            if input.is_some() {
                c.arg("-i");
            }
            // Everything started here carries this mark in its environment.
            c.args(["-e", &mark]);
            c.args([container_name(target).as_str(), "sh", "-c", command]);
            let ran = self
                .run_fed_until(c, &l.log, "the command", limit, stop, input)
                .await;
            // Ending the client does not end what it started in the
            // container: whatever still carries the mark is stopped, so a
            // shell that was cut off leaves nothing running beside the app.
            let _ = Command::new(&self.cli)
                .args(["exec", container_name(target).as_str(), "sh", "-c"])
                .arg(sweep(&mark))
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await;
            return ran;
        }
        self.build_is_here(&l.artifact).await?;
        let name = format!("freeway-run-{}", l.dep_id);
        let mut c = Command::new(&self.cli);
        c.args(["run", "--rm", "--name", &name, "--label", "freeway=1"]);
        if input.is_some() {
            // Keeps the command's input open, so it can be typed into.
            c.arg("-i");
        }
        c.args(["--network", &l.network]);
        let env_file = with_settings(&mut c, &l)?;
        in_image(&mut c, &l.artifact, Some(command));
        let ran = self
            .run_fed_until(c, &l.log, "the command", limit, stop, input)
            .await;
        let _ = std::fs::remove_file(&env_file);
        if ran.is_err() {
            // Out of time, or stopped: the client was stopped, the container may not have been.
            let _ = Command::new(&self.cli)
                .args(["rm", "-f", "-v", &name])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await;
        }
        ran
    }

    async fn launch_container(&self, l: Launch) -> Result<(), String> {
        let name = container_name(&l.dep_id);
        // Fails harmlessly when the network already exists.
        let _ = Command::new(&self.cli)
            .args(["network", "create", &l.network])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;

        self.build_is_here(&l.artifact).await?;
        let mut c = Command::new(&self.cli);
        c.args([
            "run",
            "-d",
            "--name",
            &name,
            "--restart",
            l.restart.engine(),
            "--label",
            "freeway=1",
        ]);
        c.args(["--network", &l.network, "--network-alias", &l.alias]);
        // Published on loopback only: the proxy is the way in from outside.
        c.args([
            "-p",
            &format!("127.0.0.1:{}:{}", l.host_port, l.internal_port),
        ]);
        let env_file = with_settings(&mut c, &l)?;
        app_in_image(&mut c, &l.artifact, l.start.as_deref());
        let started = self
            .run_logged(c, &l.log, "container start", Duration::from_secs(300))
            .await;
        // The engine has read the file by now; the values are not left on disk.
        let _ = std::fs::remove_file(&env_file);
        started?;
        self.follow_container(&l.dep_id, &l.log, OutputFrom::Start);
        Ok(())
    }

    fn launch_process(&self, l: Launch) -> Result<(), String> {
        let exe =
            std::env::current_exe().map_err(|e| format!("cannot find the freeway binary: {e}"))?;
        let mut c = Command::new(exe);
        c.arg("supervise");
        if l.static_site {
            c.arg("--static").arg(&l.artifact);
        } else {
            c.arg("--shell").arg(
                l.start
                    .as_deref()
                    .ok_or("this deployment has no start command")?,
            );
        }
        // A note from an earlier run says nothing about this one.
        // Copies share a log, and each has a note of its own.
        let pid_file = l.log.with_file_name(format!("{}.pid", l.dep_id));
        let _ = std::fs::remove_file(&pid_file);
        c.arg("--pid-file").arg(&pid_file);
        let limits = Limits {
            memory_mb: l.memory_mb,
            cpu_milli: l.cpu_milli,
        };
        let mut group = None;
        if limits.any() {
            if let Some(why) = self.limiter.why_not() {
                logline(
                    &l.log,
                    &format!("==> The memory and processor limits are not applied: {why}"),
                );
            } else {
                group = self.limiter.group(&l.dep_id, limits)?;
                for (flag, limit) in [
                    ("--memory-mb", limits.memory_mb),
                    ("--cpu-milli", limits.cpu_milli),
                ] {
                    if let Some(limit) = limit {
                        c.arg(flag).arg(limit.to_string());
                    }
                }
                if let Some(group) = &group {
                    c.arg("--group").arg(group);
                }
            }
        }
        c.current_dir(&l.artifact).envs(l.env.iter().cloned());
        c.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        c.process_group(0);
        let mut child = c
            .spawn()
            .map_err(|e| format!("could not start the app: {e}"))?;
        capture(&mut child, &l.log, self.max_log_bytes);
        let pid = child.id().ok_or("the app exited immediately")?;
        let (gone_tx, gone) = tokio::sync::watch::channel(false);
        self.procs.lock().unwrap().insert(
            l.dep_id.clone(),
            Proc {
                pid,
                // Taken out of the child so that waiting on it does not close it.
                stdin: child.stdin.take(),
                gone,
                memory_limit: limits
                    .memory_mb
                    .filter(|_| self.limits_apply())
                    .map(|mb| u64::from(mb) << 20),
            },
        );

        let (procs, exits, dep_id) = (self.procs.clone(), self.exits.clone(), l.dep_id);
        let codes = self.codes.clone();
        codes.lock().unwrap().remove(&dep_id);
        tokio::spawn(async move {
            let code = child.wait().await.ok().and_then(|s| s.code());
            codes
                .lock()
                .unwrap()
                .insert(dep_id.clone(), code.unwrap_or(1));
            stop_left_behind(&pid_file).await;
            if let Some(group) = group {
                // Before it is said to be gone: one started again under the
                // same id makes this group anew.
                limits::remove(group).await;
            }
            let _ = gone_tx.send(true);
            // Still registered means nobody asked it to stop: it died on its own.
            let mut map = procs.lock().unwrap();
            if map.get(&dep_id).map(|p| p.pid) == Some(pid) {
                map.remove(&dep_id);
                drop(map);
                let _ = exits.send(dep_id);
            }
        });
        Ok(())
    }

    /// Stop an app at once and remove its container. An image can declare
    /// folders of its own that get an unnamed volume. Those go too if the
    /// service has a volume, as its owner has said where the data is. If it
    /// has none they are left: they may hold the only copy of something.
    pub async fn stop(&self, dep_id: &str) {
        let all = self.docker && {
            let mounts = self
                .inspected(
                    "{{range .Mounts}}{{.Name}} {{end}}",
                    &container_name(dep_id),
                )
                .await;
            mounts
                .split_whitespace()
                .any(|name| is_ours("volume", name))
        };
        self.end_app(dep_id, all).await;
    }

    /// Stop an app whose service is being deleted, with its data.
    pub async fn discard(&self, dep_id: &str) {
        self.end_app(dep_id, true).await;
    }

    /// What the engine says about something, or nothing if it cannot say.
    async fn inspected(&self, format: &str, what: &str) -> String {
        let out = Command::new(&self.cli)
            .args(["inspect", "-f", format, what])
            .stdin(Stdio::null())
            .output()
            .await;
        out.map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default()
    }

    /// The folders an image says it keeps data in.
    pub async fn declared_volumes(&self, image: &str) -> Vec<String> {
        if !self.docker {
            return Vec::new();
        }
        names_of(&self.inspected("{{json .Config.Volumes}}", image).await)
    }

    pub async fn has_volume(&self, volume: &str) -> bool {
        if !self.docker {
            return self.volume_folder(volume).is_dir();
        }
        self.tell(&["volume", "inspect", volume]).await.is_ok()
    }

    /// Where the process runtime keeps a volume.
    pub fn volume_folder(&self, volume: &str) -> PathBuf {
        self.volumes
            .join(volume.strip_prefix("freeway-").unwrap_or(volume))
    }

    /// Run a command of the engine. What it says goes into the error.
    async fn tell(&self, args: &[&str]) -> Result<(), String> {
        let out = Command::new(&self.cli)
            .args(args)
            .stdin(Stdio::null())
            .output()
            .await
            .map_err(|e| e.to_string())?;
        if out.status.success() {
            return Ok(());
        }
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }

    /// A container that has a volume and is never started: the engine copies
    /// files in and out of it, so the image needs no tools of its own.
    async fn open_volume(&self, volume: &str, image: &str) -> Result<String, String> {
        let name = opened_name(volume);
        self.close_volume(volume).await;
        // Without `volume-nocopy` the engine would fill an empty volume with
        // what the image has in that place.
        let mount = format!("type=volume,src={volume},dst={VOLUME_AT},volume-nocopy");
        self.tell(&[
            "create",
            "--name",
            &name,
            "--label",
            "freeway=1",
            "--network",
            "none",
            "--mount",
            &mount,
            image,
            "true",
        ])
        .await?;
        Ok(name)
    }

    /// Remove that container. One can be left by a server that was killed.
    async fn close_volume(&self, volume: &str) {
        let _ = self.tell(&["rm", "-f", "-v", &opened_name(volume)]).await;
    }

    /// Copy a volume into a new archive. Returns the archive's size.
    pub async fn save_volume(&self, volume: &str, image: &str, to: &Path) -> Result<u64, String> {
        if !self.has_volume(volume).await {
            return Err("this service has no data yet".into());
        }
        if !self.docker {
            let (from, to) = (self.volume_folder(volume), to.to_path_buf());
            return tokio::task::spawn_blocking(move || pack_folder(&from, &to))
                .await
                .map_err(|e| e.to_string())?;
        }
        let name = self.open_volume(volume, image).await?;
        let (cli, to) = (self.cli.clone(), to.to_path_buf());
        let saved = tokio::task::spawn_blocking(move || copy_out(&cli, &name, &to)).await;
        self.close_volume(volume).await;
        saved.map_err(|e| e.to_string())?
    }

    /// Make a volume with an archive's contents. One of that name that is
    /// left from before is removed; if something uses it, this fails.
    pub async fn fill_volume(&self, volume: &str, image: &str, from: &Path) -> Result<(), String> {
        if !self.docker {
            let (from, to) = (from.to_path_buf(), self.volume_folder(volume));
            return tokio::task::spawn_blocking(move || unpack_folder(&from, &to))
                .await
                .map_err(|e| e.to_string())?;
        }
        self.close_volume(volume).await;
        if self.has_volume(volume).await {
            self.tell(&["volume", "rm", volume]).await?;
        }
        let name = self.open_volume(volume, image).await?;
        let (cli, from) = (self.cli.clone(), from.to_path_buf());
        let put = tokio::task::spawn_blocking(move || copy_in(&cli, &name, &from)).await;
        self.close_volume(volume).await;
        put.map_err(|e| e.to_string())?
    }

    pub async fn has_image(&self, image: &str) -> bool {
        self.tell(&["image", "inspect", image]).await.is_ok()
    }

    /// The TCP ports an image says its app listens on. The image is fetched
    /// first if it is not on this machine.
    pub async fn exposed_ports(&self, image: &str, log: &Path) -> Result<Vec<u16>, String> {
        let format = "{{json .Config.ExposedPorts}}";
        let mut said = self.inspected(format, image).await;
        if said.trim().is_empty() {
            logline(log, &format!("==> Fetching {image}"));
            let mut c = Command::new(&self.cli);
            c.args(["pull", "--quiet", image]);
            self.run_logged(c, log, "fetching the image", Duration::from_secs(900))
                .await?;
            said = self.inspected(format, image).await;
        }
        Ok(tcp_ports_of(&said))
    }

    async fn end_app(&self, dep_id: &str, unnamed_volumes: bool) {
        if self.docker {
            let mut c = Command::new(&self.cli);
            c.args(["rm", "-f"]);
            if unnamed_volumes {
                // Only the unnamed ones: a volume with a name stays.
                c.arg("-v");
            }
            let _ = c
                .arg(container_name(dep_id))
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await;
        } else {
            let proc = self.procs.lock().unwrap().remove(dep_id);
            if let Some(proc) = proc {
                end(proc).await;
            }
        }
    }

    /// Remove what freeway made in the container engine: images it built,
    /// volumes and networks. `kind` is `image`, `volume` or `network`.
    /// Only names freeway gives are accepted, so an image a service merely
    /// uses (such as `redis:7`) or anything of the user's is never touched.
    /// Something still in use is left by the engine; that is not an error.
    pub async fn remove(&self, kind: &str, names: Vec<String>) {
        let names: Vec<String> = names.into_iter().filter(|n| is_ours(kind, n)).collect();
        if !self.docker {
            if kind == "volume" {
                for name in &names {
                    let folder = self.volume_folder(name);
                    // An app that has just stopped can still hold it on Windows.
                    for _ in 0..20 {
                        if clear(&unpacking(&folder)).is_ok() && clear(&folder).is_ok() {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(500)).await;
                    }
                }
            }
            return;
        }
        if kind == "volume" {
            for name in &names {
                self.close_volume(name).await;
            }
        }
        // In batches, so a long history does not make one endless command.
        for batch in names.chunks(50) {
            let mut c = Command::new(&self.cli);
            c.args([kind, "rm"]).args(batch);
            c.stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true);
            let _ = tokio::time::timeout(Duration::from_secs(120), c.status()).await;
        }
    }

    /// Every container a Freeway server made on this machine, by the id it was
    /// started under. None for the process runtime.
    pub async fn containers(&self) -> Vec<String> {
        if !self.docker {
            return Vec::new();
        }
        let out = Command::new(&self.cli)
            .args([
                "ps",
                "-a",
                "--filter",
                "label=freeway=1",
                "--format",
                "{{.Names}}",
            ])
            .stdin(Stdio::null())
            .output()
            .await;
        let names = out.map(|o| String::from_utf8_lossy(&o.stdout).into_owned());
        names
            .unwrap_or_default()
            .lines()
            .filter_map(|name| name.trim().strip_prefix("freeway-"))
            .map(str::to_string)
            .collect()
    }

    /// What tells one run of an app from the next: when its container last
    /// started, and whether it is waiting to be started again. `None` if it
    /// is not running.
    pub async fn current_run(&self, dep_id: &str) -> Option<String> {
        if !self.docker {
            return self.is_running(dep_id).await.then(String::new);
        }
        let out = Command::new(&self.cli)
            .args([
                "inspect",
                "-f",
                "{{.State.Running}} {{.State.Restarting}} {{.State.StartedAt}}",
                &container_name(dep_id),
            ])
            .stdin(Stdio::null())
            .output()
            .await
            .ok()?;
        run_of(&String::from_utf8_lossy(&out.stdout))
    }

    /// The code an app ended with, if it has and `restart` leaves it at that.
    pub async fn ended(&self, dep_id: &str, restart: Restart) -> Option<i32> {
        if restart == Restart::Always {
            return None;
        }
        let code = if self.docker {
            final_code(&self.cli, &container_name(dep_id)).await?
        } else {
            *self.codes.lock().unwrap().get(dep_id)?
        };
        restart.is_over(code).then_some(code)
    }

    pub async fn is_running(&self, dep_id: &str) -> bool {
        if self.docker {
            let out = Command::new(&self.cli)
                .args([
                    "inspect",
                    "-f",
                    "{{.State.Running}}",
                    &container_name(dep_id),
                ])
                .stdin(Stdio::null())
                .output()
                .await;
            matches!(out, Ok(o) if String::from_utf8_lossy(&o.stdout).trim() == "true")
        } else {
            self.procs.lock().unwrap().contains_key(dep_id)
        }
    }

    /// Ask an app to end and wait for it. A container is kept, so it can be
    /// started again as it was.
    pub async fn pause(&self, dep_id: &str) {
        if !self.docker {
            return self.stop(dep_id).await;
        }
        self.ask_to_end(dep_id, Duration::from_secs(10)).await;
    }

    /// Stop an app for good, after giving it a moment to end by itself.
    pub async fn retire(&self, dep_id: &str) {
        if self.docker {
            self.ask_to_end(dep_id, STOP_GRACE).await;
        }
        self.stop(dep_id).await;
        self.paused.lock().unwrap().remove(&container_name(dep_id));
    }

    /// Docker only: the engine tells the app to end, and ends it if it has
    /// not within `grace`.
    async fn ask_to_end(&self, dep_id: &str, grace: Duration) {
        self.paused.lock().unwrap().insert(container_name(dep_id));
        let _ = Command::new(&self.cli)
            .args([
                "stop",
                "-t",
                &grace.as_secs().to_string(),
                &container_name(dep_id),
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
    }

    /// Docker only: end an app at once that was asked to end and has not yet.
    pub async fn end_now(&self, dep_id: &str) {
        if self.docker {
            let _ = Command::new(&self.cli)
                .args(["kill", &container_name(dep_id)])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await;
        }
    }

    /// Docker only: start a container that exists but is stopped.
    pub async fn restart_existing(&self, dep_id: &str) -> bool {
        // No longer asleep: from here on a stop is reported as before.
        self.paused.lock().unwrap().remove(&container_name(dep_id));
        let _ = Command::new(&self.cli)
            .args(["start", &container_name(dep_id)])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
        self.is_running(dep_id).await
    }

    /// On shutdown. Containers keep running without the server; processes do not.
    pub async fn stop_all_processes(&self) {
        let procs: Vec<Proc> = self
            .procs
            .lock()
            .unwrap()
            .drain()
            .map(|(_, proc)| proc)
            .collect();
        futures_util::future::join_all(procs.into_iter().map(end)).await;
    }
}

/// The tag of the image built for a deployment of a service.
pub fn image_tag(service_id: &str, dep_id: &str) -> String {
    format!("freeway/{service_id}:{dep_id}")
}

/// The names of a service's two volumes in one environment. Only one is in
/// use; the second exists once a backup was restored. An environment's name
/// has no dot, so no two services share a name.
pub fn volume_names(service_id: &str, env: &str) -> [String; 2] {
    let first = format!("freeway-{service_id}-{env}");
    let second = format!("{first}.b");
    [first, second]
}

/// Where a volume is in the container its files are copied through, and so
/// the name of the folder in an archive.
const VOLUME_AT: &str = "/freeway-volume";

/// The total at the end of what `builder prune` prints, unless it is nothing.
fn freed(said: &str) -> Option<String> {
    let total = said.lines().rev().find_map(|l| l.strip_prefix("Total:"))?;
    Some(total.trim().to_string()).filter(|t| t != "0B")
}

fn opened_name(volume: &str) -> String {
    format!("{volume}-files")
}

fn copy_out(cli: &str, container: &str, to: &Path) -> Result<u64, String> {
    let mut child = std::process::Command::new(cli)
        .args(["cp", &format!("{container}:{VOLUME_AT}"), "-"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    let mut files = child.stdout.take().ok_or("no output")?;
    let written = write_archive(&mut files, to);
    if written.is_err() {
        let _ = child.kill();
    }
    drop(files);
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    let size = written.map_err(|e| format!("could not write the backup: {e}"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    Ok(size)
}

/// Compress into a new file that only this user can read, and make sure it
/// is on the disk.
fn write_archive(from: &mut impl std::io::Read, to: &Path) -> std::io::Result<u64> {
    write_packed(to, |packed| std::io::copy(from, packed).map(|_| ()))
}

type Packed = flate2::write::GzEncoder<std::io::BufWriter<std::fs::File>>;

fn write_packed(
    to: &Path,
    fill: impl FnOnce(&mut Packed) -> std::io::Result<()>,
) -> std::io::Result<u64> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let file = std::io::BufWriter::new(options.open(to)?);
    let mut packed = flate2::write::GzEncoder::new(file, flate2::Compression::fast());
    fill(&mut packed)?;
    let file = packed.finish()?.into_inner().map_err(|e| e.into_error())?;
    file.sync_all()?;
    Ok(file.metadata()?.len())
}

fn read_archive(path: &Path) -> std::io::Result<impl std::io::Read> {
    let file = std::fs::File::open(path)?;
    Ok(flate2::read::GzDecoder::new(std::io::BufReader::new(file)))
}

/// Read an archive to its end, which finds one that is cut off or damaged.
/// One that was not made on this server is looked at more closely.
pub fn check_archive(path: &Path, foreign: bool) -> Result<(), String> {
    let bad = |e: std::io::Error| format!("the backup's file cannot be read: {e}");
    let mut files = tar::Archive::new(read_archive(path).map_err(bad)?);
    let mut any = false;
    for entry in files.entries().map_err(bad)? {
        let mut entry = entry.map_err(bad)?;
        if foreign {
            check_entry(&entry)?;
        }
        std::io::copy(&mut entry, &mut std::io::sink()).map_err(bad)?;
        any = true;
    }
    // The checksum is after the last file.
    std::io::copy(&mut files.into_inner(), &mut std::io::sink()).map_err(bad)?;
    any.then_some(())
        .ok_or_else(|| "the backup's file is empty".into())
}

/// Whether something in an archive belongs in a volume: under its folder, and
/// not a device. A link may point anywhere, as it means nothing outside the
/// app's container.
fn check_entry(entry: &tar::Entry<impl std::io::Read>) -> Result<(), String> {
    let kind = entry.header().entry_type();
    if kind.is_pax_global_extensions() {
        return Ok(());
    }
    let folder = VOLUME_AT.trim_start_matches('/').as_bytes();
    let inside = |path: &[u8]| {
        let mut parts = path.split(|b| *b == b'/');
        parts.next() == Some(folder) && parts.all(|part| part != b"..")
    };
    let path = entry.path_bytes();
    let is_folder_itself = path.strip_suffix(b"/").unwrap_or(&path) == folder;
    let linked = entry.link_name_bytes().filter(|_| kind.is_hard_link());
    let fits = inside(&path)
        && linked.is_none_or(|to| inside(&to))
        && !kind.is_block_special()
        && !kind.is_character_special()
        && (!is_folder_itself || kind.is_dir());
    fits.then_some(())
        .ok_or_else(|| "this is not a backup made by freeway".into())
}

/// Where an archive is unpacked before it takes a volume's place.
fn unpacking(folder: &Path) -> PathBuf {
    folder.with_extension("part")
}

/// Remove a folder and what is in it, if it is there. Links in it are
/// removed, not followed.
fn clear(folder: &Path) -> std::io::Result<()> {
    match std::fs::remove_dir_all(folder) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Copy a volume that is a folder into a new archive, laid out as those of
/// the docker runtime are, so either can be restored on the other.
fn pack_folder(folder: &Path, to: &Path) -> Result<u64, String> {
    fn add(files: &mut tar::Builder<&mut Packed>, from: &Path, name: &Path) -> std::io::Result<()> {
        files.append_dir(name, from)?;
        for entry in std::fs::read_dir(from)? {
            let entry = entry?;
            let (kind, name) = (entry.file_type()?, name.join(entry.file_name()));
            if kind.is_dir() {
                add(files, &entry.path(), &name)?;
            } else if kind.is_file() || kind.is_symlink() {
                files.append_path_with_name(entry.path(), &name)?;
            }
            // Sockets and pipes hold no data, and are made anew by the app.
        }
        Ok(())
    }
    write_packed(to, |packed| {
        let mut files = tar::Builder::new(packed);
        // A link is kept as a link: what it points to may not be the app's.
        files.follow_symlinks(false);
        add(
            &mut files,
            folder,
            Path::new(VOLUME_AT.trim_start_matches('/')),
        )?;
        files.finish()
    })
    .map_err(|e| format!("could not write the backup: {e}"))
}

/// Unpack an archive beside the place of a volume and then move it there, so
/// a volume is never a part of one. Nothing is written outside that place.
fn unpack_folder(from: &Path, folder: &Path) -> Result<(), String> {
    let part = unpacking(folder);
    let done = unpack_into(from, &part)
        .and_then(|()| clear(folder).map_err(|e| e.to_string()))
        .and_then(|()| {
            std::fs::rename(part.join(VOLUME_AT.trim_start_matches('/')), folder)
                .map_err(|e| e.to_string())
        });
    let _ = clear(&part);
    done
}

fn unpack_into(from: &Path, part: &Path) -> Result<(), String> {
    let es = |e: std::io::Error| e.to_string();
    clear(part).map_err(es)?;
    std::fs::create_dir_all(part).map_err(es)?;
    let mut files = tar::Archive::new(read_archive(from).map_err(es)?);
    let mut folders = Vec::new();
    let put = |entry: &mut tar::Entry<_>| match entry.unpack_in(part) {
        Ok(true) => Ok(()),
        Ok(false) => Err("this is not a backup made by freeway".to_string()),
        // The library's own words name the file, not what was wrong with it.
        Err(e) => Err(match std::error::Error::source(&e) {
            Some(why) => format!("{e}: {why}"),
            None => e.to_string(),
        }),
    };
    for entry in files.entries().map_err(es)? {
        let mut entry = entry.map_err(es)?;
        check_entry(&entry)?;
        let link = entry.link_name_bytes().unwrap_or_default();
        for name in [entry.path_bytes(), link] {
            if cfg!(windows) && name.iter().any(|b| matches!(b, b':' | b'\\')) {
                let name = String::from_utf8_lossy(&name).into_owned();
                return Err(format!("{name:?} cannot be a file's name on Windows"));
            }
        }
        let kind = entry.header().entry_type();
        if kind.is_dir() {
            // Last, as one may not allow writing in it.
            folders.push(entry);
        } else if kind.is_file()
            || kind.is_gnu_sparse()
            || kind.is_contiguous()
            || kind.is_symlink()
            || kind.is_hard_link()
        {
            put(&mut entry)?;
        }
    }
    folders.iter_mut().rev().try_for_each(put)
}

fn copy_in(cli: &str, container: &str, from: &Path) -> Result<(), String> {
    let mut files = read_archive(from).map_err(|e| e.to_string())?;
    let mut child = std::process::Command::new(cli)
        .args(["cp", "-", &format!("{container}:/")])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    let mut to = child.stdin.take().ok_or("no input")?;
    let sent = std::io::copy(&mut files, &mut to);
    drop(to);
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    // What the engine says explains more than a pipe it closed.
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    sent.map(|_| ()).map_err(|e| e.to_string())
}

/// The name of a project's network in one environment.
pub fn network_name(project_id: &str, env: &str) -> String {
    format!("freeway-{project_id}-{env}")
}

/// True for a name freeway itself gives to an image, volume or network.
fn is_ours(kind: &str, name: &str) -> bool {
    let plain = |s: &str| {
        !s.is_empty()
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    match kind {
        "image" => name
            .strip_prefix("freeway/")
            .and_then(|rest| rest.split_once(':'))
            .is_some_and(|(service, dep)| plain(service) && plain(dep)),
        "volume" | "network" => name.strip_prefix("freeway-").is_some_and(plain),
        _ => false,
    }
}

/// The longest line the engine reads from a variables file is 64 KiB;
/// anything near that goes another way.
const ENV_FILE_LINE_LIMIT: usize = 32 * 1024;

/// How each variable reaches a container.
#[derive(Debug, Default, PartialEq)]
struct ContainerEnv {
    /// One `KEY=value` per line, given to the engine as a file only the
    /// server's user can read.
    file: String,
    /// Values a line cannot hold (more than one line, or very long). The
    /// engine's command gets them as its own environment and is told only
    /// the name.
    inherited: Vec<(String, String)>,
    /// Such values under a name the engine's command reads for itself, like
    /// `PATH`. These alone still go on the command line.
    visible: Vec<(String, String)>,
}

impl ContainerEnv {
    fn plan(env: &[(String, String)]) -> Self {
        let mut plan = ContainerEnv::default();
        for (k, v) in env {
            let one_line = !v.contains(['\n', '\r']) && v.len() < ENV_FILE_LINE_LIMIT;
            if one_line {
                plan.file.push_str(&format!("{k}={v}\n"));
            } else if changes_the_engine_command(k) {
                plan.visible.push((k.clone(), v.clone()));
            } else {
                plan.inherited.push((k.clone(), v.clone()));
            }
        }
        plan
    }
}

/// True for a name that would change how the engine's own command behaves
/// if it were set in that command's environment.
fn changes_the_engine_command(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    const EXACT: [&str; 14] = [
        "PATH",
        "PATHEXT",
        "HOME",
        "USERPROFILE",
        "SYSTEMROOT",
        "COMSPEC",
        "TEMP",
        "TMP",
        "TMPDIR",
        "APPDATA",
        "LOCALAPPDATA",
        "PROGRAMDATA",
        "NO_PROXY",
        "ALL_PROXY",
    ];
    EXACT.contains(&name.as_str())
        || name.ends_with("_PROXY")
        || [
            "DOCKER_",
            "PODMAN_",
            "CONTAINER_",
            "XDG_",
            "BUILDKIT_",
            "COMPOSE_",
        ]
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

/// What became of asking the container engine whether it is there.
#[derive(Debug, PartialEq)]
pub enum Engine {
    Answers,
    /// Its command is there, and says the engine is not running.
    Silent,
    /// There is no such command.
    NoCommand,
}

/// The most times in a row a container may stop soon after starting.
pub const MAX_FLAPS: u32 = 5;
/// A container that ran this long before stopping starts the count again.
pub const FLAP_RESET: Duration = Duration::from_secs(60);

/// Counts how often in a row a container stopped soon after it started.
#[derive(Default)]
struct Flaps(u32);

impl Flaps {
    /// Note a stop after the container ran for `ran`. True once it has
    /// stopped `MAX_FLAPS` times in a row without a long run in between.
    fn stopped(&mut self, ran: Duration) -> bool {
        self.0 = if ran >= FLAP_RESET { 1 } else { self.0 + 1 };
        self.0 >= MAX_FLAPS
    }
}

/// From where on a container's output is copied into its log.
#[derive(Clone, Copy)]
pub enum OutputFrom {
    /// All of it: the container is new.
    Start,
    /// What it said since it last stopped: it was started again.
    LastStop,
    /// What it said after this moment.
    Time(std::time::SystemTime),
}

/// From where an app's output is missing in its log, for a server that has
/// just started: the last thing the one before it wrote there.
pub fn missing_from(log: &Path) -> OutputFrom {
    let written = std::fs::metadata(log).and_then(|m| m.modified());
    OutputFrom::Time(written.unwrap_or_else(|_| std::time::SystemTime::now()))
}

/// When a container last stopped, by the engine's own clock.
async fn last_stop(cli: &str, name: &str) -> Option<String> {
    let out = Command::new(cli)
        .args(["inspect", "-f", "{{.State.FinishedAt}}", name])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .output();
    let out = tokio::time::timeout(Duration::from_secs(30), out).await;
    stop_stamp(&String::from_utf8_lossy(&out.ok()?.ok()?.stdout))
}

/// That answer, if `logs --since` takes it. One that never stopped says the
/// year 1, and podman writes times in a form of its own.
fn stop_stamp(said: &str) -> Option<String> {
    let said = said.trim();
    let usable = said.len() >= 20 && said.as_bytes()[10] == b'T' && said.ends_with('Z');
    (usable && !said.starts_with("0001")).then(|| said.to_string())
}

fn now_stamp() -> String {
    stamp(std::time::SystemTime::now())
}

/// A moment, in the form the engine's `logs --since` takes.
fn stamp(at: std::time::SystemTime) -> String {
    let at = at.duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    format!("{}.{:09}", at.as_secs(), at.subsec_nanos())
}

/// True if a container exists, is not running, and is not about to be
/// started again by the engine.
async fn stays_stopped(cli: &str, name: &str) -> bool {
    let out = Command::new(cli)
        .args([
            "inspect",
            "-f",
            "{{.State.Running}} {{.State.Restarting}}",
            name,
        ])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .output();
    match tokio::time::timeout(Duration::from_secs(30), out).await {
        Ok(Ok(out)) => String::from_utf8_lossy(&out.stdout).trim() == "false false",
        _ => false,
    }
}

/// The code a container ended with, if the engine leaves it at that.
async fn final_code(cli: &str, name: &str) -> Option<i32> {
    let what = "{{.State.Status}} {{.HostConfig.RestartPolicy.Name}} {{.State.ExitCode}}";
    let out = Command::new(cli)
        .args(["inspect", "-f", what, name])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .output();
    let out = tokio::time::timeout(Duration::from_secs(30), out).await;
    over_with(&String::from_utf8_lossy(&out.ok()?.ok()?.stdout))
}

/// That answer: `exited no 0`.
fn over_with(said: &str) -> Option<i32> {
    let mut words = said.split_whitespace();
    let (status, policy, code) = (words.next()?, words.next()?, words.next()?);
    let restart = match policy {
        "no" => Restart::Never,
        "on-failure" => Restart::OnFailure,
        _ => return None,
    };
    let code = code.parse().ok()?;
    (status == "exited" && restart.is_over(code)).then_some(code)
}

/// How often the engine has restarted a container, or `None` if it is gone.
async fn restart_count(cli: &str, name: &str) -> Option<u64> {
    let out = Command::new(cli)
        .args(["inspect", "-f", "{{.RestartCount}}", name])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .output();
    let out = tokio::time::timeout(Duration::from_secs(30), out)
        .await
        .ok()?
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout).trim().parse().ok()
}

/// Wait until the engine answers. True if it did not at first.
async fn engine_was_away(cli: &str) -> bool {
    let mut away = false;
    while Runtime::engine(cli).await != Engine::Answers {
        away = true;
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    away
}

/// Stop one app and wait until it is gone.
async fn end(mut proc: Proc) {
    // Closing its input tells the supervisor to stop the app.
    drop(proc.stdin.take());
    let exited = tokio::time::timeout(
        STOP_GRACE + Duration::from_secs(5),
        proc.gone.wait_for(|gone| *gone),
    )
    .await
    .is_ok();
    if !exited {
        kill_tree(proc.pid).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_server_asks_for_what_came_after_the_last_line_in_the_log() {
        let at = std::time::UNIX_EPOCH + Duration::new(1_798_694_751, 5_000_000);
        assert_eq!(stamp(at), "1798694751.005000000");
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("a.log");
        std::fs::write(&log, "last line\n").unwrap();
        let file = std::fs::File::options().write(true).open(&log).unwrap();
        file.set_modified(at).unwrap();
        drop(file);
        assert!(matches!(missing_from(&log), OutputFrom::Time(t) if t == at));
        // No log: nothing from before is asked for.
        let before = std::time::SystemTime::now();
        let none = missing_from(&dir.path().join("none.log"));
        assert!(matches!(none, OutputFrom::Time(t) if t >= before));
    }

    #[test]
    fn a_container_is_over_when_the_engine_leaves_it_at_that() {
        for (said, code) in [
            ("exited no 0\n", Some(0)),
            ("exited no 3", Some(3)),
            ("exited on-failure 0", Some(0)),
            // Started again in a moment, or by the engine later.
            ("exited on-failure 3", None),
            ("restarting on-failure 3", None),
            ("exited unless-stopped 0", None),
            ("running no 0", None),
            ("", None),
        ] {
            assert_eq!(over_with(said), code, "{said}");
        }
        for (name, engine) in [
            (None, "unless-stopped"),
            (Some("never"), "no"),
            (Some("on-failure"), "on-failure"),
        ] {
            assert_eq!(Restart::named(name).engine(), engine);
        }
    }

    #[test]
    fn the_time_of_a_stop_is_used_only_if_the_engine_understands_it() {
        let docker = "2026-12-30T13:49:44.890900194Z";
        assert_eq!(stop_stamp(&format!("{docker}\n")).as_deref(), Some(docker));
        for none in [
            "0001-01-01T00:00:00Z",
            "2026-12-30 13:49:44.890900194 +0000 UTC",
            "",
        ] {
            assert_eq!(stop_stamp(none), None, "{none}");
        }
    }

    #[test]
    fn a_command_takes_the_place_of_the_images_entry_point() {
        let said = |command| {
            let mut c = Command::new("docker");
            in_image(&mut c, "app:1", command);
            let args = c.as_std().get_args();
            args.map(|a| a.to_str().unwrap().to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(said(None), ["app:1"]);
        assert_eq!(
            said(Some("run it")),
            ["--entrypoint", "sh", "app:1", "-c", "run it"]
        );
    }

    #[test]
    fn an_app_is_started_by_a_shell_that_tells_it_to_end() {
        let said = |command| {
            let mut c = Command::new("docker");
            app_in_image(&mut c, "app:1", command);
            let args = c.as_std().get_args();
            args.map(|a| a.to_str().unwrap().to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(said(None), ["app:1"]);
        let args = said(Some("run it"));
        assert_eq!(args[..2], ["--stop-signal", "SIGTERM"]);
        let start = crate::detect::START;
        assert_eq!(
            args[2..],
            ["--entrypoint", "sh", "app:1", "-c", start, "run it"]
        );
    }

    #[test]
    fn what_was_freed_is_read_from_the_last_line() {
        let said = "ID\tRECLAIMABLE\tSIZE\nabc  true  125.9MB\nTotal:\t335.6MB\n";
        assert_eq!(freed(said).as_deref(), Some("335.6MB"));
        assert_eq!(freed("Total:\t0B\n"), None);
        assert_eq!(freed(""), None);
    }

    #[tokio::test]
    async fn a_build_cache_that_cannot_be_trimmed_is_an_error() {
        let runtime = |cli: &str| {
            let (exits, _) = tokio::sync::mpsc::unbounded_channel();
            Runtime::new(true, cli.into(), PathBuf::new(), exits, 1024)
        };
        // Programs that are not a container engine: one that is not there, and
        // one that does not know the command. No engine is touched here.
        assert!(runtime("no-such-engine").trim_build_cache(1).await.is_err());
        let refused = runtime("cargo").trim_build_cache(1).await.unwrap_err();
        assert!(refused.contains("builder"), "{refused}");
    }

    #[test]
    fn a_damaged_archive_is_found_before_it_is_used() {
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name);
        let mut files = tar::Builder::new(Vec::new());
        let body: Vec<u8> = (0..200_000u32)
            .flat_map(|n| (n ^ (n << 7)).to_le_bytes())
            .collect();
        let mut head = tar::Header::new_gnu();
        head.set_size(body.len() as u64);
        head.set_mode(0o600);
        files
            .append_data(&mut head, "freeway-volume/f", body.as_slice())
            .unwrap();
        let packed = files.into_inner().unwrap();
        let size = write_archive(&mut packed.as_slice(), &at("good")).unwrap();
        let good = std::fs::read(at("good")).unwrap();
        assert_eq!(good.len() as u64, size);
        check_archive(&at("good"), true).unwrap();
        // An existing backup is never written over.
        assert!(write_archive(&mut packed.as_slice(), &at("good")).is_err());

        std::fs::write(at("cut"), &good[..good.len() - 4]).unwrap();
        std::fs::write(at("half"), &good[..good.len() / 2]).unwrap();
        let mut flipped = good.clone();
        let last = flipped.len() - 6;
        flipped[last] ^= 1;
        std::fs::write(at("flipped"), flipped).unwrap();
        std::fs::write(at("text"), "not an archive").unwrap();
        write_archive(&mut [0u8; 1024].as_slice(), &at("empty")).unwrap();
        for bad in ["cut", "half", "flipped", "text", "empty", "missing"] {
            assert!(check_archive(&at(bad), false).is_err(), "{bad}");
        }
    }

    #[tokio::test]
    async fn a_volume_that_is_a_folder_is_saved_and_put_back() {
        let dir = tempfile::tempdir().unwrap();
        let (exits, _) = tokio::sync::mpsc::unbounded_channel();
        let rt = Runtime::new(
            false,
            "none".into(),
            dir.path().join("volumes"),
            exits,
            1024,
        );
        let [first, second] = volume_names("abc", "production");
        let (one, two) = (rt.volume_folder(&first), rt.volume_folder(&second));
        assert_eq!(one, dir.path().join("volumes").join("abc-production"));
        let packed = dir.path().join("b.tar.gz");
        assert!(rt.save_volume(&first, "", &packed).await.is_err());
        assert!(!packed.exists(), "no volume, no file");

        let long = "n".repeat(120);
        std::fs::create_dir_all(one.join("deep/empty")).unwrap();
        std::fs::write(one.join("deep").join(&long), "long name").unwrap();
        std::fs::write(one.join("ñ.db"), vec![7u8; 300_000]).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::{symlink, PermissionsExt};
            std::fs::write(dir.path().join("outside"), "not the app's").unwrap();
            symlink("../../outside", one.join("link")).unwrap();
            let _socket = std::os::unix::net::UnixListener::bind(one.join("sock")).unwrap();
            // A folder that allows no writing in it.
            let closed = std::fs::Permissions::from_mode(0o555);
            std::fs::set_permissions(one.join("deep"), closed).unwrap();
        }
        let size = rt.save_volume(&first, "", &packed).await.unwrap();
        assert_eq!(size, std::fs::metadata(&packed).unwrap().len());
        check_archive(&packed, true).unwrap();

        // What was there before is replaced, also what an earlier try left.
        for old in [two.clone(), unpacking(&two)] {
            std::fs::create_dir_all(&old).unwrap();
            std::fs::write(old.join("old"), "x").unwrap();
        }
        rt.fill_volume(&second, "", &packed).await.unwrap();
        assert!(rt.has_volume(&second).await && !unpacking(&two).exists());
        assert!(!two.join("old").exists() && two.join("deep/empty").is_dir());
        let read = |name: &str| std::fs::read(two.join(name)).unwrap();
        assert_eq!(read(&format!("deep/{long}")), b"long name");
        assert_eq!(read("ñ.db"), vec![7u8; 300_000]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let link = std::fs::read_link(two.join("link")).unwrap();
            assert_eq!(link, Path::new("../../outside"));
            assert!(!two.join("sock").exists());
            let mode = |at: &Path| std::fs::metadata(at).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&two.join("deep")), 0o555);
            for at in [&one, &two] {
                let open = std::fs::Permissions::from_mode(0o755);
                std::fs::set_permissions(at.join("deep"), open).unwrap();
            }
        }

        // One that is damaged leaves what is there as it is.
        let whole = std::fs::read(&packed).unwrap();
        let cut = dir.path().join("cut");
        std::fs::write(&cut, &whole[..whole.len() / 2]).unwrap();
        assert!(rt.fill_volume(&second, "", &cut).await.is_err());
        assert_eq!(read("ñ.db").len(), 300_000);
        assert!(!unpacking(&two).exists());

        // Only names that are freeway's own are removed.
        rt.remove("volume", vec!["abc-production".into(), "../x".into()])
            .await;
        assert!(one.exists());
        rt.remove("volume", vec![first, second]).await;
        assert!(!one.exists() && !two.exists());
    }

    #[test]
    fn nothing_is_unpacked_outside_a_volume() {
        use tar::EntryType as T;
        let dir = tempfile::tempdir().unwrap();
        let unpack = |entries: &[(T, &str, &str)]| {
            let mut files = tar::Builder::new(Vec::new());
            for (kind, name, link) in entries {
                let mut head = tar::Header::new_gnu();
                head.set_entry_type(*kind);
                head.as_mut_bytes()[..name.len()].copy_from_slice(name.as_bytes());
                head.as_mut_bytes()[157..157 + link.len()].copy_from_slice(link.as_bytes());
                head.set_size(0);
                head.set_mode(0o600);
                head.set_cksum();
                files.append(&head, std::io::empty()).unwrap();
            }
            let path = dir.path().join(crate::server::db::new_id());
            write_archive(&mut files.into_inner().unwrap().as_slice(), &path).unwrap();
            let done = unpack_folder(&path, &dir.path().join("volumes/v"));
            std::fs::remove_file(&path).unwrap();
            done
        };
        let good = (T::Regular, "freeway-volume/fine", "");
        unpack(&[good, (T::Link, "freeway-volume/h", "freeway-volume/fine")]).unwrap();
        for bad in [
            (T::Regular, "escaped", ""),
            (T::Regular, "freeway-volume/../../../escaped", ""),
            (T::Regular, "/escaped", ""),
            (T::Link, "freeway-volume/h", "../../secret"),
            (T::Char, "freeway-volume/d", ""),
        ] {
            assert!(unpack(&[good, bad]).is_err(), "{bad:?}");
        }
        if cfg!(windows) {
            for name in ["C:/escaped", "a:stream", "..\\..\\..\\escaped"] {
                let name = format!("freeway-volume/{name}");
                let said = unpack(&[(T::Regular, &name, "")]).unwrap_err();
                assert!(said.contains("Windows"), "{said}");
            }
        } else {
            // Through a link that is itself in the archive.
            let out = dir.path().to_str().unwrap();
            let link = (T::Symlink, "freeway-volume/l", out);
            assert!(unpack(&[link, (T::Regular, "freeway-volume/l/escaped", "")]).is_err());
        }
        // What went wrong is said, not only with which file.
        let twice = (T::Directory, "freeway-volume/fine", "");
        let said = unpack(&[good, twice]).unwrap_err();
        assert!(said.contains("fine") && said.contains(": "), "{said}");
        assert!(!dir.path().join("escaped").exists());
        let left: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
        assert_eq!(left.len(), 1, "{left:?}");
        assert!(
            dir.path().join("volumes/v/h").exists(),
            "the good one stays"
        );
    }

    #[test]
    fn a_foreign_archive_holds_only_what_belongs_in_a_volume() {
        use tar::EntryType as T;
        let dir = tempfile::tempdir().unwrap();
        let check = |kind: T, name: &str, link: &str, foreign: bool| {
            let mut head = tar::Header::new_gnu();
            head.set_entry_type(kind);
            // Written as is: the library refuses to make a bad path.
            head.as_mut_bytes()[..name.len()].copy_from_slice(name.as_bytes());
            head.as_mut_bytes()[157..157 + link.len()].copy_from_slice(link.as_bytes());
            head.set_size(0);
            head.set_mode(0o600);
            head.set_cksum();
            let mut files = tar::Builder::new(Vec::new());
            files.append(&head, std::io::empty()).unwrap();
            let path = dir.path().join(crate::server::db::new_id());
            write_archive(&mut files.into_inner().unwrap().as_slice(), &path).unwrap();
            check_archive(&path, foreign)
        };
        for (kind, name, link) in [
            (T::Directory, "freeway-volume/", ""),
            (T::Directory, "freeway-volume", ""),
            (T::Regular, "freeway-volume/a..b", ""),
            (T::Symlink, "freeway-volume/l", "/etc/passwd"),
            (T::Link, "freeway-volume/h", "freeway-volume/a"),
            (T::Fifo, "freeway-volume/p", ""),
        ] {
            assert_eq!(check(kind, name, link, true), Ok(()), "{name}");
        }
        for (kind, name, link) in [
            (T::Regular, "etc/passwd", ""),
            (T::Regular, "/freeway-volume/a", ""),
            (T::Regular, "freeway-volume/../etc/passwd", ""),
            (T::Regular, "freeway-volume/a/..", ""),
            (T::Regular, "freeway-volumes/a", ""),
            (T::Symlink, "freeway-volume", "/etc"),
            (T::Regular, "freeway-volume", ""),
            (T::Link, "freeway-volume/h", "etc/shadow"),
            (T::Link, "freeway-volume/h", "freeway-volume/../etc/shadow"),
            (T::Block, "freeway-volume/d", ""),
            (T::Char, "freeway-volume/d", ""),
        ] {
            assert!(check(kind, name, link, true).is_err(), "{name} {link}");
        }
        // What this server saved itself it can always put back.
        assert_eq!(check(T::Char, "freeway-volume/d", "", false), Ok(()));
    }

    #[test]
    fn the_folders_an_image_keeps_data_in_are_read() {
        assert_eq!(
            names_of("{\"/data/db\":{},\"/data/configdb\":{}}\n"),
            ["/data/configdb", "/data/db"]
        );
        for none in ["null\n", "{}", "", "not json"] {
            assert!(names_of(none).is_empty(), "{none}");
        }
    }

    #[test]
    fn the_tcp_ports_an_image_names_are_read() {
        assert_eq!(tcp_ports_of("{\"6379/tcp\":{}}\n"), [6379]);
        assert_eq!(
            tcp_ports_of("{\"33060/tcp\":{},\"3306/tcp\":{},\"53/udp\":{}}"),
            [3306, 33060]
        );
        assert!(tcp_ports_of("null").is_empty());
        assert!(tcp_ports_of("{\"99999/tcp\":{},\"x/tcp\":{}}").is_empty());
    }

    #[test]
    fn an_app_that_was_started_again_in_between_was_not_up_all_the_time() {
        let up = run_of("true false 2026-12-30T10:00:00.1Z\n").unwrap();
        assert!(same_run(&up, Some(&up)));
        let again = run_of("true false 2026-12-30T10:00:00.9Z\n").unwrap();
        assert!(!same_run(&up, Some(&again)));
        assert!(!same_run(&up, None));
        let waiting = run_of("true true 2026-12-30T10:00:00.1Z\n").unwrap();
        assert!(!same_run(&up, Some(&waiting)));
        assert!(!same_run(&waiting, Some(&waiting)));
        for gone in ["false false 2026-12-30T10:00:00.1Z", ""] {
            assert_eq!(run_of(gone), None);
        }
        // A plain process has no more to say than that it runs.
        assert!(same_run("", Some("")));
    }

    #[test]
    fn the_engine_s_usage_line_is_read_as_figures() {
        let line = r#"{"BlockIO":"0B / 0B","CPUPerc":"12.50%","Container":"abc","ID":"abc","MemPerc":"5.05%","MemUsage":"788MiB / 15.6GiB","Name":"freeway-x","NetIO":"1kB / 2kB","PIDs":"7"}"#;
        let usage = parse_usage(line).unwrap();
        assert_eq!(usage.cpu_percent, 12.5);
        assert_eq!(usage.memory_bytes, 788 * 1024 * 1024);
        assert_eq!(
            (usage.network_in_bytes, usage.network_out_bytes),
            (Some(1000), Some(2000))
        );
        assert_eq!(
            (usage.disk_read_bytes, usage.disk_write_bytes),
            (Some(0), Some(0))
        );
        // Without them, or with something unreadable, the rest still counts.
        let plain = parse_usage(
            r#"{"CPUPerc":"1%","MemUsage":"1MiB / 2MiB","NetIO":"n/a","BlockIO":"4.1MB / 12kB"}"#,
        )
        .unwrap();
        assert_eq!(
            (plain.network_in_bytes, plain.network_out_bytes),
            (None, None)
        );
        assert_eq!(
            (plain.disk_read_bytes, plain.disk_write_bytes),
            (Some(4_100_000), Some(12_000))
        );
        assert_eq!(
            usage.memory_limit_bytes,
            (15.6 * 1024.0 * 1024.0 * 1024.0) as u64
        );
        for (text, bytes) in [
            ("0B", 0),
            ("512B", 512),
            ("1.5kB", 1500),
            ("2KiB", 2048),
            ("96MiB", 96 << 20),
            (" 1GiB ", 1 << 30),
            ("3MB", 3_000_000),
        ] {
            assert_eq!(size_in_bytes(text), Some(bytes), "{text}");
        }
        for bad in ["", "MiB", "12", "12 parsecs", "-1MiB", "x1MiB"] {
            assert_eq!(size_in_bytes(bad), None, "{bad}");
        }
        for bad in [
            "",
            "not json",
            "{}",
            r#"{"CPUPerc":"fast","MemUsage":"1MiB / 2MiB"}"#,
            r#"{"CPUPerc":"1%","MemUsage":"1MiB"}"#,
            r#"{"CPUPerc":"--","MemUsage":"-- / --"}"#,
        ] {
            assert!(parse_usage(bad).is_none(), "{bad}");
        }
    }

    fn log_file(dir: &tempfile::TempDir) -> (PathBuf, std::fs::File) {
        let path = dir.path().join("d.log");
        let file = open_log(&path).unwrap();
        (path, file)
    }

    #[test]
    fn output_is_stored_up_to_the_cap_with_one_notice() {
        let dir = tempfile::tempdir().unwrap();
        let (path, mut file) = log_file(&dir);
        append_capped(&mut file, b"12345", 8);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "12345");
        // This chunk crosses the cap: the part that fits is kept, then the notice.
        append_capped(&mut file, b"6789abc", 8);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("12345678\n==> Log limit"), "{text}");
        // Later output, from this or another writer, adds nothing.
        let mut other = open_log(&path).unwrap();
        append_capped(&mut other, b"more", 8);
        append_capped(&mut file, b"more", 8);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        assert_eq!(text.matches("Log limit").count(), 1);
    }

    #[test]
    fn output_that_exactly_fills_the_cap_gets_its_notice_on_the_next_write() {
        let dir = tempfile::tempdir().unwrap();
        let (path, mut file) = log_file(&dir);
        append_capped(&mut file, b"1234", 4);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "1234");
        append_capped(&mut file, b"5", 4);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.starts_with("1234\n==> Log limit") && !text.contains('5'),
            "{text}"
        );
    }

    #[test]
    fn only_names_freeway_gives_are_removed() {
        assert!(is_ours("image", &image_tag("23fc4ed589e2", "ec880c240d9e")));
        assert!(is_ours(
            "volume",
            &volume_names("23fc4ed589e2", "production")[1]
        ));
        assert!(is_ours("network", &network_name("882b75db79eb", "pr-12")));
        for (kind, name) in [
            ("image", "redis:7"),
            ("image", "postgres"),
            ("image", "freeway/x"),
            ("image", "freeway/:y"),
            ("image", "freeway/a:b --force"),
            ("image", "-f"),
            ("volume", "pgdata"),
            ("volume", "freeway-"),
            ("volume", "freeway-a b"),
            ("network", "bridge"),
            ("container", "freeway-abc"),
        ] {
            assert!(!is_ours(kind, name), "{kind} {name}");
        }
    }

    #[tokio::test]
    async fn removing_is_a_no_op_on_the_process_runtime() {
        let (exits, _) = tokio::sync::mpsc::unbounded_channel();
        let dir = tempfile::tempdir().unwrap();
        let at = dir.path().to_path_buf();
        let rt = Runtime::new(false, "no-such-cli".into(), at, exits, 1024);
        rt.remove("image", vec![image_tag("a", "b")]).await;
    }

    #[test]
    fn container_variables_stay_off_the_command_line() {
        let pair = |k: &str, v: &str| (k.to_string(), v.to_string());
        let key = "-----BEGIN KEY-----\nabc\n-----END KEY-----";
        let long = "x".repeat(ENV_FILE_LINE_LIMIT);
        let plan = ContainerEnv::plan(&[
            pair("TOKEN", "s3cret value # not a comment"),
            pair("EMPTY", ""),
            pair("QUOTED", "\"kept as typed\""),
            pair("PRIVATE_KEY", key),
            pair("LONG", &long),
            pair("CARRIAGE", "a\rb"),
            pair("PATH", "/one\n/two"),
            pair("https_proxy", "a\nb"),
            pair("DOCKER_HOST", "tcp://elsewhere"),
        ]);
        assert_eq!(
            plan.file,
            "TOKEN=s3cret value # not a comment\nEMPTY=\nQUOTED=\"kept as typed\"\nDOCKER_HOST=tcp://elsewhere\n"
        );
        assert_eq!(
            plan.inherited,
            [
                pair("PRIVATE_KEY", key),
                pair("LONG", &long),
                pair("CARRIAGE", "a\rb")
            ]
        );
        // Only a value that fits no line, under a name the command reads itself.
        assert_eq!(
            plan.visible,
            [pair("PATH", "/one\n/two"), pair("https_proxy", "a\nb")]
        );
        assert_eq!(ContainerEnv::plan(&[]), ContainerEnv::default());
    }

    #[test]
    fn what_a_shell_left_running_is_found_by_its_mark() {
        let script = sweep("FREEWAY_SHELL=abc123");
        // The whole variable must match, not a part of one.
        assert!(
            script.contains("grep -qx 'FREEWAY_SHELL=abc123'"),
            "{script}"
        );
        assert!(script.contains("/proc/[0-9]*") && script.contains("$p/environ"));
        assert!(script.contains("kill -9 ${p#/proc/}"), "{script}");
        // Finding nothing is not a failure.
        assert!(script.ends_with("true"));
    }

    #[test]
    fn only_freeways_own_builds_are_kept_from_being_fetched() {
        assert!(built_here("freeway/01b1448474ac:e320b72299a2"));
        // Images a service asks for, even ones that look alike.
        for asked in [
            "redis:7",
            "postgres:16",
            "freeway/app:latest",
            "freeway/01b1448474ac",
            "freeway/01b1448474ac:latest",
            "ghcr.io/freeway/01b1448474ac:e320b72299a2",
            "freeway/01b1448474aZ:e320b72299a2",
            "",
        ] {
            assert!(!built_here(asked), "{asked}");
        }
    }

    #[test]
    fn a_container_that_keeps_stopping_is_noticed() {
        let short = Duration::from_secs(3);
        let mut f = Flaps::default();
        for _ in 1..MAX_FLAPS {
            assert!(!f.stopped(short));
        }
        assert!(
            f.stopped(short),
            "the fifth short run in a row is one too many"
        );
        // A long run in between starts the count again.
        let mut f = Flaps::default();
        for _ in 1..MAX_FLAPS {
            assert!(!f.stopped(short));
        }
        assert!(!f.stopped(FLAP_RESET));
        assert!(!f.stopped(short));
    }

    #[tokio::test]
    async fn the_restart_count_of_a_missing_container_is_none() {
        // No engine, or no such container: either way there is nothing to follow.
        assert_eq!(restart_count("no-such-container-cli", "x").await, None);
        let stamp = now_stamp();
        let (secs, nanos) = stamp.split_once('.').unwrap();
        assert!(secs.parse::<u64>().unwrap() > 1_700_000_000);
        assert_eq!(nanos.len(), 9);
    }

    #[tokio::test]
    async fn a_supervisor_notes_its_app_and_clears_the_note() {
        let dir = tempfile::tempdir().unwrap();
        let note = dir.path().join("a.pid");
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let slow = if cfg!(windows) {
            "ping -n 60 127.0.0.1 >NUL"
        } else {
            "sleep 60"
        };
        let run = tokio::spawn(supervise_until(
            None,
            Some(slow.into()),
            Some(note.clone()),
            Held::default(),
            async move {
                let _ = stopped.await;
            },
        ));
        // While the app runs, the note holds a process id.
        let started = std::time::Instant::now();
        while !note.exists() {
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "no note was written"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let pid: u32 = std::fs::read_to_string(&note).unwrap().parse().unwrap();
        assert!(pid > 0);
        stop.send(()).unwrap();
        run.await.unwrap().unwrap();
        assert!(!note.exists(), "the note outlived the app");

        // A note with nothing useful in it is removed without harm.
        std::fs::write(&note, "not a number").unwrap();
        stop_left_behind(&note).await;
        assert!(!note.exists());
        stop_left_behind(&note).await;
    }

    #[tokio::test]
    async fn the_supervisor_passes_on_the_exit_code_of_an_app_that_ends() {
        let never = std::future::pending::<()>();
        let code = supervise_until(None, Some("exit 3".into()), None, Held::default(), never).await;
        assert_eq!(code, Ok(3));
        let never = std::future::pending::<()>();
        assert_eq!(
            supervise_until(None, Some("exit 0".into()), None, Held::default(), never).await,
            Ok(0)
        );
        assert!(supervise_until(
            None,
            None,
            None,
            Held::default(),
            std::future::pending::<()>()
        )
        .await
        .is_err());
    }

    #[tokio::test]
    async fn the_supervisor_stops_the_app_and_its_children_when_told() {
        // The app is a shell that starts another program: two levels of processes.
        let slow = if cfg!(windows) {
            "ping -n 60 127.0.0.1"
        } else {
            "sleep 60"
        };
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let started = std::time::Instant::now();
        let run = tokio::spawn(supervise_until(
            None,
            Some(slow.into()),
            None,
            Held::default(),
            async move {
                let _ = stopped.await;
            },
        ));
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(!run.is_finished(), "the app ended by itself");
        stop.send(()).unwrap();
        let code = tokio::time::timeout(Duration::from_secs(15), run)
            .await
            .expect("the supervisor did not stop the app")
            .unwrap();
        assert_eq!(code, Ok(1));
        assert!(started.elapsed() < Duration::from_secs(20));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn on_windows_an_app_gets_no_more_memory_than_its_limit() {
        // Fails where the memory is refused.
        let greedy = "powershell -NoProfile -Command \"$ErrorActionPreference='Stop'; \
                      $a = New-Object byte[] 400MB; exit 7\"";
        let with = |memory_mb| {
            let limits = Limits {
                memory_mb,
                cpu_milli: None,
            };
            let held = Held {
                limits,
                group: None,
            };
            supervise_until(
                None,
                Some(greedy.into()),
                None,
                held,
                std::future::pending::<()>(),
            )
        };
        let (free, limited) = tokio::join!(with(None), with(Some(300)));
        assert_eq!(free, Ok(7), "it gets the memory where there is no limit");
        assert_eq!(limited, Ok(1));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn on_windows_an_app_takes_along_what_it_started_when_stopped_and_when_it_ends() {
        // A middle shell starts a worker and ends at once, so no parent link
        // leads to the worker, which writes its file about 3 s later.
        fn worker(late: &Path) -> String {
            let late = late.to_str().unwrap();
            assert!(!late.contains(' '), "the test cannot quote {late}");
            format!("cmd /C start /B cmd /C \"ping -n 4 127.0.0.1 >nul & echo x> {late}\"")
        }
        let stopped = tempfile::tempdir().unwrap();
        let ended = tempfile::tempdir().unwrap();
        let stopped_late = stopped.path().join("late.txt");
        let ended_late = ended.path().join("late.txt");
        let (on_stop, on_end) = tokio::join!(
            supervise_until(
                None,
                Some(format!(
                    "{} & ping -n 30 127.0.0.1 >nul",
                    worker(&stopped_late)
                )),
                None,
                Held::default(),
                tokio::time::sleep(Duration::from_secs(1)),
            ),
            supervise_until(
                None,
                Some(worker(&ended_late)),
                None,
                Held::default(),
                std::future::pending::<()>(),
            ),
        );
        assert_eq!(on_stop, Ok(1));
        assert_eq!(on_end, Ok(0));
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(
            (stopped_late.exists(), ended_late.exists()),
            (false, false),
            "what the app started went on (when stopped, when it ended by itself)"
        );
    }

    fn runtime(cap: u64) -> Runtime {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        Runtime::new(false, "docker".into(), PathBuf::new(), tx, cap)
    }

    #[tokio::test]
    async fn run_logged_records_output_and_reports_failure() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("d.log");
        let rt = runtime(1024 * 1024);
        rt.run_logged(
            shell("echo hello-from-step"),
            &log,
            "step",
            Duration::from_secs(30),
        )
        .await
        .unwrap();
        assert!(std::fs::read_to_string(&log)
            .unwrap()
            .contains("hello-from-step"));

        let failed = rt
            .run_logged(shell("exit 3"), &log, "step", Duration::from_secs(30))
            .await
            .unwrap_err();
        assert!(failed.contains("step failed"), "{failed}");

        let missing = rt
            .run_logged(
                Command::new("no-such-program-freeway-test"),
                &log,
                "tool",
                Duration::from_secs(30),
            )
            .await
            .unwrap_err();
        assert!(missing.contains("could not run tool"), "{missing}");
    }

    #[tokio::test]
    async fn run_logged_stops_a_command_that_runs_too_long() {
        let dir = tempfile::tempdir().unwrap();
        let rt = runtime(1024);
        let slow = if cfg!(windows) {
            "ping -n 30 127.0.0.1"
        } else {
            "sleep 30"
        };
        let started = std::time::Instant::now();
        let err = rt
            .run_logged(
                shell(slow),
                &dir.path().join("d.log"),
                "slow step",
                Duration::from_millis(300),
            )
            .await
            .unwrap_err();
        assert!(err.contains("timed out"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    /// A measurement, not a check: run it with every processor busy to see how
    /// often a shell gets to its next step after being stopped.
    /// `cargo test --lib next_step -- --ignored --nocapture`
    #[cfg(windows)]
    #[ignore]
    #[tokio::test]
    async fn how_often_a_stopped_shell_runs_its_next_step() {
        let dir = tempfile::tempdir().unwrap();
        let rt = runtime(1024);
        let times = 100;
        for i in 0..times {
            let late = dir.path().join(format!("late-{i}.txt"));
            let line = format!(
                "ping -n 30 127.0.0.1 >nul& echo x> {}",
                late.to_str().unwrap()
            );
            let _ = rt
                .run_fed_until(
                    shell(&line),
                    &dir.path().join("d.log"),
                    "the step",
                    Duration::from_secs(60),
                    tokio::time::sleep(Duration::from_millis(400)),
                    None,
                )
                .await;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
        let ran = (0..times)
            .filter(|i| dir.path().join(format!("late-{i}.txt")).exists())
            .count();
        println!("the next step ran after the stop in {ran} of {times}");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn on_windows_a_stopped_command_takes_along_what_outlived_its_parent() {
        // A middle shell starts a worker and ends at once, so no parent link
        // leads to the worker, which writes its file about 3 s later.
        fn command(late: &Path) -> Command {
            let late = late.to_str().unwrap();
            assert!(!late.contains(' '), "the test cannot quote {late}");
            shell(&format!(
                "cmd /C start /B cmd /C \"ping -n 4 127.0.0.1 >nul & echo x> {late}\" \
                 & ping -n 30 127.0.0.1 >nul"
            ))
        }
        let left = tempfile::tempdir().unwrap();
        let slow = tempfile::tempdir().unwrap();
        let left_late = left.path().join("late.txt");
        let slow_late = slow.path().join("late.txt");
        let (left_log, slow_log) = (left.path().join("d.log"), slow.path().join("d.log"));
        let rt = runtime(1024);
        // Both ways of stopping at once: the reader went away, and time ran out.
        let (went_away, timed_out) = tokio::join!(
            rt.run_fed_until(
                command(&left_late),
                &left_log,
                "left step",
                Duration::from_secs(60),
                tokio::time::sleep(Duration::from_secs(1)),
                None,
            ),
            rt.run_fed_until(
                command(&slow_late),
                &slow_log,
                "slow step",
                Duration::from_secs(1),
                std::future::pending(),
                None,
            ),
        );
        let went_away = went_away.unwrap_err();
        assert!(went_away.contains("was stopped"), "{went_away}");
        let timed_out = timed_out.unwrap_err();
        assert!(timed_out.contains("timed out"), "{timed_out}");
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(
            (left_late.exists(), slow_late.exists()),
            (false, false),
            "what the command started went on after it was stopped"
        );
    }

    #[tokio::test]
    async fn a_noisy_command_cannot_grow_the_log_past_the_cap() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("d.log");
        let noisy = if cfg!(windows) {
            "for /L %i in (1,1,4000) do @echo line-%i-0123456789012345678901234567890123456789"
        } else {
            "i=0; while [ $i -lt 4000 ]; do echo line-$i-0123456789012345678901234567890123456789; i=$((i+1)); done"
        };
        // The command prints about 200 KiB and must still finish: output past the cap is read and dropped.
        // The time only ends a hang: with the processor full, 60 s was once too short.
        runtime(4096)
            .run_logged(shell(noisy), &log, "noisy step", Duration::from_secs(300))
            .await
            .unwrap();
        let text = std::fs::read_to_string(&log).unwrap();
        assert!(text.len() < 4096 + 200, "log is {} bytes", text.len());
        assert_eq!(
            text.matches("Log limit of 4 KiB reached").count(),
            1,
            "{}",
            &text[text.len().saturating_sub(200)..]
        );
    }
}
