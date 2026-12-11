//! Full-screen window transitions.
//!
//! On Windows, `winit` 0.30 leaves `WindowFlags::MAXIMIZED` (`WS_MAXIMIZE`) set
//! when entering borderless full-screen on a maximized frameless window, so its
//! `WM_NCCALCSIZE` handler clamps the client rect to `rcWork` and leaves a
//! taskbar-sized black strip along the bottom edge. Clearing maximized before
//! entering full-screen, enforcing `rcMonitor` synchronously, and restoring
//! maximized on exit avoids the clamp while keeping saved `Placement` intact.

use super::*;

/// Duration to ignore trailing asynchronous resize/move events after a
/// full-screen transition so they do not corrupt saved window `Placement`.
const TRANSITION_SETTLE: Duration = Duration::from_millis(80);

#[derive(Default)]
pub(super) struct FullscreenState {
    pub(super) active: bool,
    pub(super) transitioning: bool,
    restore_maximized: bool,
    #[cfg(windows)]
    saved_placement: Option<windows_sys::Win32::UI::WindowsAndMessaging::WINDOWPLACEMENT>,
    #[cfg(windows)]
    saved_monitor_rect: Option<windows_sys::Win32::Foundation::RECT>,
    transition_due: slint::Timer,
}

impl FullscreenState {
    /// True while full-screen is active or settling, so transient resizes must
    /// not overwrite the saved desktop `Placement` or title-bar maximized flag.
    pub(super) fn blocks_placement(&self) -> bool {
        self.active || self.transitioning
    }

    /// Clears fullscreen state when the main window is destroyed on close-to-tray
    /// so a recreated window does not stay stuck thinking fullscreen is active.
    pub(super) fn reset(&mut self) {
        self.transition_due.stop();
        self.active = false;
        self.transitioning = false;
        self.restore_maximized = false;
        #[cfg(windows)]
        {
            self.saved_placement = None;
            self.saved_monitor_rect = None;
        }
    }
}

/// Enters or leaves OS borderless full-screen for the window, preserving the
/// pre-fullscreen normal/maximized state and desktop `Placement`.
pub(super) fn set(adapter: &mut Adapter, window: &YapfastWindow, on: bool) {
    let actually_fullscreen = window.window().is_fullscreen()
        || window
            .window()
            .with_winit_window(|winit| winit.fullscreen().is_some())
            .unwrap_or(false);
    if adapter.fullscreen.active == on && (on || !actually_fullscreen) {
        if !on {
            ensure_main_window_not_topmost(window);
        }
        return;
    }
    adapter.fullscreen.active = on;
    adapter.fullscreen.transitioning = true;

    if on {
        enter(adapter, window);
    } else {
        leave(adapter, window);
    }

    let adapter_weak = adapter.weak.clone();
    let window_weak = window.as_weak();
    adapter.fullscreen.transition_due.start(
        slint::TimerMode::SingleShot,
        TRANSITION_SETTLE,
        move || {
            let (Some(adapter), Some(window)) = (adapter_weak.upgrade(), window_weak.upgrade())
            else {
                return;
            };
            let mut ad = adapter.borrow_mut();
            ad.fullscreen.transitioning = false;
            if !ad.fullscreen.active {
                window.set_window_maximized(window.window().is_maximized());
                ensure_main_window_not_topmost(&window);
            }
        },
    );
}

/// Guarantees that the main `Yapfast` window stays in the normal non-topmost
/// Z-order band (`WindowLevel::Normal` / no `WS_EX_TOPMOST`).
///
/// Fast-paths via a read-only `GetWindowLongPtrW(GWL_EXSTYLE)` check so normal
/// non-topmost windows incur zero `SetWindowPos` calls or Z-order churn.
#[cfg(windows)]
pub(super) fn ensure_main_window_not_topmost(window: &YapfastWindow) {
    use slint::winit_030::winit::{
        raw_window_handle::{HasWindowHandle, RawWindowHandle},
        window::WindowLevel,
    };
    use windows_sys::Win32::{
        Foundation::HWND,
        UI::WindowsAndMessaging::{
            GWL_EXSTYLE, GetWindowLongPtrW, HWND_NOTOPMOST, SWP_NOACTIVATE, SWP_NOMOVE,
            SWP_NOOWNERZORDER, SWP_NOSIZE, SetWindowPos, WS_EX_TOPMOST,
        },
    };

    let _ = window.window().with_winit_window(|winit| {
        let Ok(handle) = winit.window_handle() else {
            return;
        };
        let RawWindowHandle::Win32(win32) = handle.as_raw() else {
            return;
        };
        let hwnd = win32.hwnd.get() as HWND;
        // SAFETY: `hwnd` is a live top-level Win32 window owned by this UI thread.
        let ex_style = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) } as usize;
        if ex_style & (WS_EX_TOPMOST as usize) != 0 {
            tracing::warn!("clearing unexpected WS_EX_TOPMOST on main Yapfast window");
            winit.set_window_level(WindowLevel::Normal);
            // SAFETY: `hwnd` is live on this UI thread; demotes out of topmost band
            // without moving, resizing, activating, or changing owner Z-order.
            unsafe {
                SetWindowPos(
                    hwnd,
                    HWND_NOTOPMOST,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
                );
            }
        }
    });
}

