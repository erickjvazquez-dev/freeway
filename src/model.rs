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

/// The branch a service is built from in one environment.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct EnvBranch {
    pub environment: String,
    /// None is the repository's own default.
    pub branch: Option<String>,
    /// Whether a new commit on it is deployed there by itself.
    pub follows: bool,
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
    /// The folder of the source that is the app, when it is not all of it.
    #[serde(default)]
    pub root: Option<String>,
    /// The app's Dockerfile, when it is not `Dockerfile`; from its folder.
    #[serde(default)]
    pub dockerfile: Option<String>,
    /// `true` for an app that takes no requests, such as one that reads a
    /// queue: it has no port to wait for, and no address.
    #[serde(default)]
    pub worker: Option<bool>,
    /// Whether the app is started again when it ends: `never` or
    /// `on-failure`; not set for always.
    #[serde(default)]
    pub restart: Option<String>,
}

impl Service {
    pub fn is_worker(&self) -> bool {
        self.worker == Some(true)
    }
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
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
pub struct Usage {
    /// Percent of one core (200 is two cores flat out).
    pub cpu_percent: f64,
    pub memory_bytes: u64,
    /// The service's limit, or the machine's memory if it has none.
    pub memory_limit_bytes: u64,
    /// Received and sent over the network, and read from and written to
    /// disk, since the containers or processes now running were started.
    /// Left out where it is not known: the network of a plain process, and
    /// on Windows its disk.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_in_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_out_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_read_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_write_bytes: Option<u64>,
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
    /// How many answers took about how long: the number of a time bucket (see
    /// `time_bucket`) and its count, without the empty ones. Missing for what
    /// was counted before these were kept.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub times: Vec<(u16, u64)>,
}

/// From where on a project's alerts address is told about a service. 0 is
/// never. What was stored before a field existed gets that field's default.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[serde(default)]
pub struct AlertLimits {
    /// Of the service's own memory limit; one without a limit is not watched.
    pub memory_percent: u32,
    /// Of one core, so a service busy on two uses 200.
    pub cpu_percent: u32,
    /// The share of requests answered with a 5xx status.
    pub error_percent: u32,
    /// The time 95% of the answers stay within.
    pub slow_ms: u32,
}

impl Default for AlertLimits {
    fn default() -> Self {
        AlertLimits {
            memory_percent: 90,
            cpu_percent: 0,
            error_percent: 0,
            slow_ms: 0,
        }
    }
}

/// Changes to those. What is left out stays as it is.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct AlertLimitsInput {
    pub memory_percent: Option<u32>,
    pub cpu_percent: Option<u32>,
    pub error_percent: Option<u32>,
    pub slow_ms: Option<u32>,
}

impl AlertLimits {
    /// These limits with changes made, or why the changes make no sense.
    pub fn with(self, new: AlertLimitsInput) -> Result<Self, String> {
        let pick = |new: Option<u32>, old: u32, most: u32, what: &str| match new {
            Some(n) if n > most => Err(format!("{what} can be {most} at most")),
            new => Ok(new.unwrap_or(old)),
        };
        Ok(AlertLimits {
            memory_percent: pick(new.memory_percent, self.memory_percent, 100, "memory")?,
            cpu_percent: pick(new.cpu_percent, self.cpu_percent, 100_000, "cpu")?,
            error_percent: pick(new.error_percent, self.error_percent, 100, "errors")?,
            slow_ms: pick(new.slow_ms, self.slow_ms, 3_600_000, "slow")?,
        })
    }
}

/// Answer times are counted in this many buckets. Those of several minutes
/// can be added up, which percentiles themselves cannot.
pub const TIME_BUCKETS: usize = 240;

/// The bucket for a time: one for each microsecond up to 8, then eight for
/// each doubling, so none is wider than an eighth of where it starts. The
/// last one also takes everything over an hour or so.
pub fn time_bucket(us: u64) -> usize {
    if us < 8 {
        return us as usize;
    }
    let doubling = us.ilog2() as usize;
    let eighth = (us >> (doubling - 3)) as usize & 7;
    ((doubling - 2) * 8 + eighth).min(TIME_BUCKETS - 1)
}

/// The longest time that belongs in a bucket.
fn bucket_end(bucket: usize) -> u64 {
    match bucket {
        0..=7 => bucket as u64,
        b if b >= TIME_BUCKETS - 1 => u64::MAX,
        b => ((9 + b as u64 % 8) << (b / 8 - 1)) - 1,
    }
}

