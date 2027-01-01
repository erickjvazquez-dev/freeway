//! Copies of every backup and of the server's own database in a folder that
//! should be on another disk, so that losing this one does not lose both the
//! data and its backups. What is missing there is looked for every minute, so
//! a folder that was away for a while is caught up with.

use super::{alerts, db, AppState};
use crate::{model::Backup, schedule::utc};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

/// How many days of the server's database are kept.
const DATABASES_KEPT: usize = 7;
/// So many rounds in a row have to fail before an alert is sent.
const PATIENCE: u32 = 5;

fn es(e: impl std::fmt::Display) -> String {
    e.to_string()
}

/// The copies there are, by the id of their backup.
fn copied(to: &Path) -> Result<HashMap<String, PathBuf>, String> {
    let mut found = HashMap::new();
    let all = to.join("backups");
    if !all.exists() {
        return Ok(found);
    }
    for service in std::fs::read_dir(all).map_err(es)? {
        let Ok(files) = std::fs::read_dir(service.map_err(es)?.path()) else {
            continue;
        };
        for file in files {
            let path = file.map_err(es)?.path();
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            if let Some((_, id)) = name
                .strip_suffix(".tar.gz")
                .and_then(|n| n.rsplit_once('-'))
            {
                found.insert(id.to_string(), path.clone());
            }
        }
    }
    Ok(found)
}

/// Where the copy of a backup goes, named for someone who looks for it
/// without this server.
fn place(st: &AppState, to: &Path, backup: &Backup) -> Option<PathBuf> {
    let svc = st.db.service(&backup.service_id).ok()??;
    let env = st.db.environment_by_id(&backup.environment_id).ok()??;
    let proj = st.db.project(&svc.project_id).ok()??;
    let made = utc(backup.created_at).replace(':', "");
    Some(
        to.join("backups")
            .join(format!("{}-{}-{}", proj.name, svc.name, svc.id))
            .join(format!("{}-{made}-{}.tar.gz", env.name, backup.id)),
    )
}

/// Copy a file so that it is there as a whole or not at all, readable for
/// this user only.
fn copy(from: &Path, to: &Path) -> std::io::Result<()> {
    let part = to.with_extension("part");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut source = std::fs::File::open(from)?;
    let done = options.open(&part).and_then(|mut file| {
        std::io::copy(&mut source, &mut file)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&part, to)
    });
    if done.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    done
}

/// Copy what is not there yet. Returns what was copied; one that fails does
/// not hold up the others.
fn round(st: &AppState, to: &Path, now: i64) -> Result<Vec<String>, String> {
    // Never made here: where a disk should be mounted and is not, the copies
    // would fill the disk they are to be safe from.
    if !to.is_dir() {
        return Err(format!("{} is not there", to.display()));
    }
    let there = copied(to)?;
    let (mut made, mut trouble) = (Vec::new(), None);
    for backup in st.db.ready_backups().map_err(es)? {
        let from = super::backup::file(st, &backup);
        if there.contains_key(&backup.id) || !from.exists() {
            continue;
        }
        let Some(target) = place(st, to, &backup) else {
            continue;
        };
        let folder = target.parent().unwrap_or(to);
        match std::fs::create_dir_all(folder).and_then(|()| copy(&from, &target)) {
            Ok(()) => made.push(format!("backup {}", backup.id)),
            Err(e) => {
                trouble.get_or_insert(format!("backup {}: {e}", backup.id));
            }
        }
        // Removed by someone while it was copied.
        if matches!(st.db.backup(&backup.id), Ok(None)) {
            let _ = std::fs::remove_file(&target);
        }
    }
    match database(st, to, now) {
        Ok(true) => made.push("the server's database".into()),
        Ok(false) => {}
        Err(e) => {
            trouble.get_or_insert(format!("the server's database: {e}"));
        }
    }
    trouble.map_or(Ok(made), Err)
}

