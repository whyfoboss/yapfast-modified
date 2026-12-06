//! Lightweight borderless click-through voice overlay (disabled by default).
//!
//! Uses a transparent top-level `WS_EX_TOPMOST | WS_EX_TRANSPARENT |
//! WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW` window on Windows — zero DLL injection
//! and fully safe with anti-cheat systems.

use std::hash::{Hash, Hasher};

use super::*;
use yapfast_ui::{OverlayPersonRow, VoiceOverlayWindow};

pub(super) struct OverlayManager {
    window: Option<VoiceOverlayWindow>,
    model: Rc<VecModel<OverlayPersonRow>>,
    last_sig: u64,
    last_corner: u8,
    last_count: usize,
}

impl Default for OverlayManager {
    fn default() -> Self {
        Self {
            window: None,
            model: Rc::new(VecModel::default()),
            last_sig: 0,
            last_corner: u8::MAX,
            last_count: 0,
        }
    }
}

impl OverlayManager {
    pub(super) fn sync(
        &mut self,
        main_window: &YapfastWindow,
        voice: &yapfast_core::voice::State,
        enabled: bool,
        corner: u8,
        speaking_only: bool,
    ) {
        #[cfg(test)]
        {
            let _ = (main_window, voice, enabled, corner, speaking_only);
            return;
        }
        #[cfg(not(test))]
        {
            if !enabled || !voice.active() {
                self.hide();
                return;
            }
            let rows: Vec<OverlayPersonRow> = voice
                .participants
                .iter()
                .filter(|p| !speaking_only || (p.speaking && !p.muted))
                .take(10)
                .map(|p| OverlayPersonRow {
                    id: p.id.as_str().into(),
                    name: p.user.as_str().into(),
                    initial: initial(&p.user),
                    tint: tint(&p.id),
                    picture_url: p.avatar.as_deref().unwrap_or_default().into(),
                    speaking: p.speaking && !p.muted && !p.server_muted,
                    muted: p.muted || p.server_muted,
                    deafened: p.deafened || p.server_deafened,
                })
                .collect();

            if rows.is_empty() && speaking_only {
                self.hide();
                return;
            }

            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            for row in &rows {
                row.id.as_str().hash(&mut hasher);
                row.name.as_str().hash(&mut hasher);
                row.picture_url.as_str().hash(&mut hasher);
                row.speaking.hash(&mut hasher);
                row.muted.hash(&mut hasher);
                row.deafened.hash(&mut hasher);
            }
            let sig = hasher.finish();
            let count = rows.len();

            let just_created = self.window.is_none();
            if just_created {
                NEXT_WINDOW_KIND.set(WindowKind::Overlay);
                let created = VoiceOverlayWindow::new();
                NEXT_WINDOW_KIND.set(WindowKind::Main);
                let Ok(win) = created else {
                    tracing::warn!("could not create voice overlay window");
                    return;
                };
                win.set_people(ModelRc::from(self.model.clone()));
                if let Err(err) = win.show() {
                    tracing::warn!(%err, "could not show voice overlay window");
                    return;
                }
                self.window = Some(win);
            }

            if just_created || sig != self.last_sig {
                self.last_sig = sig;
                update_model(&self.model, rows);
            }
            if just_created || corner != self.last_corner || count != self.last_count {
                self.last_corner = corner;
                self.last_count = count;
                if let Some(win) = &self.window {
                    configure_overlay_window(win, main_window, corner, count);
                }
            }
        }
    }

    pub(super) fn hide(&mut self) {
        if let Some(win) = self.window.take() {
            let _ = win.hide();
        }
        self.last_sig = 0;
        self.last_corner = u8::MAX;
        self.last_count = 0;
    }
}

#[cfg(all(windows, not(test)))]
fn configure_overlay_window(
    overlay: &VoiceOverlayWindow,
    main_window: &YapfastWindow,
    corner: u8,
    count: usize,
) {
    use slint::winit_030::{
        WinitWindowAccessor,
        winit::raw_window_handle::{HasWindowHandle, RawWindowHandle},
    };
    use windows_sys::Win32::{
        Graphics::Gdi::{
            GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTOPRIMARY, MONITORINFO,
            MonitorFromWindow,
        },
        UI::WindowsAndMessaging::{
            GWL_EXSTYLE, GetWindowLongPtrW, HWND_TOPMOST, SWP_NOACTIVATE, SWP_SHOWWINDOW,
            SetWindowLongPtrW, SetWindowPos, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
            WS_EX_TOPMOST, WS_EX_TRANSPARENT,
        },
    };

    let overlay_hwnd = overlay
        .window()
        .with_winit_window(|winit| {
            let RawWindowHandle::Win32(handle) = winit.window_handle().ok()?.as_raw() else {
                return None;
            };
            Some(handle.hwnd.get() as windows_sys::Win32::Foundation::HWND)
        })
        .flatten();
    let Some(hwnd) = overlay_hwnd else {
        return;
    };

    let main_hwnd = main_window
        .window()
        .with_winit_window(|winit| {
            let RawWindowHandle::Win32(handle) = winit.window_handle().ok()?.as_raw() else {
                return None;
            };
            Some(handle.hwnd.get() as windows_sys::Win32::Foundation::HWND)
        })
        .flatten();

    // SAFETY: `hwnd` and `main_hwnd` are live top-level Win32 windows on this UI thread.
    unsafe {
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let desired = ex
            | (WS_EX_TOPMOST
                | WS_EX_TRANSPARENT
                | WS_EX_NOACTIVATE
                | WS_EX_TOOLWINDOW
                | WS_EX_LAYERED) as isize;
        if desired != ex {
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, desired);
        }

        let monitor = match main_hwnd {
            Some(mh) => MonitorFromWindow(mh, MONITOR_DEFAULTTONEAREST),
            None => MonitorFromWindow(hwnd, MONITOR_DEFAULTTOPRIMARY),
        };
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !monitor.is_null() && GetMonitorInfoW(monitor, &mut info) != 0 {
            let rc = info.rcWork;
            let scale = overlay.window().scale_factor().max(1.0);
            let w = (240.0 * scale).round() as i32;
            let logical_h = (count.max(1) as f32 * 36.0 + 12.0).clamp(36.0, 420.0);
            let h = (logical_h * scale).round() as i32;
            let margin = (16.0 * scale).round() as i32;
            let (x, y) = match corner {
                1 => (rc.right - w - margin, rc.top + margin),
                2 => (rc.left + margin, rc.bottom - h - margin),
                3 => (rc.right - w - margin, rc.bottom - h - margin),
                _ => (rc.left + margin, rc.top + margin),
            };
            SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                x,
                y,
                w,
                h,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
        }
    }
}

#[cfg(not(all(windows, not(test))))]
fn configure_overlay_window(
    _overlay: &VoiceOverlayWindow,
    _main_window: &YapfastWindow,
    _corner: u8,
    _count: usize,
) {
}
