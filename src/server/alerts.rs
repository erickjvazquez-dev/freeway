//! Tells a web address of a project's when one of its deployments fails, a
//! running service crashes or is about to run out of memory, or a scheduled
//! backup fails.

use super::{
    db::{StatusEvent, BACKUP_FAILED, MEMORY_HIGH},
    AppState,
};
use serde_json::{json, Value};
use std::{sync::Arc, time::Duration};
use tokio::{sync::Semaphore, task::JoinHandle};

/// How long one try may take.
const TIMEOUT: Duration = Duration::from_secs(10);
/// The waits between the tries: one more try than there are waits.
const WAITS: [Duration; 2] = [Duration::from_secs(5), Duration::from_secs(30)];
/// How many messages are being delivered at the same time.
const AT_ONCE: usize = 8;
/// The most of an error that is sent.
const ERROR_CHARS: usize = 500;
/// The longest address accepted.
const URL_CHARS: usize = 2000;

/// The client alerts are sent with. It follows no redirect, so a message only
/// goes to the address that was set, and uses no proxy from the environment.
pub fn client() -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
}

/// Whether an address may be set for alerts. What is wrong is said without
/// repeating the address, which may hold a secret.
pub fn check_url(url: &str) -> Result<reqwest::Url, &'static str> {
    if url.chars().count() > URL_CHARS {
        return Err("an alerts address may be at most 2000 characters");
    }
    let parsed = reqwest::Url::parse(url).map_err(|_| "that is not a web address")?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("an alerts address starts with http:// or https://");
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        return Err("an alerts address needs a host");
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("an alerts address may not hold a user name or password");
    }
    Ok(parsed)
}

/// The only part of an address that is ever shown or logged.
pub fn host_of(url: &str) -> Option<String> {
    reqwest::Url::parse(url)
        .ok()?
        .host_str()
        .map(str::to_string)
}

/// The message. `text` is what Slack-style receivers show and `content` what
/// Discord-style ones show.
fn message(line: &str, fields: Value) -> Value {
    // Slack reads `<!channel>` in a text as a ping, and asks for these three
    // characters to be written this way.
    let escaped = line
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    let mut body = json!({
        "text": escaped,
        "content": line,
        // An error's text must not ping people.
        "allowed_mentions": { "parse": [] },
    });
    if let (Some(body), Value::Object(fields)) = (body.as_object_mut(), fields) {
        body.extend(fields);
    }
    body
}

