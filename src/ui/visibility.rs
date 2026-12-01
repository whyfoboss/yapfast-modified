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

/// Delay before entering low-memory mode after minimizing or losing visibility
/// so quick Alt+Tab glances or transient focus shifts do not churn caches.
pub(super) const LOW_MEMORY_DEBOUNCE: Duration = Duration::from_secs(4);

/// Interval between lightweight Win32 occlusion probes while unfocused.
#[cfg(any(windows, test))]
const OCCLUSION_POLL_INTERVAL: Duration = Duration::from_secs(2);
#[cfg(any(windows, test))]
const OCCLUSION_LOW_MEMORY_POLL_INTERVAL: Duration = Duration::from_secs(5);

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

/// Computes the transition when the 4-second debounce timer fires.
pub(super) const fn evaluate_debounce_expiry(phase: Phase, hidden_now: bool) -> Transition {
    match (phase, hidden_now) {
        (Phase::Debouncing, true) => Transition::EnterLowMemory,
        (Phase::Debouncing, false) => Transition::CancelDebounce,
        (Phase::Active, _) | (Phase::LowMemory, _) => Transition::None,
    }
}

/// Chooses whether Windows occlusion polling should run, and at what cadence.
#[cfg(any(windows, test))]
const fn occlusion_poll_interval(
    phase: Phase,
    focused: bool,
    has_window: bool,
    minimized: bool,
) -> Option<Duration> {
    if focused || !has_window || minimized {
        return None;
    }
    Some(match phase {
        Phase::LowMemory => OCCLUSION_LOW_MEMORY_POLL_INTERVAL,
        Phase::Active | Phase::Debouncing => OCCLUSION_POLL_INTERVAL,
    })
}

#[derive(Default)]
pub(super) struct Tracker {
    phase: Phase,
    debounce: slint::Timer,
    #[cfg(windows)]
    poll: slint::Timer,
    #[cfg(windows)]
    poll_interval: Option<Duration>,
    #[cfg(test)]
    test_hidden: Option<bool>,
}

impl Tracker {
    #[cfg(test)]
    pub(super) fn phase(&self) -> Phase {
        self.phase
    }

    pub(super) fn stop_timers(&mut self) {
        self.debounce.stop();
        #[cfg(windows)]
        {
            self.poll.stop();
            self.poll_interval = None;
        }
    }

    #[cfg(test)]
    pub(super) fn set_test_hidden(&mut self, hidden: Option<bool>) {
        self.test_hidden = hidden;
    }

    pub(super) fn is_hidden_now(&self, window: &YapfastWindow, focused: bool) -> bool {
        #[cfg(test)]
        if let Some(hidden) = self.test_hidden {
            return hidden;
        }
        detect_hidden(window, focused, OCCLUDED_HINT.get())
    }
}

