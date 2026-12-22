//! Tracks whether the native window is minimized or completely covered by
//! another window on Windows 11 without ever hiding it from the taskbar or
//! Alt+Tab switcher. Once hidden/occluded for a short debounce, the UI pauses
//! motion and sheds CPU/GPU image and Skia caches until restored.

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::Duration,
};

use slint::{ComponentHandle, Model};

use super::{Adapter, YapfastWindow};

pub(super) const MINIMIZED_DEBOUNCE: Duration = Duration::from_millis(650);
const OCCLUSION_DEBOUNCE: Duration = Duration::from_millis(1_800);
#[cfg(any(windows, test))]
const OCCLUSION_ACTIVE_POLL_INTERVAL: Duration = Duration::from_millis(1_500);
#[cfg(any(windows, test))]
const OCCLUSION_LOW_MEMORY_POLL_INTERVAL: Duration = Duration::from_secs(4);
#[cfg(any(windows, test))]
const OCCLUSION_STREAM_LOW_MEMORY_POLL_INTERVAL: Duration = Duration::from_millis(250);
#[cfg(windows)]
const MEMORY_RELEASE_RETRY: Duration = Duration::from_millis(800);
#[cfg(windows)]
const POST_PAUSE_PURGE_DELAY: Duration = Duration::from_millis(150);
#[cfg(windows)]
const OCCLUDED_MEMORY_RELEASE_DELAY: Duration = Duration::from_millis(220);
#[cfg(windows)]
const OCCLUDED_STREAM_MEMORY_RELEASE_DELAY: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Hidden {
    Minimized,
    Occluded,
}

impl Hidden {
    const fn debounce(self) -> Duration {
        match self {
            Self::Minimized => MINIMIZED_DEBOUNCE,
            Self::Occluded => OCCLUSION_DEBOUNCE,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Phase {
    #[default]
    Active,
    Debouncing,
    LowMemory,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Transition {
    None,
    StartDebounce,
    CancelDebounce,
    EnterLowMemory,
    Restore,
}

thread_local! {
    static OCCLUDED_HINT: Cell<bool> = const { Cell::new(false) };
}

pub(super) fn set_occluded_hint(occluded: bool) {
    OCCLUDED_HINT.set(occluded);
}

/// Computes the next transition when live visibility (`hidden_now`) changes.
pub(super) const fn evaluate_transition(phase: Phase, hidden_now: bool) -> Transition {
    match (phase, hidden_now) {
        (Phase::Active, true) => Transition::StartDebounce,
        (Phase::Debouncing, false) => Transition::CancelDebounce,
        (Phase::LowMemory, false) => Transition::Restore,
        (Phase::Active, false) | (Phase::Debouncing, true) | (Phase::LowMemory, true) => {
            Transition::None
        }
    }
}

/// Computes the transition when the visibility debounce expires.
pub(super) const fn evaluate_debounce_expiry(phase: Phase, hidden_now: bool) -> Transition {
    match (phase, hidden_now) {
        (Phase::Debouncing, true) => Transition::EnterLowMemory,
        (Phase::Debouncing, false) => Transition::CancelDebounce,
        (Phase::Active, _) | (Phase::LowMemory, _) => Transition::None,
    }
}

/// Chooses whether Windows occlusion polling should run, and at what cadence.
/// Polls every 1.5s while unfocused and active/debouncing so occlusion triggers
/// promptly, and relaxes to 4s once already in low-memory mode to minimize
/// steady-state Win32 DWM/Z-order wakeups (except while a live stream is active,
/// where 250ms polling recovers promptly after transient screenshot overlays
/// close without immediately returning focus).
#[cfg(any(windows, test))]
const fn occlusion_poll_interval(
    focused: bool,
    has_window: bool,
    minimized: bool,
    phase: Phase,
    active_stream: bool,
) -> Option<Duration> {
    if focused || !has_window || minimized {
        return None;
    }
    Some(match phase {
        Phase::LowMemory if active_stream => OCCLUSION_STREAM_LOW_MEMORY_POLL_INTERVAL,
        Phase::LowMemory => OCCLUSION_LOW_MEMORY_POLL_INTERVAL,
        Phase::Active | Phase::Debouncing => OCCLUSION_ACTIVE_POLL_INTERVAL,
    })
}

#[derive(Default)]
pub(super) struct Tracker {
    phase: Phase,
    debounce: slint::Timer,
    debouncing: Option<Hidden>,
    deferred_refresh: bool,
    #[cfg(windows)]
    poll: slint::Timer,
    #[cfg(windows)]
    poll_interval: Option<Duration>,
    #[cfg(windows)]
    purge_settle: slint::Timer,
    #[cfg(windows)]
    memory_release: Option<(
        std::sync::Arc<()>,
        yapfast_core::runtime::BackgroundTask<()>,
    )>,
    #[cfg(test)]
    test_hidden: Option<Option<Hidden>>,
}

impl Tracker {
    #[cfg(test)]
    pub(super) fn phase(&self) -> Phase {
        self.phase
    }

    pub(super) fn is_low_memory(&self) -> bool {
        self.phase == Phase::LowMemory
    }

    pub(super) fn mark_deferred_refresh(&mut self) {
        self.deferred_refresh = true;
    }

    pub(super) fn take_deferred_refresh(&mut self) -> bool {
        std::mem::replace(&mut self.deferred_refresh, false)
    }

    pub(super) fn stop_timers(&mut self) {
        self.debounce.stop();
        self.debouncing = None;
        self.deferred_refresh = false;
        self.phase = Phase::Active;
        #[cfg(windows)]
        {
            self.poll.stop();
            self.poll_interval = None;
            self.purge_settle.stop();
            self.memory_release = None;
        }
    }

    #[cfg(windows)]
    pub(super) fn schedule_memory_release(
        &mut self,
        runtime: &yapfast_core::runtime::BackgroundRuntime,
        delay: Duration,
    ) {
        let ticket = std::sync::Arc::new(());
        let pending = std::sync::Arc::downgrade(&ticket);
        let task = runtime.spawn(async move {
            for wait in [delay, MEMORY_RELEASE_RETRY] {
                if !wait.is_zero() {
                    tokio::time::sleep(wait).await;
                }
                if pending.strong_count() == 0 {
                    break;
                }
                // A blocking job can outlive its async parent if the window reopens.
                let pending = pending.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    super::shell::release_memory(|| pending.strong_count() != 0);
                })
                .await;
            }
        });
        self.memory_release = Some((ticket, task));
    }

    #[cfg(test)]
    pub(super) fn set_test_hidden(&mut self, hidden: Option<Hidden>) {
        self.test_hidden = Some(hidden);
    }

    fn hidden_now(&self, window: &YapfastWindow, focused: bool) -> Option<Hidden> {
        #[cfg(test)]
        if let Some(hidden) = self.test_hidden {
            return hidden;
        }
        if is_minimized(window) {
            return Some(Hidden::Minimized);
        }
        if focused {
            return None;
        }
        let hint = OCCLUDED_HINT.get();
        #[cfg(windows)]
        if let Some(hidden) = win32::is_window_occluded(window, hint) {
            return hidden.then_some(Hidden::Occluded);
        }
        hint.then_some(Hidden::Occluded)
    }
}

fn is_minimized(window: &YapfastWindow) -> bool {
    if window.window().is_minimized() {
        return true;
    }
    #[cfg(windows)]
    return win32::is_minimized(window);
    #[cfg(not(windows))]
    false
}

#[cfg(any(windows, test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct RectPx {
    pub(super) left: i32,
    pub(super) top: i32,
    pub(super) right: i32,
    pub(super) bottom: i32,
}

#[cfg(any(windows, test))]
impl RectPx {
    pub(super) const fn is_valid(self) -> bool {
        self.right > self.left && self.bottom > self.top
    }

