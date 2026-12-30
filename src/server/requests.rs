//! Counts what the proxy answered for each service: how many requests, how
//! many failed and how long the answers took. The counts are kept in memory
//! and written down once a minute, so a request costs no database work.

use super::{metrics::KEPT_SECS, AppState};
use crate::model::{time_bucket, RequestPoint, TIME_BUCKETS};
use axum::http::StatusCode;
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicU64, Ordering::Relaxed},
        Arc,
    },
    time::Duration,
};

/// What has been answered for one service in one environment since the
/// counts were last stored.
pub struct Tally {
    pub service_id: String,
    pub environment_id: String,
    requests: AtomicU64,
    client_errors: AtomicU64,
    server_errors: AtomicU64,
    total_us: AtomicU64,
    slowest_us: AtomicU64,
    times: [AtomicU64; TIME_BUCKETS],
}

impl Tally {
    fn new(service_id: String, environment_id: String) -> Self {
        Tally {
            service_id,
            environment_id,
            requests: AtomicU64::new(0),
            client_errors: AtomicU64::new(0),
            server_errors: AtomicU64::new(0),
            total_us: AtomicU64::new(0),
            slowest_us: AtomicU64::new(0),
            times: [const { AtomicU64::new(0) }; TIME_BUCKETS],
        }
    }

    pub fn note(&self, status: StatusCode, took: Duration) {
        let us = u64::try_from(took.as_micros()).unwrap_or(u64::MAX);
        self.requests.fetch_add(1, Relaxed);
        if status.is_client_error() {
            self.client_errors.fetch_add(1, Relaxed);
        }
        if status.is_server_error() {
            self.server_errors.fetch_add(1, Relaxed);
        }
        self.total_us.fetch_add(us, Relaxed);
        self.slowest_us.fetch_max(us, Relaxed);
        self.times[time_bucket(us)].fetch_add(1, Relaxed);
    }

    /// The counts so far, as of `at`; nothing when there were no requests.
    pub fn peek(&self, at: i64) -> Option<RequestPoint> {
        self.read(at, |n| n.load(Relaxed))
    }

    /// The counts so far, which start again from zero.
    pub fn take(&self, at: i64) -> Option<RequestPoint> {
        self.read(at, |n| n.swap(0, Relaxed))
    }

    fn read(&self, at: i64, get: impl Fn(&AtomicU64) -> u64) -> Option<RequestPoint> {
        let requests = get(&self.requests);
        if requests == 0 {
            return None;
        }
        let times = self.times.iter().map(&get).enumerate();
        Some(RequestPoint {
            at,
            requests,
            client_errors: get(&self.client_errors),
            server_errors: get(&self.server_errors),
            total_us: get(&self.total_us),
            slowest_us: get(&self.slowest_us),
            times: times
                .filter(|(_, n)| *n > 0)
                .map(|(bucket, n)| (bucket as u16, n))
                .collect(),
        })
    }
}

/// Every service's tally, found by the address a request came to or by the
/// service itself. A service keeps the same one across deployments, so
/// nothing is lost or credited to another when a deployment is replaced.
#[derive(Default)]
pub struct Tallies {
    by_host: HashMap<String, Arc<Tally>>,
    by_service: HashMap<(String, String), Arc<Tally>>,
}

impl Tallies {
    pub fn of_host(&self, host: &str) -> Option<Arc<Tally>> {
        self.by_host.get(host).cloned()
    }

    pub fn of_service(&self, service_id: &str, env_id: &str) -> Option<Arc<Tally>> {
        self.by_service
            .get(&(service_id.to_string(), env_id.to_string()))
            .cloned()
    }

    /// Take over the addresses there are now, each with the service and
    /// environment it belongs to.
    pub fn refresh(&mut self, hosts: HashMap<String, (String, String)>) {
        self.by_host = hosts
            .into_iter()
            .map(|(host, key)| {
                let tally = self.by_service.entry(key).or_insert_with_key(|(svc, env)| {
                    Arc::new(Tally::new(svc.clone(), env.clone()))
                });
                (host, tally.clone())
            })
            .collect();
        self.drop_finished();
    }

    /// Let go of the tallies with no address, no request still being answered
    /// and nothing left to store. An address or a request holds its own
    /// reference, which is what the count of them shows.
    fn drop_finished(&mut self) {
        self.by_service
            .retain(|_, t| Arc::strong_count(t) > 1 || t.peek(0).is_some());
    }

    /// Every count there is, starting each again from zero.
    fn take(&mut self, at: i64) -> Vec<(Arc<Tally>, RequestPoint)> {
        let taken = self
            .by_service
            .values()
            .filter_map(|t| Some((t.clone(), t.take(at)?)))
            .collect();
        taken
    }
}

