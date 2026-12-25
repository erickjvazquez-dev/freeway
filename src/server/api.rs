//! The HTTP API. Everything under `/api/v1` needs a bearer token.

use super::{db, deploy, hash_token, AppState};
use crate::{model::*, validate};
use axum::{
    body::Bytes,
    extract::{DefaultBodyLimit, Path, Query, Request, State},
    http::{header, HeaderValue, StatusCode},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{delete, get, post},
    Json, Router,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    io::{Read, Seek, SeekFrom},
    sync::Arc,
};

type St = State<Arc<AppState>>;

pub struct ApiError(StatusCode, String);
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
        eprintln!("database error: {e}");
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
struct LogQuery {
    offset: Option<u64>,
}

async fn auth(State(st): St, req: Request, next: Next) -> Response {
    let token = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|h| h.to_str().ok())
        .and_then(|h| h.strip_prefix("Bearer "));
    match token {
        // Tokens are looked up by hash, so the comparison leaks nothing about a near miss.
        Some(t) if st.db.token_valid(&hash_token(t)) => next.run(req).await,
        _ => ApiError(StatusCode::UNAUTHORIZED, "missing or invalid token".into()).into_response(),
    }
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

fn status_of(
    st: &AppState,
    svc: Service,
    proj: &Project,
    env: &Environment,
) -> Result<ServiceStatus, ApiError> {
    let recent = st.db.deployments(&svc.id, &env.id, 20)?;
    Ok(ServiceStatus {
        url: st.public_url(&st.default_host(&svc, proj, env)),
        environment: env.name.clone(),
        active: recent.iter().find(|d| d.status == "active").cloned(),
        latest: recent.first().cloned(),
        domains: st.db.domains(&svc.id, &env.id)?,
        service: svc,
    })
}

fn start_deployment(
    st: &Arc<AppState>,
    svc: &Service,
    env: &Environment,
    source: &str,
    artifact: Option<&str>,
    upload: Option<Bytes>,
) -> Result<Deployment, ApiError> {
    let dep = st
        .db
        .create_deployment(&svc.id, &env.id, source, artifact)?;
    let tarball = match upload {
        Some(bytes) => {
            let path = st
                .cfg
                .data_dir
                .join("builds")
                .join(format!("{}.tgz", dep.id));
            std::fs::write(&path, &bytes).map_err(|e| {
                eprintln!("cannot store upload: {e}");
                ApiError(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "could not store the upload".into(),
                )
            })?;
            Some(path)
        }
        None => None,
    };
    tokio::spawn(deploy::run(st.clone(), dep.clone(), tarball));
    Ok(dep)
}

// Projects and environments.

async fn list_projects(State(st): St) -> Res<Vec<Project>> {
    Ok(Json(st.db.projects()?))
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
    for svc in st.db.services(&proj.id)? {
        deploy::stop_in_flight(&st, &svc.id).await;
        deploy::stop_service(&st, &svc.id, None).await;
        remove_service_files(&st, &svc.id)?;
    }
    st.db.delete_project(&proj.id)?;
    st.rebuild_routes();
    Ok(Json(json!({ "deleted": proj.name })))
}

async fn create_environment(
    State(st): St,
    Path(key): Path<String>,
    Json(input): Json<NameInput>,
) -> Res<Environment> {
    let proj = project(&st, &key)?;
    validate::name(&input.name).map_err(bad)?;
    Ok(Json(st.db.create_environment(&proj.id, &input.name)?))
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
    if svc.image.is_some() && svc.repo.is_some() {
        return Err(bad(
            "a service runs either an image or a repository, not both",
        ));
    }
    Ok(())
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
        created_at: db::now(),
    };
    apply(&mut svc, input)?;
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

async fn update_service(
    State(st): St,
    Path(id): Path<String>,
    Json(input): Json<ServiceInput>,
) -> Res<Service> {
    let mut svc = service(&st, &id)?;
    apply(&mut svc, input)?;
    st.db.update_service(&svc)?;
    st.rebuild_routes();
    Ok(Json(svc))
}

