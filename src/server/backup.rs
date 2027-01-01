//! Backups of a service's volume: made with the app stopped, so what is on
//! disk is complete, and kept in the data folder as compressed archives.

use super::{copies, deploy, runtime, sleep, AppState};
use crate::{
    model::{Backup, Deployment, Environment, Service},
    schedule::Schedule,
};
use std::{collections::HashSet, path::PathBuf, sync::Arc};
use tokio::sync::Semaphore;

/// The most backups made by hand that are kept for a service in one
/// environment. The next one is refused: none is deleted unasked.
pub const MAX_KEPT: usize = 20;
/// How many of the ones made before a restore are kept.
const MAX_BEFORE_RESTORE: usize = 3;

/// The most scheduled backups that can be kept.
pub const MAX_SCHEDULED: u32 = 60;
/// How many that failed are still listed.
const MAX_FAILED: usize = 3;
/// How many are made at the same time, as many schedules say 3 at night.
static AT_ONCE: Semaphore = Semaphore::const_new(2);

const BY_HAND: &str = "by hand";
const UPLOADED: &str = "uploaded";
const ON_SCHEDULE: &str = "on schedule";
const BEFORE_RESTORE: &str = "before restoring";

fn es(e: impl std::fmt::Display) -> String {
    e.to_string()
}

/// The folder with a service's backups, for all its environments.
pub fn folder(st: &AppState, service_id: &str) -> PathBuf {
    st.cfg.data_dir.join("backups").join(service_id)
}

pub fn file(st: &AppState, backup: &Backup) -> PathBuf {
    folder(st, &backup.service_id).join(format!("{}.tar.gz", backup.id))
}

/// Why a service cannot have a backup made or restored now, if so.
fn refusal(svc: &Service, kept: &[Backup]) -> Option<&'static str> {
    if svc.volume_path.is_none() {
        Some("this service has no volume, so there is nothing to back up")
    } else if kept.iter().any(Backup::is_busy) {
        Some("a backup or a restore of this service is still going on")
    } else {
        None
    }
}

/// Whether a service's backups can be put on a schedule.
pub fn check_schedule(svc: &Service) -> Result<(), String> {
    refusal(svc, &[]).map_or(Ok(()), |why| Err(why.into()))
}

/// Start every scheduled backup that is due at `now`, also one whose time
/// passed while the server was off.
pub fn start_due(st: &Arc<AppState>, now: i64) {
    for s in st.db.backup_schedules(None).unwrap_or_default() {
        let due = Schedule::parse(&s.schedule).is_ok_and(|t| t.fired_since(s.last_run, now));
        let (true, Ok(Some(svc)), Ok(Some(env))) = (
            due,
            st.db.service(&s.service_id),
            st.db.environment_by_id(&s.environment_id),
        ) else {
            continue;
        };
        // One that is going on is waited for; anything else is a failure.
        let kept = st.db.backups(&svc.id, &env.id).unwrap_or_default();
        if kept.iter().any(Backup::is_busy) || st.db.backup_schedule_ran(&s, now).is_err() {
            continue;
        }
        if let Err(why) = begin(st, &svc, &env, ON_SCHEDULE) {
            if let Ok(b) = st.db.add_backup(&svc.id, &env.id, ON_SCHEDULE, "running") {
                finish(st, &b, "failed", Some(&why));
                forget_old(st, &svc, &env);
            }
        }
    }
}

fn room_for_one(kept: &[Backup]) -> Result<(), String> {
    let asked_for = kept
        .iter()
        .filter(|b| matches!(b.kind.as_str(), BY_HAND | UPLOADED) && b.state != "failed")
        .count();
    if asked_for < MAX_KEPT {
        return Ok(());
    }
    Err(format!(
        "this service has {MAX_KEPT} backups made by hand or uploaded, which is the most that are kept: remove one first"
    ))
}

/// Whether a backup can be uploaded for a service, asked before its data is
/// sent.
pub fn check_upload(st: &AppState, svc: &Service, env: &Environment) -> Result<(), String> {
    check_schedule(svc)?;
    room_for_one(&st.db.backups(&svc.id, &env.id).map_err(es)?)
}

