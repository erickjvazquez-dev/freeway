//! The command-line client. It talks to a freeway server over its HTTP API.

use crate::{model::*, say};
use anyhow::{anyhow, bail, Context, Result};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::Duration,
};

/// Saved by `freeway login`.
#[derive(Serialize, Deserialize, Default)]
struct Account {
    server: String,
    token: String,
}

/// `.freeway.json` in an app's folder: which project and service it deploys to.
#[derive(Serialize, Deserialize, Default, Clone)]
pub struct Link {
    pub project: String,
    pub service: Option<String>,
    #[serde(default)]
    pub environment: Option<String>,
}

const LINK_FILE: &str = ".freeway.json";

pub fn home_dir() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn default_data_dir() -> PathBuf {
    home_dir().join(".freeway").join("server")
}

fn config_dir() -> PathBuf {
    std::env::var_os("FREEWAY_CONFIG_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(".freeway"))
}

use crate::fsutil::write_private;

pub struct Client {
    base: String,
    token: String,
    http: reqwest::blocking::Client,
}

/// How long the CLI keeps an unused connection to the server before it opens
/// a new one. A server closes connections that have been quiet for its header
/// timeout (15 seconds unless changed), and a request sent on a connection the
/// server has just closed fails. Packing a large folder is such a quiet time,
/// so this is kept well under the server's limit.
pub const CONNECTION_IDLE: Duration = Duration::from_secs(2);

fn http_client(idle: Duration) -> Result<reqwest::blocking::Client> {
    Ok(http_builder()?
        .timeout(Duration::from_secs(60))
        .pool_idle_timeout(idle)
        .build()?)
}

/// Every client of this file starts here. FREEWAY_CA_FILE names a certificate
/// to trust besides the public ones, for a server with a private one.
fn http_builder() -> Result<reqwest::blocking::ClientBuilder> {
    let builder = reqwest::blocking::Client::builder();
    let Some(file) = std::env::var_os("FREEWAY_CA_FILE").filter(|f| !f.is_empty()) else {
        return Ok(builder);
    };
    let shown = std::path::Path::new(&file).display();
    let pem = std::fs::read(&file).with_context(|| format!("FREEWAY_CA_FILE: {shown}"))?;
    let certificate = reqwest::Certificate::from_pem(&pem)
        .with_context(|| format!("FREEWAY_CA_FILE: {shown} is not a certificate"))?;
    Ok(builder.add_root_certificate(certificate))
}

/// Whether a token sent to this server can be read on the way.
fn in_the_clear(server: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(server) else {
        return false;
    };
    let here = url.host_str().is_some_and(|h| {
        let h = h.trim_matches(['[', ']']);
        h == "localhost"
            || h.parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
    });
    url.scheme() == "http" && !here
}

impl Client {
    fn new(server: &str, token: &str) -> Result<Self> {
        Ok(Client {
            base: format!("{}/api/v1", server.trim_end_matches('/')),
            token: token.to_string(),
            http: http_client(CONNECTION_IDLE)?,
        })
    }

    /// Uses FREEWAY_SERVER and FREEWAY_TOKEN if set, otherwise what `freeway login` saved.
    pub fn load() -> Result<Self> {
        let saved: Account = std::fs::read_to_string(config_dir().join("config.json"))
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        let server = std::env::var("FREEWAY_SERVER").unwrap_or(saved.server);
        let token = std::env::var("FREEWAY_TOKEN").unwrap_or(saved.token);
        if server.is_empty() || token.is_empty() {
            bail!("not logged in: run `freeway login` first");
        }
        Self::new(&server, &token)
    }

    fn send<T: DeserializeOwned>(&self, req: reqwest::blocking::RequestBuilder) -> Result<T> {
        let text = self.answer(req)?.text()?;
        serde_json::from_str(&text).context("the server sent an answer freeway could not read")
    }

    /// Copy what the server sends, which can take long. Returns its size.
    fn download(&self, path: &str, to: &mut impl std::io::Write) -> Result<u64> {
        let req = self.http.get(format!("{}{path}", self.base));
        let mut res = self.answer(req.timeout(Duration::from_secs(24 * 3600)))?;
        Ok(res.copy_to(to)?)
    }

    fn answer(
        &self,
        req: reqwest::blocking::RequestBuilder,
    ) -> Result<reqwest::blocking::Response> {
        let res = req
            .bearer_auth(&self.token)
            .send()
            .with_context(|| format!("could not reach the freeway server at {}", self.base))?;
        let status = res.status();
        if !status.is_success() {
            let text = res.text()?;
            let message = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|v| v["error"].as_str().map(str::to_string))
                .unwrap_or_else(|| format!("the server answered {status}"));
            bail!(message);
        }
        Ok(res)
    }

    pub(crate) fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        self.send(self.http.get(format!("{}{path}", self.base)))
    }

    pub(crate) fn post<T: DeserializeOwned>(&self, path: &str, body: &Value) -> Result<T> {
        self.send(self.http.post(format!("{}{path}", self.base)).json(body))
    }

    pub(crate) fn put<T: DeserializeOwned>(&self, path: &str, body: &Value) -> Result<T> {
        self.send(self.http.put(format!("{}{path}", self.base)).json(body))
    }

    pub(crate) fn patch<T: DeserializeOwned>(&self, path: &str, body: &Value) -> Result<T> {
        self.send(self.http.patch(format!("{}{path}", self.base)).json(body))
    }

    pub(crate) fn delete<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        self.send(self.http.delete(format!("{}{path}", self.base)))
    }
}

/// What a command works on: the linked project and service, and the environment.
pub struct Ctx {
    pub client: Client,
    pub link: Link,
    pub env: String,
}

impl Ctx {
    pub fn load(env_flag: Option<String>) -> Result<Self> {
        let link = read_link()?;
        let env = env_flag
            .or(link.environment.clone())
            .unwrap_or_else(|| "production".into());
        Ok(Ctx {
            client: Client::load()?,
            link,
            env,
        })
    }

    /// Work on the named service of the project instead of the linked one.
    pub fn on_service(mut self, name: Option<&str>) -> Result<Self> {
        let Some(name) = name else {
            return Ok(self);
        };
        let detail: ProjectDetail = self
            .client
            .get(&format!("/projects/{}", self.link.project))?;
        let found = detail.services.iter().find(|s| s.service.name == name);
        let Some(found) = found else {
            let known: Vec<&str> = detail
                .services
                .iter()
                .map(|s| s.service.name.as_str())
                .collect();
            return Err(anyhow!(
                "this project has no service named {name}; it has: {}",
                if known.is_empty() {
                    "none".to_string()
                } else {
                    known.join(", ")
                }
            ));
        };
        self.link.service = Some(found.service.id.clone());
        Ok(self)
    }

    pub(crate) fn q(&self) -> String {
        format!("?environment={}", self.env)
    }

    fn service(&self) -> Result<&str> {
        self.link
            .service
            .as_deref()
            .ok_or_else(|| anyhow!("no service is linked to this folder: run `freeway up` or `freeway link <project> <service>`"))
    }
}

fn read_link() -> Result<Link> {
    let text = std::fs::read_to_string(LINK_FILE).map_err(|_| {
        anyhow!(
            "this folder is not linked to a project: run `freeway init` or `freeway link <project>`"
        )
    })?;
    serde_json::from_str(&text).context("the .freeway.json file in this folder is not valid")
}

fn write_link(link: &Link) -> Result<()> {
    std::fs::write(LINK_FILE, serde_json::to_string_pretty(link)? + "\n")?;
    if keep_out_of_git(Path::new(".")) {
        say!("Noted {LINK_FILE} in .git/info/exclude, so git leaves it alone.");
    }
    Ok(())
}

/// If the folder is the top of a git repository, list the link file in the
/// repository's own exclude file. That file is local and not part of any
/// commit, so nothing the repository tracks is changed. Returns true if a
/// line was added. Never an error: the link works without it.
fn keep_out_of_git(dir: &Path) -> bool {
    let info = dir.join(".git").join("info");
    // A worktree or submodule has a .git file, not a folder; left alone.
    if !dir.join(".git").is_dir() {
        return false;
    }
    let exclude = info.join("exclude");
    let had = std::fs::read_to_string(&exclude).unwrap_or_default();
    if had
        .lines()
        .any(|l| l.trim() == LINK_FILE || l.trim() == format!("/{LINK_FILE}"))
    {
        return false;
    }
    let mut text = had;
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(LINK_FILE);
    text.push('\n');
    std::fs::create_dir_all(&info).is_ok() && std::fs::write(&exclude, text).is_ok()
}

/// Turn a folder name into a valid project or service name.
pub fn slug(raw: &str) -> String {
    let mut s: String = raw
        .to_ascii_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_lowercase() || c.is_ascii_digit() {
                c
            } else {
                '-'
            }
        })
        .collect();
    while s.contains("--") {
        s = s.replace("--", "-");
    }
    let s = s.trim_matches('-');
    let s = &s[..s.len().min(40)];
    let s = s.trim_matches('-');
    if s.is_empty() {
        "app".into()
    } else {
        s.into()
    }
}

