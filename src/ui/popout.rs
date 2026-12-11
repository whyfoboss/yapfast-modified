//! Standalone resizable popout window for Go Live streams and own screen shares.

use super::*;
use yapfast_ui::StreamPopoutWindow;

#[derive(Default)]
pub(super) struct PopoutManager {
    window: Option<StreamPopoutWindow>,
    target: Option<String>,
    pinned: bool,
    clip_notice_timer: slint::Timer,
}

impl PopoutManager {
    pub(super) fn active_target(&self) -> Option<&str> {
        self.target.as_deref()
    }

    pub(super) fn open(
        &mut self,
        main_window: &YapfastWindow,
        adapter: Rc<RefCell<Adapter>>,
        target: String,
        streamer_name: String,
    ) {
        if self.target.as_deref() == Some(target.as_str())
            && let Some(popout) = &self.window
        {
            popout.set_streamer_name(streamer_name.into());
            popout.set_can_save_clip(main_window.get_instant_replay_plugin());
            let _ = popout.show();
            return;
        }
        self.close(main_window);
        NEXT_WINDOW_KIND.set(WindowKind::Popout);
        let created = StreamPopoutWindow::new();
        NEXT_WINDOW_KIND.set(WindowKind::Main);
        let Ok(popout) = created else {
            tracing::warn!("could not create stream popout window");
            return;
        };
        theme::Theme::shown(main_window).set(&popout.global::<yapfast_ui::Theme>());
        popout.set_streamer_name(streamer_name.into());
        popout.set_is_sharing(target == "__local__");
        popout.set_can_save_clip(main_window.get_instant_replay_plugin());
        popout.set_pinned_top(self.pinned);
        {
            let adapter = adapter.clone();
            let main_weak = main_window.as_weak();
            let stop_target = target.clone();
            popout.on_stop_watching(move || {
                let adapter = adapter.clone();
                let main_weak = main_weak.clone();
                let stop_target = stop_target.clone();
                slint::Timer::single_shot(Duration::ZERO, move || {
                    let Some(main) = main_weak.upgrade() else {
                        if let Ok(mut ad) = adapter.try_borrow_mut() {
                            ad.popout.close_detached();
                        }
                        return;
                    };
                    if let Ok(mut ad) = adapter.try_borrow_mut() {
                        ad.popout.close(&main);
                        ad.stream_refresh_needed.set(true);
                    }
                    if stop_target == "__local__" {
                        main.invoke_toggle_share();
                    } else {
                        main.invoke_stop_watching(stop_target.as_str().into());
                    }
                });
            });
        }
        {
            let main_weak = main_window.as_weak();
            let clip_target = target.clone();
            popout.on_save_clip(move || {
                let main_weak = main_weak.clone();
                let clip_target = clip_target.clone();
                slint::Timer::single_shot(Duration::ZERO, move || {
                    if let Some(main) = main_weak.upgrade() {
                        main.invoke_save_stream_clip(clip_target.as_str().into());
                    }
                });
            });
        }
        {
            let adapter = adapter.clone();
            let pop_weak = popout.as_weak();
            popout.on_toggle_pinned(move |pinned| {
                if let Ok(mut ad) = adapter.try_borrow_mut() {
                    ad.popout.pinned = pinned;
                }
                if let Some(pop) = pop_weak.upgrade() {
                    set_topmost(&pop, pinned);
                }
            });
        }
        {
            let adapter = adapter.clone();
            let main_weak = main_window.as_weak();
            popout.on_closed(move || {
                let adapter = adapter.clone();
                let main_weak = main_weak.clone();
                slint::Timer::single_shot(Duration::ZERO, move || {
                    if let Ok(mut ad) = adapter.try_borrow_mut() {
                        if let Some(main) = main_weak.upgrade() {
                            ad.popout.close(&main);
                            ad.stream_refresh_needed.set(true);
                            if let Some(wake) = &ad.stream_wake {
                                wake();
                            }
                        } else {
                            ad.popout.close_detached();
                        }
                    }
                });
            });
        }
        {
            let adapter = adapter.clone();
            let main_weak = main_window.as_weak();
            popout.window().on_close_requested(move || {
                let adapter = adapter.clone();
                let main_weak = main_weak.clone();
                slint::Timer::single_shot(Duration::ZERO, move || {
                    if let Ok(mut ad) = adapter.try_borrow_mut() {
                        if let Some(main) = main_weak.upgrade() {
                            ad.popout.close(&main);
                            ad.stream_refresh_needed.set(true);
                            if let Some(wake) = &ad.stream_wake {
                                wake();
                            }
                        } else {
                            ad.popout.close_detached();
                        }
                    }
                });
                slint::CloseRequestResponse::HideWindow
            });
        }
        #[cfg(not(test))]
        if let Err(err) = popout.show() {
            tracing::warn!(%err, "could not show stream popout window");
            return;
        }
        #[cfg(not(test))]
        set_topmost(&popout, self.pinned);

        self.window = Some(popout);
        self.target = Some(target);
        main_window.set_popout_active(true);
    }