/// Take a file that was uploaded in as a backup. Nothing is restored yet.
pub fn take_in(
    st: &AppState,
    svc: &Service,
    env: &Environment,
    part: &std::path::Path,
) -> Result<Backup, String> {
    let size = std::fs::metadata(part).map_err(es)?.len();
    std::fs::create_dir_all(folder(st, &svc.id)).map_err(es)?;
    let backup = st
        .db
        .add_backup(&svc.id, &env.id, UPLOADED, "running")
        .map_err(es)?;
    if let Err(e) = std::fs::rename(part, file(st, &backup)) {
        forget(st, &backup);
        return Err(es(e));
    }
    st.db.set_backup_size(&backup.id, size).map_err(es)?;
    finish(st, &backup, "ready", None);
    let kept = st.db.backup(&backup.id).map_err(es)?;
    kept.ok_or_else(|| "the service was deleted".into())
}

/// Start a backup that someone asked for.
pub fn begin_by_hand(
    st: &Arc<AppState>,
    svc: &Service,
    env: &Environment,
) -> Result<Backup, String> {
    begin(st, svc, env, BY_HAND)
}

/// Start a backup. It goes on by itself; its state says how it went.
fn begin(
    st: &Arc<AppState>,
    svc: &Service,
    env: &Environment,
    kind: &str,
) -> Result<Backup, String> {
    let kept = st.db.backups(&svc.id, &env.id).map_err(es)?;
    if let Some(why) = refusal(svc, &kept) {
        return Err(why.into());
    }
    if kind == BY_HAND {
        room_for_one(&kept)?;
    }
    let backup = st
        .db
        .add_backup(&svc.id, &env.id, kind, "running")
        .map_err(es)?;
    let (st, svc, env, made) = (st.clone(), svc.clone(), env.clone(), backup.clone());
    tokio::spawn(async move {
        let _turn = AT_ONCE.acquire().await;
        let lock = st.deploy_lock(&svc.id, &env.id);
        let _held = lock.lock().await;
        let why = "==> Stopping for a backup of the volume. Requests wait.";
        let result = match stop_running(&st, &svc, &env, why).await {
            Ok(running) => {
                let saved = save(&st, &svc, &env, &made).await;
                let up = start_stopped(&st, &running, "==> Starting again after the backup").await;
                // A backup that was made is good even if the app is not.
                saved.map(|()| up.err())
            }
            Err(e) => Err(e),
        };
        match result {
            Ok(trouble) => finish(&st, &made, "ready", trouble.as_deref()),
            Err(e) => {
                let _ = std::fs::remove_file(file(&st, &made));
                finish(&st, &made, "failed", Some(&e));
            }
        }
        forget_old(&st, &svc, &env);
    });
    Ok(backup)
}

/// Put the data of a backup back. What is there now is saved first.
pub fn begin_restore(st: &Arc<AppState>, backup: &Backup) -> Result<(), String> {
    let svc = st.db.service(&backup.service_id).map_err(es)?;
    let env = st
        .db
        .environment_by_id(&backup.environment_id)
        .map_err(es)?;
    let (Some(svc), Some(env)) = (svc, env) else {
        return Err("the service of this backup is gone".into());
    };
    let kept = st.db.backups(&svc.id, &env.id).map_err(es)?;
    if let Some(why) = refusal(&svc, &kept) {
        return Err(why.into());
    }
    if backup.state != "ready" {
        return Err("this backup failed, so there is nothing to restore".into());
    }
    st.db
        .set_backup(&backup.id, "restoring", None)
        .map_err(es)?;
    let (st, backup) = (st.clone(), backup.clone());
    tokio::spawn(async move {
        let lock = st.deploy_lock(&svc.id, &env.id);
        let _held = lock.lock().await;
        let trouble = restore(&st, &svc, &env, &backup).await.err();
        finish(&st, &backup, "ready", trouble.as_deref());
        forget_old(&st, &svc, &env);
        remove_unused(&st, &svc, &env).await;
    });
    Ok(())
}