#[cfg(not(windows))]
pub(super) fn ensure_main_window_not_topmost(_window: &YapfastWindow) {}

#[cfg(windows)]
fn enter(adapter: &mut Adapter, window: &YapfastWindow) {
    use slint::winit_030::winit::window::Fullscreen;
    use windows_sys::Win32::{
        Graphics::Gdi::{
            GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
        },
        UI::WindowsAndMessaging::{
            GWL_STYLE, GetWindowLongW, GetWindowPlacement, HWND_TOP, IsZoomed, SWP_FRAMECHANGED,
            SWP_NOOWNERZORDER, SetWindowLongW, SetWindowPos, WINDOWPLACEMENT, WS_MAXIMIZE,
        },
    };

    let hwnd = hwnd_of(window);
    let was_maximized = window.window().is_maximized()
        || hwnd.is_some_and(|hwnd| {
            // SAFETY: `hwnd` is a live top-level Win32 window owned by this UI thread.
            unsafe { IsZoomed(hwnd) != 0 }
        });
    adapter.fullscreen.restore_maximized = was_maximized;

    let mut monitor_rect = None;
    if let Some(hwnd) = hwnd {
        let mut wp = WINDOWPLACEMENT {
            length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        // SAFETY: `hwnd` is a live window owned by this UI thread and `wp.length` is set.
        if unsafe { GetWindowPlacement(hwnd, &mut wp) } != 0 {
            adapter.fullscreen.saved_placement = Some(wp);
        }
        // Capture target monitor bounds before unmaximizing so multi-monitor
        // windows stay on the exact monitor they were maximized on.
        // SAFETY: `hwnd` is a live window owned by this UI thread.
        let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
        if !monitor.is_null() {
            let mut info = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            // SAFETY: `monitor` is a valid HMONITOR and `info.cbSize` is initialized.
            if unsafe { GetMonitorInfoW(monitor, &mut info) } != 0 {
                monitor_rect = Some(info.rcMonitor);
            }
        }
    }
    adapter.fullscreen.saved_monitor_rect = monitor_rect;

    let handled = window
        .window()
        .with_winit_window(|winit| {
            let target_monitor = winit.current_monitor();
            if was_maximized {
                winit.set_maximized(false);
            }
            winit.set_fullscreen(Some(Fullscreen::Borderless(target_monitor)));
        })
        .is_some();
    if !handled {
        if was_maximized {
            window.window().set_maximized(false);
        }
        window.window().set_fullscreen(true);
    }

    if let (Some(hwnd), Some(rc)) = (hwnd, monitor_rect) {
        ensure_main_window_not_topmost(window);
        // Enforce full `rcMonitor` synchronously with `SWP_FRAMECHANGED` after
        // ensuring `WS_MAXIMIZE` is cleared so `WM_NCCALCSIZE` cannot clamp the
        // client rect to `rcWork` above the taskbar.
        // SAFETY: `hwnd` is a live top-level Win32 window owned by this UI thread.
        unsafe {
            let style = GetWindowLongW(hwnd, GWL_STYLE);
            if (style as u32) & WS_MAXIMIZE != 0 {
                SetWindowLongW(hwnd, GWL_STYLE, style & !(WS_MAXIMIZE as i32));
            }
            SetWindowPos(
                hwnd,
                HWND_TOP,
                rc.left,
                rc.top,
                rc.right - rc.left,
                rc.bottom - rc.top,
                SWP_FRAMECHANGED | SWP_NOOWNERZORDER,
            );
        }
    }
}

#[cfg(windows)]
fn leave(adapter: &mut Adapter, window: &YapfastWindow) {
    use slint::winit_030::winit::window::WindowLevel;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        HWND_NOTOPMOST, SW_SHOWNORMAL, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE,
        SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOZORDER, SetWindowPlacement, SetWindowPos,
    };

    let restore_maximized = std::mem::take(&mut adapter.fullscreen.restore_maximized);
    let saved_placement = adapter.fullscreen.saved_placement.take();
    let saved_monitor_rect = adapter.fullscreen.saved_monitor_rect.take();
    let hwnd = hwnd_of(window);

    let _ = window.window().with_winit_window(|winit| {
        winit.set_fullscreen(None);
        winit.set_window_level(WindowLevel::Normal);
    });
    // Always sync Slint's own fullscreen state after `winit.set_fullscreen(None)`:
    // if `SetWindowPlacement` keeps the same client size, `WinitWindowAdapter::resize_event`
    // does not fire and a later `update_window_properties` can otherwise re-enter borderless
    // fullscreen (`ITaskbarList2::MarkFullscreenWindow(hwnd, TRUE)`).
    if window.window().is_fullscreen() {
        window.window().set_fullscreen(false);
    }

    if restore_maximized {
        if let Some(hwnd) = hwnd {
            if let Some(mut wp) = saved_placement {
                wp.showCmd = SW_SHOWNORMAL as u32;
                // SAFETY: `hwnd` is a live top-level Win32 window owned by this UI thread
                // and `wp` is an initialized `WINDOWPLACEMENT` from `GetWindowPlacement`.
                unsafe {
                    SetWindowPlacement(hwnd, &wp);
                }
            }
            if let Some(rc) = saved_monitor_rect {
                // Ensure the window lies on the monitor where it was maximized before
                // re-maximizing (handles snapped windows whose rcNormalPosition was on
                // another display).
                // SAFETY: `hwnd` is a live top-level Win32 window owned by this UI thread.
                unsafe {
                    use windows_sys::Win32::Graphics::Gdi::{
                        GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
                    };
                    let cur = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
                    let mut info = MONITORINFO {
                        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                        ..Default::default()
                    };
                    let same_monitor = !cur.is_null()
                        && GetMonitorInfoW(cur, &mut info) != 0
                        && info.rcMonitor.left == rc.left
                        && info.rcMonitor.top == rc.top
                        && info.rcMonitor.right == rc.right
                        && info.rcMonitor.bottom == rc.bottom;
                    if !same_monitor {
                        SetWindowPos(
                            hwnd,
                            std::ptr::null_mut(),
                            rc.left,
                            rc.top,
                            0,
                            0,
                            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                        );
                    }
                }
            }
        }
        window.window().set_maximized(true);
    } else if let (Some(hwnd), Some(mut wp)) = (hwnd, saved_placement) {
        wp.showCmd = SW_SHOWNORMAL as u32;
        // SAFETY: `hwnd` is a live top-level Win32 window owned by this UI thread
        // and `wp` is an initialized `WINDOWPLACEMENT` from `GetWindowPlacement`.
        unsafe {
            SetWindowPlacement(hwnd, &wp);
        }
    }

    if let Some(hwnd) = hwnd {
        // Explicitly demote out of the topmost/fullscreen Z-order band and refresh
        // the window frame on exit so other apps always come above Yapfast cleanly.
        // SAFETY: `hwnd` is a live top-level Win32 window owned by this UI thread.
        unsafe {
            SetWindowPos(
                hwnd,
                HWND_NOTOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_FRAMECHANGED,
            );
        }
    }
}

#[cfg(not(windows))]
fn enter(adapter: &mut Adapter, window: &YapfastWindow) {
    adapter.fullscreen.restore_maximized = window.window().is_maximized();
    window.window().set_fullscreen(true);
}

#[cfg(not(windows))]
fn leave(adapter: &mut Adapter, window: &YapfastWindow) {
    let restore_maximized = std::mem::take(&mut adapter.fullscreen.restore_maximized);
    window.window().set_fullscreen(false);
    if restore_maximized {
        window.window().set_maximized(true);
    }
}

#[cfg(windows)]
fn hwnd_of(window: &YapfastWindow) -> Option<windows_sys::Win32::Foundation::HWND> {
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
            Some(handle.hwnd.get() as windows_sys::Win32::Foundation::HWND)
        })
        .flatten()
}
