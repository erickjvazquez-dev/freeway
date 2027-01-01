//! Windows only: a job object, which stops everything a command started in
//! one step. `taskkill /T` is not enough, because it ends children before the
//! shell, which can then run its next step, and it cannot find a process whose
//! parent has already ended.

use super::limits::Limits;
use std::{io, os::windows::io::RawHandle};
use windows_sys::Win32::{
    Foundation::{CloseHandle, HANDLE},
    System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectCpuRateControlInformation,
        JobObjectExtendedLimitInformation, SetInformationJobObject, TerminateJobObject,
        JOBOBJECT_CPU_RATE_CONTROL_INFORMATION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_CPU_RATE_CONTROL_ENABLE, JOB_OBJECT_CPU_RATE_CONTROL_HARD_CAP,
        JOB_OBJECT_LIMIT_JOB_MEMORY, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    },
};

/// A job object, owned by this value. Dropping it closes the handle. For a job
/// made with `holding` that stops nothing: a command that ends normally keeps
/// what it left running. For one made with `owning` it stops everything in it.
pub struct Job(HANDLE);

// SAFETY: a job handle is not tied to the thread that made it, and the kernel
// synchronises what is done with it, so it may be moved to another thread.
unsafe impl Send for Job {}
// SAFETY: the only use through `&Job` is `TerminateJobObject`, which any number
// of threads may call on the same handle at once.
unsafe impl Sync for Job {}

impl Job {
    /// A new job holding this process, and with it everything the process
    /// starts from now on. `process` must be a live process handle.
    pub fn holding(process: RawHandle) -> io::Result<Job> {
        Job::new(process, false, Limits::default())
    }

    /// As `holding`, and everything in the job is stopped when this value is
    /// dropped, or when this program ends for any reason, even killed outright.
    pub fn owning(process: RawHandle) -> io::Result<Job> {
        Job::new(process, true, Limits::default())
    }

    /// As `owning`, and everything in the job together stays within `limits`.
    /// Memory counts when a program reserves it, and it is refused more.
    pub fn limited(process: RawHandle, limits: Limits) -> io::Result<Job> {
        Job::new(process, true, limits)
    }

    fn new(process: RawHandle, kill_on_close: bool, limits: Limits) -> io::Result<Job> {
        // SAFETY: both pointers may be null: default security and no name.
        let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        // Owned from here, so the handle is closed on every way out.
        let job = Job(handle);
        if kill_on_close {
            // Set before the process is assigned, so it is never in the job
            // without the limit.
            // SAFETY: the structure is plain data for which all-zero is a
            // valid value.
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            if let Some(mb) = limits.memory_mb {
                info.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_JOB_MEMORY;
                info.JobMemoryLimit = (mb as usize) << 20;
            }
            // SAFETY: `job.0` is a live job handle owned by `job`, and the
            // pointer is to a live, correctly sized value of the type that
            // this information class expects.
            let set = unsafe {
                SetInformationJobObject(
                    job.0,
                    JobObjectExtendedLimitInformation,
                    std::ptr::from_ref(&info).cast(),
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
            };
            if set == 0 {
                return Err(io::Error::last_os_error());
            }
        }
        if let Some(milli) = limits.cpu_milli {
            let cores = std::thread::available_parallelism().map_or(1, usize::from);
            // SAFETY: as above, all-zero is a valid value.
            let mut info: JOBOBJECT_CPU_RATE_CONTROL_INFORMATION = unsafe { std::mem::zeroed() };
            info.ControlFlags =
                JOB_OBJECT_CPU_RATE_CONTROL_ENABLE | JOB_OBJECT_CPU_RATE_CONTROL_HARD_CAP;
            info.Anonymous.CpuRate = rate(milli, cores);
            // SAFETY: as above, with the type this information class expects.
            let set = unsafe {
                SetInformationJobObject(
                    job.0,
                    JobObjectCpuRateControlInformation,
                    std::ptr::from_ref(&info).cast(),
                    std::mem::size_of::<JOBOBJECT_CPU_RATE_CONTROL_INFORMATION>() as u32,
                )
            };
            if set == 0 {
                return Err(io::Error::last_os_error());
            }
        }
        // SAFETY: `job.0` is a live job handle owned by `job`, and `process` is
        // a live process handle borrowed from a `Child` the caller still holds.
        if unsafe { AssignProcessToJobObject(job.0, process) } == 0 {
            // Read before `job` is dropped, which could replace the error.
            return Err(io::Error::last_os_error());
        }
        Ok(job)
    }

    /// Stop every process in the job.
    pub fn stop(&self) {
        // SAFETY: `self.0` is a live job handle owned by this value.
        unsafe { TerminateJobObject(self.0, 1) };
    }
}

/// So many thousandths of a core as the system counts them: in hundredths of a
/// percent of all cores together, from 1 to 10000.
fn rate(milli: u32, cores: usize) -> u32 {
    (u64::from(milli) * 10 / cores.max(1) as u64).clamp(1, 10_000) as u32
}

impl Drop for Job {
    fn drop(&mut self) {
        // SAFETY: `self.0` is a live job handle owned by this value, and it is
        // not used after this.
        unsafe { CloseHandle(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::rate;

    #[test]
    fn a_share_of_a_core_is_a_share_of_all_of_them() {
        assert_eq!(rate(1000, 1), 10_000);
        assert_eq!(rate(500, 32), 156);
        assert_eq!(rate(10, 128), 1, "never nothing");
        assert_eq!(rate(64_000, 32), 10_000, "never more than there is");
    }
}
