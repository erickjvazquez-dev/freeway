use anyhow::Context;
use clap::{Args, Parser, Subcommand};
use freeway::{cli, model::ServiceInput, project_file, server, staticserve};
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    name = "freeway",
    version,
    about = "Deploy apps to your own server: push a folder, get a URL."
)]
struct Cli {
    /// The environment to work in (default: production).
    #[arg(short, long, global = true)]
    environment: Option<String>,
    /// The service to work on, by name, instead of the one linked to this folder.
    #[arg(short, long, global = true)]
    service: Option<String>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Args)]
struct ServerArgs {
    /// Where the server keeps its database, builds and logs.
    #[arg(long, env = "FREEWAY_DATA_DIR")]
    data_dir: Option<PathBuf>,
    /// Address of the API and dashboard.
    #[arg(long, env = "FREEWAY_API_ADDR", default_value = "127.0.0.1:7878")]
    api_addr: String,
    /// Also serve the API and dashboard at this name, on the addresses that
    /// serve the apps, over HTTPS only (for example freeway.example.com).
    #[arg(long, env = "FREEWAY_API_DOMAIN")]
    api_domain: Option<String>,
    /// Address that serves the deployed apps.
    #[arg(long, env = "FREEWAY_PROXY_ADDR", default_value = "127.0.0.1:8080")]
    proxy_addr: String,
    /// Also serve the apps over HTTPS on this address (for example
    /// 0.0.0.0:443), with the certificates in <data-dir>/certs.
    #[arg(long, env = "FREEWAY_TLS_ADDR")]
    tls_addr: Option<String>,
    /// Get and renew HTTPS certificates automatically: letsencrypt,
    /// letsencrypt-staging, or the https:// address of another ACME directory.
    /// Needs --tls-addr, and the apps' plain-HTTP address reachable on port 80.
    #[arg(long, env = "FREEWAY_ACME", default_value = "off")]
    acme: String,
    /// Do not send plain-HTTP requests on to HTTPS for names that have a
    /// certificate.
    #[arg(long, env = "FREEWAY_KEEP_HTTP")]
    keep_http: bool,
    /// A contact address for the certificate authority (expiry warnings).
    #[arg(long, env = "FREEWAY_ACME_EMAIL")]
    acme_email: Option<String>,
    /// Trust this root certificate when talking to the ACME directory.
    #[arg(long, env = "FREEWAY_ACME_CA_FILE")]
    acme_ca_file: Option<PathBuf>,
    /// Apps are served at <service>.<project>.<base-domain>.
    #[arg(long, env = "FREEWAY_BASE_DOMAIN", default_value = "localhost")]
    base_domain: String,
    /// How apps run: docker, process (no isolation), or auto.
    #[arg(long, env = "FREEWAY_RUNTIME", default_value = "auto")]
    runtime: String,
    /// The container command to use (docker, podman, ...).
    #[arg(long, env = "FREEWAY_CONTAINER_CLI", default_value = "docker")]
    container_cli: String,
    /// Seconds a new deployment has to start answering.
    #[arg(long, env = "FREEWAY_HEALTH_TIMEOUT", default_value_t = 120)]
    health_timeout: u64,
    /// Largest accepted upload, in MiB.
    #[arg(long, env = "FREEWAY_MAX_UPLOAD_MB", default_value_t = 200)]
    max_upload_mb: usize,
    /// Most output stored per deployment, in MiB. Output beyond it is dropped.
    #[arg(long, env = "FREEWAY_MAX_LOG_MB", default_value_t = 16)]
    max_log_mb: u64,
    /// Seconds a client has to send a complete request head.
    #[arg(long, env = "FREEWAY_HEADER_TIMEOUT", default_value_t = 15)]
    header_timeout: u64,
    /// Open connections allowed on each of the two ports.
    #[arg(long, env = "FREEWAY_MAX_CONNECTIONS", default_value_t = 4096)]
    max_connections: usize,
    /// Seconds between checks of each service's repository for new commits,
    /// which are deployed when found. 0 turns the checks off.
    #[arg(long, env = "FREEWAY_REPO_POLL", default_value_t = 60)]
    repo_poll: u64,
    /// Keep the container engine's build cache under this many GB: after each
    /// deploy the oldest of it is removed. The engine has one cache, so this
    /// includes what other programs on this machine have built. 0 leaves it alone.
    #[arg(long, env = "FREEWAY_BUILD_CACHE_GB", default_value_t = 0)]
    build_cache_gb: u64,
    /// A folder on another disk (or a network drive) that gets a copy of every
    /// backup, and once a day of the server's own database. It must exist.
    #[arg(long, env = "FREEWAY_COPY_BACKUPS_TO", value_name = "FOLDER")]
    copy_backups_to: Option<PathBuf>,
    /// Address of a proxy in front of freeway whose X-Forwarded-For and
    /// X-Forwarded-Proto are passed on to apps. Repeat it, or separate with commas.
    #[arg(long, env = "FREEWAY_TRUSTED_PROXIES", value_delimiter = ',')]
    trusted_proxy: Vec<std::net::IpAddr>,
    /// Shut down cleanly when standard input closes (for supervisors that hold a pipe).
    #[arg(long)]
    stop_on_stdin_close: bool,
    /// Also write what the server says to this file. At 5 MiB it becomes
    /// <FILE>.old and a new one is begun.
    #[arg(long, env = "FREEWAY_LOG_FILE", value_name = "FILE")]
    log_file: Option<PathBuf>,
    /// Print what makes this system run the server with these settings from its
    /// start on, and exit: a systemd unit, a launchd agent (macOS) or a task
    /// (Windows).
    #[arg(long)]
    print_unit: bool,
}

