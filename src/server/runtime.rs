//! Where deployments actually run. Two runtimes share one interface:
//!
//! - `docker`: each deployment is a container (any CLI compatible with
//!   `docker`, such as podman, works). This is the runtime for real use.
//! - `process`: each deployment is a plain child process on the host, with no
//!   isolation. It needs nothing installed, which makes it right for trying
//!   freeway out and for the test suite.

use std::{
    collections::HashMap,
    io::Write,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{process::Command, sync::mpsc::UnboundedSender};

const BUILD_TIMEOUT: Duration = Duration::from_secs(30 * 60);

pub struct Runtime {
    docker: bool,
    cli: String,
    /// Process runtime only: deployment id to process id.
    procs: Arc<Mutex<HashMap<String, u32>>>,
    /// Receives the id of a deployment whose process exited on its own.
    exits: UnboundedSender<String>,
}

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
    pub log: PathBuf,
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

fn to_log(cmd: &mut Command, log: &Path) -> Result<(), String> {
    let out = open_log(log).map_err(|e| format!("cannot open log file: {e}"))?;
    let err = out
        .try_clone()
        .map_err(|e| format!("cannot open log file: {e}"))?;
    cmd.stdin(Stdio::null())
        .stdout(Stdio::from(out))
        .stderr(Stdio::from(err));
    Ok(())
}

async fn run_logged(mut cmd: Command, log: &Path, what: &str) -> Result<(), String> {
    to_log(&mut cmd, log)?;
    cmd.kill_on_drop(true);
    let status = tokio::time::timeout(BUILD_TIMEOUT, cmd.status())
        .await
        .map_err(|_| {
            format!(
                "{what} timed out after {} minutes",
                BUILD_TIMEOUT.as_secs() / 60
            )
        })?
        .map_err(|e| format!("could not run {what}: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{what} failed ({status})"))
    }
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
        let signal = |sig: &'static str| {
            let group = group.clone();
            async move {
                let _ = Command::new("kill")
                    .args([sig, "--", &group])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .await;
            }
        };
        signal("-TERM").await;
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(5)).await;
            signal("-KILL").await;
        });
    }
}

fn container_name(dep_id: &str) -> String {
    format!("freeway-{dep_id}")
}

impl Runtime {
    pub fn new(docker: bool, cli: String, exits: UnboundedSender<String>) -> Self {
        Runtime {
            docker,
            cli,
            procs: Arc::default(),
            exits,
        }
    }

    pub fn is_docker(&self) -> bool {
        self.docker
    }

    pub fn name(&self) -> &'static str {
        if self.docker {
            "docker"
        } else {
            "process"
        }
    }

    /// True if the container CLI can reach a running engine.
    pub async fn engine_available(cli: &str) -> bool {
        let probe = Command::new(cli)
            .arg("info")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .status();
        matches!(tokio::time::timeout(Duration::from_secs(10), probe).await, Ok(Ok(s)) if s.success())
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
        run_logged(c, log, "image build").await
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
        run_logged(c, log, "build step").await
    }

    pub async fn launch(&self, l: Launch) -> Result<(), String> {
        if self.docker {
            self.launch_container(l).await
        } else {
            self.launch_process(l)
        }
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

        let mut c = Command::new(&self.cli);
        c.args([
            "run",
            "-d",
            "--name",
            &name,
            "--restart",
            "unless-stopped",
            "--label",
            "freeway=1",
        ]);
        c.args(["--network", &l.network, "--network-alias", &l.alias]);
        // Published on loopback only: the proxy is the way in from outside.
        c.args([
            "-p",
            &format!("127.0.0.1:{}:{}", l.host_port, l.internal_port),
        ]);
        if let Some((volume, mount)) = &l.volume {
            c.args(["-v", &format!("{volume}:{mount}")]);
        }
        for (k, v) in &l.env {
            c.arg("-e").arg(format!("{k}={v}"));
        }
        c.arg(&l.artifact);
        if let Some(start) = &l.start {
            c.args(["sh", "-c", start]);
        }
        run_logged(c, &l.log, "container start").await?;

        let mut follow = Command::new(&self.cli);
        follow.args(["logs", "-f", &name]);
        to_log(&mut follow, &l.log)?;
        // Ends by itself when the container is removed.
        let _ = follow.spawn();
        Ok(())
    }

    fn launch_process(&self, l: Launch) -> Result<(), String> {
        let mut c = if l.static_site {
            let exe = std::env::current_exe()
                .map_err(|e| format!("cannot find the freeway binary: {e}"))?;
            let mut c = Command::new(exe);
            c.arg("static-serve").arg(&l.artifact);
            c
        } else {
            shell(
                l.start
                    .as_deref()
                    .ok_or("this deployment has no start command")?,
            )
        };
        c.current_dir(&l.artifact).envs(l.env.iter().cloned());
        to_log(&mut c, &l.log)?;
        #[cfg(unix)]
        c.process_group(0);
        let mut child = c
            .spawn()
            .map_err(|e| format!("could not start the app: {e}"))?;
        let pid = child.id().ok_or("the app exited immediately")?;
        self.procs.lock().unwrap().insert(l.dep_id.clone(), pid);

        let (procs, exits, dep_id) = (self.procs.clone(), self.exits.clone(), l.dep_id);
        tokio::spawn(async move {
            let _ = child.wait().await;
            // Still registered means nobody asked it to stop: it died on its own.
            let mut map = procs.lock().unwrap();
            if map.get(&dep_id) == Some(&pid) {
                map.remove(&dep_id);
                drop(map);
                let _ = exits.send(dep_id);
            }
        });
        Ok(())
    }

    pub async fn stop(&self, dep_id: &str) {
        if self.docker {
            let _ = Command::new(&self.cli)
                .args(["rm", "-f", &container_name(dep_id)])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await;
        } else {
            let pid = self.procs.lock().unwrap().remove(dep_id);
            if let Some(pid) = pid {
                kill_tree(pid).await;
            }
        }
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

    /// Docker only: start a container that exists but is stopped.
    pub async fn restart_existing(&self, dep_id: &str) -> bool {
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
        let pids: Vec<u32> = self
            .procs
            .lock()
            .unwrap()
            .drain()
            .map(|(_, pid)| pid)
            .collect();
        for pid in pids {
            kill_tree(pid).await;
        }
    }
}