    pub(super) const fn intersect(self, other: Self) -> Self {
        Self {
            left: if self.left > other.left {
                self.left
            } else {
                other.left
            },
            top: if self.top > other.top {
                self.top
            } else {
                other.top
            },
            right: if self.right < other.right {
                self.right
            } else {
                other.right
            },
            bottom: if self.bottom < other.bottom {
                self.bottom
            } else {
                other.bottom
            },
        }
    }

    /// True if `cover` covers `self` on every edge within a 2px invisible border tolerance.
    pub(super) const fn is_covered_by(self, cover: Self) -> bool {
        self.is_valid()
            && cover.is_valid()
            && cover.left <= self.left + 2
            && cover.top <= self.top + 2
            && cover.right >= self.right - 2
            && cover.bottom >= self.bottom - 2
    }
}

/// Clips a maximized window's invisible Win32 overhang (e.g. `-8px` resize
/// borders and the strip behind the taskbar) to its monitor work area without
/// clipping non-maximized windows that may span across monitors.
#[cfg(any(windows, test))]
pub(super) const fn normalize_window_rect(
    raw: RectPx,
    maximized: bool,
    work_area: Option<RectPx>,
) -> RectPx {
    if !maximized {
        return raw;
    }
    let Some(work) = work_area else {
        return raw;
    };
    let clipped = raw.intersect(work);
    if clipped.is_valid() { clipped } else { raw }
}

#[cfg(windows)]
mod win32 {
    use super::RectPx;
    use slint::ComponentHandle;
    use windows_sys::Win32::{
        Foundation::{HWND, RECT, S_OK},
        Graphics::Gdi::{
            GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
        },
        UI::{
            Shell::{
                QUNS_ACCEPTS_NOTIFICATIONS, QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN,
                SHQueryUserNotificationState,
            },
            WindowsAndMessaging::{
                GW_HWNDPREV, GW_OWNER, GWL_EXSTYLE, GetForegroundWindow,
                GetLayeredWindowAttributes, GetWindow, GetWindowLongW, GetWindowRect,
                GetWindowTextLengthW, IsIconic, IsWindowVisible, IsZoomed, LWA_ALPHA, LWA_COLORKEY,
                WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT,
            },
        },
    };

