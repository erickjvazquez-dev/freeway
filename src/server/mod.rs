//! The freeway server: API and dashboard on one port, the reverse proxy that
//! serves deployed apps on another.

pub mod acme;
pub mod alerts;
pub mod api;
pub mod backup;
pub mod copies;
pub mod cron;
pub mod db;
pub mod deploy;
pub mod disk;
pub mod engine;
#[cfg(windows)]
mod job;
pub mod limits;
pub mod listen;
pub mod metrics;
mod procs;
pub mod proxy;
pub mod pty;
pub mod requests;
pub mod runtime;
pub mod secrets;
pub mod sleep;
pub mod tcp;
pub mod tls;

use crate::model::{Environment, Project, ServerInfo, Service};
use db::Db;
use runtime::Runtime;
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{Arc, Mutex, RwLock},
};

#[derive(Clone, Debug)]
pub struct Config {
    pub data_dir: PathBuf,
    pub api_addr: String,
    /// The name the API and dashboard are also served at, next to the apps.
    pub api_domain: Option<String>,
    pub proxy_addr: String,
    /// Apps get `<service>.<project>.<base_domain>`.
    pub base_domain: String,
    /// `auto`, `docker` or `process`.
    pub runtime: String,
    pub container_cli: String,
    pub health_timeout_secs: u64,
    pub max_upload_mb: usize,
    /// The most program output stored per deployment.
    pub max_log_bytes: u64,
    /// Seconds a client has to send a complete request head.
    pub header_timeout_secs: u64,
    /// Open connections allowed per listener.
    pub max_connections: usize,
    /// Serve plain HTTP as it is, even for names that have a certificate.
    pub keep_http: bool,
    /// The ACME directory certificates are got from, if any.
    pub acme: Option<String>,
    /// A contact address given to the certificate authority.
    pub acme_email: Option<String>,
    /// A root certificate to trust when talking to the certificate authority
    /// (for a private one).
    pub acme_ca_file: Option<PathBuf>,
    /// Address that serves the apps over HTTPS, if any.
    pub tls_addr: Option<String>,
    /// Seconds between checks of repositories for new commits; 0 for never.
    pub repo_poll_secs: u64,
    /// What the container engine's build cache is kept under; 0 for no limit.
    pub build_cache_gb: u64,
    /// A folder that gets a copy of every backup and of the database.
    pub copy_backups_to: Option<PathBuf>,
    /// Proxies in front of freeway whose `X-Forwarded-*` headers are believed.
    pub trusted_proxies: Vec<std::net::IpAddr>,
    /// Shut down when standard input closes. For supervisors and tests that
    /// hold a pipe to the server and want a clean stop without signals.
    pub stop_on_stdin_close: bool,
}

/// How long an app may send nothing in the middle of a response.
pub const UPSTREAM_IDLE: std::time::Duration = std::time::Duration::from_secs(300);

pub struct AppState {
    pub cfg: Config,
    pub db: Db,
    pub runtime: Runtime,
    pub proxy_port: u16,
    /// Hostname to the local port of the deployment that serves it.
    pub routes: RwLock<HashMap<String, u16>>,
    /// The routes could not be read from the database and are older than it.
    pub routes_stale: std::sync::atomic::AtomicBool,
    /// For a deployment that runs as several copies: its first port (the one
    /// in `routes`) to all of them. Changed only while `routes` is held.
    pub pools: RwLock<HashMap<u16, Arc<Pool>>>,
    pub http: reqwest::Client,
    /// The client alerts are sent with.
    pub alerts: reqwest::Client,
    /// The client the proxy forwards ordinary requests with.
    pub upstream: proxy::Upstream,
    /// The certificates served over HTTPS and the port they are served on,
    /// once that listener is up.
    pub tls: std::sync::OnceLock<(Arc<tls::CertStore>, u16)>,
    /// Answers to the certificate authority's checks in progress, by token.
    pub challenges: Mutex<HashMap<String, String>>,
    /// Failed logins per client address.
    pub logins: api::LoginLimiter,
    /// Open shells by their session: where what is typed into each goes.
    pub shells: Mutex<HashMap<String, tokio::sync::mpsc::Sender<Vec<u8>>>>,
    /// Those that have a terminal: where its size goes.
    pub sizes: Mutex<HashMap<String, tokio::sync::watch::Sender<engine::Size>>>,
    /// Hostname to the deployment that is asleep behind it. Changed only
    /// while `routes` is held.
    pub sleeping: RwLock<HashMap<String, String>>,
    /// Deployments being stopped to sleep, each with what a request that
    /// comes for it meanwhile sets off.
    pub dozing: Mutex<HashMap<String, Arc<tokio::sync::Notify>>>,
    /// When each deployment last had a request.
    pub activity: Arc<sleep::Activity>,
    /// What the proxy has counted for each service and not yet stored.
    /// Refreshed while `routes` is held.
    pub tallies: RwLock<requests::Tallies>,
    /// Services and environments being deleted. Their deployments are cut
    /// short on purpose, which is nothing to raise an alert about.
    leaving: Mutex<HashSet<String>>,
    /// Replaced versions that are finishing their requests: the id each runs
    /// under, with its service and environment.
    pub retiring: Mutex<HashMap<String, (String, String)>>,
    /// One lock per service and environment, so its deployments run one at a time.
    locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

/// Marks a service or environment as being deleted until it is dropped.
pub struct Leaving<'a>(&'a AppState, String);