/// Delete the stored builds and logs of a service that is being deleted.
/// Logs can hold whatever the app printed, so they must not outlive it.
fn remove_service_files(st: &Arc<AppState>, service_id: &str) -> Result<(), ApiError> {
    let mut stuck = Vec::new();
    for dep_id in st.db.deployment_ids(service_id)? {
        let _ = std::fs::remove_file(st.log_path(&dep_id));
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

// Variables.

async fn get_variables(
    State(st): St,
    Path(id): Path<String>,
    Query(q): Query<EnvQuery>,
) -> Res<BTreeMap<String, String>> {
    let svc = service(&st, &id)?;
    let env = environment(&st, &svc.project_id, &q)?;
    Ok(Json(st.db.variables(&svc.id, &env.id)?))
}

async fn put_variables(
    State(st): St,
    Path(id): Path<String>,
    Query(q): Query<EnvQuery>,
    Json(update): Json<VariablesUpdate>,
) -> Res<BTreeMap<String, String>> {
    let svc = service(&st, &id)?;
    let env = environment(&st, &svc.project_id, &q)?;
    for (key, value) in &update.set {
        validate::env_key(key).map_err(bad)?;
        validate::env_value(value).map_err(bad)?;
    }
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
            .find_map(|d| d.artifact.filter(|_| d.status == "active" || d.status == "removed"))
            .ok_or_else(|| bad("nothing to deploy yet: run `freeway up` in the app's folder, or give the service an image or a repository"))?;
        start_deployment(&st, &svc, &env, "redeploy", Some(&last), None)?
    };
    Ok(Json(dep))
}

async fn upload_service(
    State(st): St,
    Path(id): Path<String>,
    Query(q): Query<EnvQuery>,
    body: Bytes,
) -> Res<Deployment> {
    let svc = service(&st, &id)?;
    let env = environment(&st, &svc.project_id, &q)?;
    if svc.image.is_some() || svc.repo.is_some() {
        return Err(bad(
            "this service deploys from an image or a repository, not from uploads",
        ));
    }
    // A gzip stream starts with these two bytes.
    if body.len() < 10 || body[0] != 0x1f || body[1] != 0x8b {
        return Err(bad("the upload must be a gzipped tarball"));
    }
    Ok(Json(start_deployment(
        &st,
        &svc,
        &env,
        "upload",
        None,
        Some(body),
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

/// One chunk of a deployment's log, starting at a byte offset. Clients poll
/// with the returned `next_offset` to follow the log.
async fn get_logs(
    State(st): St,
    Path(id): Path<String>,
    Query(q): Query<LogQuery>,
) -> Res<LogChunk> {
    const CHUNK: u64 = 256 * 1024;
    let dep = st
        .db
        .deployment(&id)?
        .ok_or_else(|| missing("deployment"))?;
    let offset = q.offset.unwrap_or(0);
    let mut buf = Vec::new();
    if let Ok(mut file) = std::fs::File::open(st.log_path(&dep.id)) {
        if file.seek(SeekFrom::Start(offset)).is_ok() {
            let _ = file.take(CHUNK).read_to_end(&mut buf);
        }
    }
    Ok(Json(LogChunk {
        next_offset: offset + buf.len() as u64,
        data: String::from_utf8_lossy(&buf).into_owned(),
        status: dep.status,
    }))
}

// Domains.

async fn list_domains(
    State(st): St,
    Path(id): Path<String>,
    Query(q): Query<EnvQuery>,
) -> Res<Vec<Domain>> {
    let svc = service(&st, &id)?;
    let env = environment(&st, &svc.project_id, &q)?;
    Ok(Json(st.db.domains(&svc.id, &env.id)?))
}

async fn add_domain(
    State(st): St,
    Path(id): Path<String>,
    Query(q): Query<EnvQuery>,
    Json(input): Json<HostInput>,
) -> Res<Domain> {
    let svc = service(&st, &id)?;
    let env = environment(&st, &svc.project_id, &q)?;
    let host = input.host.to_ascii_lowercase();
    validate::domain(&host).map_err(bad)?;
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
        .route("/projects", get(list_projects).post(create_project))
        .route("/projects/{id}", get(get_project).delete(delete_project))
        .route("/projects/{id}/environments", post(create_environment))
        .route("/projects/{id}/services", post(create_service))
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
        .route("/services/{id}/deployments", get(list_deployments))
        .route("/services/{id}/domains", get(list_domains).post(add_domain))
        .route("/domains/{id}", delete(delete_domain))
        .route("/deployments/{id}", get(get_deployment))
        .route("/deployments/{id}/logs", get(get_logs))
        .route("/deployments/{id}/redeploy", post(redeploy))
        .layer(DefaultBodyLimit::max(st.cfg.max_upload_mb * 1024 * 1024))
        // Outermost, so a request without a token is refused before its body is read.
        .layer(middleware::from_fn_with_state(st.clone(), auth))
        .fallback(|| async { missing("endpoint") });
    Router::new()
        .route("/health", get(health))
        .route("/", get(dashboard))
        .nest("/api/v1", api)
        .with_state(st)
}
