//! Standalone resizable popout window for Go Live streams and own screen shares.

use super::*;
use yapfast_ui::StreamPopoutWindow;

#[derive(Default)]
pub(super) struct PopoutManager {
    window: Option<StreamPopoutWindow>,
    target: Option<String>,
    pinned: bool,
    generation: u64,
    source: Option<std::sync::Weak<yapfast_core::frames::Frames>>,
    clip_notice_timer: slint::Timer,
    clip_notice_path: Option<PathBuf>,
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
            popout.set_share_live(main_window.get_share_live());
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
        popout.set_share_live(main_window.get_share_live());
        popout.set_can_save_clip(main_window.get_instant_replay_plugin());
        popout.set_pinned_top(self.pinned);
        let generation = self.generation;
        let owner = Rc::downgrade(&adapter);
        super::media_fx::detached(&popout, main_window);
        popout.set_maximum(yapfast_core::volume::effective_max_slider());
        let resolve_person = |ad: &Adapter, target: &str| -> String {
            if target == "__local__" {
                target.to_owned()
            } else {
                ad.app
                    .state
                    .voice
                    .participants
                    .iter()
                    .find(|p| p.id == target)
                    .map(|p| p.person.clone())
                    .unwrap_or_else(|| target.to_owned())
            }
        };
        let vol_target_read = target.clone();
        let owner_read = owner.clone();
        let main = main_window.as_weak();
        popout.on_read_volume(move || {
            let vol_id = owner_read
                .upgrade()
                .and_then(|ad| {
                    ad.try_borrow()
                        .ok()
                        .map(|ad| resolve_person(&ad, &vol_target_read))
                })
                .unwrap_or_else(|| vol_target_read.clone());
            main.upgrade()
                .map_or(0, |win| win.invoke_volume_of(vol_id.into(), true))
        });
        let vol_target_adj = target.clone();
        let main = main_window.as_weak();
        let current = owner.clone();
        popout.on_adjust_stream(move |value, done| {
            let vol_id = current.upgrade().and_then(|ad| {
                let ad = ad.borrow();
                (ad.popout.generation == generation && ad.popout.source_alive(&ad.app.state.voice))
                    .then(|| resolve_person(&ad, &vol_target_adj))
            });
            if let (Some(vol_id), Some(win)) = (vol_id, main.upgrade()) {
                win.invoke_volume_changed(vol_id.into(), true, value, done);
            }
        });
        let tick = owner.clone();
        popout.on_frame_ready(move || {
            if let Some(ad) = tick.upgrade()
                && let Ok(ad) = ad.try_borrow()
                && ad.popout.generation == generation
                && ad.window.upgrade().is_none()
                && let Some(id) = ad.popout.active_target()
                && let Some(frame) = ad.converters.borrow().pop_frame(id)
                && let Some(pop) = &ad.popout.window
            {
                pop.set_frame(frame);
            }
        });
        let pin = owner.clone();
        let pop_weak = popout.as_weak();
        popout.on_toggle_pinned(move |pinned| {
            if let Some(ad) = pin.upgrade()
                && let Ok(mut ad) = ad.try_borrow_mut()
                && ad.popout.generation == generation
            {
                ad.popout.pinned = pinned;
                if let Some(pop) = pop_weak.upgrade() {
                    set_topmost(&pop, pinned);
                }
            }
        });
        let open_clip_owner = owner.clone();
        popout.on_open_clip(move || {
            let path = open_clip_owner.upgrade().and_then(|ad| {
                #[cfg(test)]
                {
                    ad.try_borrow_mut().ok().and_then(|mut ad| {
                        let path = (ad.popout.generation == generation)
                            .then(|| ad.popout.clip_notice_path.clone())
                            .flatten()?;
                        ad.revealed_clip_paths.push(path.clone());
                        Some(path)
                    })
                }
                #[cfg(not(test))]
                {
                    ad.try_borrow().ok().and_then(|ad| {
                        (ad.popout.generation == generation)
                            .then(|| ad.popout.clip_notice_path.clone())
                            .flatten()
                    })
                }
            });
            if let Some(path) = path {
                #[cfg(not(test))]
                browser::reveal_in_file_manager(&path);
                #[cfg(test)]
                let _ = path;
            }
        });
        let action = move |stop: bool, clip: bool| {
            let owner = owner.clone();
            slint::Timer::single_shot(Duration::ZERO, move || {
                let Some(owner) = owner.upgrade() else {
                    return;
                };
                let mut ad = owner.borrow_mut();
                if ad.popout.generation != generation {
                    return;
                }
                let Some(id) = ad.popout.target.clone() else {
                    return;
                };
                let valid = ad.popout.source_alive(&ad.app.state.voice);
                let main = ad.window.upgrade();
                if !clip {
                    ad.popout.close_detached();
                    if let Some(main) = &main {
                        main.set_popout_active(false);
                        ad.stream_refresh_needed.set(true);
                        if let Some(wake) = &ad.stream_wake {
                            wake();
                        }
                    } else {
                        *ad.converters.get_mut() = Default::default();
                        ad.release_invisible_video_demand();
                    }
                }
                if !valid {
                    if clip {
                        let msg = i18n::tr(
                            "Could not save clip: stream disconnected or changed.",
                            "Не удалось сохранить клип: стрим отключился или изменился.",
                        );
                        ad.popout.show_clip_notice(msg, false, None);
                    }
                    return;
                }
                let cmd = if clip && ad.layout.instant_replay_plugin {
                    let base = {
                        #[cfg(test)]
                        {
                            ad.clip_dir_override
                                .clone()
                                .map(|dir| {
                                    dir.join(
                                        chrono::Local::now()
                                            .format("clip-%Y%m%d-%H%M%S")
                                            .to_string(),
                                    )
                                })
                                .unwrap_or_else(|| default_clip_base_path(&ad.root))
                        }
                        #[cfg(not(test))]
                        {
                            default_clip_base_path(&ad.root)
                        }
                    };
                    voice::Command::SaveClip {
                        user: id,
                        path: base,
                        at: std::time::Instant::now(),
                        session: ad.app.state.voice.media.session,
                        revision: ad.app.state.voice.stream_revision,
                    }
                } else if stop && id == "__local__" {
                    voice::Command::StopLive
                } else if stop {
                    voice::Command::StopWatching(Some(id))
                } else {
                    return;
                };
                if let Some(window) = main {
                    ad.action(&window, Action::Voice(cmd));
                } else {
                    let effects = ad.app.dispatch(Action::Voice(cmd));
                    ad.execute(effects);
                }
            });
        };
        let stop = action.clone();
        popout.on_stop_watching(move || stop(true, false));
        let clip = action.clone();
        popout.on_save_clip(move || clip(false, true));
        let close = action.clone();
        popout.on_closed(move || close(false, false));
        popout.window().on_close_requested(move || {
            action(false, false);
            slint::CloseRequestResponse::HideWindow
        });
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

