//! Windows only: a job object, which stops everything a command started in
//! one step. `taskkill /T` is not enough, because it ends children before the
//! shell, which can then run its next step, and it cannot find a process whose
//! parent has already ended.

use std::{io, os::windows::io::RawHandle};
use windows_sys::Win32::{
    Foundation::{CloseHandle, HANDLE},
    System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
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
        Job::new(process, false)
    }

    /// As `holding`, and everything in the job is stopped when this value is
    /// dropped, or when this program ends for any reason, even killed outright.
    pub fn owning(process: RawHandle) -> io::Result<Job> {
        Job::new(process, true)
    }

    fn new(process: RawHandle, kill_on_close: bool) -> io::Result<Job> {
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

impl Drop for Job {
    fn drop(&mut self) {
        // SAFETY: `self.0` is a live job handle owned by this value, and it is
        // not used after this.
        unsafe { CloseHandle(self.0) };
    }
}
