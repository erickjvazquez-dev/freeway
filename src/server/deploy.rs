//! The deploy pipeline: fetch the source, build it, start it, wait until it
//! answers, then switch traffic over and stop the version it replaces. The old
//! version keeps serving until the new one is healthy, and stays if it never is.
//! With a volume the old version is stopped first, as two must not have the
//! same data open, and is started again if the new one never is healthy.

use super::{
    runtime::{logline, missing_from, same_run, Launch, Restart},
    AppState,
};
use crate::server::db::SHARED;
use crate::{
    detect,
    model::{Deployment, Environment, Project, Service},
    vars,
};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

/// Uploads may not unpack to more than this, whatever their compressed size.
const MAX_UNPACKED_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// ...or to more files and folders than this.
const MAX_ENTRIES: usize = 200_000;

fn es(e: impl std::fmt::Display) -> String {
    e.to_string()
}

/// Unpack a gzipped tarball. Only plain files and folders are written, and
/// nothing lands outside `dst`.
pub fn extract(tarball: &Path, dst: &Path) -> Result<(), String> {
    extract_limited(tarball, dst, MAX_UNPACKED_BYTES, MAX_ENTRIES)
}

fn extract_limited(
    tarball: &Path,
    dst: &Path,
    max_bytes: u64,
    max_entries: usize,
) -> Result<(), String> {
    std::fs::create_dir_all(dst).map_err(es)?;
    let file = std::fs::File::open(tarball).map_err(es)?;
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(file));
    let mut total = 0u64;
    let mut entries = 0usize;
    for entry in archive
        .entries()
        .map_err(|e| format!("not a valid upload: {e}"))?
    {
        let mut entry = entry.map_err(|e| format!("not a valid upload: {e}"))?;
        let kind = entry.header().entry_type();
        if !(kind.is_file() || kind.is_dir()) {
            continue;
        }
        // Empty files and folders cost no bytes but still fill the disk's file table.
        entries += 1;
        if entries > max_entries {
            return Err(format!(
                "the upload holds more than {max_entries} files and folders"
            ));
        }
        total += entry.size();
        if total > max_bytes {
            return Err(format!(
                "the upload unpacks to more than {} MiB",
                max_bytes / (1024 * 1024)
            ));
        }
        entry
            .unpack_in(dst)
            .map_err(|e| format!("could not unpack the upload: {e}"))?;
    }
    Ok(())
}

/// Run git and return what it printed, or `None` if it failed or took too long.
async fn git_says(args: &[&str]) -> Option<String> {
    let mut c = tokio::process::Command::new("git");
    c.args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    let out = tokio::time::timeout(Duration::from_secs(30), c.output())
        .await
        .ok()?
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// A commit id as git prints it, and nothing else.
fn commit_id(text: &str) -> Option<String> {
    let id = text.split_whitespace().next()?;
    (matches!(id.len(), 40 | 64) && id.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| id.to_string())
}

/// The commit at the tip of a service's branch in its repository.
pub async fn remote_head(repo: &str, branch: Option<&str>) -> Option<String> {
    let name = match branch {
        Some(branch) => format!("refs/heads/{branch}"),
        None => "HEAD".to_string(),
    };
    commit_id(&git_says(&["ls-remote", "--", repo, &name]).await?)
}

/// The paths that differ between two commits of a repository, or `None` if
/// that could not be found out. Only the lists of files are fetched, not
/// their contents.
async fn changed_paths(st: &AppState, repo: &str, old: &str, new: &str) -> Option<Vec<String>> {
    let dir = st
        .cfg
        .data_dir
        .join("builds")
        .join(format!("{}.diff", crate::server::db::new_id()));
    std::fs::create_dir_all(&dir).ok()?;
    let at = dir.to_str()?.to_string();
    let listed = async {
        git_says(&["-C", &at, "init", "-q"]).await?;
        git_says(&[
            "-C",
            &at,
            "fetch",
            "-q",
            "--depth",
            "1",
            "--filter=blob:none",
            "--",
            repo,
            old,
            new,
        ])
        .await?;
        git_says(&["-C", &at, "diff", "--name-only", "--no-renames", old, new]).await
    }
    .await;
    let _ = std::fs::remove_dir_all(&dir);
    Some(listed?.lines().map(str::to_string).collect())
}

/// Deploy every service whose repository has a commit newer than the one it
/// was last deployed from. Returns how many deployments were started.
///
/// A service that has never been deployed from its repository is left alone:
/// the first deploy is the owner's to start. The commit is recorded when it is
/// cloned, so a commit whose build fails is not built again and again.
pub async fn poll_repos(st: &Arc<AppState>) -> usize {
    let mut started = 0;
    for proj in st.db.projects().unwrap_or_default() {
        for svc in st.db.services(&proj.id).unwrap_or_default() {
            started += check_repo(st, &proj, &svc).await;
        }
    }
    started
}

/// Check one service's repository now, as a push notice from its git host
/// asks. Returns whether a deployment was started.
pub async fn check_service(st: &Arc<AppState>, service_id: &str) -> bool {
    let Ok(Some(svc)) = st.db.service(service_id) else {
        return false;
    };
    let Ok(Some(proj)) = st.db.project(&svc.project_id) else {
        return false;
    };
    check_repo(st, &proj, &svc).await > 0
}

/// The environment that follows a service's own branch.
fn main_environment(envs: &[Environment]) -> Option<&Environment> {
    envs.iter()
        .find(|e| e.name == "production")
        .or(envs.first())
}

/// What each environment of a service is built from. Previews of pull
/// requests are not in it: those have their own branch and their own notices.
pub fn branches(
    st: &AppState,
    svc: &Service,
) -> rusqlite::Result<Vec<(Environment, crate::model::EnvBranch)>> {
    let envs = st.db.environments(&svc.project_id)?;
    let main = main_environment(&envs).map(|e| e.id.clone());
    let on = svc.repo.is_some() && svc.deploy_on_push != Some(false);
    let mut all = Vec::new();
    for env in envs {
        if st.db.preview_branch(&svc.id, &env.id)?.is_some() {
            continue;
        }
        let own = st.db.env_branch(&svc.id, &env.id)?;
        let is_main = main.as_deref() == Some(env.id.as_str());
        let said = crate::model::EnvBranch {
            environment: env.name.clone(),
            follows: on && (is_main || own.is_some()),
            branch: own.or_else(|| svc.branch.clone()),
        };
        all.push((env, said));
    }
    Ok(all)
}

/// Build a service from another branch in one environment, which follows it
/// from then on; `None` undoes that. In production it is the service's own
/// branch that changes.
pub fn set_branch(
    st: &AppState,
    svc: &Service,
    env: &Environment,
    branch: Option<&str>,
) -> rusqlite::Result<()> {
    let envs = st.db.environments(&svc.project_id)?;
    if main_environment(&envs).is_some_and(|main| main.id == env.id) {
        let mut svc = svc.clone();
        svc.branch = branch.map(str::to_string);
        return st.db.update_service(&svc);
    }
    st.db.set_env_branch(&svc.id, &env.id, branch)
}

/// Returns how many deployments were started.
async fn check_repo(st: &Arc<AppState>, proj: &Project, svc: &Service) -> usize {
    let mut started = 0;
    for (env, from) in branches(st, svc).unwrap_or_default() {
        if from.follows && check_branch(st, proj, svc, &env, from.branch.as_deref()).await {
            started += 1;
        }
    }
    started
}

async fn check_branch(
    st: &Arc<AppState>,
    proj: &Project,
    svc: &Service,
    env: &Environment,
    branch: Option<&str>,
) -> bool {
    let Some(repo) = svc.repo.as_deref() else {
        return false;
    };
    let Ok(Some(deployed)) = st.db.repo_head(&svc.id, &env.id) else {
        return false;
    };
    // One at a time: a deployment on its way will pick up the newest commit.
    if !matches!(st.db.in_flight(&svc.id, &env.id), Ok((0, _))) {
        return false;
    }
    let Some(head) = remote_head(repo, branch).await else {
        return false;
    };
    if head == deployed {
        return false;
    }
    // The app may say which paths matter to what runs. A commit that changes
    // none of them is noted and not deployed. If the change cannot be worked
    // out, it is deployed: a wasted build is better than a fix that never ships.
    let watch = st.db.repo_watch(&svc.id, &env.id).unwrap_or_default();
    if !watch.is_empty() {
        if let Some(changed) = changed_paths(st, repo, &deployed, &head).await {
            if !crate::appconfig::touches_watched(&watch, &changed) {
                crate::note!(
                    "{}/{} ({}): commit {} changes no watched path, not deployed",
                    proj.name,
                    svc.name,
                    env.name,
                    &head[..12]
                );
                let _ = st.db.set_repo_head(&svc.id, &env.id, &head);
                return false;
            }
        }
    }
    super::api::start_deployment(st, svc, env, "repo", None, None).is_ok()
}

/// Move a folder. On Windows a virus scanner holds new files for a moment.
fn rename(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut tries = if cfg!(windows) { 20 } else { 1 };
    loop {
        tries -= 1;
        match std::fs::rename(from, to) {
            Err(_) if tries > 0 => std::thread::sleep(Duration::from_millis(100)),
            done => return done,
        }
    }
}

/// Leave only one folder of the source, as if it had been all of it.
fn keep_only(src: &Path, root: &str) -> Result<(), String> {
    if !src.join(root).is_dir() {
        return Err(format!(
            "the app's source has no folder {root}: deploy from the top of the source, \
             or change the folder with `freeway set --root`"
        ));
    }
    let whole = src.with_extension("whole");
    let moved = rename(src, &whole).and_then(|()| rename(&whole.join(root), src));
    let _ = std::fs::remove_dir_all(&whole);
    moved.map_err(es)
}

/// The paths that matter to an app: what its own file says, and else its
/// folder, as nothing outside that is in what it runs from.
fn watched(patterns: &[String], root: Option<&str>) -> Vec<String> {
    match root {
        Some(root) if patterns.is_empty() => vec![format!("/{root}/")],
        _ => patterns.to_vec(),
    }
}

/// Clone the service's repository into `dst`. Returns the commit it is at.
async fn clone_repo(
    st: &AppState,
    svc: &Service,
    dst: &Path,
    log: &Path,
) -> Result<Option<String>, String> {
    let url = svc
        .repo
        .as_deref()
        .ok_or("this service has no repository")?;
    let mut c = tokio::process::Command::new("git");
    c.args(["clone", "--depth", "1"]);
    if let Some(branch) = &svc.branch {
        c.args(["--branch", branch]);
    }
    c.arg("--").arg(url).arg(dst);
    c.env("GIT_TERMINAL_PROMPT", "0");
    st.runtime
        .run_logged(c, log, "git clone", Duration::from_secs(600))
        .await?;
    let at = match dst.to_str() {
        Some(dir) => git_says(&["-C", dir, "rev-parse", "HEAD"]).await,
        None => None,
    };
    let _ = std::fs::remove_dir_all(dst.join(".git"));
    Ok(at.as_deref().and_then(commit_id))
}

/// The environment a deployment runs with: variables freeway provides, then the
/// service's own, with `${{service.KEY}}`, `${{shared.KEY}}` and `${{KEY}}` resolved.
pub fn resolve_env(
    st: &AppState,
    svc: &Service,
    proj: &Project,
    env: &Environment,
    port: u16,
) -> Result<Vec<(String, String)>, String> {
    let siblings = st.db.services(&proj.id).unwrap_or_default();
    let shared = st
        .db
        .shared_variables(&env.id)
        .map_err(|e| format!("the shared variables could not be read: {e}"))?;
    let lookup = |service: &str, key: &str| -> Option<String> {
        let Some(other) = siblings.iter().find(|s| s.name == service) else {
            return shared.get(key).filter(|_| service == SHARED).cloned();
        };
        match key {
            // Railway's names too, so that a value brought from there works.
            "FREEWAY_PRIVATE_DOMAIN" | "RAILWAY_PRIVATE_DOMAIN" => Some(other.name.clone()),
            "FREEWAY_PUBLIC_DOMAIN" | "RAILWAY_PUBLIC_DOMAIN" => {
                Some(st.default_host(other, proj, env))
            }
            "PORT" if other.id == svc.id => Some(port.to_string()),
            _ => st.db.variables(&other.id, &env.id).ok()?.get(key).cloned(),
        }
    };
    let mut out = BTreeMap::new();
    out.insert("FREEWAY_PROJECT_NAME".to_string(), proj.name.clone());
    out.insert("FREEWAY_SERVICE_NAME".to_string(), svc.name.clone());
    out.insert("FREEWAY_ENVIRONMENT_NAME".to_string(), env.name.clone());
    out.insert(
        "FREEWAY_PUBLIC_DOMAIN".to_string(),
        st.default_host(svc, proj, env),
    );
    out.insert("FREEWAY_PRIVATE_DOMAIN".to_string(), svc.name.clone());
    // A value that cannot be read (wrong key file, altered data) stops the
    // deployment. Starting the app without its variables would be worse.
    let own = st
        .db
        .variables(&svc.id, &env.id)
        .map_err(|e| format!("this service's variables could not be read: {e}"))?;
    for (k, v) in own {
        out.insert(k, vars::interpolate(&v, &svc.name, &lookup));
    }
    // Last, so the app always listens where freeway will look for it.
    out.insert("PORT".to_string(), port.to_string());
    Ok(out.into_iter().collect())
}

/// Where the ports of apps come from. Below what any system gives to a
/// program that asks for just any port (from 32768 on Linux, from 49152 on
/// Windows and macOS). One of those could be given away again between here
/// and the app listening on it, and whoever got it would then be taken
/// for the app and get its visitors.
const APP_PORTS: std::ops::Range<u16> = 23000..25000;

/// Another Freeway server on this machine picks from the same ports. The one
/// that picks a port also takes the port this much further on, and keeps it
/// while the app starts: the system lets only one of them have it, and gives
/// it back by itself if that server dies.
const GUARD: u16 = 2000;

/// How long: a little more than an app is given to start.
const GUARDED: Duration = Duration::from_secs(200);

/// Take a port for an app, unless another server has. It is only taken, not
/// listened on, so nobody can connect to it.
fn guard(port: u16) -> Option<tokio::net::TcpSocket> {
    let socket = tokio::net::TcpSocket::new_v4().ok()?;
    let at = std::net::SocketAddr::from(([127, 0, 0, 1], port + GUARD));
    socket.bind(at).ok().map(|()| socket)
}

fn free_port() -> Result<u16, String> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    // From a different place in every server, and one further each time, so
    // that two apps started together do not get the same one.
    static NEXT: std::sync::LazyLock<AtomicUsize> = std::sync::LazyLock::new(|| {
        AtomicUsize::new(uuid::Uuid::new_v4().as_u128() as usize % APP_PORTS.len())
    });
    static GUARDS: std::sync::Mutex<Vec<(Instant, tokio::net::TcpSocket)>> =
        std::sync::Mutex::new(Vec::new());
    let mut guards = GUARDS.lock().unwrap_or_else(|e| e.into_inner());
    guards.retain(|(since, _)| since.elapsed() < GUARDED);
    for _ in APP_PORTS {
        let step = NEXT.fetch_add(1, Ordering::Relaxed) % APP_PORTS.len();
        let port = APP_PORTS.start + step as u16;
        // Guarded before it is looked at: what another server guards is not
        // listened on yet, and looks free.
        let Some(guard) = guard(port) else { continue };
        if is_free(port) {
            guards.push((Instant::now(), guard));
            return Ok(port);
        }
    }
    // All taken: any port is better than none.
    std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|l| l.local_addr())
        .map(|a| a.port())
        .map_err(|e| format!("no free port: {e}"))
}

fn is_free(port: u16) -> bool {
    let at = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    // Outside Linux a port can be bound here while a program that listens on
    // every address has it, so it is also asked whether anyone answers.
    std::net::TcpListener::bind(at).is_ok()
        && std::net::TcpStream::connect_timeout(&at, Duration::from_millis(20)).is_err()
}

/// Start a deployment from its artifact. Returns the local port it listens on.
/// Everything needed to start a service's build: its variables, volume,
/// network and limits.
fn plan_launch(
    st: &AppState,
    dep: &Deployment,
    svc: &Service,
    proj: &Project,
    env: &Environment,
    artifact: &str,
) -> Result<Launch, String> {
    let host_port = free_port()?;
    let derived = st.derived(artifact);
    let restart = restart_of(st, svc, artifact);
    // For an image from a registry it was noted when this was deployed.
    let internal_port = svc
        .port
        .or(derived.port)
        .or_else(|| st.derived(&dep.id).port)
        .unwrap_or(8080);
    // The service's own start command wins over the app's file.
    let start_command = svc.start_command.clone().or(derived.start_command);
    let docker = st.runtime.is_docker();
    let mut envs = resolve_env(
        st,
        svc,
        proj,
        env,
        if docker { internal_port } else { host_port },
    )?;

    let (artifact, start, static_site, volume) = if docker {
        let volume = svc
            .volume_path
            .clone()
            .map(|mount| Ok::<_, String>((st.volume_of(&svc.id, env)?, mount)))
            .transpose()?;
        (artifact.to_string(), start_command, false, volume)
    } else {
        let dir = st.build_dir(artifact);
        if !dir.is_dir() {
            return Err(
                "the build this deployment ran from is no longer stored; deploy again".into(),
            );
        }
        let plan = detect::detect(&dir, start_command.as_deref(), None)?;
        if svc.volume_path.is_some() {
            let vol = st.runtime.volume_folder(&st.volume_of(&svc.id, env)?);
            std::fs::create_dir_all(&vol).map_err(es)?;
            envs.push((
                "FREEWAY_VOLUME_DIR".into(),
                vol.to_string_lossy().into_owned(),
            ));
        }
        let static_site = plan.kind == "static" && plan.start.is_none();
        (
            dir.to_string_lossy().into_owned(),
            plan.start,
            static_site,
            None,
        )
    };

    Ok(Launch {
        dep_id: dep.id.clone(),
        artifact,
        start,
        static_site,
        env: envs,
        host_port,
        internal_port,
        network: super::runtime::network_name(&proj.id, &env.name),
        alias: svc.name.clone(),
        volume,
        memory_mb: svc.memory_mb,
        cpu_milli: svc.cpu_milli,
        log: st.log_path(&dep.id),
        inside: None,
        restart,
    })
}

