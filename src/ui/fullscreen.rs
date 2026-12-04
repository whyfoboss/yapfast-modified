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
}

/// Enters or leaves OS borderless full-screen for the window, preserving the
/// pre-fullscreen normal/maximized state and desktop `Placement`.
pub(super) fn set(adapter: &mut Adapter, window: &YapfastWindow, on: bool) {
    if adapter.fullscreen.active == on {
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
            }
        },
    );
}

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
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        SW_SHOWNORMAL, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SetWindowPlacement, SetWindowPos,
    };

    let restore_maximized = std::mem::take(&mut adapter.fullscreen.restore_maximized);
    let saved_placement = adapter.fullscreen.saved_placement.take();
    let saved_monitor_rect = adapter.fullscreen.saved_monitor_rect.take();
    let hwnd = hwnd_of(window);

    let handled = window
        .window()
        .with_winit_window(|winit| {
            winit.set_fullscreen(None);
        })
        .is_some();
    if !handled {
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