/// Write down what was counted up to `now`, and forget counts older than a
/// day. Returns how many services had requests.
pub fn store(st: &AppState, now: i64) -> usize {
    // Requests are noted under the read lock, so none is half counted here.
    let taken = st.tallies.write().unwrap().take(now);
    let mut stored = 0;
    for (tally, point) in &taken {
        // Refused when the service has been deleted meanwhile.
        if st
            .db
            .add_requests(&tally.service_id, &tally.environment_id, point)
            .is_ok()
        {
            stored += 1;
        }
    }
    drop(taken);
    st.tallies.write().unwrap().drop_finished();
    let _ = st.db.prune_requests(now - KEPT_SECS);
    stored
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::testing;

    #[test]
    fn a_tally_counts_errors_and_time_and_starts_again_when_taken() {
        let tally = Tally::new("s".into(), "e".into());
        assert_eq!(tally.peek(5), None);
        for (status, ms) in [(200, 3), (101, 1), (302, 1), (418, 9), (502, 4)] {
            tally.note(
                StatusCode::from_u16(status).unwrap(),
                Duration::from_millis(ms),
            );
        }
        let all = RequestPoint {
            at: 5,
            requests: 5,
            client_errors: 1,
            server_errors: 1,
            total_us: 18_000,
            slowest_us: 9_000,
            times: [(1_000, 2), (3_000, 1), (4_000, 1), (9_000, 1)]
                .map(|(us, n)| (time_bucket(us) as u16, n))
                .to_vec(),
        };
        assert_eq!(tally.peek(5), Some(all.clone()));
        assert_eq!(tally.take(5), Some(all), "looking did not reset it");
        assert_eq!(tally.peek(5), None);
        assert_eq!(tally.take(5), None);
        tally.note(StatusCode::OK, Duration::from_millis(2));
        let next = tally.peek(6).unwrap();
        assert_eq!(next.slowest_us, 2_000, "the slowest starts again too");
        assert_eq!(next.times, [(time_bucket(2_000) as u16, 1)]);
    }

    /// A live deployment of a new service `web` in project `shop`.
    fn live(st: &AppState, port: u16) -> (crate::model::Service, crate::model::Deployment) {
        let proj = st.db.create_project("shop").unwrap();
        let env = st.db.environment(&proj.id, "production").unwrap().unwrap();
        let svc = testing::service(st, &proj.id, "web");
        let dep = st
            .db
            .create_deployment(&svc.id, &env.id, "upload", None)
            .unwrap();
        st.db.set_port(&dep.id, port).unwrap();
        st.go_live(&dep.id, &[]).unwrap();
        (svc, dep)
    }

    fn note(st: &AppState, host: &str) {
        let tally = st.tallies.read().unwrap().of_host(host).unwrap();
        tally.note(StatusCode::OK, Duration::from_millis(1));
    }

    #[test]
    fn a_service_keeps_its_tally_across_rebuilds_and_new_deployments() {
        let dir = tempfile::tempdir().unwrap();
        let st = testing::state(dir.path());
        let (svc, old) = live(&st, 1111);
        let env = old.environment_id.clone();
        st.db.add_domain(&svc.id, &env, "www.example.com").unwrap();
        st.rebuild_routes();
        note(&st, "web.shop.localhost");
        st.rebuild_routes();
        note(&st, "www.example.com");

        let new = st
            .db
            .create_deployment(&svc.id, &env, "upload", None)
            .unwrap();
        st.db.set_port(&new.id, 2222).unwrap();
        st.go_live(&new.id, std::slice::from_ref(&old)).unwrap();
        note(&st, "web.shop.localhost");
        let so_far = || {
            st.tallies
                .read()
                .unwrap()
                .of_service(&svc.id, &env)
                .and_then(|t| t.peek(0))
                .map(|p| p.requests)
        };
        assert_eq!(so_far(), Some(3));

        // Stopped: the address goes, the counts stay until they are stored.
        st.db.set_status(&new.id, "removed", None).unwrap();
        st.rebuild_routes();
        assert!(st
            .tallies
            .read()
            .unwrap()
            .of_host("web.shop.localhost")
            .is_none());
        assert_eq!(so_far(), Some(3));
        assert_eq!(store(&st, 100), 1);
        assert!(st
            .tallies
            .read()
            .unwrap()
            .of_service(&svc.id, &env)
            .is_none());
    }

    #[test]
    fn an_address_that_is_asleep_is_counted_too() {
        let dir = tempfile::tempdir().unwrap();
        let st = testing::state(dir.path());
        let (_, dep) = live(&st, 1111);
        st.db.set_status(&dep.id, "asleep", None).unwrap();
        st.rebuild_routes();
        assert!(st.routes.read().unwrap().is_empty());
        note(&st, "web.shop.localhost");
    }

    #[test]
    fn counts_are_stored_once_and_go_after_a_day_or_with_their_service() {
        let dir = tempfile::tempdir().unwrap();
        let st = testing::state(dir.path());
        let (svc, dep) = live(&st, 1111);
        let env = dep.environment_id.clone();
        let stored = || st.db.requests_since(&svc.id, &env, 0).unwrap();
        let now = 1_800_000_000;
        assert_eq!(store(&st, now), 0);
        assert!(stored().is_empty(), "a quiet minute writes no row");

        note(&st, "web.shop.localhost");
        note(&st, "web.shop.localhost");
        assert_eq!(store(&st, now), 1);
        assert_eq!(store(&st, now + 60), 0, "nothing the second time");
        let rows = stored();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            (rows[0].at, rows[0].requests, rows[0].total_us),
            (now, 2, 2000)
        );
        assert_eq!(rows[0].times, [(time_bucket(1_000) as u16, 2)]);
        assert!(st.db.requests_since("other", &env, 0).unwrap().is_empty());
        assert!(st
            .db
            .requests_since(&svc.id, &env, now + 1)
            .unwrap()
            .is_empty());

        store(&st, now + KEPT_SECS);
        assert_eq!(stored().len(), 1, "a day old to the second is still kept");
        store(&st, now + KEPT_SECS + 1);
        assert!(stored().is_empty());

        // Forgotten in one environment, as when a preview is removed.
        note(&st, "web.shop.localhost");
        store(&st, now);
        st.db.forget_service_in(&svc.id, &env).unwrap();
        assert!(stored().is_empty());

        // Deleted before its counts were stored: dropped without a fuss.
        note(&st, "web.shop.localhost");
        st.db.delete_service(&svc.id).unwrap();
        assert_eq!(store(&st, now), 0);
        st.rebuild_routes();
        assert!(st.tallies.read().unwrap().by_service.is_empty());
    }
}