/// The time that at least `percent` of the answers took no longer than, too
/// high by an eighth at most. Nothing when the times of some are missing: the
/// rest would speak for all of them.
pub fn percentile_us(points: &[RequestPoint], percent: u64) -> Option<u64> {
    let mut counts = std::collections::BTreeMap::<u16, u64>::new();
    for (bucket, n) in points.iter().flat_map(|p| &p.times) {
        *counts.entry(*bucket).or_default() += n;
    }
    let all: u64 = counts.values().sum();
    if all != points.iter().map(|p| p.requests).sum::<u64>() {
        return None;
    }
    let slowest = points.iter().map(|p| p.slowest_us).max()?;
    let mut left = (all * percent).div_ceil(100).max(1);
    for (bucket, n) in counts {
        if n >= left {
            return Some(bucket_end(bucket.into()).min(slowest));
        }
        left -= n;
    }
    None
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
    #[serde(default)]
    pub root: Option<String>,
    #[serde(default)]
    pub dockerfile: Option<String>,
    #[serde(default)]
    pub worker: Option<bool>,
    #[serde(default)]
    pub restart: Option<String>,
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

/// Something that was done through the API, and with which token.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Activity {
    pub at: i64,
    /// The token's name, as it was then.
    pub who: String,
    pub what: String,
    /// The project's name as it was then; none for what belongs to no project.
    pub project: Option<String>,
    /// How it ended, if not well: `failed` or `cut off`.
    #[serde(default)]
    pub outcome: Option<String>,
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
    /// When it stops working; none means never.
    #[serde(default)]
    pub expires_at: Option<i64>,
    /// When it was last used, to the minute; none means not yet, or not since
    /// the server began to note it.
    #[serde(default)]
    pub used_at: Option<i64>,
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
    /// When it stops working; none means never.
    #[serde(default)]
    pub expires_at: Option<i64>,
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

#[cfg(test)]
mod request_tests {
    use super::*;

    #[test]
    fn alert_limits_change_one_at_a_time_and_stay_in_range() {
        let new = |text: &str| serde_json::from_str::<AlertLimitsInput>(text).unwrap();
        let limits = AlertLimits::default()
            .with(new(r#"{"cpu_percent":250,"slow_ms":500}"#))
            .unwrap();
        assert_eq!((limits.memory_percent, limits.cpu_percent), (90, 250));
        let limits = limits.with(new(r#"{"memory_percent":0}"#)).unwrap();
        assert_eq!((limits.memory_percent, limits.slow_ms), (0, 500));
        for wrong in [
            r#"{"memory_percent":101}"#,
            r#"{"cpu_percent":100001}"#,
            r#"{"error_percent":101}"#,
            r#"{"slow_ms":3600001}"#,
        ] {
            assert!(limits.with(new(wrong)).unwrap_err().contains("at most"));
        }
        assert!(serde_json::from_str::<AlertLimitsInput>(r#"{"memry":1}"#).is_err());
        let old: AlertLimits = serde_json::from_str(r#"{"cpu_percent":5}"#).unwrap();
        assert_eq!((old.memory_percent, old.cpu_percent), (90, 5));
    }

    #[test]
    fn every_time_has_a_narrow_bucket_of_its_own_range() {
        let mut from = 0;
        for bucket in 0..TIME_BUCKETS - 1 {
            let end = bucket_end(bucket);
            assert_eq!(time_bucket(from), bucket, "from {from}");
            assert_eq!(time_bucket(end), bucket, "to {end}");
            assert!((end - from) * 8 <= from, "{from} to {end} is wide");
            from = end + 1;
        }
        assert!(from > 3_600_000_000, "an hour fits: {from}");
        assert_eq!(time_bucket(from), TIME_BUCKETS - 1);
        assert_eq!(time_bucket(u64::MAX), TIME_BUCKETS - 1);
        assert_eq!(bucket_end(TIME_BUCKETS - 1), u64::MAX);
    }

    #[test]
    fn a_percentile_is_taken_over_all_the_minutes_together() {
        let minute = |times: &[(u64, u64)]| RequestPoint {
            requests: times.iter().map(|t| t.1).sum(),
            slowest_us: times.iter().map(|t| t.0).max().unwrap(),
            times: times
                .iter()
                .map(|(us, n)| (time_bucket(*us) as u16, *n))
                .collect(),
            ..Default::default()
        };
        let hour = [minute(&[(1_000, 90), (90_000, 1)]), minute(&[(20_000, 9)])];
        let near = |percent, us: u64| {
            let got = percentile_us(&hour, percent).unwrap();
            assert!(got >= us && got <= us + us / 8, "{percent}%: {got}");
        };
        near(50, 1_000);
        near(90, 1_000);
        near(91, 20_000);
        near(99, 20_000);
        assert_eq!(
            percentile_us(&hour, 100),
            Some(90_000),
            "never over the slowest"
        );
        assert_eq!(percentile_us(&[minute(&[(5, 1)])], 1), Some(5));
        // Counted before times were kept.
        let old = RequestPoint {
            requests: 3,
            slowest_us: 9,
            ..Default::default()
        };
        assert_eq!(percentile_us(std::slice::from_ref(&old), 95), None);
        let mixed = [old, minute(&[(1_000, 90)])];
        assert_eq!(percentile_us(&mixed, 95), None, "not known for all of them");
        assert_eq!(percentile_us(&[], 95), None);
    }
}