/// The flags that start a server with these settings, including the ones that
/// came from FREEWAY_* variables.
fn server_flags(a: &ServerArgs, data_dir: &std::path::Path) -> Vec<String> {
    let mut flags = Vec::new();
    // One word each, so a value that starts with a dash is not read as a flag.
    let mut add = |name: &str, value: String| flags.push(format!("{name}={value}"));
    add("--data-dir", data_dir.to_string_lossy().into_owned());
    add("--api-addr", a.api_addr.clone());
    if let Some(name) = &a.api_domain {
        add("--api-domain", name.clone());
    }
    add("--proxy-addr", a.proxy_addr.clone());
    if let Some(addr) = &a.tls_addr {
        add("--tls-addr", addr.clone());
    }
    add("--acme", a.acme.clone());
    if let Some(email) = &a.acme_email {
        add("--acme-email", email.clone());
    }
    if let Some(file) = &a.acme_ca_file {
        add("--acme-ca-file", file.to_string_lossy().into_owned());
    }
    add("--base-domain", a.base_domain.clone());
    add("--runtime", a.runtime.clone());
    add("--container-cli", a.container_cli.clone());
    add("--health-timeout", a.health_timeout.to_string());
    add("--max-upload-mb", a.max_upload_mb.to_string());
    add("--max-log-mb", a.max_log_mb.to_string());
    add("--header-timeout", a.header_timeout.to_string());
    add("--max-connections", a.max_connections.to_string());
    add("--repo-poll", a.repo_poll.to_string());
    add("--build-cache-gb", a.build_cache_gb.to_string());
    if let Some(folder) = &a.copy_backups_to {
        add("--copy-backups-to", folder.to_string_lossy().into_owned());
    }
    for ip in &a.trusted_proxy {
        add("--trusted-proxy", ip.to_string());
    }
    if let Some(file) = &a.log_file {
        add("--log-file", file.to_string_lossy().into_owned());
    }
    if a.keep_http {
        flags.push("--keep-http".to_string());
    }
    flags
}

/// Print a unit for these settings instead of starting the server.
fn print_unit(mut a: ServerArgs) -> anyhow::Result<()> {
    // Never print a unit for settings the server would refuse.
    server::acme::directory_url(&a.acme).map_err(anyhow::Error::msg)?;
    let data_dir = std::path::absolute(a.data_dir.clone().unwrap_or_else(cli::default_data_dir))?;
    if let Some(file) = &a.acme_ca_file {
        a.acme_ca_file = Some(std::path::absolute(file)?);
    }
    if let Some(folder) = &a.copy_backups_to {
        a.copy_backups_to = Some(std::path::absolute(folder)?);
    }
    // systemd keeps what a service prints; elsewhere it would be lost.
    a.log_file = match a.log_file.take() {
        Some(file) => Some(std::path::absolute(file)?),
        None if cfg!(target_os = "linux") => None,
        None => Some(data_dir.join("server.log")),
    };
    let exe = std::env::current_exe()?;
    let exe = exe.to_string_lossy();
    let flags = server_flags(&a, &data_dir);
    let var = |name: &str| std::env::var(name).ok();
    let unit = if cfg!(windows) {
        let user = var("USERNAME").unwrap_or_default();
        let user = match var("USERDOMAIN") {
            Some(domain) if !user.is_empty() => format!("{domain}\\{user}"),
            _ => user,
        };
        freeway::unit::windows_task(&exe, &user, &flags)
    } else if cfg!(target_os = "macos") {
        freeway::unit::launchd(&exe, &var("PATH").unwrap_or_default(), &flags)
    } else {
        let user = var("USER").or_else(|| var("LOGNAME"));
        freeway::unit::systemd(&exe, user.as_deref(), &flags)
    }
    .map_err(anyhow::Error::msg)?;
    freeway::out::print(format_args!("{unit}"));
    Ok(())
}