/// An error as it is sent: cut short, and with nothing that could break the
/// line it is part of.
fn clean(error: &str) -> String {
    error
        .chars()
        .take(ERROR_CHARS)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// What is said about a deployment that failed or crashed.
fn about(
    project: &str,
    environment: &str,
    service: &str,
    deployment: Option<&str>,
    status: &str,
    error: &str,
) -> Value {
    let error = clean(error);
    let who = format!("{project}/{service} ({environment})");
    let mut line = if status == "crashed" {
        format!("{who} crashed")
    } else if status == BACKUP_FAILED {
        format!("{who}: the scheduled backup failed")
    } else if status == MEMORY_HIGH {
        format!("{who} is running out of memory")
    } else {
        format!(
            "{who}: deployment {} failed",
            deployment.unwrap_or_default()
        )
    };
    if !error.is_empty() {
        line = format!("{line}: {error}");
    }
    message(
        &line,
        json!({
            "project": project,
            "environment": environment,
            "service": service,
            "deployment": deployment,
            "status": status,
            "error": error,
        }),
    )
}

/// The message sent when someone asks to see that the address works.
pub fn test_message(project: &str) -> Value {
    message(
        &format!("{project}: a test alert from freeway"),
        json!({
            "project": project,
            "environment": null,
            "service": null,
            "deployment": null,
            "status": "test",
            "error": null,
        }),
    )
}

/// One try. `Ok` holds the status of an answer that accepted the message;
/// `Err` a status or a short reason, neither of which names the address. The
/// answer's body is not read.
pub async fn send(client: &reqwest::Client, url: &str, body: &Value) -> Result<u16, String> {
    let sent = client
        .post(url)
        .header(reqwest::header::USER_AGENT, "freeway")
        .timeout(TIMEOUT)
        .json(body)
        .send()
        .await;
    match sent {
        Ok(answer) if answer.status().is_success() => Ok(answer.status().as_u16()),
        Ok(answer) => Err(answer.status().as_u16().to_string()),
        Err(e) => {
            let e = e.without_url();
            Err(if e.is_timeout() {
                "no answer in time".to_string()
            } else if e.is_connect() {
                "could not connect".to_string()
            } else {
                e.to_string()
            })
        }
    }
}

/// Send, and try again after each of the waits if that did not work. Returns
/// why the last try failed.
async fn deliver(
    client: &reqwest::Client,
    url: &str,
    body: &Value,
    waits: &[Duration],
    limit: &Semaphore,
) -> Result<(), String> {
    let mut waits = waits.iter();
    loop {
        // Held for the try only: messages waiting to be tried again must not
        // hold up those of other projects.
        let turn = limit.acquire().await.map_err(|e| e.to_string())?;
        let sent = send(client, url, body).await;
        drop(turn);
        let why = match sent {
            Ok(_) => return Ok(()),
            Err(why) => why,
        };
        let Some(wait) = waits.next() else {
            return Err(why);
        };
        tokio::time::sleep(*wait).await;
    }
}

/// How close a deployment is to its limit, from its newest sample.
fn memory_line(st: &AppState, dep: &crate::model::Deployment) -> Option<String> {
    let since = super::db::now() - 600;
    let samples = st
        .db
        .usage_since(&dep.service_id, &dep.environment_id, since);
    let last = samples.ok()?.pop()?;
    Some(format!(
        "{} of its {} MiB used, and over 90% for {} minutes. At the limit the app is killed",
        last.memory_bytes >> 20,
        last.memory_limit_bytes >> 20,
        super::metrics::HIGH_FOR
    ))
}

/// The address and message for an event, if its project has an address. Looked
/// up as the event arrives, before anything can be deleted.
fn prepare(st: &AppState, (id, status): &StatusEvent) -> Option<(String, String, Value)> {
    let (service_id, env_id, deployment, error) = if status == BACKUP_FAILED {
        let b = st.db.backup(id).ok()??;
        (b.service_id, b.environment_id, None, b.error)
    } else {
        let d = st.db.deployment(id).ok()??;
        let error = if status == MEMORY_HIGH {
            memory_line(st, &d)
        } else {
            d.error
        };
        (d.service_id, d.environment_id, Some(d.id), error)
    };
    let svc = st.db.service(&service_id).ok()??;
    let env = st.db.environment_by_id(&env_id).ok()??;
    if st.is_leaving(&svc.id) || st.is_leaving(&env.id) {
        return None;
    }
    let proj = st.db.project(&svc.project_id).ok()??;
    let url = st.db.alert_url(&proj.id).ok()??;
    let body = about(
        &proj.name,
        &env.name,
        &svc.name,
        deployment.as_deref(),
        status,
        error.as_deref().unwrap_or_default(),
    );
    Some((proj.name, url, body))
}

/// Deliver in a task of its own, so one slow receiver does not hold up others.
fn start(
    st: &Arc<AppState>,
    limit: &Arc<Semaphore>,
    event: &StatusEvent,
    waits: &'static [Duration],
) -> Option<JoinHandle<()>> {
    let (project, url, body) = prepare(st, event)?;
    let (client, limit) = (st.alerts.clone(), limit.clone());
    Some(tokio::spawn(async move {
        if let Err(why) = deliver(&client, &url, &body, waits, &limit).await {
            crate::warn!(
                "warning: an alert for project {project} could not be delivered to {}: {why}",
                host_of(&url).unwrap_or_default()
            );
        }
    }))
}

/// Send something about the server itself to every address there is.
pub fn tell_everyone(st: &Arc<AppState>, status: &str, line: &str) -> Vec<JoinHandle<()>> {
    let body = message(
        &format!("The freeway server: {line}"),
        json!({
            "project": null,
            "environment": null,
            "service": null,
            "deployment": null,
            "status": status,
            "error": line,
        }),
    );
    let limit = Arc::new(Semaphore::new(AT_ONCE));
    let urls = st.db.alert_urls().unwrap_or_default();
    urls.into_iter()
        .map(|url| {
            let (client, limit, body) = (st.alerts.clone(), limit.clone(), body.clone());
            tokio::spawn(async move {
                if let Err(why) = deliver(&client, &url, &body, &WAITS, &limit).await {
                    crate::warn!(
                        "warning: an alert about the server could not be delivered to {}: {why}",
                        host_of(&url).unwrap_or_default()
                    );
                }
            })
        })
        .collect()
}

/// Send an alert for every failure and crash, for as long as the server runs.
pub async fn run_forever(st: Arc<AppState>) {
    let Some(mut events) = st.db.status_events() else {
        return;
    };
    let limit = Arc::new(Semaphore::new(AT_ONCE));
    while let Some(event) = events.recv().await {
        start(&st, &limit, &event, &WAITS);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        http::{HeaderMap, StatusCode},
        response::IntoResponse,
    };
    use std::sync::Mutex;

    type Got = Arc<Mutex<Vec<(String, HeaderMap, Value)>>>;

    /// A receiver on this machine that answers with the given statuses in
    /// turn, then 200, and keeps what it was sent. A 302 points at `/next`.
    async fn receiver(statuses: &[u16]) -> (String, Got) {
        let got = Got::default();
        let (kept, statuses) = (got.clone(), statuses.to_vec());
        let app = axum::Router::new().fallback(
            move |uri: axum::http::Uri, headers: HeaderMap, body: String| {
                let (kept, statuses) = (kept.clone(), statuses.clone());
                async move {
                    let mut kept = kept.lock().unwrap();
                    let status = statuses.get(kept.len()).copied().unwrap_or(200);
                    let body = serde_json::from_str(&body).unwrap_or(Value::Null);
                    kept.push((uri.path().to_string(), headers, body));
                    let status = StatusCode::from_u16(status).unwrap();
                    (status, [("location", "/next")]).into_response()
                }
            },
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/hook", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (url, got)
    }

    const SOON: [Duration; 2] = [Duration::from_millis(10), Duration::from_millis(20)];

    #[test]
    fn the_message_is_one_line_with_a_shortened_error() {
        let crashed = about(
            "shop",
            "production",
            "web",
            Some("abc123"),
            "crashed",
            "the app exited again and again; see its logs",
        );
        let line = "shop/web (production) crashed: the app exited again and again; see its logs";
        assert_eq!(
            crashed,
            json!({
                "text": line,
                "content": line,
                "allowed_mentions": { "parse": [] },
                "project": "shop",
                "environment": "production",
                "service": "web",
                "deployment": "abc123",
                "status": "crashed",
                "error": "the app exited again and again; see its logs",
            })
        );
        let memory = about("shop", "production", "web", Some("d1"), MEMORY_HIGH, "x");
        assert_eq!(
            memory["content"],
            "shop/web (production) is running out of memory: x"
        );
        let backup = about("shop", "production", "db", None, BACKUP_FAILED, "disk full");
        assert_eq!(
            backup["text"],
            "shop/db (production): the scheduled backup failed: disk full"
        );
        assert!(backup["deployment"].is_null());
        let failed = about("shop", "staging", "web", Some("abc123"), "failed", "exit 3");
        assert_eq!(
            failed["text"],
            "shop/web (staging): deployment abc123 failed: exit 3"
        );
        let silent = about("shop", "production", "web", Some("abc123"), "crashed", "");
        assert_eq!(silent["text"], "shop/web (production) crashed");

        // Cut between characters, however many bytes each takes.
        let long = format!("a{}", "é€".repeat(400));
        let cut = about("s", "e", "w", Some("d"), "failed", &long);
        let error = cut["error"].as_str().unwrap();
        assert_eq!(error.chars().count(), 500);
        assert!(long.starts_with(error));

        // Not a ping in Slack; the fields keep the error as it was.
        let ping = about("s", "e", "w", Some("d"), "failed", "a && b <!channel>");
        assert_eq!(
            ping["text"],
            "s/w (e): deployment d failed: a &amp;&amp; b &lt;!channel&gt;"
        );
        assert_eq!(ping["error"], "a && b <!channel>");

        let messy = about(
            "s",
            "e",
            "w",
            Some("d"),
            "failed",
            "one\r\ntwo\t\u{1b}[31m\0end",
        );
        assert_eq!(messy["error"], "one  two  [31m end");
        assert!(!messy["text"].as_str().unwrap().contains('\n'));
    }

    #[test]
    fn only_a_plain_web_address_is_accepted() {
        for good in [
            "http://127.0.0.1:9/hook",
            "https://hooks.example.com/T000/B000/xyz?k=v",
        ] {
            assert_eq!(check_url(good).unwrap().as_str(), good);
        }
        assert_eq!(
            host_of("https://hooks.example.com:8443/secret").as_deref(),
            Some("hooks.example.com")
        );
        let longest = format!("https://example.com/{}", "a".repeat(1980));
        assert_eq!(longest.len(), 2000);
        assert!(check_url(&longest).is_ok());
        let too_long = format!("{longest}a");
        for bad in [
            "",
            "hooks.example.com/s3cret",
            "ftp://example.com/s3cret",
            "file:///etc/passwd",
            "http://",
            "https://user@example.com/s3cret",
            "https://user:pw@example.com/s3cret",
            "https://:pw@example.com/s3cret",
            too_long.as_str(),
        ] {
            let why = check_url(bad).unwrap_err();
            assert!(!why.contains("s3cret") && !why.contains("example"), "{why}");
        }
    }

    #[tokio::test]
    async fn a_message_is_tried_three_times_and_then_given_up() {
        let client = client().unwrap();
        let body = test_message("shop");
        let one = Semaphore::new(1);

        let (url, got) = receiver(&[500, 500]).await;
        assert_eq!(deliver(&client, &url, &body, &SOON, &one).await, Ok(()));
        let third = {
            let got = got.lock().unwrap();
            assert_eq!(got.len(), 3);
            got[2].clone()
        };
        assert_eq!(third.1["user-agent"], "freeway");
        assert_eq!(third.1["content-type"], "application/json");
        assert_eq!(third.2, body);

        let (url, got) = receiver(&[500; 9]).await;
        assert_eq!(
            deliver(&client, &url, &body, &SOON, &one).await,
            Err("500".into())
        );
        assert_eq!(got.lock().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn a_message_waiting_for_its_next_try_holds_up_no_other() {
        const LONG: [Duration; 1] = [Duration::from_secs(60)];
        let (bad, got) = receiver(&[500]).await;
        let (good, _) = receiver(&[]).await;
        let one = Arc::new(Semaphore::new(1));
        let waiting = {
            let one = one.clone();
            tokio::spawn(async move {
                let client = client().unwrap();
                deliver(&client, &bad, &json!({}), &LONG, &one).await
            })
        };
        while got.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let client = client().unwrap();
        let body = json!({});
        let other = deliver(&client, &good, &body, &[], &one);
        let other = tokio::time::timeout(Duration::from_secs(10), other).await;
        assert_eq!(other.expect("it waited for the first"), Ok(()));
        waiting.abort();
    }

    #[tokio::test]
    async fn what_is_being_deleted_raises_no_alert() {
        let dir = tempfile::tempdir().unwrap();
        let st = crate::server::testing::state(dir.path());
        let proj = st.db.create_project("shop").unwrap();
        let env = st.db.environment(&proj.id, "production").unwrap().unwrap();
        let svc = crate::server::testing::service(&st, &proj.id, "web");
        let dep = st
            .db
            .create_deployment(&svc.id, &env.id, "upload", None)
            .unwrap();
        st.db
            .set_alert_url(&proj.id, "http://127.0.0.1:9/")
            .unwrap();
        let event = (dep.id, "failed".to_string());
        for id in [&svc.id, &env.id] {
            let leaving = st.leaving(id);
            assert!(prepare(&st, &event).is_none(), "{id}");
            drop(leaving);
            // Still there after all: heard of again.
            assert!(prepare(&st, &event).is_some(), "{id}");
        }
    }

    #[tokio::test]
    async fn a_redirect_is_not_followed() {
        let (url, got) = receiver(&[302]).await;
        let sent = send(&client().unwrap(), &url, &test_message("shop")).await;
        assert_eq!(sent, Err("302".into()));
        let paths: Vec<String> = got.lock().unwrap().iter().map(|g| g.0.clone()).collect();
        assert_eq!(paths, ["/hook"]);
    }

    #[tokio::test]
    async fn a_reason_never_names_the_address() {
        // A port that was free a moment ago: nothing listens there.
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let url = format!("http://127.0.0.1:{port}/s3cret");
        let why = send(&client().unwrap(), &url, &json!({}))
            .await
            .unwrap_err();
        assert!(!why.contains("s3cret"), "{why}");
    }

    #[tokio::test]
    async fn what_is_about_the_server_goes_to_each_address_once() {
        let dir = tempfile::tempdir().unwrap();
        let st = crate::server::testing::state(dir.path());
        assert!(tell_everyone(&st, "disk low", "x").is_empty());
        let (one, got_one) = receiver(&[]).await;
        let (two, got_two) = receiver(&[]).await;
        for (project, url) in [("a", &one), ("b", &one), ("c", &two)] {
            let project = st.db.create_project(project).unwrap();
            st.db.set_alert_url(&project.id, url).unwrap();
        }
        st.db.create_project("without").unwrap();
        for sent in tell_everyone(&st, "disk low", "the disk is nearly full") {
            sent.await.unwrap();
        }
        assert_eq!(got_two.lock().unwrap().len(), 1);
        let got = got_one.lock().unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(
            got[0].2["content"],
            "The freeway server: the disk is nearly full"
        );
        assert_eq!(got[0].2["status"], "disk low");
        assert!(got[0].2["project"].is_null());
    }

    #[tokio::test]
    async fn only_a_project_with_an_address_is_told_of_a_crash() {
        let dir = tempfile::tempdir().unwrap();
        let st = crate::server::testing::state(dir.path());
        let (url, got) = receiver(&[]).await;
        let deployment = |name: &str| {
            let proj = st.db.create_project(name).unwrap();
            let env = st.db.environment(&proj.id, "production").unwrap().unwrap();
            let svc = crate::server::testing::service(&st, &proj.id, "web");
            let dep = st
                .db
                .create_deployment(&svc.id, &env.id, "upload", Some("missing-build"))
                .unwrap();
            st.db.set_status(&dep.id, "active", None).unwrap();
            (proj.id, dep.id)
        };
        let (_, quiet) = deployment("quiet");
        let (shop, dep) = deployment("shop");
        st.db.set_alert_url(&shop, &url).unwrap();

        // The crash is found the way the server finds it: the app exited and
        // cannot be started again.
        let mut restarts = crate::server::deploy::Restarts::default();
        st.db.set_status(&quiet, "failed", None).unwrap();
        crate::server::deploy::app_exited(&st, &mut restarts, dep.clone());
        tokio::spawn(run_forever(st.clone()));

        let started = std::time::Instant::now();
        while got.lock().unwrap().is_empty() {
            assert!(started.elapsed() < Duration::from_secs(20), "no alert");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // Long enough for a second message to have arrived as well.
        tokio::time::sleep(Duration::from_millis(300)).await;
        let got = got.lock().unwrap();
        assert_eq!(got.len(), 1, "nothing for the project without an address");
        assert_eq!(got[0].2["project"], "shop");
        assert_eq!(got[0].2["deployment"], dep.as_str());
        assert_eq!(got[0].2["status"], "crashed");
        assert_eq!(
            got[0].2["text"],
            "shop/web (production) crashed: the app exited and could not be restarted"
        );
    }
}