/// Whether a deployment's app is started again when it ends: the service's
/// own setting, or what the app's file says.
fn restart_of(st: &AppState, svc: &Service, artifact: &str) -> Restart {
    if svc.replicas.is_some() {
        return Restart::Always;
    }
    let said = svc.restart.clone().or_else(|| st.derived(artifact).restart);
    Restart::named(said.as_deref())
}

/// The code a deployment's app ended with, if it is not to be started again.
async fn ended(st: &AppState, dep_id: &str) -> Option<i32> {
    let dep = st.db.deployment(dep_id).ok()??;
    let svc = st.db.service(&dep.service_id).ok()??;
    let restart = restart_of(st, &svc, dep.artifact.as_deref()?);
    st.runtime.ended(dep_id, restart).await
}

/// See to an app that ended and is not to be started again. False if it is.
pub async fn is_over(st: &Arc<AppState>, dep_id: &str) -> bool {
    let Some(code) = ended(st, dep_id).await else {
        return false;
    };
    finish(st, dep_id, code).await;
    true
}

/// Take a deployment out of service whose app has ended for good.
async fn finish(st: &AppState, dep_id: &str, code: i32) {
    if !matches!(st.db.deployment(dep_id), Ok(Some(d)) if d.status == "active") {
        return;
    }
    let log = st.log_path(dep_id);
    let _ = if code == 0 {
        logline(&log, "==> The app has finished. It is not started again.");
        st.db.set_status(dep_id, "finished", None)
    } else {
        let why = format!("the app ended with code {code}, and is not to be started again");
        logline(&log, &format!("==> Taken out of service: {why}."));
        st.db.set_status(dep_id, "crashed", Some(&why))
    };
    st.rebuild_routes();
    stop_copies(st, dep_id).await;
}

async fn launch(
    st: &AppState,
    dep: &Deployment,
    svc: &Service,
    proj: &Project,
    env: &Environment,
    artifact: &str,
) -> Result<u16, String> {
    let plan = plan_launch(st, dep, svc, proj, env, artifact)?;
    let host_port = plan.host_port;
    st.runtime.launch(plan).await?;
    Ok(host_port)
}

/// The name the runtime knows a deployment's nth copy by. The first copy is
/// the deployment itself.
pub(crate) fn copy_id(dep_id: &str, n: u32) -> String {
    format!("{dep_id}-r{n}")
}

/// The deployment and number a copy's name stands for, if it is one.
fn copy_of(id: &str) -> Option<(&str, u32)> {
    let (dep_id, n) = id.rsplit_once("-r")?;
    Some((dep_id, n.parse().ok()?))
}

/// A deployment and its extra copies, as the runtime knows them.
/// True once a deployment's first copy has been taken out of service and
/// one of the others answers on the deployment's own port in its place.
fn first_is_out(dep: &Deployment, copies: &[(u32, u16)]) -> bool {
    copies.iter().any(|(_, port)| Some(*port) == dep.host_port)
}

pub fn copy_ids(st: &AppState, dep_id: &str) -> Vec<String> {
    let extra = st.db.copies(dep_id).unwrap_or_default();
    std::iter::once(dep_id.to_string())
        .chain(extra.into_iter().map(|(n, _)| copy_id(dep_id, n)))
        .collect()
}

/// What a deployment is using now: its copies together, against their
/// limits together. `None` where the runtime cannot tell.
pub async fn usage_of(st: &AppState, dep_id: &str) -> Option<crate::model::Usage> {
    // All at once: each is watched for a second. Any copy may be gone, the
    // first included; the rest still count.
    let ids = copy_ids(st, dep_id);
    let each = futures_util::future::join_all(ids.iter().map(|id| st.runtime.usage(id))).await;
    let each = each.into_iter().flatten().collect();
    let service = st.db.deployment(dep_id).ok()??.service_id;
    let limited = st.db.service(&service).ok()??.memory_mb.is_some();
    add_up(each, limited && st.runtime.limits_apply())
}

/// The use of several copies together. Each has a memory limit of its own if
/// `limited`; else all of them share the machine's memory, which counts once.
fn add_up(each: Vec<crate::model::Usage>, limited: bool) -> Option<crate::model::Usage> {
    let both = |a: Option<u64>, b: Option<u64>| a.zip(b).map(|(a, b)| a + b);
    each.into_iter().reduce(|a, b| crate::model::Usage {
        cpu_percent: a.cpu_percent + b.cpu_percent,
        memory_bytes: a.memory_bytes + b.memory_bytes,
        memory_limit_bytes: if limited {
            a.memory_limit_bytes + b.memory_limit_bytes
        } else {
            a.memory_limit_bytes.max(b.memory_limit_bytes)
        },
        network_in_bytes: both(a.network_in_bytes, b.network_in_bytes),
        network_out_bytes: both(a.network_out_bytes, b.network_out_bytes),
        disk_read_bytes: both(a.disk_read_bytes, b.disk_read_bytes),
        disk_write_bytes: both(a.disk_write_bytes, b.disk_write_bytes),
    })
}

/// Stop a deployment's app, every copy of it.
pub async fn stop_copies(st: &AppState, dep_id: &str) {
    for id in copy_ids(st, dep_id) {
        st.runtime.stop(&id).await;
    }
}

/// The same for a service that is being deleted: its data goes with it.
pub(super) async fn discard_copies(st: &AppState, dep_id: &str) {
    for id in copy_ids(st, dep_id) {
        st.runtime.discard(&id).await;
    }
}

/// True if what was written to a log from `from` on says the app could not
/// listen because its address was in use.
fn port_was_taken(log: &Path, from: u64) -> bool {
    use std::io::{Read, Seek, SeekFrom};
    let mut said = String::new();
    let read = std::fs::File::open(log).and_then(|mut f| {
        f.seek(SeekFrom::Start(from))?;
        f.take(256 * 1024).read_to_string(&mut said)
    });
    read.is_ok() && says_address_in_use(&said)
}

fn says_address_in_use(said: &str) -> bool {
    let said = said.to_ascii_lowercase();
    [
        "address already in use",
        "eaddrinuse",
        "address in use",
        "os error 98",
        "os error 48",
        "os error 10048",
        "only one usage of each socket address",
    ]
    .iter()
    .any(|sign| said.contains(sign))
}

/// How long a command run on its own may take.
pub const RUN_LIMIT: Duration = Duration::from_secs(900);

/// Run one command in the service's live build, with its variables and
/// volume. Returns what it printed, and whether it succeeded.
pub fn plan_run(
    st: &AppState,
    svc: &Service,
    env: &Environment,
) -> Result<crate::server::runtime::Launch, String> {
    let proj = st
        .db
        .project(&svc.project_id)
        .map_err(es)?
        .ok_or("the project is gone")?;
    let recent = st.db.deployments(&svc.id, &env.id, 20).map_err(es)?;
    let live = recent
        .iter()
        // A one-off container needs the build, not the running app.
        .find(|d| d.status == "active" || d.status == "asleep")
        .ok_or("the service is not running; deploy it first")?;
    let artifact = live
        .artifact
        .clone()
        .ok_or("the live deployment has no build")?;
    // What it writes now could be missing from the backup, or be replaced.
    let kept = st.db.backups(&svc.id, &env.id).map_err(es)?;
    if kept.iter().any(crate::model::Backup::is_busy) {
        return Err(
            "the service's volume is being backed up or restored; try again when that is done"
                .into(),
        );
    }
    let mut plan = plan_launch(st, live, svc, &proj, env, &artifact)?;
    let id = crate::server::db::new_id();
    plan.dep_id = id.clone();
    plan.log = st.cfg.data_dir.join("logs").join(format!("run-{id}.log"));
    Ok(plan)
}

/// Opens the client that comes with a database's image, signed in as the
/// image's variables say. No password goes on a command line, which other
/// users of the machine can read.
pub const DATABASE_CLIENT: &str = r#"has() { command -v "$1" >/dev/null 2>&1; }
if has psql; then
  export PGPASSWORD="$POSTGRES_PASSWORD"
  exec psql -U "${POSTGRES_USER:-postgres}" -d "${POSTGRES_DB:-${POSTGRES_USER:-postgres}}"
elif has mariadb || has mysql; then
  user="${MYSQL_USER:-$MARIADB_USER}" password="${MYSQL_PASSWORD:-$MARIADB_PASSWORD}"
  [ -n "$user" ] || { user=root password="${MYSQL_ROOT_PASSWORD:-$MARIADB_ROOT_PASSWORD}"; }
  export MYSQL_PWD="$password"
  has mariadb && client=mariadb || client=mysql
  exec "$client" -u "$user" ${MYSQL_DATABASE:-$MARIADB_DATABASE}
elif has mongosh; then
  [ -n "$MONGO_INITDB_ROOT_USERNAME" ] || exec mongosh
  exec mongosh --nodb --shell --eval 'db = connect("mongodb://" + encodeURIComponent(process.env.MONGO_INITDB_ROOT_USERNAME) + ":" + encodeURIComponent(process.env.MONGO_INITDB_ROOT_PASSWORD) + "@127.0.0.1:27017/" + (process.env.MONGO_INITDB_DATABASE || "test") + "?authSource=admin"); 0'
elif has redis-cli || has valkey-cli; then
  [ -z "$REDIS_PASSWORD" ] || export REDISCLI_AUTH="$REDIS_PASSWORD"
  has redis-cli && exec redis-cli
  exec valkey-cli
fi
echo "this service's container has no database client that freeway knows (psql, mysql, mariadb, mongosh, redis-cli, valkey-cli)" >&2
exit 1"#;

/// As `plan_run`, for a command inside the container that is serving the
/// service now. Only with a container engine, and only while it is up.
pub async fn plan_inside(
    st: &AppState,
    svc: &Service,
    env: &Environment,
) -> Result<crate::server::runtime::Launch, String> {
    if !st.runtime.is_docker() {
        return Err(
            "this server runs apps as processes: there is no container to open a shell in".into(),
        );
    }
    let mut plan = plan_run(st, svc, env)?;
    let recent = st.db.deployments(&svc.id, &env.id, 20).map_err(es)?;
    let live = recent
        .iter()
        .find(|d| d.status == "active")
        .ok_or("the service is asleep; a request to it wakes it")?;
    // The first copy that is up: a first one taken out of service is passed over.
    for id in copy_ids(st, &live.id) {
        if st.runtime.is_running(&id).await {
            plan.inside = Some(id);
            return Ok(plan);
        }
    }
    Err("no container of the service is running".into())
}

/// Run one command in a service's live build and return whether it
/// succeeded and what it printed.
pub async fn run_command(
    st: &AppState,
    svc: &Service,
    env: &Environment,
    command: &str,
) -> Result<(bool, String), String> {
    let plan = plan_run(st, svc, env)?;
    let log = plan.log.clone();
    let ran = st.runtime.run_once(plan, command, RUN_LIMIT).await;
    let output = std::fs::read_to_string(&log).unwrap_or_default();
    let _ = std::fs::remove_file(&log);
    Ok(match ran {
        Ok(()) => (true, output),
        Err(why) => (false, format!("{output}{why}\n")),
    })
}

/// What a file has gained from byte `at` on, as text, and how many bytes
/// that was. A character cut in half at the end is left for the next call,
/// unless `last` says there will be none.
pub fn grown(path: &Path, at: u64, last: bool) -> (String, u64) {
    use std::io::{Read, Seek, SeekFrom};
    let mut bytes = Vec::new();
    let read = std::fs::File::open(path).and_then(|mut f| {
        f.seek(SeekFrom::Start(at))?;
        f.take(64 * 1024).read_to_end(&mut bytes)
    });
    if read.is_err() || bytes.is_empty() {
        return (String::new(), 0);
    }
    let whole = match std::str::from_utf8(&bytes) {
        Ok(_) => bytes.len(),
        // Cut mid-character at the end: wait for the rest.
        Err(e) if e.error_len().is_none() && !last && e.valid_up_to() > 0 => e.valid_up_to(),
        Err(e) if e.error_len().is_none() && !last => return (String::new(), 0),
        // Not text at all: passed on as well as it can be.
        Err(_) => bytes.len(),
    };
    (
        String::from_utf8_lossy(&bytes[..whole]).into_owned(),
        whole as u64,
    )
}

/// Run one command in a service's live build, handing back its output as
/// it is printed: lines of JSON, `{"out": "..."}` for output and one
/// closing `{"ok": true|false, "error": ...}`.
pub fn run_streaming(
    st: Arc<AppState>,
    plan: crate::server::runtime::Launch,
    command: String,
    limit: Duration,
    shell: Option<(String, crate::server::runtime::Typed)>,
) -> impl futures_util::Stream<Item = Result<axum::body::Bytes, std::io::Error>> {
    struct Follow {
        log: PathBuf,
        at: u64,
        ran: tokio::sync::oneshot::Receiver<Result<(), String>>,
        result: Option<Result<(), String>>,
        closed: bool,
        /// Dropped with the stream: that is how the command learns that
        /// nobody is reading any more.
        _reading: tokio::sync::oneshot::Sender<()>,
    }
    impl Drop for Follow {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.log);
        }
    }
    let line = |v: serde_json::Value| Ok(axum::body::Bytes::from(format!("{v}\n")));
    let log = plan.log.clone();
    let (done, ran) = tokio::sync::oneshot::channel();
    let left = log.clone();
    let (reading, gone) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        // A reader that went away (the CLI was interrupted) stops the command.
        let stop = async move {
            let _ = gone.await;
        };
        let (session, input) = shell.unzip();
        let result = st
            .runtime
            .run_once_fed(plan, &command, limit, stop, input)
            .await;
        if let Some(session) = session {
            st.shells.lock().unwrap().remove(&session);
        }
        // Nobody listening any more: the output has no reader, so it goes.
        if done.send(result).is_err() {
            let _ = std::fs::remove_file(&left);
        }
    });
    let follow = Follow {
        log,
        at: 0,
        ran,
        result: None,
        closed: false,
        _reading: reading,
    };
    futures_util::stream::unfold(follow, move |mut f| async move {
        if f.closed {
            return None;
        }
        loop {
            if f.result.is_none() {
                use tokio::sync::oneshot::error::TryRecvError;
                match f.ran.try_recv() {
                    Ok(result) => f.result = Some(result),
                    Err(TryRecvError::Closed) => {
                        f.result = Some(Err("the command was cut short".into()))
                    }
                    Err(TryRecvError::Empty) => {}
                }
            }
            let ended = f.result.is_some();
            let (text, took) = grown(&f.log, f.at, ended);
            if took > 0 {
                f.at += took;
                return Some((line(serde_json::json!({ "out": text })), f));
            }
            if ended {
                f.closed = true;
                let result = f.result.take().unwrap_or(Ok(()));
                let end = serde_json::json!({ "ok": result.is_ok(), "error": result.err() });
                return Some((line(end), f));
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    })
}

/// How long a shell may stay open.
pub const SHELL_LIMIT: Duration = Duration::from_secs(3600);
/// How many shells may be open at once on one server.
pub const SHELLS_AT_ONCE: usize = 16;

/// Open a shell in a service's live build: a new container (or process) of
/// it with the service's variables, volume and network, not the running
/// one. The first line sent is `{"session": "..."}`, the name under which
/// `type_into` reaches it; then output and a closing line as for
/// `run_streaming`. The shell ends when it exits, when its input is ended,
/// when nobody reads its output any more, or after `SHELL_LIMIT`.
pub fn open_shell(
    st: Arc<AppState>,
    plan: crate::server::runtime::Launch,
    program: Option<&str>,
) -> Result<impl futures_util::Stream<Item = Result<axum::body::Bytes, std::io::Error>>, String> {
    use futures_util::StreamExt;
    let session = uuid::Uuid::new_v4().simple().to_string();
    let (typed, input) = tokio::sync::mpsc::channel(64);
    take_shell(&st, &session, typed)?;
    let first = serde_json::json!({ "session": session });
    let first =
        futures_util::stream::once(
            async move { Ok(axum::body::Bytes::from(format!("{first}\n"))) },
        );
    let command = program.unwrap_or(st.runtime.shell_command()).to_string();
    Ok(first.chain(run_streaming(
        st,
        plan,
        command,
        SHELL_LIMIT,
        Some((session, input)),
    )))
}

/// Open a shell in a terminal: as `open_shell`, with `"terminal": true` in
/// the first line, and every byte passed on as it comes. `None` if the
/// engine cannot open one.
pub async fn open_terminal(
    st: &Arc<AppState>,
    plan: &crate::server::runtime::Launch,
    program: Option<&str>,
    size: super::engine::Size,
) -> Result<
    Option<impl futures_util::Stream<Item = Result<axum::body::Bytes, std::io::Error>>>,
    String,
> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let session = uuid::Uuid::new_v4().simple().to_string();
    let (typed, mut input) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
    let (sizes, mut resized) = tokio::sync::watch::channel(size);
    take_shell(st, &session, typed)?;
    let opened = st.runtime.open_terminal(plan, program, size).await;
    let mut terminal = match opened {
        Ok(terminal) => terminal,
        Err(why) => {
            st.shells.lock().unwrap().remove(&session);
            st.runtime.close_terminal(plan).await;
            crate::note!("no terminal for a shell: {why}");
            return Ok(None);
        }
    };
    st.sizes.lock().unwrap().insert(session.clone(), sizes);
    let (lines, mut shown) = tokio::sync::mpsc::channel(64);
    let say = |v: serde_json::Value| Ok(axum::body::Bytes::from(format!("{v}\n")));
    let _ = lines
        .send(say(
            serde_json::json!({ "session": session, "terminal": true }),
        ))
        .await;
    let (st, plan) = (st.clone(), plan.clone());
    tokio::spawn(async move {
        let until = tokio::time::sleep(SHELL_LIMIT);
        tokio::pin!(until);
        // The start of a character whose rest has not come yet.
        let mut held: Vec<u8> = Vec::new();
        let mut buf = vec![0u8; 16 * 1024];
        let why = loop {
            tokio::select! {
                read = terminal.stream.read(&mut buf) => {
                    let Ok(n @ 1..) = read else { break None };
                    held.extend_from_slice(&buf[..n]);
                    let text = whole_characters(&mut held);
                    if !text.is_empty() && lines.send(say(serde_json::json!({ "out": text }))).await.is_err() {
                        break None;
                    }
                }
                typed = input.recv() => {
                    // Its input was ended, and with it the shell.
                    let Some(typed) = typed else { break None };
                    if terminal.stream.write_all(&typed).await.is_err() || terminal.stream.flush().await.is_err() {
                        break None;
                    }
                }
                Ok(()) = resized.changed() => {
                    let size = *resized.borrow_and_update();
                    terminal.resizer.set(size).await;
                }
                // Nobody looks at it any more.
                _ = lines.closed() => break None,
                _ = &mut until => break Some("it was open for an hour"),
            }
        };
        st.shells.lock().unwrap().remove(&session);
        st.sizes.lock().unwrap().remove(&session);
        drop(terminal);
        st.runtime.close_terminal(&plan).await;
        let _ = lines
            .send(say(
                serde_json::json!({ "ok": why.is_none(), "error": why }),
            ))
            .await;
    });
    Ok(Some(futures_util::stream::poll_fn(move |cx| {
        shown.poll_recv(cx)
    })))
}