    const DWMWA_EXTENDED_FRAME_BOUNDS: u32 = 9;
    const DWMWA_CLOAKED: u32 = 14;

    #[link(name = "dwmapi")]
    unsafe extern "system" {
        fn DwmGetWindowAttribute(
            hwnd: HWND,
            dwattribute: u32,
            pvattribute: *mut std::ffi::c_void,
            cbattribute: u32,
        ) -> i32;
    }

    unsafe fn is_cloaked(hwnd: HWND) -> bool {
        let mut cloaked: u32 = 0;
        // SAFETY: caller provides a valid Win32 HWND and `cloaked` is a valid `u32` out buffer.
        let hr = unsafe {
            DwmGetWindowAttribute(
                hwnd,
                DWMWA_CLOAKED,
                (&mut cloaked as *mut u32).cast(),
                std::mem::size_of::<u32>() as u32,
            )
        };
        hr == S_OK && cloaked != 0
    }

    unsafe fn is_translucent_layered(hwnd: HWND, ex_style: u32) -> bool {
        if ex_style & WS_EX_LAYERED == 0 {
            return false;
        }
        let mut alpha: u8 = 255;
        let mut flags: u32 = 0;
        // SAFETY: caller provides a valid Win32 HWND and valid out pointers.
        let ok = unsafe {
            GetLayeredWindowAttributes(hwnd, std::ptr::null_mut(), &mut alpha, &mut flags)
        };
        if ok == 0 {
            // Per-pixel alpha (`UpdateLayeredWindow`) overlays may be transparent.
            return true;
        }
        if flags & LWA_COLORKEY != 0 {
            return true;
        }
        flags & LWA_ALPHA != 0 && alpha < 255
    }

    const MAX_Z_WALK: usize = 1024;

    const fn rect_from_win32(r: RECT) -> RectPx {
        RectPx {
            left: r.left,
            top: r.top,
            right: r.right,
            bottom: r.bottom,
        }
    }

    unsafe fn monitor_bounds(
        hwnd: HWND,
    ) -> (
        windows_sys::Win32::Graphics::Gdi::HMONITOR,
        Option<(RectPx, RectPx)>,
    ) {
        // SAFETY: caller provides a valid Win32 HWND.
        let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            rcMonitor: RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            },
            rcWork: RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            },
            dwFlags: 0,
        };
        // SAFETY: `info` has `cbSize` initialized to `size_of::<MONITORINFO>()`.
        let rects = if unsafe { GetMonitorInfoW(monitor, &mut info) } != 0 {
            Some((
                rect_from_win32(info.rcMonitor),
                rect_from_win32(info.rcWork),
            ))
        } else {
            None
        };
        (monitor, rects)
    }

    unsafe fn visible_window_rect(hwnd: HWND, work_area: Option<RectPx>) -> Option<(RectPx, bool)> {
        let mut raw = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        // SAFETY: caller provides a valid Win32 HWND and valid `RECT` out buffer.
        let hr = unsafe {
            DwmGetWindowAttribute(
                hwnd,
                DWMWA_EXTENDED_FRAME_BOUNDS,
                (&mut raw as *mut RECT).cast(),
                std::mem::size_of::<RECT>() as u32,
            )
        };
        let rect = if hr == S_OK && rect_from_win32(raw).is_valid() {
            rect_from_win32(raw)
        } else {
            // SAFETY: caller provides a valid Win32 HWND and valid `RECT` out buffer.
            if unsafe { GetWindowRect(hwnd, &mut raw) } == 0 {
                return None;
            }
            rect_from_win32(raw)
        };
        // SAFETY: caller provides a valid Win32 HWND.
        let maximized = unsafe { IsZoomed(hwnd) != 0 };
        let work = if maximized {
            work_area.or_else(|| unsafe { monitor_bounds(hwnd).1.map(|(_, work)| work) })
        } else {
            None
        };
        Some((
            super::normalize_window_rect(rect, maximized, work),
            maximized,
        ))
    }

    pub(super) fn has_native_window(window: &super::YapfastWindow) -> bool {
        hwnd_of(window).is_some()
    }

    pub(super) fn is_foreground(window: &super::YapfastWindow) -> Option<bool> {
        let hwnd = hwnd_of(window)?;
        // SAFETY: `GetForegroundWindow` has no preconditions.
        Some(unsafe { GetForegroundWindow() == hwnd })
    }

    pub(super) fn is_minimized(window: &super::YapfastWindow) -> bool {
        // SAFETY: `hwnd` is a live top-level Win32 window owned by this UI thread for `window`.
        hwnd_of(window).is_some_and(|hwnd| unsafe { IsIconic(hwnd) != 0 })
    }

    fn hwnd_of(window: &super::YapfastWindow) -> Option<HWND> {
        use slint::winit_030::{
            WinitWindowAccessor,
            winit::raw_window_handle::{HasWindowHandle, RawWindowHandle},
        };
        window
            .window()
            .with_winit_window(|winit| {
                let RawWindowHandle::Win32(handle) = winit.window_handle().ok()?.as_raw() else {
                    return None;
                };
                Some(handle.hwnd.get() as HWND)
            })
            .flatten()
    }

    pub(super) fn is_window_occluded(
        window: &super::YapfastWindow,
        occluded_hint: bool,
    ) -> Option<bool> {
        let hwnd = hwnd_of(window)?;
        // SAFETY: `hwnd` is a live top-level Win32 window owned by this UI thread for `window`.
        unsafe {
            if occluded_hint || is_cloaked(hwnd) {
                return Some(true);
            }

            let (our_monitor, monitor_bounds_opt) = monitor_bounds(hwnd);
            let monitor_rect = monitor_bounds_opt.map(|(monitor, _)| monitor);
            let work_rect = monitor_bounds_opt.map(|(_, work)| work);

            let Some((our_rect, our_maximized)) = visible_window_rect(hwnd, work_rect) else {
                return Some(false);
            };
            if !our_rect.is_valid() {
                return Some(true);
            }

            let fg = GetForegroundWindow();
            let mut state = QUNS_ACCEPTS_NOTIFICATIONS;
            if SHQueryUserNotificationState(&mut state) == S_OK
                && matches!(state, QUNS_RUNNING_D3D_FULL_SCREEN | QUNS_PRESENTATION_MODE)
                && !fg.is_null()
                && fg != hwnd
                && MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST) == our_monitor
                && (our_maximized
                    || monitor_rect.is_some_and(|monitor| our_rect.is_covered_by(monitor)))
            {
                return Some(true);
            }

            let mut cur = GetWindow(hwnd, GW_HWNDPREV);
            for _ in 0..MAX_Z_WALK {
                if cur.is_null() {
                    break;
                }
                let next = GetWindow(cur, GW_HWNDPREV);
                let prev = cur;
                cur = next;

                if IsWindowVisible(prev) == 0 || IsIconic(prev) != 0 || is_cloaked(prev) {
                    continue;
                }
                let ex_style = GetWindowLongW(prev, GWL_EXSTYLE) as u32;
                if ex_style & (WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE) != 0
                    || is_translucent_layered(prev, ex_style)
                {
                    continue;
                }
                let Some((other_rect, maximized)) = visible_window_rect(prev, None) else {
                    continue;
                };
                if !our_rect.is_covered_by(other_rect) {
                    continue;
                }

                let fills_monitor =
                    monitor_rect.is_some_and(|monitor| monitor.is_covered_by(other_rect));
                let has_title = GetWindowTextLengthW(prev) > 0;
                let fills_work_area =
                    has_title && work_rect.is_some_and(|work| work.is_covered_by(other_rect));
                let active_titled_cover =
                    !fg.is_null() && (prev == fg || GetWindow(fg, GW_OWNER) == prev) && has_title;
                if maximized || fills_monitor || fills_work_area || active_titled_cover {
                    return Some(true);
                }
            }

            Some(false)
        }
    }
}