fn folder_name() -> String {
    std::env::current_dir()
        .ok()
        .and_then(|d| d.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_default()
}

/// Pack the folder into a gzipped tarball, leaving out what `.gitignore` and
/// `.freewayignore` exclude, plus `.git` and freeway's own link file.
pub fn pack(dir: &Path) -> Result<Vec<u8>> {
    let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    let mut tarball = tar::Builder::new(gz);
    let walk = ignore::WalkBuilder::new(dir)
        .hidden(false)
        .require_git(false)
        .add_custom_ignore_filename(".freewayignore")
        .build();
    let mut files = 0;
    for entry in walk {
        let entry = entry?;
        let rel = entry.path().strip_prefix(dir).unwrap_or(entry.path());
        let first = rel
            .components()
            .next()
            .map(|c| c.as_os_str().to_string_lossy().into_owned());
        if matches!(first.as_deref(), None | Some(".git") | Some("node_modules"))
            || rel == Path::new(LINK_FILE)
        {
            continue;
        }
        if entry.file_type().is_some_and(|t| t.is_file()) {
            tarball.append_path_with_name(entry.path(), rel)?;
            files += 1;
        }
    }
    if files == 0 {
        bail!("there is nothing to deploy in this folder");
    }
    Ok(tarball.into_inner()?.finish()?)
}

/// Keeps the log lines that contain a text. Logs arrive in pieces that can
/// end inside a line, so an unfinished line is held until the rest of it comes.
pub struct LineFilter {
    needle: Option<String>,
    ignore_case: bool,
    partial: String,
}

impl LineFilter {
    pub fn new(grep: Option<String>, ignore_case: bool) -> Self {
        LineFilter {
            needle: grep.map(|g| if ignore_case { g.to_lowercase() } else { g }),
            ignore_case,
            partial: String::new(),
        }
    }

    /// What of the log so far is to be shown, now that `chunk` has arrived.
    pub fn feed(&mut self, chunk: &str) -> String {
        if self.needle.is_none() {
            return chunk.to_string();
        }
        self.partial.push_str(chunk);
        let Some(end) = self.partial.rfind('\n') else {
            return String::new();
        };
        let whole: String = self.partial.drain(..=end).collect();
        whole
            .split_inclusive('\n')
            .filter(|line| self.matches(line.strip_suffix('\n').unwrap_or(line)))
            .collect()
    }

    /// The unfinished last line of a log that has ended, if it is to be shown.
    pub fn finish(&mut self) -> String {
        let mut line = std::mem::take(&mut self.partial);
        if line.is_empty() || !self.matches(&line) {
            return String::new();
        }
        line.push('\n');
        line
    }

    fn matches(&self, line: &str) -> bool {
        match &self.needle {
            None => true,
            Some(needle) if self.ignore_case => line.to_lowercase().contains(needle),
            Some(needle) => line.contains(needle),
        }
    }
}

/// Print log text, if there is any to print.
fn show_log(text: String) {
    if !text.is_empty() {
        crate::out::print(format_args!("{text}"));
    }
}

/// Print a deployment's log as it grows. Returns the status it ended with.
fn follow(
    client: &Client,
    dep_id: &str,
    until_live: bool,
    filter: &mut LineFilter,
) -> Result<String> {
    let mut offset = 0u64;
    // Once the deployment is where the caller wants it, only what is left of
    // its log is fetched: there is nothing to wait for.
    let mut wait = 20;
    let mut seen = String::new();
    loop {
        // The server holds the request until there is something to show.
        let asked = std::time::Instant::now();
        let chunk: LogChunk = client.get(&format!(
            "/deployments/{dep_id}/logs?offset={offset}&wait={wait}{seen}"
        ))?;
        seen = format!("&seen={}", chunk.status);
        let waited = asked.elapsed() >= Duration::from_millis(400);
        show_log(filter.feed(&chunk.data));
        offset = chunk.next_offset;
        let over = match chunk.status.as_str() {
            "failed" | "removed" | "crashed" | "finished" => true,
            "active" => until_live,
            _ => false,
        };
        if over && chunk.data.is_empty() {
            return Ok(chunk.status);
        }
        if over {
            wait = 0;
        }
        // A server from before requests were held answers at once: pace it here.
        if chunk.data.is_empty() && !waited {
            // Short while a deployment is moving, so the command returns
            // promptly; relaxed when tailing a live app's log.
            let moving = !matches!(chunk.status.as_str(), "active");
            std::thread::sleep(Duration::from_millis(if moving { 60 } else { 500 }));
        }
    }
}

pub(crate) fn watch(ctx: &Ctx, dep: &Deployment, detach: bool) -> Result<()> {
    if detach {
        say!(
            "Deployment {} started. Follow it with `freeway logs -f`.",
            dep.id
        );
        return Ok(());
    }
    let status = follow(
        &ctx.client,
        &dep.id,
        true,
        &mut LineFilter::new(None, false),
    )?;
    if !matches!(status.as_str(), "active" | "finished") {
        let dep: Deployment = ctx.client.get(&format!("/deployments/{}", dep.id))?;
        bail!(
            "deployment {}: {}",
            status,
            dep.error.unwrap_or_else(|| "see the log above".into())
        );
    }
    Ok(())
}

// Commands.

pub fn login(
    server: Option<String>,
    token: Option<String>,
    data_dir: Option<PathBuf>,
) -> Result<()> {
    let (server, token) = match (server, token) {
        (Some(s), Some(t)) => (s, t),
        (None, None) => {
            // A server on this machine: read its address and token from its data folder.
            let dir = data_dir.unwrap_or_else(default_data_dir);
            let info: ServerInfo = serde_json::from_str(
                &std::fs::read_to_string(dir.join("server.json")).with_context(|| {
                    format!(
                        "no freeway server has run with the data folder {}",
                        dir.display()
                    )
                })?,
            )?;
            let token = std::fs::read_to_string(dir.join("admin-token"))
                .context("the admin-token file is missing")?;
            (format!("http://{}", info.api), token.trim().to_string())
        }
        _ => bail!(
            "give both --server and --token, or neither to log in to a server on this machine"
        ),
    };
    if in_the_clear(&server) {
        eprintln!(
            "warning: {server} is plain HTTP, so anyone on the way there can read the token. \
             See --api-domain in `freeway server --help`, or use an SSH tunnel or a VPN."
        );
    }
    let client = Client::new(&server, &token)?;
    let _: Vec<Project> = client.get("/projects")?;
    std::fs::create_dir_all(config_dir())?;
    write_private(
        &config_dir().join("config.json"),
        &serde_json::to_string_pretty(&Account {
            server: server.clone(),
            token,
        })?,
    )?;
    say!("Logged in to {server}");
    Ok(())
}

pub fn init(name: Option<String>) -> Result<()> {
    let client = Client::load()?;
    let name = name.unwrap_or_else(|| slug(&folder_name()));
    let project: Project = client.post("/projects", &json!({ "name": name }))?;
    write_link(&Link {
        project: project.id,
        service: None,
        environment: None,
    })?;
    say!(
        "Created project {} and linked this folder to it. Deploy with `freeway up`.",
        project.name
    );
    Ok(())
}

pub fn list() -> Result<()> {
    list_from(&Client::load()?)
}

fn list_from(client: &Client) -> Result<()> {
    let projects: Vec<Project> = client.get("/projects")?;
    if projects.is_empty() {
        say!("No projects yet. Create one with `freeway init`.");
    }
    for p in projects {
        let detail: ProjectDetail = match client.get(&format!("/projects/{}", p.id)) {
            Ok(detail) => detail,
            Err(e) => {
                // One that was deleted since the list was made is left out.
                let now: Vec<Project> = client.get("/projects")?;
                if now.iter().any(|left| left.id == p.id) {
                    return Err(e);
                }
                continue;
            }
        };
        say!("{}", p.name);
        for s in detail.services {
            let state = s
                .active
                .as_ref()
                .or(s.latest.as_ref())
                .map(|d| d.status.as_str())
                .unwrap_or("not deployed");
            say!(
                "  {:<24} {:<13} {}",
                s.service.name,
                state,
                if s.active.is_some() {
                    s.url.as_str()
                } else {
                    ""
                }
            );
        }
    }
    Ok(())
}

pub fn link(project: String, service: Option<String>) -> Result<()> {
    let client = Client::load()?;
    let detail: ProjectDetail = client.get(&format!("/projects/{project}"))?;
    let service_id = match &service {
        Some(name) => Some(
            detail
                .services
                .iter()
                .find(|s| &s.service.name == name || &s.service.id == name)
                .map(|s| s.service.id.clone())
                .ok_or_else(|| {
                    anyhow!(
                        "project {} has no service named {name}",
                        detail.project.name
                    )
                })?,
        ),
        None => None,
    };
    write_link(&Link {
        project: detail.project.id,
        service: service_id,
        environment: None,
    })?;
    say!(
        "Linked this folder to {}{}",
        detail.project.name,
        service.map(|s| format!(" / {s}")).unwrap_or_default()
    );
    Ok(())
}

pub(crate) fn random_secret() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

const TEMPLATES: &str = "postgres, mysql, mongodb, redis and s3";

/// What a template sets up.
struct Database {
    image: &'static str,
    port: u16,
    volume: &'static str,
    start: Option<&'static str>,
    vars: BTreeMap<String, String>,
}

/// The template of that name for a service called `host`. Each one has a
/// password of its own: its port may be opened to the world later.
fn database(template: &str, host: &str, secret: impl Fn() -> String) -> Option<Database> {
    let pw = secret();
    let (image, port, volume, start, vars) = match template {
        "postgres" => (
            "postgres:16",
            5432,
            "/var/lib/postgresql/data",
            None,
            vec![
                (
                    "DATABASE_URL",
                    format!("postgresql://postgres:{pw}@{host}:5432/app"),
                ),
                ("POSTGRES_DB", "app".into()),
                ("POSTGRES_PASSWORD", pw),
                ("POSTGRES_USER", "postgres".into()),
            ],
        ),
        "mysql" => (
            "mysql:8.4",
            3306,
            "/var/lib/mysql",
            None,
            vec![
                ("MYSQL_URL", format!("mysql://app:{pw}@{host}:3306/app")),
                ("MYSQL_DATABASE", "app".into()),
                ("MYSQL_PASSWORD", pw),
                ("MYSQL_ROOT_PASSWORD", secret()),
                ("MYSQL_USER", "app".into()),
            ],
        ),
        "mongodb" => (
            "mongo:8",
            27017,
            "/data/db",
            None,
            vec![
                (
                    "MONGO_URL",
                    format!("mongodb://root:{pw}@{host}:27017/?authSource=admin"),
                ),
                ("MONGO_INITDB_ROOT_PASSWORD", pw),
                ("MONGO_INITDB_ROOT_USERNAME", "root".into()),
            ],
        ),
        "redis" => (
            "redis:7",
            6379,
            "/data",
            // The image takes no password from a variable. It goes in a file
            // and not on the command line, which other users of the machine
            // can read; the image's own entry point then gives up root.
            Some(
                "printf 'requirepass %s\\n' \"$REDIS_PASSWORD\" > /run/redis.conf \
                 && chown redis /run/redis.conf \
                 && exec docker-entrypoint.sh redis-server /run/redis.conf",
            ),
            vec![
                ("REDIS_URL", format!("redis://default:{pw}@{host}:6379")),
                ("REDIS_PASSWORD", pw),
            ],
        ),
        // Files over the S3 protocol, kept as plain files. What is known about
        // each one goes in a folder beside them and not in file attributes,
        // which a backup would lose. A bucket's name cannot start with a dot,
        // so none is hidden by the health check.
        "s3" => (
            "versity/versitygw:v1.12.0",
            7070,
            "/data",
            Some(
                "mkdir -p /data/objects /data/about && chown nobody /data/objects /data/about \
                 && exec su -s /bin/sh nobody -c 'exec versitygw --port :7070 --health /.health \
                 posix --sidecar /data/about /data/objects'",
            ),
            vec![
                ("S3_URL", format!("http://{host}:7070")),
                ("ROOT_ACCESS_KEY_ID", "app".into()),
                ("ROOT_SECRET_ACCESS_KEY", pw),
            ],
        ),
        _ => return None,
    };
    Some(Database {
        image,
        port,
        volume,
        start,
        vars: vars.into_iter().map(|(k, v)| (k.to_string(), v)).collect(),
    })
}

#[allow(clippy::too_many_arguments)]
pub fn add(
    ctx: &Ctx,
    name: String,
    template: Option<String>,
    mut input: ServiceInput,
) -> Result<()> {
    let vars = match template.as_deref() {
        None => BTreeMap::new(),
        Some(wanted) => {
            let Some(t) = database(wanted, &name, random_secret) else {
                bail!("unknown template {wanted:?}: the templates are {TEMPLATES}");
            };
            input.image = Some(t.image.into());
            input.port = Some(t.port);
            input.volume_path = Some(t.volume.into());
            if wanted == "s3" {
                input.healthcheck_path = Some("/.health".into());
            }
            if let Some(start) = t.start {
                input.start_command = Some(start.into());
            }
            t.vars
        }
    };
    input.name = Some(name.clone());
    let deployable = input.image.is_some() || input.repo.is_some();
    let svc: Service = ctx.client.post(
        &format!("/projects/{}/services", ctx.link.project),
        &serde_json::to_value(&input)?,
    )?;
    if !vars.is_empty() {
        let _: Value = ctx.client.put(
            &format!("/services/{}/variables{}", svc.id, ctx.q()),
            &json!({ "set": vars }),
        )?;
    }
    say!("Added service {name}.");
    if template.is_some() {
        say!(
            "Other services can reach it with a variable such as:  ${{{{{name}.{}}}}}",
            vars.keys()
                .find(|k| k.ends_with("_URL"))
                .cloned()
                .unwrap_or_default()
        );
    }
    if deployable {
        let dep: Deployment = ctx.client.post(
            &format!("/services/{}/deploy{}", svc.id, ctx.q()),
            &json!({}),
        )?;
        watch(ctx, &dep, false)?;
    }
    Ok(())
}

pub fn up(env_flag: Option<String>, service: Option<String>, detach: bool) -> Result<()> {
    let mut ctx = Ctx::load(env_flag)?;
    if let Some(name) = &service {
        let detail: ProjectDetail = ctx.client.get(&format!("/projects/{}", ctx.link.project))?;
        ctx.link.service = detail
            .services
            .iter()
            .find(|s| &s.service.name == name)
            .map(|s| s.service.id.clone());
    }
    if ctx.link.service.is_none() {
        let name = service.unwrap_or_else(|| slug(&folder_name()));
        let svc: Service = ctx.client.post(
            &format!("/projects/{}/services", ctx.link.project),
            &json!({ "name": name }),
        )?;
        say!("Created service {}.", svc.name);
        ctx.link.service = Some(svc.id);
        write_link(&ctx.link)?;
    }
    let id = ctx.service()?.to_string();
    let tarball = pack(&std::env::current_dir()?)?;
    say!("Uploading {} KiB...", tarball.len().div_ceil(1024));
    let dep: Deployment = ctx.client.send(
        ctx.client
            .http
            .post(format!(
                "{}/services/{id}/upload{}",
                ctx.client.base,
                ctx.q()
            ))
            .timeout(Duration::from_secs(3600))
            .body(tarball),
    )?;
    watch(&ctx, &dep, detach)
}

pub fn deploy(ctx: &Ctx, deployment: Option<String>, detach: bool) -> Result<()> {
    let dep: Deployment = match deployment {
        Some(id) => ctx
            .client
            .post(&format!("/deployments/{id}/redeploy"), &json!({}))?,
        None => ctx.client.post(
            &format!("/services/{}/deploy{}", ctx.service()?, ctx.q()),
            &json!({}),
        )?,
    };
    watch(ctx, &dep, detach)
}

pub fn logs(
    ctx: &Ctx,
    follow_log: bool,
    deployment: Option<String>,
    grep: Option<String>,
    ignore_case: bool,
) -> Result<()> {
    let mut filter = LineFilter::new(grep, ignore_case);
    let pinned = deployment.is_some();
    let id = match deployment {
        Some(id) => id,
        None => {
            let status: ServiceStatus =
                ctx.client
                    .get(&format!("/services/{}{}", ctx.service()?, ctx.q()))?;
            status
                .latest
                .ok_or_else(|| anyhow!("this service has not been deployed yet"))?
                .id
        }
    };
    if follow_log {
        let mut id = id;
        loop {
            let ended = follow(&ctx.client, &id, false, &mut filter)?;
            show_log(filter.finish());
            // Replaced by a newer deployment: go on with that one, unless
            // this one was asked for by name.
            if ended != "removed" || pinned {
                break;
            }
            let status: ServiceStatus =
                ctx.client
                    .get(&format!("/services/{}{}", ctx.service()?, ctx.q()))?;
            match status.latest {
                Some(next) if next.id != id => {
                    say!("--- deployment {} ---", next.id);
                    id = next.id;
                }
                _ => break,
            }
        }
    } else {
        let mut offset = 0;
        loop {
            let chunk: LogChunk = ctx
                .client
                .get(&format!("/deployments/{id}/logs?offset={offset}"))?;
            if chunk.data.is_empty() {
                break;
            }
            show_log(filter.feed(&chunk.data));
            offset = chunk.next_offset;
        }
        show_log(filter.finish());
    }
    Ok(())
}

fn variables_path(ctx: &Ctx, shared: bool) -> Result<String> {
    Ok(if shared {
        format!("/projects/{}/variables{}", ctx.link.project, ctx.q())
    } else {
        format!("/services/{}/variables{}", ctx.service()?, ctx.q())
    })
}

/// Set every variable a `.env` file has. The values are not shown.
pub fn import_variables(ctx: &Ctx, shared: bool, file: &Path) -> Result<()> {
    let shown = file.display();
    let text = std::fs::read_to_string(file).with_context(|| format!("could not read {shown}"))?;
    let set = crate::local::read_env(&text).with_context(|| format!("{shown} is not right"))?;
    if set.is_empty() {
        bail!("{shown} has no variables");
    }
    let path = variables_path(ctx, shared)?;
    let _: Value = ctx.client.put(&path, &json!({ "set": set }))?;
    let names: Vec<&str> = set.keys().map(String::as_str).collect();
    say!("Saved {} from {shown}: {}", names.len(), names.join(", "));
    say!("A running app picks them up on its next deploy.");
    Ok(())
}

/// Run a command on this computer with the variables the service would have.
pub fn run_local(ctx: &Ctx, command: Vec<String>) -> Result<()> {
    let path = format!("/services/{}/variables{}", ctx.service()?, ctx.q());
    let mut all: BTreeMap<String, String> = ctx.client.get(&format!("{path}&resolved=true"))?;
    // The port is this computer's to say.
    if std::env::var_os("PORT").is_some() {
        all.remove("PORT");
    }
    eprintln!("Running here, with the variables of {}.", ctx.env);
    crate::local::run(&command, all)
}

pub fn variables(ctx: &Ctx, shared: bool, set: Vec<String>, unset: Vec<String>) -> Result<()> {
    let path = variables_path(ctx, shared)?;
    let changed = !set.is_empty() || !unset.is_empty();
    let vars: BTreeMap<String, String> = if changed {
        let mut pairs = BTreeMap::new();
        for pair in &set {
            let (k, v) = pair
                .split_once('=')
                .ok_or_else(|| anyhow!("expected KEY=value, got {pair:?}"))?;
            pairs.insert(k.to_string(), v.to_string());
        }
        ctx.client
            .put(&path, &json!({ "set": pairs, "unset": unset }))?
    } else {
        ctx.client.get(&path)?
    };
    for (k, v) in &vars {
        say!("{k}={v}");
    }
    if changed && shared {
        say!("Saved. A service that refers to one, as in KEY=${{{{shared.KEY}}}}, picks it up on its next deploy.");
    } else if changed {
        say!("Saved. Run `freeway deploy` for the running app to pick this up.");
    } else if vars.is_empty() && shared {
        say!("No shared variables. Add one with `freeway variables --shared set KEY=value`.");
    } else if vars.is_empty() {
        say!("No variables set. Add one with `freeway variables set KEY=value`.");
    }
    Ok(())
}

pub fn domain(ctx: &Ctx, host: Option<String>, remove: bool) -> Result<()> {
    let base = format!("/services/{}/domains{}", ctx.service()?, ctx.q());
    match host {
        Some(host) if remove => {
            let domains: Vec<Domain> = ctx.client.get(&base)?;
            let d = domains
                .iter()
                .find(|d| d.host == host)
                .ok_or_else(|| anyhow!("{host} is not attached to this service"))?;
            let _: Value = ctx.client.delete(&format!("/domains/{}", d.id))?;
            say!("Removed {host}.");
        }
        Some(host) => {
            let d: Domain = ctx.client.post(&base, &json!({ "host": host }))?;
            say!("Attached {}. Point its DNS at this server.", d.host);
        }
        None => {
            let status: ServiceStatus =
                ctx.client
                    .get(&format!("/services/{}{}", ctx.service()?, ctx.q()))?;
            if status.service.is_worker() {
                say!("This service is a worker: it takes no requests and has no address.");
            } else {
                say!("{}", status.url);
            }
            for d in status.domains {
                // An older server does not say where a domain is served.
                say!("{}", if d.url.is_empty() { d.host } else { d.url });
            }
        }
    }
    Ok(())
}

pub fn status(ctx: &Ctx) -> Result<()> {
    let detail: ProjectDetail =
        ctx.client
            .get(&format!("/projects/{}{}", ctx.link.project, ctx.q()))?;
    say!("Project {} ({})", detail.project.name, ctx.env);
    if detail.services.is_empty() {
        say!("  No services yet. Deploy this folder with `freeway up`.");
    }
    for s in detail.services {
        let linked = if Some(&s.service.id) == ctx.link.service.as_ref() {
            "*"
        } else {
            " "
        };
        let state = s
            .active
            .as_ref()
            .or(s.latest.as_ref())
            .map(|d| d.status.as_str())
            .unwrap_or("not deployed");
        say!(
            "{linked} {:<24} {:<13} {}",
            s.service.name,
            state,
            if s.active.is_some() {
                s.url.as_str()
            } else {
                ""
            }
        );
        if let Some(e) = s
            .latest
            .as_ref()
            .filter(|d| d.status == "failed" || d.status == "crashed")
            .and_then(|d| d.error.as_ref())
        {
            say!("    {e}");
        }
    }
    Ok(())
}

pub fn set(ctx: &Ctx, input: ServiceInput) -> Result<()> {
    let sent = serde_json::to_value(&input)?;
    // These apply at once; the rest waits for a deploy.
    let at_once = ["tcp_port", "sleep_after", "deploy_on_push"];
    let nothing_waits = sent.as_object().is_some_and(|o| {
        o.values().any(|v| !v.is_null())
            && o.iter()
                .all(|(k, v)| v.is_null() || at_once.contains(&k.as_str()))
    });
    let svc: Service = ctx
        .client
        .patch(&format!("/services/{}", ctx.service()?), &sent)?;
    match (input.tcp_port, svc.tcp_port) {
        (Some(_), Some(port)) => say!(
            "Port {port} on the server now reaches {} as plain TCP, within a few seconds. \
             Anyone who can reach that port can connect: give the service a password.",
            svc.name
        ),
        (Some(_), None) => say!("The public port of {} is closed.", svc.name),
        _ => {}
    }
    match (input.sleep_after, svc.sleep_after) {
        (Some(_), Some(minutes)) => say!(
            "{} now sleeps after {minutes} min without a request. The next request wakes it \
             and waits while it starts.",
            svc.name
        ),
        (Some(_), None) => say!("{} now stays awake.", svc.name),
        _ => {}
    }
    match input.deploy_on_push {
        Some(true) => say!(
            "New commits in {}'s repository are deployed, starting with any that are waiting.",
            svc.name
        ),
        Some(false) => say!(
            "New commits in {}'s repository are no longer deployed by themselves. \
             `freeway deploy` deploys the newest one.",
            svc.name
        ),
        None => {}
    }
    if nothing_waits {
        return Ok(());
    }
    say!(
        "Updated {}. Run `freeway deploy` (or `freeway up`) to apply it.",
        svc.name
    );
    Ok(())
}

/// Create (or replace, or remove) the address and secret a git host uses to
/// say that the service's repository was pushed to.
/// Show which branch each environment is built from, after changing the one
/// of this folder's environment if asked to.
pub fn branch(ctx: &Ctx, name: Option<String>, remove: bool) -> Result<()> {
    let id = ctx.service()?;
    let change = name.is_some() || remove;
    let all: Vec<crate::model::EnvBranch> = if change {
        let path = format!("/services/{id}/branch{}", ctx.q());
        ctx.client.put(&path, &json!({ "branch": name }))?
    } else {
        ctx.client.get(&format!("/services/{id}/branches"))?
    };
    for b in &all {
        say!("{}", branch_line(b));
    }
    if name.is_some() {
        say!("The first deploy to an environment is yours to start: freeway deploy");
    }
    Ok(())
}

fn branch_line(b: &crate::model::EnvBranch) -> String {
    let branch = b.branch.as_deref().unwrap_or("(the default branch)");
    let when = if b.follows {
        "new commits are deployed"
    } else {
        "deployed only by hand"
    };
    format!("{:<16} {branch:<24} {when}", b.environment)
}

pub fn webhook(ctx: &Ctx, remove: bool, previews: bool) -> Result<()> {
    let path = format!("/services/{}/webhook", ctx.service()?);
    if remove {
        let _: Value = ctx.client.delete(&path)?;
        say!("Removed. Push notices for this service are refused from now on.");
        return Ok(());
    }
    let made: Value = ctx.client.post(&path, &json!({ "previews": previews }))?;
    say!(
        "Payload URL   <this server's public address>{}",
        made["path"].as_str().unwrap_or_default()
    );
    say!("Content type  application/json");
    say!(
        "Secret        {}",
        made["secret"].as_str().unwrap_or_default()
    );
    say!();
    say!("The secret is shown once; running this again replaces it.");
    say!("On GitLab, the secret goes in the field \"Secret token\".");
    if previews {
        say!("Add these as a webhook for push and pull request (GitLab: merge request) events.");
        say!("Each pull request from a branch of the repository is deployed to an environment");
        say!("of its own, pr-<number>, with production's variables, and removed when it closes.");
        say!("The project's other services are started there too.");
    } else {
        say!("Add these as a webhook for push events on the repository.");
    }
    Ok(())
}

/// Arguments as one shell line that means the same. A single argument is
/// taken as a line already (`freeway run "a && b"`); of several, each that
/// holds anything a shell would act on is quoted, so it arrives as typed.
pub fn shell_line(args: &[String]) -> String {
    if let [line] = args {
        return line.clone();
    }
    let plain = |arg: &str| {
        !arg.is_empty()
            && arg.bytes().all(|b| {
                b.is_ascii_alphanumeric()
                    || matches!(
                        b,
                        b'-' | b'_' | b'.' | b'/' | b':' | b'=' | b',' | b'@' | b'+' | b'%'
                    )
            })
    };
    args.iter()
        .map(|arg| {
            if plain(arg) {
                arg.clone()
            } else {
                format!("'{}'", arg.replace('\'', "'\\''"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Run one command in the linked service's live build, with its variables
/// and volume, and print what it prints.
pub fn run(ctx: &Ctx, command: Vec<String>) -> Result<()> {
    let line = shell_line(&command);
    // A command may run for a long time; the usual limit on a request is too short.
    let slow = http_builder()?.timeout(Duration::from_secs(960)).build()?;
    let res = slow
        .post(format!(
            "{}/services/{}/run{}",
            ctx.client.base,
            ctx.service()?,
            ctx.q()
        ))
        .bearer_auth(&ctx.client.token)
        .json(&json!({ "command": line, "stream": true }))
        .send()
        .with_context(|| format!("could not reach the freeway server at {}", ctx.client.base))?;
    if !res.status().is_success() {
        let status = res.status();
        let message = serde_json::from_str::<Value>(&res.text()?)
            .ok()
            .and_then(|v| v["error"].as_str().map(str::to_string))
            .unwrap_or_else(|| format!("the server answered {status}"));
        bail!(message);
    }
    let ok = show_run(std::io::BufReader::new(res), &mut crate::out::Output)?;
    if !ok {
        bail!("the command failed");
    }
    Ok(())
}

/// A shell in the linked service's live build: lines typed here are run
/// there, and what they print is shown as it comes.
pub fn shell(ctx: &Ctx, running: bool) -> Result<()> {
    let (inside, note) = if running {
        (
            "&running=true",
            "A shell inside the running container: what you change here, the app sees. \
             Type exit to leave.",
        )
    } else {
        (
            "",
            "A shell in the live build, with its variables and volume: in a new container, \
             not the running one (`--running` for that), or in the build's folder where \
             apps run as plain processes. Type exit to leave.",
        )
    };
    if let Some(why) = open(ctx, inside, note)? {
        eprintln!("The shell ended: {why}");
    }
    Ok(())
}

/// The linked database's own client, signed in: psql, mysql, mongosh or
/// redis-cli, whichever its image has. Reads a script when given one.
pub fn connect(ctx: &Ctx) -> Result<()> {
    let note = "Connecting inside the database's own container. \\q or exit leaves.";
    if let Some(why) = open(ctx, "&client=true", note)? {
        bail!("the database client ended: {why}");
    }
    Ok(())
}

/// Open a shell or another program on the server, join it to this terminal
/// until it ends, and return why it ended if that was not of itself.
fn open(ctx: &Ctx, what: &str, note: &str) -> Result<Option<String>> {
    use std::io::IsTerminal;
    let slow = http_builder()?.timeout(Duration::from_secs(3700)).build()?;
    let here = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    let size = crate::term::size().filter(|_| here);
    let res = slow
        .post(format!(
            "{}/services/{}/shell{}{}{}",
            ctx.client.base,
            ctx.service()?,
            ctx.q(),
            what,
            size.map_or(String::new(), |(rows, cols)| format!(
                "&rows={rows}&cols={cols}"
            ))
        ))
        .bearer_auth(&ctx.client.token)
        .send()
        .with_context(|| format!("could not reach the freeway server at {}", ctx.client.base))?;
    if !res.status().is_success() {
        let status = res.status();
        let message = serde_json::from_str::<Value>(&res.text()?)
            .ok()
            .and_then(|v| v["error"].as_str().map(str::to_string))
            .unwrap_or_else(|| format!("the server answered {status}"));
        bail!(message);
    }
    if here {
        eprintln!("{note}");
    }
    let (base, token) = (ctx.client.base.clone(), ctx.client.token.clone());
    // Held to the end, however that comes: then the terminal is put back.
    let mut raw = None;
    let ended = show_shell(
        std::io::BufReader::new(res),
        &mut crate::out::Output,
        |session, terminal| {
            let (base, token) = (base.clone(), token.clone());
            if terminal {
                raw = crate::term::Raw::enter();
            }
            let keys = raw.is_some();
            // Left running at the end: it may be waiting for a line that never comes.
            std::thread::spawn(move || {
                let http = reqwest::blocking::Client::new();
                let url = format!("{base}/shells/{session}/input");
                let send = |typed: Value| {
                    http.post(&url)
                        .bearer_auth(&token)
                        .json(&typed)
                        .send()
                        .is_ok_and(|r| r.status().is_success())
                };
                if !keys {
                    return type_lines(std::io::stdin().lock(), send);
                }
                std::thread::scope(|s| {
                    s.spawn(|| follow_size(size, crate::term::size, send));
                    type_keys(std::io::stdin().lock(), send);
                });
            });
        },
    )?;
    drop(raw);
    Ok(ended)
}

/// Send each line read to the shell, then say that no more will come.
/// Stops early when the shell no longer takes them.
fn type_lines(lines: impl std::io::BufRead, mut send: impl FnMut(Value) -> bool) {
    for line in lines.lines() {
        let Ok(line) = line else { break };
        if !send(json!({ "text": format!("{line}\n") })) {
            return;
        }
    }
    send(json!({ "end": true }));
}

/// Send what is typed as it comes, key by key.
fn type_keys(mut keys: impl std::io::Read, mut send: impl FnMut(Value) -> bool) {
    let mut buf = [0u8; 4096];
    let mut held = Vec::new();
    loop {
        match keys.read(&mut buf) {
            // Ctrl+Z, which the standard library takes for the end of the
            // input on a Windows console.
            Ok(0) if cfg!(windows) => held.push(0x1a),
            Ok(0) | Err(_) => break,
            Ok(n) => held.extend_from_slice(&buf[..n]),
        }
        let text = crate::server::deploy::whole_characters(&mut held);
        if !text.is_empty() && !send(json!({ "text": text })) {
            return;
        }
    }
    send(json!({ "end": true }));
}

/// Tell the shell whenever the terminal here has another size.
fn follow_size(
    mut known: Option<crate::server::engine::Size>,
    now: impl Fn() -> Option<crate::server::engine::Size>,
    send: impl Fn(Value) -> bool,
) {
    loop {
        std::thread::sleep(Duration::from_millis(300));
        let size = now();
        if size.is_some() && size != known {
            known = size;
            if !send(json!({ "size": size })) {
                return;
            }
        }
    }
}

/// Print a shell's output as the server sends it, calling `opened` with the
/// session's name, and whether it has a terminal, when the server says so. Returns why the shell ended, if
/// it did not just exit.
fn show_shell(
    lines: impl std::io::BufRead,
    out: &mut impl std::io::Write,
    mut opened: impl FnMut(String, bool),
) -> Result<Option<String>> {
    for line in lines.lines() {
        let line = line.context("the connection to the server was lost")?;
        if line.trim().is_empty() {
            continue;
        }
        let part: Value = serde_json::from_str(&line)
            .context("the server sent an answer freeway could not read")?;
        if let Some(session) = part["session"].as_str() {
            opened(session.to_string(), part["terminal"] == true);
        }
        if let Some(text) = part["out"].as_str() {
            out.write_all(text.as_bytes())?;
            out.flush()?;
        }
        if part["ok"].is_boolean() {
            return Ok(part["error"].as_str().map(str::to_string));
        }
    }
    bail!("the connection to the server was lost")
}

/// Print a command's output as the server sends it; true if it succeeded.
/// A server from before output was sent live answers with one object that
/// holds it all, and that is read too.
fn show_run(lines: impl std::io::BufRead, out: &mut impl std::io::Write) -> Result<bool> {
    let mut ok = None;
    for line in lines.lines() {
        let line = line.context("the connection to the server was lost")?;
        if line.trim().is_empty() {
            continue;
        }
        let part: Value = serde_json::from_str(&line)
            .context("the server sent an answer freeway could not read")?;
        if let Some(text) = part["out"].as_str().or(part["output"].as_str()) {
            out.write_all(text.as_bytes())?;
            out.flush()?;
        }
        if let Some(why) = part["error"].as_str() {
            writeln!(out, "{why}")?;
        }
        if let Some(done) = part["ok"].as_bool() {
            ok = Some(done);
        }
    }
    ok.ok_or_else(|| anyhow!("the connection to the server was lost before the command finished"))
}

/// List the linked service's scheduled commands with how each last went.
pub fn cron_list(ctx: &Ctx) -> Result<()> {
    let crons: Vec<crate::model::Cron> =
        ctx.client
            .get(&format!("/services/{}/crons{}", ctx.service()?, ctx.q()))?;
    if crons.is_empty() {
        say!("No schedules. Add one with: freeway cron add \"0 3 * * *\" -- <command>");
        return Ok(());
    }
    for cron in crons {
        let last = match (cron.last_run, cron.last_ok) {
            (None, _) => "not run yet".to_string(),
            (Some(_), None) => "running".to_string(),
            (Some(at), Some(ok)) => format!(
                "{} {} ago",
                if ok { "ok" } else { "FAILED" },
                ago(crate::server::db::now() - at)
            ),
        };
        say!(
            "{}  {:<15} {}  ({last})",
            cron.id,
            cron.schedule,
            cron.command
        );
        if cron.last_ok == Some(false) {
            for line in cron
                .last_output
                .as_deref()
                .unwrap_or_default()
                .lines()
                .rev()
                .take(5)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
            {
                say!("    {line}");
            }
        }
    }
    Ok(())
}

/// How long something still lasts, rounded up to the minute: two hours are
/// two hours, also a second after they began.
fn time_left(seconds: i64) -> String {
    ago((seconds + 59) / 60 * 60)
}

fn ago(seconds: i64) -> String {
    match seconds.max(0) {
        s if s < 120 => format!("{s} s"),
        s if s < 7200 => format!("{} min", s / 60),
        s if s < 172_800 => format!("{} h", s / 3600),
        s => format!("{} days", s / 86_400),
    }
}

pub fn cron_add(ctx: &Ctx, schedule: String, command: Vec<String>) -> Result<()> {
    let made: crate::model::Cron = ctx.client.post(
        &format!("/services/{}/crons{}", ctx.service()?, ctx.q()),
        &json!({ "schedule": schedule, "command": shell_line(&command) }),
    )?;
    say!(
        "Added schedule {}: {} (UTC) runs {}",
        made.id,
        made.schedule,
        made.command
    );
    Ok(())
}

/// Where the API keeps the linked project's alerts address.
fn alerts_path(ctx: &Ctx) -> String {
    format!("/projects/{}/alerts", ctx.link.project)
}

pub fn alerts_show(ctx: &Ctx) -> Result<()> {
    let set: Value = ctx.client.get(&alerts_path(ctx))?;
    match set["host"].as_str() {
        Some(host) => say!("Alerts go to {host}."),
        None => say!("No alerts are set."),
    }
    Ok(())
}

/// Show from where on an alert is sent, after making the changes given.
pub fn alerts_limits(ctx: &Ctx, new: crate::model::AlertLimitsInput) -> Result<()> {
    let path = format!("{}/limits", alerts_path(ctx));
    let limits = if new == Default::default() {
        ctx.client.get(&path)?
    } else {
        ctx.client.put(&path, &json!(new))?
    };
    say!("{}", limit_lines(&limits));
    Ok(())
}

fn limit_lines(limits: &crate::model::AlertLimits) -> String {
    let line = |name: &str, from: u32, what: &str| match from {
        0 => format!("{name:<11}off"),
        n => format!("{name:<11}{n}{what}"),
    };
    [
        line(
            "Memory",
            limits.memory_percent,
            "% of the service's own limit, for 5 minutes",
        ),
        line(
            "Processor",
            limits.cpu_percent,
            "% of one core, for 5 minutes",
        ),
        line(
            "Errors",
            limits.error_percent,
            "% of requests failed (5xx) in 5 minutes",
        ),
        line(
            "Slow",
            limits.slow_ms,
            " ms for 95% of the answers in 5 minutes",
        ),
    ]
    .join("\n")
}

pub fn alerts_set(ctx: &Ctx, url: String) -> Result<()> {
    let set: Value = ctx.client.put(&alerts_path(ctx), &json!({ "url": url }))?;
    say!(
        "Alerts go to {}. Try it with: freeway alerts test",
        set["host"].as_str().unwrap_or_default()
    );
    Ok(())
}

pub fn alerts_remove(ctx: &Ctx) -> Result<()> {
    let _: Value = ctx.client.delete(&alerts_path(ctx))?;
    say!("No alerts are set.");
    Ok(())
}

pub fn alerts_test(ctx: &Ctx) -> Result<()> {
    let sent: Value = ctx
        .client
        .post(&format!("{}/test", alerts_path(ctx)), &json!({}))?;
    let detail = sent["detail"].as_str().unwrap_or_default();
    if sent["delivered"] != true {
        bail!("the test message was not delivered: {detail}");
    }
    say!("The test message was delivered ({detail}).");
    Ok(())
}

/// What was done in the linked project, and with which token.
pub fn activity(ctx: &Ctx, limit: u32) -> Result<()> {
    let path = format!("/projects/{}/activity?limit={limit}", ctx.link.project);
    show_activity(&ctx.client.get::<Vec<_>>(&path)?, false)
}

/// The same for every project of the server, also those deleted since.
pub fn activity_everywhere(limit: u32) -> Result<()> {
    let path = format!("/activity?limit={limit}");
    show_activity(&Client::load()?.get::<Vec<_>>(&path)?, true)
}

fn show_activity(done: &[crate::model::Activity], everywhere: bool) -> Result<()> {
    if done.is_empty() {
        say!("Nothing has been noted yet.");
    }
    let now = crate::server::db::now();
    for act in done {
        let project = match (&act.project, everywhere) {
            (Some(name), true) => format!("{name}: "),
            _ => String::new(),
        };
        let outcome = act.outcome.as_ref().map(|how| format!(" ({how})"));
        say!(
            "{:<12} {:<14} {project}{}{}",
            format!("{} ago", ago(now - act.at)),
            act.who,
            act.what,
            outcome.unwrap_or_default()
        );
    }
    Ok(())
}

pub fn cron_remove(ctx: &Ctx, id: String) -> Result<()> {
    let _: Value = ctx.client.delete(&format!("/crons/{id}"))?;
    say!("Removed.");
    Ok(())
}

fn backups(ctx: &Ctx) -> Result<Vec<crate::model::Backup>> {
    ctx.client
        .get(&format!("/services/{}/backups{}", ctx.service()?, ctx.q()))
}

/// Wait until the server is done with a backup.
fn when_done(ctx: &Ctx, id: &str) -> Result<crate::model::Backup> {
    loop {
        let found = backups(ctx)?.into_iter().find(|b| b.id == id);
        match found {
            Some(b) if b.is_busy() => std::thread::sleep(Duration::from_millis(500)),
            Some(b) => return Ok(b),
            None => bail!("the backup is gone"),
        }
    }
}

pub fn backup_make(ctx: &Ctx) -> Result<()> {
    let begun: crate::model::Backup = ctx.client.post(
        &format!("/services/{}/backups{}", ctx.service()?, ctx.q()),
        &json!({}),
    )?;
    say!("Backing up the volume. The app is stopped meanwhile; requests wait.");
    let made = when_done(ctx, &begun.id)?;
    match (made.state.as_str(), made.error) {
        ("ready", None) => say!("Made backup {} ({}).", made.id, amount(made.size)),
        ("ready", Some(e)) => bail!("backup {} was made, but {e}", made.id),
        (_, e) => bail!("the backup failed: {}", e.unwrap_or_default()),
    }
    Ok(())
}

fn backup_schedule_path(ctx: &Ctx) -> Result<String> {
    Ok(format!(
        "/services/{}/backups/schedule{}",
        ctx.service()?,
        ctx.q()
    ))
}

pub fn backup_schedule(ctx: &Ctx, schedule: String, keep: u32) -> Result<()> {
    let set: crate::model::BackupSchedule = ctx.client.put(
        &backup_schedule_path(ctx)?,
        &json!({ "schedule": schedule, "keep": keep }),
    )?;
    say!(
        "The volume is backed up at {} (UTC) and the last {} are kept. The app is stopped for each one.",
        set.schedule,
        set.keep
    );
    Ok(())
}

pub fn backup_unschedule(ctx: &Ctx) -> Result<()> {
    let _: Value = ctx.client.delete(&backup_schedule_path(ctx)?)?;
    say!("No longer backed up on a schedule. The backups that were made stay.");
    Ok(())
}

pub fn backup_list(ctx: &Ctx) -> Result<()> {
    let set: Option<crate::model::BackupSchedule> = ctx.client.get(&backup_schedule_path(ctx)?)?;
    if let Some(set) = set {
        say!("On schedule: {} (UTC), keeping {}", set.schedule, set.keep);
    }
    let kept = backups(ctx)?;
    if kept.is_empty() {
        say!("No backups. Make one with: freeway backup");
    }
    for b in kept {
        let age = ago(crate::server::db::now() - b.created_at);
        let state = match b.state.as_str() {
            "ready" => amount(b.size),
            other => other.to_string(),
        };
        say!("{}  {age} ago  {state}  {}", b.id, b.kind);
        if let Some(e) = b.error {
            say!("    {e}");
        }
    }
    Ok(())
}

pub fn backup_restore(ctx: &Ctx, id: String) -> Result<()> {
    if !backups(ctx)?.iter().any(|b| b.id == id) {
        bail!("this service has no backup {id} (see: freeway backup list)");
    }
    let _: Value = ctx
        .client
        .post(&format!("/backups/{id}/restore"), &json!({}))?;
    say!("Restoring. What is there now is backed up first; requests wait.");
    if let Some(e) = when_done(ctx, &id)?.error {
        bail!("the restore failed: {e}");
    }
    say!("Restored. To go back, restore the newest one in: freeway backup list");
    Ok(())
}

pub fn backup_remove(ctx: &Ctx, id: String) -> Result<()> {
    let _: Value = ctx.client.delete(&format!("/backups/{id}"))?;
    say!("Removed.");
    Ok(())
}

pub fn backup_upload(ctx: &Ctx, file: PathBuf) -> Result<()> {
    let from =
        std::fs::File::open(&file).with_context(|| format!("could not open {}", file.display()))?;
    let made: crate::model::Backup = ctx.client.send(
        ctx.client
            .http
            .post(format!(
                "{}/services/{}/backups/upload{}",
                ctx.client.base,
                ctx.service()?,
                ctx.q()
            ))
            .timeout(Duration::from_secs(24 * 3600))
            .body(from),
    )?;
    say!(
        "Uploaded as backup {} ({}). Nothing is restored yet: freeway backup restore {}",
        made.id,
        amount(made.size),
        made.id
    );
    Ok(())
}

pub fn backup_download(ctx: &Ctx, id: String, file: PathBuf) -> Result<()> {
    let mut to = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&file)
        .with_context(|| format!("could not create {}", file.display()))?;
    let copied = ctx
        .client
        .download(&format!("/backups/{id}/download"), &mut to);
    drop(to);
    if copied.is_err() {
        // Half a backup must not look like one.
        let _ = std::fs::remove_file(&file);
    }
    say!("Saved {} ({}).", file.display(), amount(copied?));
    Ok(())
}

/// One line on an hour of samples, or nothing when there are none yet.
fn last_hour(past: &[crate::model::UsagePoint]) -> Option<String> {
    let peak = past.iter().map(|p| p.memory_bytes).max()?;
    let busiest = past.iter().map(|p| p.cpu_percent).fold(0.0, f64::max);
    let mean = past.iter().map(|p| p.cpu_percent).sum::<f64>() / past.len() as f64;
    let grew = |of: fn(&crate::model::UsagePoint) -> Option<u64>| {
        let known: Vec<u64> = past.iter().filter_map(of).collect();
        (!known.is_empty()).then(|| amount(moved(known.into_iter())))
    };
    let pair = |what, a, b: Option<String>, one, two| {
        let (a, b): (String, String) = Option::zip(a, b)?;
        Some(format!("; {what} {a} {one}, {b} {two}"))
    };
    let (came, went) = (grew(|p| p.network_in_bytes), grew(|p| p.network_out_bytes));
    let (read, written) = (grew(|p| p.disk_read_bytes), grew(|p| p.disk_write_bytes));
    Some(format!(
        "Last hour  memory peaked at {}; processor averaged {mean:.1}%, peaked at {busiest:.1}%{}{} ({} samples)",
        mib(peak),
        pair("network", came, went, "in", "out").unwrap_or_default(),
        pair("disk", read, written, "read", "written").unwrap_or_default(),
        past.len()
    ))
}

/// How much a running total grew over a row of readings. A total that
/// went down was started again from nothing (a new deployment), so all of
/// the new reading counts.
fn moved(totals: impl Iterator<Item = u64>) -> u64 {
    let mut sum = 0;
    let mut before: Option<u64> = None;
    for now in totals {
        if let Some(before) = before {
            sum += if now >= before { now - before } else { now };
        }
        before = Some(now);
    }
    sum
}

fn mib(bytes: u64) -> String {
    let mib = bytes as f64 / (1024.0 * 1024.0);
    if mib >= 1024.0 {
        format!("{:.1} GiB", mib / 1024.0)
    } else {
        format!("{mib:.0} MiB")
    }
}

/// A count of bytes in the decimal units the engine reports traffic in.
fn amount(bytes: u64) -> String {
    let b = bytes as f64;
    match bytes {
        0..=999 => format!("{bytes} B"),
        1_000..=999_999 => format!("{:.1} kB", b / 1e3),
        1_000_000..=999_999_999 => format!("{:.1} MB", b / 1e6),
        _ => format!("{:.1} GB", b / 1e9),
    }
}

/// One line on an hour of the requests the proxy counted.
fn requests_line(past: &[crate::model::RequestPoint]) -> String {
    let sum = |pick: fn(&crate::model::RequestPoint) -> u64| past.iter().map(pick).sum::<u64>();
    let requests = sum(|p| p.requests);
    if requests == 0 {
        return "Requests   none in the last hour".into();
    }
    let slowest = past.iter().map(|p| p.slowest_us).max().unwrap_or(0);
    let most = crate::model::percentile_us(past, 95)
        .map(|us| format!(" 95% within {},", millis(us)))
        .unwrap_or_default();
    format!(
        "Requests   {requests} in the last hour; {} refused (4xx), {} failed (5xx); answered in {} on average,{most} {} at the slowest",
        sum(|p| p.client_errors),
        sum(|p| p.server_errors),
        millis(sum(|p| p.total_us) / requests),
        millis(slowest)
    )
}

/// A time in milliseconds, with a decimal while it is short enough to matter.
fn millis(us: u64) -> String {
    let ms = us as f64 / 1000.0;
    if ms < 10.0 {
        format!("{ms:.1} ms")
    } else {
        format!("{ms:.0} ms")
    }
}

/// Show what was asked of the linked service and what it is using right now.
pub fn stats(ctx: &Ctx) -> Result<()> {
    // First, because the proxy's count is there also when the app is not.
    let asked: Vec<crate::model::RequestPoint> = ctx.client.get(&format!(
        "/services/{}/requests/history{}",
        ctx.service()?,
        ctx.q()
    ))?;
    say!("{}", requests_line(&asked));
    let usage: crate::model::Usage =
        ctx.client
            .get(&format!("/services/{}/usage{}", ctx.service()?, ctx.q()))?;
    say!("Processor  {:.1}% of one core", usage.cpu_percent);
    say!(
        "Memory     {} of {}",
        mib(usage.memory_bytes),
        mib(usage.memory_limit_bytes)
    );
    // What is not known is left out: no figure is not the same as none used.
    if let Some((came, went)) = usage.network_in_bytes.zip(usage.network_out_bytes) {
        say!(
            "Network    {} in, {} out since it started",
            amount(came),
            amount(went)
        );
    }
    if let Some((read, written)) = usage.disk_read_bytes.zip(usage.disk_write_bytes) {
        say!(
            "Disk       {} read, {} written since it started",
            amount(read),
            amount(written)
        );
    }
    let past: Vec<crate::model::UsagePoint> = ctx.client.get(&format!(
        "/services/{}/usage/history{}",
        ctx.service()?,
        ctx.q()
    ))?;
    if let Some(line) = last_hour(&past) {
        say!("{line}");
    }
    Ok(())
}

pub fn down(ctx: &Ctx) -> Result<()> {
    let _: Value = ctx.client.post(
        &format!("/services/{}/stop{}", ctx.service()?, ctx.q()),
        &json!({}),
    )?;
    say!("Stopped.");
    Ok(())
}

pub fn token_list() -> Result<()> {
    let tokens: Vec<TokenInfo> = Client::load()?.get("/tokens")?;
    let now = crate::server::db::now();
    for t in tokens {
        say!("{}", token_line(&t, now));
    }
    Ok(())
}

fn token_line(t: &TokenInfo, now: i64) -> String {
    let used = match t.used_at {
        Some(at) => format!("used {} ago", ago(now - at)),
        None => "never used".into(),
    };
    let only = t.project.as_ref().map(|p| format!("  (project {p} only)"));
    let ends = t.expires_at.map(|at| match at - now {
        left if left <= 0 => "  (expired)".to_string(),
        left => format!("  (expires in {})", time_left(left)),
    });
    format!(
        "{}  {:<7} {:<16} {}{}{}",
        t.id,
        t.role,
        used,
        t.name,
        only.unwrap_or_default(),
        ends.unwrap_or_default()
    )
}

/// A length of time as typed: a number of minutes, hours or days (`45m`,
/// `12h`, `30d`), in seconds.
pub fn length_of_time(typed: &str) -> Result<i64, String> {
    let wrong = || "give a number of minutes, hours or days, such as 45m, 12h or 30d".to_string();
    let unit = match typed.chars().last() {
        Some('m') => 60,
        Some('h') => 3600,
        Some('d') => 86_400,
        _ => return Err(wrong()),
    };
    let n: u32 = typed[..typed.len() - 1].parse().map_err(|_| wrong())?;
    Ok(i64::from(n) * unit)
}

pub fn token_create(
    name: String,
    role: String,
    project: Option<String>,
    expires_in: Option<i64>,
) -> Result<()> {
    let made: NewToken = Client::load()?.post(
        "/tokens",
        &json!({ "name": name, "role": role, "project": project, "expires_in": expires_in }),
    )?;
    let only = made.project.map(|p| format!(", project {p} only"));
    let left = made.expires_at.map(|at| at - crate::server::db::now());
    // A server from before tokens could end makes one that does not.
    if expires_in.is_some() && left.is_none() {
        let _: Value = Client::load()?.delete(&format!("/tokens/{}", made.id))?;
        bail!("this server is too old to make a token that expires, so none was made; update it first");
    }
    let ends = left.map(|s| format!(", expires in {}", time_left(s)));
    say!(
        "Created token {} ({}, {}{}{}). It is shown only this once:",
        made.name,
        made.id,
        made.role,
        only.unwrap_or_default(),
        ends.unwrap_or_default()
    );
    say!("{}", made.token);
    Ok(())
}

pub fn token_revoke(id: String) -> Result<()> {
    let _: Value = Client::load()?.delete(&format!("/tokens/{id}"))?;
    say!("Revoked. Anything still using that token is now refused.");
    Ok(())
}

pub fn environment(name: Option<String>, from: Option<String>) -> Result<()> {
    let mut link = read_link()?;
    let client = Client::load()?;
    let detail: ProjectDetail = client.get(&format!("/projects/{}", link.project))?;
    let Some(name) = name else {
        let current = link.environment.as_deref().unwrap_or("production");
        for e in detail.environments {
            say!("{} {}", if e.name == current { "*" } else { " " }, e.name);
        }
        return Ok(());
    };
    let exists = detail.environments.iter().any(|e| e.name == name);
    if exists && from.is_some() {
        bail!("there is already an environment {name}; --from is for a new one");
    }
    if !exists {
        let _: Environment = client.post(
            &format!("/projects/{}/environments", link.project),
            &json!({ "name": name, "from": from }),
        )?;
        match from {
            None => say!("Created environment {name}."),
            Some(from) => say!(
                "Created environment {name} with the variables of {from}. Look through them: a value typed in there, such as the address of a database, still points to the same place."
            ),
        }
    }
    link.environment = Some(name.clone());
    write_link(&link)?;
    say!("This folder now uses the {name} environment.");
    Ok(())
}

pub fn environment_delete(name: &str, yes: bool) -> Result<()> {
    if !yes {
        bail!("this stops everything in the {name} environment and deletes its deployments, variables, volumes and backups. Run it again with --yes to confirm.");
    }
    let mut link = read_link()?;
    let path = format!("/projects/{}/environments/{name}", link.project);
    let _: Value = Client::load()?.delete(&path)?;
    say!("Deleted environment {name}.");
    if link.environment.as_deref() == Some(name) {
        link.environment = None;
        write_link(&link)?;
        say!("This folder now uses the production environment.");
    }
    Ok(())
}

pub fn delete(ctx: &Ctx, whole_project: bool, yes: bool) -> Result<()> {
    let what = if whole_project {
        "the whole project and all of its services"
    } else if read_link()?.service == ctx.link.service {
        "the linked service"
    } else {
        "the service named with -s"
    };
    if !yes {
        bail!("this deletes {what}, including its deployments and variables. Run it again with --yes to confirm.");
    }
    if whole_project {
        let _: Value = ctx
            .client
            .delete(&format!("/projects/{}", ctx.link.project))?;
        let _ = std::fs::remove_file(LINK_FILE);
    } else {
        let _: Value = ctx
            .client
            .delete(&format!("/services/{}", ctx.service()?))?;
        // With `-s` it can be another one than this folder's own.
        let mut link = read_link()?;
        if link.service == ctx.link.service {
            link.service = None;
            write_link(&link)?;
        }
    }
    say!("Deleted.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_project_deleted_while_projects_are_listed_is_left_out() {
        use std::io::{Read, Write};
        // Answers each request with the next of these.
        fn server_of(answers: Vec<(u16, &'static str)>) -> super::Client {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            std::thread::spawn(move || {
                for (status, body) in answers {
                    let (mut asker, _) = listener.accept().unwrap();
                    let _ = asker.read(&mut [0; 4096]).unwrap();
                    let length = body.len();
                    write!(asker, "HTTP/1.1 {status} X\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n{body}").unwrap();
                }
            });
            super::Client::new(&base, "t").unwrap()
        }
        const ONE: &str = r#"[{"id":"a","name":"shop","created_at":1}]"#;
        const GONE: &str = r#"{"error":"project not found"}"#;
        let deleted = server_of(vec![(200, ONE), (404, GONE), (200, "[]")]);
        super::list_from(&deleted).unwrap();
        // One that is still there is not left out without a word.
        let trouble = server_of(vec![(200, ONE), (500, GONE), (200, ONE)]);
        assert!(super::list_from(&trouble).is_err());
    }

    #[test]
    fn a_length_of_time_is_minutes_hours_or_days() {
        for (typed, seconds) in [("45m", 2700), ("12h", 43_200), ("30d", 2_592_000)] {
            assert_eq!(length_of_time(typed), Ok(seconds));
        }
        for wrong in [
            "",
            "d",
            "30",
            "-1d",
            "1.5h",
            "30 d",
            "30é",
            "99999999999d",
            "1w",
        ] {
            assert!(length_of_time(wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn a_listed_token_says_when_it_was_used_and_when_it_ends() {
        let mut t = TokenInfo {
            id: "abc".into(),
            name: "ci".into(),
            created_at: 0,
            role: "deploy".into(),
            project: None,
            expires_at: None,
            used_at: None,
        };
        assert_eq!(token_line(&t, 1000), "abc  deploy  never used       ci");
        t.used_at = Some(700);
        t.expires_at = Some(1000 + 3 * 86_400);
        t.project = Some("shop".into());
        let line = token_line(&t, 1000);
        assert!(line.contains("used 5 min ago"), "{line}");
        assert!(
            line.ends_with("ci  (project shop only)  (expires in 3 days)"),
            "{line}"
        );
        // A second later it is not "2 days" yet.
        assert!(token_line(&t, 1001).ends_with("(expires in 3 days)"));
        assert_eq!(time_left(7199), "2 h");
        t.expires_at = Some(1000);
        assert!(token_line(&t, 1000).ends_with("(expired)"));
    }

    #[test]
    fn a_token_is_in_the_clear_only_on_plain_http_to_another_machine() {
        for yes in ["http://10.0.0.5:7878", "http://panel.example.com"] {
            assert!(in_the_clear(yes), "{yes}");
        }
        for no in [
            "https://panel.example.com",
            "http://127.0.0.1:7878",
            "http://localhost:7878",
            "http://[::1]:7878",
            "not an address",
        ] {
            assert!(!in_the_clear(no), "{no}");
        }
    }

    #[test]
    fn every_database_template_has_a_password_and_an_address_that_uses_it() {
        let made = std::cell::Cell::new(0);
        let secret = || {
            made.set(made.get() + 1);
            format!("secret{}", made.get())
        };
        for name in TEMPLATES.replace(" and ", ", ").split(", ") {
            made.set(0);
            let t = database(name, "db", secret).unwrap_or_else(|| panic!("no {name}"));
            let urls: Vec<&String> = t
                .vars
                .iter()
                .filter(|(k, _)| k.ends_with("_URL"))
                .map(|(_, v)| v)
                .collect();
            assert_eq!(urls.len(), 1, "{name}");
            // An S3 client is given the keys by themselves.
            let (at, key) = match name {
                "s3" => (format!("//db:{}", t.port), "SECRET_ACCESS_KEY"),
                _ => (format!(":secret1@db:{}", t.port), "PASSWORD"),
            };
            assert!(urls[0].contains(&at), "{name}: {}", urls[0]);
            assert!(
                t.vars
                    .iter()
                    .any(|(k, v)| k.ends_with(key) && v == "secret1"),
                "{name}"
            );
            assert!(t.image.contains(':'), "{name} names no version");
            assert!(t.volume.starts_with('/'), "{name} keeps nothing");
            // Never on a command line.
            assert!(t.start.is_none_or(|s| !s.contains("secret1")), "{name}");
        }
        let mysql = database("mysql", "db", random_secret).unwrap().vars;
        assert_ne!(mysql["MYSQL_PASSWORD"], mysql["MYSQL_ROOT_PASSWORD"]);
        assert!(database("oracle", "db", random_secret).is_none());
    }

    #[test]
    fn an_hour_of_samples_is_summed_up_in_one_line() {
        let point = |cpu_percent, mib: u64| crate::model::UsagePoint {
            at: 0,
            cpu_percent,
            memory_bytes: mib << 20,
            memory_limit_bytes: 4096 << 20,
            // The out total stands for traffic: memory in MiB, as kB.
            network_in_bytes: Some(0),
            network_out_bytes: Some(mib * 1000),
            disk_read_bytes: Some(0),
            disk_write_bytes: Some(mib),
        };
        assert_eq!(last_hour(&[]), None);
        // A plain process: what is not known is not said to be nothing.
        let plain = crate::model::UsagePoint {
            memory_bytes: 5 << 20,
            ..Default::default()
        };
        assert_eq!(
            last_hour(&[plain]).unwrap(),
            "Last hour  memory peaked at 5 MiB; processor averaged 0.0%, peaked at 0.0% (1 samples)"
        );
        // Out went 700 kB, 1536 kB, then back to 800 kB after a new start:
        // 836 kB more, then all 800 kB of the new total.
        assert_eq!(
            last_hour(&[point(1.0, 700), point(9.0, 1536), point(2.0, 800)]).unwrap(),
            "Last hour  memory peaked at 1.5 GiB; processor averaged 4.0%, peaked at 9.0%; network 0 B in, 1.6 MB out; disk 0 B read, 1.6 kB written (3 samples)"
        );
        // Samples from before traffic was kept say nothing: the first total
        // after them is where the count starts, not traffic of this hour.
        let mut old = point(1.0, 700);
        (old.network_in_bytes, old.network_out_bytes) = (None, None);
        (old.disk_read_bytes, old.disk_write_bytes) = (None, None);
        assert!(
            last_hour(&[old.clone(), old, point(1.0, 900), point(1.0, 950)])
                .unwrap()
                .contains("network 0 B in, 50.0 kB out; disk 0 B read, 50 B written (4 samples)")
        );
        assert_eq!(moved([].into_iter()), 0);
        assert_eq!(moved([5].into_iter()), 0, "one reading shows no change");
        assert_eq!(moved([5, 9, 9, 12].into_iter()), 7);
    }

    #[test]
    fn a_branch_is_listed_with_what_a_push_to_it_does() {
        let mut b = crate::model::EnvBranch {
            environment: "staging".into(),
            branch: Some("develop".into()),
            follows: true,
        };
        assert_eq!(
            branch_line(&b),
            "staging          develop                  new commits are deployed"
        );
        b.branch = None;
        b.follows = false;
        assert!(branch_line(&b).ends_with("(the default branch)     deployed only by hand"));
    }

    #[test]
    fn alert_limits_are_listed_with_their_units() {
        let limits = crate::model::AlertLimits {
            slow_ms: 500,
            ..Default::default()
        };
        assert_eq!(
            limit_lines(&limits),
            "Memory     90% of the service's own limit, for 5 minutes\n\
             Processor  off\n\
             Errors     off\n\
             Slow       500 ms for 95% of the answers in 5 minutes"
        );
    }

    #[test]
    fn an_hour_of_requests_is_summed_up_in_one_line() {
        let point = |requests, client_errors, server_errors, total_us, slowest_us| {
            crate::model::RequestPoint {
                at: 0,
                requests,
                client_errors,
                server_errors,
                total_us,
                slowest_us,
                times: Vec::new(),
            }
        };
        assert_eq!(requests_line(&[]), "Requests   none in the last hour");
        // The average is over all requests, not over the minutes.
        assert_eq!(
            requests_line(&[
                point(1200, 3, 0, 14_000_000, 90_000),
                point(4, 0, 1, 448_000, 340_000),
            ]),
            "Requests   1204 in the last hour; 3 refused (4xx), 1 failed (5xx); answered in 12 ms on average, 340 ms at the slowest"
        );
        assert!(requests_line(&[point(2, 0, 0, 3_000, 2_500)])
            .ends_with("answered in 1.5 ms on average, 2.5 ms at the slowest"));
        let mut timed = point(20, 0, 0, 60_000, 41_000);
        timed.times = [(1_000, 19), (41_000, 1)]
            .map(|(us, n)| (crate::model::time_bucket(us) as u16, n))
            .to_vec();
        assert!(requests_line(&[timed])
            .ends_with("answered in 3.0 ms on average, 95% within 1.0 ms, 41 ms at the slowest"));
    }

    #[test]
    fn the_link_file_is_kept_out_of_git_without_touching_tracked_files() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        // Not a repository: nothing to do.
        assert!(!keep_out_of_git(d));
        assert!(!d.join(".git").exists());
        // A worktree's .git is a file: left alone.
        std::fs::write(d.join(".git"), "gitdir: elsewhere").unwrap();
        assert!(!keep_out_of_git(d));
        std::fs::remove_file(d.join(".git")).unwrap();

        std::fs::create_dir_all(d.join(".git")).unwrap();
        assert!(keep_out_of_git(d), "the info folder is made if missing");
        let exclude = d.join(".git").join("info").join("exclude");
        assert_eq!(
            std::fs::read_to_string(&exclude).unwrap(),
            ".freeway.json\n"
        );
        assert!(!keep_out_of_git(d), "once is enough");

        // What was there stays, with or without a final newline.
        std::fs::write(&exclude, "# mine\n*.log").unwrap();
        assert!(keep_out_of_git(d));
        assert_eq!(
            std::fs::read_to_string(&exclude).unwrap(),
            "# mine\n*.log\n.freeway.json\n"
        );
        std::fs::write(&exclude, "/.freeway.json\n").unwrap();
        assert!(!keep_out_of_git(d));
    }

    #[test]
    fn amounts_of_traffic_read_in_the_engines_units() {
        assert_eq!(amount(0), "0 B");
        assert_eq!(amount(999), "999 B");
        assert_eq!(amount(1_000), "1.0 kB");
        assert_eq!(amount(4_100_000), "4.1 MB");
        assert_eq!(amount(2_500_000_000), "2.5 GB");
    }

    #[test]
    fn a_commands_output_is_shown_as_it_comes() {
        let show = |sent: &str| {
            let mut out = Vec::new();
            let ok = show_run(sent.as_bytes(), &mut out);
            (
                ok.map_err(|e| e.to_string()),
                String::from_utf8(out).unwrap(),
            )
        };
        let sent = "{\"out\":\"one\\n\"}\n\n{\"out\":\"two\\n\"}\n{\"ok\":true,\"error\":null}\n";
        assert_eq!(show(sent), (Ok(true), "one\ntwo\n".to_string()));
        let failed = "{\"out\":\"x\"}\n{\"ok\":false,\"error\":\"it exited with code 4\"}\n";
        assert_eq!(
            show(failed),
            (Ok(false), "xit exited with code 4\n".to_string())
        );
        // An older server: everything in one object.
        assert_eq!(
            show("{\"ok\":true,\"output\":\"all\\n\"}"),
            (Ok(true), "all\n".to_string())
        );
        // Cut off before the end, or not what was expected.
        assert!(show("{\"out\":\"half\"}\n")
            .0
            .unwrap_err()
            .contains("before the command finished"));
        assert!(show("<html>").0.unwrap_err().contains("could not read"));
    }

    #[test]
    fn arguments_reach_the_shell_as_typed() {
        let line =
            |args: &[&str]| shell_line(&args.iter().map(|a| a.to_string()).collect::<Vec<_>>());
        assert_eq!(line(&["npm", "run", "migrate"]), "npm run migrate");
        assert_eq!(
            line(&["npm run migrate && npm run seed"]),
            "npm run migrate && npm run seed"
        );
        assert_eq!(
            line(&["node", "-e", "console.log(\"a b\")"]),
            "node -e 'console.log(\"a b\")'"
        );
        assert_eq!(line(&["echo", "it's", ""]), "echo 'it'\\''s' ''");
        assert_eq!(
            line(&["echo", "$HOME", "a;b", "KEY=v"]),
            "echo '$HOME' 'a;b' KEY=v"
        );
    }

    #[test]
    fn slugs_are_valid_names() {
        for (raw, want) in [
            ("My App", "my-app"),
            ("__x__", "x"),
            ("", "app"),
            ("a..b", "a-b"),
            ("Ünï", "n"),
        ] {
            assert_eq!(slug(raw), want);
            assert!(crate::validate::name(&slug(raw)).is_ok());
        }
        assert!(crate::validate::name(&slug(&"ab-".repeat(30))).is_ok());
    }

    #[test]
    fn pack_respects_ignores() {
        let d = tempfile::tempdir().unwrap();
        let w = |p: &str, body: &str| {
            let path = d.path().join(p);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        };
        w("index.html", "hi");
        w("sub/a.txt", "a");
        w(".gitignore", "secret.txt\n");
        w("secret.txt", "s");
        w(".freewayignore", "notes/\n");
        w("notes/n.md", "n");
        w(".git/config", "c");
        w("node_modules/x/i.js", "x");
        w(".freeway.json", "{}");
        let bytes = pack(d.path()).unwrap();
        let mut names: Vec<String> = tar::Archive::new(flate2::read::GzDecoder::new(&bytes[..]))
            .entries()
            .unwrap()
            .map(|e| {
                e.unwrap()
                    .path()
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect();
        names.sort();
        assert_eq!(
            names,
            [".freewayignore", ".gitignore", "index.html", "sub/a.txt"]
        );
    }

    /// A server like freeway's, which closes a connection that has been quiet
    /// for `quiet`. Returns its address.
    fn quiet_closing_server(quiet: Duration) -> String {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                tx.send(listener.local_addr().unwrap()).unwrap();
                let app = axum::Router::new().route(
                    "/api/v1/echo",
                    axum::routing::post(|body: String| async move { body }),
                );
                let limits = crate::server::listen::Limits {
                    header_read: quiet,
                    max_connections: 16,
                };
                let _ = crate::server::listen::serve(listener, app, limits).await;
            });
        });
        format!("http://{}", rx.recv().unwrap())
    }

    #[test]
    fn a_request_after_a_quiet_time_does_not_use_a_closed_connection() {
        let quiet = Duration::from_millis(400);
        let server = quiet_closing_server(quiet);
        let mut client = Client::new(&server, "t").unwrap();
        // Scaled down: the client lets go of a connection sooner than the server does.
        client.http = http_client(quiet / 4).unwrap();
        for round in 0..3 {
            let back: Value = client.post("/echo", &json!({ "round": round })).unwrap();
            assert_eq!(back["round"], round);
            // Longer than the server waits, as when a large folder is packed.
            std::thread::sleep(quiet * 2);
        }
        // The real setting keeps the same order against the server's default.
        assert!(CONNECTION_IDLE * 4 <= Duration::from_secs(15));
    }

    #[test]
    fn keys_and_sizes_are_sent_as_they_come() {
        // Read a byte at a time, as a slow line would bring them.
        struct Slow<'a>(&'a [u8]);
        impl std::io::Read for Slow<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let Some((first, rest)) = self.0.split_first() else {
                    return Err(std::io::ErrorKind::Other.into());
                };
                (buf[0], self.0) = (*first, rest);
                Ok(1)
            }
        }
        let mut sent = Vec::new();
        type_keys(Slow("\u{3}\u{e9}".as_bytes()), |v| {
            sent.push(v);
            true
        });
        let wanted = [
            json!({ "text": "\u{3}" }),
            json!({ "text": "\u{e9}" }),
            json!({ "end": true }),
        ];
        assert_eq!(sent, wanted);
        // A shell that has gone takes nothing more.
        let mut tries = 0;
        type_keys(&b"ab"[..], |_| {
            tries += 1;
            false
        });
        assert_eq!(tries, 1);

        let sizes = std::cell::RefCell::new(vec![(30, 90), (24, 80), (24, 80)]);
        let told = std::cell::RefCell::new(Vec::new());
        follow_size(
            Some((24, 80)),
            || sizes.borrow_mut().pop(),
            |v| {
                told.borrow_mut().push(v);
                false
            },
        );
        assert_eq!(told.into_inner(), [json!({ "size": [30, 90] })]);
    }

    #[test]
    fn a_shell_shows_what_comes_and_sends_what_is_typed() {
        let sent = b"{\"session\":\"abc\"}\n\n{\"out\":\"one\\n\"}\n{\"out\":\"two\\n\"}\n{\"ok\":true,\"error\":null}\n{\"out\":\"late\"}\n";
        let (mut shown, mut sessions) = (Vec::new(), Vec::new());
        let ended = show_shell(&sent[..], &mut shown, |s, _| sessions.push(s)).unwrap();
        assert_eq!(ended, None);
        assert_eq!(String::from_utf8(shown).unwrap(), "one\ntwo\n");
        assert_eq!(sessions, ["abc"]);

        let failed = b"{\"ok\":false,\"error\":\"the command timed out\"}\n";
        let ended = show_shell(&failed[..], &mut Vec::new(), |_, _| {}).unwrap();
        assert_eq!(ended.as_deref(), Some("the command timed out"));
        // Cut off before the end, or not what a server sends.
        assert!(show_shell(&b"{\"out\":\"x\"}\n"[..], &mut Vec::new(), |_, _| {}).is_err());
        assert!(show_shell(&b"<html>\n"[..], &mut Vec::new(), |_, _| {}).is_err());

        // Each line goes as typed, then the end is said once.
        let mut typed = Vec::new();
        type_lines(&b"ls -la\r\necho hi\n"[..], |v| {
            typed.push(v.to_string());
            true
        });
        assert_eq!(
            typed,
            [
                r#"{"text":"ls -la\n"}"#,
                r#"{"text":"echo hi\n"}"#,
                r#"{"end":true}"#
            ]
        );
        // A shell that has gone takes nothing more, and is not told the end.
        let mut tries = 0;
        type_lines(&b"one\ntwo\n"[..], |_| {
            tries += 1;
            false
        });
        assert_eq!(tries, 1);
    }

    #[test]
    fn log_lines_are_filtered_whole_even_when_they_arrive_in_pieces() {
        // Nothing to look for: pieces pass through as they are.
        let mut all = LineFilter::new(None, false);
        assert_eq!(all.feed("one\ntw"), "one\ntw");
        assert_eq!(all.feed("o"), "o");
        assert_eq!(all.finish(), "");

        let mut some = LineFilter::new(Some("error".into()), false);
        // A line, and the text looked for, split between two pieces.
        assert_eq!(some.feed("an err"), "");
        assert_eq!(some.feed("or here\n"), "an error here\n");
        assert_eq!(
            some.feed("error 1\nfine\nERROR 2\nerror 3\nlast"),
            "error 1\nerror 3\n"
        );
        // The unfinished line does not match, and is dropped for good.
        assert_eq!(some.finish(), "");
        assert_eq!(some.feed("an error"), "");
        assert_eq!(some.finish(), "an error\n");
        assert_eq!(some.finish(), "");

        let mut any_case = LineFilter::new(Some("Error".into()), true);
        assert_eq!(
            any_case.feed("ERROR a\nfine\nerror b\n"),
            "ERROR a\nerror b\n"
        );

        let mut accented = LineFilter::new(Some("é".into()), true);
        assert_eq!(accented.feed("caf"), "");
        assert_eq!(accented.feed("é\ntea\nCAFÉ"), "café\n");
        assert_eq!(accented.finish(), "CAFÉ\n");
    }

    #[test]
    fn pack_refuses_an_empty_folder() {
        let d = tempfile::tempdir().unwrap();
        assert!(pack(d.path()).is_err());
    }
}
