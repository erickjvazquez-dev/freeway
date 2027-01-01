//! What an app that runs as plain processes is using: the figures of
//! everything its supervisor started, added up.

use crate::model::Usage;
use std::{collections::HashMap, time::Duration};
use sysinfo::{MemoryRefreshKind, Pid, ProcessRefreshKind, ProcessesToUpdate, System};

/// How long the processor is watched. Windows counts its time in steps of
/// 1/64 s, so a shorter look would tell little.
const WATCHED: Duration = Duration::from_secs(1);

/// One process, as far as the sums need it.
#[derive(Clone, Copy, Default)]
struct One {
    parent: u32,
    /// Seconds since 1970.
    started: u64,
    cpu_ms: u64,
    memory: u64,
    disk_read: u64,
    disk_write: u64,
}

/// Everything that came from `root`, without `root` itself.
fn came_from(root: u32, all: &HashMap<u32, One>) -> Vec<u32> {
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for (pid, one) in all {
        children.entry(one.parent).or_default().push(*pid);
    }
    let (mut found, mut next) = (Vec::new(), vec![root]);
    while let Some(parent) = next.pop() {
        let since = all.get(&parent).map_or(0, |p| p.started);
        for child in children.remove(&parent).unwrap_or_default() {
            // One that is older than its parent had another parent, whose
            // number was given out again.
            if child != root && all[&child].started >= since {
                found.push(child);
                next.push(child);
            }
        }
    }
    found
}

/// What everything that came from `root` has used so far. Only these
/// figures are read: no command lines and no variables.
fn look(root: u32) -> HashMap<u32, One> {
    let mut system = System::new();
    let nothing = ProcessRefreshKind::nothing().without_tasks();
    system.refresh_processes_specifics(ProcessesToUpdate::All, true, nothing);
    let all = system.processes().iter().map(|(pid, p)| {
        let one = One {
            parent: p.parent().map_or(0, Pid::as_u32),
            started: p.start_time(),
            ..One::default()
        };
        (pid.as_u32(), one)
    });
    let ours = came_from(root, &all.collect());
    let pids: Vec<Pid> = ours.iter().copied().map(Pid::from_u32).collect();
    let figures = nothing.with_cpu().with_memory().with_disk_usage();
    system.refresh_processes_specifics(ProcessesToUpdate::Some(&pids), true, figures);
    let read = pids.iter().filter_map(|pid| {
        let p = system.process(*pid)?;
        let disk = p.disk_usage();
        let one = One {
            cpu_ms: p.accumulated_cpu_time(),
            memory: p.memory(),
            disk_read: disk.total_read_bytes,
            disk_write: disk.total_written_bytes,
            ..One::default()
        };
        Some((pid.as_u32(), one))
    });
    read.collect()
}

/// Add two looks up. `None` if nothing is left of the app.
fn sum(
    before: &HashMap<u32, One>,
    after: &HashMap<u32, One>,
    apart: Duration,
    machine: u64,
) -> Option<Usage> {
    if after.is_empty() {
        return None;
    }
    let total = |of: fn(&One) -> u64| after.values().map(of).sum::<u64>();
    let busy: u64 = after
        .iter()
        // One that started in between used all of its time in between.
        .map(|(pid, now)| {
            let then = before.get(pid).map_or(0, |b| b.cpu_ms);
            now.cpu_ms.saturating_sub(then)
        })
        .sum();
    // Windows counts all input and output together, network and pipes too.
    let disk = !cfg!(windows);
    Some(Usage {
        cpu_percent: busy as f64 * 100.0 / apart.as_millis().max(1) as f64,
        memory_bytes: total(|p| p.memory),
        memory_limit_bytes: machine,
        network_in_bytes: None,
        network_out_bytes: None,
        disk_read_bytes: disk.then(|| total(|p| p.disk_read)),
        disk_write_bytes: disk.then(|| total(|p| p.disk_write)),
    })
}

/// What everything `supervisor` started is using. Takes a second.
pub async fn usage(supervisor: u32) -> Option<Usage> {
    let watch = move || {
        let (began, before) = (std::time::Instant::now(), look(supervisor));
        std::thread::sleep(WATCHED);
        let (apart, after) = (began.elapsed(), look(supervisor));
        let mut system = System::new();
        system.refresh_memory_specifics(MemoryRefreshKind::nothing().with_ram());
        sum(&before, &after, apart, system.total_memory())
    };
    tokio::task::spawn_blocking(watch).await.ok()?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one(parent: u32, started: u64) -> One {
        One {
            parent,
            started,
            ..One::default()
        }
    }

    #[test]
    fn what_an_app_started_is_found_and_nothing_else() {
        let all = HashMap::from([
            (1, one(0, 1)),
            (10, one(1, 50)),
            (11, one(10, 50)),
            (12, one(11, 60)),
            // Older than 11: its parent had that number before.
            (13, one(11, 20)),
            (14, one(13, 90)),
            (20, one(1, 50)),
            // Its own parent, which must not go round for ever.
            (30, one(30, 1)),
        ]);
        let mut found = came_from(10, &all);
        found.sort();
        assert_eq!(found, [11, 12]);
        assert!(came_from(30, &all).is_empty());
        assert!(came_from(99, &all).is_empty());
    }

    #[test]
    fn two_looks_add_up() {
        let used = |cpu_ms, memory| One {
            cpu_ms,
            memory,
            disk_read: 3,
            disk_write: 4,
            ..One::default()
        };
        let before = HashMap::from([(1, used(500, 9)), (2, used(900, 9))]);
        // 2 has ended, and 3 is new.
        let after = HashMap::from([(1, used(1000, 10)), (3, used(250, 20))]);
        let got = sum(&before, &after, Duration::from_millis(500), 100).unwrap();
        assert_eq!(got.cpu_percent, 150.0);
        assert_eq!((got.memory_bytes, got.memory_limit_bytes), (30, 100));
        assert_eq!(got.network_in_bytes, None);
        let disk = (!cfg!(windows)).then_some((6, 8));
        assert_eq!(got.disk_read_bytes.zip(got.disk_write_bytes), disk);
        assert!(sum(&before, &HashMap::new(), WATCHED, 100).is_none());
    }

    #[tokio::test]
    async fn a_busy_grandchild_is_seen() {
        struct Ends(std::process::Child);
        impl Drop for Ends {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        // Ends by itself as well, in case only its parent is stopped.
        let (shell, flag, line) = if cfg!(windows) {
            let line = "cmd /c for /L %i in (1,1,3000000) do @rem";
            ("cmd", "/c", line)
        } else {
            let line = "(i=0; while [ $i -lt 9000000 ]; do i=$((i+1)); done); true";
            ("sh", "-c", line)
        };
        let mut start = std::process::Command::new(shell);
        let _busy = Ends(start.args([flag, line]).spawn().unwrap());
        let got = usage(std::process::id()).await.unwrap();
        assert!(got.cpu_percent > 15.0, "{got:?}");
        assert!(got.memory_bytes > 100_000, "{got:?}");
        assert!(got.memory_limit_bytes > got.memory_bytes, "{got:?}");
    }

    #[tokio::test]
    async fn a_process_that_is_not_there_uses_nothing() {
        assert!(usage(u32::MAX - 7).await.is_none());
    }
}
