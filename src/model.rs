//! Types shared by the server's API and the CLI.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Project {
    pub id: String,
    pub name: String,
    pub created_at: i64,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Environment {
    pub id: String,
    pub project_id: String,
    pub name: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Service {
    pub id: String,
    pub project_id: String,
    pub name: String,
    /// A container image to run as-is (for example `postgres:16`).
    pub image: Option<String>,
    /// A git repository to clone and build.
    pub repo: Option<String>,
    pub branch: Option<String>,
    pub start_command: Option<String>,
    pub build_command: Option<String>,
    /// The port the app listens on inside its container.
    pub port: Option<u16>,
    pub healthcheck_path: Option<String>,
    /// Where the service's persistent volume is mounted.
    pub volume_path: Option<String>,
    pub created_at: i64,
    /// The most memory the service may use, in MiB.
    #[serde(default)]
    pub memory_mb: Option<u32>,
    /// The most processor time it may use, in thousandths of a core.
    #[serde(default)]
    pub cpu_milli: Option<u32>,
    /// How many copies run at once, when more than one.
    #[serde(default)]
    pub replicas: Option<u32>,
    /// A port on the server that reaches the service from outside as plain
    /// TCP, for a service that does not speak HTTP.
    #[serde(default)]
    pub tcp_port: Option<u16>,
    /// Minutes without a request after which the service is put to sleep;
    /// the next request wakes it.
    #[serde(default)]
    pub sleep_after: Option<u32>,
    /// `false` when new commits in the repository are not deployed by
    /// themselves; not set when they are.
    #[serde(default)]
    pub deploy_on_push: Option<bool>,
}

/// A copy of a service's volume.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Backup {
    pub id: String,
    pub service_id: String,
    pub environment_id: String,
    pub created_at: i64,
    /// Of the compressed file, in bytes.
    pub size: u64,
    /// Why it was made: `by hand`, `on schedule` or `before restoring <id>`.
    pub kind: String,
    /// `running`, `ready` or `failed`; `restoring` while its data is put
    /// into a new volume, then `starting` once the service uses that one.
    pub state: String,
    pub error: Option<String>,
}

/// When a service's volume is backed up by itself.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct BackupSchedule {
    pub service_id: String,
    pub environment_id: String,
    /// Five cron fields, in UTC.
    pub schedule: String,
    /// How many of the backups made this way are kept.
    pub keep: u32,
    /// When the last one was started, or when this was set.
    pub last_run: i64,
}

impl Backup {
    pub fn is_busy(&self) -> bool {
        matches!(self.state.as_str(), "running" | "restoring" | "starting")
    }
}

/// A command run in a service on a schedule.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Cron {
    pub id: String,
    pub service_id: String,
    pub environment_id: String,
    /// Five cron fields, in UTC.
    pub schedule: String,
    pub command: String,
    /// When it last started, in seconds since 1970.
    pub last_run: Option<i64>,
    /// How that run ended; empty while it is still going.
    pub last_ok: Option<bool>,
    /// The end of what that run printed.
    #[serde(default)]
    pub last_output: Option<String>,
}

/// What a running service is using right now.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Usage {
    /// Percent of one core (200 is two cores flat out).
    pub cpu_percent: f64,
    pub memory_bytes: u64,
    /// The service's limit, or the machine's memory if it has none.
    pub memory_limit_bytes: u64,
    /// Received and sent over the network, and read from and written to
    /// disk, since the containers now running were started.
    #[serde(default)]
    pub network_in_bytes: u64,
    #[serde(default)]
    pub network_out_bytes: u64,
    #[serde(default)]
    pub disk_read_bytes: u64,
    #[serde(default)]
    pub disk_write_bytes: u64,
}

/// What a service was using at one moment.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct UsagePoint {
    /// Seconds since 1970.
    pub at: i64,
    pub cpu_percent: f64,
    pub memory_bytes: u64,
    pub memory_limit_bytes: u64,
    /// The running totals at that moment, counted from when the
    /// containers then running were started. `None` for a sample taken
    /// before these were kept: unknown, which is not the same as nothing.
    #[serde(default)]
    pub network_in_bytes: Option<u64>,
    #[serde(default)]
    pub network_out_bytes: Option<u64>,
    #[serde(default)]
    pub disk_read_bytes: Option<u64>,
    #[serde(default)]
    pub disk_write_bytes: Option<u64>,
}