/// The data goes into the volume that is not in use, while the app still
/// runs. Only when all of it is there does the service change over, in one
/// step, so it never starts on a part of it.
async fn restore(
    st: &Arc<AppState>,
    svc: &Service,
    env: &Environment,
    backup: &Backup,
) -> Result<(), String> {
    let unchanged = |e: String| format!("nothing was changed: {e}");
    let archive = file(st, backup);
    let checked = archive.clone();
    tokio::task::spawn_blocking(move || runtime::check_archive(&checked, false))
        .await
        .map_err(es)?
        .map_err(unchanged)?;
    let image = image_of(st, svc, env).await.map_err(unchanged)?;
    let old = st.volume_of(&svc.id, env).map_err(unchanged)?;
    let new = other_volume(svc, env, &old);
    st.runtime
        .fill_volume(&new, &image, &archive)
        .await
        .map_err(unchanged)?;

    // One that crashed on its data is started again with this.
    let mut deployed = st
        .db
        .active_for_service(&svc.id, Some(&env.id))
        .map_err(es)
        .map_err(unchanged)?;
    if deployed.is_empty() {
        let last = st.db.deployments(&svc.id, &env.id, 1).unwrap_or_default();
        deployed.extend(last.into_iter().filter(|d| d.status == "crashed"));
    }
    let why = "==> Stopping to restore a backup of the volume. Requests wait.";
    let running = stop_running(st, svc, env, why).await.map_err(unchanged)?;
    let changed = match save_before(st, svc, env, backup, &old).await {
        Ok(()) => match st.db.change_volume(backup) {
            Ok(true) => Ok(()),
            Ok(false) => Err("the service was deleted".to_string()),
            Err(e) => Err(es(e)),
        },
        Err(e) => Err(format!(
            "the data that is there now could not be saved first: {e}"
        )),
    };
    if let Err(e) = changed {
        let up = start_stopped(st, &running, "==> Starting again: nothing was restored").await;
        return Err(match up {
            Ok(()) => unchanged(e),
            Err(also) => format!("{}; {also}", unchanged(e)),
        });
    }
    // From here on a server that dies starts the app on the new volume.
    for dep in &deployed {
        deploy::discard_copies(st, &dep.id).await;
    }
    start_new(st, svc, &deployed).await
}

fn other_volume(svc: &Service, env: &Environment, used: &str) -> String {
    let [first, second] = runtime::volume_names(&svc.id, &env.name);
    if used == first {
        second
    } else {
        first
    }
}

/// Back up what a restore replaces, if there is anything.
async fn save_before(
    st: &AppState,
    svc: &Service,
    env: &Environment,
    restored: &Backup,
    volume: &str,
) -> Result<(), String> {
    if !st.runtime.has_volume(volume).await {
        return Ok(());
    }
    let kind = format!("{BEFORE_RESTORE} {}", restored.id);
    let backup = st
        .db
        .add_backup(&svc.id, &env.id, &kind, "running")
        .map_err(es)?;
    let saved = save(st, svc, env, &backup).await;
    match &saved {
        Ok(()) => finish(st, &backup, "ready", None),
        Err(_) => forget(st, &backup),
    }
    saved
}

/// Remove the volume a restore replaced, or one it did not get to use; both
/// if the service was deleted in the meantime.
async fn remove_unused(st: &AppState, svc: &Service, env: &Environment) {
    let known = matches!(st.db.service(&svc.id), Ok(Some(_)))
        && matches!(st.db.environment_by_id(&env.id), Ok(Some(_)));
    let volumes = if known {
        match st.volume_of(&svc.id, env) {
            Ok(used) => vec![other_volume(svc, env, &used)],
            Err(_) => return,
        }
    } else {
        runtime::volume_names(&svc.id, &env.name).to_vec()
    };
    st.runtime.remove("volume", volumes).await;
}

