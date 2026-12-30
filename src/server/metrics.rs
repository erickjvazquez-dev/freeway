//! Keeps a day of what each running service used, sampled once a minute,
//! and of what was asked of it.

use super::{deploy, requests, AppState};
use crate::model::UsagePoint;
use std::{sync::Arc, time::Duration};

/// How long samples are kept.
pub const KEPT_SECS: i64 = 24 * 3600;
const EVERY: Duration = Duration::from_secs(60);

/// Record what every live service is using at `now`, and forget samples
/// older than a day. Returns how many services were recorded.
pub async fn sample(st: &AppState, now: i64) -> usize {
    let mut recorded = 0;
    for dep in st
        .db
        .deployments_with_status(&["active"])
        .unwrap_or_default()
    {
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
    }
    let _ = st.db.prune_usage(now - KEPT_SECS);
    recorded
}

pub async fn run_forever(st: Arc<AppState>) {
    loop {
        tokio::time::sleep(EVERY).await;
        let now = crate::server::db::now();
        // The proxy counts requests on either runtime.
        requests::store(&st, now);
        // Only containers report what they use.
        if st.runtime.is_docker() {
            sample(&st, now).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(sample(&st, now).await, 0);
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