impl Adapter {
    fn live_focused(window: &YapfastWindow) -> bool {
        #[cfg(windows)]
        {
            super::FOCUSED.get() && win32::is_foreground(window).unwrap_or(true)
        }
        #[cfg(not(windows))]
        {
            let _ = window;
            super::FOCUSED.get()
        }
    }

    /// Re-evaluates whether the window is minimized or occluded and arms or
    /// cancels low-memory mode accordingly.
    pub(super) fn refresh_visibility(&mut self, window: &YapfastWindow) {
        let focused = Self::live_focused(window);
        let hidden = self.visibility.hidden_now(window, focused);

        match evaluate_transition(self.visibility.phase, hidden.is_some()) {
            Transition::StartDebounce | Transition::None => {
                if self.visibility.phase != Phase::LowMemory
                    && let Some(reason) = hidden
                    && self.visibility.debouncing != hidden
                {
                    self.start_visibility_debounce(window, reason);
                }
            }
            Transition::CancelDebounce => {
                self.visibility.debounce.stop();
                self.visibility.debouncing = None;
                self.visibility.phase = Phase::Active;
            }
            Transition::EnterLowMemory => self.enter_low_memory(window),
            Transition::Restore => self.leave_low_memory(window),
        }
        self.sync_monitor(window, hidden.is_some());
        #[cfg(windows)]
        self.sync_visibility_poll(window, focused);
    }

    fn start_visibility_debounce(&mut self, window: &YapfastWindow, reason: Hidden) {
        self.visibility.phase = Phase::Debouncing;
        self.visibility.debouncing = Some(reason);
        let weak_adapter = self.weak.clone();
        let weak_window = window.as_weak();
        self.visibility.debounce.start(
            slint::TimerMode::SingleShot,
            reason.debounce(),
            move || {
                if let (Some(adapter), Some(window)) =
                    (weak_adapter.upgrade(), weak_window.upgrade())
                    && let Ok(mut adapter) = adapter.try_borrow_mut()
                {
                    adapter.finish_visibility_debounce(&window);
                }
            },
        );
    }