/// After a server restart: note what was cut off. Returns the deployments
/// that are to be started on the volume their service changed over to.
pub async fn recover(st: &Arc<AppState>) -> HashSet<String> {
    let mut changed_over = HashSet::new();
    for backup in st.db.busy_backups().unwrap_or_default() {
        match backup.state.as_str() {
            "starting" => {
                let deployed = st
                    .db
                    .active_for_service(&backup.service_id, Some(&backup.environment_id))
                    .unwrap_or_default();
                for dep in deployed {
                    deploy::discard_copies(st, &dep.id).await;
                    let _ = st.db.set_status(&dep.id, "active", None);
                    changed_over.insert(dep.id);
                }
                finish(st, &backup, "ready", None);
            }
            "restoring" => {
                let said = "nothing was changed: the server stopped during the restore";
                finish(st, &backup, "ready", Some(said));
            }
            _ => {
                let _ = std::fs::remove_file(file(st, &backup));
                let said = "the server stopped during this backup";
                finish(st, &backup, "failed", Some(said));
            }
        }
        if let (Ok(Some(svc)), Ok(Some(env))) = (
            st.db.service(&backup.service_id),
            st.db.environment_by_id(&backup.environment_id),
        ) {
            remove_unused(st, &svc, &env).await;
        }
    }
    changed_over
}

/// Stop the versions that are running. Returns them. If that fails they are
/// started again.
async fn stop_running(
    st: &Arc<AppState>,
    svc: &Service,
    env: &Environment,
    why: &str,
) -> Result<Vec<Deployment>, String> {
    let mut running = st
        .db
        .active_for_service(&svc.id, Some(&env.id))
        .map_err(es)?;
    running.retain(|d| d.status == "active");
    if let Some(dep) = running.first() {
        let stopped = deploy::park(st, svc, env, &st.log_path(&dep.id), why).await;
        if let Err(e) = stopped {
            let _ = start_stopped(st, &running, "==> Starting again").await;
            return Err(e);
        }
    }
    Ok(running)
}

async fn start_stopped(
    st: &Arc<AppState>,
    stopped: &[Deployment],
    why: &str,
) -> Result<(), String> {
    for dep in stopped {
        // Taken down in the meantime: it stays down.
        if !matches!(st.db.deployment(&dep.id), Ok(Some(d)) if d.status == "asleep") {
            continue;
        }
        sleep::start_again(st, dep, why)
            .await
            .map_err(|e| format!("the app did not start again: {e}"))?;
    }
    Ok(())
}

/// Start deployments whose containers are gone.
async fn start_new(
    st: &Arc<AppState>,
    svc: &Service,
    deployed: &[Deployment],
) -> Result<(), String> {
    let mut all = Ok(());
    for dep in deployed {
        // Stopped or deleted in the meantime: that stands.
        let wanted = || matches!(st.db.deployment(&dep.id), Ok(Some(d)) if matches!(d.status.as_str(), "active" | "asleep" | "crashed"));
        if !wanted() {
            continue;
        }
        let why = "==> Starting with the restored volume";
        let mut up = deploy::relaunch(st, dep, why).await;
        if up.is_ok() && wanted() {
            let port = match st.db.deployment(&dep.id) {
                Ok(Some(now)) => now.host_port.unwrap_or_default(),
                _ => 0,
            };
            let ready = deploy::Ready::of(svc, sleep::health_path(st, svc, dep));
            let limit = sleep::health_limit(st, dep);
            up = deploy::wait_healthy(st, &dep.id, port, &ready, limit).await;
        }
        if !wanted() {
            deploy::discard_copies(st, &dep.id).await;
            continue;
        }
        if let Err(e) = up {
            let _ = st.db.set_status(&dep.id, "crashed", Some(&e));
            // Left running it would hold the volume, and the next deployment
            // would open the same files beside it.
            deploy::halt(st, &dep.id).await;
            deploy::discard_copies(st, &dep.id).await;
            all = Err(format!(
                "the data was put back, but the app did not start with it: {e}"
            ));
        } else {
            let _ = st.db.set_status(&dep.id, "active", None);
        }
    }
    st.rebuild_routes();
    all
}

