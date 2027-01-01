//! Limits on what an app that runs as a plain process may use. On Windows a
//! job object holds the app and carries them. On Linux it is a control group
//! (version 2), for which the server needs a group of its own to divide: a
//! systemd service with `Delegate=` has one. Elsewhere there are none, and
//! the app's log says so.

use std::path::{Path, PathBuf};

/// What one copy of an app may use.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Limits {
    pub memory_mb: Option<u32>,
    /// In thousandths of a core.
    pub cpu_milli: Option<u32>,
}

impl Limits {
    pub fn any(self) -> bool {
        self != Limits::default()
    }
}

/// How this server limits plain processes, or why it cannot.
#[derive(Clone, Debug)]
pub enum Limiter {
    /// A job object for each app, made by its supervisor.
    Jobs,
    /// A control group for each app, in this folder.
    Groups(PathBuf),
    None(String),
}

impl Default for Limiter {
    fn default() -> Self {
        if cfg!(windows) {
            Limiter::Jobs
        } else if cfg!(target_os = "linux") {
            Limiter::None("the server has no control group of its own to divide".into())
        } else {
            Limiter::None("this system has no such limits for plain processes".into())
        }
    }
}

impl Limiter {
    /// What this machine offers. On Linux this moves the server into a group
    /// below its own, as one that is divided may hold no process itself.
    pub fn find() -> Self {
        if !cfg!(target_os = "linux") {
            return Limiter::default();
        }
        let own = std::fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
        match divide(Path::new("/sys/fs/cgroup"), &own, std::process::id()) {
            Ok(base) => Limiter::Groups(base),
            Err(why) => Limiter::None(why),
        }
    }

    pub fn why_not(&self) -> Option<&str> {
        match self {
            Limiter::None(why) => Some(why),
            _ => None,
        }
    }

    /// Make the group an app is to run in. Nothing where a job does it.
    pub fn group(&self, id: &str, limits: Limits) -> Result<Option<PathBuf>, String> {
        let Limiter::Groups(base) = self else {
            return Ok(None);
        };
        let group = base.join(format!("app-{id}"));
        set_up(&group, limits)
            .map(|()| Some(group))
            .map_err(|e| format!("the limits could not be set: {e}"))
    }
}

/// Make the group at `own` (the text of `/proc/self/cgroup`) one that can be
/// divided, and return its folder.
fn divide(root: &Path, own: &str, pid: u32) -> Result<PathBuf, String> {
    let path = own
        .lines()
        .find_map(|line| line.strip_prefix("0::/"))
        .ok_or("this system does not use control groups version 2")?;
    let base = root.join(path);
    let inside = std::fs::read_to_string(base.join("cgroup.procs"))
        .map_err(|e| format!("the server's control group cannot be read: {e}"))?;
    // Moving somebody else's programs about is not for this server to do.
    if inside.split_whitespace().any(|p| p != pid.to_string()) {
        return Err("the server shares its control group with other programs".into());
    }
    let refused = |e: std::io::Error| format!("the server may not divide its control group: {e}");
    let leaf = base.join("server");
    match std::fs::create_dir(&leaf) {
        Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => return Err(refused(e)),
        _ => {}
    }
    let moved = std::fs::write(leaf.join("cgroup.procs"), pid.to_string());
    let done =
        moved.and_then(|()| std::fs::write(base.join("cgroup.subtree_control"), "+memory +cpu"));
    done.map_err(|e| {
        // As it was before.
        let _ = std::fs::write(base.join("cgroup.procs"), pid.to_string());
        let _ = std::fs::remove_dir(&leaf);
        refused(e)
    })?;
    Ok(base)
}

fn set_up(group: &Path, limits: Limits) -> std::io::Result<()> {
    std::fs::create_dir_all(group)?;
    // A group can be there from the app's last run, with other limits.
    let memory = limits
        .memory_mb
        .map_or("max".to_string(), |mb| (u64::from(mb) << 20).to_string());
    std::fs::write(group.join("memory.max"), memory)?;
    // Without this the limit would only push the app into swap. The file is
    // missing where the kernel does not count swap.
    let swap = group.join("memory.swap.max");
    if limits.memory_mb.is_some() && swap.exists() {
        std::fs::write(swap, "0")?;
    }
    let cpu = limits.cpu_milli.map_or("max 100000".to_string(), |milli| {
        format!("{} 100000", u64::from(milli) * 100)
    });
    std::fs::write(group.join("cpu.max"), cpu)
}