#[cfg_attr(not(windows), allow(unused_variables))]
fn detect_hidden(window: &YapfastWindow, focused: bool, occluded_hint: bool) -> bool {
    if window.window().is_minimized() {
        return true;
    }
    #[cfg(windows)]
    if let Some(hidden) = win32::is_window_hidden_or_occluded(window, focused, occluded_hint) {
        return hidden;
    }
    if focused {
        return false;
    }
    occluded_hint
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
                GetWindowTextLengthW, IsIconic, IsWindowVisible, IsZoomed, LWA_ALPHA,
                WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT,
            },
        },
    };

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
        flags & LWA_ALPHA != 0 && alpha < 255
    }

    const MAX_Z_WALK: usize = 256;

    const fn rect_from_win32(r: RECT) -> RectPx {
        RectPx {
            left: r.left,
            top: r.top,
            right: r.right,
            bottom: r.bottom,
        }
    }

    pub(super) fn has_native_window(window: &super::YapfastWindow) -> bool {
        hwnd_of(window).is_some()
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

    pub(super) fn is_window_hidden_or_occluded(
        window: &super::YapfastWindow,
        focused: bool,
        occluded_hint: bool,
    ) -> Option<bool> {
        let hwnd = hwnd_of(window)?;
        // SAFETY: `hwnd` is a live top-level Win32 window owned by this UI thread for `window`.
        unsafe {
            if IsIconic(hwnd) != 0 {
                return Some(true);
            }
            if focused {
                return Some(false);
            }
            if occluded_hint {
                return Some(true);
            }

            let mut raw_our = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            if GetWindowRect(hwnd, &mut raw_our) == 0 {
                return Some(false);
            }
            let our_rect = rect_from_win32(raw_our);
            if !our_rect.is_valid() {
                return Some(true);
            }

            let our_monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            let mut monitor_info = MONITORINFO {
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
            let monitor_rect = if GetMonitorInfoW(our_monitor, &mut monitor_info) != 0 {
                Some(rect_from_win32(monitor_info.rcMonitor))
            } else {
                None
            };

            let fg = GetForegroundWindow();
            let mut state = QUNS_ACCEPTS_NOTIFICATIONS;
            if SHQueryUserNotificationState(&mut state) == S_OK
                && matches!(state, QUNS_RUNNING_D3D_FULL_SCREEN | QUNS_PRESENTATION_MODE)
                && !fg.is_null()
                && fg != hwnd
                && MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST) == our_monitor
                && monitor_rect.is_some_and(|monitor| our_rect.is_covered_by(monitor))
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
                if MonitorFromWindow(prev, MONITOR_DEFAULTTONEAREST) != our_monitor {
                    continue;
                }
                let mut raw_other = RECT {
                    left: 0,
                    top: 0,
                    right: 0,
                    bottom: 0,
                };
                if GetWindowRect(prev, &mut raw_other) == 0 {
                    continue;
                }
                let other_rect = rect_from_win32(raw_other);
                if !our_rect.is_covered_by(other_rect) {
                    continue;
                }

                let maximized = IsZoomed(prev) != 0;
                let fills_monitor =
                    monitor_rect.is_some_and(|monitor| monitor.is_covered_by(other_rect));
                let active_titled_cover = !fg.is_null()
                    && (prev == fg || GetWindow(fg, GW_OWNER) == prev)
                    && GetWindowTextLengthW(prev) > 0;
                if maximized || fills_monitor || active_titled_cover {
                    return Some(true);
                }
            }

            Some(false)
        }
    }
}

impl Adapter {
    /// Re-evaluates whether the window is minimized or occluded and arms or
    /// cancels low-memory mode accordingly.
    pub(super) fn refresh_visibility(&mut self, window: &YapfastWindow) {
        let focused = super::FOCUSED.get();
        let hidden_now = self.visibility.is_hidden_now(window, focused);
        self.sync_stream_visibility(window, hidden_now);

        match evaluate_transition(self.visibility.phase, hidden_now) {
            Transition::None => {}
            Transition::StartDebounce => {
                self.visibility.phase = Phase::Debouncing;
                let weak_adapter = self.weak.clone();
                let weak_window = window.as_weak();
                self.visibility.debounce.start(
                    slint::TimerMode::SingleShot,
                    LOW_MEMORY_DEBOUNCE,
                    move || {
                        let (Some(adapter), Some(window)) =
                            (weak_adapter.upgrade(), weak_window.upgrade())
                        else {
                            return;
                        };
                        if let Ok(mut adapter) = adapter.try_borrow_mut() {
                            adapter.finish_visibility_debounce(&window);
                        }
                    },
                );
            }
            Transition::CancelDebounce => {
                self.visibility.debounce.stop();
                self.visibility.phase = Phase::Active;
            }
            Transition::EnterLowMemory => self.enter_low_memory(window),
            Transition::Restore => self.leave_low_memory(window),
        }
        #[cfg(windows)]
        self.sync_visibility_poll(window, focused);
    }

    pub(super) fn finish_visibility_debounce(&mut self, window: &YapfastWindow) {
        let focused = super::FOCUSED.get();
        let hidden_now = self.visibility.is_hidden_now(window, focused);
        self.sync_stream_visibility(window, hidden_now);
        match evaluate_debounce_expiry(self.visibility.phase, hidden_now) {
            Transition::EnterLowMemory => self.enter_low_memory(window),
            Transition::CancelDebounce => {
                self.visibility.debounce.stop();
                self.visibility.phase = Phase::Active;
            }
            Transition::None | Transition::StartDebounce | Transition::Restore => {}
        }
        #[cfg(windows)]
        self.sync_visibility_poll(window, focused);
    }

    fn sync_stream_visibility(&self, window: &YapfastWindow, hidden: bool) {
        window.set_stream_surface_hidden(hidden);
        if hidden && let Some(sharing) = self.app.state.voice.sharing.as_ref() {
            sharing.frames.set_preview_visible(false);
        }
    }