/// An image to reach the volume through, best one that is on this machine.
/// Nothing in it is run. The process runtime reaches a volume without one.
async fn image_of(st: &AppState, svc: &Service, env: &Environment) -> Result<String, String> {
    if !st.runtime.is_docker() {
        return Ok(String::new());
    }
    let live = st.db.active_for_service(&svc.id, Some(&env.id));
    let past = st.db.deployments(&svc.id, &env.id, 50);
    let mut images: Vec<String> = live
        .map_err(es)?
        .into_iter()
        .chain(past.map_err(es)?)
        .filter_map(|d| d.artifact)
        .collect();
    if images.is_empty() {
        return Err("this service was never deployed here, so it has no data".into());
    }
    for image in &images {
        if st.runtime.has_image(image).await {
            return Ok(image.clone());
        }
    }
    // A registry has its own images, never one that was built here.
    images.retain(|image| !runtime::built_here(image));
    images
        .into_iter()
        .next()
        .ok_or_else(|| "no build of this service is left; deploy it first".into())
}

/// Copy a volume into a backup's file and note its size.
async fn save(
    st: &AppState,
    svc: &Service,
    env: &Environment,
    backup: &Backup,
) -> Result<(), String> {
    let volume = st.volume_of(&svc.id, env)?;
    let to = file(st, backup);
    std::fs::create_dir_all(folder(st, &svc.id)).map_err(es)?;
    let image = image_of(st, svc, env).await?;
    let size = st.runtime.save_volume(&volume, &image, &to).await?;
    st.db.set_backup_size(&backup.id, size).map_err(es)
}

/// Note how a backup or a restore ended.
fn finish(st: &AppState, backup: &Backup, state: &str, error: Option<&str>) {
    if let Some(e) = error {
        crate::warn!("backup {}: {e}", backup.id);
    }
    // Its service was deleted in the meantime: the data goes too.
    match st.db.set_backup(&backup.id, state, error) {
        Ok(0) => {
            let _ = std::fs::remove_file(file(st, backup));
            let _ = std::fs::remove_dir(folder(st, &backup.service_id));
        }
        Ok(_) if state == "failed" && backup.kind == ON_SCHEDULE => {
            st.db.report_backup(&backup.id);
        }
        Ok(_) => {}
        Err(e) => crate::warn!("backup {}: its state could not be noted: {e}", backup.id),
    }
}

fn forget(st: &AppState, backup: &Backup) {
    let _ = std::fs::remove_file(file(st, backup));
    let _ = st.db.delete_backup(&backup.id);
}

/// Forget the oldest backups that nobody made by hand, and all but the last
/// few notes of failed ones.
fn forget_old(st: &AppState, svc: &Service, env: &Environment) {
    let kept = st.db.backups(&svc.id, &env.id).unwrap_or_default();
    let ready = |b: &&Backup| b.state == "ready";
    // Without a schedule its backups stay, until someone removes them.
    let scheduled = match st.db.backup_schedules(Some((&svc.id, &env.id))) {
        Ok(s) => s.first().map_or(usize::MAX, |s| s.keep as usize),
        Err(_) => usize::MAX,
    };
    let old = kept
        .iter()
        .filter(ready)
        .filter(|b| b.kind.starts_with(BEFORE_RESTORE))
        .skip(MAX_BEFORE_RESTORE)
        .chain(
            kept.iter()
                .filter(ready)
                .filter(|b| b.kind == ON_SCHEDULE)
                .skip(scheduled),
        )
        .chain(kept.iter().filter(|b| b.state == "failed").skip(MAX_FAILED));
    for old in old {
        forget(st, old);
        copies::forget(st, &old.id);
    }
}

/// Delete a backup, with its file.
pub fn remove(st: &AppState, backup: &Backup) -> Result<(), String> {
    if backup.is_busy() {
        return Err("this backup is in use".into());
    }
    match std::fs::remove_file(file(st, backup)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(es(e)),
        _ => {}
    }
    st.db.delete_backup(&backup.id).map_err(es)?;
    copies::forget(st, &backup.id);
    Ok(())
}

