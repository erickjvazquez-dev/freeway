//! Runs commands in services on their schedules.

use super::{deploy, AppState};
use crate::{model::Cron, schedule::Schedule};
use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
    time::Duration,
};

/// How much of a run's output is kept.
const KEPT_OUTPUT: usize = 16 * 1024;

/// The schedules whose commands are running now, so one that takes longer
/// than its interval is not started on top of itself.
pub type Running = Arc<Mutex<HashSet<String>>>;

/// True if the schedule should be started in the minute that holds `now`.
fn due(cron: &Cron, now: i64) -> bool {
    let already = cron.last_run.is_some_and(|at| at / 60 >= now / 60);
    !already && Schedule::parse(&cron.schedule).is_ok_and(|s| s.fires_at(now))
}

/// The end of some text, cut at a character.
fn tail(text: &str, max: usize) -> &str {
    let mut from = text.len().saturating_sub(max);
    while !text.is_char_boundary(from) {
        from += 1;
    }
    &text[from..]
}

/// Start every command that is due at `now`. Returns the tasks started, so
/// a caller that needs to can wait for them.
pub fn tick(st: &Arc<AppState>, now: i64, running: &Running) -> Vec<tokio::task::JoinHandle<()>> {
    let mut started = Vec::new();
    for cron in st.db.all_crons().unwrap_or_default() {
        if !due(&cron, now) || !running.lock().unwrap().insert(cron.id.clone()) {
            continue;
        }
        // Noted before it runs: a restart in the same minute does not run it twice.
        let _ = st.db.cron_started(&cron.id, now);
        let (st, running) = (st.clone(), running.clone());
        started.push(tokio::spawn(async move {
            let (ok, output) = run(&st, &cron).await;
            let _ = st
                .db
                .cron_finished(&cron.id, ok, tail(&output, KEPT_OUTPUT));
            running.lock().unwrap().remove(&cron.id);
        }));
    }
    started
}

async fn run(st: &Arc<AppState>, cron: &Cron) -> (bool, String) {
    let found = || -> Result<_, String> {
        let svc = st
            .db
            .service(&cron.service_id)
            .map_err(|e| e.to_string())?
            .ok_or("the service is gone")?;
        let env = st
            .db
            .environment_by_id(&cron.environment_id)
            .map_err(|e| e.to_string())?
            .ok_or("the environment is gone")?;
        Ok((svc, env))
    };
    let (svc, env) = match found() {
        Ok(found) => found,
        Err(why) => return (false, why),
    };
    match deploy::run_command(st, &svc, &env, &cron.command).await {
        Ok(done) => done,
        Err(why) => (false, format!("{why}\n")),
    }
}

/// Check the schedules twice a minute for as long as the server runs.
pub async fn run_forever(st: Arc<AppState>) {
    let running = Running::default();
    loop {
        tick(&st, crate::server::db::now(), &running);
        super::backup::start_due(&st, crate::server::db::now());
        tokio::time::sleep(Duration::from_secs(30)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cron(schedule: &str, last_run: Option<i64>) -> Cron {
        Cron {
            id: "c".into(),
            service_id: "s".into(),
            environment_id: "e".into(),
            schedule: schedule.into(),
            command: "true".into(),
            last_run,
            last_ok: None,
            last_output: None,
        }
    }

    #[test]
    fn a_schedule_is_due_once_in_its_minute() {
        // 2026-12-26 03:00:00 UTC.
        let three = 1_798_254_000;
        assert!(due(&cron("0 3 * * *", None), three));
        assert!(due(&cron("0 3 * * *", None), three + 59));
        assert!(!due(&cron("0 3 * * *", None), three + 60));
        assert!(
            !due(&cron("0 3 * * *", Some(three + 5)), three + 31),
            "already run this minute"
        );
        assert!(
            due(&cron("0 3 * * *", Some(three - 86_400)), three),
            "yesterday's run does not count"
        );
        assert!(!due(&cron("not a schedule", None), three));
    }

    #[test]
    fn only_the_end_of_long_output_is_kept() {
        assert_eq!(tail("hello", 10), "hello");
        assert_eq!(tail("hello", 3), "llo");
        assert_eq!(tail("héllo", 4), "llo", "never cut inside a character");
        assert_eq!(tail("", 4), "");
    }

    #[tokio::test]
    async fn due_commands_are_started_once_and_their_result_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let st = crate::server::testing::state(dir.path());
        let project = st.db.create_project("jobs").unwrap();
        let env = match st.db.environments(&project.id).unwrap().into_iter().next() {
            Some(env) => env,
            None => st.db.create_environment(&project.id, "production").unwrap(),
        };
        let svc = crate::model::Service {
            id: crate::server::db::new_id(),
            project_id: project.id.clone(),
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
        let every = st
            .db
            .add_cron(&svc.id, &env.id, "* * * * *", "echo hi")
            .unwrap();
        let never = st
            .db
            .add_cron(&svc.id, &env.id, "0 0 1 1 *", "echo no")
            .unwrap();
        let running = Running::default();
        let now = 1_798_254_000 + 600;

        // The service is not deployed: the run is recorded as a failure that says why.
        let started = tick(&st, now, &running);
        assert_eq!(started.len(), 1);
        for task in started {
            task.await.unwrap();
        }
        let seen = st.db.crons(&svc.id, &env.id).unwrap();
        assert_eq!(seen[0].id, every.id);
        assert_eq!(
            (seen[0].last_run, seen[0].last_ok),
            (Some(now), Some(false))
        );
        assert!(
            seen[0]
                .last_output
                .as_deref()
                .unwrap()
                .contains("not running"),
            "{seen:?}"
        );
        assert_eq!(
            (seen[1].id.as_str(), seen[1].last_run),
            (never.id.as_str(), None)
        );
        assert!(running.lock().unwrap().is_empty());

        // The same minute again: nothing. The next minute: once more.
        assert!(tick(&st, now + 20, &running).is_empty());
        assert_eq!(tick(&st, now + 60, &running).len(), 1);

        // One still running is not started on top of itself.
        running.lock().unwrap().insert(every.id.clone());
        assert!(tick(&st, now + 180, &running).is_empty());

        // Gone with its service.
        st.db.delete_cron(&never.id).unwrap();
        assert_eq!(st.db.all_crons().unwrap().len(), 1);
    }
}
