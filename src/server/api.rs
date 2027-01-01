//! The HTTP API. Everything under `/api/v1` needs a bearer token.

use super::{alerts, backup, db, deploy, hash_token, runtime, AppState};
use crate::{model::*, validate};
use axum::{
    body::Body,
    extract::{ConnectInfo, DefaultBodyLimit, Path, Query, Request, State},
    http::{header, HeaderValue, StatusCode},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{delete, get, post},
    Json, Router,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashMap},
    net::{IpAddr, SocketAddr},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

type St = State<Arc<AppState>>;

#[derive(Debug)]
pub struct ApiError(pub(super) StatusCode, pub(super) String);
type Res<T> = Result<Json<T>, ApiError>;

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

impl From<rusqlite::Error> for ApiError {
    fn from(e: rusqlite::Error) -> Self {
        if let rusqlite::Error::SqliteFailure(f, _) = &e {
            if f.code == rusqlite::ErrorCode::ConstraintViolation {
                return ApiError(StatusCode::CONFLICT, "that name is already in use".into());
            }
        }
        crate::warn!("database error: {e}");
        ApiError(StatusCode::INTERNAL_SERVER_ERROR, "internal error".into())
    }
}

fn bad(msg: impl Into<String>) -> ApiError {
    ApiError(StatusCode::BAD_REQUEST, msg.into())
}

fn missing(what: &str) -> ApiError {
    ApiError(StatusCode::NOT_FOUND, format!("{what} not found"))
}

#[derive(Deserialize)]
struct EnvQuery {
    environment: Option<String>,
}

#[derive(Deserialize)]
struct VariablesQuery {
    environment: Option<String>,
    /// As the app gets them: references looked up, and freeway's own added.
    #[serde(default)]
    resolved: bool,
}

#[derive(Deserialize)]
struct ShellQuery {
    environment: Option<String>,
    /// Open the shell inside the running container, not in a new one.
    #[serde(default)]
    running: bool,
    /// Not a shell but the database's own client, in the running container.
    #[serde(default)]
    client: bool,
    /// The size of the terminal to open it in, if there is to be one.
    rows: Option<u16>,
    cols: Option<u16>,
}

#[derive(Deserialize)]
struct LogQuery {
    offset: Option<u64>,
    /// Seconds to hold the request open while there is nothing new.
    wait: Option<u64>,
    /// The status the client last saw; another one counts as something new.
    seen: Option<String>,
}

/// Failed logins allowed from one address within `LOCKOUT` before it is
/// refused outright for the rest of that time.
pub const MAX_FAILED_LOGINS: u32 = 20;
pub const LOCKOUT: Duration = Duration::from_secs(60);
const MAX_TRACKED_ADDRESSES: usize = 10_000;

/// Counts failed logins per client address, so tokens cannot be guessed at
/// full speed and a flood of bad requests costs almost nothing to turn away.
#[derive(Default)]
pub struct LoginLimiter(Mutex<HashMap<IpAddr, (u32, Instant)>>);

impl LoginLimiter {
    /// True if this address has used up its failures and must wait.
    pub fn blocked(&self, ip: IpAddr, now: Instant) -> bool {
        let mut seen = self.0.lock().unwrap();
        match seen.get(&ip) {
            Some((_, since)) if now.duration_since(*since) >= LOCKOUT => {
                seen.remove(&ip);
                false
            }
            Some((n, _)) => *n >= MAX_FAILED_LOGINS,
            None => false,
        }
    }

    pub fn failed(&self, ip: IpAddr, now: Instant) {
        let mut seen = self.0.lock().unwrap();
        if seen.len() >= MAX_TRACKED_ADDRESSES {
            // Forget the ones whose time is up; if that is not enough, start over
            // rather than grow without limit.
            seen.retain(|_, (_, since)| now.duration_since(*since) < LOCKOUT);
            if seen.len() >= MAX_TRACKED_ADDRESSES {
                seen.clear();
            }
        }
        let entry = seen.entry(ip).or_insert((0, now));
        if now.duration_since(entry.1) >= LOCKOUT {
            *entry = (0, now);
        }
        entry.0 += 1;
    }
}

/// A request that changes something runs to its end, also when whoever made it
/// hangs up. Dropped where it stands, a stop could leave an app running that
/// is noted as gone. Output that nobody reads any more still ends what makes it.
async fn to_its_end(req: Request, next: Next) -> Response {
    if req.method().is_safe() {
        return next.run(req).await;
    }
    tokio::spawn(next.run(req)).await.unwrap_or_else(|e| {
        crate::warn!("a request failed: {e}");
        StatusCode::INTERNAL_SERVER_ERROR.into_response()
    })
}

async fn auth(State(st): St, req: Request, next: Next) -> Response {
    let ip = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0.ip());
    let now = Instant::now();
    // Checked before the token is looked at: while an address is locked out,
    // even a correct guess gets no answer.
    if ip.is_some_and(|ip| st.logins.blocked(ip, now)) {
        return ApiError(
            StatusCode::TOO_MANY_REQUESTS,
            "too many failed logins from this address. Wait a minute and try again.".into(),
        )
        .into_response();
    }
    let token = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|h| h.to_str().ok())
        .and_then(|h| h.strip_prefix("Bearer "));
    // Tokens are looked up by hash, so the comparison leaks nothing about a near miss.
    match token.and_then(|t| st.db.token_grant(&hash_token(t))) {
        // Said plainly: whoever asks held the real token.
        Some(grant) if grant.ended(db::now()) => ApiError(
            StatusCode::UNAUTHORIZED,
            "this token has expired; ask for a new one".into(),
        )
        .into_response(),
        Some(grant) if !may(&grant.role, req.method(), req.uri().path()) => ApiError(
            StatusCode::FORBIDDEN,
            format!(
                "this token ({}) may not do that; it takes a token that may do everything",
                grant.role
            ),
        )
        .into_response(),
        Some(db::Grant {
            project: Some(project),
            ..
        }) if !within(&st, &project, req.method(), req.uri().path()) => ApiError(
            StatusCode::FORBIDDEN,
            "this token is for one project only, and that is outside it".into(),
        )
        .into_response(),
        Some(grant) => {
            let mut req = req;
            let who = grant.name.clone();
            req.extensions_mut().insert(Scope(grant.project.clone()));
            req.extensions_mut().insert(grant);
            // Worked out first: what is deleted cannot be named afterwards.
            match act_of(&st, req.method(), req.uri()) {
                None => next.run(req).await,
                Some(act) => {
                    let noting = Noting {
                        st: st.clone(),
                        who,
                        act: Some(act),
                    };
                    noting.finish(next.run(req).await).await
                }
            }
        }
        None => {
            if let Some(ip) = ip {
                st.logins.failed(ip, now);
            }
            ApiError(StatusCode::UNAUTHORIZED, "missing or invalid token".into()).into_response()
        }
    }
}

/// What a request does, in words, and to which project.
#[derive(Debug)]
struct Act {
    what: String,
    project: Option<Project>,
    /// It makes something, whose name is in the answer.
    makes: bool,
}

/// What a request will have done if it succeeds; none for one that only
/// looks. Variables' names and values are never part of it, nor are commands:
/// either can hold a secret.
fn act_of(st: &AppState, method: &axum::http::Method, uri: &axum::http::Uri) -> Option<Act> {
    let path = uri.path();
    let path = path.strip_prefix("/api/v1").unwrap_or(path);
    let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
    let looks = matches!(method.as_str(), "GET" | "HEAD" | "OPTIONS");
    // A backup taken away is all of a service's data, so that is noted. What is
    // typed into a shell is not: that it was opened is.
    if (looks && !matches!(parts[..], ["backups", _, "download"])) || parts[0] == "shells" {
        return None;
    }
    let deployment = match parts[..] {
        ["deployments", id, ..] => st.db.deployment(id).ok().flatten(),
        _ => None,
    };
    let service_id = match parts[..] {
        ["services", id, ..] => Some(id.to_string()),
        ["deployments", ..] => deployment.as_ref().map(|d| d.service_id.clone()),
        [table, id, ..] => st.db.service_of(table, id),
        _ => None,
    };
    let svc = service_id.and_then(|id| st.db.service(&id).ok().flatten());
    let project = match (&svc, &parts[..]) {
        (Some(svc), _) => st.db.project(&svc.project_id).ok().flatten(),
        (None, ["projects", key, ..]) => st.db.project(key).ok().flatten(),
        _ => None,
    };
    let environment = match &deployment {
        Some(d) => st
            .db
            .environment_by_id(&d.environment_id)
            .ok()
            .flatten()
            .map(|e| e.name),
        None => Query::<EnvQuery>::try_from_uri(uri)
            .ok()
            .and_then(|q| q.0.environment),
    };
    let mut makes = false;
    let mut of_service = true;
    let words = match (method.as_str(), &parts[..]) {
        ("POST", ["services", _, "deploy" | "upload"]) => "deployed",
        ("POST", ["deployments", _, "redeploy"]) => "deployed an earlier version of",
        ("POST", ["services", _, "stop"]) => "stopped",
        ("POST", ["services", _, "run"]) => "ran a command in",
        ("POST", ["services", _, "shell"]) => "opened a shell in",
        ("PATCH", ["services", _]) => "changed the settings of",
        ("DELETE", ["services", _]) => "deleted the service",
        ("PUT", ["services", _, "variables"]) => "changed the variables of",
        ("PUT", ["services", _, "branch"]) => "changed the branch of",
        ("POST", ["services", _, "webhook"]) => "made a webhook for",
        ("DELETE", ["services", _, "webhook"]) => "removed the webhook of",
        ("POST", ["services", _, "domains"]) => "added a domain to",
        ("DELETE", ["domains", _]) => "removed a domain from",
        ("POST", ["services", _, "crons"]) => "added a scheduled command to",
        ("DELETE", ["crons", _]) => "removed a scheduled command from",
        ("POST", ["services", _, "backups"]) => "backed up",
        ("POST", ["services", _, "backups", "upload"]) => "uploaded a backup for",
        ("PUT", ["services", _, "backups", "schedule"]) => "scheduled backups of",
        ("DELETE", ["services", _, "backups", "schedule"]) => "ended the scheduled backups of",
        ("POST", ["backups", _, "restore"]) => "restored a backup of",
        ("GET" | "HEAD", ["backups", _, "download"]) => "downloaded a backup of",
        ("DELETE", ["backups", _]) => "removed a backup of",
        (method, parts) => {
            of_service = false;
            match (method, parts) {
                ("POST", ["projects"]) => {
                    makes = true;
                    "created the project"
                }
                ("POST", ["projects", _, "services"]) => {
                    makes = true;
                    "added the service"
                }
                ("POST", ["projects", _, "environments"]) => {
                    makes = true;
                    "created the environment"
                }
                ("POST", ["tokens"]) => {
                    makes = true;
                    "created the token"
                }
                ("DELETE", ["tokens", _]) => "revoked the token",
                ("DELETE", ["projects", _]) => "deleted the project",
                ("DELETE", ["projects", _, "environments", _]) => "deleted the environment",
                ("PUT", ["projects", _, "variables"]) => "changed the shared variables",
                ("PUT", ["projects", _, "alerts"]) => "set where alerts go",
                ("DELETE", ["projects", _, "alerts"]) => "turned alerts off",
                ("PUT", ["projects", _, "alerts", "limits"]) => "changed the alert limits",
                ("POST", ["projects", _, "alerts", "test"]) => "sent a test alert",
                // Something added later without words of its own is still noted.
                _ => "changed something",
            }
        }
    };
    let mut what = words.to_string();
    match (&parts[..], &svc) {
        (["tokens", id], _) => {
            let tokens = st.db.tokens().unwrap_or_default();
            if let Some(token) = tokens.into_iter().find(|t| t.id == *id) {
                what = format!("{what} {}", token.name);
            }
        }
        (["projects", _, "environments", name], _) => what = format!("{what} {name}"),
        (_, Some(svc)) if of_service => what = format!("{what} {}", svc.name),
        _ => {}
    }
    if let Some(name) = environment.filter(|name| name != "production") {
        what = format!("{what} in {name}");
    }
    Some(Act {
        what,
        project,
        makes,
    })
}

/// Notes what a request did once it is answered. If the client goes away
/// before that, the work may be done all the same, so that is noted as well:
/// hanging up must not be a way to stay out of the list.
struct Noting {
    st: Arc<AppState>,
    who: String,
    act: Option<Act>,
}

impl Noting {
    async fn finish(mut self, res: Response) -> Response {
        let status = res.status();
        // Refused or mistaken: nothing was done.
        if status.is_client_error() {
            self.act = None;
            return res;
        }
        let makes = self.act.as_ref().is_some_and(|act| act.makes);
        if !makes || !status.is_success() {
            self.note((!status.is_success()).then_some("failed"));
            return res;
        }
        // Small answers of this server's own, with the new thing's name.
        let (head, body) = res.into_parts();
        let Ok(bytes) = axum::body::to_bytes(body, 1 << 20).await else {
            return ApiError(
                StatusCode::INTERNAL_SERVER_ERROR,
                "the answer could not be put together".into(),
            )
            .into_response();
        };
        let made: Value = serde_json::from_slice(&bytes).unwrap_or_default();
        if let (Some(act), Some(name)) = (&mut self.act, made["name"].as_str()) {
            if act.what == "created the project" {
                let id = made["id"].as_str().unwrap_or_default();
                act.project = self.st.db.project(id).ok().flatten();
            } else {
                act.what = format!("{} {name}", act.what);
            }
        }
        self.note(None);
        Response::from_parts(head, bytes.into())
    }

    fn note(&mut self, outcome: Option<&str>) {
        let Some(act) = self.act.take() else { return };
        let entry = Activity {
            at: db::now(),
            who: self.who.clone(),
            what: act.what,
            project: act.project.as_ref().map(|p| p.name.clone()),
            outcome: outcome.map(str::to_string),
        };
        let id = act.project.as_ref().map(|p| p.id.as_str());
        if let Err(e) = self.st.db.add_activity(&entry, id) {
            crate::warn!("could not note what {} did: {e}", entry.who);
        }
    }
}

impl Drop for Noting {
    fn drop(&mut self) {
        self.note(Some("cut off"));
    }
}

#[derive(Deserialize)]
struct ActivityQuery {
    limit: Option<u32>,
}

impl ActivityQuery {
    fn limit(&self) -> u32 {
        self.limit.unwrap_or(50).min(1000)
    }
}

async fn get_activity(
    State(st): St,
    Path(key): Path<String>,
    Query(q): Query<ActivityQuery>,
) -> Res<Vec<Activity>> {
    let proj = project(&st, &key)?;
    Ok(Json(st.db.activity(Some(&proj.id), q.limit())?))
}

async fn get_all_activity(State(st): St, Query(q): Query<ActivityQuery>) -> Res<Vec<Activity>> {
    Ok(Json(st.db.activity(None, q.limit())?))
}

/// The roles a token can have.
pub const ROLES: [&str; 3] = ["admin", "deploy", "read"];

/// Whether a token with this role may make this request.
///
/// `admin` may do everything. `read` may look, but not at variables (they
/// hold secrets), at what is in a backup, at the list of tokens, or at who did
/// what. `deploy` may do what `read` may,
/// and also deploy: upload a folder, deploy again, or roll back. Anything
/// this function does not know is refused to all but `admin`.
pub fn may(role: &str, method: &axum::http::Method, path: &str) -> bool {
    use axum::http::Method;
    if role == "admin" {
        return true;
    }
    // Names and ids never need encoding. A path that uses it could read
    // differently here than where the request is carried out.
    if path.contains('%') {
        return false;
    }
    let path = path.strip_prefix("/api/v1").unwrap_or(path);
    let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
    let looks = *method == Method::GET
        && !matches!(
            parts[..],
            ["tokens"]
                | ["activity"]
                | ["projects", _, "activity"]
                | ["services" | "projects", _, "variables"]
                | ["backups", ..]
        );
    let deploys = *method == Method::POST
        && matches!(
            parts[..],
            ["services", _, "deploy" | "upload"] | ["deployments", _, "redeploy"]
        );
    match role {
        "read" => looks,
        "deploy" => looks || deploys,
        _ => false,
    }
}

/// The one project the token of this request is for, if it is limited to one.
#[derive(Clone)]
pub struct Scope(pub Option<String>);

/// Whether a request is inside the one project a token is for. Everything
/// that belongs to no project (tokens, new projects) is outside, and so is
/// anything this function does not know.
pub fn within(st: &AppState, project_id: &str, method: &axum::http::Method, path: &str) -> bool {
    // As in `may`: an encoded path could name another project to the handler.
    if path.contains('%') {
        return false;
    }
    let path = path.strip_prefix("/api/v1").unwrap_or(path);
    let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
    let owner = match parts[..] {
        // The list is cut down to the one project by its handler.
        ["projects"] => return *method == axum::http::Method::GET,
        // The server calls an alerts address from its own network, so only a
        // token for the whole server may set, try or remove one.
        ["projects", _, "alerts", ..] if *method != axum::http::Method::GET => return false,
        ["projects", key, ..] => st.db.project(key).ok().flatten().map(|p| p.id),
        ["services", id, ..] => st.db.service(id).ok().flatten().map(|s| s.project_id),
        ["deployments", id, ..] => st
            .db
            .deployment(id)
            .ok()
            .flatten()
            .and_then(|d| st.db.service(&d.service_id).ok().flatten())
            .map(|s| s.project_id),
        ["domains", id] => st.db.project_of("domains", id),
        ["crons", id] => st.db.project_of("crons", id),
        ["backups", id, ..] => st.db.project_of("backups", id),
        // A shell's session is a secret handed out when the shell was
        // opened, and opening it was checked.
        ["shells", _, "input"] => return true,
        _ => return false,
    };
    // Something that does not exist is answered the same for every token.
    owner.is_none_or(|owner| owner == project_id)
}