/// Delete all backups of a service in one environment.
pub fn remove_all_in(st: &AppState, service_id: &str, env_id: &str) {
    for backup in st.db.backups(service_id, env_id).unwrap_or_default() {
        forget(st, &backup);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::testing;

    fn with_volume(st: &AppState) -> (Service, Environment) {
        let proj = st.db.create_project("shop").unwrap();
        let mut svc = testing::service(st, &proj.id, "db");
        svc.volume_path = Some("/data".into());
        st.db.update_service(&svc).unwrap();
        let env = st.db.environment(&proj.id, "production").unwrap().unwrap();
        (svc, env)
    }

    #[test]
    fn a_backup_is_refused_when_it_cannot_be_made() {
        let dir = tempfile::tempdir().unwrap();
        let st = testing::state(dir.path());
        let (mut svc, env) = with_volume(&st);
        assert_eq!(refusal(&svc, &[]), None);
        for state in ["running", "restoring", "starting"] {
            let busy = st.db.add_backup(&svc.id, &env.id, BY_HAND, state).unwrap();
            assert!(remove(&st, &busy).is_err(), "{state}");
            assert!(refusal(&svc, &[busy]).unwrap().contains("going on"));
        }
        svc.volume_path = None;
        assert!(refusal(&svc, &[]).unwrap().contains("no volume"));
        assert!(begin_by_hand(&st, &svc, &env)
            .unwrap_err()
            .contains("no volume"));
        assert!(check_upload(&st, &svc, &env).is_err());
    }

    #[tokio::test]
    async fn what_a_dead_server_left_is_put_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let st = testing::state(dir.path());
        let (svc, env) = with_volume(&st);
        let add = |state| st.db.add_backup(&svc.id, &env.id, BY_HAND, state).unwrap();
        let (half, untouched, fine) = (add("running"), add("restoring"), add("ready"));
        std::fs::create_dir_all(folder(&st, &svc.id)).unwrap();
        for b in [&half, &untouched, &fine] {
            std::fs::write(file(&st, b), "x").unwrap();
        }
        assert!(recover(&st).await.is_empty());
        let now = |b: &Backup| st.db.backup(&b.id).unwrap().unwrap();
        assert_eq!(now(&half).state, "failed");
        assert!(!file(&st, &half).exists());
        assert_eq!(now(&untouched).state, "ready");
        assert!(now(&untouched)
            .error
            .unwrap()
            .contains("nothing was changed"));
        assert_eq!(
            (now(&fine).state.as_str(), now(&fine).error),
            ("ready", None)
        );
        assert!(file(&st, &fine).exists() && file(&st, &untouched).exists());
        assert!(st.db.busy_backups().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_service_changes_over_to_its_other_volume_in_one_step() {
        let dir = tempfile::tempdir().unwrap();
        let st = testing::state(dir.path());
        let (svc, env) = with_volume(&st);
        let [first, second] = runtime::volume_names(&svc.id, &env.name);
        assert_eq!(st.volume_of(&svc.id, &env).unwrap(), first);
        let add = |state| st.db.add_backup(&svc.id, &env.id, BY_HAND, state).unwrap();
        let backup = add("restoring");
        assert!(st.db.change_volume(&backup).unwrap());
        assert_eq!(st.volume_of(&svc.id, &env).unwrap(), second);
        assert_eq!(other_volume(&svc, &env, &second), first);

        // A server that died here starts the app anew, on the new volume.
        let dep = st
            .db
            .create_deployment(&svc.id, &env.id, "image", None)
            .unwrap();
        st.db.set_status(&dep.id, "asleep", None).unwrap();
        assert_eq!(recover(&st).await, HashSet::from([dep.id.clone()]));
        assert_eq!(st.db.deployment(&dep.id).unwrap().unwrap().status, "active");
        assert_eq!(st.db.backup(&backup.id).unwrap().unwrap().state, "ready");
        assert_eq!(st.volume_of(&svc.id, &env).unwrap(), second);

        // And back again with the next restore.
        assert!(st.db.change_volume(&add("restoring")).unwrap());
        assert_eq!(st.volume_of(&svc.id, &env).unwrap(), first);
        // Its service was deleted: nothing changes.
        st.db.delete_backup(&backup.id).unwrap();
        assert!(!st.db.change_volume(&backup).unwrap());
        assert_eq!(st.volume_of(&svc.id, &env).unwrap(), first);
    }

    #[test]
    fn no_command_starts_while_the_volume_is_being_copied() {
        let dir = tempfile::tempdir().unwrap();
        let st = testing::state(dir.path());
        let (svc, env) = with_volume(&st);
        let dep = st
            .db
            .create_deployment(&svc.id, &env.id, "image", None)
            .unwrap();
        st.db.set_artifact(&dep.id, "redis:7").unwrap();
        st.db.set_status(&dep.id, "active", None).unwrap();
        let said = || deploy::plan_run(&st, &svc, &env).err().unwrap_or_default();
        assert!(!said().contains("backed up"));
        let backup = st
            .db
            .add_backup(&svc.id, &env.id, BY_HAND, "running")
            .unwrap();
        assert!(said().contains("backed up"));
        finish(&st, &backup, "ready", None);
        assert!(!said().contains("backed up"));
    }

    #[test]
    fn only_old_backups_from_before_a_restore_are_forgotten_unasked() {
        let dir = tempfile::tempdir().unwrap();
        let st = testing::state(dir.path());
        let (svc, env) = with_volume(&st);
        let by_hand = st
            .db
            .add_backup(&svc.id, &env.id, BY_HAND, "ready")
            .unwrap();
        let before: Vec<Backup> = (0..5)
            .map(|n| {
                let kind = format!("before restoring {n}");
                st.db.add_backup(&svc.id, &env.id, &kind, "ready").unwrap()
            })
            .collect();
        forget_old(&st, &svc, &env);
        let left: Vec<String> = st
            .db
            .backups(&svc.id, &env.id)
            .unwrap()
            .into_iter()
            .map(|b| b.id)
            .collect();
        // Newest first.
        assert_eq!(
            left,
            [4, 3, 2]
                .map(|n| before[n].id.clone())
                .into_iter()
                .chain([by_hand.id.clone()])
                .collect::<Vec<_>>()
        );
        remove(&st, &by_hand).unwrap();
        assert!(st.db.backup(&by_hand.id).unwrap().is_none());
        remove_all_in(&st, &svc.id, &env.id);
        assert!(st.db.backups(&svc.id, &env.id).unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_scheduled_backup_that_cannot_be_made_is_noted_once_and_reported() {
        let dir = tempfile::tempdir().unwrap();
        let st = testing::state(dir.path());
        let (mut svc, env) = with_volume(&st);
        let mut events = st.db.status_events().unwrap();
        // 2026-12-26 03:00:00 UTC.
        let three = 1_798_254_000;
        let plan = crate::model::BackupSchedule {
            service_id: svc.id.clone(),
            environment_id: env.id.clone(),
            schedule: "0 3 * * *".into(),
            keep: 2,
            last_run: three - 3600,
        };
        st.db.set_backup_schedule(&plan).unwrap();
        let listed = || st.db.backups(&svc.id, &env.id).unwrap();
        start_due(&st, three - 60);
        assert!(listed().is_empty(), "not yet");

        // One that is going on is waited for, not counted as this one.
        let busy = st
            .db
            .add_backup(&svc.id, &env.id, BY_HAND, "running")
            .unwrap();
        start_due(&st, three);
        assert_eq!(listed().len(), 1);
        st.db.delete_backup(&busy.id).unwrap();

        // Its volume is gone from the settings, so it fails. Hours late, and once.
        svc.volume_path = None;
        st.db.update_service(&svc).unwrap();
        start_due(&st, three + 7200);
        start_due(&st, three + 7230);
        let made = listed();
        assert_eq!(made.len(), 1);
        assert_eq!(
            (made[0].kind.as_str(), made[0].state.as_str()),
            (ON_SCHEDULE, "failed")
        );
        assert!(made[0].error.as_ref().unwrap().contains("no volume"));
        assert_eq!(
            events.try_recv().unwrap(),
            (
                made[0].id.clone(),
                crate::server::db::BACKUP_FAILED.to_string(),
                None
            )
        );
        assert!(events.try_recv().is_err());
        for day in 1..6 {
            start_due(&st, three + day * 86_400);
        }
        assert_eq!(listed().len(), MAX_FAILED);
    }

    #[test]
    fn as_many_scheduled_backups_are_kept_as_was_asked() {
        let dir = tempfile::tempdir().unwrap();
        let st = testing::state(dir.path());
        let (svc, env) = with_volume(&st);
        let add = |kind, state| st.db.add_backup(&svc.id, &env.id, kind, state).unwrap().id;
        let hand = add(BY_HAND, "ready");
        let nightly: Vec<String> = (0..4).map(|_| add(ON_SCHEDULE, "ready")).collect();
        let failed = add(ON_SCHEDULE, "failed");
        let ids = || -> HashSet<String> {
            let kept = st.db.backups(&svc.id, &env.id).unwrap();
            kept.into_iter().map(|b| b.id).collect()
        };
        forget_old(&st, &svc, &env);
        assert_eq!(ids().len(), 6, "no schedule, so nothing says how many");
        let mut plan = crate::model::BackupSchedule {
            service_id: svc.id.clone(),
            environment_id: env.id.clone(),
            schedule: "0 3 * * *".into(),
            keep: 2,
            last_run: 0,
        };
        st.db.set_backup_schedule(&plan).unwrap();
        forget_old(&st, &svc, &env);
        // A failed one does not push out a good one.
        let left = HashSet::from([hand, nightly[2].clone(), nightly[3].clone(), failed]);
        assert_eq!(ids(), left);

        plan.keep = 5;
        st.db.set_backup_schedule(&plan).unwrap();
        assert_eq!(st.db.backup_schedules(None).unwrap(), [plan]);
        assert!(st
            .db
            .backup_schedules(Some((&svc.id, "other")))
            .unwrap()
            .is_empty());
        assert_eq!(st.db.delete_backup_schedule(&svc.id, &env.id).unwrap(), 1);
        assert!(st.db.backup_schedules(None).unwrap().is_empty());
    }

    #[test]
    fn an_uploaded_file_becomes_a_backup() {
        let dir = tempfile::tempdir().unwrap();
        let st = testing::state(dir.path());
        let (svc, env) = with_volume(&st);
        let part = dir.path().join("u.part");
        std::fs::write(&part, "12345").unwrap();
        let made = take_in(&st, &svc, &env, &part).unwrap();
        assert_eq!(
            (made.kind.as_str(), made.state.as_str(), made.size),
            (UPLOADED, "ready", 5)
        );
        assert_eq!(std::fs::read(file(&st, &made)).unwrap(), b"12345");
        assert!(!part.exists());
        assert!(take_in(&st, &svc, &env, &part).is_err(), "no such file");
        assert_eq!(st.db.backups(&svc.id, &env.id).unwrap(), [made]);

        // They count with those made by hand, and a failed one does not.
        let kept = |kind: &str, state: &str, n: usize| -> Vec<Backup> {
            let one = |_| st.db.add_backup(&svc.id, &env.id, kind, state).unwrap();
            (0..n).map(one).collect()
        };
        let mut all = kept(UPLOADED, "ready", 10);
        all.extend(kept(BY_HAND, "ready", 9));
        all.extend(kept(BY_HAND, "failed", 3));
        all.extend(kept(ON_SCHEDULE, "ready", 30));
        assert!(room_for_one(&all).is_ok());
        all.extend(kept(BY_HAND, "ready", 1));
        assert!(room_for_one(&all).unwrap_err().contains("remove one"));
        assert!(check_upload(&st, &svc, &env)
            .unwrap_err()
            .contains("remove one"));
    }

    #[test]
    fn a_backup_of_a_deleted_service_does_not_outlive_it() {
        let dir = tempfile::tempdir().unwrap();
        let st = testing::state(dir.path());
        let (svc, env) = with_volume(&st);
        let backup = st
            .db
            .add_backup(&svc.id, &env.id, BY_HAND, "running")
            .unwrap();
        std::fs::create_dir_all(folder(&st, &svc.id)).unwrap();
        std::fs::write(file(&st, &backup), "x").unwrap();
        st.db.delete_backup(&backup.id).unwrap();
        finish(&st, &backup, "ready", None);
        assert!(!folder(&st, &svc.id).exists());
    }
}