    pub(super) fn update_effects(&self, main: &YapfastWindow) {
        if let Some(win) = &self.window {
            let from = main.global::<yapfast_ui::Media>();
            let to = win.global::<yapfast_ui::Media>();
            to.set_video(from.get_video());
            to.set_call(from.get_call());
            win.set_maximum(yapfast_core::volume::effective_max_slider());
            if !from.get_video().enabled {
                win.set_menu_fx(false);
            }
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
        if let Some(popout) = &self.window {
            let live = voice
                .sharing
                .as_ref()
                .is_some_and(|s| s.phase == voice::SharePhase::Live);
            if popout.get_share_live() != live {
                popout.set_share_live(live);
            }
        }
        if self.target.is_some() && self.source_changed(voice) && !self.source_alive(voice) {
            self.close(main_window);
        }
    }

    fn frames<'a>(&self, voice: &'a voice::State) -> Option<&'a Arc<yapfast_core::frames::Frames>> {
        let id = self.active_target()?;
        if id == "__local__" {
            voice.sharing.as_ref().map(|s| &s.frames)
        } else {
            voice
                .watching
                .iter()
                .find(|w| w.user == id)?
                .frames
                .as_ref()
        }
    }
    pub(super) fn source_alive(&self, voice: &voice::State) -> bool {
        let Some(id) = self.active_target() else {
            return false;
        };
        if let Some(old) = &self.source {
            return self
                .frames(voice)
                .is_some_and(|new| old.as_ptr() == Arc::as_ptr(new));
        }
        if id == "__local__" {
            voice.sharing.is_some()
        } else {
            voice.watching.iter().any(|w| w.user == id)
        }
    }
    pub(super) fn source_changed(&mut self, voice: &voice::State) -> bool {
        if !self.source_alive(voice) {
            return true;
        }
        if self.source.is_none()
            && let Some(frames) = self.frames(voice)
        {
            self.source = Some(Arc::downgrade(frames));
            return true;
        }
        false
    }
    pub(super) fn wake(&self) -> Option<Arc<dyn Fn() + Send + Sync>> {
        let weak = self.window.as_ref()?.as_weak();
        let pending = Arc::new(std::sync::atomic::AtomicBool::new(false));
        Some(Arc::new(move || {
            use std::sync::atomic::Ordering;
            if pending.swap(true, Ordering::AcqRel) {
                return;
            }
            let flag = pending.clone();
            if weak
                .upgrade_in_event_loop(move |pop| {
                    flag.store(false, Ordering::Release);
                    pop.invoke_frame_ready();
                })
                .is_err()
            {
                pending.store(false, Ordering::Release);
            }
        }))
    }
    #[cfg(test)]
    pub(super) fn poll_width(&self) -> u32 {
        let pop = self.window.as_ref().unwrap();
        pop.invoke_frame_ready();
        pop.get_frame().size().width
    }

    pub(super) fn show_clip_notice(&mut self, text: &str, ok: bool, path: Option<PathBuf>) {
        self.clip_notice_path = path;
        let Some(popout) = &self.window else {
            return;
        };
        let can_open = ok && self.clip_notice_path.is_some();
        popout.set_clip_notice(text.into());
        popout.set_clip_notice_error(!ok);
        popout.set_clip_notice_can_open(can_open);
        self.clip_notice_timer.stop();
        let weak = popout.as_weak();
        let seconds = if can_open { 8 } else { 5 };
        self.clip_notice_timer.start(
            slint::TimerMode::SingleShot,
            Duration::from_secs(seconds),
            move || {
                if let Some(pop) = weak.upgrade() {
                    pop.set_clip_notice(SharedString::default());
                    pop.set_clip_notice_can_open(false);
                }
            },
        );
    }

    #[cfg(test)]
    pub(super) fn clip_notice_text(&self) -> String {
        self.window
            .as_ref()
            .map(|p| p.get_clip_notice().to_string())
            .unwrap_or_default()
    }

    #[cfg(test)]
    pub(super) fn test_menu_state(&self) -> (bool, bool) {
        self.window
            .as_ref()
            .map(|p| (p.get_menu(), p.get_menu_fx()))
            .unwrap_or((false, false))
    }

    #[cfg(test)]
    pub(super) fn test_window(&self) -> slint::Weak<StreamPopoutWindow> {
        self.window.as_ref().unwrap().as_weak()
    }

    pub(super) fn close_detached(&mut self) {
        self.clip_notice_timer.stop();
        self.clip_notice_path = None;
        if let Some(popout) = self.window.take() {
            let _ = popout.hide();
        }
        self.target = None;
        self.source = None;
        self.generation = self.generation.wrapping_add(1);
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