// Lookups shared by the handlers.

fn project(st: &AppState, key: &str) -> Result<Project, ApiError> {
    st.db.project(key)?.ok_or_else(|| missing("project"))
}

fn service(st: &AppState, id: &str) -> Result<Service, ApiError> {
    st.db.service(id)?.ok_or_else(|| missing("service"))
}

fn environment(st: &AppState, project_id: &str, q: &EnvQuery) -> Result<Environment, ApiError> {
    let name = q.environment.as_deref().unwrap_or("production");
    st.db.environment(project_id, name)?.ok_or_else(|| {
        ApiError(
            StatusCode::NOT_FOUND,
            format!("environment {name:?} not found"),
        )
    })
}

/// A service's custom domains, each with the address it is served at.
fn domains_of(st: &AppState, service_id: &str, env_id: &str) -> Result<Vec<Domain>, ApiError> {
    let mut domains = st.db.domains(service_id, env_id)?;
    for domain in &mut domains {
        domain.url = st.public_url(&domain.host);
    }
    Ok(domains)
}

fn status_of(
    st: &AppState,
    svc: Service,
    proj: &Project,
    env: &Environment,
) -> Result<ServiceStatus, ApiError> {
    let recent = st.db.deployments(&svc.id, &env.id, 20)?;
    Ok(ServiceStatus {
        url: if svc.is_worker() {
            String::new()
        } else {
            st.public_url(&st.default_host(&svc, proj, env))
        },
        environment: env.name.clone(),
        // A sleeping deployment is still the one in service.
        active: recent
            .iter()
            .find(|d| d.status == "active" || d.status == "asleep")
            .cloned(),
        latest: recent.first().cloned(),
        domains: domains_of(st, &svc.id, &env.id)?,
        service: svc,
    })
}

/// Deployments waiting or building at once: per service and environment, and
/// on the whole server. Past these, new ones are refused instead of piling up.
pub const MAX_QUEUED_PER_SERVICE: usize = 4;
pub const MAX_QUEUED: usize = 64;

fn queue_has_room(st: &AppState, svc: &Service, env: &Environment) -> Result<(), ApiError> {
    let (here, all) = st.db.in_flight(&svc.id, &env.id)?;
    if here >= MAX_QUEUED_PER_SERVICE {
        return Err(ApiError(
            StatusCode::TOO_MANY_REQUESTS,
            format!(
                "this service already has {here} deployments waiting. Try again when one finishes."
            ),
        ));
    }
    if all >= MAX_QUEUED {
        return Err(ApiError(
            StatusCode::TOO_MANY_REQUESTS,
            "the server is busy with other deployments. Try again shortly.".into(),
        ));
    }
    Ok(())
}

/// The file an upload is stored in while it arrives. It is removed unless it
/// is kept, also when the client goes away and the request is dropped.
struct Part(Option<PathBuf>);

impl Part {
    fn new(st: &AppState) -> Self {
        let name = format!("{}.part", db::new_id());
        Part(Some(st.cfg.data_dir.join("builds").join(name)))
    }

    fn path(&self) -> &std::path::Path {
        self.0.as_deref().unwrap_or(std::path::Path::new(""))
    }

    fn keep(mut self) -> PathBuf {
        self.0.take().unwrap_or_default()
    }
}