    pub(super) fn finish_visibility_debounce(&mut self, window: &YapfastWindow) {
        let focused = Self::live_focused(window);
        let hidden = self.visibility.hidden_now(window, focused);
        match evaluate_debounce_expiry(self.visibility.phase, hidden.is_some()) {
            Transition::EnterLowMemory => {
                if let Some(reason) = hidden
                    && self.visibility.debouncing != hidden
                {
                    self.start_visibility_debounce(window, reason);
                } else {
                    self.enter_low_memory(window);
                }
            }
            Transition::CancelDebounce => {
                self.visibility.debounce.stop();
                self.visibility.debouncing = None;
                self.visibility.phase = Phase::Active;
            }
            Transition::None | Transition::StartDebounce | Transition::Restore => {}
        }
        #[cfg(windows)]
        self.sync_visibility_poll(window, focused);
    }

    fn sync_stream_visibility(&self, window: &YapfastWindow, hidden: bool) {
        if window.get_stream_surface_hidden() != hidden {
            window.set_stream_surface_hidden(hidden);
        }
        if hidden
            && self.popout.active_target() != Some("__local__")
            && let Some(sharing) = self.app.state.voice.sharing.as_ref()
        {
            sharing.frames.set_preview_visible(false);
        }
    }

    #[cfg(windows)]
    fn sync_visibility_poll(&mut self, window: &YapfastWindow, focused: bool) {
        let active_stream = self.app.state.voice.active()
            && (!self.app.state.voice.watching.is_empty()
                || self.app.state.voice.sharing.is_some());
        let desired = occlusion_poll_interval(
            focused,
            win32::has_native_window(window),
            is_minimized(window),
            self.visibility.phase,
            active_stream,
        );
        let Some(interval) = desired else {
            self.visibility.poll.stop();
            self.visibility.poll_interval = None;
            return;
        };
        if self.visibility.poll.running() && self.visibility.poll_interval == Some(interval) {
            return;
        }
        self.visibility.poll_interval = Some(interval);
        let weak_adapter = self.weak.clone();
        let weak_window = window.as_weak();
        self.visibility
            .poll
            .start(slint::TimerMode::Repeated, interval, move || {
                let (Some(adapter), Some(window)) = (weak_adapter.upgrade(), weak_window.upgrade())
                else {
                    return;
                };
                if let Ok(mut adapter) = adapter.try_borrow_mut() {
                    adapter.refresh_visibility(&window);
                }
            });
    }

    pub(super) fn clear_presented_frames(&self, window: &YapfastWindow) {
        window.set_watch_frame(slint::Image::default());
        window.set_share_frame(slint::Image::default());
        window.set_camera_preview(slint::Image::default());
        for frames in [&self.models.stream_frames, &self.models.participant_frames] {
            for row in 0..frames.row_count() {
                if frames
                    .row_data(row)
                    .is_some_and(|frame| frame.size().width > 0)
                {
                    frames.set_row_data(row, slint::Image::default());
                }
            }
        }
        self.stream_refresh_needed.set(true);
    }

    fn enter_low_memory(&mut self, window: &YapfastWindow) {
        let reason = self.visibility.debouncing;
        self.visibility.debounce.stop();
        self.visibility.debouncing = None;
        self.visibility.phase = Phase::LowMemory;
        super::SURFACE_PAUSED.set(true);
        self.sync_stream_visibility(window, true);
        super::show_motion(window);

        self.animations.purge_decoded();
        self.activity_clock.stop();
        self.call_timer.pause();
        self.pictures_due.stop();
        self.emoji_due.stop();
        self.picker_due.stop();
        self.idle_trim_due.stop();
        self.sync_monitor(window, true);
        #[cfg(windows)]
        self.media_heap_due.stop();

        self.app.trim_offscreen_pictures(true);
        let state_pictures = &self.app.state.pictures;
        self.pictures
            .retain(|url, _| state_pictures.contains_key(url));
        if self.pictures.capacity() > self.pictures.len().saturating_mul(2) + 64 {
            self.pictures.shrink_to_fit();
        }
        super::pictures::sweep_now(true);
        super::pictures::purge_previews();
        crate::custom_emoji::forget_images();
        crate::emoji_text::forget_cards();
        crate::twemoji::forget();

        self.clear_presented_frames(window);
        self.release_invisible_video_demand();
        self.stop_camera_test(Some(window), self.camera_test_wanted);
        window.window().purge_caches();

        #[cfg(windows)]
        {
            // Changing `Motion.surface_paused` or clearing presented frames can
            // queue one final redraw on a non-minimized occluded window. Purge
            // Skia's CPU/GPU caches once that redraw settles, without touching
            // any Slint properties, then release heap & working-set pages.
            let weak_adapter = self.weak.clone();
            let weak_window = window.as_weak();
            self.visibility.purge_settle.start(
                slint::TimerMode::SingleShot,
                POST_PAUSE_PURGE_DELAY,
                move || {
                    let (Some(adapter), Some(window)) =
                        (weak_adapter.upgrade(), weak_window.upgrade())
                    else {
                        return;
                    };
                    if adapter.borrow().visibility.is_low_memory() {
                        window.window().purge_caches();
                    }
                },
            );
            let active_stream = self.app.state.voice.active()
                && (!self.app.state.voice.watching.is_empty()
                    || self.app.state.voice.sharing.is_some());
            let release_delay = match reason {
                Some(Hidden::Minimized) => Duration::ZERO,
                _ if active_stream => OCCLUDED_STREAM_MEMORY_RELEASE_DELAY,
                _ => OCCLUDED_MEMORY_RELEASE_DELAY,
            };
            self.visibility
                .schedule_memory_release(&self.runtime, release_delay);
        }
        tracing::info!(?reason, "entered low-memory visibility mode");
    }