impl Drop for Leaving<'_> {
    fn drop(&mut self) {
        let mut all = self.0.leaving.lock().unwrap_or_else(|e| e.into_inner());
        all.remove(&self.1);
    }
}

pub fn hash_token(token: &str) -> String {
    Sha256::digest(token.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

impl AppState {
    pub fn new(cfg: Config, db: Db, runtime: Runtime, proxy_port: u16) -> reqwest::Result<Self> {
        Ok(AppState {
            runtime,
            db,
            proxy_port,
            routes: RwLock::default(),
            routes_stale: Default::default(),
            pools: RwLock::default(),
            http: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(std::time::Duration::from_secs(5))
                // An app that goes silent mid-response does not hold a connection for ever.
                .read_timeout(UPSTREAM_IDLE)
                // Apps are on loopback. A proxy set in the environment
                // (HTTP_PROXY) must never be put between freeway and them.
                .no_proxy()
                .build()?,
            leaving: Mutex::default(),
            retiring: Mutex::default(),
            locks: Mutex::default(),
            shells: Mutex::default(),
            sizes: Mutex::default(),
            sleeping: RwLock::default(),
            dozing: Mutex::default(),
            activity: Arc::default(),
            tallies: RwLock::default(),
            challenges: Mutex::default(),
            tls: std::sync::OnceLock::new(),
            upstream: proxy::upstream_client(),
            logins: api::LoginLimiter::default(),
            alerts: alerts::client()?,
            cfg,
        })
    }

    pub fn leaving(&self, id: &str) -> Leaving<'_> {
        let mut all = self.leaving.lock().unwrap_or_else(|e| e.into_inner());
        all.insert(id.to_string());
        Leaving(self, id.to_string())
    }

    pub fn is_leaving(&self, id: &str) -> bool {
        let all = self.leaving.lock().unwrap_or_else(|e| e.into_inner());
        all.contains(id)
    }

    pub fn log_path(&self, dep_id: &str) -> PathBuf {
        self.cfg.data_dir.join("logs").join(format!("{dep_id}.log"))
    }

    /// Where the settings read from an app's own files are kept, by the id
    /// of the deployment that built it.
    /// The volume a service uses in an environment.
    pub fn volume_of(
        &self,
        service_id: &str,
        env: &crate::model::Environment,
    ) -> Result<String, String> {
        let [first, second] = runtime::volume_names(service_id, &env.name);
        match self.db.uses_second_volume(service_id, &env.id) {
            Ok(true) => Ok(second),
            Ok(false) => Ok(first),
            // Never a guess: the other one has other data.
            Err(e) => Err(e.to_string()),
        }
    }

    pub fn derived_path(&self, build_id: &str) -> PathBuf {
        self.cfg
            .data_dir
            .join("logs")
            .join(format!("{build_id}.settings.json"))
    }

    /// The settings an artifact's app carries in its own files. An artifact
    /// is a build id, or an image tag that ends in one.
    pub fn derived(&self, artifact: &str) -> crate::appconfig::Derived {
        let build_id = artifact.rsplit(':').next().unwrap_or(artifact);
        // Ids are plain; anything else (an image from a registry) has none.
        if build_id.is_empty() || !build_id.chars().all(|c| c.is_ascii_alphanumeric()) {
            return Default::default();
        }
        std::fs::read_to_string(self.derived_path(build_id))
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    pub fn build_dir(&self, build_id: &str) -> PathBuf {
        self.cfg.data_dir.join("builds").join(build_id)
    }

    pub fn deploy_lock(&self, service_id: &str, env_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.locks
            .lock()
            .unwrap()
            .entry(format!("{service_id}/{env_id}"))
            .or_default()
            .clone()
    }

    /// The hostname freeway gives a service without any setup. Names cannot
    /// contain dots, so two services can never end up with the same address.
    pub fn default_host(&self, svc: &Service, proj: &Project, env: &Environment) -> String {
        if env.name == "production" {
            format!("{}.{}.{}", svc.name, proj.name, self.cfg.base_domain)
        } else {
            format!(
                "{}.{}.{}.{}",
                svc.name, env.name, proj.name, self.cfg.base_domain
            )
        }
    }

    /// The HTTPS address of a host, if there is a certificate for it.
    pub fn secure_url(&self, host: &str) -> Option<String> {
        let (certs, port) = self.tls.get()?;
        certs.find(host)?;
        Some(if *port == 443 {
            format!("https://{host}")
        } else {
            format!("https://{host}:{port}")
        })
    }

    pub fn public_url(&self, host: &str) -> String {
        if let Some(secure) = self.secure_url(host) {
            return secure;
        }
        if self.proxy_port == 80 {
            format!("http://{host}")
        } else {
            format!("http://{host}:{}", self.proxy_port)
        }
    }

    /// Recompute the proxy's routing table from the active deployments.
    /// Work out the routing table again from the database.
    pub fn rebuild_routes(&self) {
        // Held while reading the database, so two rebuilds at once cannot
        // leave the older answer in place.
        let mut routes = self.routes.write().unwrap();
        self.set_routes(&mut routes);
    }

    fn set_routes(&self, routes: &mut HashMap<String, u16>) {
        let mut table = self.route_table();
        for _ in 0..3 {
            if table.is_ok() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
            table = self.route_table();
        }
        let failed = table.is_err();
        self.routes_stale
            .store(failed, std::sync::atomic::Ordering::Relaxed);
        let table = match table {
            Ok(table) => table,
            // A failed read is not an empty answer: what is routed stays so.
            Err(e) => {
                crate::warn!("the routes could not be read and stay as they were for now: {e}");
                return;
            }
        };
        *routes = table.routes;
        *self.pools.write().unwrap() = table.pools;
        *self.sleeping.write().unwrap() = table.sleeping;
        self.tallies.write().unwrap().refresh(table.owners);
    }

    /// Read the routes again if that failed the last time.
    pub fn refresh_stale_routes(&self) {
        if self.routes_stale.load(std::sync::atomic::Ordering::Relaxed) {
            self.rebuild_routes();
        }
    }

    /// Make a deployment the active one and retire the ones it replaces, as a
    /// single step for anyone asking the proxy: no request can see the new
    /// status and still be sent to the old version.
    pub fn go_live(
        &self,
        dep_id: &str,
        replaced: &[crate::model::Deployment],
    ) -> rusqlite::Result<()> {
        let mut routes = self.routes.write().unwrap();
        let changed = self.db.set_status(dep_id, "active", None).and_then(|_| {
            replaced
                .iter()
                .try_for_each(|old| self.db.set_status(&old.id, "removed", None))
        });
        self.set_routes(&mut routes);
        changed
    }

    fn route_table(&self) -> rusqlite::Result<RouteTable> {
        let mut table = HashMap::new();
        let mut pools = HashMap::new();
        let mut sleeping = HashMap::new();
        let mut owners = HashMap::new();
        for dep in self.db.deployments_with_status(&["active", "asleep"])? {
            let Some(port) = dep.host_port else { continue };
            let Some(svc) = self.db.service(&dep.service_id)? else {
                continue;
            };
            if svc.is_worker() {
                continue;
            }
            let Some(proj) = self.db.project(&svc.project_id)? else {
                continue;
            };
            let Some(env) = self.db.environment_by_id(&dep.environment_id)? else {
                continue;
            };
            let mut hosts = vec![self.default_host(&svc, &proj, &env)];
            let domains = self.db.domains(&svc.id, &env.id)?;
            hosts.extend(domains.into_iter().map(|d| d.host));
            // Asleep or not, what is asked of these addresses is this service's.
            for host in &hosts {
                owners.insert(host.clone(), (svc.id.clone(), env.id.clone()));
            }
            if dep.status == "asleep" {
                // Its addresses are remembered: a request to one wakes it.
                for host in hosts {
                    sleeping.insert(host, dep.id.clone());
                }
                continue;
            }
            let copies = self.db.copies(&dep.id)?;
            // The first port may also be a copy's, once that copy has taken
            // over from a first one that kept stopping; counted once.
            let mut ports = vec![port];
            for (_, p) in copies {
                if !ports.contains(&p) {
                    ports.push(p);
                }
            }
            if ports.len() > 1 {
                pools.insert(port, Arc::new(Pool::new(ports)));
            }
            for host in hosts {
                table.insert(host, port);
            }
        }
        Ok(RouteTable {
            routes: table,
            pools,
            sleeping,
            owners,
        })
    }
}

/// What the database says about where requests go, worked out in one pass.
struct RouteTable {
    routes: HashMap<String, u16>,
    pools: HashMap<u16, Arc<Pool>>,
    sleeping: HashMap<String, String>,
    /// Hostname to the service and environment it belongs to.
    owners: HashMap<String, (String, String)>,
}

/// The local ports of a deployment's copies, handed out in turn.
pub struct Pool {
    ports: Vec<u16>,
    turn: std::sync::atomic::AtomicUsize,
    /// When each port last accepted a connection, in milliseconds since
    /// `born` plus one; zero for never, or not since it last failed.
    seen: Vec<std::sync::atomic::AtomicU64>,
    born: std::time::Instant,
}

/// How long a copy that accepted a connection is trusted to still be up.
/// Checking before every request costs more than the request itself.
const TRUSTED_FOR_MS: u64 = 1000;

impl Pool {
    pub fn new(ports: Vec<u16>) -> Self {
        Pool {
            seen: ports.iter().map(|_| Default::default()).collect(),
            ports,
            turn: Default::default(),
            born: std::time::Instant::now(),
        }
    }

    fn slot(&self, port: u16) -> Option<&std::sync::atomic::AtomicU64> {
        let at = self.ports.iter().position(|p| *p == port)?;
        self.seen.get(at)
    }

    /// True if the port accepted a connection within the last second.
    pub fn trusted(&self, port: u16) -> bool {
        let now = self.born.elapsed().as_millis() as u64 + 1;
        self.slot(port).is_some_and(|seen| {
            let at = seen.load(std::sync::atomic::Ordering::Relaxed);
            at != 0 && now.saturating_sub(at) <= TRUSTED_FOR_MS
        })
    }

    /// Note that the port accepted a connection just now (`true`), or
    /// failed, so that it is checked again before its next turn.
    pub fn note(&self, port: u16, up: bool) {
        let now = self.born.elapsed().as_millis() as u64 + 1;
        if let Some(seen) = self.slot(port) {
            seen.store(
                if up { now } else { 0 },
                std::sync::atomic::Ordering::Relaxed,
            );
        }
    }

    /// Every port, starting with the one whose turn it is.
    pub fn in_turn(&self) -> Vec<u16> {
        let first = self.turn.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        (0..self.ports.len())
            .map(|i| self.ports[(first + i) % self.ports.len()])
            .collect()
    }
}

pub fn new_token() -> String {
    format!(
        "freeway_{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

use crate::fsutil::write_private;

/// Resolves when the server is asked to stop: Ctrl-C, a termination signal
/// (Unix), or standard input closing when that option is on.
async fn shutdown_requested(watch_stdin: bool) {
    let (closed_tx, closed_rx) = tokio::sync::oneshot::channel::<()>();
    if watch_stdin {
        // A plain thread: it may stay blocked in a read forever, and must not hold up exit.
        std::thread::spawn(move || {
            use std::io::Read;
            let mut buf = [0u8; 256];
            let mut stdin = std::io::stdin();
            while matches!(stdin.read(&mut buf), Ok(n) if n > 0) {}
            let _ = closed_tx.send(());
        });
    } else {
        std::mem::forget(closed_tx);
    }
    #[cfg(unix)]
    let terminated = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut stream) => {
                stream.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminated = std::future::pending::<()>();
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = terminated => {}
        _ = closed_rx => {}
    }
}

/// Whether apps run in containers. If they do, this returns once the engine
/// answers: when a machine starts, the engine is often up later than this
/// server, and every app would be taken for one that cannot be started again.
async fn uses_docker(cfg: &Config) -> anyhow::Result<bool> {
    use runtime::Engine;
    let asked_for = match cfg.runtime.as_str() {
        "docker" => true,
        "process" => return Ok(false),
        "auto" => false,
        other => anyhow::bail!("unknown runtime {other:?}: use auto, docker or process"),
    };
    let cli = &cfg.container_cli;
    let mut said = false;
    loop {
        match Runtime::engine(cli).await {
            Engine::Answers => return Ok(true),
            Engine::NoCommand if asked_for => {
                anyhow::bail!("there is no command {cli:?} to run containers with. Install it, give its full path with --container-cli, or use --runtime process")
            }
            Engine::Silent if asked_for || ran_docker(&cfg.data_dir) => {}
            _ => return Ok(false),
        }
        if !said {
            crate::warn!(
                "waiting for the container engine: `{cli} info` gets no answer. Nothing is served until it \
                 runs. To run apps as plain processes instead, use --runtime process."
            );
            said = true;
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
}

/// True if this server's apps ran in containers the last time.
fn ran_docker(data_dir: &std::path::Path) -> bool {
    std::fs::read_to_string(data_dir.join("server.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<ServerInfo>(&text).ok())
        .is_some_and(|info| info.runtime == "docker")
}

pub async fn run(cfg: Config) -> anyhow::Result<()> {
    for sub in ["builds", "logs", "volumes"] {
        std::fs::create_dir_all(cfg.data_dir.join(sub))?;
    }
    let cipher = secrets::Cipher::load_or_create(&cfg.data_dir.join("secret.key"))
        .map_err(anyhow::Error::msg)?;
    let db = Db::open(&cfg.data_dir.join("freeway.db"), cipher)?;

    let mut stop = Box::pin(shutdown_requested(cfg.stop_on_stdin_close));
    let docker = tokio::select! {
        docker = uses_docker(&cfg) => docker?,
        _ = &mut stop => return Ok(()),
    };
    if cfg.runtime == "auto" && !docker {
        crate::warn!(
            "warning: no container engine answered `{} info`, so apps will run as plain processes \
             with no isolation. Start Docker (or pass --runtime docker) for real use.",
            cfg.container_cli
        );
    }

    if let Some(name) = &cfg.api_domain {
        crate::validate::domain(name).map_err(anyhow::Error::msg)?;
        if cfg.tls_addr.is_none() && cfg.trusted_proxies.is_empty() {
            anyhow::bail!(
                "--api-domain is served over HTTPS only: give --tls-addr too, or --trusted-proxy \
                 if a proxy in front of freeway handles HTTPS"
            );
        }
    }
    let api_listener = tokio::net::TcpListener::bind(&cfg.api_addr).await?;
    let proxy_listener = tokio::net::TcpListener::bind(&cfg.proxy_addr).await?;
    let (api_addr, proxy_addr) = (api_listener.local_addr()?, proxy_listener.local_addr()?);
    let tls_listener = match &cfg.tls_addr {
        Some(addr) => Some(tokio::net::TcpListener::bind(addr).await?),
        None => None,
    };

    let (exit_tx, mut exit_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let mut runtime = Runtime::new(
        docker,
        cfg.container_cli.clone(),
        cfg.data_dir.join("volumes"),
        exit_tx,
        cfg.max_log_bytes,
    );
    if !docker {
        runtime.limiter = limits::Limiter::find();
    }
    let st = Arc::new(AppState::new(cfg, db, runtime, proxy_addr.port())?);

    if st.db.token_count()? == 0 {
        let token = new_token();
        st.db.insert_token("admin", &hash_token(&token))?;
        let path = st.cfg.data_dir.join("admin-token");
        write_private(&path, &token)?;
        crate::note!("Created the admin token. It is saved in {}", path.display());
        crate::note!(
            "Log in with:  freeway login --data-dir {}",
            st.cfg.data_dir.display()
        );
    }

    deploy::reconcile(&st).await;
    deploy::trim_build_cache(&st);

    // A new commit on a service's branch is deployed without anyone asking.
    if st.cfg.repo_poll_secs > 0 {
        let poller = st.clone();
        tokio::spawn(async move {
            let every = std::time::Duration::from_secs(poller.cfg.repo_poll_secs);
            loop {
                tokio::time::sleep(every).await;
                deploy::poll_repos(&poller).await;
            }
        });
    }

    tokio::spawn(alerts::run_forever(st.clone()));
    tokio::spawn(cron::run_forever(st.clone()));
    tokio::spawn(metrics::run_forever(st.clone()));
    tokio::spawn(disk::run_forever(st.clone()));
    tokio::spawn(copies::run_forever(st.clone()));
    tokio::spawn(tcp::run_forever(st.clone()));
    tokio::spawn(sleep::run_forever(st.clone()));
    let routes = st.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            routes.refresh_stale_routes();
        }
    });

    // An app that dies on its own is started again; one that keeps dying
    // is taken out of rotation.
    let watcher = st.clone();
    tokio::spawn(async move {
        let mut restarts = deploy::Restarts::default();
        while let Some(dep_id) = exit_rx.recv().await {
            if !deploy::is_over(&watcher, &dep_id).await {
                deploy::app_exited(&watcher, &mut restarts, dep_id);
            }
        }
    });

    let info = ServerInfo {
        api: api_addr.to_string(),
        proxy: proxy_addr.to_string(),
        runtime: st.runtime.name().into(),
    };
    std::fs::write(
        st.cfg.data_dir.join("server.json"),
        serde_json::to_string_pretty(&info)?,
    )?;
    crate::note!("freeway is running ({} runtime)", st.runtime.name());
    crate::note!("  API and dashboard  http://{api_addr}");
    if let Some(name) = &st.cfg.api_domain {
        crate::note!("                     and at {name}, over HTTPS");
    }
    crate::note!(
        "  Apps               {}",
        st.public_url(&format!("<service>.<project>.{}", st.cfg.base_domain))
    );

    let certs = st.cfg.data_dir.join("certs");
    let secure = match tls_listener {
        Some(listener) => {
            std::fs::create_dir_all(&certs)?;
            crate::note!(
                "  Apps over HTTPS    https://{} (certificates: {})",
                listener.local_addr()?,
                certs.display()
            );
            let store = Arc::new(tls::CertStore::new(&certs));
            let _ = st.tls.set((store.clone(), listener.local_addr()?.port()));
            Some((listener, tls::acceptor(store).map_err(anyhow::Error::msg)?))
        }
        None => None,
    };
    if let Some(directory) = st.cfg.acme.clone() {
        if secure.is_some() {
            crate::note!(
                "  Certificates       from {directory}, for every name an app is served at"
            );
            tokio::spawn(acme::run(st.clone(), directory));
        } else {
            crate::warn!("warning: --acme does nothing without --tls-addr; no certificates will be requested");
        }
    }
    let limits = listen::Limits {
        header_read: std::time::Duration::from_secs(st.cfg.header_timeout_secs.max(1)),
        max_connections: st.cfg.max_connections.max(1),
    };
    let api = api::router(st.clone());
    let apps = proxy::router(st.clone(), api.clone());
    tokio::select! {
        r = listen::serve(api_listener, api, limits) => r?,
        r = listen::serve(proxy_listener, apps.clone(), limits) => r?,
        r = async {
            match secure {
                Some((listener, tls)) => {
                    listen::serve_tls(listener, apps, limits, tls).await
                }
                None => std::future::pending().await,
            }
        } => r?,
        _ = &mut stop => crate::note!("shutting down"),
    }
    // What was counted since the last minute is kept over a restart.
    requests::store(&st, db::now());
    st.runtime.stop_all_processes().await;
    Ok(())
}

/// Shared by the unit tests of this module's children.
#[cfg(test)]
pub mod testing {
    use super::*;

    /// A port nothing answers on, for as long as the socket is kept. Merely
    /// freeing one lets another test running at the same time have it.
    pub fn silent_port() -> (tokio::net::TcpSocket, u16) {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind(([127, 0, 0, 1], 0).into()).unwrap();
        let port = socket.local_addr().unwrap().port();
        (socket, port)
    }

    /// A server state on a fresh data folder (process runtime, nothing listening).
    pub fn state(dir: &std::path::Path) -> Arc<AppState> {
        state_from(config(dir))
    }

    pub fn config(dir: &std::path::Path) -> Config {
        for sub in ["builds", "logs", "volumes"] {
            std::fs::create_dir_all(dir.join(sub)).unwrap();
        }
        Config {
            data_dir: dir.to_path_buf(),
            api_addr: "127.0.0.1:0".into(),
            api_domain: None,
            proxy_addr: "127.0.0.1:0".into(),
            base_domain: "localhost".into(),
            runtime: "process".into(),
            container_cli: "docker".into(),
            health_timeout_secs: 5,
            max_upload_mb: 1,
            max_log_bytes: 1024 * 1024,
            header_timeout_secs: 5,
            max_connections: 64,
            repo_poll_secs: 0,
            build_cache_gb: 0,
            copy_backups_to: None,
            tls_addr: None,
            keep_http: false,
            acme: None,
            acme_email: None,
            acme_ca_file: None,
            trusted_proxies: Vec::new(),
            stop_on_stdin_close: false,
        }
    }

    /// A service with nothing set, stored in the state's database.
    pub fn service(st: &AppState, project_id: &str, name: &str) -> crate::model::Service {
        let svc = crate::model::Service {
            id: db::new_id(),
            project_id: project_id.into(),
            name: name.into(),
            image: None,
            repo: None,
            branch: None,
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
            created_at: db::now(),
        };
        st.db.insert_service(&svc).unwrap();
        svc
    }

    pub fn state_from(cfg: Config) -> Arc<AppState> {
        let db = Db::open(
            &cfg.data_dir.join("freeway.db"),
            secrets::Cipher::from_key(&[7; 32]).unwrap(),
        )
        .unwrap();
        let (exits, _) = tokio::sync::mpsc::unbounded_channel();
        let mut runtime = Runtime::new(
            false,
            "docker".into(),
            cfg.data_dir.join("volumes"),
            exits,
            cfg.max_log_bytes,
        );
        // The same on every system the tests run on.
        runtime.limiter = limits::Limiter::Jobs;
        Arc::new(AppState::new(cfg, db, runtime, 8080).unwrap())
    }

    #[test]
    fn hostnames_and_urls() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path());
        let proj = st.db.create_project("shop").unwrap();
        let prod = st.db.environment(&proj.id, "production").unwrap().unwrap();
        let staging = st.db.create_environment(&proj.id, "staging").unwrap();
        let svc = crate::model::Service {
            id: db::new_id(),
            project_id: proj.id.clone(),
            name: "web".into(),
            image: None,
            repo: None,
            branch: None,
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
            created_at: db::now(),
        };
        st.db.insert_service(&svc).unwrap();
        assert_eq!(st.default_host(&svc, &proj, &prod), "web.shop.localhost");
        assert_eq!(
            st.default_host(&svc, &proj, &staging),
            "web.staging.shop.localhost"
        );
        assert_eq!(
            st.public_url("web.shop.localhost"),
            "http://web.shop.localhost:8080"
        );

        // Only active deployments with a port are routed, under the default
        // host and every custom domain.
        st.rebuild_routes();
        assert!(st.routes.read().unwrap().is_empty());
        let dep = st
            .db
            .create_deployment(&svc.id, &prod.id, "upload", None)
            .unwrap();
        st.db.set_port(&dep.id, 4321).unwrap();
        st.rebuild_routes();
        assert!(
            st.routes.read().unwrap().is_empty(),
            "a deployment that is not active must not be routed"
        );
        st.db.set_status(&dep.id, "active", None).unwrap();
        st.db
            .add_domain(&svc.id, &prod.id, "www.example.com")
            .unwrap();
        st.rebuild_routes();
        let routes = st.routes.read().unwrap().clone();
        assert_eq!(routes.get("web.shop.localhost"), Some(&4321));
        assert_eq!(routes.get("www.example.com"), Some(&4321));
        assert_eq!(routes.len(), 2);
        assert!(
            st.pools.read().unwrap().is_empty(),
            "one copy needs no pool"
        );

        // Extra copies are reached through the first one's port, in turn.
        st.db.add_copy(&dep.id, 2, 4322).unwrap();
        st.db.add_copy(&dep.id, 3, 4323).unwrap();
        st.rebuild_routes();
        assert_eq!(
            st.routes.read().unwrap().get("web.shop.localhost"),
            Some(&4321)
        );
        let pool = st.pools.read().unwrap().get(&4321).cloned().unwrap();
        // A port is trusted only after it answered, and not once it failed.
        assert!(!pool.trusted(4322) && !pool.trusted(9));
        pool.note(4322, true);
        pool.note(9, true);
        assert!(pool.trusted(4322) && !pool.trusted(4321) && !pool.trusted(9));
        pool.note(4322, false);
        assert!(!pool.trusted(4322));
        assert_eq!(pool.in_turn(), [4321, 4322, 4323]);
        assert_eq!(pool.in_turn(), [4322, 4323, 4321]);
        assert_eq!(pool.in_turn(), [4323, 4321, 4322]);
        assert_eq!(pool.in_turn(), [4321, 4322, 4323]);
        assert_eq!(
            crate::server::deploy::copy_ids(&st, &dep.id),
            [
                dep.id.clone(),
                format!("{}-r2", dep.id),
                format!("{}-r3", dep.id)
            ]
        );
        // Gone with the deployment going out of service.
        st.db.set_status(&dep.id, "removed", None).unwrap();
        st.rebuild_routes();
        assert!(st.pools.read().unwrap().is_empty() && st.routes.read().unwrap().is_empty());
        st.db.set_status(&dep.id, "active", None).unwrap();
        st.rebuild_routes();

        // The same lock is handed out for the same service and environment.
        assert!(Arc::ptr_eq(
            &st.deploy_lock("s", "e"),
            &st.deploy_lock("s", "e")
        ));
        assert!(!Arc::ptr_eq(
            &st.deploy_lock("s", "e"),
            &st.deploy_lock("s", "f")
        ));
        assert_eq!(hash_token("a").len(), 64);
        assert_ne!(hash_token("a"), hash_token("b"));
        assert!(new_token().starts_with("freeway_") && new_token() != new_token());
    }

    #[test]
    fn going_live_switches_the_route_and_retires_the_old_version() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path());
        let proj = st.db.create_project("shop").unwrap();
        let env = st.db.environment(&proj.id, "production").unwrap().unwrap();
        let svc = crate::model::Service {
            id: db::new_id(),
            project_id: proj.id.clone(),
            name: "web".into(),
            image: None,
            repo: None,
            branch: None,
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
            created_at: db::now(),
        };
        st.db.insert_service(&svc).unwrap();
        let old = st
            .db
            .create_deployment(&svc.id, &env.id, "upload", None)
            .unwrap();
        st.db.set_port(&old.id, 1111).unwrap();
        st.go_live(&old.id, &[]).unwrap();
        assert_eq!(
            st.routes.read().unwrap().get("web.shop.localhost"),
            Some(&1111)
        );

        let new = st
            .db
            .create_deployment(&svc.id, &env.id, "upload", None)
            .unwrap();
        st.db.set_port(&new.id, 2222).unwrap();
        st.go_live(&new.id, std::slice::from_ref(&old)).unwrap();
        assert_eq!(
            st.routes.read().unwrap().get("web.shop.localhost"),
            Some(&2222)
        );
        assert_eq!(
            st.db.deployment(&old.id).unwrap().unwrap().status,
            "removed"
        );
        assert_eq!(st.db.deployment(&new.id).unwrap().unwrap().status, "active");
    }

    #[tokio::test]
    async fn the_server_waits_for_an_engine_it_needs() {
        let dir = tempfile::tempdir().unwrap();
        let with = |runtime: &str, cli: &str| Config {
            runtime: runtime.into(),
            container_cli: cli.into(),
            data_dir: dir.path().into(),
            ..state(dir.path()).cfg.clone()
        };
        // `git info` stands in for an engine that is installed and not running.
        let (silent, none) = ("git", "no-such-engine");
        assert!(!uses_docker(&with("process", silent)).await.unwrap());
        assert!(uses_docker(&with("other", silent)).await.is_err());
        let missing = uses_docker(&with("docker", none)).await.unwrap_err();
        assert!(missing.to_string().contains("no-such-engine"), "{missing}");
        // A first start with no engine: plain processes.
        assert!(!uses_docker(&with("auto", silent)).await.unwrap());
        let waits = |cfg: Config| async move {
            let limit = std::time::Duration::from_millis(1500);
            tokio::time::timeout(limit, uses_docker(&cfg))
                .await
                .is_err()
        };
        assert!(waits(with("docker", silent)).await);
        // Once its apps ran in containers, they are not started as anything else.
        let note = |text: &str| std::fs::write(dir.path().join("server.json"), text).unwrap();
        note(r#"{"api":"a","proxy":"b","runtime":"docker"}"#);
        assert!(waits(with("auto", silent)).await);
        assert!(!uses_docker(&with("auto", none)).await.unwrap());
        note(r#"{"api":"a","proxy":"b","runtime":"process"}"#);
        assert!(!uses_docker(&with("auto", silent)).await.unwrap());
    }

    #[test]
    fn port_80_urls_have_no_port() {
        let dir = tempfile::tempdir().unwrap();
        let st = state(dir.path());
        let mut on_80 = AppState::new(
            st.cfg.clone(),
            Db::open(
                &dir.path().join("b.db"),
                secrets::Cipher::from_key(&[7; 32]).unwrap(),
            )
            .unwrap(),
            Runtime::new(
                false,
                "docker".into(),
                dir.path().join("volumes"),
                tokio::sync::mpsc::unbounded_channel().0,
                1,
            ),
            80,
        )
        .unwrap();
        assert_eq!(on_80.public_url("a.b"), "http://a.b");
        on_80.proxy_port = 81;
        assert_eq!(on_80.public_url("a.b"), "http://a.b:81");
    }
}