/// Copy the server's database, once a day, and forget the oldest copies.
/// Returns whether one was made. The key its variables are encrypted with is
/// not copied: next to the database it would protect nothing.
fn database(st: &AppState, to: &Path, now: i64) -> Result<bool, String> {
    let folder = to.join("server");
    let day = utc(now).split('T').next().unwrap_or_default().to_string();
    let target = folder.join(format!("freeway-{day}.db"));
    if target.exists() {
        return Ok(false);
    }
    std::fs::create_dir_all(&folder).map_err(es)?;
    let snapshot = st.cfg.data_dir.join("freeway.db.copy");
    let _ = std::fs::remove_file(&snapshot);
    let done = st
        .db
        .snapshot(&st.cfg.data_dir.join("freeway.db"), &snapshot)
        .map_err(es)
        .and_then(|()| copy(&snapshot, &target).map_err(es));
    let _ = std::fs::remove_file(&snapshot);
    done?;
    let mut all: Vec<PathBuf> = std::fs::read_dir(&folder)
        .map_err(es)?
        .flatten()
        .map(|f| f.path())
        .filter(|p| {
            let name = p.file_name().unwrap_or_default().to_string_lossy();
            name.starts_with("freeway-") && name.ends_with(".db")
        })
        .collect();
    all.sort();
    let old = all.len().saturating_sub(DATABASES_KEPT);
    for old in &all[..old] {
        let _ = std::fs::remove_file(old);
    }
    Ok(true)
}

/// Remove the copy of a backup that was removed, or that made room for a
/// newer one. Not called when its service is deleted: then the copies stay,
/// as that may have been a mistake.
pub fn forget(st: &AppState, id: &str) {
    let Some(to) = st.cfg.copy_backups_to.clone() else {
        return;
    };
    let id = id.to_string();
    // The folder can be slow, or not answer at all.
    std::thread::spawn(move || {
        if let Some(copy) = copied(&to).ok().and_then(|mut all| all.remove(&id)) {
            if let Err(e) = std::fs::remove_file(&copy) {
                crate::warn!("warning: {} could not be removed: {e}", copy.display());
            }
        }
    });
}

/// Whether two folders are on one disk, where that can be told.
#[cfg(unix)]
fn same_disk(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let disk = |p: &Path| std::fs::metadata(p).map(|m| m.dev()).ok();
    disk(a).is_some() && disk(a) == disk(b)
}

#[cfg(not(unix))]
fn same_disk(a: &Path, b: &Path) -> bool {
    let disk = |p: &Path| {
        std::path::absolute(p)
            .ok()?
            .components()
            .next()
            .map(|c| c.as_os_str().to_ascii_lowercase())
    };
    disk(a).is_some() && disk(a) == disk(b)
}

/// What to say after a round, given how many before it failed in a row.
#[derive(Debug, PartialEq)]
enum News {
    Nothing,
    /// For the server's own output.
    Trouble,
    /// For everyone with an alerts address too.
    Alert,
    Recovered,
}

fn news(failed: &mut u32, ok: bool) -> News {
    if ok {
        let before = std::mem::take(failed);
        return if before >= PATIENCE {
            News::Recovered
        } else {
            News::Nothing
        };
    }
    *failed = failed.saturating_add(1);
    match *failed {
        1 => News::Trouble,
        PATIENCE => News::Alert,
        _ => News::Nothing,
    }
}