    fn leave_low_memory(&mut self, window: &YapfastWindow) {
        self.visibility.debounce.stop();
        let was_low_memory = self.visibility.phase == Phase::LowMemory;
        self.visibility.debouncing = None;
        self.visibility.phase = Phase::Active;
        super::SURFACE_PAUSED.set(false);
        self.sync_stream_visibility(window, false);
        super::show_motion(window);
        if !was_low_memory {
            return;
        }
        #[cfg(windows)]
        {
            self.visibility.purge_settle.stop();
            self.visibility.memory_release = None;
        }
        // Wake hidden watched streams immediately (signaling the Windows wake event
        // so stream_worker republishes cached static frames in <1 ms) and refill any
        // already-available SHM frames synchronously before refresh/redraw.
        self.wake_and_refill_watched_streams(window);
        self.sync_monitor(window, false);
        self.call_timer.resume(window);
        self.sync_voice_occupancy_timers(window);
        super::games::sync_media_player(self, window);
        super::pictures::refresh_avatar_sources(&self.app.state);
        self.app.state.picture_changes += 1;
        self.avatar_sources_version = self.app.state.picture_changes;
        window
            .global::<super::PictureStore>()
            .set_revision(self.app.state.picture_changes as i32);
        self.pictures_seen = self.app.state.picture_changes;
        if self.visibility.take_deferred_refresh() {
            self.refresh(window);
            self.open_pending_link(window);
        } else {
            self.tick_activities(window);
            self.show_emoji_animations(window);
            if self.models.emoji_rows.row_count() > 0 {
                super::callbacks::want_shown_animations(self, window);
            }
            self.show_stage(window);
        }
        self.video_placement_epoch
            .set(self.video_placement_epoch.get().wrapping_add(1));
        self.stream_refresh_needed.set(true);
        if self.camera_test_wanted
            && self.camera_test.is_none()
            && self.camera_test_opening.is_none()
            && window.get_settings_open()
        {
            super::callbacks::start_camera_test(self, window);
        }
        self.sync_high_res_timer();
        let weak_window = window.as_weak();
        slint::Timer::single_shot(Duration::ZERO, move || {
            if !super::SURFACE_PAUSED.get()
                && let Some(window) = weak_window.upgrade()
            {
                window.invoke_stream_tick();
            }
        });
        window.window().request_redraw();
        tracing::info!("restored active visibility mode");
    }

    /// Signals every active watched stream's SHM visibility flag immediately on
    /// restore and repopulates any non-deferred latest frame synchronously so
    /// multi-second occlusion returns straight to video without a spinner flash.
    fn wake_and_refill_watched_streams(&self, window: &YapfastWindow) {
        use slint::Model;
        let voice = &self.app.state.voice;
        if !voice.active() || voice.watching.is_empty() {
            return;
        }
        let watch_user = window.get_watch_user();
        let stream_frames = &self.models.stream_frames;
        let mut rgba_scratch = Vec::new();
        let mut pool = super::callbacks::FramePool::new();
        for watching in &voice.watching {
            let Some(frames) = watching.frames.as_ref() else {
                continue;
            };
            frames.set_watch_visible(true);
            let mut filled: Option<slint::Image> = None;
            frames.current_stream(|w, h, pixels, pic| {
                let (img, _) = pool.fill(w, h, pixels, pic, None, &mut rgba_scratch);
                filled = Some(img);
                Some(())
            });
            if let Some(img) = filled {
                if let Some(pos) = voice
                    .participants
                    .iter()
                    .position(|p| p.id == watching.user)
                    && pos < stream_frames.row_count()
                {
                    stream_frames.set_row_data(pos, img.clone());
                }
                if watch_user.as_str() == watching.user.as_str() {
                    window.set_watch_frame(img);
                }
            }
        }
    }
}