#[derive(Args, Default)]
struct ServiceFlags {
    /// Run this container image.
    #[arg(long)]
    image: Option<String>,
    /// Build from this git repository.
    #[arg(long)]
    repo: Option<String>,
    #[arg(long)]
    branch: Option<String>,
    /// The folder of the source that is the app, such as apps/web. Only a
    /// commit that changes something in it is deployed by itself.
    #[arg(long, value_name = "FOLDER")]
    root: Option<String>,
    /// The Dockerfile to build from, when it has another name or place
    /// (docker runtime).
    #[arg(long, value_name = "FILE")]
    dockerfile: Option<String>,
    /// The command that starts the app.
    #[arg(long)]
    start: Option<String>,
    /// The command that builds the app.
    #[arg(long)]
    build: Option<String>,
    /// The port the app listens on inside its container.
    #[arg(long)]
    port: Option<u16>,
    /// A path that must answer before a deployment goes live.
    #[arg(long)]
    healthcheck: Option<String>,
    /// Mount a persistent volume at this path.
    #[arg(long)]
    volume: Option<String>,
    /// The most memory the service may use, in MiB (0 for no limit).
    #[arg(long)]
    memory: Option<u32>,
    /// The most processor time it may use, in cores, such as 0.5 or 2
    /// (0 for no limit).
    #[arg(long)]
    cpus: Option<f64>,
    /// How many copies to run at once, with requests shared between them
    /// (1 for a single copy).
    #[arg(long)]
    replicas: Option<u32>,
    /// Open this port on the server and pass plain TCP connections to the
    /// service, for a database or anything else that is not HTTP (0 closes
    /// it). Takes effect within seconds, without a deploy.
    #[arg(long)]
    tcp_port: Option<u16>,
    /// Stop the service after this many minutes without a request, and
    /// start it again on the next one, which waits while it starts (0 keeps
    /// it awake). Takes effect without a deploy.
    #[arg(long, value_name = "MINUTES")]
    sleep_after: Option<u32>,
    /// Whether a new commit in the service's repository is deployed by
    /// itself: on or off. Takes effect without a deploy.
    #[arg(long, value_name = "on|off", value_parser = clap::builder::BoolishValueParser::new())]
    deploy_on_push: Option<bool>,
    /// For an app that takes no requests, such as a bot or one that reads a
    /// queue: on or off. It gets no address, and is live once it has stayed
    /// up for a few seconds.
    #[arg(long, value_name = "on|off", value_parser = clap::builder::BoolishValueParser::new())]
    worker: Option<bool>,
    /// Whether the app is started again when it ends: always, on-failure or
    /// never. One that is not and that ended well is "finished".
    #[arg(long, value_parser = ["always", "on-failure", "never"])]
    restart: Option<String>,
}

impl From<ServiceFlags> for ServiceInput {
    fn from(f: ServiceFlags) -> Self {
        ServiceInput {
            name: None,
            image: f.image,
            repo: f.repo,
            branch: f.branch,
            root: f.root,
            dockerfile: f.dockerfile,
            start_command: f.start,
            build_command: f.build,
            port: f.port,
            healthcheck_path: f.healthcheck,
            volume_path: f.volume,
            replicas: f.replicas,
            tcp_port: f.tcp_port,
            sleep_after: f.sleep_after,
            deploy_on_push: f.deploy_on_push,
            worker: f.worker,
            restart: f.restart,
            memory_mb: f.memory,
            cpu_milli: f
                .cpus
                .map(|c| (c.clamp(0.0, 4096.0) * 1000.0).round() as u32),
        }
    }
}

#[derive(Subcommand)]
enum VarCmd {
    /// Set variables: KEY=value ...
    Set { pairs: Vec<String> },
    /// Set all the variables of a .env file.
    Import {
        #[arg(default_value = ".env")]
        file: PathBuf,
    },
    /// Remove variables.
    Unset { keys: Vec<String> },
}

