//! Warns when a disk the server depends on is nearly full: the one with its
//! own data, and the one the container engine keeps images and volumes on.
//! On a full disk builds and backups fail and databases may stop.

use super::{alerts, AppState};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

const EVERY: Duration = Duration::from_secs(60);
/// A disk is low with less than a tenth of it free, but on a large disk only
/// when that is also less than this.
const PLENTY: u64 = 10 << 30;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Space {
    pub free: u64,
    pub total: u64,
}

/// The space on the disk that holds `path`, as far as this user may use it.
#[cfg(unix)]
#[allow(clippy::unnecessary_cast)] // The types differ between systems.
pub fn space(path: &Path) -> Option<Space> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: all zeros is a valid value of this plain C struct.
    let mut found: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: the path ends in a zero byte and both pointers outlive the call.
    if unsafe { libc::statvfs(path.as_ptr(), &mut found) } != 0 {
        return None;
    }
    let block = found.f_frsize as u64;
    Some(Space {
        free: found.f_bavail as u64 * block,
        total: found.f_blocks as u64 * block,
    })
}

/// The space on the disk that holds `path`, as far as this user may use it.
#[cfg(windows)]
pub fn space(path: &Path) -> Option<Space> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let path: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let (mut free, mut total) = (0u64, 0u64);
    // SAFETY: the path ends in a zero and every pointer outlives the call.
    let ok =
        unsafe { GetDiskFreeSpaceExW(path.as_ptr(), &mut free, &mut total, std::ptr::null_mut()) };
    (ok != 0).then_some(Space { free, total })
}

/// Whether two paths are on one disk. Not known is taken as no.
#[cfg(unix)]
fn same_disk(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (std::fs::metadata(a), std::fs::metadata(b)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev(),
        _ => false,
    }
}

/// A disk being watched.
struct Watched {
    /// What it is called in a warning. Its path is only for the server's own
    /// output: a warning goes to other people's addresses.
    name: &'static str,
    path: PathBuf,
    told: bool,
}

impl Watched {
    /// Take in how much is free. True when it is time to warn, which is once,
    /// until clearly more is free again.
    fn note(&mut self, now: Space) -> bool {
        let mark = (now.total / 10).min(PLENTY);
        if now.free < mark {
            return !std::mem::replace(&mut self.told, true);
        }
        if now.free > mark + mark / 2 {
            self.told = false;
        }
        false
    }
}

fn line(name: &str, now: Space) -> String {
    let gb = |bytes: u64| bytes as f64 / 1e9;
    format!(
        "the disk with {name} is nearly full: {:.1} of {:.1} GB free. On a full disk builds and \
         backups fail, and databases may stop",
        gb(now.free),
        gb(now.total)
    )
}

fn check(st: &Arc<AppState>, disks: &mut [Watched]) {
    for disk in disks {
        let Some(now) = space(&disk.path) else {
            continue;
        };
        if disk.note(now) {
            let line = line(disk.name, now);
            crate::warn!("warning: {line} ({})", disk.path.display());
            alerts::tell_everyone(st, "disk low", &line);
        }
    }
}

pub async fn run_forever(st: Arc<AppState>) {
    let mut disks = vec![Watched {
        name: "Freeway's data",
        path: st.cfg.data_dir.clone(),
        told: false,
    }];
    // Elsewhere the engine runs in a virtual machine with a disk of its own,
    // which cannot be asked from here.
    #[cfg(unix)]
    if let Some(path) = st.runtime.engine_folder().await {
        if path.exists() && !same_disk(&path, &st.cfg.data_dir) {
            disks.push(Watched {
                name: "the container engine's files",
                path,
                told: false,
            });
        }
    }
    loop {
        check(&st, &mut disks);
        tokio::time::sleep(EVERY).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_space_on_a_disk_is_known() {
        let dir = tempfile::tempdir().unwrap();
        let here = space(dir.path()).unwrap();
        assert!(here.total > 1 << 20 && here.free <= here.total, "{here:?}");
        assert_eq!(space(&dir.path().join("not/there")), None);
        #[cfg(unix)]
        {
            assert!(same_disk(dir.path(), dir.path()));
            assert!(!same_disk(dir.path(), Path::new("/not/there")));
        }
    }

    #[test]
    fn a_low_disk_is_told_once_until_there_is_room_again() {
        let mut disk = Watched {
            name: "x",
            path: PathBuf::new(),
            told: false,
        };
        let mut told = |free: u64, total: u64| {
            disk.note(Space {
                free: free << 30,
                total: total << 30,
            })
        };
        assert!(!told(4, 40), "a tenth is not under a tenth");
        assert!(told(3, 40));
        assert!(!told(2, 40), "told already");
        assert!(!told(5, 40), "a little more is not room again");
        assert!(!told(3, 40));
        assert!(!told(7, 40));
        assert!(told(3, 40));
        // A tenth of a large disk is still plenty.
        assert!(!told(100, 4000));
        assert!(told(9, 4000));
    }
}