/// Schedules a zero-delay visibility refresh if a `WindowEvent` arrives while
/// `Adapter` is temporarily borrowed.
pub(super) fn refresh_visibility_soon(adapter: &Rc<RefCell<Adapter>>, window: &YapfastWindow) {
    if let Ok(mut guard) = adapter.try_borrow_mut() {
        guard.refresh_visibility(window);
        return;
    }
    let weak_adapter = Rc::downgrade(adapter);
    let weak_window = window.as_weak();
    slint::Timer::single_shot(Duration::ZERO, move || {
        let (Some(adapter), Some(window)) = (weak_adapter.upgrade(), weak_window.upgrade()) else {
            return;
        };
        if let Ok(mut guard) = adapter.try_borrow_mut() {
            guard.refresh_visibility(&window);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use yapfast_core::runtime::BackgroundRuntime;

    #[test]
    fn rect_coverage_respects_border_tolerance_and_rejects_partial_overlap() {
        let target = RectPx {
            left: 100,
            top: 80,
            right: 1100,
            bottom: 800,
        };
        let exact = target;
        let bordered = RectPx {
            left: 102,
            top: 82,
            right: 1098,
            bottom: 798,
        };
        let side_by_side = RectPx {
            left: 600,
            top: 0,
            right: 1920,
            bottom: 1040,
        };
        let invalid = RectPx {
            left: 100,
            top: 80,
            right: 100,
            bottom: 800,
        };
        assert!(target.is_covered_by(exact));
        assert!(target.is_covered_by(bordered));
        assert!(!target.is_covered_by(side_by_side));
        assert!(!invalid.is_covered_by(exact));
    }

    #[test]
    fn visibility_transition_debounces_cancels_before_expiry_and_restores() {
        assert_eq!(evaluate_transition(Phase::Active, false), Transition::None);
        assert_eq!(
            evaluate_transition(Phase::Active, true),
            Transition::StartDebounce
        );
        assert_eq!(
            evaluate_transition(Phase::Debouncing, true),
            Transition::None
        );
        assert_eq!(
            evaluate_transition(Phase::Debouncing, false),
            Transition::CancelDebounce
        );
        assert_eq!(
            evaluate_debounce_expiry(Phase::Debouncing, true),
            Transition::EnterLowMemory
        );
        assert_eq!(
            evaluate_debounce_expiry(Phase::Debouncing, false),
            Transition::CancelDebounce
        );
        assert_eq!(
            evaluate_transition(Phase::LowMemory, true),
            Transition::None
        );
        assert_eq!(
            evaluate_transition(Phase::LowMemory, false),
            Transition::Restore
        );
    }

    #[test]
    fn adapter_visibility_enters_low_memory_pauses_motion_and_restores_smoothly() {
        i_slint_backend_testing::init_no_event_loop();
        let directory = tempfile::tempdir().unwrap();
        let window = super::super::YapfastWindow::new().unwrap();
        let adapter = super::super::Adapter::new(
            Arc::new(BackgroundRuntime::new().unwrap()),
            directory.path().into(),
            &window,
        )
        .unwrap();
        super::super::FOCUSED.set(false);
        super::super::SURFACE_PAUSED.set(false);
        super::super::ANIMATE.set(super::super::Animate::Always);
        super::super::show_motion(&window);
        assert!(!window.global::<super::super::Motion>().get_surface_paused());
        assert!(window.global::<super::super::Motion>().get_playing());

        {
            let mut guard = adapter.borrow_mut();
            guard.visibility.set_test_hidden(Some(Hidden::Occluded));
            guard.refresh_visibility(&window);
            assert_eq!(guard.visibility.phase(), Phase::Debouncing);
            assert_eq!(guard.visibility.debouncing, Some(Hidden::Occluded));
            assert!(!window.global::<super::super::Motion>().get_surface_paused());

            guard.visibility.set_test_hidden(None);
            guard.refresh_visibility(&window);
            assert_eq!(guard.visibility.phase(), Phase::Active);
            assert!(!window.global::<super::super::Motion>().get_surface_paused());

            guard.visibility.set_test_hidden(Some(Hidden::Occluded));
            guard.refresh_visibility(&window);
            guard.visibility.set_test_hidden(Some(Hidden::Minimized));
            guard.refresh_visibility(&window);
            assert_eq!(guard.visibility.debouncing, Some(Hidden::Minimized));
        }
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(649));
        assert_eq!(adapter.borrow().visibility.phase(), Phase::Debouncing);
        i_slint_backend_testing::mock_elapsed_time(Duration::from_millis(1));
        {
            let mut guard = adapter.borrow_mut();
            assert_eq!(guard.visibility.phase(), Phase::LowMemory);
            assert!(window.global::<super::super::Motion>().get_surface_paused());
            assert!(!window.global::<super::super::Motion>().get_playing());
            assert_eq!(super::super::pictures::preview_cache_stats(), (0, 0));

            // Restoring via Alt+Tab / taskbar wakes immediately.
            super::super::FOCUSED.set(true);
            guard.visibility.set_test_hidden(None);
            guard.refresh_visibility(&window);
            assert_eq!(guard.visibility.phase(), Phase::Active);
            assert!(!window.global::<super::super::Motion>().get_surface_paused());
            assert!(window.global::<super::super::Motion>().get_playing());
            assert!(
                guard.stream_refresh_needed.get(),
                "leaving low-memory mode must force active streams to re-read their latest frame"
            );
        }
        window.window().purge_caches();
        super::super::SURFACE_PAUSED.set(false);
    }

    #[test]
    fn occlusion_poll_adapts_interval_for_active_and_low_memory_phases() {
        assert_eq!(
            occlusion_poll_interval(true, true, false, Phase::Active, false),
            None
        );
        assert_eq!(
            occlusion_poll_interval(false, false, false, Phase::Active, false),
            None
        );
        assert_eq!(
            occlusion_poll_interval(false, true, true, Phase::Active, true),
            None
        );
        assert_eq!(
            occlusion_poll_interval(false, true, false, Phase::Active, false),
            Some(OCCLUSION_ACTIVE_POLL_INTERVAL)
        );
        assert_eq!(
            occlusion_poll_interval(false, true, false, Phase::Debouncing, true),
            Some(OCCLUSION_ACTIVE_POLL_INTERVAL)
        );
        assert_eq!(
            occlusion_poll_interval(false, true, false, Phase::LowMemory, false),
            Some(OCCLUSION_LOW_MEMORY_POLL_INTERVAL)
        );
        assert_eq!(
            occlusion_poll_interval(false, true, false, Phase::LowMemory, true),
            Some(OCCLUSION_STREAM_LOW_MEMORY_POLL_INTERVAL)
        );
        assert_eq!(Hidden::Occluded.debounce(), Duration::from_millis(1_800));
    }

    #[test]
    fn maximized_win32_overhang_is_covered_by_borderless_fullscreen_and_maximized_apps() {
        let mon1 = RectPx {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let work1 = RectPx {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1040,
        };
        let work2 = RectPx {
            left: 1920,
            top: 0,
            right: 3840,
            bottom: 1040,
        };
        // Maximized Win11 window reports -8px border overhang on every edge.
        let yapfast_max_raw = RectPx {
            left: -8,
            top: -8,
            right: 1928,
            bottom: 1048,
        };
        let yapfast_max = normalize_window_rect(yapfast_max_raw, true, Some(work1));
        assert_eq!(yapfast_max, work1);
        // Borderless fullscreen game (e.g. Dota 2) fills rcMonitor (0,0,1920,1080).
        assert!(yapfast_max.is_covered_by(mon1));
        // Another maximized desktop window (e.g. Firefox) covers rcWork (0,0,1920,1040).
        let firefox_max = normalize_window_rect(yapfast_max_raw, true, Some(work1));
        assert!(yapfast_max.is_covered_by(firefox_max));

        // Multi-monitor isolation: Yapfast maximized on monitor 2 is NOT covered by monitor 1 game.
        let yapfast_mon2 = normalize_window_rect(
            RectPx {
                left: 1912,
                top: -8,
                right: 3848,
                bottom: 1048,
            },
            true,
            Some(work2),
        );
        assert_eq!(yapfast_mon2, work2);
        assert!(!yapfast_mon2.is_covered_by(mon1));

        // Non-maximized window straddling two monitors is NOT clipped to monitor 1.
        let straddling = RectPx {
            left: 1500,
            top: 100,
            right: 2500,
            bottom: 900,
        };
        assert_eq!(
            normalize_window_rect(straddling, false, Some(work1)),
            straddling
        );
        assert!(!straddling.is_covered_by(mon1));
    }

    #[test]
    fn occluded_low_memory_defers_ui_updates_and_flushes_on_restore() {
        i_slint_backend_testing::init_no_event_loop();
        let directory = tempfile::tempdir().unwrap();
        let window = super::super::YapfastWindow::new().unwrap();
        let adapter = super::super::Adapter::new(
            Arc::new(BackgroundRuntime::new().unwrap()),
            directory.path().into(),
            &window,
        )
        .unwrap();
        super::super::FOCUSED.set(false);
        super::super::SURFACE_PAUSED.set(false);

        {
            let mut guard = adapter.borrow_mut();
            guard.time_call(&window, Some("discord:10:20"));
            assert_eq!(window.get_voice_time(), "0:00");
            guard.visibility.set_test_hidden(Some(Hidden::Occluded));
            guard.refresh_visibility(&window);
        }
        i_slint_backend_testing::mock_elapsed_time(OCCLUSION_DEBOUNCE);
        {
            let mut guard = adapter.borrow_mut();
            assert!(guard.visibility.is_low_memory());
            assert!(super::super::SURFACE_PAUSED.get());

            // Background update while occluded records deferred refresh without touching Slint UI.
            guard.app.state.notice = Some("Arrived while occluded".into());
            guard.defer_hidden_update(&window);
            assert!(guard.visibility.deferred_refresh);
            assert_eq!(window.get_notice(), "");

            // Leaving low-memory immediately flushes the deferred refresh.
            super::super::FOCUSED.set(true);
            guard.visibility.set_test_hidden(None);
            guard.refresh_visibility(&window);
            assert!(!guard.visibility.is_low_memory());
            assert!(!guard.visibility.deferred_refresh);
            assert_eq!(window.get_notice(), "Arrived while occluded");
        }
        window.window().purge_caches();
        super::super::SURFACE_PAUSED.set(false);
    }
}