/// Take the text out of `held`, but for the start of a character at its end.
pub fn whole_characters(held: &mut Vec<u8>) -> String {
    let whole = match std::str::from_utf8(held) {
        Ok(_) => held.len(),
        Err(e) if e.error_len().is_none() => e.valid_up_to(),
        // Not text: shown as it can be, and not waited for.
        Err(_) => held.len(),
    };
    let text = String::from_utf8_lossy(&held[..whole]).into_owned();
    held.drain(..whole);
    text
}

/// Note an open shell, unless there are too many.
fn take_shell(
    st: &AppState,
    session: &str,
    typed: tokio::sync::mpsc::Sender<Vec<u8>>,
) -> Result<(), String> {
    let mut shells = st.shells.lock().unwrap();
    if shells.len() >= SHELLS_AT_ONCE {
        return Err(format!(
            "{SHELLS_AT_ONCE} shells are open already; close one first"
        ));
    }
    shells.insert(session.to_string(), typed);
    Ok(())
}

/// Type `text` into an open shell, and with `end` close its input, which
/// ends it once it has read everything.
pub async fn type_into(
    st: &AppState,
    session: &str,
    text: Option<String>,
    end: bool,
) -> Result<(), String> {
    let gone = || "this shell has ended".to_string();
    let typed = st.shells.lock().unwrap().get(session).cloned();
    let typed = typed.ok_or_else(gone)?;
    if let Some(text) = text {
        typed.send(text.into_bytes()).await.map_err(|_| gone())?;
    }
    if end {
        st.shells.lock().unwrap().remove(session);
    }
    Ok(())
}

/// True if a connection to the port is accepted and then kept: not closed
/// within a quarter of a second. Something that greets first (a mail or
/// database server) counts as well.
async fn tcp_held(port: u16) -> bool {
    use tokio::io::AsyncReadExt;
    let connect = tokio::net::TcpStream::connect(("127.0.0.1", port));
    let Ok(Ok(mut stream)) = tokio::time::timeout(Duration::from_secs(2), connect).await else {
        return false;
    };
    let mut first = [0u8; 1];
    match tokio::time::timeout(Duration::from_millis(250), stream.read(&mut first)).await {
        // Nothing said and nothing closed: somebody is waiting for us.
        Err(_) => true,
        Ok(Ok(n)) => n > 0,
        Ok(Err(_)) => false,
    }
}

async fn tcp_open(port: u16) -> bool {
    matches!(
        tokio::time::timeout(
            Duration::from_secs(2),
            tokio::net::TcpStream::connect(("127.0.0.1", port))
        )
        .await,
        Ok(Ok(_))
    )
}

/// How long a worker has to stay up before it counts as started.
const WORKER_SETTLES: Duration = Duration::from_secs(5);

/// How it is told that an app has started.
#[derive(Clone)]
pub enum Ready {
    /// It answers a request for this path.
    Answers(String),
    /// It takes connections on its port.
    Listens,
    /// It is still up after a while: a worker has nothing to ask.
    StaysUp,
}

impl Ready {
    /// `path` is the health check's, if there is one.
    pub fn of(svc: &Service, path: Option<String>) -> Self {
        match path {
            _ if svc.is_worker() => Ready::StaysUp,
            Some(path) => Ready::Answers(path),
            None => Ready::Listens,
        }
    }
}