    #[cfg(windows)]
    fn sync_visibility_poll(&mut self, window: &YapfastWindow, focused: bool) {
        let desired = occlusion_poll_interval(
            self.visibility.phase,
            focused,
            win32::has_native_window(window),
            window.window().is_minimized() || win32::is_minimized(window),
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

    fn enter_low_memory(&mut self, window: &YapfastWindow) {
        self.visibility.debounce.stop();
        self.visibility.phase = Phase::LowMemory;
        super::SURFACE_PAUSED.set(true);
        super::show_motion(window);

        self.animations.purge_decoded();
        self.activity_clock.stop();
        self.idle_trim_due.stop();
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

        // Purge Slint and Skia CPU/GPU caches directly without calling
        // request_redraw(); redrawing now would reallocate textures offscreen.
        window.window().purge_caches();

        #[cfg(windows)]
        {
            self.voice_heap_release = Some(self.runtime.spawn(async {
                let _ = tokio::task::spawn_blocking(super::shell::release_memory).await;
            }));
        }
        tracing::info!("entered low-memory visibility mode");
    }

    fn leave_low_memory(&mut self, window: &YapfastWindow) {
        self.visibility.debounce.stop();
        let was_low_memory = self.visibility.phase == Phase::LowMemory;
        self.visibility.phase = Phase::Active;
        super::SURFACE_PAUSED.set(false);
        super::show_motion(window);
        if !was_low_memory {
            return;
        }
        #[cfg(windows)]
        {
            self.voice_heap_release = None;
        }
        super::pictures::refresh_avatar_sources(&self.app.state);
        self.app.state.picture_changes += 1;
        self.avatar_sources_version = self.app.state.picture_changes;
        window
            .global::<super::PictureStore>()
            .set_revision(self.app.state.picture_changes as i32);
        self.pictures_seen = self.app.state.picture_changes;
        self.tick_activities(window);
        self.show_emoji_animations(window);
        if self.models.emoji_rows.row_count() > 0 {
            super::callbacks::want_shown_animations(self, window);
        }
        self.stream_refresh_needed.set(true);
        self.show_stage(window);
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
            guard.visibility.set_test_hidden(Some(true));
            guard.refresh_visibility(&window);
            assert_eq!(guard.visibility.phase(), Phase::Debouncing);
            assert!(
                !window.global::<super::super::Motion>().get_surface_paused(),
                "must wait 4s debounce before pausing surface"
            );

            // Restoring visibility before debounce expires cancels low-memory entry.
            guard.visibility.set_test_hidden(Some(false));
            guard.refresh_visibility(&window);
            assert_eq!(guard.visibility.phase(), Phase::Active);
            assert!(!window.global::<super::super::Motion>().get_surface_paused());

            // Staying hidden until debounce expiry enters low-memory mode cleanly.
            guard.visibility.set_test_hidden(Some(true));
            guard.refresh_visibility(&window);
            assert_eq!(guard.visibility.phase(), Phase::Debouncing);
            guard.finish_visibility_debounce(&window);
            assert_eq!(guard.visibility.phase(), Phase::LowMemory);
            assert!(window.global::<super::super::Motion>().get_surface_paused());
            assert!(!window.global::<super::super::Motion>().get_playing());
            assert_eq!(super::super::pictures::preview_cache_stats(), (0, 0));

            // Restoring via Alt+Tab / taskbar wakes immediately.
            super::super::FOCUSED.set(true);
            guard.visibility.set_test_hidden(Some(false));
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
    fn occlusion_poll_interval_stops_on_focus_or_minimize_and_backs_off_in_low_memory() {
        assert_eq!(
            occlusion_poll_interval(Phase::Active, true, true, false),
            None
        );
        assert_eq!(
            occlusion_poll_interval(Phase::Active, false, false, false),
            None
        );
        assert_eq!(
            occlusion_poll_interval(Phase::Active, false, true, true),
            None
        );
        assert_eq!(
            occlusion_poll_interval(Phase::LowMemory, false, true, true),
            None
        );
        assert_eq!(
            occlusion_poll_interval(Phase::Active, false, true, false),
            Some(OCCLUSION_POLL_INTERVAL)
        );
        assert_eq!(
            occlusion_poll_interval(Phase::Debouncing, false, true, false),
            Some(OCCLUSION_POLL_INTERVAL)
        );
        assert_eq!(
            occlusion_poll_interval(Phase::LowMemory, false, true, false),
            Some(OCCLUSION_LOW_MEMORY_POLL_INTERVAL)
        );
    }
}
