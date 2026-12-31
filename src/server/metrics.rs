//! Keeps a day of what each running service used, sampled once a minute,
//! and of what was asked of it.

use super::{
    db::{CPU_HIGH, ERRORS_HIGH, MEMORY_HIGH, SLOW},
    deploy, requests, AppState,
};
use crate::model::{percentile_us, AlertLimits, Deployment, Service, Usage, UsagePoint};
use std::{collections::HashMap, sync::Arc, time::Duration};

/// How long samples are kept.
pub const KEPT_SECS: i64 = 24 * 3600;
const EVERY: Duration = Duration::from_secs(60);
/// Use has to be over a limit for so many samples in a row to be worth an
/// alert; a short peak is not. Requests are looked at over as many minutes.
const HIGH_FOR: u32 = 5;
/// Fewer requests than this in that time say nothing about a service.
const ENOUGH_REQUESTS: u64 = 10;

/// For each service and kind of limit, how many looks in a row were over it.
#[derive(Default)]
pub struct Pressure(HashMap<(String, &'static str), u32>);

impl Pressure {
    /// Take in a value. True when it has been over the limit `needed` times
    /// in a row, which is told once: not again until the value has been
    /// clearly lower, by a ninth.
    fn note(&mut self, of: &str, kind: &'static str, value: f64, limit: u32, needed: u32) -> bool {
        let limit = f64::from(limit);
        let n = self.0.entry((of.to_string(), kind)).or_default();
        if limit > 0.0 && value >= limit {
            *n = n.saturating_add(1);
            return *n == needed;
        }
        if value < limit * 8.0 / 9.0 || *n < needed || limit == 0.0 {
            *n = 0;
        }
        false
    }

    fn keep(&mut self, live: impl Fn(&str) -> bool) {
        self.0.retain(|(of, _), _| live(of));
    }
}

/// The limits for a service, if its project has an address to tell.
fn limits_of(st: &AppState, service: &Service) -> Option<AlertLimits> {
    st.db.alert_url(&service.project_id).ok()??;
    st.db.alert_limits(&service.project_id).ok()
}

/// Tell about live services that use more than their project's limits.
fn watch_use(st: &AppState, dep: &Deployment, usage: &Usage, pressure: &mut Pressure) {
    let Ok(Some(service)) = st.db.service(&dep.service_id) else {
        return;
    };
    let Some(limits) = limits_of(st, &service) else {
        return;
    };
    // Without a limit of its own a service is measured against the whole
    // machine, which says nothing about the service.
    if service.memory_mb.is_some() {
        let share = usage.memory_bytes as f64 * 100.0 / usage.memory_limit_bytes.max(1) as f64;
        let most = limits.memory_percent;
        if pressure.note(&dep.id, MEMORY_HIGH, share, most, HIGH_FOR) {
            let how = format!(
                "{} of its {} MiB used, and at least {most}% for {HIGH_FOR} minutes. At the limit the app is killed",
                usage.memory_bytes >> 20,
                usage.memory_limit_bytes >> 20,
            );
            st.db.report_over(&dep.id, MEMORY_HIGH, how);
        }
    }
    let most = limits.cpu_percent;
    if pressure.note(&dep.id, CPU_HIGH, usage.cpu_percent, most, HIGH_FOR) {
        let how = format!(
            "{:.0}% of one core now, and at least {most}% for {HIGH_FOR} minutes",
            usage.cpu_percent
        );
        st.db.report_over(&dep.id, CPU_HIGH, how);
    }
}

/// Tell about live services that fail or answer slowly more than their
/// project's limits allow, over the last minutes. These are followed by
/// service, not by deployment: the minutes before a deploy are in it too.
pub fn watch_requests(st: &AppState, now: i64, pressure: &mut Pressure) {
    let live = st
        .db
        .deployments_with_status(&["active"])
        .unwrap_or_default();
    let of = |dep: &Deployment| format!("{} {}", dep.service_id, dep.environment_id);
    pressure.keep(|key| live.iter().any(|dep| of(dep) == key));
    for dep in &live {
        let Ok(Some(service)) = st.db.service(&dep.service_id) else {
            continue;
        };
        let Some(limits) = limits_of(st, &service) else {
            continue;
        };
        // Half a minute less, or a sixth minute could just be in it.
        let since = now - i64::from(HIGH_FOR) * 60 + 30;
        let past = st
            .db
            .requests_since(&dep.service_id, &dep.environment_id, since)
            .unwrap_or_default();
        let requests: u64 = past.iter().map(|p| p.requests).sum();
        if requests < ENOUGH_REQUESTS {
            continue;
        }
        let failed: u64 = past.iter().map(|p| p.server_errors).sum();
        let share = failed as f64 * 100.0 / requests as f64;
        let most = limits.error_percent;
        if pressure.note(&of(dep), ERRORS_HIGH, share, most, 1) {
            let how = format!(
                "{failed} of {requests} requests in the last {HIGH_FOR} minutes failed (5xx); the limit is {most}%"
            );
            st.db.report_over(&dep.id, ERRORS_HIGH, how);
        }
        let most = limits.slow_ms;
        let within = percentile_us(&past, 95).unwrap_or_default() as f64 / 1000.0;
        if pressure.note(&of(dep), SLOW, within, most, 1) {
            let how = format!(
                "95% of {requests} answers in the last {HIGH_FOR} minutes took up to {within:.0} ms; the limit is {most} ms"
            );
            st.db.report_over(&dep.id, SLOW, how);
        }
    }
}

/// Record what every live service is using at `now`, and forget samples
/// older than a day. Returns how many services were recorded.
pub async fn sample(st: &AppState, now: i64, pressure: &mut Pressure) -> usize {
    let mut recorded = 0;
    let live = st
        .db
        .deployments_with_status(&["active"])
        .unwrap_or_default();
    pressure.keep(|id| live.iter().any(|dep| dep.id == id));
    for dep in live {
        let Some(usage) = deploy::usage_of(st, &dep.id).await else {
            continue;
        };
        let point = UsagePoint {
            at: now,
            cpu_percent: usage.cpu_percent,
            memory_bytes: usage.memory_bytes,
            memory_limit_bytes: usage.memory_limit_bytes,
            network_in_bytes: Some(usage.network_in_bytes),
            network_out_bytes: Some(usage.network_out_bytes),
            disk_read_bytes: Some(usage.disk_read_bytes),
            disk_write_bytes: Some(usage.disk_write_bytes),
        };
        if st
            .db
            .add_usage(&dep.service_id, &dep.environment_id, &point)
            .is_ok()
        {
            recorded += 1;
        }
        watch_use(st, &dep, &usage, pressure);
    }
    let _ = st.db.prune_usage(now - KEPT_SECS);
    recorded
}

pub async fn run_forever(st: Arc<AppState>) {
    let (mut in_use, mut in_requests) = (Pressure::default(), Pressure::default());
    loop {
        tokio::time::sleep(EVERY).await;
        let now = crate::server::db::now();
        // The proxy counts requests on either runtime.
        requests::store(&st, now);
        watch_requests(&st, now, &mut in_requests);
        // Only containers report what they use.
        if st.runtime.is_docker() {
            sample(&st, now, &mut in_use).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_value_over_its_limit_is_told_once_when_it_lasts() {
        let mut p = Pressure::default();
        let mut told = |shares: &[f64]| -> Vec<bool> {
            shares.iter().map(|s| p.note("d", "x", *s, 90, 5)).collect()
        };
        // A peak that passes starts the count again.
        assert_eq!(told(&[95.0, 95.0, 95.0, 95.0, 85.0]), [false; 5]);
        assert_eq!(told(&[90.0, 91.0, 99.0, 95.0]), [false; 4]);
        assert_eq!(told(&[90.0]), [true]);
        // Hovering around the mark is not told again and again...
        assert_eq!(
            told(&[95.0, 81.0, 95.0, 95.0, 95.0, 95.0, 95.0]),
            [false; 7]
        );
        // ...but a new rise after a real drop is.
        assert_eq!(
            told(&[79.0, 95.0, 95.0, 95.0, 95.0, 95.0]),
            [false, false, false, false, false, true]
        );
        assert!(
            p.note("other", "x", 95.0, 90, 1),
            "each is counted by itself"
        );
        assert!(p.note("d", "y", 95.0, 90, 1), "and so is each kind");
        assert!(!p.note("d", "y", 95.0, 0, 1), "0 is never");
        assert!(p.note("d", "y", 95.0, 90, 1), "and forgets");
        p.keep(|of| of == "other");
        assert_eq!(p.0.len(), 1);
    }

    /// A live service in a project with an alerts address.
    fn watched(st: &AppState) -> (Service, Deployment) {
        let proj = st.db.create_project("shop").unwrap();
        let env = st.db.environment(&proj.id, "production").unwrap().unwrap();
        let mut svc = crate::server::testing::service(st, &proj.id, "web");
        svc.memory_mb = Some(100);
        st.db.update_service(&svc).unwrap();
        let dep = st
            .db
            .create_deployment(&svc.id, &env.id, "upload", None)
            .unwrap();
        st.db.set_status(&dep.id, "active", None).unwrap();
        st.db
            .set_alert_url(&proj.id, "http://127.0.0.1:9/")
            .unwrap();
        (svc, dep)
    }

    #[test]
    fn use_over_the_limits_is_told_with_how_much() {
        let dir = tempfile::tempdir().unwrap();
        let st = crate::server::testing::state(dir.path());
        let (mut svc, dep) = watched(&st);
        let mut events = st.db.status_events().unwrap();
        let mut told = |usage: &Usage| {
            let mut p = Pressure::default();
            for _ in 0..HIGH_FOR + 2 {
                watch_use(&st, &dep, usage, &mut p);
            }
            std::iter::from_fn(|| events.try_recv().ok()).collect::<Vec<_>>()
        };
        let busy = Usage {
            cpu_percent: 151.0,
            memory_bytes: 95 << 20,
            memory_limit_bytes: 100 << 20,
            ..Default::default()
        };
        let got = told(&busy);
        assert_eq!(got.len(), 1, "the processor is not watched unless asked");
        assert_eq!((&got[0].0, got[0].1.as_str()), (&dep.id, MEMORY_HIGH));
        let how = got[0].2.as_ref().unwrap();
        assert!(
            how.starts_with("95 of its 100 MiB used, and at least 90%"),
            "{how}"
        );

        let limits = AlertLimits {
            memory_percent: 96,
            cpu_percent: 150,
            ..Default::default()
        };
        st.db.set_alert_limits(&svc.project_id, &limits).unwrap();
        let got = told(&busy);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].1, CPU_HIGH);
        let how = got[0].2.as_ref().unwrap();
        assert!(
            how.starts_with("151% of one core now, and at least 150%"),
            "{how}"
        );

        // A service that may use all the memory there is.
        svc.memory_mb = None;
        st.db.update_service(&svc).unwrap();
        st.db
            .set_alert_limits(&svc.project_id, &AlertLimits::default())
            .unwrap();
        assert!(told(&busy).is_empty());
    }

    #[test]
    fn failing_and_slow_requests_are_told_over_five_minutes() {
        let dir = tempfile::tempdir().unwrap();
        let st = crate::server::testing::state(dir.path());
        let (svc, dep) = watched(&st);
        let mut events = st.db.status_events().unwrap();
        let mut p = Pressure::default();
        let now = 1_800_000_000;
        let add = |at: i64, requests: u64, failed: u64, ms: u64| {
            let point = crate::model::RequestPoint {
                at,
                requests,
                server_errors: failed,
                slowest_us: ms * 1000,
                times: vec![(crate::model::time_bucket(ms * 1000) as u16, requests)],
                ..Default::default()
            };
            st.db
                .add_requests(&dep.service_id, &dep.environment_id, &point)
                .unwrap();
        };
        let mut look = |now: i64| {
            watch_requests(&st, now, &mut p);
            std::iter::from_fn(|| events.try_recv().ok())
                .map(|e| (e.1, e.2.unwrap()))
                .collect::<Vec<_>>()
        };
        add(now - 300, 1000, 1000, 9000);
        add(now - 60, 8, 8, 900);
        assert!(look(now).is_empty(), "nothing is set");
        let limits = AlertLimits {
            error_percent: 25,
            slow_ms: 500,
            ..Default::default()
        };
        st.db.set_alert_limits(&svc.project_id, &limits).unwrap();
        assert!(look(now).is_empty(), "too few, and the many are too old");
        add(now, 24, 0, 900);
        let got = look(now);
        assert_eq!(got.len(), 2, "{got:?}");
        assert_eq!(
            got[0],
            (
                ERRORS_HIGH.to_string(),
                "8 of 32 requests in the last 5 minutes failed (5xx); the limit is 25%".into()
            )
        );
        assert_eq!(
            got[1],
            (
                SLOW.to_string(),
                "95% of 32 answers in the last 5 minutes took up to 900 ms; the limit is 500 ms"
                    .into()
            )
        );
        assert!(look(now + 60).is_empty(), "told once");
        // Better for a while, then bad again.
        add(now + 600, 100, 0, 5);
        assert!(look(now + 600).is_empty());
        add(now + 1200, 100, 50, 5);
        assert_eq!(look(now + 1200).len(), 1);

        // Nobody to tell.
        st.db.remove_alert_url(&svc.project_id).unwrap();
        assert!(limits_of(&st, &svc).is_none());
        // Not live any more: forgotten.
        st.db.set_status(&dep.id, "removed", None).unwrap();
        watch_requests(&st, now, &mut p);
        assert!(p.0.is_empty());
    }

    #[tokio::test]
    async fn a_service_without_usage_is_skipped_and_old_samples_go() {
        let dir = tempfile::tempdir().unwrap();
        let st = crate::server::testing::state(dir.path());
        let proj = st.db.create_project("shop").unwrap();
        let env = st.db.environment(&proj.id, "production").unwrap().unwrap();
        let svc = crate::model::Service {
            id: crate::server::db::new_id(),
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
        let dep = st
            .db
            .create_deployment(&svc.id, &env.id, "upload", None)
            .unwrap();
        st.db.set_status(&dep.id, "active", None).unwrap();
        let now = 1_800_000_000;
        let point = |at| UsagePoint {
            at,
            cpu_percent: 12.5,
            memory_bytes: 3 << 30,
            memory_limit_bytes: 8 << 30,
            network_in_bytes: Some(1_000),
            network_out_bytes: Some(2_000),
            disk_read_bytes: Some(3_000),
            disk_write_bytes: Some(4_000),
        };
        st.db
            .add_usage(&svc.id, &env.id, &point(now - KEPT_SECS - 1))
            .unwrap();
        st.db
            .add_usage(&svc.id, &env.id, &point(now - 120))
            .unwrap();
        st.db.add_usage(&svc.id, &env.id, &point(now - 60)).unwrap();

        // The test server runs plain processes, which report no usage.
        assert_eq!(sample(&st, now, &mut Pressure::default()).await, 0);
        let kept = st.db.usage_since(&svc.id, &env.id, 0).unwrap();
        assert_eq!(
            kept,
            [point(now - 120), point(now - 60)],
            "the day-old one is gone"
        );
        assert_eq!(
            st.db.usage_since(&svc.id, &env.id, now - 60).unwrap().len(),
            1
        );
        assert!(st.db.usage_since("other", &env.id, 0).unwrap().is_empty());

        // Samples go with their service.
        st.db.delete_service(&svc.id).unwrap();
        assert_eq!(st.db.prune_usage(i64::MAX).unwrap(), 0);
        // Goes on where there is nothing to sample: requests are still stored.
        let wait = Duration::from_millis(50);
        let ran = tokio::time::timeout(wait, run_forever(st.clone())).await;
        assert!(ran.is_err(), "it stopped");
    }
}
