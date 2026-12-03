//! Resource limits of the `--jq-worker` process.
//!
//! - **Windows:** the parent puts the worker in a Job Object before sending the job (the worker
//!   blocks on reading it first, so no query code runs unconfined): committed-memory limit,
//!   kill on job close (the worker dies with the parent), die on unhandled exception, at most
//!   one process (no children).
//! - **Linux:** the worker limits itself: `RLIMIT_DATA` (not `RLIMIT_AS`: malloc arenas and
//!   thread-stack reservations would trip it), no core dumps, `SIGKILL` when the parent dies.
//!   `RLIMIT_DATA` counts thread stacks at their full size, so the stacks of every jq thread
//!   are added to the limit: one 64 MiB thread for a node query, (threads + 1) × 8 MiB in the
//!   stream modes (15 threads: 256 + 128 + 32 = 416 MiB, not 256 + 15 × 64).
//! - **macOS:** `RLIMIT_DATA` is not enforced; the parent's watchdog (worker-reported RSS) is the
//!   limit there.

#[cfg(windows)]
pub use windows::JobGuard;

#[cfg(windows)]
mod windows {
    use std::io;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_ACTIVE_PROCESS,
        JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOB_OBJECT_LIMIT_PROCESS_MEMORY, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JobObjectExtendedLimitInformation, SetInformationJobObject,
    };

    /// Owns the job; closing it kills the worker (`KILL_ON_JOB_CLOSE`).
    pub struct JobGuard(HANDLE);

    // SAFETY: a job handle is a kernel object handle, usable from any thread.
    unsafe impl Send for JobGuard {}

    impl Drop for JobGuard {
        fn drop(&mut self) {
            // SAFETY: we own the handle and close it once.
            unsafe { CloseHandle(self.0) };
        }
    }

    impl JobGuard {
        /// Creates a job with the limits and assigns `child` to it.
        pub fn confine(child: &std::process::Child, memory: u64) -> io::Result<Self> {
            // SAFETY: plain Win32 calls with valid arguments; the handle is owned by the guard.
            unsafe {
                let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
                if job.is_null() {
                    return Err(io::Error::last_os_error());
                }
                let guard = Self(job);
                let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_PROCESS_MEMORY
                    | JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
                    | JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION
                    | JOB_OBJECT_LIMIT_ACTIVE_PROCESS;
                info.BasicLimitInformation.ActiveProcessLimit = 1;
                info.ProcessMemoryLimit = usize::try_from(memory).unwrap_or(usize::MAX);
                let ok = SetInformationJobObject(
                    job,
                    JobObjectExtendedLimitInformation,
                    (&raw const info).cast(),
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                );
                if ok == 0 {
                    return Err(io::Error::last_os_error());
                }
                if AssignProcessToJobObject(job, child.as_raw_handle() as HANDLE) == 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(guard)
            }
        }
    }
}

/// Applied by the worker to itself, before it runs any query code.
#[cfg(target_os = "linux")]
pub fn limit_self(memory: u64, stack: u64) -> std::io::Result<()> {
    let set = |res: libc::__rlimit_resource_t, v: u64| -> std::io::Result<()> {
        let lim = libc::rlimit {
            rlim_cur: v as libc::rlim_t,
            rlim_max: v as libc::rlim_t,
        };
        // SAFETY: setrlimit with a valid pointer to an initialized struct.
        if unsafe { libc::setrlimit(res, &lim) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    };
    set(libc::RLIMIT_CORE, 0)?;
    // jq thread stacks (`stack` = their sum) + room for the binary's own data and the helper
    // threads (stdin watch 64 KiB, progress 256 KiB, emitter 1 MiB).
    set(libc::RLIMIT_DATA, memory + stack + (32 << 20))?;
    // SAFETY: prctl(PR_SET_PDEATHSIG) takes a signal number; no pointers involved.
    if unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(all(unix, not(target_os = "linux")))]
pub fn limit_self(_memory: u64, _stack: u64) -> std::io::Result<()> {
    let lim = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: setrlimit with a valid pointer to an initialized struct.
    if unsafe { libc::setrlimit(libc::RLIMIT_CORE, &lim) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(windows)]
pub fn limit_self(_memory: u64, _stack: u64) -> std::io::Result<()> {
    Ok(()) // the parent's Job Object
}
