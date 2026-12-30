//! Windows only: a job object, which stops everything a command started in
//! one step. `taskkill /T` is not enough, because it ends children before the
//! shell, which can then run its next step, and it cannot find a process whose
//! parent has already ended.

use std::{io, os::windows::io::RawHandle};
use windows_sys::Win32::{
    Foundation::{CloseHandle, HANDLE},
    System::JobObjects::{AssignProcessToJobObject, CreateJobObjectW, TerminateJobObject},
};

/// A job object, owned by this value. Dropping it closes the handle and stops
/// nothing: a command that ends normally keeps what it left running.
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
        // SAFETY: both pointers may be null: default security and no name.
        let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        // Owned from here, so the handle is closed on every way out.
        let job = Job(handle);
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