/// Remove an app's group. The kernel keeps it until the last process in it
/// is gone, which can take a moment.
pub async fn remove(group: PathBuf) {
    for _ in 0..50 {
        match std::fs::remove_dir(&group) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {}
            _ => return,
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

/// Have a command start in a group: it joins before it becomes the app, so
/// nothing the app starts can be outside.
#[cfg(unix)]
pub fn start_in(c: &mut tokio::process::Command, group: &Path) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let procs = std::fs::OpenOptions::new()
        .write(true)
        .open(group.join("cgroup.procs"))?;
    // SAFETY: runs in the child between fork and exec, where only calls that
    // are safe in a signal handler are allowed: `write` is one, and making an
    // error from `errno` allocates nothing. The file is owned by the closure,
    // so it is open.
    unsafe {
        c.pre_exec(move || {
            // 0 stands for the process that writes it.
            if libc::write(procs.as_raw_fd(), b"0".as_ptr().cast(), 1) == 1 {
                Ok(())
            } else {
                Err(std::io::Error::last_os_error())
            }
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(dir: &Path, name: &str) -> String {
        std::fs::read_to_string(dir.join(name)).unwrap()
    }

    #[test]
    fn a_group_of_its_own_is_divided() {
        let root = tempfile::tempdir().unwrap();
        let own = root.path().join("system.slice/freeway.service");
        std::fs::create_dir_all(own.join("server")).unwrap();
        std::fs::write(own.join("cgroup.procs"), "42\n").unwrap();
        let text = "1:name=systemd:/x\n0::/system.slice/freeway.service\n";
        let base = divide(root.path(), text, 42).unwrap();
        assert_eq!(base, own);
        assert_eq!(read(&own, "server/cgroup.procs"), "42");
        assert_eq!(read(&own, "cgroup.subtree_control"), "+memory +cpu");

        // And an app gets its part of it.
        let limiter = Limiter::Groups(base);
        assert!(limiter.why_not().is_none());
        let limits = Limits {
            memory_mb: Some(64),
            cpu_milli: Some(250),
        };
        let group = own.join("app-d1");
        std::fs::create_dir(&group).unwrap();
        std::fs::write(group.join("memory.swap.max"), "max").unwrap();
        assert_eq!(limiter.group("d1", limits).unwrap(), Some(group.clone()));
        assert_eq!(read(&group, "memory.max"), "67108864");
        assert_eq!(read(&group, "memory.swap.max"), "0");
        assert_eq!(read(&group, "cpu.max"), "25000 100000");
        // Run again with one limit less.
        let fewer = Limits {
            memory_mb: None,
            ..limits
        };
        limiter.group("d1", fewer).unwrap();
        assert_eq!(read(&group, "memory.max"), "max");
    }

    #[test]
    fn a_group_that_is_not_the_server_s_own_is_left_alone() {
        let root = tempfile::tempdir().unwrap();
        let said = divide(root.path(), "4:memory:/x\n", 42).unwrap_err();
        assert!(said.contains("version 2"), "{said}");
        let said = divide(root.path(), "0::/gone\n", 42).unwrap_err();
        assert!(said.contains("cannot be read"), "{said}");
        std::fs::write(root.path().join("cgroup.procs"), "41\n42\n").unwrap();
        let said = divide(root.path(), "0::/\n", 42).unwrap_err();
        assert!(said.contains("other programs"), "{said}");
        assert!(!root.path().join("server").exists());

        // One it may not divide is put back as it was.
        std::fs::write(root.path().join("cgroup.procs"), "42\n").unwrap();
        std::fs::create_dir(root.path().join("cgroup.subtree_control")).unwrap();
        let said = divide(root.path(), "0::/\n", 42).unwrap_err();
        assert!(said.contains("may not divide"), "{said}");
        assert_eq!(read(root.path(), "cgroup.procs"), "42");
    }

    #[test]
    fn where_there_are_no_limits_there_is_a_reason() {
        let none = Limiter::None("because".into());
        assert_eq!(none.why_not(), Some("because"));
        assert_eq!(none.group("d1", Limits::default()).unwrap(), None);
        assert_eq!(Limiter::default().why_not().is_none(), cfg!(windows));
        assert!(!Limits::default().any());
        let gone = Limiter::Groups("/no/such\0place".into());
        assert!(gone.group("d1", Limits::default()).is_err());
    }
}