pub async fn run_forever(st: Arc<AppState>) {
    let Some(to) = st.cfg.copy_backups_to.clone() else {
        return;
    };
    if same_disk(&to, &st.cfg.data_dir) {
        crate::warn!(
            "warning: {} is on the same disk as the data folder (or its disk is not mounted), so the copies of backups there do not survive the loss of that disk",
            to.display()
        );
    }
    let mut failed = 0;
    loop {
        let (state, folder) = (st.clone(), to.clone());
        let done = tokio::task::spawn_blocking(move || round(&state, &folder, db::now()))
            .await
            .unwrap_or_else(|e| Err(es(e)));
        for what in done.iter().flatten() {
            crate::note!("Copied {what} to {}", to.display());
        }
        let line = match &done {
            Ok(_) => "backups are copied to their second folder again".to_string(),
            Err(why) => format!("backups are not copied to their second folder: {why}"),
        };
        match news(&mut failed, done.is_ok()) {
            News::Nothing => {}
            News::Trouble => crate::warn!("warning: {line}. It is tried again every minute."),
            News::Alert => {
                crate::warn!("warning: {line}");
                alerts::tell_everyone(&st, "backup copies failing", &line);
            }
            News::Recovered => {
                crate::note!("{line}");
                alerts::tell_everyone(&st, "backup copies recovered", &line);
            }
        }
        tokio::time::sleep(Duration::from_secs(60)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::{backup, testing};

    const NOON: i64 = 1_798_804_800;

    fn files(dir: &Path) -> Vec<String> {
        let mut all: Vec<String> = std::fs::read_dir(dir)
            .map(|d| {
                d.flatten()
                    .map(|f| f.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        all.sort();
        all
    }

    fn made(st: &AppState, svc: &str, env: &str, text: &str) -> Backup {
        let b = st.db.add_backup(svc, env, "by hand", "ready").unwrap();
        std::fs::create_dir_all(backup::folder(st, svc)).unwrap();
        std::fs::write(backup::file(st, &b), text).unwrap();
        b
    }

    #[test]
    fn backups_and_the_database_are_copied_once_and_go_when_removed() {
        let (dir, to) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let mut cfg = testing::config(dir.path());
        cfg.copy_backups_to = Some(to.path().to_path_buf());
        let st = testing::state_from(cfg);
        let proj = st.db.create_project("shop").unwrap();
        let svc = testing::service(&st, &proj.id, "db");
        let env = st.db.environment(&proj.id, "production").unwrap().unwrap();
        let first = made(&st, &svc.id, &env.id, "one");
        let second = made(&st, &svc.id, &env.id, "two");
        st.db
            .add_backup(&svc.id, &env.id, "by hand", "running")
            .unwrap();

        assert_eq!(round(&st, to.path(), NOON).unwrap().len(), 3);
        assert_eq!(round(&st, to.path(), NOON).unwrap(), Vec::<String>::new());
        let folder = to.path().join(format!("backups/shop-db-{}", svc.id));
        assert_eq!(files(&folder).len(), 2);
        let copies = copied(to.path()).unwrap();
        assert_eq!(std::fs::read_to_string(&copies[&first.id]).unwrap(), "one");

        // The database can be read, and its key is not with it.
        let kept = to.path().join("server/freeway-2027-01-01.db");
        let copy = rusqlite::Connection::open(&kept).unwrap();
        let name: String = copy
            .query_row("SELECT name FROM projects", [], |r| r.get(0))
            .unwrap();
        assert_eq!(name, "shop");
        drop(copy);
        assert_eq!(files(&to.path().join("server")), ["freeway-2027-01-01.db"]);

        // One that is removed goes there too.
        backup::remove(&st, &first).unwrap();
        for _ in 0..200 {
            if files(&folder).len() == 1 {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!copied(to.path()).unwrap().contains_key(&first.id));
        // With the service deleted, by mistake perhaps, its copies stay.
        backup::remove_all_in(&st, &svc.id, &env.id);
        st.db.delete_service(&svc.id).unwrap();
        round(&st, to.path(), NOON).unwrap();
        assert!(copied(to.path()).unwrap().contains_key(&second.id));
    }

    #[test]
    fn a_week_of_databases_is_kept() {
        let (dir, to) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let st = testing::state(dir.path());
        for day in 0..9 {
            round(&st, to.path(), NOON + day * 86_400).unwrap();
        }
        let kept = files(&to.path().join("server"));
        assert_eq!(kept.len(), DATABASES_KEPT);
        assert_eq!(kept[0], "freeway-2027-01-03.db");
    }

    #[test]
    fn a_folder_that_is_away_is_not_made_and_one_failure_holds_up_nothing() {
        let (dir, to) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let st = testing::state(dir.path());
        let away = to.path().join("unplugged");
        assert!(round(&st, &away, NOON)
            .unwrap_err()
            .contains("is not there"));
        assert!(!away.exists());

        // No folder can be made for the backups; the database is copied.
        let proj = st.db.create_project("shop").unwrap();
        let svc = testing::service(&st, &proj.id, "db");
        let env = st.db.environment(&proj.id, "production").unwrap().unwrap();
        let b = made(&st, &svc.id, &env.id, "one");
        std::fs::create_dir(to.path().join("backups")).unwrap();
        std::fs::write(to.path().join(format!("backups/shop-db-{}", svc.id)), "").unwrap();
        assert!(round(&st, to.path(), NOON).unwrap_err().contains(&b.id));
        assert_eq!(files(&to.path().join("server")).len(), 1);

        assert!(same_disk(dir.path(), dir.path()));
    }

    #[test]
    fn trouble_is_told_once_and_to_everyone_only_when_it_lasts() {
        let mut failed = 0;
        assert_eq!(news(&mut failed, false), News::Trouble);
        assert_eq!(news(&mut failed, true), News::Nothing);
        let said: Vec<News> = (0..7).map(|_| news(&mut failed, false)).collect();
        assert_eq!(said.iter().filter(|n| **n == News::Alert).count(), 1);
        assert_eq!(said[4], News::Alert);
        assert_eq!(news(&mut failed, true), News::Recovered);
        assert_eq!(news(&mut failed, true), News::Nothing);
    }
}