/// What the proxy answered for a service over a stretch of time.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct RequestPoint {
    /// Seconds since 1970, at the end of the stretch.
    pub at: i64,
    pub requests: u64,
    /// Answered with a 4xx status.
    pub client_errors: u64,
    /// Answered with a 5xx status.
    pub server_errors: u64,
    /// The time all the answers took together, and the longest one.
    pub total_us: u64,
    pub slowest_us: u64,
}

/// Fields a client may set on a service. An empty string (or port 0) clears a field.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct ServiceInput {
    pub name: Option<String>,
    pub image: Option<String>,
    pub repo: Option<String>,
    pub branch: Option<String>,
    pub start_command: Option<String>,
    pub build_command: Option<String>,
    pub port: Option<u16>,
    pub healthcheck_path: Option<String>,
    pub volume_path: Option<String>,
    /// 0 clears the limit.
    #[serde(default)]
    pub memory_mb: Option<u32>,
    #[serde(default)]
    pub cpu_milli: Option<u32>,
    /// Copies to run at once; 0 or 1 means one.
    #[serde(default)]
    pub replicas: Option<u32>,
    /// 0 closes the port.
    #[serde(default)]
    pub tcp_port: Option<u16>,
    /// Minutes without a request after which the service is put to sleep;
    /// the next request wakes it.
    #[serde(default)]
    pub sleep_after: Option<u32>,
    /// Whether a new commit in the repository is deployed by itself.
    #[serde(default)]
    pub deploy_on_push: Option<bool>,
}

/// Deployment statuses, in the order a healthy deployment passes through them:
/// `queued`, `building`, `deploying`, `active`. It ends as `removed` (replaced
/// or stopped), `failed` (never became healthy) or `crashed` (died while active).
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Deployment {
    pub id: String,
    pub service_id: String,
    pub environment_id: String,
    pub status: String,
    /// `upload`, `repo`, `image` or `redeploy`.
    pub source: String,
    /// What runs: an image tag (docker runtime) or a build id (process runtime).
    pub artifact: Option<String>,
    pub host_port: Option<u16>,
    pub error: Option<String>,
    pub created_at: i64,
    pub finished_at: Option<i64>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Domain {
    pub id: String,
    pub service_id: String,
    pub environment_id: String,
    pub host: String,
    /// Where the domain is served, filled in when it is listed.
    #[serde(default)]
    pub url: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ServiceStatus {
    pub service: Service,
    pub environment: String,
    pub url: String,
    pub active: Option<Deployment>,
    pub latest: Option<Deployment>,
    pub domains: Vec<Domain>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ProjectDetail {
    pub project: Project,
    pub environments: Vec<Environment>,
    pub services: Vec<ServiceStatus>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct VariablesUpdate {
    #[serde(default)]
    pub set: BTreeMap<String, String>,
    #[serde(default)]
    pub unset: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct LogChunk {
    pub data: String,
    pub next_offset: u64,
    pub status: String,
}

/// An API token as listed: never the token itself, which is not stored.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct TokenInfo {
    pub id: String,
    pub name: String,
    pub created_at: i64,
    /// `admin`, `deploy` or `read`.
    #[serde(default = "admin")]
    pub role: String,
    /// The name of the one project the token is for; none means all of them.
    #[serde(default)]
    pub project: Option<String>,
}

fn admin() -> String {
    "admin".into()
}

/// The answer to creating a token: the only time the token is shown.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct NewToken {
    pub id: String,
    pub name: String,
    pub token: String,
    #[serde(default = "admin")]
    pub role: String,
    #[serde(default)]
    pub project: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct NameInput {
    pub name: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct HostInput {
    pub host: String,
}

/// What the server writes to `<data-dir>/server.json` once it is listening.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ServerInfo {
    pub api: String,
    pub proxy: String,
    pub runtime: String,
}
