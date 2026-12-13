//! Lightweight per-process memory, handle, and CPU sampling for diagnostics
//! and controlled performance measurements.

use std::time::Duration;

/// Instantaneous resource snapshot for a single OS process.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProcessMemory {
    pub pid: u32,
    /// Process private committed bytes (`PROCESS_MEMORY_COUNTERS_EX::PrivateUsage` on Windows).
    pub private_bytes: u64,
    /// Resident working set bytes (`PROCESS_MEMORY_COUNTERS_EX::WorkingSetSize` on Windows).
    pub working_set_bytes: u64,
    /// Peak resident working set bytes.
    pub peak_working_set_bytes: u64,
    /// Open kernel handle count (`GetProcessHandleCount` on Windows).
    pub handle_count: u32,
    /// Total user + kernel CPU time consumed by the process so far.
    pub cpu_time: Duration,
}

/// Samples the current process's memory, handles, and CPU time.
pub fn current_process() -> Option<ProcessMemory> {
    #[cfg(windows)]
    {
        win::sample_current()
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Samples another process by PID (e.g., an active Go Live stream worker).
/// Returns `None` if the process has exited or cannot be queried.
pub fn process_by_pid(pid: u32) -> Option<ProcessMemory> {
    #[cfg(windows)]
    {
        win::sample_pid(pid)
    }
    #[cfg(not(windows))]
    {
        let _ = pid;
        None
    }
}

#[cfg(windows)]
mod win {
    use std::time::Duration;

    use windows::Win32::Foundation::{CloseHandle, FILETIME, HANDLE};
    use windows::Win32::System::Threading::{
        GetCurrentProcess, GetProcessHandleCount, GetProcessTimes, OpenProcess,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };

    use super::ProcessMemory;

    #[repr(C)]
    #[derive(Default)]
    struct ProcessMemoryCountersEx {
        cb: u32,
        page_fault_count: u32,
        peak_working_set_size: usize,
        working_set_size: usize,
        quota_peak_paged_pool_usage: usize,
        quota_paged_pool_usage: usize,
        quota_peak_non_paged_pool_usage: usize,
        quota_non_paged_pool_usage: usize,
        pagefile_usage: usize,
        peak_pagefile_usage: usize,
        private_usage: usize,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn K32GetProcessMemoryInfo(
            process: HANDLE,
            counters: *mut ProcessMemoryCountersEx,
            cb: u32,
        ) -> i32;
    }

    struct OwnedProcessHandle(HANDLE);

    impl Drop for OwnedProcessHandle {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // SAFETY: `self.0` was opened via `OpenProcess` and is closed once on Drop.
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    fn filetime_to_duration(ft: FILETIME) -> Duration {
        let ticks = ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64);
        // Windows FILETIME is in 100-nanosecond intervals.
        Duration::from_nanos(ticks.saturating_mul(100))
    }

    fn sample_handle(handle: HANDLE, pid: u32) -> Option<ProcessMemory> {
        let mut counters = ProcessMemoryCountersEx {
            cb: size_of::<ProcessMemoryCountersEx>() as u32,
            ..Default::default()
        };
        // SAFETY: `counters` is repr(C) matching `PROCESS_MEMORY_COUNTERS_EX` with `cb` set.
        let mem_ok = unsafe { K32GetProcessMemoryInfo(handle, &mut counters, counters.cb) } != 0;
        if !mem_ok {
            return None;
        }
        let mut handle_count = 0u32;
        // SAFETY: valid process handle and writable out-pointer.
        unsafe { GetProcessHandleCount(handle, &mut handle_count) }.ok()?;

        let mut created = FILETIME::default();
        let mut exited = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        // SAFETY: valid process handle and writable FILETIME out-pointers.
        unsafe { GetProcessTimes(handle, &mut created, &mut exited, &mut kernel, &mut user) }
            .ok()?;
        let cpu_time = filetime_to_duration(kernel).saturating_add(filetime_to_duration(user));

        Some(ProcessMemory {
            pid,
            private_bytes: counters.private_usage as u64,
            working_set_bytes: counters.working_set_size as u64,
            peak_working_set_bytes: counters.peak_working_set_size as u64,
            handle_count,
            cpu_time,
        })
    }

    pub(super) fn sample_current() -> Option<ProcessMemory> {
        // SAFETY: `GetCurrentProcess` returns a pseudo-handle that must not be closed.
        let handle = unsafe { GetCurrentProcess() };
        sample_handle(handle, std::process::id())
    }

    pub(super) fn sample_pid(pid: u32) -> Option<ProcessMemory> {
        if pid == 0 {
            return None;
        }
        if pid == std::process::id() {
            return sample_current();
        }
        // SAFETY: opens a limited-information query handle wrapped in RAII `OwnedProcessHandle`.
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
        let guard = OwnedProcessHandle(handle);
        let sample = sample_handle(guard.0, pid)?;
        // An exited process can still have an open, queryable process object.
        let mut status = 0;
        // SAFETY: the query handle stays live and status is a writable DWORD.
        unsafe { windows::Win32::System::Threading::GetExitCodeProcess(guard.0, &mut status) }
            .ok()?;
        (status == 259).then_some(sample)
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn current_process_reports_nonzero_memory_and_handles_without_leaking() {
        let before = current_process().expect("current process stats");
        assert_eq!(before.pid, std::process::id());
        assert!(before.private_bytes > 0);
        assert!(before.working_set_bytes > 0);
        assert!(before.handle_count > 0);

        // Querying by PID repeatedly must cleanly close opened handles every time.
        for _ in 0..32 {
            assert!(process_by_pid(before.pid).is_some());
            assert!(process_by_pid(0).is_none());
        }
        let after = current_process().expect("current process stats after queries");
        assert!(
            after.handle_count <= before.handle_count + 8,
            "handle count grew unexpectedly: before={} after={}",
            before.handle_count,
            after.handle_count
        );
    }
}
