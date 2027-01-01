//! Sleep when idle: a service that asked for it is stopped after a while
//! without a request, and started again by the next one, which waits while
//! it starts. Its containers are kept, so waking is a start, not a deploy. A
//! plain process is started anew from the same build.

use super::{
    deploy,
    runtime::{logline, OutputFrom},
    AppState,
};
use crate::model::{Deployment, Service};
use futures_util::future::join_all;
use std::{
    collections::HashMap,
    future::Future,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use tokio::sync::Notify;

/// How often idle services are looked for.
const EVERY: Duration = Duration::from_secs(15);

#[derive(Clone, Copy)]
struct Seen {
    in_flight: usize,
    last: Instant,
}

/// When each deployment last had a request, by the port the proxy sends its
/// requests to.
#[derive(Default)]
pub struct Activity {
    seen: Mutex<HashMap<u16, Seen>>,
}

/// Held for as long as a request is being answered: a service is not idle
/// while one is.
pub struct Busy {
    activity: Arc<Activity>,
    port: u16,
}

impl Drop for Busy {
    fn drop(&mut self) {
        let mut seen = self.activity.seen.lock().unwrap();
        if let Some(s) = seen.get_mut(&self.port) {
            s.in_flight = s.in_flight.saturating_sub(1);
            s.last = Instant::now();
        }
    }
}

impl Activity {
    /// A request for the deployment on this port starts now.
    pub fn begin(self: &Arc<Self>, port: u16) -> Busy {
        let now = Instant::now();
        let mut seen = self.seen.lock().unwrap();
        let s = seen.entry(port).or_insert(Seen {
            in_flight: 0,
            last: now,
        });
        s.in_flight += 1;
        s.last = now;
        Busy {
            activity: self.clone(),
            port,
        }
    }

    /// How long the deployment on this port has been without a request, or
    /// `None` while one is being answered. A port not seen before counts
    /// from now: after a server restart every service gets its full time.
    pub fn idle_for(&self, port: u16, now: Instant) -> Option<Duration> {
        let mut seen = self.seen.lock().unwrap();
        let s = seen.entry(port).or_insert(Seen {
            in_flight: 0,
            last: now,
        });
        (s.in_flight == 0).then(|| now.saturating_duration_since(s.last))
    }

    /// Whether the deployment on this port is answering a request now.
    pub fn is_busy(&self, port: u16) -> bool {
        let seen = self.seen.lock().unwrap();
        seen.get(&port).is_some_and(|s| s.in_flight > 0)
    }

    /// Forget ports no deployment answers on any more.
    pub fn keep_only(&self, ports: &[u16]) {
        self.seen
            .lock()
            .unwrap()
            .retain(|port, s| s.in_flight > 0 || ports.contains(port));
    }
}

/// Whether a service is one that sleeps when idle.
pub fn may_sleep(svc: &Service) -> bool {
    svc.sleep_after.is_some_and(|minutes| minutes > 0) && svc.tcp_port.is_none()
}

/// Whether a service that has been idle this long should be asleep. A
/// service reached on a public port is never put to sleep: a connection
/// there is not a request the proxy sees, so nothing would wake it.
pub fn due(svc: &Service, idle: Option<Duration>) -> bool {
    match (svc.sleep_after, svc.tcp_port, idle) {
        (Some(minutes), None, Some(idle)) if minutes > 0 => {
            idle >= Duration::from_secs(u64::from(minutes) * 60)
        }
        _ => false,
    }
}

/// The copies of a deployment that take requests, each with the port it
/// listens on: all of them, except a first one that was taken out of service.
pub fn serving(st: &AppState, dep: &Deployment) -> Vec<(String, u16)> {
    let copies = st.db.copies(&dep.id).unwrap_or_default();
    serving_of(&dep.id, dep.host_port, &copies)
}

/// The first copy listens on the deployment's port. Once it is taken out of
/// service, one of the others answers there, and it is left off the list.
fn serving_of(dep_id: &str, host_port: Option<u16>, copies: &[(u32, u16)]) -> Vec<(String, u16)> {
    let first = host_port
        .filter(|port| !copies.iter().any(|(_, p)| p == port))
        .map(|port| (dep_id.to_string(), port));
    first
        .into_iter()
        .chain(
            copies
                .iter()
                .map(|&(n, port)| (deploy::copy_id(dep_id, n), port)),
        )
        .collect()
}

/// Put one deployment to sleep, unless a request came in the meantime.
/// Returns whether it is asleep now.
pub async fn put_to_sleep(
    st: &Arc<AppState>,
    dep: &Deployment,
    svc: &Service,
    now: Instant,
) -> bool {
    let Some(port) = dep.host_port else {
        return false;
    };
    let lock = st.deploy_lock(&dep.service_id, &dep.environment_id);
    let _held = lock.lock().await;
    // Looked at again now that nothing else is changing this service.
    let still_live = matches!(st.db.deployment(&dep.id), Ok(Some(d)) if d.status == "active");
    if !still_live || !due(svc, st.activity.idle_for(port, now)) {
        return false;
    }
    // Requests are turned away from the app first, and only then is it
    // stopped: one that arrives in between waits for this lock and wakes it.
    if st.db.set_status(&dep.id, "asleep", None).is_err() {
        return false;
    }
    let asked = Arc::new(Notify::new());
    st.dozing
        .lock()
        .unwrap()
        .insert(dep.id.clone(), asked.clone());
    st.rebuild_routes();
    if !due(svc, st.activity.idle_for(port, now)) {
        // A request slipped in before the routes changed. It is being
        // answered by the app, which stays up.
        let _ = st.db.set_status(&dep.id, "active", None);
        st.dozing.lock().unwrap().remove(&dep.id);
        st.rebuild_routes();
        return false;
    }
    logline(
        &st.log_path(&dep.id),
        &format!(
            "==> Asleep after {} min without a request. The next request wakes it.",
            svc.sleep_after.unwrap_or(0)
        ),
    );
    let copies = serving(st, dep);
    let stop = join_all(copies.iter().map(|(id, _)| st.runtime.pause(id)));
    let end = || join_all(copies.iter().map(|(id, _)| st.runtime.end_now(id)));
    // One with a volume may be writing, and gets all the time it may take.
    let patient = deploy::keeps_data(st, &svc.id);
    stopped_or_wanted(stop, &asked, !patient, end).await;
    st.dozing.lock().unwrap().remove(&dep.id);
    true
}

/// What an app has left to end by itself once a request waits for it. Many
/// never do: a program that is a container's first process does not get the
/// signal unless it asks for it, and Node does not.
const WANTED_GRACE: Duration = Duration::from_secs(1);

/// Wait until an app has stopped. When it is `asked` for meanwhile and may be
/// hurried, it is ended after a moment, so the request does not wait for all
/// of the time an app is given.
async fn stopped_or_wanted<T, E: Future>(
    stop: impl Future<Output = T>,
    asked: &Notify,
    hurry: bool,
    end: impl FnOnce() -> E,
) {
    tokio::pin!(stop);
    tokio::select! {
        _ = &mut stop => return,
        () = asked.notified(), if hurry => {}
    }
    if tokio::time::timeout(WANTED_GRACE, &mut stop).await.is_err() {
        end().await;
        stop.await;
    }
}

/// Start a sleeping deployment again and wait until every copy of it answers:
/// requests are shared between the copies as soon as it is marked active, so
/// one still starting would turn its share away. `Ok` once requests can be
/// sent to it (also when something else woke it first).
///
/// A task of its own: a request is dropped where it stands when whoever made
/// it hangs up, and the app would be left running but marked asleep.
pub async fn wake(st: &Arc<AppState>, dep_id: &str) -> Result<(), String> {
    let (st, dep_id) = (st.clone(), dep_id.to_string());
    tokio::spawn(async move { wake_now(&st, &dep_id).await })
        .await
        .unwrap_or_else(|e| Err(format!("waking it failed: {e}")))
}

async fn wake_now(st: &Arc<AppState>, dep_id: &str) -> Result<(), String> {
    let gone = || "the service is no longer deployed here".to_string();
    let dep = st.db.deployment(dep_id).ok().flatten().ok_or_else(gone)?;
    if let Some(asked) = st.dozing.lock().unwrap().get(dep_id) {
        asked.notify_one();
    }
    let lock = st.deploy_lock(&dep.service_id, &dep.environment_id);
    let _held = lock.lock().await;
    let dep = st.db.deployment(dep_id).ok().flatten().ok_or_else(gone)?;
    match dep.status.as_str() {
        "active" => return Ok(()),
        "asleep" => {}
        _ => return Err(gone()),
    }
    start_again(st, &dep, "==> Waking for a request").await
}

/// The path a deployment's health check asks for: the service's own setting,
/// or what the app's files say.
pub fn health_path(st: &AppState, svc: &Service, dep: &Deployment) -> Option<String> {
    svc.healthcheck_path.clone().or_else(|| {
        dep.artifact
            .as_deref()
            .and_then(|a| st.derived(a).healthcheck_path)
    })
}

/// How long a deployment has to pass its health check when it is started
/// again: what the app's files ask for, or the server's limit.
pub fn health_limit(st: &AppState, dep: &Deployment) -> Duration {
    let own = dep
        .artifact
        .as_deref()
        .and_then(|a| st.derived(a).healthcheck_timeout);
    Duration::from_secs(own.unwrap_or(st.cfg.health_timeout_secs))
}

/// Start a stopped deployment, saying why in its log, and mark it active once
/// it answers. The caller holds the service's lock.
pub async fn start_again(st: &Arc<AppState>, dep: &Deployment, why: &str) -> Result<(), String> {
    let gone = || "the service is no longer deployed here".to_string();
    let (Some(mut port), Ok(Some(svc))) = (dep.host_port, st.db.service(&dep.service_id)) else {
        return Err(gone());
    };
    let started = Instant::now();
    let log = st.log_path(&dep.id);
    let mut woken = Ok(());
    let mut copies = Vec::new();
    if st.runtime.is_docker() {
        logline(&log, why);
        copies = serving(st, dep);
        for (id, _) in &copies {
            if st.runtime.restart_existing(id).await {
                st.runtime.follow_container(id, &log, OutputFrom::LastStop);
            } else {
                woken = Err("its container could not be started again".to_string());
            }
        }
    } else {
        // A plain process leaves nothing to start again: a new one, which
        // listens on a new port.
        woken = deploy::relaunch(st, dep, why).await;
        if let Ok(Some(now)) = st.db.deployment(&dep.id) {
            port = now.host_port.unwrap_or(port);
            copies = serving(st, &now);
        }
    }
    if woken.is_ok() {
        let ready = &deploy::Ready::of(&svc, health_path(st, &svc, dep));
        let limit = health_limit(st, dep);
        if copies.is_empty() {
            copies.push((dep.id.clone(), port));
        }
        woken = futures_util::future::join_all(
            copies
                .iter()
                .map(|(id, port)| deploy::wait_healthy(st, id, *port, ready, limit)),
        )
        .await
        .into_iter()
        .collect();
    }
    if !matches!(st.db.deployment(&dep.id), Ok(Some(d)) if d.status == "asleep") {
        // Stopped or deleted while it was starting: that stands.
        deploy::discard_copies(st, &dep.id).await;
        return Err(gone());
    }
    match woken {
        Ok(()) => {
            // Counted as a request now, so it is not put straight back to sleep.
            drop(st.activity.begin(port));
            let _ = st.db.set_status(&dep.id, "active", None);
            st.rebuild_routes();
            logline(
                &log,
                &format!("==> Awake in {:.1} s", started.elapsed().as_secs_f64()),
            );
            Ok(())
        }
        Err(e) => {
            let _ = st
                .db
                .set_status(&dep.id, "crashed", Some(&format!("did not wake: {e}")));
            st.rebuild_routes();
            deploy::stop_copies(st, &dep.id).await;
            logline(&log, &format!("==> Did not wake: {e}"));
            Err(e)
        }
    }
}

/// One look at every live deployment at `now`: those idle for long enough
/// are put to sleep. Returns how many were.
pub async fn settle(st: &Arc<AppState>, now: Instant) -> usize {
    let live = st
        .db
        .deployments_with_status(&["active"])
        .unwrap_or_default();
    let ports: Vec<u16> = live.iter().filter_map(|d| d.host_port).collect();
    st.activity.keep_only(&ports);
    let mut slept = 0;
    for dep in live {
        let (Some(port), Ok(Some(svc))) = (dep.host_port, st.db.service(&dep.service_id)) else {
            continue;
        };
        if due(&svc, st.activity.idle_for(port, now)) && put_to_sleep(st, &dep, &svc, now).await {
            slept += 1;
        }
    }
    slept
}

pub async fn run_forever(st: Arc<AppState>) {
    loop {
        tokio::time::sleep(EVERY).await;
        settle(&st, Instant::now()).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn an_app_that_will_not_end_is_ended_when_a_request_waits() {
        // Ends 4 s after it was told to, or as soon as it is ended.
        let run = |asked_for: bool, hurry: bool| async move {
            let (asked, ended) = (Notify::new(), Notify::new());
            if asked_for {
                asked.notify_one();
            }
            let began = Instant::now();
            let stop = async {
                let _ = tokio::time::timeout(Duration::from_secs(4), ended.notified()).await;
            };
            stopped_or_wanted(stop, &asked, hurry, || async { ended.notify_one() }).await;
            began.elapsed().as_millis()
        };
        let (wanted, unwanted, with_data) =
            tokio::join!(run(true, true), run(false, true), run(true, false));
        assert!((900..3000).contains(&wanted), "{wanted} ms");
        assert!(unwanted >= 3900, "nobody waits: {unwanted} ms");
        assert!(with_data >= 3900, "it may be writing: {with_data} ms");
    }

    fn service(sleep_after: Option<u32>, tcp_port: Option<u16>) -> Service {
        Service {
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
            memory_mb: None,
            cpu_milli: None,
            replicas: None,
            tcp_port,
            sleep_after,
            deploy_on_push: None,
            root: None,
            dockerfile: None,
            worker: None,
            restart: None,
            created_at: 0,
        }
    }

    #[test]
    fn a_service_sleeps_only_after_its_time_without_a_request() {
        let mins = |m: u64| Some(Duration::from_secs(m * 60));
        let asks = service(Some(10), None);
        assert!(!due(&asks, mins(9)));
        assert!(!due(&asks, Some(Duration::from_secs(599))));
        assert!(due(&asks, mins(10)));
        assert!(due(&asks, mins(500)));
        // A request is being answered.
        assert!(!due(&asks, None));
        // It never asked, or asked for zero.
        assert!(!due(&service(None, None), mins(500)));
        assert!(!due(&service(Some(0), None), mins(500)));
        // Reached on a public port: nothing would wake it.
        assert!(!due(&service(Some(10), Some(5432)), mins(500)));
    }

    #[test]
    fn every_serving_copy_is_listed_with_its_own_port() {
        let at = |id: &str, port: u16| (id.to_string(), port);
        assert_eq!(serving_of("d", Some(4000), &[]), [at("d", 4000)]);
        let two = [(1, 4001), (2, 4002)];
        assert_eq!(
            serving_of("d", Some(4000), &two),
            [at("d", 4000), at("d-r1", 4001), at("d-r2", 4002)]
        );
        // The first is out of service: a copy answers on the deployment's port.
        assert_eq!(
            serving_of("d", Some(4001), &two),
            [at("d-r1", 4001), at("d-r2", 4002)]
        );
        assert_eq!(
            serving_of("d", None, &two),
            [at("d-r1", 4001), at("d-r2", 4002)]
        );
        assert!(serving_of("d", None, &[]).is_empty());
    }

    #[tokio::test]
    async fn an_idle_service_is_put_to_sleep_and_one_in_use_is_not() {
        use crate::server::testing;
        let dir = tempfile::tempdir().unwrap();
        let st = testing::state(dir.path());
        let proj = st.db.create_project("shop").unwrap();
        let env = st.db.environment(&proj.id, "production").unwrap().unwrap();
        let mut svc = testing::service(&st, &proj.id, "web");
        let dep = st
            .db
            .create_deployment(&svc.id, &env.id, "upload", None)
            .unwrap();
        st.db.set_port(&dep.id, 4321).unwrap();
        st.db.set_status(&dep.id, "active", None).unwrap();
        st.db
            .add_domain(&svc.id, &env.id, "www.example.com")
            .unwrap();
        st.rebuild_routes();
        let dep = st.db.deployment(&dep.id).unwrap().unwrap();
        let status = || st.db.deployment(&dep.id).unwrap().unwrap().status;
        // The clock an hour from now: whatever was last seen is long ago.
        let later = || Instant::now() + Duration::from_secs(3600);

        // It never asked to sleep.
        assert_eq!(settle(&st, later()).await, 0);
        assert_eq!(status(), "active");

        // It asked, and a request is being answered.
        svc.sleep_after = Some(10);
        st.db.update_service(&svc).unwrap();
        let busy = st.activity.begin(4321);
        assert_eq!(settle(&st, later()).await, 0);
        assert!(!put_to_sleep(&st, &dep, &svc, later()).await);
        assert_eq!(status(), "active");
        drop(busy);
        // The request has just ended: not idle for long enough.
        assert_eq!(settle(&st, Instant::now()).await, 0);

        // Idle for an hour: asleep, and its addresses are remembered.
        assert_eq!(settle(&st, later()).await, 1);
        assert_eq!(status(), "asleep");
        assert!(st.routes.read().unwrap().is_empty());
        let sleeping = st.sleeping.read().unwrap().clone();
        assert_eq!(sleeping.get("web.shop.localhost"), Some(&dep.id));
        assert_eq!(sleeping.get("www.example.com"), Some(&dep.id));
        let log = std::fs::read_to_string(st.log_path(&dep.id)).unwrap();
        assert!(log.contains("Asleep after 10 min"), "{log}");
        // Asleep already: nothing more to do, and it still counts as the
        // deployment in service for the next deploy to replace.
        assert_eq!(settle(&st, later()).await, 0);
        assert!(!put_to_sleep(&st, &dep, &svc, later()).await);
        let in_service = st.db.active_for_service(&svc.id, Some(&env.id)).unwrap();
        assert_eq!(in_service.len(), 1);

        // There is no build to start it from: the wake fails and says so, and
        // nothing is routed.
        let err = wake(&st, &dep.id).await.unwrap_err();
        assert!(err.contains("no artifact"), "{err}");
        assert_eq!(status(), "crashed");
        assert!(st.sleeping.read().unwrap().is_empty());
        let log = std::fs::read_to_string(st.log_path(&dep.id)).unwrap();
        assert!(log.contains("Did not wake"), "{log}");
        // Neither a crashed nor an unknown deployment can be woken; a live one needs no waking.
        assert!(wake(&st, &dep.id).await.is_err());
        assert!(wake(&st, "nosuch").await.is_err());
        st.db.set_status(&dep.id, "active", None).unwrap();
        assert!(wake(&st, &dep.id).await.is_ok());
    }

    #[test]
    fn a_request_in_progress_keeps_a_service_from_being_idle() {
        let activity = Arc::new(Activity::default());
        let t0 = Instant::now();
        // Never seen: counted from the first look.
        assert_eq!(activity.idle_for(7000, t0), Some(Duration::ZERO));
        let later = t0 + Duration::from_secs(120);
        assert_eq!(
            activity.idle_for(7000, later),
            Some(Duration::from_secs(120))
        );

        assert!(!activity.is_busy(7000));
        let one = activity.begin(7000);
        let two = activity.begin(7000);
        assert!(activity.is_busy(7000) && !activity.is_busy(7001));
        assert_eq!(activity.idle_for(7000, later), None);
        drop(one);
        assert_eq!(activity.idle_for(7000, later), None, "one is still open");
        drop(two);
        // Idle again, counted from when the last request ended.
        let idle = activity.idle_for(7000, Instant::now()).unwrap();
        assert!(idle < Duration::from_secs(5), "{idle:?}");
        let after = Instant::now() + Duration::from_secs(60);
        assert!(activity.idle_for(7000, after).unwrap() >= Duration::from_secs(59));
        // A time before the last request is not a negative wait.
        assert_eq!(activity.idle_for(7000, t0), Some(Duration::ZERO));

        // Another port is counted by itself.
        let other = activity.begin(7001);
        assert!(activity.idle_for(7000, Instant::now()).is_some());
        // Ports that are gone are forgotten, except one with a request open.
        activity.keep_only(&[]);
        assert_eq!(activity.seen.lock().unwrap().len(), 1);
        drop(other);
        activity.keep_only(&[]);
        assert!(activity.seen.lock().unwrap().is_empty());
        // Ending a request for a forgotten port does nothing.
        let late = activity.begin(7002);
        activity.seen.lock().unwrap().clear();
        drop(late);
        assert!(activity.seen.lock().unwrap().is_empty());
    }
}