impl Drop for Part {
    fn drop(&mut self) {
        if let Some(path) = &self.0 {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Write an upload to disk as it arrives, so its size never sits in memory.
/// Refuses anything over `limit` bytes or that is not a gzip stream.
async fn store_upload(body: Body, part: &std::path::Path, limit: u64) -> Result<(), ApiError> {
    use futures_util::StreamExt;
    use tokio::io::AsyncWriteExt;
    let failed = |e: std::io::Error| {
        crate::warn!("cannot store upload: {e}");
        ApiError(
            StatusCode::INTERNAL_SERVER_ERROR,
            "could not store the upload".into(),
        )
    };
    let mut file = tokio::fs::File::create(part).await.map_err(failed)?;
    let mut stream = body.into_data_stream();
    let (mut total, mut head) = (0u64, Vec::<u8>::with_capacity(2));
    while let Some(chunk) = stream.next().await {
        // Covers a client that went away and a body over the size limit.
        let chunk = chunk.map_err(|_| {
            ApiError(
                StatusCode::PAYLOAD_TOO_LARGE,
                format!(
                    "the upload was cut short or is over the limit of {} MiB",
                    limit / (1024 * 1024)
                ),
            )
        })?;
        total += chunk.len() as u64;
        if total > limit {
            return Err(ApiError(
                StatusCode::PAYLOAD_TOO_LARGE,
                format!(
                    "the upload is over the limit of {} MiB",
                    limit / (1024 * 1024)
                ),
            ));
        }
        if head.len() < 2 {
            head.extend(chunk.iter().take(2 - head.len()));
            // A gzip stream starts with these two bytes.
            if head.len() == 2 && head != [0x1f, 0x8b] {
                return Err(bad("the upload must be a gzipped tarball"));
            }
        }
        file.write_all(&chunk).await.map_err(failed)?;
    }
    if total < 10 || head != [0x1f, 0x8b] {
        return Err(bad("the upload must be a gzipped tarball"));
    }
    file.flush().await.map_err(failed)
}

pub(super) fn start_deployment(
    st: &Arc<AppState>,
    svc: &Service,
    env: &Environment,
    source: &str,
    artifact: Option<&str>,
    upload: Option<PathBuf>,
) -> Result<Deployment, ApiError> {
    if let Err(full) = queue_has_room(st, svc, env) {
        if let Some(part) = &upload {
            let _ = std::fs::remove_file(part);
        }
        return Err(full);
    }
    let dep = st
        .db
        .create_deployment(&svc.id, &env.id, source, artifact)?;
    // Looked at once it is in the list: whoever deletes says so first and then
    // reads the list, so one of the two always sees the other. Otherwise an
    // app started now would run on with nothing left to stop it.
    if st.is_leaving(&svc.id) || st.is_leaving(&env.id) {
        let why = "the service or its environment is being deleted";
        let _ = st.db.set_status(&dep.id, "failed", Some(why));
        if let Some(part) = &upload {
            let _ = std::fs::remove_file(part);
        }
        return Err(ApiError(StatusCode::CONFLICT, why.into()));
    }
    let tarball = match upload {
        Some(part) => {
            let path = part.with_file_name(format!("{}.tgz", dep.id));
            if let Err(e) = std::fs::rename(&part, &path) {
                crate::warn!("cannot store upload: {e}");
                let _ = std::fs::remove_file(&part);
                let _ = st
                    .db
                    .set_status(&dep.id, "failed", Some("the upload could not be stored"));
                return Err(ApiError(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "could not store the upload".into(),
                ));
            }
            Some(path)
        }
        None => None,
    };
    tokio::spawn(deploy::run(st.clone(), dep.clone(), tarball));
    Ok(dep)
}

// Projects and environments.

async fn list_projects(State(st): St, scope: Option<axum::Extension<Scope>>) -> Res<Vec<Project>> {
    let mut all = st.db.projects()?;
    if let Some(axum::Extension(Scope(Some(only)))) = scope {
        all.retain(|p| p.id == only);
    }
    Ok(Json(all))
}

// Tokens.

async fn list_tokens(State(st): St) -> Res<Vec<TokenInfo>> {
    Ok(Json(st.db.tokens()?))
}

#[derive(Deserialize)]
struct TokenInput {
    name: String,
    /// `admin` when left out.
    role: Option<String>,
    /// The one project the token is for, by name or id; all when left out.
    project: Option<String>,
    /// For how many seconds it works; for good when left out.
    expires_in: Option<i64>,
}

/// The longest a token that ends may last: ten years.
const LONGEST_TOKEN: i64 = 10 * 366 * 86_400;

/// When a new token ends. One that ends cannot make one that outlasts it:
/// somebody let in for a day would otherwise let themselves in for good.
fn token_end(asked: Option<i64>, maker_ends: Option<i64>, now: i64) -> Result<Option<i64>, String> {
    let asked = match asked {
        Some(s) if !(60..=LONGEST_TOKEN).contains(&s) => {
            return Err("a token lasts at least a minute and at most ten years".into())
        }
        asked => asked.map(|s| now + s),
    };
    match (asked, maker_ends) {
        (Some(at), Some(end)) if at > end => Err(
            "the token you are using ends before that, and cannot make one that outlasts it".into(),
        ),
        (asked, end) => Ok(asked.or(end)),
    }
}

async fn create_token(
    State(st): St,
    axum::Extension(maker): axum::Extension<db::Grant>,
    Json(input): Json<TokenInput>,
) -> Res<NewToken> {
    validate::name(&input.name).map_err(bad)?;
    let role = input.role.unwrap_or_else(|| "admin".into());
    if !ROLES.contains(&role.as_str()) {
        return Err(bad("a token's role is admin, deploy or read"));
    }
    let only = match input.project.as_deref().filter(|p| !p.is_empty()) {
        Some(key) => Some(project(&st, key)?),
        None => None,
    };
    let expires_at = token_end(input.expires_in, maker.expires_at, db::now()).map_err(bad)?;
    let token = super::new_token();
    let id = st.db.insert_token_for(
        &input.name,
        &hash_token(&token),
        &role,
        only.as_ref().map(|p| p.id.as_str()),
        expires_at,
    )?;
    Ok(Json(NewToken {
        id,
        name: input.name,
        token,
        role,
        project: only.map(|p| p.name),
        expires_at,
    }))
}

async fn revoke_token(State(st): St, Path(id): Path<String>) -> Res<Value> {
    match st.db.revoke_token(&id)? {
        None => Err(missing("token")),
        Some(false) => Err(ApiError(
            StatusCode::CONFLICT,
            "this is the only token that may do everything. Create another one before revoking it."
                .into(),
        )),
        Some(true) => Ok(Json(json!({ "revoked": id }))),
    }
}

async fn create_project(State(st): St, Json(input): Json<NameInput>) -> Res<Project> {
    validate::name(&input.name).map_err(bad)?;
    Ok(Json(st.db.create_project(&input.name)?))
}

async fn get_project(
    State(st): St,
    Path(key): Path<String>,
    Query(q): Query<EnvQuery>,
) -> Res<ProjectDetail> {
    let proj = project(&st, &key)?;
    let env = environment(&st, &proj.id, &q)?;
    let services = st
        .db
        .services(&proj.id)?
        .into_iter()
        .map(|s| status_of(&st, s, &proj, &env))
        .collect::<Result<_, _>>()?;
    Ok(Json(ProjectDetail {
        environments: st.db.environments(&proj.id)?,
        services,
        project: proj,
    }))
}

async fn delete_project(State(st): St, Path(key): Path<String>) -> Res<Value> {
    let proj = project(&st, &key)?;
    // Held until the project is gone.
    let mut leaving = Vec::new();
    for svc in st.db.services(&proj.id)? {
        leaving.push(st.leaving(&svc.id));
        deploy::stop_in_flight(&st, &svc.id).await;
        deploy::stop_service(&st, &svc.id, None).await;
        remove_service_files(&st, &svc.id)?;
    }
    let networks = st
        .db
        .environments(&proj.id)?
        .iter()
        .map(|e| runtime::network_name(&proj.id, &e.name))
        .collect();
    {
        let st = st.clone();
        // After the containers are gone; a network in use is left by the engine.
        tokio::spawn(async move { st.runtime.remove("network", networks).await });
    }
    st.db.delete_project(&proj.id)?;
    st.rebuild_routes();
    Ok(Json(json!({ "deleted": proj.name })))
}

#[derive(Deserialize)]
struct NewEnvironment {
    name: String,
    /// The environment whose variables it starts with; none when left out.
    from: Option<String>,
}

async fn create_environment(
    State(st): St,
    Path(key): Path<String>,
    Json(input): Json<NewEnvironment>,
) -> Res<Environment> {
    let proj = project(&st, &key)?;
    validate::name(&input.name).map_err(bad)?;
    let from = match input.from {
        Some(_) => Some(environment(
            &st,
            &proj.id,
            &EnvQuery {
                environment: input.from,
            },
        )?),
        None => None,
    };
    let env = st.db.create_environment(&proj.id, &input.name)?;
    if let Some(from) = from {
        let copied = copy_shared_variables(&st, &from.id, &env.id).and_then(|()| {
            st.db
                .services(&proj.id)?
                .iter()
                .try_for_each(|svc| copy_variables(&st, &svc.id, &from.id, &env.id))
        });
        // All of them or no environment at all.
        if let Err(e) = copied {
            st.db.delete_environment(&env.id)?;
            return Err(e);
        }
    }
    Ok(Json(env))
}

fn copy_shared_variables(st: &AppState, from: &str, to: &str) -> Result<(), ApiError> {
    let copy = VariablesUpdate {
        set: st.db.shared_variables(from)?,
        ..Default::default()
    };
    Ok(st.db.update_shared_variables(to, &copy)?)
}

fn copy_variables(st: &AppState, service_id: &str, from: &str, to: &str) -> Result<(), ApiError> {
    let copy = VariablesUpdate {
        set: st.db.variables(service_id, from)?,
        ..Default::default()
    };
    Ok(st.db.update_variables(service_id, to, &copy)?)
}

/// Stop everything in an environment and remove it with its data.
async fn delete_environment(
    State(st): St,
    Path((key, name)): Path<(String, String)>,
) -> Res<Value> {
    let proj = project(&st, &key)?;
    let named = EnvQuery {
        environment: Some(name),
    };
    let env = environment(&st, &proj.id, &named)?;
    if env.name == "production" {
        return Err(ApiError(
            StatusCode::CONFLICT,
            "production is where commands go when no environment is named, so it only goes with the whole project".into(),
        ));
    }
    // Held until it is gone, so that nothing is deployed to it meanwhile.
    let _leaving = st.leaving(&env.id);
    for svc in st.db.services(&proj.id)? {
        remove_from_environment(&st, &svc.id, &env).await?;
    }
    drop_environment(&st, &env)?;
    Ok(Json(json!({ "deleted": env.name })))
}

/// Remove an environment that has nothing running in it any more.
fn drop_environment(st: &Arc<AppState>, env: &Environment) -> Result<(), ApiError> {
    st.db.delete_environment(&env.id)?;
    st.rebuild_routes();
    let (st, env) = (st.clone(), env.clone());
    tokio::spawn(async move {
        let network = runtime::network_name(&env.project_id, &env.name);
        // The containers are removed in the background too, and a network
        // still in use is refused: asked for now, and once more when they have
        // surely gone. Not if an environment of that name was made again.
        for wait in [0, 3, 12] {
            tokio::time::sleep(std::time::Duration::from_secs(wait)).await;
            if !matches!(st.db.environment(&env.project_id, &env.name), Ok(None)) {
                return;
            }
            st.runtime.remove("network", vec![network.clone()]).await;
        }
    });
    Ok(())
}

// Services.

/// Copy the fields a client sent onto a service. An empty value clears a field.
fn apply(svc: &mut Service, input: ServiceInput) -> Result<(), ApiError> {
    fn field(
        target: &mut Option<String>,
        value: Option<String>,
        check: fn(&str) -> Result<(), String>,
    ) -> Result<(), ApiError> {
        if let Some(v) = value {
            if v.is_empty() {
                *target = None;
            } else {
                check(&v).map_err(bad)?;
                *target = Some(v);
            }
        }
        Ok(())
    }
    if let Some(name) = input.name {
        validate::name(&name).map_err(bad)?;
        if name == super::db::SHARED && svc.name != name {
            return Err(bad(
                "\"shared\" is what the variables of all services are referred to by; choose another name",
            ));
        }
        svc.name = name;
    }
    field(&mut svc.image, input.image, validate::image_ref)?;
    field(&mut svc.repo, input.repo, validate::repo_url)?;
    field(&mut svc.branch, input.branch, validate::branch)?;
    field(
        &mut svc.start_command,
        input.start_command,
        validate::command,
    )?;
    field(
        &mut svc.build_command,
        input.build_command,
        validate::command,
    )?;
    // Railway writes these from a `/` that is the top of the source.
    let inside = |p: Option<String>| p.map(|p| p.trim_matches('/').to_string());
    field(&mut svc.root, inside(input.root), validate::source_path)?;
    field(
        &mut svc.dockerfile,
        inside(input.dockerfile),
        validate::source_path,
    )?;
    field(
        &mut svc.healthcheck_path,
        input.healthcheck_path,
        validate::http_path,
    )?;
    field(
        &mut svc.volume_path,
        input.volume_path,
        validate::mount_path,
    )?;
    if let Some(port) = input.port {
        svc.port = (port != 0).then_some(port);
    }
    if let Some(mb) = input.memory_mb {
        // The container engine refuses less than 6 MiB.
        if mb != 0 && !(6..=4_194_304).contains(&mb) {
            return Err(bad(
                "a memory limit is between 6 and 4194304 MiB, or 0 for none",
            ));
        }
        svc.memory_mb = (mb != 0).then_some(mb);
    }
    if let Some(milli) = input.cpu_milli {
        if milli != 0 && !(10..=1_024_000).contains(&milli) {
            return Err(bad(
                "a processor limit is between 0.01 and 1024 cores, or 0 for none",
            ));
        }
        svc.cpu_milli = (milli != 0).then_some(milli);
    }
    if let Some(port) = input.tcp_port {
        if port != 0 && port < 1024 {
            return Err(bad("a public port is 1024 or higher, or 0 for none"));
        }
        svc.tcp_port = (port != 0).then_some(port);
    }
    if let Some(minutes) = input.sleep_after {
        if minutes > 7 * 24 * 60 {
            return Err(bad(
                "sleep after at most 10080 minutes (a week), or 0 to stay awake",
            ));
        }
        svc.sleep_after = (minutes != 0).then_some(minutes);
    }
    if let Some(n) = input.replicas {
        if n > 16 {
            return Err(bad("a service runs at most 16 copies"));
        }
        svc.replicas = (n > 1).then_some(n);
    }
    if svc.replicas.is_some() {
        // Two copies writing the same files would corrupt most data stores.
        if svc.volume_path.is_some() {
            return Err(bad(
                "a service with a volume runs as one copy: remove the volume or set --replicas 1",
            ));
        }
    }
    if let Some(on) = input.deploy_on_push {
        if !on && svc.repo.is_none() {
            return Err(bad(
                "this service has no repository, so there are no pushes to deploy",
            ));
        }
        svc.deploy_on_push = (!on).then_some(false);
    }
    field(&mut svc.restart, input.restart, validate::restart)?;
    svc.restart = svc.restart.take().filter(|how| how != "always");
    if svc.restart.is_some() && svc.replicas.is_some() {
        return Err(bad(
            "several copies of a service are always started again: set --replicas 1 or --restart always",
        ));
    }
    if let Some(on) = input.worker {
        svc.worker = on.then_some(true);
    }
    if svc.is_worker() {
        for (set, what) in [
            (svc.healthcheck_path.is_some(), "health check"),
            (svc.tcp_port.is_some(), "public port"),
            (svc.sleep_after.is_some(), "sleep when idle"),
        ] {
            if set {
                return Err(bad(format!(
                    "a worker takes no requests, so it has no {what}: turn one of the two off"
                )));
            }
        }
    }
    if svc.image.is_some() && svc.repo.is_some() {
        return Err(bad(
            "a service runs either an image or a repository, not both",
        ));
    }
    Ok(())
}

/// Refuse a public port that another service has, or that cannot be opened
/// on this machine. A port the service already has is not asked about again.
fn public_port_is_free(st: &AppState, svc: &Service) -> Result<(), ApiError> {
    let Some(port) = svc.tcp_port else {
        return Ok(());
    };
    let taken = st.db.tcp_ports()?;
    if taken.iter().any(|(p, id)| *p == port && *id == svc.id) {
        return Ok(());
    }
    if taken.iter().any(|(p, _)| *p == port) {
        return Err(ApiError(
            StatusCode::CONFLICT,
            format!("port {port} is already given to another service"),
        ));
    }
    let address = super::tcp::address(&st.cfg.proxy_addr, port);
    std::net::TcpListener::bind(&address)
        .map(|_| ())
        .map_err(|e| bad(format!("port {port} cannot be opened on this server: {e}")))
}

async fn create_service(
    State(st): St,
    Path(key): Path<String>,
    Json(input): Json<ServiceInput>,
) -> Res<Service> {
    let proj = project(&st, &key)?;
    if input.name.is_none() {
        return Err(bad("a service needs a name"));
    }
    let mut svc = Service {
        id: db::new_id(),
        project_id: proj.id,
        name: String::new(),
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
    apply(&mut svc, input)?;
    public_port_is_free(&st, &svc)?;
    st.db.insert_service(&svc)?;
    Ok(Json(svc))
}

async fn get_service(
    State(st): St,
    Path(id): Path<String>,
    Query(q): Query<EnvQuery>,
) -> Res<ServiceStatus> {
    let svc = service(&st, &id)?;
    let proj = project(&st, &svc.project_id)?;
    let env = environment(&st, &proj.id, &q)?;
    Ok(Json(status_of(&st, svc, &proj, &env)?))
}

#[derive(Deserialize)]
struct RunInput {
    command: String,
    /// Send the output as it is printed, not all at the end.
    #[serde(default)]
    stream: bool,
}

/// Run one command in the service's live build and return what it printed.
async fn run_in_service(
    State(st): St,
    Path(id): Path<String>,
    Query(q): Query<EnvQuery>,
    Json(input): Json<RunInput>,
) -> Result<Response, ApiError> {
    validate::command(&input.command).map_err(bad)?;
    let svc = service(&st, &id)?;
    let env = environment(&st, &svc.project_id, &q)?;
    if input.stream {
        // What can be refused is refused before the first line is sent.
        let plan =
            deploy::plan_run(&st, &svc, &env).map_err(|e| ApiError(StatusCode::CONFLICT, e))?;
        let lines = deploy::run_streaming(st.clone(), plan, input.command, deploy::RUN_LIMIT, None);
        return Ok((
            [(header::CONTENT_TYPE, "application/x-ndjson")],
            Body::from_stream(lines),
        )
            .into_response());
    }
    let (ok, output) = deploy::run_command(&st, &svc, &env, &input.command)
        .await
        .map_err(|e| ApiError(StatusCode::CONFLICT, e))?;
    Ok(Json(json!({ "ok": ok, "output": output })).into_response())
}

/// Open a shell in the service's live build; its output is the answer.
async fn open_shell(
    State(st): St,
    Path(id): Path<String>,
    Query(q): Query<ShellQuery>,
) -> Result<Response, ApiError> {
    let svc = service(&st, &id)?;
    let running = q.running || q.client;
    let program = q.client.then_some(deploy::DATABASE_CLIENT);
    let size = q.rows.zip(q.cols);
    let q = EnvQuery {
        environment: q.environment,
    };
    let env = environment(&st, &svc.project_id, &q)?;
    let conflict = |e| ApiError(StatusCode::CONFLICT, e);
    let plan = if running {
        deploy::plan_inside(&st, &svc, &env).await
    } else {
        deploy::plan_run(&st, &svc, &env)
    }
    .map_err(conflict)?;
    let body = match size {
        Some(size) => match deploy::open_terminal(&st, &plan, program, size)
            .await
            .map_err(conflict)?
        {
            Some(lines) => Body::from_stream(lines),
            // An engine that cannot: a shell without one, as before.
            None => {
                Body::from_stream(deploy::open_shell(st.clone(), plan, program).map_err(conflict)?)
            }
        },
        None => Body::from_stream(deploy::open_shell(st.clone(), plan, program).map_err(conflict)?),
    };
    Ok(([(header::CONTENT_TYPE, "application/x-ndjson")], body).into_response())
}

#[derive(Deserialize)]
struct TypedInput {
    #[serde(default)]
    text: Option<String>,
    /// Nothing more will be typed.
    #[serde(default)]
    end: bool,
    /// The terminal has this size now.
    #[serde(default)]
    size: Option<super::engine::Size>,
}

/// Type into an open shell.
async fn type_into_shell(
    State(st): St,
    Path(session): Path<String>,
    Json(input): Json<TypedInput>,
) -> Res<Value> {
    if input.text.as_ref().is_some_and(|t| t.len() > 64 * 1024) {
        return Err(bad("that is too much to type at once (64 KiB at most)"));
    }
    if let Some(size) = input.size {
        if let Some(sizes) = st.sizes.lock().unwrap().get(&session) {
            let _ = sizes.send(size);
        }
    }
    deploy::type_into(&st, &session, input.text, input.end)
        .await
        .map_err(|e| ApiError(StatusCode::NOT_FOUND, e))?;
    Ok(Json(json!({ "ok": true })))
}

/// What the service's live deployment is using right now.
async fn get_usage(
    State(st): St,
    Path(id): Path<String>,
    Query(q): Query<EnvQuery>,
) -> Res<crate::model::Usage> {
    let svc = service(&st, &id)?;
    let env = environment(&st, &svc.project_id, &q)?;
    let recent = st.db.deployments(&svc.id, &env.id, 20)?;
    let Some(active) = recent.iter().find(|d| d.status == "active") else {
        return Err(ApiError(
            StatusCode::CONFLICT,
            "the service is not running".into(),
        ));
    };
    match deploy::usage_of(&st, &active.id).await {
        Some(usage) => Ok(Json(usage)),
        None => Err(ApiError(
            StatusCode::CONFLICT,
            "the app is not running right now".into(),
        )),
    }
}

#[derive(Deserialize)]
struct HistoryQuery {
    minutes: Option<i64>,
}

/// What the service used over the last while (an hour unless asked; a day
/// at most, which is what is kept), sampled once a minute, oldest first.
async fn get_usage_history(
    State(st): St,
    Path(id): Path<String>,
    Query(q): Query<EnvQuery>,
    Query(h): Query<HistoryQuery>,
) -> Res<Vec<crate::model::UsagePoint>> {
    let svc = service(&st, &id)?;
    let env = environment(&st, &svc.project_id, &q)?;
    let minutes = h.minutes.unwrap_or(60).clamp(1, 24 * 60);
    Ok(Json(st.db.usage_since(
        &svc.id,
        &env.id,
        db::now() - minutes * 60,
    )?))
}

/// What the proxy answered for the service over the last while (an hour
/// unless asked), oldest first. The last entry holds what has not been stored
/// yet, so a request shows as soon as it is answered.
async fn get_request_history(
    State(st): St,
    Path(id): Path<String>,
    Query(q): Query<EnvQuery>,
    Query(h): Query<HistoryQuery>,
) -> Res<Vec<crate::model::RequestPoint>> {
    let svc = service(&st, &id)?;
    let env = environment(&st, &svc.project_id, &q)?;
    let minutes = h.minutes.unwrap_or(60).clamp(1, 24 * 60);
    let now = db::now();
    let mut past = st.db.requests_since(&svc.id, &env.id, now - minutes * 60)?;
    let tally = st.tallies.read().unwrap().of_service(&svc.id, &env.id);
    past.extend(tally.and_then(|t| t.peek(now)));
    Ok(Json(past))
}

async fn update_service(
    State(st): St,
    Path(id): Path<String>,
    Json(input): Json<ServiceInput>,
) -> Res<Service> {
    let mut svc = service(&st, &id)?;
    apply(&mut svc, input)?;
    public_port_is_free(&st, &svc)?;
    st.db.update_service(&svc)?;
    st.rebuild_routes();
    Ok(Json(svc))
}

/// Delete the stored builds and logs of a service that is being deleted.
/// Logs can hold whatever the app printed, so they must not outlive it.
/// Remove everything a service leaves on the machine: logs, builds, images
/// and its volumes, so deleting a service deletes its data. Called once its
/// apps have been stopped.
fn remove_service_files(st: &Arc<AppState>, service_id: &str) -> Result<(), ApiError> {
    let mut stuck = Vec::new();
    let ids = st.db.deployment_ids(service_id)?;
    let envs: Vec<String> = match st.db.service(service_id)? {
        Some(svc) => st
            .db
            .environments(&svc.project_id)?
            .into_iter()
            .map(|e| e.name)
            .collect(),
        None => Vec::new(),
    };
    let _ = std::fs::remove_dir_all(backup::folder(st, service_id));
    for env in &envs {
        // The process runtime keeps a volume as a folder.
        let dir = st
            .cfg
            .data_dir
            .join("volumes")
            .join(format!("{service_id}-{env}"));
        if dir.exists() && std::fs::remove_dir_all(&dir).is_err() {
            stuck.push(dir);
        }
    }
    {
        let (st, service_id) = (st.clone(), service_id.to_string());
        let images = ids
            .iter()
            .map(|id| runtime::image_tag(&service_id, id))
            .collect();
        let volumes = envs
            .iter()
            .flat_map(|env| runtime::volume_names(&service_id, env))
            .collect();
        tokio::spawn(async move {
            st.runtime.remove("image", images).await;
            st.runtime.remove("volume", volumes).await;
        });
    }
    for dep_id in ids {
        let _ = std::fs::remove_file(st.log_path(&dep_id));
        let _ = std::fs::remove_file(st.derived_path(&dep_id));
        let dir = st.build_dir(&dep_id);
        if dir.exists() && std::fs::remove_dir_all(&dir).is_err() {
            stuck.push(dir);
        }
    }
    // A process stopped a moment ago can still hold its folder (always on Windows).
    if !stuck.is_empty() {
        tokio::spawn(async move {
            for _ in 0..20 {
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                stuck.retain(|dir| dir.exists() && std::fs::remove_dir_all(dir).is_err());
                if stuck.is_empty() {
                    break;
                }
            }
        });
    }
    Ok(())
}

async fn delete_service(State(st): St, Path(id): Path<String>) -> Res<Value> {
    let svc = service(&st, &id)?;
    let _leaving = st.leaving(&svc.id);
    deploy::stop_in_flight(&st, &svc.id).await;
    deploy::stop_service(&st, &svc.id, None).await;
    remove_service_files(&st, &svc.id)?;
    st.db.delete_service(&svc.id)?;
    st.rebuild_routes();
    Ok(Json(json!({ "deleted": svc.name })))
}

async fn stop_service(
    State(st): St,
    Path(id): Path<String>,
    Query(q): Query<EnvQuery>,
) -> Res<Value> {
    let svc = service(&st, &id)?;
    let env = environment(&st, &svc.project_id, &q)?;
    deploy::stop_service(&st, &svc.id, Some(&env.id)).await;
    Ok(Json(json!({ "stopped": svc.name })))
}

// Push notices from a git host.

/// The largest push notice read. Only its signature matters, not its contents.
const MAX_HOOK_BYTES: usize = 5 * 1024 * 1024;

/// True if `header` is the signature a holder of `secret` would put on
/// `body`, in the form GitHub sends: `sha256=` and 64 hex digits.
fn signed_by(secret: &str, body: &[u8], header: &str) -> bool {
    use hmac::Mac;
    let Some(hex) = header.strip_prefix("sha256=") else {
        return false;
    };
    if hex.len() != 64 {
        return false;
    }
    let mut given = [0u8; 32];
    for (i, byte) in given.iter_mut().enumerate() {
        match hex.get(i * 2..i * 2 + 2).map(|d| u8::from_str_radix(d, 16)) {
            Some(Ok(b)) => *byte = b,
            _ => return false,
        }
    }
    let Ok(mut mac) = hmac::Hmac::<sha2::Sha256>::new_from_slice(secret.as_bytes()) else {
        return false;
    };
    mac.update(body);
    // Compared in constant time.
    mac.verify_slice(&given).is_ok()
}

/// Create the service's push-notice secret, or replace it. Shown once.
#[derive(Deserialize, Default)]
struct WebhookInput {
    /// Deploy each pull request to an environment of its own.
    #[serde(default)]
    previews: bool,
}

async fn create_webhook(
    State(st): St,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> Res<Value> {
    // No body at all is fine: that is how the webhook was made before previews.
    let previews = if body.is_empty() {
        false
    } else {
        serde_json::from_slice::<WebhookInput>(&body)
            .map_err(|_| bad("the request body is not valid JSON"))?
            .previews
    };
    let svc = service(&st, &id)?;
    if svc.repo.is_none() {
        return Err(bad(
            "this service is not built from a repository, so there is nothing to deploy on a push",
        ));
    }
    let secret = super::new_token().replacen("freeway_", "whsec_", 1);
    st.db.set_webhook_secret(&svc.id, &secret)?;
    st.db.set_webhook_previews(&svc.id, previews)?;
    Ok(Json(json!({
        "path": format!("/hooks/{}", svc.id),
        "secret": secret,
        "previews": previews
    })))
}

/// Which branch the service is built from in each environment.
async fn get_branches(State(st): St, Path(id): Path<String>) -> Res<Vec<crate::model::EnvBranch>> {
    let svc = service(&st, &id)?;
    let all = deploy::branches(&st, &svc)?;
    Ok(Json(all.into_iter().map(|(_, b)| b).collect()))
}

#[derive(Deserialize)]
struct BranchInput {
    /// Empty or null: no longer one of its own.
    branch: Option<String>,
}

async fn put_branch(
    State(st): St,
    Path(id): Path<String>,
    Query(q): Query<EnvQuery>,
    Json(input): Json<BranchInput>,
) -> Res<Vec<crate::model::EnvBranch>> {
    let svc = service(&st, &id)?;
    let env = environment(&st, &svc.project_id, &q)?;
    if svc.repo.is_none() {
        return Err(bad("this service is not deployed from a repository"));
    }
    if st.db.preview_branch(&svc.id, &env.id)?.is_some() {
        return Err(bad(
            "this environment is a preview, which is built from its pull request's branch",
        ));
    }
    let branch = input.branch.filter(|b| !b.is_empty());
    if let Some(branch) = &branch {
        validate::branch(branch).map_err(bad)?;
    }
    deploy::set_branch(&st, &svc, &env, branch.as_deref())?;
    get_branches(State(st), Path(id)).await
}

async fn delete_webhook(State(st): St, Path(id): Path<String>) -> Res<Value> {
    let svc = service(&st, &id)?;
    Ok(Json(json!({ "removed": st.db.remove_webhook(&svc.id)? })))
}

// Where a project's alerts go. The full address is stored and never given
// back: it usually holds a secret.

fn shown_host(url: Option<&str>) -> Json<Value> {
    Json(json!({ "host": url.and_then(alerts::host_of) }))
}

async fn get_alerts(State(st): St, Path(key): Path<String>) -> Res<Value> {
    let proj = project(&st, &key)?;
    Ok(shown_host(st.db.alert_url(&proj.id)?.as_deref()))
}

#[derive(Deserialize)]
struct AlertInput {
    url: String,
}

async fn put_alerts(State(st): St, Path(key): Path<String>, body: axum::body::Bytes) -> Res<Value> {
    // Read by hand: what the usual reader says about a wrong body can quote it.
    let input: AlertInput = serde_json::from_slice(&body)
        .map_err(|_| bad("the request body must be JSON with a \"url\""))?;
    let url = alerts::check_url(&input.url).map_err(bad)?;
    let proj = project(&st, &key)?;
    st.db.set_alert_url(&proj.id, url.as_str())?;
    Ok(shown_host(Some(url.as_str())))
}

async fn get_alert_limits(
    State(st): St,
    Path(key): Path<String>,
) -> Res<crate::model::AlertLimits> {
    let proj = project(&st, &key)?;
    Ok(Json(st.db.alert_limits(&proj.id)?))
}

async fn put_alert_limits(
    State(st): St,
    Path(key): Path<String>,
    Json(input): Json<crate::model::AlertLimitsInput>,
) -> Res<crate::model::AlertLimits> {
    let proj = project(&st, &key)?;
    let limits = st.db.alert_limits(&proj.id)?.with(input).map_err(bad)?;
    st.db.set_alert_limits(&proj.id, &limits)?;
    Ok(Json(limits))
}

async fn delete_alerts(State(st): St, Path(key): Path<String>) -> Res<Value> {
    let proj = project(&st, &key)?;
    Ok(Json(
        json!({ "removed": st.db.remove_alert_url(&proj.id)? }),
    ))
}

/// Send one test message now, and say how the receiver took it.
async fn test_alerts(State(st): St, Path(key): Path<String>) -> Res<Value> {
    let proj = project(&st, &key)?;
    let url = st.db.alert_url(&proj.id)?.ok_or_else(|| {
        ApiError(
            StatusCode::NOT_FOUND,
            "no alerts address is set for this project".into(),
        )
    })?;
    let sent = alerts::send(&st.alerts, &url, &alerts::test_message(&proj.name)).await;
    let (delivered, detail) = match sent {
        Ok(status) => (true, status.to_string()),
        Err(why) => (false, why),
    };
    Ok(Json(json!({ "delivered": delivered, "detail": detail })))
}

/// A git host says a repository was pushed to. Not behind a token: the
/// signature on the body is the proof. What the body says is not used; the
/// repository itself is asked what its newest commit is.
async fn receive_hook(
    State(st): St,
    Path(id): Path<String>,
    req: Request,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let ip = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0.ip());
    let now = Instant::now();
    if ip.is_some_and(|ip| st.logins.blocked(ip, now)) {
        return Err(ApiError(
            StatusCode::TOO_MANY_REQUESTS,
            "too many refused requests from this address. Wait a minute and try again.".into(),
        ));
    }
    let headers = req.headers().clone();
    let header = |name: &str| {
        let value = headers.get(name).and_then(|h| h.to_str().ok());
        value.unwrap_or_default().to_string()
    };
    // Gitea and Forgejo send GitHub's headers too. GitLab has its own, and
    // sends the secret itself where the others sign with it.
    let event = header("x-github-event");
    let gitlab_event = header("x-gitlab-event");
    let signature = header("x-hub-signature-256");
    let gitlab_token = header("x-gitlab-token");
    let body = axum::body::to_bytes(req.into_body(), MAX_HOOK_BYTES)
        .await
        .map_err(|_| {
            ApiError(
                StatusCode::PAYLOAD_TOO_LARGE,
                "the notice is too large".into(),
            )
        })?;
    // An unknown service, one without a secret and a wrong signature all get
    // the same answer, so this cannot be used to find out which services exist.
    let secret = st.db.webhook_secret(&id).ok().flatten();
    let proven = |secret: String| {
        signed_by(&secret, &body, &signature)
            // As hashes, so the time it takes says nothing about the secret.
            || super::hash_token(&gitlab_token) == super::hash_token(&secret)
    };
    if !secret.is_some_and(proven) {
        if let Some(ip) = ip {
            st.logins.failed(ip, now);
        }
        return Err(ApiError(
            StatusCode::UNAUTHORIZED,
            "missing or invalid signature".into(),
        ));
    }
    let about_pull_request = match (event.as_str(), gitlab_event.as_str()) {
        ("pull_request", _) => Some(PullRequest::from_github as ReadNotice),
        (_, "Merge Request Hook") => Some(PullRequest::from_gitlab as ReadNotice),
        _ => None,
    };
    if let Some(read) = about_pull_request {
        return preview_event(&st, &id, &body, read)
            .await
            .map(|said| (StatusCode::ACCEPTED, Json(said)));
    }
    let checker = st.clone();
    tokio::spawn(async move {
        deploy::check_service(&checker, &id).await;
    });
    Ok((StatusCode::ACCEPTED, Json(json!({ "checking": true }))))
}

/// The most preview environments a project holds at once.
const MAX_PREVIEWS: usize = 20;

/// What is read from a notice about a pull request, and nothing else is.
pub(super) struct PullRequest {
    number: u64,
    change: Change,
    branch: String,
    /// From another repository, or it does not say from which.
    fork: bool,
}

enum Change {
    Pushed,
    Closed,
    Other,
}

pub(super) type ReadNotice = fn(&Value) -> Option<PullRequest>;

impl PullRequest {
    /// GitHub's form, which Gitea and Forgejo follow but for one word.
    pub(super) fn from_github(notice: &Value) -> Option<PullRequest> {
        let pr = &notice["pull_request"];
        let from = &pr["head"]["repo"]["full_name"];
        Some(PullRequest {
            number: notice["number"].as_u64()?,
            change: match notice["action"].as_str()? {
                "opened" | "reopened" | "synchronize" | "synchronized" => Change::Pushed,
                "closed" => Change::Closed,
                _ => Change::Other,
            },
            branch: pr["head"]["ref"].as_str().unwrap_or_default().into(),
            fork: !from.is_string() || *from != pr["base"]["repo"]["full_name"],
        })
    }

    /// GitLab's, for a merge request.
    pub(super) fn from_gitlab(notice: &Value) -> Option<PullRequest> {
        let mr = &notice["object_attributes"];
        let from = &mr["source_project_id"];
        Some(PullRequest {
            number: mr["iid"].as_u64()?,
            change: match mr["action"].as_str()? {
                "open" | "reopen" => Change::Pushed,
                // Also sent for a new title or label; only new commits have this.
                "update" if mr["oldrev"].is_string() => Change::Pushed,
                "close" | "merge" => Change::Closed,
                _ => Change::Other,
            },
            branch: mr["source_branch"].as_str().unwrap_or_default().into(),
            fork: !from.is_u64() || *from != mr["target_project_id"],
        })
    }
}

/// A signed notice about a pull request: deploy it to an environment of its
/// own (`pr-<number>`) when it is opened or pushed to, and remove that
/// when it is closed.
pub(super) async fn preview_event(
    st: &Arc<AppState>,
    service_id: &str,
    body: &[u8],
    read: ReadNotice,
) -> Result<Value, ApiError> {
    let ignored = |why: &str| Ok(json!({ "ignored": why }));
    if !st.db.webhook_previews(service_id) {
        return ignored("previews are off for this service");
    }
    let notice: Value = serde_json::from_slice(body).map_err(|_| bad("the notice is not JSON"))?;
    let Some(pr) = read(&notice) else {
        return Err(bad("the notice names no action or pull request"));
    };
    let number = pr.number;
    let svc = service(st, service_id)?;
    let name = format!("pr-{number}");
    let existing = st.db.environment(&svc.project_id, &name)?;
    match pr.change {
        Change::Pushed => {
            // Code from a fork is somebody else's code: it would run here
            // with this service's variables.
            if pr.fork {
                return ignored("pull requests from forks are not deployed");
            }
            let branch = pr.branch.as_str();
            validate::branch(branch).map_err(bad)?;
            let env = match existing {
                Some(env) => env,
                None => {
                    let envs = st.db.environments(&svc.project_id)?;
                    if envs.iter().filter(|e| e.name.starts_with("pr-")).count() >= MAX_PREVIEWS {
                        return Err(ApiError(
                            StatusCode::CONFLICT,
                            format!("this project already has {MAX_PREVIEWS} previews; close some pull requests"),
                        ));
                    }
                    let env = st.db.create_environment(&svc.project_id, &name)?;
                    // It starts with the variables production has.
                    let from = envs
                        .iter()
                        .find(|e| e.name == "production")
                        .or(envs.first());
                    if let Some(from) = from {
                        copy_shared_variables(st, &from.id, &env.id)?;
                    }
                    let with_variables = |id: &str| -> Result<(), ApiError> {
                        match from {
                            Some(from) => copy_variables(st, id, &from.id, &env.id),
                            None => Ok(()),
                        }
                    };
                    with_variables(&svc.id)?;
                    // What the app talks to comes along, so the preview
                    // does not use production's: a database or a cache
                    // starts empty, and an app from another repository is
                    // built from its usual branch. One that was uploaded
                    // runs the build it has there.
                    for other in st.db.services(&svc.project_id)? {
                        if other.id == svc.id {
                            continue;
                        }
                        with_variables(&other.id)?;
                        let mut build = None;
                        let source = match (&other.image, &other.repo) {
                            (Some(_), _) => "image",
                            (None, Some(_)) if !same_source(&svc, &other) => "repo",
                            (None, Some(_)) => continue,
                            (None, None) => {
                                build = from.and_then(|from| build_to_share(st, &other, from));
                                if build.is_none() {
                                    continue;
                                }
                                "redeploy"
                            }
                        };
                        st.db.set_preview(&other.id, &env.id, "", number)?;
                        // One that cannot start does not stop the preview.
                        let _ = start_deployment(st, &other, &env, source, build.as_deref(), None);
                    }
                    env
                }
            };
            for other in told_through(st, &svc)? {
                st.db.set_preview(&other.id, &env.id, branch, number)?;
                let _ = start_deployment(st, &other, &env, "repo", None, None);
            }
            st.db.set_preview(&svc.id, &env.id, branch, number)?;
            let dep = start_deployment(st, &svc, &env, "repo", None, None)?;
            let proj = project(st, &svc.project_id)?;
            Ok(json!({
                "preview": name,
                "deployment": dep.id,
                "url": st.public_url(&st.default_host(&svc, &proj, &env))
            }))
        }
        Change::Closed => {
            let Some(env) = existing else {
                return ignored("there is no preview of this pull request");
            };
            // An environment of that name somebody made by hand is left alone.
            if st.db.preview_branch(&svc.id, &env.id)?.is_none() {
                return ignored("there is no preview of this pull request");
            }
            let mut from_here = told_through(st, &svc)?;
            from_here.push(svc.clone());
            // Another repository's pull request of the same number may be
            // previewed here too. It goes on with this app as it usually is.
            let elsewhere = open_previews(st, &env.id)?
                .iter()
                .any(|other| other.id != svc.id && !same_source(&svc, other));
            if elsewhere {
                for app in &from_here {
                    st.db.set_preview(&app.id, &env.id, "", number)?;
                    let _ = start_deployment(st, app, &env, "repo", None, None);
                }
                return Ok(json!({ "back to its usual branch in": name }));
            }
            let _leaving = st.leaving(&env.id);
            for app in &from_here {
                remove_from_environment(st, &app.id, &env).await?;
            }
            // With no other app previewed here, what came along goes too,
            // and then the environment itself.
            if open_previews(st, &env.id)?.is_empty() {
                // Also what somebody deployed here by hand.
                for other in st.db.services(&svc.project_id)? {
                    remove_from_environment(st, &other.id, &env).await?;
                }
                drop_environment(st, &env)?;
            }
            st.rebuild_routes();
            Ok(json!({ "removed": name }))
        }
        Change::Other => ignored("nothing to do for this action"),
    }
}

/// The build an uploaded service runs in an environment, for another one to
/// run as well. Only an image: each container has files of its own, while two
/// plain processes would write to one folder, and so to each other's data.
fn build_to_share(st: &AppState, svc: &Service, env: &Environment) -> Option<String> {
    let live = st.db.active_for_service(&svc.id, Some(&env.id)).ok()?;
    live.into_iter()
        .find_map(|dep| dep.artifact)
        .filter(|build| runtime::built_here(build))
}

/// Whether two services are built from one repository.
fn same_source(a: &Service, b: &Service) -> bool {
    let plain = |url: &str| {
        let url = url.trim_end_matches('/');
        url.strip_suffix(".git").unwrap_or(url).to_ascii_lowercase()
    };
    match (&a.repo, &b.repo) {
        (Some(a), Some(b)) => plain(a) == plain(b),
        _ => false,
    }
}

/// The other services built from this one's repository that get no notices of
/// their own about its pull requests: they follow this one's.
fn told_through(st: &AppState, svc: &Service) -> Result<Vec<Service>, ApiError> {
    let mut all = st.db.services(&svc.project_id)?;
    all.retain(|other| {
        other.id != svc.id
            && other.image.is_none()
            && same_source(svc, other)
            && !st.db.webhook_previews(&other.id)
    });
    Ok(all)
}

/// The services in an environment that have an open pull request there and are
/// told themselves when it is closed. The others only came along.
fn open_previews(st: &AppState, env_id: &str) -> Result<Vec<Service>, ApiError> {
    let mut open = Vec::new();
    for (id, branch) in st.db.previews_in(env_id)? {
        if !branch.is_empty() && st.db.webhook_previews(&id) {
            open.extend(st.db.service(&id)?);
        }
    }
    Ok(open)
}

/// Take one service out of an environment: stop it there and remove its
/// deployments, files, variables and data in it. The caller marks the
/// environment as leaving first.
async fn remove_from_environment(
    st: &Arc<AppState>,
    service_id: &str,
    env: &Environment,
) -> Result<(), ApiError> {
    deploy::stop_in_flight_in(st, service_id, &env.id).await;
    deploy::stop_service(st, service_id, Some(&env.id)).await;
    // An environment's data is its own and goes with it. First, and with an
    // error if it cannot: left behind, it would turn up in the next
    // environment of that name.
    let data = st
        .cfg
        .data_dir
        .join("volumes")
        .join(format!("{service_id}-{}", env.name));
    if !removed_in_time(&data).await {
        return Err(ApiError(
            StatusCode::CONFLICT,
            format!("the data in {} could not be removed: another program has it open. Close that and delete again.", env.name),
        ));
    }
    let ids = st.db.deployment_ids_in(service_id, &env.id)?;
    remove_deployment_files(st, service_id, ids);
    backup::remove_all_in(st, service_id, &env.id);
    st.db.forget_service_in(service_id, &env.id)?;
    st.db.remove_preview(service_id, &env.id)?;
    let volumes = runtime::volume_names(service_id, &env.name).to_vec();
    let st = st.clone();
    tokio::spawn(async move { st.runtime.remove("volume", volumes).await });
    Ok(())
}

/// Remove a folder. A process stopped a moment ago can still hold it (always
/// on Windows), so it is tried for a few seconds.
async fn removed_in_time(dir: &std::path::Path) -> bool {
    for _ in 0..25 {
        if !dir.exists() || std::fs::remove_dir_all(dir).is_ok() {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    !dir.exists()
}

/// Remove the logs, builds and images of some of a service's deployments.
fn remove_deployment_files(st: &Arc<AppState>, service_id: &str, ids: Vec<String>) {
    let images = ids
        .iter()
        .map(|id| runtime::image_tag(service_id, id))
        .collect();
    for dep_id in &ids {
        let _ = std::fs::remove_file(st.log_path(dep_id));
        let _ = std::fs::remove_file(st.derived_path(dep_id));
        let _ = std::fs::remove_dir_all(st.build_dir(dep_id));
    }
    let st = st.clone();
    tokio::spawn(async move { st.runtime.remove("image", images).await });
}

// Variables.

async fn get_variables(
    State(st): St,
    Path(id): Path<String>,
    Query(q): Query<VariablesQuery>,
) -> Res<BTreeMap<String, String>> {
    let svc = service(&st, &id)?;
    let resolved = q.resolved;
    let q = EnvQuery {
        environment: q.environment,
    };
    let env = environment(&st, &svc.project_id, &q)?;
    if resolved {
        let proj = project(&st, &svc.project_id)?;
        let port = svc.port.unwrap_or(8080);
        let all = deploy::resolve_env(&st, &svc, &proj, &env, port)
            .map_err(|e| ApiError(StatusCode::CONFLICT, e))?;
        return Ok(Json(all.into_iter().collect()));
    }
    Ok(Json(st.db.variables(&svc.id, &env.id)?))
}

fn check_variables(update: &VariablesUpdate) -> Result<(), ApiError> {
    for (key, value) in &update.set {
        validate::env_key(key).map_err(bad)?;
        validate::env_value(value).map_err(bad)?;
    }
    Ok(())
}

async fn get_shared_variables(
    State(st): St,
    Path(key): Path<String>,
    Query(q): Query<EnvQuery>,
) -> Res<BTreeMap<String, String>> {
    let env = environment(&st, &project(&st, &key)?.id, &q)?;
    Ok(Json(st.db.shared_variables(&env.id)?))
}

async fn put_shared_variables(
    State(st): St,
    Path(key): Path<String>,
    Query(q): Query<EnvQuery>,
    Json(update): Json<VariablesUpdate>,
) -> Res<BTreeMap<String, String>> {
    let env = environment(&st, &project(&st, &key)?.id, &q)?;
    check_variables(&update)?;
    st.db.update_shared_variables(&env.id, &update)?;
    Ok(Json(st.db.shared_variables(&env.id)?))
}

async fn put_variables(
    State(st): St,
    Path(id): Path<String>,
    Query(q): Query<EnvQuery>,
    Json(update): Json<VariablesUpdate>,
) -> Res<BTreeMap<String, String>> {
    let svc = service(&st, &id)?;
    let env = environment(&st, &svc.project_id, &q)?;
    check_variables(&update)?;
    st.db.update_variables(&svc.id, &env.id, &update)?;
    Ok(Json(st.db.variables(&svc.id, &env.id)?))
}

// Deployments.

async fn deploy_service(
    State(st): St,
    Path(id): Path<String>,
    Query(q): Query<EnvQuery>,
) -> Res<Deployment> {
    let svc = service(&st, &id)?;
    let env = environment(&st, &svc.project_id, &q)?;
    let dep = if svc.image.is_some() {
        start_deployment(&st, &svc, &env, "image", None, None)?
    } else if svc.repo.is_some() {
        start_deployment(&st, &svc, &env, "repo", None, None)?
    } else {
        // An uploaded app: run its most recent build again (picks up new variables).
        let last = st
            .db
            .deployments(&svc.id, &env.id, 50)?
            .into_iter()
            .find_map(|d| d.artifact.filter(|_| matches!(d.status.as_str(), "active" | "removed" | "finished")))
            .ok_or_else(|| bad("nothing to deploy yet: run `freeway up` in the app's folder, or give the service an image or a repository"))?;
        start_deployment(&st, &svc, &env, "redeploy", Some(&last), None)?
    };
    Ok(Json(dep))
}

async fn upload_service(
    State(st): St,
    Path(id): Path<String>,
    Query(q): Query<EnvQuery>,
    body: Body,
) -> Res<Deployment> {
    let svc = service(&st, &id)?;
    let env = environment(&st, &svc.project_id, &q)?;
    if svc.image.is_some() || svc.repo.is_some() {
        return Err(bad(
            "this service deploys from an image or a repository, not from uploads",
        ));
    }
    // Refused before the body is read, so a full queue costs nothing.
    queue_has_room(&st, &svc, &env)?;
    let part = Part::new(&st);
    let limit = (st.cfg.max_upload_mb as u64) * 1024 * 1024;
    store_upload(body, part.path(), limit).await?;
    Ok(Json(start_deployment(
        &st,
        &svc,
        &env,
        "upload",
        None,
        Some(part.keep()),
    )?))
}

async fn redeploy(State(st): St, Path(id): Path<String>) -> Res<Deployment> {
    let old = st
        .db
        .deployment(&id)?
        .ok_or_else(|| missing("deployment"))?;
    let svc = service(&st, &old.service_id)?;
    let env = st
        .db
        .environment_by_id(&old.environment_id)?
        .ok_or_else(|| missing("environment"))?;
    let artifact = old
        .artifact
        .ok_or_else(|| bad("that deployment never finished building"))?;
    Ok(Json(start_deployment(
        &st,
        &svc,
        &env,
        "redeploy",
        Some(&artifact),
        None,
    )?))
}

async fn list_deployments(
    State(st): St,
    Path(id): Path<String>,
    Query(q): Query<EnvQuery>,
) -> Res<Vec<Deployment>> {
    let svc = service(&st, &id)?;
    let env = environment(&st, &svc.project_id, &q)?;
    Ok(Json(st.db.deployments(&svc.id, &env.id, 50)?))
}

async fn get_deployment(State(st): St, Path(id): Path<String>) -> Res<Deployment> {
    Ok(Json(
        st.db
            .deployment(&id)?
            .ok_or_else(|| missing("deployment"))?,
    ))
}

/// The longest a request for a log is held open, in seconds.
const LOG_WAIT: u64 = 25;

/// One chunk of a deployment's log, starting at a byte offset. Clients ask
/// again with the returned `next_offset` to follow the log. With `wait`, a
/// request that finds nothing new is held until there is something, the
/// deployment's status changes, or that many seconds pass (25 at most), so
/// following a quiet log costs a request now and then, not several a second.
async fn get_logs(
    State(st): St,
    Path(id): Path<String>,
    Query(q): Query<LogQuery>,
) -> Res<LogChunk> {
    let dep = st
        .db
        .deployment(&id)?
        .ok_or_else(|| missing("deployment"))?;
    let offset = q.offset.unwrap_or(0);
    let path = st.log_path(&dep.id);
    let over = |status: &str| matches!(status, "failed" | "removed" | "crashed" | "finished");
    let until = Instant::now() + Duration::from_secs(q.wait.unwrap_or(0).min(LOG_WAIT));
    // What the client knows: without this, a status that changed between
    // two of its requests would go unnoticed for the whole wait.
    let known = q.seen.unwrap_or_else(|| dep.status.clone());
    let mut status = dep.status;
    let mut looks = 0u32;
    loop {
        // A character cut in half by the end of the file waits for its rest,
        // unless nothing more will be written.
        let (data, took) = deploy::grown(&path, offset, over(&status));
        if took > 0 || status != known || Instant::now() >= until {
            return Ok(Json(LogChunk {
                next_offset: offset + took,
                data,
                status,
            }));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        looks += 1;
        if looks >= 5 {
            looks = 0;
            status = st
                .db
                .deployment(&id)?
                .ok_or_else(|| missing("deployment"))?
                .status;
        }
    }
}

// Domains.

async fn list_domains(
    State(st): St,
    Path(id): Path<String>,
    Query(q): Query<EnvQuery>,
) -> Res<Vec<Domain>> {
    let svc = service(&st, &id)?;
    let env = environment(&st, &svc.project_id, &q)?;
    Ok(Json(domains_of(&st, &svc.id, &env.id)?))
}

async fn add_domain(
    State(st): St,
    Path(id): Path<String>,
    Query(q): Query<EnvQuery>,
    Json(input): Json<HostInput>,
) -> Res<Domain> {
    let svc = service(&st, &id)?;
    let env = environment(&st, &svc.project_id, &q)?;
    if svc.is_worker() {
        return Err(bad("this service is a worker: it takes no requests"));
    }
    let host = input.host.to_ascii_lowercase();
    validate::domain(&host).map_err(bad)?;
    if st.cfg.api_domain.as_ref() == Some(&host) {
        return Err(bad("that is the address of freeway itself"));
    }
    // Hostnames under the base domain belong to freeway's own naming scheme;
    // letting a service claim one would let it take another service's address.
    if host == st.cfg.base_domain || host.ends_with(&format!(".{}", st.cfg.base_domain)) {
        return Err(bad(format!(
            "addresses under {} are assigned by freeway",
            st.cfg.base_domain
        )));
    }
    let domain =
        st.db
            .add_domain(&svc.id, &env.id, &host)
            .map_err(|e| match ApiError::from(e) {
                ApiError(StatusCode::CONFLICT, _) => ApiError(
                    StatusCode::CONFLICT,
                    "that domain is already attached to a service".into(),
                ),
                other => other,
            })?;
    st.rebuild_routes();
    Ok(Json(domain))
}

async fn delete_domain(State(st): St, Path(id): Path<String>) -> Res<Value> {
    if st.db.delete_domain(&id)? == 0 {
        return Err(missing("domain"));
    }
    st.rebuild_routes();
    Ok(Json(json!({ "deleted": id })))
}

// Commands on a schedule.

#[derive(Deserialize)]
struct CronInput {
    schedule: String,
    command: String,
}

async fn list_crons(
    State(st): St,
    Path(id): Path<String>,
    Query(q): Query<EnvQuery>,
) -> Res<Vec<crate::model::Cron>> {
    let svc = service(&st, &id)?;
    let env = environment(&st, &svc.project_id, &q)?;
    Ok(Json(st.db.crons(&svc.id, &env.id)?))
}

async fn add_cron(
    State(st): St,
    Path(id): Path<String>,
    Query(q): Query<EnvQuery>,
    Json(input): Json<CronInput>,
) -> Res<crate::model::Cron> {
    let svc = service(&st, &id)?;
    let env = environment(&st, &svc.project_id, &q)?;
    crate::schedule::Schedule::parse(&input.schedule).map_err(bad)?;
    validate::command(&input.command).map_err(bad)?;
    if st.db.crons(&svc.id, &env.id)?.len() >= 50 {
        return Err(bad("a service can have at most 50 schedules"));
    }
    // Stored tidied, so two spellings of one schedule look the same.
    let schedule = input
        .schedule
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    Ok(Json(st.db.add_cron(
        &svc.id,
        &env.id,
        &schedule,
        &input.command,
    )?))
}

async fn delete_cron(State(st): St, Path(id): Path<String>) -> Res<Value> {
    if st.db.delete_cron(&id)? == 0 {
        return Err(missing("schedule"));
    }
    Ok(Json(json!({ "deleted": id })))
}

// Backups of a service's volume.

async fn list_backups(
    State(st): St,
    Path(id): Path<String>,
    Query(q): Query<EnvQuery>,
) -> Res<Vec<Backup>> {
    let svc = service(&st, &id)?;
    let env = environment(&st, &svc.project_id, &q)?;
    Ok(Json(st.db.backups(&svc.id, &env.id)?))
}

async fn make_backup(
    State(st): St,
    Path(id): Path<String>,
    Query(q): Query<EnvQuery>,
) -> Res<Backup> {
    let svc = service(&st, &id)?;
    let env = environment(&st, &svc.project_id, &q)?;
    let made = backup::begin_by_hand(&st, &svc, &env);
    Ok(Json(made.map_err(|e| ApiError(StatusCode::CONFLICT, e))?))
}

#[derive(Deserialize)]
struct BackupScheduleInput {
    schedule: String,
    keep: u32,
}

async fn get_backup_schedule(
    State(st): St,
    Path(id): Path<String>,
    Query(q): Query<EnvQuery>,
) -> Res<Option<BackupSchedule>> {
    let svc = service(&st, &id)?;
    let env = environment(&st, &svc.project_id, &q)?;
    let mut set = st.db.backup_schedules(Some((&svc.id, &env.id)))?;
    Ok(Json(set.pop()))
}

async fn set_backup_schedule(
    State(st): St,
    Path(id): Path<String>,
    Query(q): Query<EnvQuery>,
    Json(input): Json<BackupScheduleInput>,
) -> Res<BackupSchedule> {
    let svc = service(&st, &id)?;
    let env = environment(&st, &svc.project_id, &q)?;
    crate::schedule::Schedule::parse(&input.schedule).map_err(bad)?;
    if !(1..=backup::MAX_SCHEDULED).contains(&input.keep) {
        return Err(bad(format!(
            "between 1 and {} scheduled backups can be kept",
            backup::MAX_SCHEDULED
        )));
    }
    backup::check_schedule(&svc).map_err(|e| ApiError(StatusCode::CONFLICT, e))?;
    let set = BackupSchedule {
        service_id: svc.id,
        environment_id: env.id,
        schedule: input
            .schedule
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" "),
        keep: input.keep,
        last_run: db::now(),
    };
    st.db.set_backup_schedule(&set)?;
    Ok(Json(set))
}

async fn delete_backup_schedule(
    State(st): St,
    Path(id): Path<String>,
    Query(q): Query<EnvQuery>,
) -> Res<Value> {
    let svc = service(&st, &id)?;
    let env = environment(&st, &svc.project_id, &q)?;
    if st.db.delete_backup_schedule(&svc.id, &env.id)? == 0 {
        return Err(missing("backup schedule"));
    }
    Ok(Json(json!({ "deleted": svc.name })))
}

fn known_backup(st: &AppState, id: &str) -> Result<Backup, ApiError> {
    st.db.backup(id)?.ok_or_else(|| missing("backup"))
}

/// Take in a backup that was downloaded, from this server or another. There
/// is no limit on its size: a volume can be of any size, and only an admin
/// token gets here.
async fn upload_backup(
    State(st): St,
    Path(id): Path<String>,
    Query(q): Query<EnvQuery>,
    body: Body,
) -> Res<Backup> {
    let svc = service(&st, &id)?;
    let env = environment(&st, &svc.project_id, &q)?;
    let conflict = |e| ApiError(StatusCode::CONFLICT, e);
    backup::check_upload(&st, &svc, &env).map_err(conflict)?;
    let part = Part::new(&st);
    store_upload(body, part.path(), u64::MAX).await?;
    let path = part.path().to_path_buf();
    tokio::task::spawn_blocking(move || runtime::check_archive(&path, true))
        .await
        .map_err(|e| bad(e.to_string()))?
        .map_err(bad)?;
    let made = backup::take_in(&st, &svc, &env, part.path());
    Ok(Json(made.map_err(conflict)?))
}

async fn restore_backup(State(st): St, Path(id): Path<String>) -> Res<Value> {
    let kept = known_backup(&st, &id)?;
    backup::begin_restore(&st, &kept).map_err(|e| ApiError(StatusCode::CONFLICT, e))?;
    Ok(Json(json!({ "restoring": id })))
}

async fn delete_backup(State(st): St, Path(id): Path<String>) -> Res<Value> {
    let kept = known_backup(&st, &id)?;
    backup::remove(&st, &kept).map_err(|e| ApiError(StatusCode::CONFLICT, e))?;
    Ok(Json(json!({ "deleted": id })))
}

async fn download_backup(State(st): St, Path(id): Path<String>) -> Result<Response, ApiError> {
    use tokio::io::AsyncReadExt;
    let kept = known_backup(&st, &id)?;
    let file = match tokio::fs::File::open(backup::file(&st, &kept)).await {
        Ok(file) if kept.state != "running" => file,
        _ => return Err(missing("the backup's file")),
    };
    let size = file.metadata().await.map_err(|e| bad(e.to_string()))?.len();
    let parts = futures_util::stream::unfold(Some(file), |file| async move {
        let mut file = file?;
        let mut part = Vec::with_capacity(64 * 1024);
        match file.read_buf(&mut part).await {
            Ok(0) => None,
            Ok(_) => Some((Ok(part), Some(file))),
            Err(e) => Some((Err(e), None)),
        }
    });
    Response::builder()
        .header(header::CONTENT_TYPE, "application/gzip")
        .header(header::CONTENT_LENGTH, size)
        .header(
            header::CONTENT_DISPOSITION,
            format!("attachment; filename=\"{}.tar.gz\"", kept.id),
        )
        .body(Body::from_stream(parts))
        .map_err(|e| bad(e.to_string()))
}

// Unauthenticated pages.

async fn health() -> Json<Value> {
    Json(json!({ "status": "ok", "version": env!("CARGO_PKG_VERSION") }))
}

async fn dashboard() -> Response {
    let mut res = Html(include_str!("dashboard.html")).into_response();
    let h = res.headers_mut();
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; connect-src 'self'; \
             base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
        ),
    );
    h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

pub fn router(st: Arc<AppState>) -> Router {
    let api = Router::new()
        .route("/tokens", get(list_tokens).post(create_token))
        .route("/tokens/{id}", delete(revoke_token))
        .route("/activity", get(get_all_activity))
        .route("/projects/{id}/activity", get(get_activity))
        .route("/projects", get(list_projects).post(create_project))
        .route("/projects/{id}", get(get_project).delete(delete_project))
        .route("/projects/{id}/environments", post(create_environment))
        .route(
            "/projects/{id}/environments/{name}",
            delete(delete_environment),
        )
        .route("/projects/{id}/services", post(create_service))
        .route(
            "/projects/{id}/variables",
            get(get_shared_variables).put(put_shared_variables),
        )
        .route(
            "/projects/{id}/alerts",
            get(get_alerts).put(put_alerts).delete(delete_alerts),
        )
        .route(
            "/projects/{id}/alerts/limits",
            get(get_alert_limits).put(put_alert_limits),
        )
        .route("/projects/{id}/alerts/test", post(test_alerts))
        .route(
            "/services/{id}",
            get(get_service)
                .patch(update_service)
                .delete(delete_service),
        )
        .route(
            "/services/{id}/variables",
            get(get_variables).put(put_variables),
        )
        .route("/services/{id}/deploy", post(deploy_service))
        .route("/services/{id}/upload", post(upload_service))
        .route("/services/{id}/stop", post(stop_service))
        .route("/services/{id}/usage", get(get_usage))
        .route("/services/{id}/usage/history", get(get_usage_history))
        .route("/services/{id}/requests/history", get(get_request_history))
        .route("/services/{id}/run", post(run_in_service))
        .route("/services/{id}/shell", post(open_shell))
        .route("/shells/{session}/input", post(type_into_shell))
        .route(
            "/services/{id}/webhook",
            post(create_webhook).delete(delete_webhook),
        )
        .route("/services/{id}/branches", get(get_branches))
        .route("/services/{id}/branch", axum::routing::put(put_branch))
        .route("/services/{id}/deployments", get(list_deployments))
        .route("/services/{id}/domains", get(list_domains).post(add_domain))
        .route("/domains/{id}", delete(delete_domain))
        .route("/services/{id}/crons", get(list_crons).post(add_cron))
        .route("/crons/{id}", delete(delete_cron))
        .route(
            "/services/{id}/backups",
            get(list_backups).post(make_backup),
        )
        .route(
            "/services/{id}/backups/schedule",
            get(get_backup_schedule)
                .put(set_backup_schedule)
                .delete(delete_backup_schedule),
        )
        .route("/services/{id}/backups/upload", post(upload_backup))
        .route("/backups/{id}", delete(delete_backup))
        .route("/backups/{id}/restore", post(restore_backup))
        .route("/backups/{id}/download", get(download_backup))
        .route("/deployments/{id}", get(get_deployment))
        .route("/deployments/{id}/logs", get(get_logs))
        .route("/deployments/{id}/redeploy", post(redeploy))
        .layer(middleware::from_fn(to_its_end))
        .layer(DefaultBodyLimit::max(st.cfg.max_upload_mb * 1024 * 1024))
        // Outermost, so a request without a token is refused before its body is read.
        .layer(middleware::from_fn_with_state(st.clone(), auth))
        .fallback(|| async { missing("endpoint") });
    Router::new()
        .route("/health", get(health))
        .route("/hooks/{id}", post(receive_hook))
        .route("/", get(dashboard))
        .nest("/api/v1", api)
        .with_state(st)
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_token_for_one_project_reaches_nothing_outside_it() {
        use super::within;
        use axum::http::Method;
        let dir = tempfile::tempdir().unwrap();
        let st = crate::server::testing::state(dir.path());
        let mine = st.db.create_project("mine").unwrap();
        let other = st.db.create_project("other").unwrap();
        let env =
            |p: &crate::model::Project| st.db.environment(&p.id, "production").unwrap().unwrap();
        let web = crate::server::testing::service(&st, &mine.id, "web");
        let theirs = crate::server::testing::service(&st, &other.id, "web");
        let dep = |s: &crate::model::Service, p: &crate::model::Project| {
            st.db
                .create_deployment(&s.id, &env(p).id, "upload", None)
                .unwrap()
                .id
        };
        let (my_dep, their_dep) = (dep(&web, &mine), dep(&theirs, &other));
        let my_domain = st
            .db
            .add_domain(&web.id, &env(&mine).id, "a.example.com")
            .unwrap()
            .id;
        let their_domain = st
            .db
            .add_domain(&theirs.id, &env(&other).id, "b.example.com")
            .unwrap()
            .id;
        let their_cron = st
            .db
            .add_cron(&theirs.id, &env(&other).id, "* * * * *", "true")
            .unwrap()
            .id;
        let their_backup = st
            .db
            .add_backup(&theirs.id, &env(&other).id, "by hand", "ready")
            .unwrap()
            .id;
        let ok = |method: Method, path: String| within(&st, &mine.id, &method, &path);

        // Inside: by name or id, with or without the API prefix.
        for path in [
            "/projects/mine".to_string(),
            format!("/api/v1/projects/{}", mine.id),
            "/projects/mine/services".into(),
            format!("/services/{}", web.id),
            format!("/api/v1/services/{}/variables", web.id),
            format!("/deployments/{my_dep}/logs"),
            format!("/domains/{my_domain}"),
            "/shells/anysession/input".into(),
        ] {
            assert!(ok(Method::POST, path.clone()), "{path}");
        }
        // The list of projects may be read (its handler cuts it down), not added to.
        assert!(ok(Method::GET, "/projects".into()));
        assert!(!ok(Method::POST, "/projects".into()));
        // Outside: another project and everything in it, tokens, anything unknown.
        for path in [
            "/projects/other".to_string(),
            format!("/projects/{}/services", other.id),
            format!("/services/{}", theirs.id),
            format!("/services/{}/shell", theirs.id),
            format!("/deployments/{their_dep}/redeploy"),
            format!("/domains/{their_domain}"),
            format!("/crons/{their_cron}"),
            format!("/backups/{their_backup}"),
            format!("/backups/{their_backup}/download"),
            format!("/api/v1/backups/{their_backup}/restore"),
            "/tokens".into(),
            "/activity".into(),
            "/projects/other/activity".into(),
            "/tokens/abc".into(),
            "/".into(),
            "/somethingnew/abc".into(),
            // Encoded, so that it would read as "other" where it is carried out.
            "/projects/oth%65r".into(),
            format!("/services/{}%2Fvariables", theirs.id),
        ] {
            assert!(!ok(Method::GET, path.clone()), "{path}");
            assert!(!ok(Method::DELETE, path.clone()), "{path}");
        }
        // What does not exist is left to the handler, which says so to everyone.
        assert!(ok(Method::GET, "/projects/nosuch".into()));
        assert!(ok(Method::GET, "/services/nosuch".into()));
        assert!(ok(Method::GET, "/deployments/nosuch".into()));
        assert!(ok(Method::DELETE, "/domains/nosuch".into()));
        assert!(ok(Method::DELETE, "/crons/nosuch".into()));
        assert_eq!(st.db.project_of("tokens", "x"), None);
        // The server calls an alerts address from its own network, so a token
        // for one project may look at its own, and never set or use it.
        for (path, method) in [
            ("/projects/mine/alerts", Method::PUT),
            ("/projects/mine/alerts", Method::DELETE),
            ("/projects/mine/alerts/test", Method::POST),
            ("/projects/mine/alerts/limits", Method::PUT),
            ("/api/v1/projects/mine/alerts/", Method::PUT),
        ] {
            assert!(!ok(method.clone(), path.into()), "{method} {path}");
        }
        assert!(ok(Method::GET, "/projects/mine/alerts".into()));
        assert!(!ok(Method::GET, "/projects/other/alerts".into()));
        assert!(ok(Method::PUT, "/projects/mine/variables".into()));
        assert!(!ok(Method::GET, "/projects/other/variables".into()));
        // An encoded path is refused to a role that is not admin as well.
        assert!(!super::may("deploy", &Method::GET, "/projects/oth%65r"));
        assert!(!super::may("read", &Method::GET, "/services/x%2Fvariables"));
    }

    #[test]
    fn what_each_role_may_do() {
        use super::may;
        use axum::http::Method;
        let s = "/services/abc";
        // Looking: everyone, except at secrets and at the list of tokens.
        for path in ["/projects", "/projects/shop", s, "/deployments/d1/logs"] {
            for role in ["admin", "deploy", "read"] {
                assert!(may(role, &Method::GET, path), "{role} GET {path}");
                let nested = format!("/api/v1{path}");
                assert!(may(role, &Method::GET, &nested), "{role} GET {nested}");
            }
        }
        for path in [
            "/tokens",
            "/services/abc/variables",
            "/projects/shop/variables",
            "/api/v1/projects/shop/variables/",
            "/api/v1/tokens/",
            "/backups/b1/download",
            "/api/v1/backups/b1/download/",
        ] {
            assert!(may("admin", &Method::GET, path));
            assert!(!may("deploy", &Method::GET, path), "{path}");
            assert!(!may("read", &Method::GET, path), "{path}");
        }
        // Deploying: admin and deploy.
        for path in [
            "/services/abc/deploy",
            "/services/abc/upload",
            "/deployments/d1/redeploy",
        ] {
            assert!(may("admin", &Method::POST, path));
            assert!(may("deploy", &Method::POST, path), "{path}");
            assert!(!may("read", &Method::POST, path), "{path}");
        }
        // Everything else that changes something: admin only.
        let changes = [
            (Method::POST, "/projects"),
            (Method::POST, "/tokens"),
            (Method::POST, "/services/abc/run"),
            (Method::POST, "/services/abc/shell"),
            (Method::POST, "/shells/x/input"),
            (Method::POST, "/services/abc/stop"),
            (Method::POST, "/services/abc/webhook"),
            (Method::PUT, "/services/abc/branch"),
            (Method::POST, "/services/abc/deploy/extra"),
            (Method::PUT, "/services/abc/variables"),
            (Method::PUT, "/projects/shop/variables"),
            (Method::PATCH, "/services/abc"),
            (Method::DELETE, "/services/abc"),
            (Method::DELETE, "/tokens/t1"),
        ];
        for (method, path) in changes {
            assert!(may("admin", &method, path));
            assert!(!may("deploy", &method, path), "{method} {path}");
            assert!(!may("read", &method, path), "{method} {path}");
        }
        // Alerts: every role may see where they go; only admin changes that.
        let alerts = "/projects/shop/alerts";
        for role in ["admin", "deploy", "read"] {
            assert!(may(role, &Method::GET, alerts), "{role}");
        }
        for (method, path) in [
            (Method::PUT, alerts),
            (Method::DELETE, alerts),
            (Method::POST, "/projects/shop/alerts/test"),
            (Method::PUT, "/projects/shop/alerts/limits"),
        ] {
            assert!(may("admin", &method, path));
            assert!(!may("deploy", &method, path), "{method} {path}");
            assert!(!may("read", &method, path), "{method} {path}");
        }
        // A role nobody defined may do nothing.
        assert!(!may("owner", &Method::GET, "/projects"));
        assert!(!may("", &Method::GET, "/projects"));
    }

    use super::*;
    use crate::server::testing;
    use axum::body::Bytes;

    fn chunks(parts: &[&[u8]]) -> Body {
        let parts: Vec<Result<Bytes, std::io::Error>> = parts
            .iter()
            .map(|p| Ok(Bytes::copy_from_slice(p)))
            .collect();
        Body::from_stream(futures_util::stream::iter(parts))
    }

    #[test]
    fn an_address_is_locked_out_after_too_many_failures_and_let_back_in_later() {
        let limiter = LoginLimiter::default();
        let (a, b): (IpAddr, IpAddr) = (
            "203.0.113.1".parse().unwrap(),
            "203.0.113.2".parse().unwrap(),
        );
        let t0 = Instant::now();
        for _ in 0..MAX_FAILED_LOGINS {
            assert!(!limiter.blocked(a, t0));
            limiter.failed(a, t0);
        }
        assert!(limiter.blocked(a, t0));
        assert!(!limiter.blocked(b, t0), "another address is not affected");
        assert!(limiter.blocked(a, t0 + LOCKOUT - Duration::from_secs(1)));
        // When the time is up the count starts again from nothing.
        let later = t0 + LOCKOUT;
        assert!(!limiter.blocked(a, later));
        limiter.failed(a, later);
        assert!(!limiter.blocked(a, later));
        // Failures spread over more than the window never add up to a lockout.
        let slow = LoginLimiter::default();
        for i in 0..(MAX_FAILED_LOGINS * 3) {
            slow.failed(b, t0 + Duration::from_secs(u64::from(i) * 10));
        }
        assert!(!slow.blocked(
            b,
            t0 + Duration::from_secs(u64::from(MAX_FAILED_LOGINS * 3) * 10)
        ));
    }

    #[test]
    fn a_push_notice_must_carry_the_right_signature() {
        // The example from GitHub's documentation.
        let (secret, body) = ("It's a Secret to Everybody", b"Hello, World!");
        let good = "sha256=757107ea0eb2509fc211221cce984b8a37570b6d7586c22c46f4379c8b043e17";
        assert!(signed_by(secret, body, good));
        assert!(!signed_by("another secret", body, good));
        assert!(!signed_by(secret, b"Hello, World?", good));
        for bad in [
            "",
            "sha256=",
            "757107ea0eb2509fc211221cce984b8a37570b6d7586c22c46f4379c8b043e17",
            "sha1=757107ea0eb2509fc211221cce984b8a37570b6d7586c22c46f4379c8b043e17",
            "sha256=757107ea0eb2509fc211221cce984b8a37570b6d7586c22c46f4379c8b043e1",
            "sha256=757107ea0eb2509fc211221cce984b8a37570b6d7586c22c46f4379c8b043e1z",
            "sha256=é57107ea0eb2509fc211221cce984b8a37570b6d7586c22c46f4379c8b043e1",
        ] {
            assert!(!signed_by(secret, body, bad), "{bad}");
        }
    }

    #[tokio::test]
    async fn a_folder_that_is_still_held_is_removed_once_it_is_let_go() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        assert!(removed_in_time(&data).await, "nothing to remove");
        std::fs::create_dir(&data).unwrap();
        let held = std::fs::File::create(data.join("db")).unwrap();
        let later = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(400));
            drop(held);
        });
        assert!(removed_in_time(&data).await && !data.exists());
        later.join().unwrap();
    }

    #[test]
    fn a_merge_request_of_gitlab_and_a_pull_request_of_gitea_are_read() {
        // The fields as in GitLab's documentation.
        let gitlab = |changed: Value| {
            let mut mr = json!({
                "iid": 16, "action": "open", "source_branch": "feature/x",
                "source_project_id": 2, "target_project_id": 2
            });
            for (key, value) in changed.as_object().unwrap() {
                mr[key] = value.clone();
            }
            PullRequest::from_gitlab(&json!({ "object_attributes": mr }))
        };
        let pr = gitlab(json!({})).unwrap();
        assert_eq!(
            (pr.number, pr.branch.as_str(), pr.fork),
            (16, "feature/x", false)
        );
        assert!(gitlab(json!({ "source_project_id": 3 })).unwrap().fork);
        let unsaid = json!({ "source_project_id": null, "target_project_id": null });
        assert!(gitlab(unsaid).unwrap().fork);
        assert!(gitlab(json!({ "iid": null })).is_none());
        assert!(gitlab(json!({ "action": null })).is_none());
        for (changed, wanted) in [
            (json!({ "action": "open" }), "pushed"),
            (json!({ "action": "reopen" }), "pushed"),
            (
                json!({ "action": "update", "oldrev": "e59094b8" }),
                "pushed",
            ),
            (json!({ "action": "update" }), "other"),
            (json!({ "action": "approved" }), "other"),
            (json!({ "action": "close" }), "closed"),
            (json!({ "action": "merge" }), "closed"),
        ] {
            let said = match gitlab(changed.clone()).unwrap().change {
                Change::Pushed => "pushed",
                Change::Closed => "closed",
                Change::Other => "other",
            };
            assert_eq!(said, wanted, "{changed}");
        }
        let gitea = json!({ "action": "synchronized", "number": 4 });
        let pr = PullRequest::from_github(&gitea).unwrap();
        assert!(matches!(pr.change, Change::Pushed) && pr.fork);
    }

    #[tokio::test]
    async fn push_notices_are_refused_without_a_valid_signature() {
        use hmac::Mac;
        use tower::ServiceExt;
        let dir = tempfile::tempdir().unwrap();
        let st = testing::state(dir.path());
        let token = super::super::new_token();
        st.db.insert_token("t", &hash_token(&token)).unwrap();
        let project = st.db.create_project("hooks").unwrap();
        let app = router(st.clone());
        let call = |method: &str, path: &str, headers: Vec<(&str, String)>, body: &str| {
            let mut req = Request::builder().method(method).uri(path);
            for (k, v) in headers {
                req = req.header(k, v);
            }
            let req = req.body(Body::from(body.to_string())).unwrap();
            let app = app.clone();
            async move {
                let res = app.oneshot(req).await.unwrap();
                let status = res.status();
                let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
                    .await
                    .unwrap();
                let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
                (status, value)
            }
        };
        let auth = || {
            vec![
                ("authorization", format!("Bearer {token}")),
                ("content-type", "application/json".to_string()),
            ]
        };
        let make = |name: &str, repo: Option<&str>| {
            let mut body = json!({ "name": name });
            if let Some(repo) = repo {
                body["repo"] = json!(repo);
            }
            call(
                "POST",
                &format!("/api/v1/projects/{}/services", project.id),
                auth(),
                &body.to_string(),
            )
        };
        let (status, plain) = make("plain", None).await;
        assert_eq!(status, StatusCode::OK, "{plain}");
        let (status, repo) = make("fromgit", Some("https://example.invalid/a/b.git")).await;
        assert_eq!(status, StatusCode::OK, "{repo}");
        let (plain, repo) = (plain["id"].as_str().unwrap(), repo["id"].as_str().unwrap());

        // Creating a secret needs a token, and a repository to deploy from.
        let path = format!("/api/v1/services/{repo}/webhook");
        assert_eq!(
            call("POST", &path, vec![], "").await.0,
            StatusCode::UNAUTHORIZED
        );
        let (status, _) = call(
            "POST",
            &format!("/api/v1/services/{plain}/webhook"),
            auth(),
            "",
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        // A branch of its own for one environment.
        let project = st.db.service(repo).unwrap().unwrap().project_id;
        let staging = st.db.create_environment(&project, "staging").unwrap();
        let pr = st.db.create_environment(&project, "pr-9").unwrap();
        st.db.set_preview(repo, &pr.id, "topic", 9).unwrap();
        let mut json_auth = auth();
        json_auth.push(("content-type", "application/json".into()));
        for (id, env, branch, wanted) in [
            (repo, "staging", r#""develop""#, StatusCode::OK),
            (
                repo,
                "staging",
                r#""--upload-pack=x""#,
                StatusCode::BAD_REQUEST,
            ),
            (repo, "staging", r#""a b""#, StatusCode::BAD_REQUEST),
            (repo, "pr-9", r#""develop""#, StatusCode::BAD_REQUEST),
            (repo, "nowhere", r#""develop""#, StatusCode::NOT_FOUND),
            (plain, "production", r#""develop""#, StatusCode::BAD_REQUEST),
            ("nope", "production", r#""develop""#, StatusCode::NOT_FOUND),
        ] {
            let at = format!("/api/v1/services/{id}/branch?environment={env}");
            let body = format!("{{\"branch\":{branch}}}");
            let (status, said) = call("PUT", &at, json_auth.clone(), &body).await;
            assert_eq!(status, wanted, "{id} {env} {branch}: {said}");
        }
        let at = format!("/api/v1/services/{repo}/branches");
        let (_, said) = call("GET", &at, auth(), "").await;
        assert_eq!(
            said,
            json!([
                { "environment": "production", "branch": null, "follows": true },
                { "environment": "staging", "branch": "develop", "follows": true },
            ])
        );
        let put = format!("/api/v1/services/{repo}/branch?environment=staging");
        let (_, said) = call("PUT", &put, json_auth, r#"{"branch":""}"#).await;
        assert_eq!(said[1]["follows"], false, "{said}");
        assert_eq!(st.db.env_branch(repo, &staging.id).unwrap(), None);

        let (status, made) = call("POST", &path, auth(), "").await;
        assert_eq!(status, StatusCode::OK, "{made}");
        let secret = made["secret"].as_str().unwrap().to_string();
        let hook = made["path"].as_str().unwrap().to_string();
        assert!(secret.starts_with("whsec_") && hook == format!("/hooks/{repo}"));
        // The secret is not in the database as text.
        let db = std::fs::read(dir.path().join("freeway.db")).unwrap_or_default();
        assert!(!db.windows(secret.len()).any(|w| w == secret.as_bytes()));

        let sign = |secret: &str, body: &str| {
            let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(secret.as_bytes()).unwrap();
            mac.update(body.as_bytes());
            let hex: String = mac
                .finalize()
                .into_bytes()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            vec![("x-hub-signature-256", format!("sha256={hex}"))]
        };
        let body = r#"{"ref":"refs/heads/main"}"#;
        // No signature, a wrong one, the right one on another body, an
        // unknown service and a service without a secret: all the same answer.
        let refused = [
            call("POST", &hook, vec![], body).await,
            call("POST", &hook, sign("whsec_wrong", body), body).await,
            call("POST", &hook, sign(&secret, body), "{}").await,
            call("POST", "/hooks/nope", sign(&secret, body), body).await,
            call(
                "POST",
                &format!("/hooks/{plain}"),
                sign(&secret, body),
                body,
            )
            .await,
        ];
        for (status, answer) in &refused {
            assert_eq!(*status, StatusCode::UNAUTHORIZED);
            assert_eq!(answer, &refused[0].1);
        }
        assert_eq!(
            call("GET", &hook, vec![], "").await.0,
            StatusCode::METHOD_NOT_ALLOWED
        );
        // Signed properly: accepted.
        let (status, answer) = call("POST", &hook, sign(&secret, body), body).await;
        assert_eq!(
            (status, answer),
            (StatusCode::ACCEPTED, json!({ "checking": true }))
        );

        // GitLab sends the secret as it is, and nothing else will do.
        let from_gitlab = |token: &str, event: &str| {
            vec![
                ("x-gitlab-token", token.to_string()),
                ("x-gitlab-event", event.to_string()),
            ]
        };
        for wrong in ["", "whsec_wrong", &secret[1..]] {
            let (status, _) = call("POST", &hook, from_gitlab(wrong, "Push Hook"), body).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{wrong}");
        }
        let nowhere = format!("/hooks/{plain}");
        let (status, _) = call("POST", &nowhere, from_gitlab("", "Push Hook"), body).await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "no secret is not an empty one"
        );
        let (status, answer) = call("POST", &hook, from_gitlab(&secret, "Push Hook"), body).await;
        assert_eq!(
            (status, answer),
            (StatusCode::ACCEPTED, json!({ "checking": true }))
        );
        let merge = from_gitlab(&secret, "Merge Request Hook");
        let (status, answer) = call("POST", &hook, merge, body).await;
        assert_eq!(status, StatusCode::ACCEPTED);
        assert!(answer["ignored"].is_string(), "{answer}");

        // A notice about a pull request needs the same signature, and does
        // nothing unless previews were asked for with the webhook.
        let about_pr = |headers: Vec<(&'static str, String)>| {
            let mut headers = headers;
            headers.push(("x-github-event", "pull_request".into()));
            headers
        };
        assert_eq!(
            call("POST", &hook, about_pr(vec![]), body).await.0,
            StatusCode::UNAUTHORIZED
        );
        let (status, answer) = call("POST", &hook, about_pr(sign(&secret, body)), body).await;
        assert_eq!(status, StatusCode::ACCEPTED);
        assert!(
            answer["ignored"].as_str().unwrap().contains("off"),
            "{answer}"
        );
        assert!(!st.db.webhook_previews(repo));
        let (_, with) = call(
            "POST",
            &path,
            {
                let mut h = auth();
                h.push(("content-type", "application/json".into()));
                h
            },
            r#"{"previews":true}"#,
        )
        .await;
        assert_eq!(with["previews"], true, "{with}");
        assert!(st.db.webhook_previews(repo));
        let secret = with["secret"].as_str().unwrap().to_string();

        // A new secret replaces the old one; removing it closes the door.
        let (_, again) = call("POST", &path, auth(), "").await;
        let newer = again["secret"].as_str().unwrap().to_string();
        assert_ne!(newer, secret);
        assert_eq!(
            call("POST", &hook, sign(&secret, body), body).await.0,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            call("POST", &hook, sign(&newer, body), body).await.0,
            StatusCode::ACCEPTED
        );
        let (_, gone) = call("DELETE", &path, auth(), "").await;
        assert_eq!(gone, json!({ "removed": true }));
        assert_eq!(
            call("POST", &hook, sign(&newer, body), body).await.0,
            StatusCode::UNAUTHORIZED
        );
    }

    #[test]
    fn the_limiter_does_not_grow_without_limit() {
        let limiter = LoginLimiter::default();
        let t0 = Instant::now();
        let ip = |i: u32| IpAddr::from(std::net::Ipv4Addr::from(i));
        for i in 0..MAX_TRACKED_ADDRESSES as u32 {
            limiter.failed(ip(i), t0);
        }
        // Old entries are dropped once their time is up...
        limiter.failed(ip(u32::MAX), t0 + LOCKOUT);
        assert_eq!(limiter.0.lock().unwrap().len(), 1);
        // ...and a flood of fresh addresses still cannot pass the ceiling.
        for i in 0..(MAX_TRACKED_ADDRESSES as u32 + 5) {
            limiter.failed(ip(i), t0 + LOCKOUT);
        }
        assert!(limiter.0.lock().unwrap().len() <= MAX_TRACKED_ADDRESSES);
    }

    #[tokio::test]
    async fn failed_logins_are_counted_per_address_over_http() {
        use tower::ServiceExt;
        let dir = tempfile::tempdir().unwrap();
        let st = testing::state(dir.path());
        st.db
            .insert_token("t", &hash_token("freeway_good"))
            .unwrap();
        let call = |ip: [u8; 4], token: &'static str| {
            let st = st.clone();
            async move {
                let mut req = Request::get("/api/v1/projects")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap();
                req.extensions_mut()
                    .insert(ConnectInfo(SocketAddr::from((ip, 4000))));
                router(st).oneshot(req).await.unwrap().status()
            }
        };
        let (attacker, other) = ([198, 51, 100, 1], [198, 51, 100, 2]);
        assert_eq!(call(attacker, "freeway_good").await, StatusCode::OK);
        for _ in 0..MAX_FAILED_LOGINS {
            assert_eq!(
                call(attacker, "freeway_guess").await,
                StatusCode::UNAUTHORIZED
            );
        }
        // Locked out: even the right token is refused from that address...
        assert_eq!(
            call(attacker, "freeway_guess").await,
            StatusCode::TOO_MANY_REQUESTS
        );
        assert_eq!(
            call(attacker, "freeway_good").await,
            StatusCode::TOO_MANY_REQUESTS
        );
        // ...while everyone else carries on.
        assert_eq!(call(other, "freeway_good").await, StatusCode::OK);
        // Successful requests never count against an address.
        for _ in 0..(MAX_FAILED_LOGINS * 2) {
            assert_eq!(call(other, "freeway_good").await, StatusCode::OK);
        }
    }

    #[tokio::test]
    async fn uploads_are_written_to_disk_as_they_arrive() {
        let dir = tempfile::tempdir().unwrap();
        let part = dir.path().join("u.part");
        // The gzip marker may be split across two chunks.
        let body = chunks(&[&[0x1f], &[0x8b, 1, 2, 3], &[4, 5, 6, 7, 8, 9]]);
        store_upload(body, &part, 1024).await.unwrap();
        assert_eq!(
            std::fs::read(&part).unwrap(),
            [0x1f, 0x8b, 1, 2, 3, 4, 5, 6, 7, 8, 9]
        );
    }

    #[tokio::test]
    async fn uploads_that_are_too_big_or_not_gzip_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let part = dir.path().join("u.part");
        let status = |r: Result<(), ApiError>| r.unwrap_err().0;

        // Over the limit: refused as soon as the limit is crossed, and no more
        // than the limit was written.
        let big = vec![0u8; 600];
        let body = chunks(&[&[0x1f, 0x8b], &big, &big, &big]);
        assert_eq!(
            status(store_upload(body, &part, 1000).await),
            StatusCode::PAYLOAD_TOO_LARGE
        );
        assert!(std::fs::metadata(&part).unwrap().len() <= 1000);

        // Not gzip: refused on the first bytes, before the rest is read.
        let body = chunks(&[b"PK", &big, &big]);
        assert_eq!(
            status(store_upload(body, &part, 10_000).await),
            StatusCode::BAD_REQUEST
        );
        assert!(std::fs::metadata(&part).unwrap().len() < 600);

        // Too short to be a tarball, and empty.
        for body in [chunks(&[&[0x1f, 0x8b, 0]]), chunks(&[&[0x1f]]), chunks(&[])] {
            assert_eq!(
                status(store_upload(body, &part, 10_000).await),
                StatusCode::BAD_REQUEST
            );
        }

        // A body that breaks off part way.
        let broken: Vec<Result<Bytes, std::io::Error>> = vec![
            Ok(Bytes::from_static(&[0x1f, 0x8b, 0, 0])),
            Err(std::io::Error::other("client went away")),
        ];
        let body = Body::from_stream(futures_util::stream::iter(broken));
        assert_eq!(
            status(store_upload(body, &part, 10_000).await),
            StatusCode::PAYLOAD_TOO_LARGE
        );

        // A folder that does not exist.
        let nowhere = dir.path().join("missing").join("u.part");
        assert_eq!(
            status(store_upload(chunks(&[&[0x1f, 0x8b]]), &nowhere, 10).await),
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    #[tokio::test]
    async fn a_token_that_ends_stops_working_and_makes_none_that_outlasts_it() {
        use tower::ServiceExt;
        let dir = tempfile::tempdir().unwrap();
        let st = testing::state(dir.path());
        let ends = db::now() + 3600;
        for (name, at) in [
            ("lasting", None),
            ("brief", Some(ends)),
            ("over", Some(db::now())),
        ] {
            st.db
                .insert_token_for(name, &hash_token(name), "admin", None, at)
                .unwrap();
        }
        let app = router(st.clone());
        let make = |with: &str, body: Value| {
            let req = Request::builder()
                .method("POST")
                .uri("/api/v1/tokens")
                .header("authorization", format!("Bearer {with}"))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap();
            let app = app.clone();
            async move {
                let res = app.oneshot(req).await.unwrap();
                let status = res.status().as_u16();
                let body = axum::body::to_bytes(res.into_body(), usize::MAX)
                    .await
                    .unwrap();
                (status, serde_json::from_slice::<Value>(&body).unwrap())
            }
        };
        let (status, said) = make("over", json!({"name": "x"})).await;
        assert_eq!(status, 401);
        assert!(
            said["error"].as_str().unwrap().contains("has expired"),
            "{said}"
        );
        // For good only when asked by one that lasts.
        let (_, made) = make("lasting", json!({"name": "a"})).await;
        assert_eq!(made["expires_at"], Value::Null);
        let (_, made) = make("brief", json!({"name": "b"})).await;
        assert_eq!(made["expires_at"], ends);
        let (_, made) = make("brief", json!({"name": "c", "expires_in": 60})).await;
        assert!(made["expires_at"].as_i64().unwrap() < ends);
        for (with, seconds) in [
            ("brief", 7200),
            ("lasting", 59),
            ("lasting", -1),
            ("lasting", LONGEST_TOKEN + 1),
            ("lasting", i64::MAX),
        ] {
            let (status, said) = make(with, json!({"name": "d", "expires_in": seconds})).await;
            assert_eq!(status, 400, "{with} {seconds}: {said}");
        }
        assert_eq!(st.db.tokens().unwrap().len(), 6);
    }

    #[tokio::test]
    async fn what_is_done_is_noted_with_the_token_that_did_it() {
        use tower::ServiceExt;
        let dir = tempfile::tempdir().unwrap();
        let st = testing::state(dir.path());
        for (name, role) in [("boss", "admin"), ("viewer", "read"), ("ci", "deploy")] {
            st.db
                .insert_token_as(name, &hash_token(name), role)
                .unwrap();
        }
        let app = router(st.clone());
        let ask = |token: &str, method: &str, path: &str, body: &str| {
            let req = Request::builder()
                .method(method)
                .uri(format!("/api/v1{path}"))
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap();
            let app = app.clone();
            async move {
                let res = app.oneshot(req).await.unwrap();
                let status = res.status().as_u16();
                let body = axum::body::to_bytes(res.into_body(), usize::MAX)
                    .await
                    .unwrap();
                (
                    status,
                    serde_json::from_slice::<Value>(&body).unwrap_or_default(),
                )
            }
        };
        let made = ask("boss", "POST", "/projects", r#"{"name":"shop"}"#).await;
        assert_eq!((made.0, &made.1["name"]), (200, &json!("shop")));
        let svc = ask(
            "boss",
            "POST",
            "/projects/shop/services",
            r#"{"name":"web"}"#,
        )
        .await;
        let id = svc.1["id"].as_str().unwrap().to_string();
        ask(
            "boss",
            "POST",
            "/projects/shop/environments",
            r#"{"name":"staging"}"#,
        )
        .await;
        let secret = r#"{"set":{"S3CRET_NAME":"s3cret-value"}}"#;
        let vars = format!("/services/{id}/variables?environment=staging");
        assert_eq!(ask("boss", "PUT", &vars, secret).await.0, 200);
        assert_eq!(
            ask("boss", "PUT", "/projects/shop/variables", secret)
                .await
                .0,
            200
        );
        // Looking, being refused and getting it wrong do nothing, so they are not noted.
        assert_eq!(ask("viewer", "GET", "/projects/shop", "").await.0, 200);
        assert_eq!(ask("viewer", "PUT", &vars, secret).await.0, 403);
        assert_eq!(
            ask("boss", "POST", "/projects", r#"{"name":"no good!"}"#)
                .await
                .0,
            400
        );
        let token = ask("boss", "POST", "/tokens", r#"{"name":"temp"}"#).await.1;
        let revoke = format!("/tokens/{}", token["id"].as_str().unwrap());
        assert_eq!(ask("boss", "DELETE", &revoke, "").await.0, 200);

        let lines = |v: Value| -> Vec<String> {
            serde_json::from_value::<Vec<Activity>>(v)
                .unwrap()
                .into_iter()
                .map(|a| format!("{} {}", a.who, a.what))
                .collect()
        };
        let of_shop = lines(ask("boss", "GET", "/projects/shop/activity", "").await.1);
        assert_eq!(
            of_shop,
            [
                "boss changed the shared variables",
                "boss changed the variables of web in staging",
                "boss created the environment staging",
                "boss added the service web",
                "boss created the project",
            ]
        );
        assert_eq!(ask("boss", "DELETE", "/projects/shop", "").await.0, 200);
        // The project is gone; what was done in it is not.
        let (_, all) = ask("boss", "GET", "/activity?limit=3", "").await;
        assert_eq!(all[0]["project"], "shop");
        assert_eq!(
            lines(all.clone()),
            [
                "boss deleted the project",
                "boss revoked the token temp",
                "boss created the token temp",
            ]
        );
        let everything = ask("boss", "GET", "/activity", "").await.1.to_string();
        let new_token = token["token"].as_str().unwrap();
        for hidden in ["S3CRET_NAME", "s3cret-value", new_token] {
            assert!(!everything.contains(hidden), "{everything}");
        }
        // Who did what is for tokens that may do everything.
        for who in ["viewer", "ci"] {
            assert_eq!(ask(who, "GET", "/activity", "").await.0, 403);
            assert_eq!(ask(who, "GET", "/projects/shop/activity", "").await.0, 403);
        }

        // A client that hangs up, and a request that fails half-way.
        let act = |what: &str| {
            Some(Act {
                what: what.into(),
                project: None,
                makes: false,
            })
        };
        let noting = |what: &str| Noting {
            st: st.clone(),
            who: "boss".into(),
            act: act(what),
        };
        drop(noting("hung up"));
        let failed = StatusCode::INTERNAL_SERVER_ERROR.into_response();
        noting("broke").finish(failed).await;
        let last = st.db.activity(None, 2).unwrap();
        assert_eq!(last[0].outcome.as_deref(), Some("failed"));
        assert_eq!(last[1].outcome.as_deref(), Some("cut off"));
        assert_eq!((&*last[0].what, &*last[1].what), ("broke", "hung up"));
    }

    #[tokio::test]
    async fn nothing_is_deployed_to_what_is_being_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let st = testing::state(dir.path());
        let proj = st.db.create_project("shop").unwrap();
        let env = st.db.create_environment(&proj.id, "trial").unwrap();
        let web = testing::service(&st, &proj.id, "web");
        for id in [&env.id, &web.id] {
            let part = dir.path().join("up.part");
            std::fs::write(&part, "x").unwrap();
            let leaving = st.leaving(id);
            let refused = start_deployment(&st, &web, &env, "upload", None, Some(part.clone()));
            assert_eq!(refused.unwrap_err().0, StatusCode::CONFLICT);
            assert!(!part.exists(), "the upload is not kept");
            drop(leaving);
        }
        let all = st.db.deployments(&web.id, &env.id, 9).unwrap();
        assert!(all.len() == 2 && all.iter().all(|d| d.status == "failed"));
        assert!(start_deployment(&st, &web, &env, "upload", None, None).is_ok());
    }

    #[test]
    fn everything_that_changes_something_has_words_for_it() {
        let dir = tempfile::tempdir().unwrap();
        let st = testing::state(dir.path());
        let proj = st.db.create_project("shop").unwrap();
        let env = st.db.environment(&proj.id, "production").unwrap().unwrap();
        let web = testing::service(&st, &proj.id, "web").id;
        let dep = st
            .db
            .create_deployment(&web, &env.id, "upload", None)
            .unwrap()
            .id;
        let domain = st.db.add_domain(&web, &env.id, "a.example.com").unwrap().id;
        let backup = st
            .db
            .add_backup(&web, &env.id, "by hand", "ready")
            .unwrap()
            .id;
        let words = |method: &str, path: &str| {
            let method = axum::http::Method::from_bytes(method.as_bytes()).unwrap();
            let act = act_of(&st, &method, &path.parse().unwrap());
            act.map(|act| (act.what, act.project.map(|p| p.name)))
        };
        // Read from this file, so that a new route cannot be forgotten.
        let source = include_str!("api.rs");
        let routes = source.split("pub fn router(").nth(1).unwrap();
        let routes = routes.split(".layer(").next().unwrap();
        let mut seen = 0;
        for route in routes.split(".route(").skip(1) {
            let path = route.split('"').nth(1).unwrap();
            let item = match path.split('/').nth(1).unwrap() {
                "services" => &web,
                "deployments" => &dep,
                "domains" => &domain,
                "backups" => &backup,
                _ => "shop",
            };
            let path = path
                .replace("{id}", item)
                .replace("{session}", "x")
                .replace("{name}", "staging");
            for method in ["post", "put", "patch", "delete"] {
                let called = [format!("{method}("), format!("{method}::{method}(")];
                if !called.iter().any(|c| route.contains(c.as_str())) || path.starts_with("/shells")
                {
                    continue;
                }
                seen += 1;
                let (what, project) = words(&method.to_uppercase(), &path).unwrap();
                assert_ne!(what, "changed something", "{method} {path}");
                let of_service = !path.starts_with("/projects") && !path.starts_with("/tokens");
                if of_service && !path.starts_with("/crons") {
                    assert!(what.ends_with(" web"), "{method} {path}: {what}");
                    assert_eq!(project.as_deref(), Some("shop"), "{method} {path}");
                }
            }
        }
        assert!(seen > 25, "{seen}");
        let taken = words("GET", &format!("/api/v1/backups/{backup}/download")).unwrap();
        assert_eq!(
            taken,
            ("downloaded a backup of web".into(), Some("shop".into()))
        );
        assert_eq!(words("GET", "/projects"), None);
        assert_eq!(words("POST", "/shells/x/input"), None);
        assert_eq!(words("POST", "/new/thing").unwrap().0, "changed something");
    }

    #[tokio::test]
    async fn an_alerts_address_is_set_shown_by_its_host_only_and_removed() {
        use tower::ServiceExt;
        let dir = tempfile::tempdir().unwrap();
        let st = testing::state(dir.path());
        let token = super::super::new_token();
        st.db.insert_token("t", &hash_token(&token)).unwrap();
        st.db.create_project("shop").unwrap();
        let app = router(st.clone());
        let ask = |method: &str, path: &str, body: &str| {
            let req = Request::builder()
                .method(method)
                .uri(format!("/api/v1/projects/{path}"))
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap();
            let app = app.clone();
            async move {
                let res = app.oneshot(req).await.unwrap();
                let status = res.status().as_u16();
                let body = axum::body::to_bytes(res.into_body(), usize::MAX)
                    .await
                    .unwrap();
                (status, String::from_utf8_lossy(&body).into_owned())
            }
        };
        let none = (200, r#"{"host":null}"#.to_string());
        assert_eq!(ask("GET", "shop/alerts", "").await, none);
        assert_eq!(ask("POST", "shop/alerts/test", "").await.0, 404);
        // Refused, without saying the address back.
        for body in [
            r#""https://hooks.example.com/s3cret""#,
            r#"{"url": ["https://hooks.example.com/s3cret"]}"#,
            r#"{"url": "ftp://hooks.example.com/s3cret"}"#,
            r#"{"url": "https://me:s3cret@hooks.example.com/"}"#,
            "s3cret",
        ] {
            let (status, said) = ask("PUT", "shop/alerts", body).await;
            assert_eq!(status, 400, "{body}: {said}");
            assert!(!said.contains("s3cret"), "{said}");
        }
        assert_eq!(ask("GET", "shop/alerts", "").await, none);

        let body = r#"{"url": "https://hooks.example.com/s3cret?key=s3cret"}"#;
        let set = (200, r#"{"host":"hooks.example.com"}"#.to_string());
        assert_eq!(ask("PUT", "shop/alerts", body).await, set);
        assert_eq!(ask("GET", "shop/alerts", "").await, set);
        assert_eq!(ask("PUT", "nosuch/alerts", body).await.0, 404);

        // From where on it is told about high use.
        let limits = |memory: u32, slow: u32| {
            let body = format!(
                r#"{{"memory_percent":{memory},"cpu_percent":0,"error_percent":0,"slow_ms":{slow}}}"#
            );
            (200, body)
        };
        assert_eq!(ask("GET", "shop/alerts/limits", "").await, limits(90, 0));
        for (body, after) in [
            (r#"{"slow_ms":500}"#, limits(90, 500)),
            (r#"{"memory_percent":0,"slow_ms":null}"#, limits(0, 500)),
        ] {
            assert_eq!(ask("PUT", "shop/alerts/limits", body).await, after);
        }
        let (status, said) = ask("PUT", "shop/alerts/limits", r#"{"error_percent":101}"#).await;
        assert_eq!(status, 400, "{said}");
        assert_eq!(
            ask("PUT", "shop/alerts/limits", r#"{"disk":1}"#).await.0,
            422
        );
        assert_eq!(ask("GET", "shop/alerts/limits", "").await, limits(0, 500));

        assert_eq!(
            ask("DELETE", "shop/alerts", "").await,
            (200, r#"{"removed":true}"#.to_string())
        );
        assert_eq!(ask("GET", "shop/alerts", "").await, none);
    }

    #[tokio::test]
    async fn usage_history_is_served_for_the_time_asked_and_needs_a_token() {
        use tower::ServiceExt;
        let dir = tempfile::tempdir().unwrap();
        let st = testing::state(dir.path());
        let token = super::super::new_token();
        st.db.insert_token("t", &hash_token(&token)).unwrap();
        let proj = st.db.create_project("shop").unwrap();
        let env = st.db.environment(&proj.id, "production").unwrap().unwrap();
        let svc = Service {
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
            created_at: 0,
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
        };
        st.db.insert_service(&svc).unwrap();
        let now = db::now();
        for ago in [26 * 3600, 3 * 3600, 30 * 60, 20] {
            let point = UsagePoint {
                at: now - ago,
                cpu_percent: 1.5,
                memory_bytes: 5 << 20,
                memory_limit_bytes: 64 << 20,
                ..Default::default()
            };
            st.db.add_usage(&svc.id, &env.id, &point).unwrap();
        }
        let app = router(st.clone());
        let ask = |query: &str, with_token: bool| {
            let mut req =
                Request::builder().uri(format!("/api/v1/services/{}/usage/history{query}", svc.id));
            if with_token {
                req = req.header("authorization", format!("Bearer {token}"));
            }
            let app = app.clone();
            async move {
                let res = app.oneshot(req.body(Body::empty()).unwrap()).await.unwrap();
                let status = res.status();
                let body = axum::body::to_bytes(res.into_body(), usize::MAX)
                    .await
                    .unwrap();
                (
                    status,
                    serde_json::from_slice::<Value>(&body).unwrap_or(Value::Null),
                )
            }
        };
        assert_eq!(ask("", false).await.0, StatusCode::UNAUTHORIZED);
        let (status, hour) = ask("", true).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(hour.as_array().unwrap().len(), 2, "an hour unless asked");
        assert!(
            hour[0]["at"].as_i64() < hour[1]["at"].as_i64(),
            "oldest first"
        );
        assert_eq!(hour[1]["memory_bytes"], 5 << 20);
        assert_eq!(
            ask("?minutes=240", true).await.1.as_array().unwrap().len(),
            3
        );
        // Never more than the day that is kept, never less than a minute.
        assert_eq!(
            ask("?minutes=999999", true)
                .await
                .1
                .as_array()
                .unwrap()
                .len(),
            3
        );
        assert_eq!(
            ask("?minutes=-5", true).await.1.as_array().unwrap().len(),
            1,
            "less than a minute is taken as one, which holds the newest sample"
        );
        assert_eq!(
            ask("?environment=nope", true).await.0,
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn request_history_ends_with_what_is_not_stored_yet() {
        use crate::model::RequestPoint;
        use tower::ServiceExt;
        let dir = tempfile::tempdir().unwrap();
        let st = testing::state(dir.path());
        let proj = st.db.create_project("shop").unwrap();
        let other = st.db.create_project("other").unwrap();
        let env = st.db.environment(&proj.id, "production").unwrap().unwrap();
        let svc = testing::service(&st, &proj.id, "web");
        let dep = st
            .db
            .create_deployment(&svc.id, &env.id, "upload", None)
            .unwrap();
        st.db.set_port(&dep.id, 1).unwrap();
        st.go_live(&dep.id, &[]).unwrap();
        for (token, role, only) in [
            ("freeway_reader", "read", None),
            ("freeway_mine", "read", Some(proj.id.as_str())),
            ("freeway_theirs", "read", Some(other.id.as_str())),
        ] {
            st.db
                .insert_token_for(token, &hash_token(token), role, only, None)
                .unwrap();
        }
        let now = db::now();
        for ago in [26 * 3600, 3 * 3600, 30 * 60] {
            let point = RequestPoint {
                at: now - ago,
                requests: 7,
                ..Default::default()
            };
            st.db.add_requests(&svc.id, &env.id, &point).unwrap();
        }
        let app = router(st.clone());
        let ask = |query: &str, token: &str| {
            let req = Request::builder()
                .uri(format!(
                    "/api/v1/services/{}/requests/history{query}",
                    svc.id
                ))
                .header("authorization", format!("Bearer {token}"));
            let app = app.clone();
            async move {
                let res = app.oneshot(req.body(Body::empty()).unwrap()).await.unwrap();
                let status = res.status();
                let body = axum::body::to_bytes(res.into_body(), usize::MAX)
                    .await
                    .unwrap();
                let points: Vec<RequestPoint> = serde_json::from_slice(&body).unwrap_or_default();
                (status, points)
            }
        };
        assert_eq!(ask("", "freeway_wrong").await.0, StatusCode::UNAUTHORIZED);
        assert_eq!(ask("", "freeway_theirs").await.0, StatusCode::FORBIDDEN);
        assert_eq!(ask("", "freeway_mine").await.0, StatusCode::OK);
        let (status, hour) = ask("", "freeway_reader").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(hour.len(), 1, "an hour unless asked, and nothing waiting");

        let tally = st.tallies.read().unwrap().of_service(&svc.id, &env.id);
        tally
            .unwrap()
            .note(StatusCode::NOT_FOUND, Duration::from_millis(2));
        let (_, hour) = ask("", "freeway_reader").await;
        assert_eq!(hour.len(), 2);
        assert_eq!((hour[1].requests, hour[1].client_errors), (1, 1));
        assert!(hour[1].at >= now, "the waiting counts are as of now");
        assert_eq!(ask("?minutes=240", "freeway_reader").await.1.len(), 3);
        // Never more than the day that is kept, never less than a minute.
        assert_eq!(ask("?minutes=999999", "freeway_reader").await.1.len(), 3);
        assert_eq!(ask("?minutes=-5", "freeway_reader").await.1.len(), 1);
        assert_eq!(
            ask("?environment=nope", "freeway_reader").await.0,
            StatusCode::NOT_FOUND
        );
    }

    #[test]
    fn copies_are_limited_and_do_not_mix_with_a_volume() {
        let blank = || Service {
            id: "s".into(),
            project_id: "p".into(),
            name: "web".into(),
            image: None,
            repo: None,
            branch: None,
            start_command: None,
            build_command: None,
            port: None,
            healthcheck_path: None,
            volume_path: None,
            created_at: 0,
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
        };
        let set = |svc: &mut Service, input: ServiceInput| apply(svc, input).map_err(|e| e.1);
        let copies = |n| ServiceInput {
            replicas: Some(n),
            tcp_port: None,
            sleep_after: None,
            deploy_on_push: None,
            root: None,
            dockerfile: None,
            worker: None,
            restart: None,
            ..Default::default()
        };
        // Deploy on push: only a service with a repository has it to turn off.
        let pushes = |on| ServiceInput {
            deploy_on_push: Some(on),
            root: None,
            dockerfile: None,
            worker: None,
            restart: None,
            ..Default::default()
        };
        let mut from_repo = blank();
        assert!(set(&mut from_repo, pushes(false)).is_err());
        from_repo.repo = Some("https://example.com/r.git".into());
        set(&mut from_repo, pushes(false)).unwrap();
        assert_eq!(from_repo.deploy_on_push, Some(false));
        set(&mut from_repo, copies(1)).unwrap();
        assert_eq!(from_repo.deploy_on_push, Some(false), "left alone");
        set(&mut from_repo, pushes(true)).unwrap();
        assert_eq!(from_repo.deploy_on_push, None);

        // Sleep when idle: minutes, zero for never, on either runtime.
        let sleep = |minutes| ServiceInput {
            sleep_after: Some(minutes),
            ..Default::default()
        };
        let mut svc = blank();
        set(&mut svc, sleep(15)).unwrap();
        assert_eq!(svc.sleep_after, Some(15));
        set(&mut svc, ServiceInput::default()).unwrap();
        assert_eq!(svc.sleep_after, Some(15), "other settings leave it alone");
        set(&mut svc, sleep(10080)).unwrap();
        assert!(set(&mut svc, sleep(10081))
            .unwrap_err()
            .contains("at most 10080"));
        set(&mut svc, sleep(0)).unwrap();
        assert_eq!(svc.sleep_after, None);
        let mut plain = blank();
        set(&mut plain, sleep(5)).unwrap();
        assert_eq!(plain.sleep_after, Some(5));
        // Turning it off is always allowed.
        set(&mut blank(), sleep(0)).unwrap();

        let mut svc = blank();
        set(&mut svc, copies(3)).unwrap();
        assert_eq!(svc.replicas, Some(3));
        // Other settings leave it alone; 1 and 0 both mean a single copy.
        set(&mut svc, ServiceInput::default()).unwrap();
        assert_eq!(svc.replicas, Some(3));
        set(&mut svc, copies(1)).unwrap();
        assert_eq!(svc.replicas, None);
        set(&mut svc, copies(16)).unwrap();
        set(&mut svc, copies(0)).unwrap();
        assert_eq!(svc.replicas, None);
        assert!(set(&mut svc, copies(17))
            .unwrap_err()
            .contains("at most 16"));

        // On either runtime, but not with a volume, whichever comes first.
        set(&mut blank(), copies(2)).unwrap();
        let volume = || ServiceInput {
            volume_path: Some("/data".into()),
            ..Default::default()
        };
        let mut svc = blank();
        set(&mut svc, copies(2)).unwrap();
        assert!(set(&mut svc, volume()).unwrap_err().contains("one copy"));
        let mut svc = blank();
        set(&mut svc, volume()).unwrap();
        assert!(set(&mut svc, copies(2)).unwrap_err().contains("one copy"));
    }

    #[tokio::test]
    async fn deployments_past_the_queue_limit_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let st = testing::state(dir.path());
        let proj = st.db.create_project("shop").unwrap();
        let env = st.db.environment(&proj.id, "production").unwrap().unwrap();
        let service = |name: &str| {
            let svc = Service {
                id: db::new_id(),
                project_id: proj.id.clone(),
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
        };
        let web = service("web");
        for _ in 0..MAX_QUEUED_PER_SERVICE {
            assert!(queue_has_room(&st, &web, &env).is_ok());
            st.db
                .create_deployment(&web.id, &env.id, "upload", None)
                .unwrap();
        }
        let full = queue_has_room(&st, &web, &env).unwrap_err();
        assert_eq!(full.0, StatusCode::TOO_MANY_REQUESTS);
        assert!(full.1.contains("deployments waiting"), "{}", full.1);

        // The refusal removes the stored upload and creates no deployment.
        let part = st.cfg.data_dir.join("builds").join("x.part");
        std::fs::write(&part, b"upload").unwrap();
        let before = st.db.in_flight(&web.id, &env.id).unwrap();
        let refused = start_deployment(&st, &web, &env, "upload", None, Some(part.clone()));
        assert_eq!(refused.unwrap_err().0, StatusCode::TOO_MANY_REQUESTS);
        assert!(!part.exists());
        assert_eq!(st.db.in_flight(&web.id, &env.id).unwrap(), before);

        // Another service is not affected until the whole server is busy.
        let api = service("api");
        assert!(queue_has_room(&st, &api, &env).is_ok());
        let mut n = 0;
        while st.db.in_flight(&api.id, &env.id).unwrap().1 < MAX_QUEUED {
            let other = service(&format!("s{n}"));
            st.db
                .create_deployment(&other.id, &env.id, "upload", None)
                .unwrap();
            n += 1;
        }
        let busy = queue_has_room(&st, &api, &env).unwrap_err();
        assert!(busy.1.contains("the server is busy"), "{}", busy.1);

        // Finished deployments free their place.
        let done = st
            .db
            .create_deployment(&api.id, &env.id, "upload", None)
            .unwrap();
        st.db.set_status(&done.id, "failed", None).unwrap();
        assert_eq!(st.db.in_flight(&api.id, &env.id).unwrap().0, 0);
    }
}
