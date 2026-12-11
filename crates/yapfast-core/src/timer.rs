//! RAII guard for 1 ms Windows system timer resolution (`timeBeginPeriod(1)`).
//!
//! Without it, Windows defaults to a 15.625 ms clock tick, quantizing 60 FPS
//! UI/capture timers and RTP packet pacing to ~31.25 ms (~32 FPS). Holding this
//! guard during active video playback, screen sharing, or voice calls restores
//! sub-2 ms timer precision and always releases it via `timeEndPeriod(1)` on drop.

#[cfg(windows)]
mod winmm {
    pub const TIMERR_NOERROR: u32 = 0;

    #[link(name = "winmm")]
    unsafe extern "system" {
        pub fn timeBeginPeriod(uperiod: u32) -> u32;
        pub fn timeEndPeriod(uperiod: u32) -> u32;
    }
}

#[cfg(windows)]
mod kernel32 {
    pub const THREAD_PRIORITY_ABOVE_NORMAL: i32 = 1;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        pub fn GetCurrentThread() -> *mut core::ffi::c_void;
        pub fn SetThreadPriority(hthread: *mut core::ffi::c_void, npriority: i32) -> i32;
    }
}

/// Raises the calling thread to `THREAD_PRIORITY_ABOVE_NORMAL` on Windows so
/// active video decoding and YUV->RGBA conversion are not preempted by games
/// or background CPU bursts. No-op on non-Windows platforms.
pub fn boost_media_thread_priority() {
    #[cfg(windows)]
    // SAFETY: `GetCurrentThread()` returns a valid pseudo-handle for the
    // calling thread and `SetThreadPriority` fails gracefully if disallowed.
    unsafe {
        let _ = kernel32::SetThreadPriority(
            kernel32::GetCurrentThread(),
            kernel32::THREAD_PRIORITY_ABOVE_NORMAL,
        );
    }
}

/// Keeps Windows' multimedia timer resolution at 1 ms while alive.
/// On non-Windows platforms this is a zero-sized no-op.
#[derive(Debug)]
pub struct HighResTimerGuard {
    #[cfg(windows)]
    active: bool,
}

impl HighResTimerGuard {
    /// Requests 1 ms timer resolution on Windows and returns a guard that
    /// pairs it with `timeEndPeriod(1)` when dropped.
    pub fn acquire() -> Self {
        #[cfg(windows)]
        {
            // SAFETY: `timeBeginPeriod(1)` is thread-safe and matched in `Drop`
            // only when it succeeds (`TIMERR_NOERROR`).
            let active = unsafe { winmm::timeBeginPeriod(1) == winmm::TIMERR_NOERROR };
            Self { active }
        }
        #[cfg(not(windows))]
        {
            Self {}
        }
    }

    /// Whether the underlying OS accepted the high-resolution timer request.
    #[cfg(test)]
    pub fn is_active(&self) -> bool {
        #[cfg(windows)]
        {
            self.active
        }
        #[cfg(not(windows))]
        {
            false
        }
    }
}

impl Drop for HighResTimerGuard {
    fn drop(&mut self) {
        #[cfg(windows)]
        if self.active {
            // SAFETY: paired 1:1 with the successful `timeBeginPeriod(1)` in `acquire`.
            unsafe {
                winmm::timeEndPeriod(1);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn high_res_timer_guard_acquires_and_drops_cleanly() {
        let guard = HighResTimerGuard::acquire();
        #[cfg(windows)]
        assert!(guard.is_active());
        drop(guard);
    }
}