/// Wait until a worker has been up for a while without stopping once.
async fn stays_up(st: &AppState, dep_id: &str) -> Result<(), String> {
    let first = st.runtime.current_run(dep_id).await;
    let until = Instant::now() + WORKER_SETTLES;
    loop {
        let now = st.runtime.current_run(dep_id).await;
        if !first
            .as_deref()
            .is_some_and(|run| same_run(run, now.as_deref()))
        {
            // One that has done its work already is no failure.
            if ended(st, dep_id).await == Some(0) {
                return Ok(());
            }
            return Err(format!(
                "the worker exited within {} seconds of starting; see its logs",
                WORKER_SETTLES.as_secs()
            ));
        }
        if Instant::now() >= until {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// Wait until the new deployment answers.
///
/// With a health check path, it must return a status below 400. Without one, a
/// process must accept a TCP connection. A container's published port accepts
/// connections before the app inside is listening, so a container must answer
/// an HTTP request, or (for services that do not speak HTTP, such as a
/// database) stay up for 15 seconds.
pub async fn wait_healthy(
    st: &AppState,
    dep_id: &str,
    port: u16,
    ready: &Ready,
    limit: Duration,
) -> Result<(), String> {
    let path = match ready {
        Ready::StaysUp => return stays_up(st, dep_id).await,
        Ready::Answers(path) => Some(path.as_str()),
        Ready::Listens => None,
    };
    let started = Instant::now();
    let mut pause = Duration::from_millis(10);
    loop {
        let Some(run) = st.runtime.current_run(dep_id).await else {
            return Err("the app exited while starting; see its logs".into());
        };
        let http = |p: &str| {
            st.http
                .get(format!("http://127.0.0.1:{port}{p}"))
                .timeout(Duration::from_secs(3))
                .send()
        };
        let healthy = match path {
            Some(p) => matches!(http(p).await, Ok(r) if r.status().as_u16() < 400),
            None if !st.runtime.is_docker() => tcp_open(port).await,
            // A container's published port accepts connections before the
            // app listens, and drops them at once. No request is sent: a
            // database or a cache is not a web server, and takes one for
            // an attack. The engine can also hold a connection to a container
            // that has just died, so it must be the same run of it that is
            // still up afterwards.
            None => {
                tcp_held(port).await
                    && same_run(&run, st.runtime.current_run(dep_id).await.as_deref())
            }
        };
        if healthy {
            return Ok(());
        }
        if started.elapsed() > limit {
            return Err(match path {
                Some(p) => format!("the health check on {p} did not pass within {} seconds", limit.as_secs()),
                None => format!(
                    "the app did not start listening on its port (the PORT variable) within {} seconds. If it takes no requests, say so: freeway set --worker on",
                    limit.as_secs()
                ),
            });
        }
        // Most apps answer within a few milliseconds of starting, so check
        // often at first and ease off for slow starters.
        tokio::time::sleep(pause).await;
        pause = (pause * 3 / 2).min(Duration::from_millis(250));
    }
}

/// A deployment whose service was deleted while it was in progress must not
/// start, or stay running if it already has.
/// How long to wait before each further try of a build that failed because
/// the network did. Layers already built are kept, so a retry is cheap.
const BUILD_RETRY_WAITS: [Duration; 2] = [Duration::from_secs(5), Duration::from_secs(20)];

/// True if the output of a failed build says the network failed, not the app.
fn network_failure(output: &str) -> bool {
    const SIGNS: [&str; 14] = [
        "sslerror",
        "record layer failure",
        "tls handshake timeout",
        "temporary failure in name resolution",
        "could not resolve host",
        "connection reset",
        "connection timed out",
        "network is unreachable",
        "i/o timeout",
        "readtimeouterror",
        "econnreset",
        "etimedout",
        "unexpected eof",
        "toomanyrequests",
    ];
    let output = output.to_ascii_lowercase();
    SIGNS.iter().any(|sign| output.contains(sign))
}

/// Run a build step, and run it again if it failed on a network error, once
/// per wait given. Any other failure is returned at once.
async fn with_network_retries<F, Fut>(
    log: &Path,
    waits: &[Duration],
    mut attempt: F,
) -> Result<(), String>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<(), String>>,
{
    let mut waits = waits.iter();
    loop {
        let before = std::fs::metadata(log).map(|m| m.len()).unwrap_or(0);
        let failed = match attempt().await {
            Ok(()) => return Ok(()),
            Err(e) => e,
        };
        // Only what this try printed, and only its end, is looked at.
        let bytes = std::fs::read(log).unwrap_or_default();
        let from = (before as usize).max(bytes.len().saturating_sub(16 * 1024));
        let printed = String::from_utf8_lossy(bytes.get(from..).unwrap_or_default()).into_owned();
        let (true, Some(wait)) = (network_failure(&printed), waits.next()) else {
            return Err(failed);
        };
        logline(
            log,
            &format!(
                "==> The build failed on a network error; trying again in {} s",
                wait.as_secs()
            ),
        );
        tokio::time::sleep(*wait).await;
    }
}

fn still_wanted(st: &AppState, dep_id: &str) -> Result<(), String> {
    match st.db.deployment(dep_id) {
        Ok(None) => Err("the service was deleted during this deployment".into()),
        Ok(Some(_)) => Ok(()),
        // Not an answer: a version that works is not stopped for it.
        Err(e) => {
            crate::warn!("could not check that a deployment's service is still there: {e}");
            Ok(())
        }
    }
}

/// Stop deployments of a service that are still on their way to going live,
/// and replaced ones on their way out.
pub async fn stop_in_flight(st: &AppState, service_id: &str) {
    stop_retiring(st, service_id, None).await;
    let in_flight = st
        .db
        .deployments_with_status(&["queued", "building", "deploying"])
        .unwrap_or_default();
    for dep in in_flight.iter().filter(|d| d.service_id == service_id) {
        discard_copies(st, &dep.id).await;
    }
}

/// The same, for one environment only.
pub async fn stop_in_flight_in(st: &AppState, service_id: &str, env_id: &str) {
    stop_retiring(st, service_id, Some(env_id)).await;
    let in_flight = st
        .db
        .deployments_with_status(&["queued", "building", "deploying"])
        .unwrap_or_default();
    for dep in in_flight
        .iter()
        .filter(|d| d.service_id == service_id && d.environment_id == env_id)
    {
        discard_copies(st, &dep.id).await;
    }
}

/// Delete stored builds of a service that no live deployment runs from.
/// Replaced builds kept per service, so a deployment can be rolled back.
pub const BUILDS_KEPT: usize = 3;

/// Bring the engine's build cache back under its limit, if one was set. A
/// deployment does not wait for it, and does not fail when it does.
pub fn trim_build_cache(st: &Arc<AppState>) {
    let limit = st.cfg.build_cache_gb;
    if limit == 0 || !st.runtime.is_docker() {
        return;
    }
    let st = st.clone();
    tokio::spawn(async move {
        match st.runtime.trim_build_cache(limit).await {
            Ok(None) => {}
            Ok(Some(freed)) => {
                crate::note!("Removed {freed} of the build cache to keep it under {limit} GB")
            }
            Err(e) => crate::note!("The build cache could not be kept under {limit} GB: {e}"),
        }
    });
}

fn prune_builds(st: &Arc<AppState>, service_id: &str) {
    // If the list cannot be read, remove nothing rather than everything.
    let Ok(keep) = st.db.artifacts_to_keep(service_id, BUILDS_KEPT) else {
        return;
    };
    if st.runtime.is_docker() {
        // An image is what a container build leaves behind. Without this
        // every deploy would add one, and images are large.
        let old: Vec<String> = st
            .db
            .deployment_ids(service_id)
            .unwrap_or_default()
            .iter()
            .map(|id| super::runtime::image_tag(service_id, id))
            .filter(|tag| !keep.contains(tag))
            .collect();
        let st = st.clone();
        // Only then is what those images were made of free to go.
        tokio::spawn(async move {
            st.runtime.remove("image", old).await;
            trim_build_cache(&st);
        });
        return;
    }
    let mut stuck = Vec::new();
    for id in st.db.deployment_ids(service_id).unwrap_or_default() {
        let dir = st.build_dir(&id);
        if !keep.contains(&id) && dir.exists() && std::fs::remove_dir_all(&dir).is_err() {
            stuck.push(dir);
        }
    }
    // A process that was just stopped can hold its folder for a moment longer
    // (always on Windows), so a folder that would not go is tried again.
    if !stuck.is_empty() {
        tokio::spawn(async move {
            for _ in 0..20 {
                tokio::time::sleep(Duration::from_millis(500)).await;
                stuck.retain(|dir| dir.exists() && std::fs::remove_dir_all(dir).is_err());
                if stuck.is_empty() {
                    break;
                }
            }
        });
    }
}

async fn pipeline(
    st: &Arc<AppState>,
    dep: &Deployment,
    tarball: Option<PathBuf>,
) -> Result<(), String> {
    let mut svc = st
        .db
        .service(&dep.service_id)
        .map_err(es)?
        .ok_or("the service was deleted")?;
    let proj = st
        .db
        .project(&svc.project_id)
        .map_err(es)?
        .ok_or("the project was deleted")?;
    let env = st
        .db
        .environment_by_id(&dep.environment_id)
        .map_err(es)?
        .ok_or("the environment was deleted")?;
    // A preview of a pull request is built from that request's branch.
    // (A service that only came along with one has no branch of its own.)
    if let Some(branch) = st.db.preview_branch(&svc.id, &env.id).map_err(es)? {
        if !branch.is_empty() {
            svc.branch = Some(branch);
        }
    } else if let Some(branch) = st.db.env_branch(&svc.id, &env.id).map_err(es)? {
        svc.branch = Some(branch);
    }
    let svc = svc;
    let log = st.log_path(&dep.id);
    let docker = st.runtime.is_docker();
    st.db.set_status(&dep.id, "building", None).map_err(es)?;

    let artifact = match dep.source.as_str() {
        "image" => {
            if !docker {
                return Err("services that run a container image need the docker runtime".into());
            }
            svc.image.clone().ok_or("this service has no image")?
        }
        "redeploy" => dep
            .artifact
            .clone()
            .ok_or("there is no earlier build to deploy again")?,
        "upload" | "repo" => {
            let src = st.build_dir(&dep.id);
            if dep.source == "upload" {
                let tarball = tarball.ok_or("the upload is missing")?;
                logline(&log, "==> Unpacking the upload");
                let (t, s) = (tarball.clone(), src.clone());
                let unpacked = tokio::task::spawn_blocking(move || extract(&t, &s))
                    .await
                    .map_err(es)?;
                let _ = std::fs::remove_file(&tarball);
                unpacked?;
            } else {
                let branch = svc.branch.as_ref();
                let branch = branch.map(|b| format!(" (branch {b})")).unwrap_or_default();
                logline(
                    &log,
                    &format!("==> Cloning {}{branch}", svc.repo.as_deref().unwrap_or("")),
                );
                if let Some(commit) = clone_repo(st, &svc, &src, &log).await? {
                    logline(&log, &format!("==> Commit {}", &commit[..12]));
                    // Noted now, not when the deploy succeeds: a commit that
                    // fails to build is not tried again by the repository check.
                    st.db.set_repo_head(&svc.id, &env.id, &commit).map_err(es)?;
                }
                crate::fsutil::remove_symlinks(&src).map_err(es)?;
            }
            if let Some(root) = &svc.root {
                logline(&log, &format!("==> The app is in {root}"));
                keep_only(&src, root)?;
            }
            let (derived, notes) = crate::appconfig::read(&src, svc.dockerfile.as_deref());
            if dep.source == "repo" {
                // Which paths matter, for the repository check, until the
                // next commit is cloned. Kept even if this build fails.
                let watch = watched(&derived.watch_patterns, svc.root.as_deref());
                st.db.set_repo_watch(&svc.id, &env.id, &watch).map_err(es)?;
            }
            let own_dockerfile = svc.dockerfile.as_ref().or(derived.dockerfile.as_ref());
            let own_dockerfile = own_dockerfile.filter(|_| docker);
            if let Some(path) = own_dockerfile.filter(|p| !src.join(p).is_file()) {
                return Err(format!(
                    "the app's source has no file {path} to build it from"
                ));
            }
            let start = svc.start_command.as_deref();
            let build = svc
                .build_command
                .as_deref()
                .or(derived.build_command.as_deref());
            let plan = match own_dockerfile {
                Some(_) => detect::from_dockerfile(start),
                None => detect::detect(&src, start, build)?,
            };
            let user_dockerfile = src.join(own_dockerfile.map_or("Dockerfile", |p| p.as_str()));
            logline(&log, &format!("==> Detected a {} app", plan.kind));
            for note in &notes {
                logline(&log, &format!("==> From the app's files: {note}"));
            }
            if svc.volume_path.is_none() {
                let folders = crate::appconfig::data_folders(&user_dockerfile);
                if let Some(first) = folders.first() {
                    logline(&log, &no_volume_note(&folders.join(", "), first));
                }
            }
            if !derived.is_empty() {
                let text = serde_json::to_string(&derived).map_err(es)?;
                std::fs::write(st.derived_path(&dep.id), text).map_err(es)?;
            }
            if docker {
                let dockerfile = match &plan.dockerfile {
                    Some(text) => {
                        // Kept outside the build context so it is not copied into the image.
                        let path = st
                            .cfg
                            .data_dir
                            .join("builds")
                            .join(format!("{}.Dockerfile", dep.id));
                        std::fs::write(&path, text).map_err(es)?;
                        path
                    }
                    None => user_dockerfile,
                };
                let tag = super::runtime::image_tag(&svc.id, &dep.id);
                logline(&log, "==> Building the image");
                let built = with_network_retries(&log, &BUILD_RETRY_WAITS, || async {
                    still_wanted(st, &dep.id)?;
                    st.runtime.build_image(&src, &dockerfile, &tag, &log).await
                })
                .await;
                let _ = std::fs::remove_dir_all(&src);
                if plan.dockerfile.is_some() {
                    let _ = std::fs::remove_file(&dockerfile);
                }
                built?;
                tag
            } else {
                if plan.needs_docker {
                    return Err(format!(
                        "a {} app needs the docker runtime, or a start command of its own \
                         (`freeway set --start \"...\"`)",
                        plan.kind
                    ));
                }
                let build_env = resolve_env(st, &svc, &proj, &env, 0)?;
                for step in [&plan.install, &plan.build].into_iter().flatten() {
                    logline(&log, &format!("==> {step}"));
                    st.runtime.run_step(step, &src, &build_env, &log).await?;
                }
                dep.id.clone()
            }
        }
        other => return Err(format!("unknown deployment source {other:?}")),
    };
    st.db.set_artifact(&dep.id, &artifact).map_err(es)?;

    st.db.set_status(&dep.id, "deploying", None).map_err(es)?;
    still_wanted(st, &dep.id)?;
    // The app may name a command to run in the new build before it takes
    // over (a database migration). The old version keeps serving meanwhile,
    // and if the command fails this deployment does.
    if let Some(before) = st.derived(&artifact).pre_deploy {
        logline(
            &log,
            &format!("==> Running the pre-deploy command: {before}"),
        );
        let mut once = plan_launch(st, dep, &svc, &proj, &env, &artifact)?;
        once.dep_id = format!("pre-{}", dep.id);
        st.runtime
            .run_once(once, &before, RUN_LIMIT)
            .await
            .map_err(|e| format!("the pre-deploy command failed: {e}"))?;
        still_wanted(st, &dep.id)?;
    }
    if svc.volume_path.is_some() {
        let why = "==> Stopping the running version first: this service has a volume, and two versions must not have the same data open. Requests wait.";
        park(st, &svc, &env, &log, why).await?;
        still_wanted(st, &dep.id)?;
    }
    if docker && svc.port.is_none() && !svc.is_worker() && !super::runtime::built_here(&artifact) {
        note_image_port(st, &dep.id, &artifact, &log).await?;
    }
    logline(&log, "==> Starting");
    // The service's own settings win over what the app's files say.
    let derived = st.derived(&artifact);
    let ready = Ready::of(
        &svc,
        svc.healthcheck_path.clone().or(derived.healthcheck_path),
    );
    let limit = Duration::from_secs(
        derived
            .healthcheck_timeout
            .unwrap_or(st.cfg.health_timeout_secs),
    );
    // Copies start together, a few at a time, so a deployment with several
    // takes about as long as one copy does. None takes requests until all
    // are healthy and the deployment goes live.
    let wanted = svc.replicas.unwrap_or(1);
    let healthy = |id: String, port: u16| {
        let ready = ready.clone();
        async move { wait_healthy(st, &id, port, &ready, limit).await }
    };
    let mut others: Vec<(String, u16)> = Vec::new();
    let mut tries = 0;
    loop {
        let said_before = std::fs::metadata(&log).map_or(0, |m| m.len());
        let port = launch(st, dep, &svc, &proj, &env, &artifact).await?;
        st.db.set_port(&dep.id, port).map_err(es)?;
        if tries == 0 {
            for n in 2..=wanted.min(COPIES_TOGETHER) {
                others.push(start_copy(st, dep, &svc, &proj, &env, &artifact, &log, n).await?);
            }
        }
        // A copy already found healthy answers again at once.
        let (first, rest) = futures_util::future::join(
            healthy(dep.id.clone(), port),
            futures_util::future::join_all(others.iter().cloned().map(|(id, p)| healthy(id, p))),
        )
        .await;
        match first {
            Ok(()) => {
                rest.into_iter().collect::<Result<Vec<()>, String>>()?;
                break;
            }
            // The port was free when it was picked, and another program took
            // it before the app did. That is nobody's fault: once more, on
            // another port.
            Err(_) if tries == 0 && port_was_taken(&log, said_before) => {
                tries += 1;
                st.runtime.stop(&dep.id).await;
                still_wanted(st, &dep.id)?;
                logline(
                    &log,
                    &format!(
                        "==> Port {port} was taken by another program. Starting again on another."
                    ),
                );
            }
            Err(e) => return Err(e),
        }
    }
    still_wanted(st, &dep.id)?;

    let mut n = wanted.min(COPIES_TOGETHER) + 1;
    while n <= wanted {
        let last = (n + COPIES_TOGETHER - 1).min(wanted);
        let mut group = Vec::new();
        for k in n..=last {
            group.push(start_copy(st, dep, &svc, &proj, &env, &artifact, &log, k).await?);
        }
        futures_util::future::join_all(group.into_iter().map(|(id, p)| healthy(id, p)))
            .await
            .into_iter()
            .collect::<Result<Vec<()>, String>>()?;
        still_wanted(st, &dep.id)?;
        n = last + 1;
    }

    // An app built from source was told of this before it was built, if its
    // own Dockerfile says so.
    if svc.volume_path.is_none() {
        let folders = st.runtime.declared_volumes(&artifact).await;
        let told = std::fs::read_to_string(&log).is_ok_and(|text| text.contains(NO_VOLUME));
        if let (Some(first), false) = (folders.first(), told) {
            logline(&log, &no_volume_note(&folders.join(", "), first));
        }
    }

    // Healthy: send traffic to it, then stop what it replaces.
    let previous = st
        .db
        .active_for_service(&svc.id, Some(&env.id))
        .map_err(es)?;
    // Written before the status changes, so a client that sees "active" and
    // then reads the rest of the log always gets this line.
    let live = if svc.is_worker() {
        "==> Live. It is a worker: it has no address.".to_string()
    } else {
        format!(
            "==> Live at {}",
            st.public_url(&st.default_host(&svc, &proj, &env))
        )
    };
    logline(&log, &live);
    st.go_live(&dep.id, &previous).map_err(es)?;
    // If the service was deleted in the instant before that write, nothing
    // would ever stop this app. Failing here stops it.
    still_wanted(st, &dep.id)?;
    retire(st, &previous).await;
    prune_builds(st, &svc.id);
    // It may have ended before it was live, when nobody was told.
    is_over(st, &dep.id).await;
    Ok(())
}

/// An image from a registry says which port its app listens on. It is noted
/// for the deployment, unless there are several to choose from: requests sent
/// to the wrong one would be worse than a deployment that says what it needs.
async fn note_image_port(
    st: &AppState,
    dep_id: &str,
    image: &str,
    log: &Path,
) -> Result<(), String> {
    match st.runtime.exposed_ports(image, log).await?.as_slice() {
        [] => {}
        [port] => {
            logline(log, &format!("==> Port {port}, as the image says"));
            let noted = crate::appconfig::Derived {
                port: Some(*port),
                ..Default::default()
            };
            let text = serde_json::to_string(&noted).map_err(es)?;
            std::fs::write(st.derived_path(dep_id), text).map_err(es)?;
        }
        several => {
            let list: Vec<String> = several.iter().map(u16::to_string).collect();
            logline(
                log,
                &format!(
                    "==> Note: the image names several ports ({}). The app is expected on 8080; to choose another: freeway set --port N",
                    list.join(", ")
                ),
            );
        }
    }
    Ok(())
}

const NO_VOLUME: &str = "but the service has no volume";

/// What a deploy log says about data that the next deploy will not have.
fn no_volume_note(folders: &str, first: &str) -> String {
    format!(
        "==> Note: this app keeps data in {folders} {NO_VOLUME}, so that data is lost at the next deploy. To keep it: freeway set --volume {first}"
    )
}

/// How long a replaced version may take to finish what it is answering.
const DRAIN: Duration = Duration::from_secs(30);
/// The same when new requests have to wait for it.
const DRAIN_WAITED_FOR: Duration = Duration::from_secs(10);

/// Wait until these deployments are answering nothing, for as long as
/// `limit`. Nothing new is sent to them by now.
async fn drain(st: &AppState, deployments: &[Deployment], limit: Duration) {
    let ports: Vec<u16> = deployments
        .iter()
        .flat_map(|d| super::sleep::serving(st, d))
        .map(|(_, port)| port)
        .collect();
    let started = Instant::now();
    while ports.iter().any(|port| st.activity.is_busy(*port)) && started.elapsed() < limit {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Stop the versions a new one has taken over from: they finish what they
/// are answering, are asked to end, and are then removed.
async fn retire(st: &AppState, replaced: &[Deployment]) {
    // Listed first: the service may be deleted while this waits, and what
    // is known of its copies with it.
    let mut ids = Vec::new();
    for old in replaced {
        for id in copy_ids(st, &old.id) {
            let of = (old.service_id.clone(), old.environment_id.clone());
            st.retiring.lock().unwrap().insert(id.clone(), of);
            ids.push(id);
        }
    }
    drain(st, replaced, DRAIN).await;
    futures_util::future::join_all(ids.iter().map(|id| st.runtime.retire(id))).await;
    st.retiring
        .lock()
        .unwrap()
        .retain(|id, _| !ids.contains(id));
}

/// End replaced versions at once, finished or not: their service is being
/// deleted, and what they use can only be removed when they are gone.
async fn stop_retiring(st: &AppState, service_id: &str, env_id: Option<&str>) {
    let ids: Vec<String> = st
        .retiring
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, (svc, env))| svc == service_id && env_id.is_none_or(|e| e == env))
        .map(|(id, _)| id.clone())
        .collect();
    for id in ids {
        st.runtime.discard(&id).await;
    }
}

/// Stop the running version of a service before the next one starts. Two
/// database servers on the same files refuse to start at best, and damage
/// them at worst. It is marked asleep, so requests wait for the lock this
/// deployment holds and then go to whichever version is up.
pub(super) async fn park(
    st: &AppState,
    svc: &Service,
    env: &Environment,
    log: &Path,
    why: &str,
) -> Result<(), String> {
    let running: Vec<Deployment> = st
        .db
        .active_for_service(&svc.id, Some(&env.id))
        .map_err(es)?
        .into_iter()
        .filter(|d| d.status == "active")
        .collect();
    if running.is_empty() {
        return Ok(());
    }
    logline(log, why);
    for old in &running {
        st.db.set_status(&old.id, "asleep", None).map_err(es)?;
    }
    st.rebuild_routes();
    drain(st, &running, DRAIN_WAITED_FOR).await;
    for old in &running {
        halt(st, &old.id).await;
    }
    Ok(())
}

/// Ask a deployment's copies to end and give them the time to write what
/// they hold in memory.
pub(super) async fn halt(st: &AppState, dep_id: &str) {
    for id in copy_ids(st, dep_id) {
        st.runtime.pause(&id).await;
    }
}

/// After a deployment that failed: start what `park` stopped. A service that
/// sleeps when idle is left to its next request.
async fn unpark(st: &Arc<AppState>, dep: &Deployment) {
    let Ok(Some(svc)) = st.db.service(&dep.service_id) else {
        return;
    };
    if super::sleep::may_sleep(&svc) {
        return;
    }
    let parked = st
        .db
        .active_for_service(&svc.id, Some(&dep.environment_id))
        .unwrap_or_default();
    for old in parked.iter().filter(|d| d.status == "asleep") {
        let why = "==> Starting again: the version that was to replace this one failed";
        if let Err(e) = super::sleep::start_again(st, old, why).await {
            logline(
                &st.log_path(&dep.id),
                &format!("==> The version before this one did not start again: {e}"),
            );
        }
    }
}

/// Whether a service keeps data that its app may still have to write out.
pub(super) fn keeps_data(st: &AppState, service_id: &str) -> bool {
    matches!(st.db.service(service_id), Ok(Some(s)) if s.volume_path.is_some())
}

/// How many copies of a deployment are started at the same time.
const COPIES_TOGETHER: u32 = 4;

/// Start one more copy of a deployment. Returns its name and local port.
#[allow(clippy::too_many_arguments)]
async fn start_copy(
    st: &AppState,
    dep: &Deployment,
    svc: &Service,
    proj: &Project,
    env: &Environment,
    artifact: &str,
    log: &Path,
    n: u32,
) -> Result<(String, u16), String> {
    logline(log, &format!("==> Starting copy {n}"));
    let mut plan = plan_launch(st, dep, svc, proj, env, artifact)?;
    plan.dep_id = copy_id(&dep.id, n);
    let port = plan.host_port;
    // Noted first, so a failure from here on still stops this copy.
    st.db.add_copy(&dep.id, n, port).map_err(es)?;
    let id = plan.dep_id.clone();
    st.runtime.launch(plan).await?;
    Ok((id, port))
}

/// Run one deployment to the end. Never panics the server: a failure is
/// recorded on the deployment and in its log.
pub async fn run(st: Arc<AppState>, dep: Deployment, tarball: Option<PathBuf>) {
    let lock = st.deploy_lock(&dep.service_id, &dep.environment_id);
    let _one_at_a_time = lock.lock().await;
    if let Err(error) = pipeline(&st, &dep, tarball.clone()).await {
        logline(
            &st.log_path(&dep.id),
            &format!("==> Deployment failed: {error}"),
        );
        let data = keeps_data(&st, &dep.service_id);
        if data {
            halt(&st, &dep.id).await;
        }
        stop_copies(&st, &dep.id).await;
        if data {
            unpark(&st, &dep).await;
        }
        let _ = st.db.set_status(&dep.id, "failed", Some(&error));
        // It may have gone live an instant before failing.
        st.rebuild_routes();
        if let Some(t) = tarball {
            let _ = std::fs::remove_file(t);
        }
        prune_builds(&st, &dep.service_id);
        // Its service is gone: nothing will ever clean up after this deployment.
        if !matches!(st.db.deployment(&dep.id), Ok(Some(_))) {
            let _ = std::fs::remove_dir_all(st.build_dir(&dep.id));
            let _ = std::fs::remove_file(st.log_path(&dep.id));
        }
    }
}

/// Stop every active deployment of a service (in one environment, or all).
pub async fn stop_service(st: &AppState, service_id: &str, env_id: Option<&str>) {
    for dep in st
        .db
        .active_for_service(service_id, env_id)
        .unwrap_or_default()
    {
        let _ = st.db.set_status(&dep.id, "removed", None);
        st.rebuild_routes();
        // Data that is being deleted needs no saving.
        if st.is_leaving(service_id) || st.is_leaving(&dep.environment_id) {
            discard_copies(st, &dep.id).await;
        } else {
            if keeps_data(st, service_id) {
                halt(st, &dep.id).await;
            }
            stop_copies(st, &dep.id).await;
        }
        logline(&st.log_path(&dep.id), "==> Stopped");
    }
    st.rebuild_routes();
}

/// After a server restart: fail deployments that were cut off mid-way and
/// bring back the ones that were live.
pub async fn reconcile(st: &Arc<AppState>) {
    // Uploads that were cut off with the server.
    if let Ok(left) = std::fs::read_dir(st.cfg.data_dir.join("builds")) {
        for path in left.flatten().map(|entry| entry.path()) {
            if path.extension().is_some_and(|e| e == "part") {
                let _ = std::fs::remove_file(path);
            }
        }
    }
    for dep in st
        .db
        .deployments_with_status(&["queued", "building", "deploying"])
        .unwrap_or_default()
    {
        stop_copies(st, &dep.id).await;
        let _ = st.db.set_status(
            &dep.id,
            "failed",
            Some("the server restarted during this deployment"),
        );
    }
    // A replaced version that was still finishing its requests when the server
    // ended. One this server has no record of may be another server's.
    for id in st.runtime.containers().await {
        let dep_id = copy_of(&id).map_or(id.as_str(), |(parent, _)| parent);
        let over = matches!(
            st.db.deployment(dep_id),
            Ok(Some(d)) if matches!(d.status.as_str(), "removed" | "failed" | "crashed")
        );
        if over {
            st.runtime.stop(&id).await;
        }
    }
    let changed_over = super::backup::recover(st).await;
    // Stopped for a deployment that was cut off, and not because it was idle.
    for dep in st
        .db
        .deployments_with_status(&["asleep"])
        .unwrap_or_default()
    {
        if matches!(st.db.service(&dep.service_id), Ok(Some(s)) if !super::sleep::may_sleep(&s)) {
            let _ = st.db.set_status(&dep.id, "active", None);
        }
    }
    for dep in st
        .db
        .deployments_with_status(&["active"])
        .unwrap_or_default()
    {
        // It ended while no server was running.
        if is_over(st, &dep.id).await {
            continue;
        }
        let revived = if st.runtime.is_docker() {
            // A first copy that was taken out of service stays out; the
            // deployment is up if the copy answering on its port is.
            let copies = st.db.copies(&dep.id).unwrap_or_default();
            let skip = usize::from(first_is_out(&dep, &copies));
            let mut up = false;
            // Asked once, before anything is written to it: the copies share it.
            let from = missing_from(&st.log_path(&dep.id));
            for (i, id) in copy_ids(st, &dep.id).iter().enumerate().skip(skip) {
                if st.runtime.is_running(id).await || st.runtime.restart_existing(id).await {
                    // The copy of its output into the log ended with the old server.
                    st.runtime.follow_container(id, &st.log_path(&dep.id), from);
                    up |= i == skip;
                }
            }
            // Its container was made for the volume it had before a restore.
            if !up && changed_over.contains(&dep.id) {
                up = relaunch(st, &dep, "==> Starting with the restored volume")
                    .await
                    .is_ok();
            }
            up
        } else {
            relaunch(st, &dep, "==> Restarting with the server")
                .await
                .is_ok()
        };
        if !revived {
            let _ = st.db.set_status(
                &dep.id,
                "crashed",
                Some("could not be restarted with the server"),
            );
        }
    }
    st.rebuild_routes();
}

/// The most times in a row an app is restarted after it exits on its own.
pub const MAX_RESTARTS: u32 = 5;
/// An app that stayed up this long starts again from the first attempt.
pub const RESTART_RESET: Duration = Duration::from_secs(60);

/// Decides whether an app that exited on its own is started again, and after
/// how long: 1, 2, 4, 8 then 16 seconds. An app that keeps exiting is given up
/// on, so a broken app does not restart for ever.
#[derive(Default)]
pub struct Restarts {
    /// Deployment id to the attempts made and when it last exited.
    seen: HashMap<String, (u32, std::time::Instant)>,
}

use std::collections::HashMap;

impl Restarts {
    /// The wait before the next attempt and its number, or `None` to give up.
    pub fn next(&mut self, dep_id: &str, now: std::time::Instant) -> Option<(Duration, u32)> {
        // Apps that have been quiet are forgotten, which also resets them.
        self.seen
            .retain(|_, (_, last)| now.duration_since(*last) < RESTART_RESET);
        let made = self.seen.get(dep_id).map_or(0, |(n, _)| *n);
        if made >= MAX_RESTARTS {
            self.seen.remove(dep_id);
            return None;
        }
        self.seen.insert(dep_id.to_string(), (made + 1, now));
        Some((Duration::from_secs(1 << made), made + 1))
    }
}

/// What to do about an active deployment whose app exited on its own:
/// start it again after a wait, or mark it crashed once it has exited too often.
pub fn app_exited(st: &Arc<AppState>, restarts: &mut Restarts, dep_id: String) {
    // The engine has started a container again itself by now, and given up.
    if !st.runtime.is_docker() {
        if let Some((parent, n)) = copy_in_service(st, &dep_id) {
            if let Some((wait, attempt)) = restarts.next(&dep_id, std::time::Instant::now()) {
                let secs = wait.as_secs();
                logline(
                    &st.log_path(&parent),
                    &format!("==> Copy {n} exited. Restarting it in {secs} s (attempt {attempt} of {MAX_RESTARTS})."),
                );
                let st = st.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(wait).await;
                    restart_copy(&st, &parent, n).await;
                });
                return;
            }
        }
    }
    keeps_exiting(st, restarts, dep_id);
}

/// The deployment and number of a copy, if it is one of several of a live
/// deployment and has not been taken out of service. The first is number 1.
fn copy_in_service(st: &AppState, id: &str) -> Option<(String, u32)> {
    let (parent, n) = copy_of(id).unwrap_or((id, 1));
    let dep = st.db.deployment(parent).ok()??;
    let copies = st.db.copies(parent).ok()?;
    let there = if n == 1 {
        !copies.is_empty() && !first_is_out(&dep, &copies)
    } else {
        copies.iter().any(|(m, _)| *m == n)
    };
    (dep.status == "active" && there).then(|| (parent.to_string(), n))
}

/// Start one copy of a live deployment again, on a new port. The others go
/// on answering meanwhile.
async fn restart_copy(st: &Arc<AppState>, parent: &str, n: u32) {
    let id = if n == 1 {
        parent.to_string()
    } else {
        copy_id(parent, n)
    };
    // It may have been replaced, stopped or put to sleep while waiting.
    if copy_in_service(st, &id).is_none() {
        return;
    }
    let Ok(Some(dep)) = st.db.deployment(parent) else {
        return;
    };
    let old = st.db.copies(parent).unwrap_or_default();
    // It may be the one that answers on the deployment's port, once the
    // first is out of service.
    let leads = n == 1
        || old
            .iter()
            .any(|(m, p)| *m == n && Some(*p) == dep.host_port);
    let started = async {
        let (svc, proj, env, artifact) = parts_of(st, &dep)?;
        let log = st.log_path(parent);
        let port = if n == 1 {
            launch(st, &dep, &svc, &proj, &env, &artifact).await?
        } else {
            start_copy(st, &dep, &svc, &proj, &env, &artifact, &log, n)
                .await?
                .1
        };
        if leads {
            st.db.set_port(parent, port).map_err(es)?;
        }
        Ok::<_, String>(())
    };
    if let Err(e) = started.await {
        logline(
            &st.log_path(parent),
            &format!("==> Could not restart copy {n}: {e}"),
        );
        keeps_exiting(st, &mut Restarts::default(), id);
        return;
    }
    if !matches!(st.db.deployment(parent), Ok(Some(d)) if d.status == "active") {
        // Replaced or stopped in the meantime: do not leave it running.
        stop_copies(st, parent).await;
    }
    st.rebuild_routes();
}

/// An app, or one of its copies, that is not started again any more, or the
/// only one there is.
fn keeps_exiting(st: &Arc<AppState>, restarts: &mut Restarts, dep_id: String) {
    // One of several copies keeps stopping: it alone is taken out of
    // service, and the others go on answering.
    if let Some((parent, n)) = copy_of(&dep_id) {
        let Ok(Some(dep)) = st.db.deployment(parent) else {
            return;
        };
        if dep.status != "active" {
            return;
        }
        let before = st.db.copies(parent).unwrap_or_default();
        let first_out = first_is_out(&dep, &before);
        if !matches!(st.db.remove_copy(parent, n), Ok(1)) {
            return;
        }
        let rest = st.db.copies(parent).unwrap_or_default();
        let was_first_port = before
            .iter()
            .any(|(m, port)| *m == n && Some(*port) == dep.host_port);
        if was_first_port {
            // This copy had taken the first one's place. The next takes it
            // over; with none left, nothing is running any more.
            let Some((_, next)) = rest.first().copied() else {
                logline(
                    &st.log_path(parent),
                    "==> The last copy keeps stopping too. The deployment is taken out of service.",
                );
                let _ = st.db.set_status(
                    parent,
                    "crashed",
                    Some("every copy stopped again and again; see its logs"),
                );
                st.rebuild_routes();
                let st = st.clone();
                tokio::spawn(async move { st.runtime.stop(&dep_id).await });
                return;
            };
            let _ = st.db.set_port(parent, next);
        }
        st.rebuild_routes();
        let left = rest.len() + usize::from(!first_out);
        logline(
            &st.log_path(parent),
            &format!(
                "==> Copy {n} keeps stopping or was stopped. It is taken out of service; {left} still running. Deploy again to bring it back."
            ),
        );
        let st = st.clone();
        tokio::spawn(async move { st.runtime.stop(&dep_id).await });
        return;
    }
    if !matches!(st.db.deployment(&dep_id), Ok(Some(d)) if d.status == "active") {
        return;
    }
    let log = st.log_path(&dep_id);
    // With other copies running, only the first goes: requests are sent to
    // the next copy's port from now on, and the deployment stays live.
    let copies = st.db.copies(&dep_id).unwrap_or_default();
    if let (Ok(Some(dep)), Some((_, next))) = (st.db.deployment(&dep_id), copies.first().copied()) {
        if first_is_out(&dep, &copies) {
            return;
        }
        if st.db.set_port(&dep_id, next).is_ok() {
            st.rebuild_routes();
            logline(
                &log,
                &format!(
                    "==> The first copy keeps stopping. It is taken out of service; {} still running. Deploy again to bring it back.",
                    copies.len()
                ),
            );
            let st = st.clone();
            tokio::spawn(async move { st.runtime.stop(&dep_id).await });
            return;
        }
    }
    if st.runtime.is_docker() {
        // The engine restarts containers itself; this one keeps stopping.
        logline(
            &log,
            "==> The container keeps stopping. It is taken out of service.",
        );
        let _ = st.db.set_status(
            &dep_id,
            "crashed",
            Some("the container stopped again and again; see its logs"),
        );
        st.rebuild_routes();
        let st = st.clone();
        tokio::spawn(async move { stop_copies(&st, &dep_id).await });
        return;
    }
    let Some((wait, attempt)) = restarts.next(&dep_id, std::time::Instant::now()) else {
        logline(
            &log,
            "==> The app keeps exiting. It will not be restarted again.",
        );
        let _ = st.db.set_status(
            &dep_id,
            "crashed",
            Some("the app exited again and again; see its logs"),
        );
        st.rebuild_routes();
        return;
    };
    logline(
        &log,
        &format!(
            "==> The app exited. Restarting in {} s (attempt {attempt} of {MAX_RESTARTS}).",
            wait.as_secs()
        ),
    );
    let st = st.clone();
    tokio::spawn(async move {
        tokio::time::sleep(wait).await;
        // It may have been replaced or stopped while waiting.
        let dep = match st.db.deployment(&dep_id) {
            Ok(Some(d)) if d.status == "active" => d,
            _ => return,
        };
        if let Err(e) = relaunch(&st, &dep, "==> Restarting").await {
            logline(
                &st.log_path(&dep_id),
                &format!("==> Could not restart: {e}"),
            );
            let _ = st.db.set_status(
                &dep_id,
                "crashed",
                Some("the app exited and could not be restarted"),
            );
        } else if !matches!(st.db.deployment(&dep_id), Ok(Some(d)) if d.status == "active") {
            // Replaced or stopped in the meantime: do not leave it running.
            stop_copies(&st, &dep_id).await;
        }
        st.rebuild_routes();
    });
}

/// What is needed to start a deployment's build once more.
fn parts_of(
    st: &AppState,
    dep: &Deployment,
) -> Result<(Service, Project, Environment, String), String> {
    let svc = st
        .db
        .service(&dep.service_id)
        .map_err(es)?
        .ok_or("service gone")?;
    let proj = st
        .db
        .project(&svc.project_id)
        .map_err(es)?
        .ok_or("project gone")?;
    let env = st
        .db
        .environment_by_id(&dep.environment_id)
        .map_err(es)?
        .ok_or("environment gone")?;
    let artifact = dep.artifact.clone().ok_or("no artifact")?;
    Ok((svc, proj, env, artifact))
}

/// Start a deployment's app again, with every copy it had.
pub(super) async fn relaunch(
    st: &Arc<AppState>,
    dep: &Deployment,
    why: &str,
) -> Result<(), String> {
    let (svc, proj, env, artifact) = parts_of(st, dep)?;
    let log = st.log_path(&dep.id);
    logline(&log, why);
    let copies = st.db.copies(&dep.id).map_err(es)?;
    let port = launch(st, dep, &svc, &proj, &env, &artifact).await?;
    st.db.set_port(&dep.id, port).map_err(es)?;
    for (n, _) in copies {
        if let Err(e) = start_copy(st, dep, &svc, &proj, &env, &artifact, &log, n).await {
            stop_copies(st, &dep.id).await;
            return Err(e);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn git(dir: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.com",
                "-c",
                "init.defaultBranch=main",
            ])
            .args(args)
            .current_dir(dir)
            .output()
            .expect("git is needed for this test");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn repo_service(repo: &str, branch: Option<&str>) -> Service {
        Service {
            id: crate::server::db::new_id(),
            project_id: "p".into(),
            name: "web".into(),
            image: None,
            repo: Some(repo.into()),
            branch: branch.map(String::from),
            start_command: None,
            build_command: None,
            port: None,
            healthcheck_path: None,
            volume_path: None,
            memory_mb: None,
            cpu_milli: None,
            replicas: None,
            tcp_port: None,
            sleep_after: None,
            deploy_on_push: None,
            root: None,
            dockerfile: None,
            worker: None,
            restart: None,
            created_at: 0,
        }
    }

    /// A deployment in the given state, whose build is not on disk.
    fn deployment(st: &Arc<AppState>, status: &str) -> String {
        let project = st
            .db
            .create_project(&format!("p{}", crate::server::db::new_id()))
            .unwrap();
        let env = match st.db.environments(&project.id).unwrap().into_iter().next() {
            Some(env) => env,
            None => st.db.create_environment(&project.id, "production").unwrap(),
        };
        let mut svc = repo_service("unused", None);
        svc.project_id = project.id.clone();
        svc.repo = None;
        st.db.insert_service(&svc).unwrap();
        let dep = st
            .db
            .create_deployment(&svc.id, &env.id, "upload", Some("missing-build"))
            .unwrap();
        st.db.set_status(&dep.id, status, None).unwrap();
        dep.id
    }

    fn status(st: &Arc<AppState>, id: &str) -> (String, String) {
        let d = st.db.deployment(id).unwrap().unwrap();
        (d.status, d.error.unwrap_or_default())
    }

    fn log_of(st: &Arc<AppState>, id: &str) -> String {
        std::fs::read_to_string(st.log_path(id)).unwrap_or_default()
    }

    #[tokio::test]
    async fn an_app_that_exited_too_often_is_marked_crashed() {
        let dir = tempfile::tempdir().unwrap();
        let st = crate::server::testing::state(dir.path());
        let id = deployment(&st, "active");
        let mut restarts = Restarts::default();
        for _ in 0..MAX_RESTARTS {
            restarts.next(&id, std::time::Instant::now()).unwrap();
        }
        app_exited(&st, &mut restarts, id.clone());
        let (state, why) = status(&st, &id);
        assert_eq!(state, "crashed");
        assert!(why.contains("again and again"), "{why}");
        assert!(log_of(&st, &id).contains("will not be restarted again"));
    }

    #[tokio::test]
    async fn only_an_active_deployment_is_restarted() {
        let dir = tempfile::tempdir().unwrap();
        let st = crate::server::testing::state(dir.path());
        let mut restarts = Restarts::default();
        // One that was already stopped: nothing happens.
        let stopped = deployment(&st, "removed");
        app_exited(&st, &mut restarts, stopped.clone());
        assert_eq!(status(&st, &stopped).0, "removed");
        assert_eq!(log_of(&st, &stopped), "");
        app_exited(&st, &mut restarts, "no-such-deployment".into());

        // One that is replaced during the wait is not brought back.
        let replaced = deployment(&st, "active");
        app_exited(&st, &mut restarts, replaced.clone());
        st.db.set_status(&replaced, "removed", None).unwrap();
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(status(&st, &replaced).0, "removed");
        let log = log_of(&st, &replaced);
        assert!(log.contains("Restarting in 1 s (attempt 1 of 5)"), "{log}");
        assert!(!log.contains("Could not restart"), "{log}");
    }

    #[tokio::test]
    async fn an_app_that_cannot_be_restarted_is_marked_crashed() {
        let dir = tempfile::tempdir().unwrap();
        let st = crate::server::testing::state(dir.path());
        let id = deployment(&st, "active");
        app_exited(&st, &mut Restarts::default(), id.clone());
        // Still active during the wait.
        assert_eq!(status(&st, &id).0, "active");
        let started = std::time::Instant::now();
        while status(&st, &id).0 == "active" {
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "{}",
                log_of(&st, &id)
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let (state, why) = status(&st, &id);
        assert_eq!(state, "crashed");
        assert!(why.contains("could not be restarted"), "{why}");
        assert!(
            log_of(&st, &id).contains("Could not restart: the build"),
            "{}",
            log_of(&st, &id)
        );
    }

    #[tokio::test]
    async fn a_replaced_version_is_waited_for_only_so_long() {
        let dir = tempfile::tempdir().unwrap();
        let st = super::super::testing::state(dir.path());
        let proj = st.db.create_project("shop").unwrap();
        let env = st.db.environment(&proj.id, "production").unwrap().unwrap();
        let svc = super::super::testing::service(&st, &proj.id, "web");
        let dep = st
            .db
            .create_deployment(&svc.id, &env.id, "upload", None)
            .unwrap();
        st.db.set_port(&dep.id, 4321).unwrap();
        let old = [st.db.deployment(&dep.id).unwrap().unwrap()];
        let took = |limit: u64| {
            let (st, old) = (&st, &old);
            async move {
                let started = Instant::now();
                drain(st, old, Duration::from_millis(limit)).await;
                started.elapsed()
            }
        };
        assert!(took(20_000).await < Duration::from_secs(5), "it was idle");
        // A connection that never ends, as a WebSocket may not.
        let open = st.activity.begin(4321);
        assert!(took(300).await >= Duration::from_millis(300));
        drop(open);
        assert!(took(20_000).await < Duration::from_secs(5));
    }

    /// A version stopped for a deployment that the server's own end cut off is
    /// started again with the server; one that was idle sleeps on.
    #[tokio::test]
    async fn a_version_stopped_for_a_deployment_that_was_cut_off_is_started_again() {
        let dir = tempfile::tempdir().unwrap();
        let st = super::super::testing::state(dir.path());
        let proj = st.db.create_project("shop").unwrap();
        let env = st.db.environment(&proj.id, "production").unwrap().unwrap();
        let asleep = |name: &str, sleep_after: Option<u32>| {
            let mut svc = super::super::testing::service(&st, &proj.id, name);
            svc.sleep_after = sleep_after;
            st.db.update_service(&svc).unwrap();
            let dep = st
                .db
                .create_deployment(&svc.id, &env.id, "upload", None)
                .unwrap();
            st.db.set_port(&dep.id, 4321).unwrap();
            st.db.set_status(&dep.id, "asleep", None).unwrap();
            dep.id
        };
        let (stopped, idle) = (asleep("stopped", None), asleep("idle", Some(10)));
        reconcile(&st).await;
        // It has no build here, so what is seen is that it was tried.
        assert_eq!(status(&st, &stopped).0, "crashed");
        assert_eq!(status(&st, &idle).0, "asleep");
    }

    /// Wait until no deployment of the service is on its way, and return them all.
    async fn settled(st: &Arc<AppState>, svc: &str, env: &str) -> Vec<Deployment> {
        let started = std::time::Instant::now();
        loop {
            let all = st.db.deployments(svc, env, 50).unwrap();
            let moving = all
                .iter()
                .any(|d| matches!(d.status.as_str(), "queued" | "building" | "deploying"));
            if !moving {
                return all;
            }
            assert!(started.elapsed() < Duration::from_secs(60), "{all:?}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    #[test]
    fn a_network_failure_is_told_from_a_broken_app() {
        for yes in [
            "pip._vendor.urllib3.exceptions.SSLError: [SSL] record layer failure (_ssl.c:2580)",
            "curl: (6) Could not resolve host: deb.debian.org",
            "npm ERR! code ECONNRESET",
            "net/http: TLS handshake timeout",
            "toomanyrequests: You have reached your pull rate limit",
        ] {
            assert!(network_failure(yes), "{yes}");
        }
        for no in [
            "",
            "ERROR: No matching distribution found for torch==9.9",
            "error TS2304: Cannot find name 'x'.",
            "npm ERR! missing script: build",
        ] {
            assert!(!network_failure(no), "{no}");
        }
    }

    #[tokio::test]
    async fn a_build_is_tried_again_only_after_a_network_failure() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("build.log");
        let short = [Duration::from_millis(1), Duration::from_millis(1)];
        let run = |fails: usize, says: &'static str| {
            let log = log.clone();
            let tries = std::sync::Arc::new(AtomicUsize::new(0));
            let counted = tries.clone();
            async move {
                let _ = std::fs::remove_file(&log);
                let result = with_network_retries(&log, &short, || async {
                    let n = counted.fetch_add(1, Ordering::SeqCst);
                    if n < fails {
                        logline(&log, says);
                        Err(format!("failed {n}"))
                    } else {
                        Ok(())
                    }
                })
                .await;
                (
                    result,
                    tries.load(Ordering::SeqCst),
                    std::fs::read_to_string(&log).unwrap_or_default(),
                )
            }
        };
        // The network fails twice, then the build goes through.
        let (result, tries, text) = run(2, "SSLError: record layer failure").await;
        assert_eq!((result, tries), (Ok(()), 3));
        assert_eq!(text.matches("trying again").count(), 2, "{text}");
        // It never comes back: two more tries, then the last error.
        let (result, tries, _) = run(9, "Connection reset by peer").await;
        assert_eq!((result, tries), (Err("failed 2".into()), 3));
        // The app is broken: no second try.
        let (result, tries, text) = run(9, "No matching distribution found").await;
        assert_eq!((result, tries), (Err("failed 0".into()), 1));
        assert!(!text.contains("trying again"), "{text}");
        // An earlier network error in the log does not excuse a later failure.
        std::fs::write(&log, "SSLError long ago\n").unwrap();
        let tries = AtomicUsize::new(0);
        let result = with_network_retries(&log, &short, || async {
            tries.fetch_add(1, Ordering::SeqCst);
            Err("broken".to_string())
        })
        .await;
        assert_eq!(
            (result, tries.load(Ordering::SeqCst)),
            (Err("broken".into()), 1)
        );
    }

    #[test]
    fn only_a_commit_id_is_taken_from_git() {
        let id = "0123456789abcdef0123456789abcdef01234567";
        assert_eq!(commit_id(&format!("{id}\tHEAD\n")).as_deref(), Some(id));
        assert_eq!(
            commit_id(&"a".repeat(64)).as_deref(),
            Some("a".repeat(64).as_str())
        );
        for not in [
            "",
            "  ",
            "HEAD",
            "0123",
            &format!("{id}0"),
            &id.replace('0', "g"),
        ] {
            assert_eq!(commit_id(not), None, "{not}");
        }
    }

    #[tokio::test]
    async fn a_port_that_drops_connections_is_not_taken_for_a_running_app() {
        use tokio::io::AsyncWriteExt;
        use tokio::net::TcpListener;
        let on = |l: &TcpListener| l.local_addr().unwrap().port();
        // Waits for the client to speak, as a web server or a cache does.
        let quiet = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let quiet_port = on(&quiet);
        tokio::spawn(async move {
            let mut kept = Vec::new();
            while let Ok((s, _)) = quiet.accept().await {
                kept.push(s);
            }
        });
        // Speaks first, as a mail or database server does.
        let greets = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let greets_port = on(&greets);
        tokio::spawn(async move {
            let mut kept = Vec::new();
            while let Ok((mut s, _)) = greets.accept().await {
                let _ = s.write_all(b"220 hello\r\n").await;
                kept.push(s);
            }
        });
        // Accepts and hangs up, as a container's port does with no app behind it.
        let drops = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let drops_port = on(&drops);
        tokio::spawn(async move { while drops.accept().await.is_ok() {} });
        let nobody = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_port = on(&nobody);
        drop(nobody);

        assert!(tcp_held(quiet_port).await);
        assert!(tcp_held(greets_port).await);
        assert!(!tcp_held(drops_port).await);
        assert!(!tcp_held(closed_port).await);
        // The plain check cannot tell the third from the first two.
        assert!(tcp_open(drops_port).await);
    }

    #[test]
    fn what_a_file_gained_is_read_without_cutting_characters() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("run.log");
        assert_eq!(grown(&log, 0, false), (String::new(), 0), "no file yet");
        std::fs::write(&log, "uno\n").unwrap();
        assert_eq!(grown(&log, 0, false), ("uno\n".to_string(), 4));
        assert_eq!(grown(&log, 4, false), (String::new(), 0), "nothing new");
        // "ñ" is two bytes; only its first has been written so far.
        let mut bytes = b"uno\nni".to_vec();
        bytes.push(0xC3);
        std::fs::write(&log, &bytes).unwrap();
        assert_eq!(grown(&log, 4, false), ("ni".to_string(), 2));
        assert_eq!(
            grown(&log, 6, false),
            (String::new(), 0),
            "half a character waits"
        );
        bytes.push(0xB1);
        std::fs::write(&log, &bytes).unwrap();
        assert_eq!(grown(&log, 6, false), ("ñ".to_string(), 2));
        // At the very end, or for bytes that are not text, nothing is held back.
        std::fs::write(&log, [0xC3]).unwrap();
        assert_eq!(grown(&log, 0, true), ("\u{fffd}".to_string(), 1));
        std::fs::write(&log, [0xFF, b'a']).unwrap();
        assert_eq!(grown(&log, 0, false), ("\u{fffd}a".to_string(), 2));
    }

    #[test]
    fn an_apps_port_is_one_no_system_gives_away() {
        let ports: Vec<u16> = (0..50).map(|_| free_port().unwrap()).collect();
        assert!(ports.iter().all(|p| APP_PORTS.contains(p)), "{ports:?}");
        let different: std::collections::HashSet<_> = ports.iter().collect();
        assert_eq!(different.len(), 50, "{ports:?}");
        // What a program gets that asks for any port is never one of them.
        for _ in 0..50 {
            let any = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            assert!(!APP_PORTS.contains(&any.local_addr().unwrap().port()));
        }
        // Another server would find each of them guarded, and one that nobody
        // starts an app on can be had, by one at a time.
        assert!(ports.iter().all(|p| guard(*p).is_none()));
        let mut others = APP_PORTS.filter(|p| !ports.contains(p));
        let (port, first) = others.find_map(|p| Some((p, guard(p)?))).unwrap();
        assert!(guard(port).is_none());
        drop(first);
        assert!(guard(port).is_some());
        let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        assert!(!is_free(held.local_addr().unwrap().port()));
    }

    #[test]
    fn a_taken_port_is_told_from_other_failures() {
        for said in [
            "error: Address already in use (os error 98)",
            "Error: listen EADDRINUSE: address already in use 0.0.0.0:3000",
            "OSError: [Errno 98] Address already in use",
            "bind: Only one usage of each socket address (protocol/network address/port) is normally permitted. (os error 10048)",
            "[Errno 48] error while attempting to bind on address ('0.0.0.0', 8000): address in use",
        ] {
            assert!(says_address_in_use(said), "{said}");
        }
        for said in [
            "",
            "panicked at main.rs",
            "connection refused (os error 111)",
            "error 980",
        ] {
            assert!(!says_address_in_use(said), "{said}");
        }
        // Only what this start wrote counts, not an older failure above it.
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("d.log");
        std::fs::write(&log, "old: Address already in use\n").unwrap();
        let from = std::fs::metadata(&log).unwrap().len();
        assert!(port_was_taken(&log, 0));
        assert!(!port_was_taken(&log, from));
        std::fs::write(&log, "old: Address already in use\nnew: EADDRINUSE\n").unwrap();
        assert!(port_was_taken(&log, from));
        assert!(!port_was_taken(&dir.path().join("missing.log"), 0));
    }

    #[test]
    fn copies_without_a_limit_share_the_machine_s_memory() {
        let one = |used, disk| crate::model::Usage {
            cpu_percent: 10.0,
            memory_bytes: used,
            memory_limit_bytes: 100,
            network_in_bytes: Some(1),
            disk_read_bytes: disk,
            ..Default::default()
        };
        let all = add_up(vec![one(5, Some(1)), one(6, Some(2))], true).unwrap();
        assert_eq!((all.memory_bytes, all.memory_limit_bytes), (11, 200));
        assert_eq!((all.cpu_percent, all.network_in_bytes), (20.0, Some(2)));
        assert_eq!(all.disk_read_bytes, Some(3));
        let all = add_up(vec![one(5, Some(1)), one(6, None)], false).unwrap();
        assert_eq!((all.memory_bytes, all.memory_limit_bytes), (11, 100));
        assert_eq!(all.disk_read_bytes, None, "one of them is not known");
        assert!(add_up(Vec::new(), false).is_none());
    }

    #[tokio::test]
    async fn a_copy_that_keeps_stopping_is_dropped_and_the_rest_keep_serving() {
        assert_eq!(copy_of("abc123-r2"), Some(("abc123", 2)));
        assert_eq!(copy_of("abc123"), None);
        assert_eq!(copy_of("abc123-rx"), None);

        let dir = tempfile::tempdir().unwrap();
        let st = crate::server::testing::state(dir.path());
        let project = st.db.create_project("many").unwrap();
        let env = st
            .db
            .environment(&project.id, "production")
            .unwrap()
            .unwrap();
        let mut svc = repo_service("unused", None);
        svc.project_id = project.id.clone();
        st.db.insert_service(&svc).unwrap();
        let dep = st
            .db
            .create_deployment(&svc.id, &env.id, "image", None)
            .unwrap();
        st.db.set_port(&dep.id, 4000).unwrap();
        st.db.add_copy(&dep.id, 2, 4002).unwrap();
        st.db.add_copy(&dep.id, 3, 4003).unwrap();
        // Each was started again as often as it may be.
        let worn = |ids: &[String]| {
            let mut restarts = Restarts::default();
            for id in ids {
                while restarts.seen.get(id).map_or(0, |(n, _)| *n) < MAX_RESTARTS {
                    restarts.next(id, std::time::Instant::now());
                }
            }
            restarts
        };
        let copy = |n: u32| format!("{}-r{n}", dep.id);
        let mut restarts = worn(&[copy(2)]);

        // Not live yet: nothing is touched.
        app_exited(&st, &mut restarts, copy(2));
        assert_eq!(st.db.copies(&dep.id).unwrap().len(), 2);

        st.db.set_status(&dep.id, "active", None).unwrap();
        st.rebuild_routes();
        assert_eq!(st.pools.read().unwrap()[&4000].in_turn().len(), 3);
        app_exited(&st, &mut restarts, copy(2));
        assert_eq!(st.db.copies(&dep.id).unwrap(), [(3, 4003)]);
        let mut ports = st.pools.read().unwrap()[&4000].in_turn();
        ports.sort();
        assert_eq!(
            ports,
            [4000, 4003],
            "requests no longer go to the dropped copy"
        );
        assert_eq!(st.db.deployment(&dep.id).unwrap().unwrap().status, "active");
        // While the database cannot be read, what is routed stays routed.
        let raw = rusqlite::Connection::open(st.cfg.data_dir.join("freeway.db")).unwrap();
        let before = st.routes.read().unwrap().clone();
        assert!(!before.is_empty());
        for table in ["domains", "deployments"] {
            raw.execute_batch(&format!("ALTER TABLE {table} RENAME TO away"))
                .unwrap();
            st.rebuild_routes();
            assert_eq!(*st.routes.read().unwrap(), before, "{table}");
            assert_eq!(still_wanted(&st, &dep.id), Ok(()));
            raw.execute_batch(&format!("ALTER TABLE away RENAME TO {table}"))
                .unwrap();
        }
        st.db.set_status(&dep.id, "removed", None).unwrap();
        st.refresh_stale_routes();
        assert!(
            st.routes.read().unwrap().is_empty(),
            "and is read again after"
        );
        st.db.set_status(&dep.id, "active", None).unwrap();
        st.refresh_stale_routes();
        assert!(
            st.routes.read().unwrap().is_empty(),
            "only if that had failed"
        );
        st.rebuild_routes();
        assert!(still_wanted(&st, "gone").is_err());
        let log = std::fs::read_to_string(st.log_path(&dep.id)).unwrap();
        assert!(
            log.contains("Copy 2 keeps stopping or was stopped") && log.contains("2 still running"),
            "{log}"
        );

        // The first copy keeps stopping as well: copy 3 takes its place and
        // the deployment stays live. Said again, nothing more happens.
        for _ in 0..2 {
            app_exited(
                &st,
                &mut worn(std::slice::from_ref(&dep.id)),
                dep.id.clone(),
            );
        }
        let now = st.db.deployment(&dep.id).unwrap().unwrap();
        assert_eq!((now.status.as_str(), now.host_port), ("active", Some(4003)));
        let routed = || {
            st.routes
                .read()
                .unwrap()
                .values()
                .copied()
                .collect::<Vec<u16>>()
        };
        assert_eq!(routed(), [4003]);
        assert!(
            st.pools.read().unwrap().is_empty(),
            "one port needs no turns"
        );
        let log = std::fs::read_to_string(st.log_path(&dep.id)).unwrap();
        assert_eq!(
            log.matches("The first copy keeps stopping").count(),
            1,
            "{log}"
        );
        assert!(
            log.contains("taken out of service; 1 still running"),
            "{log}"
        );
        // And when the last one goes too, the deployment is marked crashed.
        app_exited(&st, &mut worn(&[copy(3)]), copy(3));
        let now = st.db.deployment(&dep.id).unwrap().unwrap();
        assert_eq!(now.status, "crashed");
        assert!(routed().is_empty());
        st.db.set_status(&dep.id, "active", None).unwrap();
        st.db.set_port(&dep.id, 4000).unwrap();
        st.db.add_copy(&dep.id, 3, 4003).unwrap();
        st.rebuild_routes();
        let log = std::fs::read_to_string(st.log_path(&dep.id)).unwrap();

        // Said twice, or about a copy that never was: nothing more happens.
        app_exited(&st, &mut restarts, copy(2));
        app_exited(&st, &mut restarts, copy(9));
        app_exited(&st, &mut restarts, "nothing-r2".into());
        assert_eq!(st.db.copies(&dep.id).unwrap(), [(3, 4003)]);
        assert_eq!(std::fs::read_to_string(st.log_path(&dep.id)).unwrap(), log);

        // A plain process that exits is started again first. This one has no
        // build to start, so it goes out of service, and the rest stays.
        app_exited(&st, &mut Restarts::default(), copy(3));
        assert_eq!(st.db.copies(&dep.id).unwrap(), [(3, 4003)], "not yet");
        let began = Instant::now();
        while !st.db.copies(&dep.id).unwrap().is_empty() {
            assert!(began.elapsed() < Duration::from_secs(10));
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(st.db.deployment(&dep.id).unwrap().unwrap().status, "active");
        let log = std::fs::read_to_string(st.log_path(&dep.id)).unwrap();
        assert!(
            log.contains("Copy 3 exited. Restarting it in 1 s (attempt 1 of 5)"),
            "{log}"
        );
        assert!(log.contains("Could not restart copy 3"), "{log}");
    }

    /// A new repository with one commit and nothing freeway knows how to run;
    /// returns the commit.
    fn commit_notes(repo: &Path) -> String {
        std::fs::create_dir_all(repo).unwrap();
        git(repo, &["init", "-q"]);
        std::fs::write(repo.join("notes.txt"), "one").unwrap();
        git(repo, &["add", "."]);
        git(repo, &["commit", "-q", "-m", "one"]);
        let out = std::process::Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(repo)
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    #[tokio::test]
    async fn previews_of_several_repositories_share_an_environment() {
        use crate::server::api::{preview_event, PullRequest};
        use serde_json::json;
        let dir = tempfile::tempdir().unwrap();
        let (front, back) = (dir.path().join("front"), dir.path().join("back"));
        for repo in [&front, &back] {
            commit_notes(repo);
            git(repo, &["branch", "feature"]);
        }
        let data = dir.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let st = crate::server::testing::state(&data);
        let project = st.db.create_project("duo").unwrap();
        let add = |name: &str, repo: &Path, end: &str| {
            let url = format!("{}{end}", repo.to_str().unwrap());
            let mut svc = repo_service(&url, None);
            (svc.name, svc.project_id) = (name.into(), project.id.clone());
            st.db.insert_service(&svc).unwrap();
            svc
        };
        // Two services from the first repository, one from the second.
        let (web, jobs) = (add("web", &front, ""), add("jobs", &front, "/"));
        let api = add("api", &back, "");
        for svc in [&web, &api] {
            st.db.set_webhook_secret(&svc.id, "whsec_x").unwrap();
            st.db.set_webhook_previews(&svc.id, true).unwrap();
        }
        let tell = |svc: &Service, action: &str| {
            let body = json!({ "action": action, "number": 5, "pull_request": {
                "head": { "ref": "feature", "repo": { "full_name": "me/x" } },
                "base": { "repo": { "full_name": "me/x" } } } });
            let (st, id) = (st.clone(), svc.id.clone());
            async move {
                let body = serde_json::to_vec(&body).unwrap();
                let said = preview_event(&st, &id, &body, PullRequest::from_github).await;
                said.map_err(|e| e.1).unwrap()
            }
        };
        let env = || st.db.environment(&project.id, "pr-5").unwrap();
        let branch = |svc: &Service| {
            let env = env().unwrap();
            st.db.preview_branch(&svc.id, &env.id).unwrap()
        };
        let (usual, feature) = (Some(String::new()), Some("feature".to_string()));

        // Both services of the repository are built from the request's branch,
        // told of it by the one notice; the third from its usual one.
        tell(&web, "opened").await;
        assert_eq!(
            (branch(&web), branch(&jobs)),
            (feature.clone(), feature.clone())
        );
        assert_eq!(branch(&api), usual);
        let id = env().unwrap().id;
        for svc in [&web, &jobs, &api] {
            assert_eq!(settled(&st, &svc.id, &id).await.len(), 1, "{}", svc.name);
        }
        // A push builds what comes from that repository again, and only that.
        tell(&web, "synchronize").await;
        for (svc, builds) in [(&web, 2), (&jobs, 2), (&api, 1)] {
            assert_eq!(
                settled(&st, &svc.id, &id).await.len(),
                builds,
                "{}",
                svc.name
            );
        }

        // The other repository has a request of that number as well. Once the
        // first is closed, its services stay for it, as they usually are.
        tell(&api, "opened").await;
        assert_eq!(branch(&api), feature);
        let said = tell(&web, "closed").await;
        assert_eq!(said["back to its usual branch in"], "pr-5", "{said}");
        assert_eq!((branch(&web), branch(&jobs)), (usual.clone(), usual));
        assert_eq!(settled(&st, &web.id, &id).await.len(), 3);
        assert_eq!(settled(&st, &jobs.id, &id).await.len(), 3);
        // With the last one closed all of it goes.
        assert_eq!(tell(&api, "closed").await["removed"], "pr-5");
        assert!(env().is_none());
        for svc in [&web, &jobs, &api] {
            assert!(st.db.deployment_ids_in(&svc.id, &id).unwrap().is_empty());
        }

        // A service with a webhook of its own is left to its own notice, and
        // the environment goes with the last of the two.
        st.db.set_webhook_secret(&jobs.id, "whsec_y").unwrap();
        st.db.set_webhook_previews(&jobs.id, true).unwrap();
        tell(&web, "opened").await;
        assert_eq!(branch(&jobs), None);
        tell(&jobs, "opened").await;
        assert_eq!(branch(&jobs), feature);
        tell(&web, "closed").await;
        assert!(env().is_some());
        tell(&jobs, "closed").await;
        assert!(env().is_none());
    }

    #[tokio::test]
    async fn a_pull_request_gets_a_preview_built_from_its_branch_and_loses_it_when_closed() {
        use crate::server::api::{preview_event, PullRequest};
        use serde_json::json;
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        // Nothing freeway knows how to run: each deploy fails after the
        // clone, which is all this test needs.
        std::fs::write(repo.join("notes.txt"), "one").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-q", "-m", "one"]);
        git(&repo, &["checkout", "-q", "-b", "feature"]);
        std::fs::write(repo.join("notes.txt"), "two").unwrap();
        git(&repo, &["commit", "-q", "-am", "two"]);
        let out = std::process::Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&repo)
            .output()
            .unwrap();
        let feature = String::from_utf8_lossy(&out.stdout).trim().to_string();
        git(&repo, &["checkout", "-q", "-"]);
        let other_repo = dir.path().join("other");
        let usual = commit_notes(&other_repo);

        let data = dir.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let st = crate::server::testing::state(&data);
        let project = st.db.create_project("auto").unwrap();
        let prod = st
            .db
            .environment(&project.id, "production")
            .unwrap()
            .unwrap();
        let mut svc = repo_service(repo.to_str().unwrap(), None);
        svc.project_id = project.id.clone();
        st.db.insert_service(&svc).unwrap();
        let secret = crate::model::VariablesUpdate {
            set: [("API_KEY".to_string(), "k-123".to_string())].into(),
            ..Default::default()
        };
        st.db.update_variables(&svc.id, &prod.id, &secret).unwrap();
        st.db.update_shared_variables(&prod.id, &secret).unwrap();
        st.db.set_webhook_secret(&svc.id, "whsec_x").unwrap();
        // The project also runs a cache from an image, and a second app
        // from a repository of its own.
        let mut cache = repo_service("unused", None);
        (cache.name, cache.repo, cache.image) = ("cache".into(), None, Some("redis:7".into()));
        cache.project_id = project.id.clone();
        st.db.insert_service(&cache).unwrap();
        let size = crate::model::VariablesUpdate {
            set: [("MAXMEMORY".to_string(), "64mb".to_string())].into(),
            ..Default::default()
        };
        st.db.update_variables(&cache.id, &prod.id, &size).unwrap();
        let mut other = repo_service(other_repo.to_str().unwrap(), None);
        other.name = "other".into();
        other.project_id = project.id.clone();
        st.db.insert_service(&other).unwrap();
        let mut uploaded = repo_service("unused", None);
        (uploaded.name, uploaded.repo) = ("uploaded".into(), None);
        uploaded.project_id = project.id.clone();
        st.db.insert_service(&uploaded).unwrap();
        let mut shared = uploaded.clone();
        (shared.id, shared.name) = (crate::server::db::new_id(), "site".into());
        st.db.insert_service(&shared).unwrap();
        let build = crate::server::runtime::image_tag(&shared.id, "0123456789ab");
        for (svc, build) in [(&uploaded, "a1"), (&shared, build.as_str())] {
            let dep = st
                .db
                .create_deployment(&svc.id, &prod.id, "upload", Some(build))
                .unwrap();
            st.db.set_status(&dep.id, "active", None).unwrap();
        }

        let notice = |action: &str, number: u64, branch: &str, from: &str| {
            serde_json::to_vec(&json!({
                "action": action,
                "number": number,
                "pull_request": {
                    "head": { "ref": branch, "repo": { "full_name": from } },
                    "base": { "repo": { "full_name": "me/app" } }
                }
            }))
            .unwrap()
        };
        let tell = |body: Vec<u8>| {
            let (st, id) = (st.clone(), svc.id.clone());
            async move {
                preview_event(&st, &id, &body, PullRequest::from_github)
                    .await
                    .map_err(|e| (e.0, e.1))
            }
        };
        let envs = || {
            let mut names: Vec<String> = st
                .db
                .environments(&project.id)
                .unwrap()
                .into_iter()
                .map(|e| e.name)
                .collect();
            names.sort();
            names
        };

        // Off unless asked for.
        let said = tell(notice("opened", 7, "feature", "me/app"))
            .await
            .unwrap();
        assert!(said["ignored"].as_str().unwrap().contains("off"), "{said}");
        st.db.set_webhook_previews(&svc.id, true).unwrap();

        // Somebody else's code, a branch name that is not one, and a notice
        // that says too little are all turned away.
        let said = tell(notice("opened", 7, "feature", "stranger/app"))
            .await
            .unwrap();
        assert!(
            said["ignored"].as_str().unwrap().contains("forks"),
            "{said}"
        );
        assert!(tell(notice("opened", 7, "--upload-pack=x", "me/app"))
            .await
            .is_err());
        assert!(tell(b"{}".to_vec()).await.is_err());
        assert!(tell(b"not json".to_vec()).await.is_err());
        let said = tell(notice("labeled", 7, "feature", "me/app"))
            .await
            .unwrap();
        assert!(said["ignored"].is_string(), "{said}");
        assert_eq!(envs(), ["production"]);

        // Opened: an environment of its own, production's variables, and a
        // build of the request's branch, not the default one.
        let said = tell(notice("opened", 7, "feature", "me/app"))
            .await
            .unwrap();
        assert_eq!(said["preview"], "pr-7", "{said}");
        assert!(
            said["url"].as_str().unwrap().contains("web.pr-7.auto."),
            "{said}"
        );
        assert_eq!(envs(), ["pr-7", "production"]);
        let preview = st.db.environment(&project.id, "pr-7").unwrap().unwrap();
        assert_eq!(
            st.db.variables(&svc.id, &preview.id).unwrap()["API_KEY"],
            "k-123"
        );
        let refers = crate::model::VariablesUpdate {
            set: [
                ("A".to_string(), "<${{shared.API_KEY}}>".to_string()),
                (
                    "C".to_string(),
                    "${{A}} ${{RAILWAY_PRIVATE_DOMAIN}}:${{PORT}}".to_string(),
                ),
                (
                    "B".to_string(),
                    "${{shared.NONE}}${{none.API_KEY}}".to_string(),
                ),
            ]
            .into(),
            ..Default::default()
        };
        st.db
            .update_variables(&svc.id, &preview.id, &refers)
            .unwrap();
        let env = resolve_env(&st, &svc, &project, &preview, 1).unwrap();
        let value = |key: &str| env.iter().find(|(k, _)| k == key).unwrap().1.clone();
        assert_eq!(value("A"), "<k-123>", "shared variables come along");
        assert_eq!(value("B"), "${{shared.NONE}}${{none.API_KEY}}");
        assert_eq!(value("C"), "<k-123> web:1");
        // The cache comes along, with its variables, and so do the app from
        // the other repository and the uploaded one that runs an image; the
        // one that runs in a folder would share it with production.
        assert_eq!(
            st.db.previews_in(&preview.id).unwrap().len(),
            4,
            "the app, the cache, the other app and the uploaded one"
        );
        let came = settled(&st, &shared.id, &preview.id).await;
        assert_eq!((came.len(), came[0].source.as_str()), (1, "redeploy"));
        assert_eq!(came[0].artifact.as_deref(), Some(build.as_str()));
        let came = settled(&st, &other.id, &preview.id).await;
        assert_eq!((came.len(), came[0].source.as_str()), (1, "repo"));
        let other_log = std::fs::read_to_string(st.log_path(&came[0].id)).unwrap();
        let usual = format!("==> Commit {}", &usual[..12]);
        assert!(other_log.contains(&usual), "{other_log}");
        assert!(st
            .db
            .deployment_ids_in(&uploaded.id, &preview.id)
            .unwrap()
            .is_empty());
        assert_eq!(
            st.db.preview_branch(&cache.id, &preview.id).unwrap(),
            Some(String::new())
        );
        assert_eq!(
            st.db.variables(&cache.id, &preview.id).unwrap()["MAXMEMORY"],
            "64mb"
        );
        let came = settled(&st, &cache.id, &preview.id).await;
        assert_eq!((came.len(), came[0].source.as_str()), (1, "image"));
        let cache_log = st.log_path(&came[0].id);
        let built = settled(&st, &svc.id, &preview.id).await;
        assert_eq!(built.len(), 1);
        let log_path = st.log_path(&built[0].id);
        let log = std::fs::read_to_string(&log_path).unwrap();
        assert!(
            log.contains(&format!("==> Commit {}", &feature[..12])),
            "{log}"
        );
        assert!(st.db.deployments(&svc.id, &prod.id, 5).unwrap().is_empty());

        // Pushed to: built again in the same place.
        tell(notice("synchronize", 7, "feature", "me/app"))
            .await
            .unwrap();
        assert_eq!(settled(&st, &svc.id, &preview.id).await.len(), 2);
        assert_eq!(envs(), ["pr-7", "production"]);
        assert_eq!(
            st.db
                .deployment_ids_in(&cache.id, &preview.id)
                .unwrap()
                .len(),
            1,
            "a push builds the app again, and leaves the cache running"
        );

        // An environment somebody made by hand is not a preview to remove.
        st.db.create_environment(&project.id, "pr-9").unwrap();
        let said = tell(notice("closed", 9, "feature", "me/app"))
            .await
            .unwrap();
        assert!(said["ignored"].is_string(), "{said}");
        let said = tell(notice("closed", 8, "feature", "me/app"))
            .await
            .unwrap();
        assert!(said["ignored"].is_string(), "{said}");
        assert_eq!(envs(), ["pr-7", "pr-9", "production"]);

        // Closed: the preview, its logs and its variables are gone, and so is
        // what was deployed to it by hand; production is untouched.
        let by_hand = st
            .db
            .create_deployment(&uploaded.id, &preview.id, "upload", None)
            .unwrap();
        st.db.set_status(&by_hand.id, "active", None).unwrap();
        let said = tell(notice("closed", 7, "feature", "me/app"))
            .await
            .unwrap();
        assert_eq!(said["removed"], "pr-7", "{said}");
        assert_eq!(envs(), ["pr-9", "production"]);
        assert!(!log_path.exists());
        assert!(!cache_log.exists(), "what came along goes too");
        assert!(st.db.deployment(&by_hand.id).unwrap().is_none());
        assert!(st.db.previews_in(&preview.id).unwrap().is_empty());
        assert!(st
            .db
            .deployment_ids_in(&cache.id, &preview.id)
            .unwrap()
            .is_empty());
        assert_eq!(
            st.db.variables(&cache.id, &prod.id).unwrap()["MAXMEMORY"],
            "64mb"
        );
        assert!(st
            .db
            .deployment_ids_in(&svc.id, &preview.id)
            .unwrap()
            .is_empty());
        assert_eq!(
            st.db.variables(&svc.id, &prod.id).unwrap()["API_KEY"],
            "k-123"
        );

        // The same from GitLab, from open to merged.
        for (action, key) in [("open", "preview"), ("merge", "removed")] {
            let body = json!({ "object_attributes": {
                "iid": 12, "action": action, "source_branch": "feature",
                "source_project_id": 2, "target_project_id": 2
            }});
            let body = serde_json::to_vec(&body).unwrap();
            let said = preview_event(&st, &svc.id, &body, PullRequest::from_gitlab).await;
            let said = said.map_err(|e| e.1).unwrap();
            assert_eq!(said[key], "pr-12", "{said}");
            assert_eq!(envs().contains(&"pr-12".to_string()), action == "open");
        }

        // A project holds only so many previews.
        for n in 100..119 {
            st.db
                .create_environment(&project.id, &format!("pr-{n}"))
                .unwrap();
        }
        let (status, why) = tell(notice("opened", 7, "feature", "me/app"))
            .await
            .unwrap_err();
        assert_eq!(status, axum::http::StatusCode::CONFLICT);
        assert!(why.contains("20 previews"), "{why}");
    }

    #[tokio::test]
    async fn a_new_commit_is_deployed_and_an_old_one_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        // Nothing freeway knows how to run: the deploy fails after the clone,
        // which is all this test needs.
        std::fs::write(repo.join("notes.txt"), "one").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-q", "-m", "one"]);
        let head = |repo: &Path| {
            let out = std::process::Command::new("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(repo)
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        let first = head(&repo);
        assert_eq!(
            remote_head(repo.to_str().unwrap(), None).await,
            Some(first.clone())
        );
        assert_eq!(
            remote_head(repo.to_str().unwrap(), Some("no-such-branch")).await,
            None
        );
        assert_eq!(
            remote_head(dir.path().join("nowhere").to_str().unwrap(), None).await,
            None
        );

        let data = dir.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let st = crate::server::testing::state(&data);
        let project = st.db.create_project("auto").unwrap();
        let env = match st.db.environments(&project.id).unwrap().into_iter().next() {
            Some(env) => env,
            None => st.db.create_environment(&project.id, "production").unwrap(),
        };
        let mut svc = repo_service(repo.to_str().unwrap(), None);
        svc.project_id = project.id.clone();
        st.db.insert_service(&svc).unwrap();

        // Never deployed: the check does not start the first deploy by itself.
        assert_eq!(poll_repos(&st).await, 0);

        // The owner deploys. The commit is noted even though the build fails.
        crate::server::api::start_deployment(&st, &svc, &env, "repo", None, None)
            .map_err(|e| format!("{e:?}"))
            .unwrap();
        let all = settled(&st, &svc.id, &env.id).await;
        assert_eq!(all.len(), 1);
        assert_eq!(
            st.db.repo_head(&svc.id, &env.id).unwrap(),
            Some(first.clone())
        );
        let log = std::fs::read_to_string(st.log_path(&all[0].id)).unwrap();
        assert!(
            log.contains(&format!("==> Commit {}", &first[..12])),
            "{log}"
        );

        // Nothing new: nothing happens, however often it is checked.
        assert_eq!(poll_repos(&st).await, 0);
        assert_eq!(poll_repos(&st).await, 0);

        // A new commit is deployed, once.
        std::fs::write(repo.join("notes.txt"), "two").unwrap();
        git(&repo, &["commit", "-q", "-am", "two"]);
        let second = head(&repo);
        assert_ne!(first, second);
        assert_eq!(poll_repos(&st).await, 1);
        let all = settled(&st, &svc.id, &env.id).await;
        assert_eq!(all.len(), 2);
        assert!(all.iter().all(|d| d.source == "repo"));
        assert_eq!(st.db.repo_head(&svc.id, &env.id).unwrap(), Some(second));
        assert_eq!(poll_repos(&st).await, 0);

        // The app now says which paths matter. The commit that says so is
        // itself deployed (the rule comes from the build before it).
        std::fs::write(
            repo.join("railway.toml"),
            "[build]\nwatchPatterns = [\"src/**\", \"railway.toml\"]\n",
        )
        .unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-q", "-m", "watch"]);
        assert_eq!(poll_repos(&st).await, 1);
        assert_eq!(settled(&st, &svc.id, &env.id).await.len(), 3);
        assert_eq!(
            st.db.repo_watch(&svc.id, &env.id).unwrap(),
            ["src/**", "railway.toml"]
        );

        // A commit that changes nothing watched is noted but not deployed...
        std::fs::write(repo.join("notes.txt"), "three").unwrap();
        git(&repo, &["commit", "-q", "-am", "docs only"]);
        let docs_only = head(&repo);
        assert_eq!(
            changed_paths(&st, repo.to_str().unwrap(), &first, &docs_only).await,
            Some(vec!["notes.txt".to_string(), "railway.toml".to_string()])
        );
        assert_eq!(poll_repos(&st).await, 0);
        assert_eq!(settled(&st, &svc.id, &env.id).await.len(), 3);
        assert_eq!(st.db.repo_head(&svc.id, &env.id).unwrap(), Some(docs_only));
        assert_eq!(poll_repos(&st).await, 0);

        // ...and one that changes a watched path is.
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(repo.join("src/app.py"), "print(1)").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-q", "-m", "code"]);
        assert_eq!(poll_repos(&st).await, 1);
        assert_eq!(settled(&st, &svc.id, &env.id).await.len(), 4);
        assert_eq!(
            changed_paths(&st, repo.to_str().unwrap(), "zz", "yy").await,
            None
        );
        let leftovers = std::fs::read_dir(data.join("builds"))
            .unwrap()
            .filter(|e| {
                e.as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .ends_with(".diff")
            })
            .count();
        assert_eq!(
            leftovers, 0,
            "a folder used for comparing commits was left behind"
        );

        // A push notice checks that one service at once.
        assert!(!check_service(&st, &svc.id).await, "nothing new");
        std::fs::write(repo.join("src/app.py"), "print(2)").unwrap();
        git(&repo, &["commit", "-q", "-am", "more code"]);
        assert!(check_service(&st, &svc.id).await);
        assert_eq!(settled(&st, &svc.id, &env.id).await.len(), 5);
        assert!(!check_service(&st, "no-such-service").await);

        // Turned off for this service, neither way of noticing deploys it.
        // Turned on again, what was pushed meanwhile is deployed.
        std::fs::write(repo.join("src/app.py"), "print(3)").unwrap();
        git(&repo, &["commit", "-q", "-am", "while off"]);
        let mut off = st.db.service(&svc.id).unwrap().unwrap();
        off.deploy_on_push = Some(false);
        st.db.update_service(&off).unwrap();
        assert_eq!(poll_repos(&st).await, 0);
        assert!(!check_service(&st, &svc.id).await);
        assert_eq!(settled(&st, &svc.id, &env.id).await.len(), 5);
        off.deploy_on_push = None;
        st.db.update_service(&off).unwrap();
        assert_eq!(poll_repos(&st).await, 1);
        assert_eq!(settled(&st, &svc.id, &env.id).await.len(), 6);

        // Another environment, built from the same branch: a push does not
        // deploy it, also when it was deployed by hand.
        let staging = st.db.create_environment(&project.id, "staging").unwrap();
        crate::server::api::start_deployment(&st, &svc, &staging, "repo", None, None)
            .map_err(|e| format!("{e:?}"))
            .unwrap();
        assert_eq!(settled(&st, &svc.id, &staging.id).await.len(), 1);
        std::fs::write(repo.join("src/app.py"), "print(4)").unwrap();
        git(&repo, &["commit", "-q", "-am", "for production"]);
        assert_eq!(poll_repos(&st).await, 1);
        assert_eq!(settled(&st, &svc.id, &env.id).await.len(), 7);
        assert_eq!(settled(&st, &svc.id, &staging.id).await.len(), 1);

        // With a branch of its own it follows that one, and production does
        // not. What is on the branch already is deployed first.
        let main = head(&repo);
        git(&repo, &["checkout", "-q", "-b", "develop"]);
        std::fs::write(repo.join("src/app.py"), "print(5)").unwrap();
        git(&repo, &["commit", "-q", "-am", "for staging"]);
        let develop = head(&repo);
        git(&repo, &["checkout", "-q", "-"]);
        set_branch(&st, &svc, &staging, Some("develop")).unwrap();
        assert_eq!(poll_repos(&st).await, 1);
        let there = settled(&st, &svc.id, &staging.id).await;
        assert_eq!(there.len(), 2);
        let log = std::fs::read_to_string(st.log_path(&there[0].id)).unwrap();
        assert!(log.contains("(branch develop)"), "{log}");
        assert_eq!(
            st.db.repo_head(&svc.id, &staging.id).unwrap(),
            Some(develop)
        );
        assert_eq!(st.db.repo_head(&svc.id, &env.id).unwrap(), Some(main));
        assert_eq!(poll_repos(&st).await, 0);
        // A preview has its own branch and is not among them.
        let pr = st.db.create_environment(&project.id, "pr-1").unwrap();
        st.db.set_preview(&svc.id, &pr.id, "topic", 1).unwrap();
        let said = |svc: &Service| -> Vec<_> {
            let all = branches(&st, svc).unwrap().into_iter();
            all.map(|(_, b)| (b.environment, b.branch, b.follows))
                .collect()
        };
        let develop = Some("develop".to_string());
        assert_eq!(
            said(&svc),
            [
                ("production".to_string(), None, true),
                ("staging".to_string(), develop.clone(), true)
            ]
        );
        off.deploy_on_push = Some(false);
        assert!(said(&off).iter().all(|b| !b.2));

        // In production it is the service's own branch. Undone, staging is
        // built from that too, and follows nothing.
        set_branch(&st, &svc, &env, develop.as_deref()).unwrap();
        let svc = st.db.service(&svc.id).unwrap().unwrap();
        assert_eq!(svc.branch, develop);
        set_branch(&st, &svc, &staging, None).unwrap();
        assert_eq!(said(&svc)[1], ("staging".to_string(), develop, false));

        // Production now follows develop, so what is there is deployed to it.
        assert_eq!(poll_repos(&st).await, 1);
        assert_eq!(settled(&st, &svc.id, &env.id).await.len(), 8);
        assert_eq!(settled(&st, &svc.id, &staging.id).await.len(), 2);

        // A service without a repository is never touched.
        let mut plain = repo_service("unused", None);
        plain.project_id = project.id.clone();
        plain.name = "plain".into();
        plain.repo = None;
        st.db.insert_service(&plain).unwrap();
        assert_eq!(poll_repos(&st).await, 0);
    }

    #[tokio::test]
    async fn a_repository_is_cloned_without_its_history() {
        let dir = tempfile::tempdir().unwrap();
        let st = crate::server::testing::state(&dir.path().join("data"));
        let origin = dir.path().join("origin");
        std::fs::create_dir_all(&origin).unwrap();
        git(&origin, &["init", "-q"]);
        std::fs::write(origin.join("index.html"), "on main").unwrap();
        git(&origin, &["add", "."]);
        git(&origin, &["commit", "-q", "-m", "one"]);
        git(&origin, &["checkout", "-q", "-b", "next"]);
        std::fs::write(origin.join("index.html"), "on next").unwrap();
        git(&origin, &["commit", "-q", "-am", "two"]);
        git(&origin, &["checkout", "-q", "main"]);
        let url = origin.to_str().unwrap();
        let log = dir.path().join("d.log");

        let dst = dir.path().join("a");
        clone_repo(&st, &repo_service(url, None), &dst, &log)
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(dst.join("index.html")).unwrap(),
            "on main"
        );
        assert!(
            !dst.join(".git").exists(),
            "the history must not be kept in the build"
        );

        let dst = dir.path().join("b");
        clone_repo(&st, &repo_service(url, Some("next")), &dst, &log)
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(dst.join("index.html")).unwrap(),
            "on next"
        );

        // A branch or a repository that does not exist fails, with git's words in the log.
        let err = clone_repo(
            &st,
            &repo_service(url, Some("nope")),
            &dir.path().join("c"),
            &log,
        )
        .await
        .unwrap_err();
        assert!(err.contains("git clone failed"), "{err}");
        let missing = dir.path().join("no-such-repo");
        assert!(clone_repo(
            &st,
            &repo_service(missing.to_str().unwrap(), None),
            &dir.path().join("d"),
            &log
        )
        .await
        .is_err());
        assert!(std::fs::read_to_string(&log)
            .unwrap()
            .to_lowercase()
            .contains("nope"));

        let mut no_repo = repo_service(url, None);
        no_repo.repo = None;
        assert!(clone_repo(&st, &no_repo, &dir.path().join("e"), &log)
            .await
            .is_err());
    }

    fn tarball(
        dir: &Path,
        build: impl FnOnce(&mut tar::Builder<flate2::write::GzEncoder<std::fs::File>>),
    ) -> PathBuf {
        let path = dir.join("up.tgz");
        let gz = flate2::write::GzEncoder::new(
            std::fs::File::create(&path).unwrap(),
            flate2::Compression::fast(),
        );
        let mut b = tar::Builder::new(gz);
        build(&mut b);
        b.into_inner().unwrap().finish().unwrap().flush().unwrap();
        path
    }

    fn add(
        b: &mut tar::Builder<flate2::write::GzEncoder<std::fs::File>>,
        name: &[u8],
        kind: tar::EntryType,
        body: &[u8],
    ) {
        let mut h = tar::Header::new_gnu();
        // Written raw, so the test can use names the builder itself would refuse.
        h.as_old_mut().name[..name.len()].copy_from_slice(name);
        h.set_entry_type(kind);
        h.set_size(body.len() as u64);
        h.set_mode(0o644);
        if kind == tar::EntryType::Symlink {
            h.set_link_name("/etc/passwd").unwrap();
        }
        h.set_cksum();
        b.append(&h, body).unwrap();
    }

    #[test]
    fn an_app_that_keeps_exiting_is_given_up_on() {
        let mut r = Restarts::default();
        let t = std::time::Instant::now();
        let waits: Vec<u64> = (0..MAX_RESTARTS)
            .map(|i| {
                let (wait, attempt) = r.next("a", t).expect("an attempt is left");
                assert_eq!(attempt, i + 1);
                wait.as_secs()
            })
            .collect();
        assert_eq!(waits, [1, 2, 4, 8, 16]);
        assert!(r.next("a", t).is_none(), "the sixth exit in a row gives up");
        // Another app is counted on its own.
        assert_eq!(r.next("b", t).unwrap().1, 1);
        // An app that then stayed up for a while starts from the first attempt.
        assert_eq!(r.next("b", t + Duration::from_secs(1)).unwrap().1, 2);
        let later = t + Duration::from_secs(1) + RESTART_RESET;
        assert_eq!(r.next("b", later).unwrap(), (Duration::from_secs(1), 1));
        assert_eq!(r.seen.len(), 1, "quiet apps are forgotten");
    }

    #[test]
    fn a_character_cut_in_half_waits_for_its_rest() {
        let mut held = b"caf\xc3".to_vec();
        assert_eq!(whole_characters(&mut held), "caf");
        held.extend_from_slice(b"\xa9!");
        assert_eq!(whole_characters(&mut held), "\u{e9}!");
        // What will never be one is not held back.
        held.extend_from_slice(b"a\xffb");
        assert_eq!(whole_characters(&mut held), "a\u{fffd}b");
        assert!(held.is_empty());
    }

    #[test]
    fn one_folder_of_the_source_can_be_the_app() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("abc");
        std::fs::create_dir_all(src.join("apps/web")).unwrap();
        std::fs::write(src.join("apps/web/index.html"), "web").unwrap();
        std::fs::write(src.join("index.html"), "top").unwrap();
        let missing = keep_only(&src, "apps/api").unwrap_err();
        assert!(missing.contains("no folder apps/api"), "{missing}");
        keep_only(&src, "apps/web").unwrap();
        assert_eq!(
            std::fs::read_to_string(src.join("index.html")).unwrap(),
            "web"
        );
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 1);

        let watch = watched(&[], Some("apps/web"));
        let touches = |path: &str| crate::appconfig::touches_watched(&watch, &[path.into()]);
        assert!(touches("apps/web/a/b.js"));
        assert!(!touches("apps/website/b.js") && !touches("README.md"));
        assert_eq!(watched(&["src/**".into()], Some("a")), ["src/**"]);
        assert!(watched(&[], None).is_empty());
    }

    #[test]
    fn extract_keeps_files_inside_the_target() {
        let tmp = tempfile::tempdir().unwrap();
        let t = tarball(tmp.path(), |b| {
            add(b, b"ok/index.html", tar::EntryType::Regular, b"hi");
            add(b, b"../escaped.txt", tar::EntryType::Regular, b"bad");
            add(b, b"link", tar::EntryType::Symlink, b"");
        });
        let dst = tmp.path().join("out");
        // An entry that points outside is either skipped or refused; it is never written.
        let _ = extract(&t, &dst);
        assert!(!tmp.path().join("escaped.txt").exists());
        assert!(!dst.join("link").exists());
    }

    #[test]
    fn extract_unpacks_a_normal_upload() {
        let tmp = tempfile::tempdir().unwrap();
        let t = tarball(tmp.path(), |b| {
            add(b, b"a/b.txt", tar::EntryType::Regular, b"hello")
        });
        let dst = tmp.path().join("out");
        extract(&t, &dst).unwrap();
        assert_eq!(
            std::fs::read_to_string(dst.join("a/b.txt")).unwrap(),
            "hello"
        );
    }

    #[test]
    fn extract_enforces_its_limits() {
        let tmp = tempfile::tempdir().unwrap();
        let t = tarball(tmp.path(), |b| {
            for name in [&b"a"[..], b"b", b"c"] {
                add(b, name, tar::EntryType::Regular, b"12345");
            }
        });
        assert!(extract_limited(&t, &tmp.path().join("ok"), 15, 3).is_ok());
        let too_big = extract_limited(&t, &tmp.path().join("big"), 14, 3).unwrap_err();
        assert!(too_big.contains("unpacks to more than"), "{too_big}");
        let too_many = extract_limited(&t, &tmp.path().join("many"), 15, 2).unwrap_err();
        assert!(too_many.contains("more than 2 files"), "{too_many}");
        // Empty entries count toward the entry limit even though they hold no bytes.
        let empties = tarball(tmp.path(), |b| {
            for name in [&b"x"[..], b"y", b"z"] {
                add(b, name, tar::EntryType::Regular, b"");
            }
        });
        assert!(extract_limited(&empties, &tmp.path().join("e"), 0, 2).is_err());
        assert!(extract(&tmp.path().join("missing.tgz"), &tmp.path().join("m")).is_err());
    }

    #[test]
    fn extract_rejects_garbage() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("junk.tgz");
        std::fs::write(&p, b"this is not a tarball").unwrap();
        assert!(extract(&p, &tmp.path().join("out")).is_err());
    }
}