#[derive(Subcommand)]
enum ConfigCmd {
    /// Write the file from what the server has. Values of variables are
    /// left out of it.
    Pull {
        #[arg(long, default_value = freeway::project_file::FILE)]
        file: PathBuf,
        /// Write over a file that is there
        #[arg(long)]
        force: bool,
    },
    /// Show what would change on the server to match the file
    Plan {
        #[arg(long, default_value = freeway::project_file::FILE)]
        file: PathBuf,
        /// Also remove variables, domains, schedules and volumes that are
        /// not in the file
        #[arg(long)]
        remove: bool,
        /// End with exit code 2 if there is anything to change (for CI)
        #[arg(long)]
        check: bool,
    },
    /// Change the server to match the file, and deploy what that touches
    Apply {
        #[arg(long, default_value = freeway::project_file::FILE)]
        file: PathBuf,
        /// Also remove variables, domains, schedules and volumes that are
        /// not in the file. Services are never removed.
        #[arg(long)]
        remove: bool,
        /// Without this the plan is shown and nothing is changed
        #[arg(long)]
        yes: bool,
        /// Save the changes and leave the deploys to you
        #[arg(long)]
        no_deploy: bool,
    },
}

#[derive(Subcommand)]
enum CronCmd {
    /// Run a command in the service on a schedule (five cron fields, UTC):
    /// freeway cron add "0 3 * * *" -- npm run cleanup
    Add {
        schedule: String,
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    /// Remove a schedule by its id
    Remove { id: String },
}

#[derive(Subcommand)]
enum BackupCmd {
    /// Back up on a schedule (five cron fields, UTC):
    /// freeway backup schedule "0 3 * * *" --keep 7
    Schedule {
        schedule: String,
        /// How many of these backups are kept; older ones are deleted
        #[arg(long, default_value_t = 7)]
        keep: u32,
    },
    /// Stop backing up on a schedule
    Unschedule,
    /// List the backups of the linked service
    List,
    /// Put the data of a backup back. What is there now is backed up first.
    Restore { id: String },
    /// Save a backup to a file (.tar.gz)
    Download { id: String, file: PathBuf },
    /// Take a downloaded backup in, from this server or another
    Upload { file: PathBuf },
    /// Delete a backup
    Remove { id: String },
}

#[derive(Subcommand)]
enum AlertsCmd {
    /// Send alerts to this address: freeway alerts set https://...
    Set { url: String },
    /// Stop sending alerts
    Remove,
    /// Send a test message to the address now
    Test,
    /// Show or change from where on a service is reported; "off" is never
    Limits {
        /// Percent of the service's own memory limit
        #[arg(long, value_name = "PERCENT|off", value_parser = number_or_off)]
        memory: Option<u32>,
        /// Percent of one processor core
        #[arg(long, value_name = "PERCENT|off", value_parser = number_or_off)]
        cpu: Option<u32>,
        /// Percent of requests that fail (5xx)
        #[arg(long, value_name = "PERCENT|off", value_parser = number_or_off)]
        errors: Option<u32>,
        /// Milliseconds that 95% of the answers stay within
        #[arg(long, value_name = "MS|off", value_parser = number_or_off)]
        slow: Option<u32>,
    },
}

/// A number, where "off" is 0.
fn number_or_off(given: &str) -> Result<u32, String> {
    match given {
        "off" => Ok(0),
        n => n.parse().map_err(|_| "give a whole number, or off".into()),
    }
}

#[derive(Subcommand)]
enum TokenCmd {
    /// List the tokens of this server, when each was last used and when it ends
    List,
    /// Create a token, for a teammate or for CI. It is shown once.
    Create {
        name: String,
        /// What the token may do: `admin` (everything), `deploy` (look, and
        /// deploy or roll back: for CI) or `read` (look only; neither of the
        /// last two can read variables)
        #[arg(long, default_value = "admin", value_parser = ["admin", "deploy", "read"])]
        role: String,
        /// Limit the token to this one project. It cannot see the others,
        /// make projects, or manage tokens.
        #[arg(long)]
        project: Option<String>,
        /// Stop accepting it after this long, such as 45m, 12h or 30d. Without
        /// this it works until it is revoked.
        #[arg(long, value_name = "TIME", value_parser = cli::length_of_time)]
        expires: Option<i64>,
    },
    /// Revoke a token by its id
    Revoke { id: String },
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the freeway server.
    Server(ServerArgs),
    #[command(hide = true)]
    StaticServe { dir: PathBuf },
    /// The shell in a terminal the server opened
    #[cfg(windows)]
    #[command(hide = true)]
    ConsoleShell,
    /// Run one app for the server and stop it when the server goes away
    #[command(hide = true)]
    Supervise {
        #[arg(long = "static")]
        static_dir: Option<PathBuf>,
        #[arg(long)]
        shell: Option<String>,
        /// Where to note the app's process id while it runs
        #[arg(long)]
        pid_file: Option<PathBuf>,
        /// The most memory the app may use, in MiB
        #[arg(long)]
        memory_mb: Option<u32>,
        /// The most processor time it may use, in thousandths of a core
        #[arg(long)]
        cpu_milli: Option<u32>,
        /// The control group that holds it to them, on Linux
        #[arg(long)]
        group: Option<PathBuf>,
    },
    /// Save the server address and token. With no flags, logs in to a server on this machine.
    Login {
        #[arg(long)]
        server: Option<String>,
        #[arg(long)]
        token: Option<String>,
        #[arg(long)]
        data_dir: Option<PathBuf>,
    },
    /// Create a project and link this folder to it.
    Init { name: Option<String> },
    /// List every project and its services.
    List,
    /// Link this folder to an existing project (and service).
    Link {
        project: String,
        service: Option<String>,
    },
    /// Add a service: an image, a repository, or a template (postgres, mysql, mongodb,
    /// redis, s3).
    Add {
        name: String,
        #[arg(long)]
        template: Option<String>,
        #[command(flatten)]
        flags: ServiceFlags,
    },
    /// Deploy this folder.
    Up {
        /// Do not wait for the deployment to finish.
        #[arg(short, long)]
        detach: bool,
    },
    /// Deploy the linked service again, or roll back to an earlier deployment.
    Deploy {
        /// An earlier deployment to run again.
        deployment: Option<String>,
        #[arg(short, long)]
        detach: bool,
    },
    /// Show the log of the latest deployment.
    Logs {
        #[arg(short, long)]
        follow: bool,
        #[arg(long)]
        deployment: Option<String>,
        /// Show only the lines that contain this text (plain text, not a pattern)
        #[arg(long, value_name = "TEXT")]
        grep: Option<String>,
        /// With --grep: match whatever the case
        #[arg(short = 'i', long, requires = "grep")]
        ignore_case: bool,
    },
    /// Show or change the linked service's variables.
    Variables {
        /// The environment's shared ones instead, which every service can
        /// refer to as ${{shared.KEY}}
        #[arg(long, global = true)]
        shared: bool,
        #[command(subcommand)]
        cmd: Option<VarCmd>,
    },
    /// Show the service's addresses, or attach a custom domain.
    Domain {
        host: Option<String>,
        /// Detach the domain instead.
        #[arg(long)]
        remove: bool,
    },
    /// Show the project's services and their state.
    Status,
    /// Change the linked service's settings.
    Set {
        #[command(flatten)]
        flags: ServiceFlags,
    },
    /// Keep the project's services in one file, freeway.toml: write it, compare
    /// the server with it, or change the server to match it.
    Config {
        #[command(subcommand)]
        cmd: ConfigCmd,
    },
    /// Show which branch each environment is built from, or have this folder's
    /// environment follow one: freeway branch develop
    Branch {
        name: Option<String>,
        /// Undo that: build from the service's own branch, and only by hand
        #[arg(long, conflicts_with = "name")]
        remove: bool,
    },
    /// Set up deploys the moment a repository is pushed to: prints the
    /// address and secret to give the git host.
    Webhook {
        /// Stop accepting push notices for this service.
        #[arg(long)]
        remove: bool,
        /// Also deploy each pull request to an environment of its own.
        #[arg(long, conflicts_with = "remove")]
        previews: bool,
    },
    /// Run one command in the linked service's live build, with its
    /// variables and volume: freeway run -- npm run migrate
    Run {
        /// On this computer instead, with the service's variables but not
        /// its volume or network: freeway run --local -- npm run dev
        #[arg(long)]
        local: bool,
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    /// Open a shell in the linked service's live build.
    Shell {
        /// Inside the container that is running now, to look at the app as
        /// it is, instead of in a new container of the same build
        #[arg(long)]
        running: bool,
    },
    /// Open the linked database's own client, signed in: psql, mysql,
    /// mongosh or redis-cli. Takes a script too: freeway connect < seed.sql
    Connect,
    /// List the linked service's scheduled commands, or change them.
    Cron {
        #[command(subcommand)]
        cmd: Option<CronCmd>,
    },
    /// Back up the linked service's volume, or list, restore, download and remove backups.
    Backup {
        #[command(subcommand)]
        cmd: Option<BackupCmd>,
    },
    /// Show where the project's alerts go (failed deployments and crashed
    /// services), or change it.
    Alerts {
        #[command(subcommand)]
        cmd: Option<AlertsCmd>,
    },
    /// Show who did what in the project: the token's name, newest first.
    Activity {
        /// Every project of the server, also deleted ones, and its tokens.
        #[arg(long)]
        all: bool,
        /// How many to show, 1000 at most.
        #[arg(long, default_value_t = 30)]
        limit: u32,
    },
    /// Show the last hour's requests and what the linked service is using right now.
    Stats,
    /// Stop the linked service.
    Down,
    /// List environments, or switch this folder to one (created if new).
    Environment {
        name: Option<String>,
        /// Start a new environment with the variables of this one.
        #[arg(long, value_name = "ENVIRONMENT", requires = "name")]
        from: Option<String>,
        /// Delete the environment and everything in it, its data too.
        #[arg(long, requires = "name", conflicts_with = "from")]
        delete: bool,
        /// Confirm --delete.
        #[arg(long, requires = "delete")]
        yes: bool,
    },
    /// Manage the API tokens of the server
    Token {
        #[command(subcommand)]
        cmd: TokenCmd,
    },
    /// Delete the linked service, or the whole project.
    Delete {
        #[arg(long)]
        project: bool,
        #[arg(long)]
        yes: bool,
    },
}

fn runtime() -> anyhow::Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?)
}