    pub(super) fn push_frame(&self, target: &str, frame: slint::Image, status: &str, stats: &str) {
        if self.target.as_deref() != Some(target) {
            return;
        }
        let Some(popout) = &self.window else {
            return;
        };
        popout.set_frame(frame);
        if popout.get_status().as_str() != status {
            popout.set_status(status.into());
        }
        if popout.get_stats().as_str() != stats {
            popout.set_stats(stats.into());
        }
    }

    pub(super) fn apply_theme(&self, theme: &theme::Theme) {
        if let Some(popout) = &self.window {
            theme.set(&popout.global::<yapfast_ui::Theme>());
        }
    }

    pub(super) fn set_can_save_clip(&self, enabled: bool) {
        if let Some(popout) = &self.window {
            popout.set_can_save_clip(enabled);
        }
    }

    pub(super) fn sync_status(&self, status: &str, stats: &str) {
        let Some(popout) = &self.window else {
            return;
        };
        if popout.get_status().as_str() != status {
            popout.set_status(status.into());
        }
        if popout.get_stats().as_str() != stats {
            popout.set_stats(stats.into());
        }
    }

    pub(super) fn sync_call(
        &mut self,
        main_window: &YapfastWindow,
        voice: &yapfast_core::voice::State,
    ) {
        let Some(target) = self.target.as_deref() else {
            return;
        };
        let alive = if target == "__local__" {
            voice.sharing.is_some()
        } else {
            voice.watching.iter().any(|w| w.user == target)
        };
        if !alive {
            self.close(main_window);
        }
    }

    pub(super) fn show_clip_notice(&mut self, text: &str, ok: bool) {
        let Some(popout) = &self.window else {
            return;
        };
        popout.set_clip_notice(text.into());
        popout.set_clip_notice_error(!ok);
        self.clip_notice_timer.stop();
        let weak = popout.as_weak();
        self.clip_notice_timer.start(
            slint::TimerMode::SingleShot,
            Duration::from_secs(5),
            move || {
                if let Some(pop) = weak.upgrade() {
                    pop.set_clip_notice(SharedString::default());
                }
            },
        );
    }

    pub(super) fn close_detached(&mut self) {
        self.clip_notice_timer.stop();
        if let Some(popout) = self.window.take() {
            let _ = popout.hide();
        }
        self.target = None;
    }

    pub(super) fn close(&mut self, main_window: &YapfastWindow) {
        self.close_detached();
        main_window.set_popout_active(false);
    }
}

#[cfg(all(windows, not(test)))]
fn set_topmost(window: &StreamPopoutWindow, on: bool) {
    use slint::winit_030::{
        WinitWindowAccessor,
        winit::raw_window_handle::{HasWindowHandle, RawWindowHandle},
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        HWND_NOTOPMOST, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE,
        SetWindowPos,
    };
    let hwnd = window
        .window()
        .with_winit_window(|winit| {
            let RawWindowHandle::Win32(handle) = winit.window_handle().ok()?.as_raw() else {
                return None;
            };
            Some(handle.hwnd.get() as windows_sys::Win32::Foundation::HWND)
        })
        .flatten();
    if let Some(hwnd) = hwnd {
        // SAFETY: `hwnd` is a live top-level Win32 window owned by this UI thread.
        unsafe {
            SetWindowPos(
                hwnd,
                if on { HWND_TOPMOST } else { HWND_NOTOPMOST },
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
            );
        }
    }
}

#[cfg(not(all(windows, not(test))))]
fn set_topmost(_window: &StreamPopoutWindow, _on: bool) {}