fn main() {
    let args = Cli::parse();
    let env = args.environment;
    let service = args.service;
    let ctx = || cli::Ctx::load(env.clone()).and_then(|c| c.on_service(service.as_deref()));
    let result = match args.cmd {
        Cmd::Server(a) if a.print_unit => print_unit(a),
        Cmd::Server(a) => runtime().and_then(|rt| {
            if let Some(file) = a.log_file {
                freeway::out::also_to(file.clone())
                    .with_context(|| format!("the log file {}", file.display()))?;
            }
            let ran = rt.block_on(server::run(server::Config {
                data_dir: a.data_dir.unwrap_or_else(cli::default_data_dir),
                api_addr: a.api_addr,
                api_domain: a.api_domain.map(|name| name.to_ascii_lowercase()),
                proxy_addr: a.proxy_addr,
                base_domain: a.base_domain.to_ascii_lowercase(),
                runtime: a.runtime,
                container_cli: a.container_cli,
                health_timeout_secs: a.health_timeout,
                max_upload_mb: a.max_upload_mb,
                max_log_bytes: a.max_log_mb.max(1) * 1024 * 1024,
                header_timeout_secs: a.header_timeout,
                max_connections: a.max_connections,
                repo_poll_secs: a.repo_poll,
                build_cache_gb: a.build_cache_gb,
                copy_backups_to: a.copy_backups_to,
                tls_addr: a.tls_addr,
                acme: server::acme::directory_url(&a.acme).map_err(anyhow::Error::msg)?,
                keep_http: a.keep_http,
                acme_email: a.acme_email,
                acme_ca_file: a.acme_ca_file,
                trusted_proxies: a.trusted_proxy,
                stop_on_stdin_close: a.stop_on_stdin_close,
            }));
            // Not for ever: a read from another program cannot be called off.
            rt.shutdown_timeout(std::time::Duration::from_secs(3));
            ran
        }),
        #[cfg(windows)]
        Cmd::ConsoleShell => match server::pty::console_shell() {
            Ok(code) => std::process::exit(code),
            Err(e) => Err(e.into()),
        },
        Cmd::StaticServe { dir } => runtime().and_then(|rt| rt.block_on(staticserve::serve(dir))),
        Cmd::Supervise {
            static_dir,
            shell,
            pid_file,
            memory_mb,
            cpu_milli,
            group,
        } => runtime().and_then(|rt| {
            let limits = server::limits::Limits {
                memory_mb,
                cpu_milli,
            };
            let held = server::runtime::Held { limits, group };
            let code = rt
                .block_on(freeway::server::runtime::supervise(
                    static_dir, shell, pid_file, held,
                ))
                .map_err(anyhow::Error::msg)?;
            // Exit here, before the runtime is dropped: dropping it would wait
            // for the thread that is still blocked reading standard input.
            std::process::exit(code)
        }),
        Cmd::Login {
            server,
            token,
            data_dir,
        } => cli::login(server, token, data_dir),
        Cmd::Init { name } => cli::init(name),
        Cmd::List => cli::list(),
        Cmd::Link { project, service } => cli::link(project, service),
        Cmd::Add {
            name,
            template,
            flags,
        } => ctx().and_then(|c| cli::add(&c, name, template, flags.into())),
        Cmd::Up { detach } => cli::up(env.clone(), service.clone(), detach),
        Cmd::Deploy { deployment, detach } => {
            ctx().and_then(|c| cli::deploy(&c, deployment, detach))
        }
        Cmd::Logs {
            follow,
            deployment,
            grep,
            ignore_case,
        } => ctx().and_then(|c| cli::logs(&c, follow, deployment, grep, ignore_case)),
        Cmd::Variables { shared, cmd } => ctx().and_then(|c| match cmd {
            None => cli::variables(&c, shared, vec![], vec![]),
            Some(VarCmd::Set { pairs }) => cli::variables(&c, shared, pairs, vec![]),
            Some(VarCmd::Import { file }) => cli::import_variables(&c, shared, &file),
            Some(VarCmd::Unset { keys }) => cli::variables(&c, shared, vec![], keys),
        }),
        Cmd::Domain { host, remove } => ctx().and_then(|c| cli::domain(&c, host, remove)),
        Cmd::Status => ctx().and_then(|c| cli::status(&c)),
        Cmd::Set { flags } => ctx().and_then(|c| cli::set(&c, flags.into())),
        Cmd::Branch { name, remove } => ctx().and_then(|c| cli::branch(&c, name, remove)),
        Cmd::Webhook { remove, previews } => ctx().and_then(|c| cli::webhook(&c, remove, previews)),
        Cmd::Run {
            local: true,
            command,
        } => ctx().and_then(|c| cli::run_local(&c, command)),
        Cmd::Run { command, .. } => ctx().and_then(|c| cli::run(&c, command)),
        Cmd::Shell { running } => ctx().and_then(|c| cli::shell(&c, running)),
        Cmd::Connect => ctx().and_then(|c| cli::connect(&c)),
        Cmd::Cron { cmd } => ctx().and_then(|c| match cmd {
            None => cli::cron_list(&c),
            Some(CronCmd::Add { schedule, command }) => cli::cron_add(&c, schedule, command),
            Some(CronCmd::Remove { id }) => cli::cron_remove(&c, id),
        }),
        Cmd::Backup { cmd } => ctx().and_then(|c| match cmd {
            None => cli::backup_make(&c),
            Some(BackupCmd::Schedule { schedule, keep }) => {
                cli::backup_schedule(&c, schedule, keep)
            }
            Some(BackupCmd::Unschedule) => cli::backup_unschedule(&c),
            Some(BackupCmd::List) => cli::backup_list(&c),
            Some(BackupCmd::Restore { id }) => cli::backup_restore(&c, id),
            Some(BackupCmd::Download { id, file }) => cli::backup_download(&c, id, file),
            Some(BackupCmd::Upload { file }) => cli::backup_upload(&c, file),
            Some(BackupCmd::Remove { id }) => cli::backup_remove(&c, id),
        }),
        Cmd::Activity { all: true, limit } => cli::activity_everywhere(limit),
        Cmd::Activity { limit, .. } => ctx().and_then(|c| cli::activity(&c, limit)),
        Cmd::Alerts { cmd } => ctx().and_then(|c| match cmd {
            None => cli::alerts_show(&c),
            Some(AlertsCmd::Set { url }) => cli::alerts_set(&c, url),
            Some(AlertsCmd::Remove) => cli::alerts_remove(&c),
            Some(AlertsCmd::Test) => cli::alerts_test(&c),
            Some(AlertsCmd::Limits {
                memory,
                cpu,
                errors,
                slow,
            }) => cli::alerts_limits(
                &c,
                freeway::model::AlertLimitsInput {
                    memory_percent: memory,
                    cpu_percent: cpu,
                    error_percent: errors,
                    slow_ms: slow,
                },
            ),
        }),
        Cmd::Config { cmd } => ctx().and_then(|c| match cmd {
            ConfigCmd::Pull { file, force } => project_file::pull(&c, &file, force),
            ConfigCmd::Plan {
                file,
                remove,
                check,
            } => {
                if project_file::show(&c, &file, remove)? && check {
                    std::process::exit(2);
                }
                Ok(())
            }
            ConfigCmd::Apply {
                file,
                remove,
                yes,
                no_deploy,
            } => project_file::apply(&c, &file, remove, yes, no_deploy),
        }),
        Cmd::Stats => ctx().and_then(|c| cli::stats(&c)),
        Cmd::Down => ctx().and_then(|c| cli::down(&c)),
        Cmd::Environment {
            name: Some(name),
            delete: true,
            yes,
            ..
        } => cli::environment_delete(&name, yes),
        Cmd::Environment { name, from, .. } => cli::environment(name, from),
        Cmd::Token { cmd } => match cmd {
            TokenCmd::List => cli::token_list(),
            TokenCmd::Create {
                name,
                role,
                project,
                expires,
            } => cli::token_create(name, role, project, expires),
            TokenCmd::Revoke { id } => cli::token_revoke(id),
        },
        Cmd::Delete { project, yes } => ctx().and_then(|c| cli::delete(&c, project, yes)),
    };
    if let Err(e) = result {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    /// Parse a `server` command line and rebuild its flags from what was read.
    fn rebuilt(flags: &[String]) -> Vec<String> {
        let line = ["freeway", "server"]
            .into_iter()
            .chain(flags.iter().map(String::as_str));
        let Cmd::Server(a) = Cli::try_parse_from(line).unwrap().cmd else {
            panic!("not the server command");
        };
        let data_dir = a.data_dir.clone().unwrap_or_else(cli::default_data_dir);
        server_flags(&a, &data_dir)
    }

    #[test]
    fn the_rebuilt_server_flags_carry_every_setting() {
        let settings = [
            ("--data-dir", "/srv/freeway"),
            ("--api-addr", "127.0.0.1:1111"),
            ("--api-domain", "freeway.example.com"),
            ("--proxy-addr", "0.0.0.0:80"),
            ("--tls-addr", "0.0.0.0:443"),
            ("--acme", "letsencrypt-staging"),
            ("--acme-email", "-ops@example.com"),
            ("--acme-ca-file", "/etc/ca.pem"),
            ("--base-domain", "apps.example.com"),
            ("--runtime", "process"),
            ("--container-cli", "podman"),
            ("--health-timeout", "7"),
            ("--max-upload-mb", "8"),
            ("--max-log-mb", "9"),
            ("--header-timeout", "10"),
            ("--max-connections", "11"),
            ("--repo-poll", "12"),
            ("--build-cache-gb", "13"),
            ("--copy-backups-to", "/mnt/other"),
            ("--log-file", "/var/log/freeway.log"),
            ("--trusted-proxy", "10.0.0.1"),
            ("--trusted-proxy", "::1"),
        ];
        let mut given: Vec<String> = settings
            .iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect();
        given.push("--keep-http".to_string());

        let first = rebuilt(&given);
        assert_eq!(rebuilt(&first), first);
        for (name, value) in settings {
            assert!(
                first.contains(&format!("{name}={value}")),
                "{name} {value} is missing from {first:?}"
            );
        }
        assert!(first.iter().any(|f| f == "--keep-http"), "{first:?}");
        assert_eq!(first.len(), given.len(), "{first:?}");
    }

    #[test]
    fn deploy_on_push_is_said_as_on_or_off() {
        let given = |word: &str| {
            let args = ["freeway", "set", "--deploy-on-push", word];
            match Cli::try_parse_from(args).ok()?.cmd {
                Cmd::Set { flags } => ServiceInput::from(flags).deploy_on_push,
                _ => None,
            }
        };
        assert_eq!(given("on"), Some(true));
        assert_eq!(given("off"), Some(false));
        assert_eq!(given("sometimes"), None);
    }

    #[test]
    fn switches_that_are_off_are_left_out() {
        let Cmd::Server(a) = Cli::try_parse_from(["freeway", "server"]).unwrap().cmd else {
            panic!("not the server command");
        };
        let flags = server_flags(&a, Path::new("/srv/freeway"));
        let has = |name: &str| flags.iter().any(|f| f == name);
        assert!(!has("--stop-on-stdin-close"), "{flags:?}");
        assert!(!has("--print-unit"), "{flags:?}");
        // These two can be switched on from the environment of whoever runs
        // the tests, so they are only expected to be absent when it is silent.
        for (name, variable) in [
            ("--tls-addr", "FREEWAY_TLS_ADDR"),
            ("--keep-http", "FREEWAY_KEEP_HTTP"),
        ] {
            if std::env::var_os(variable).is_none() {
                assert!(!has(name), "{flags:?}");
            }
        }
    }
}
