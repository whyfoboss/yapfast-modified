//! The window, which closing to the tray drops and opening makes again, and
//! the tray icon that keeps Yapfast running meanwhile, with its session, calls,
//! notifications and sounds.

use std::rc::Weak;

use super::*;
use crate::tray::{Choice, Shown, Tray};

thread_local! {
    /// Where the tray's choices go.
    static SHELL: RefCell<Weak<Shell>> = const { RefCell::new(Weak::new()) };
}

/// Yapfast's window while it's open, and what makes it again.
pub(super) struct Shell {
    window: RefCell<Option<YapfastWindow>>,
    pub(super) adapter: Rc<RefCell<Adapter>>,
    /// Shown in every window: why Yapfast draws with Skia Software, if the GPU failed.
    notice: SharedString,
    gpu: bool,
    /// The renderer setting changed and Yapfast restarts to use it.
    restart: Cell<bool>,
    /// Downloaded update package waiting to run after the desktop event loop ends.
    install_update: RefCell<Option<updater::PendingUpdate>>,
    /// Why a window made after the first failed on the GPU; Yapfast restarts
    /// with Skia Software.
    gpu_failure: RefCell<Option<String>>,
    /// What the closed window showed that the application doesn't keep.
    view: RefCell<Option<View>>,
}

/// Where a closed window's timeline was scrolled to; the layout keeps where
/// the window was.
struct View {
    /// The message at the top of the timeline, unless the newest showed.
    top: Option<SharedString>,
}

impl Shell {
    /// Takes the first window, bound and refreshed, and puts Yapfast in the tray.
    pub(super) fn new(
        window: YapfastWindow,
        adapter: Rc<RefCell<Adapter>>,
        notice: SharedString,
        gpu: bool,
    ) -> Rc<Self> {
        let shell = Rc::new(Self {
            window: RefCell::new(None),
            adapter,
            notice,
            gpu,
            restart: Cell::new(false),
            install_update: RefCell::new(None),
            gpu_failure: RefCell::new(None),
            view: RefCell::new(None),
        });
        shell.watch(&window);
        *shell.window.borrow_mut() = Some(window);
        SHELL.with(|current| *current.borrow_mut() = Rc::downgrade(&shell));
        OPEN.with(|open| {
            *open.borrow_mut() = Some(Box::new(|room| {
                if let Some(shell) = SHELL.with(|shell| shell.borrow().upgrade()) {
                    shell.open_room(room);
                }
            }));
        });
        let tray = Tray::start(chosen);
        let mut adapter = shell.adapter.borrow_mut();
        adapter.tray = tray;
        adapter.show_tray();
        drop(adapter);
        shell
    }

    /// Whether Yapfast ends to restart with another renderer.
    pub(super) fn restarting(&self) -> bool {
        self.restart.get()
    }

    pub(super) fn take_install_update(&self) -> Option<updater::PendingUpdate> {
        self.install_update.borrow_mut().take()
    }

    #[cfg(feature = "discord")]
    pub(super) fn request_install_update(package: updater::PendingUpdate) {
        SHELL.with(|shell| {
            if let Some(shell) = shell.borrow().upgrade() {
                *shell.install_update.borrow_mut() = Some(package);
            }
        });
        let _ = slint::quit_event_loop();
    }

    /// Why a window made late failed on the GPU, if one did.
    pub(super) fn gpu_failure(&self) -> Option<String> {
        self.gpu_failure.borrow_mut().take()
    }

    /// Goes to the tray, as starting at sign-in does: the first window, never
    /// shown, goes, and the next opens where a first one would.
    pub(super) fn start_in_tray(self: &Rc<Self>) {
        // Windows knows at once whether the icon went in. On Linux the bus says
        // a moment later, and without a tray `chosen` opens the window.
        let missing = match self.adapter.borrow().tray.as_ref() {
            None => true,
            Some(tray) => cfg!(windows) && !tray.available(),
        };
        if missing {
            self.show_first();
            return;
        }
        if let Some(window) = self.window.borrow_mut().take() {
            self.adapter.borrow_mut().detach(&window);
            drop(window);
        }
        tracing::info!("started in the tray");
    }

    /// Shows the first window, which started hidden for a tray there wasn't.
    fn show_first(self: &Rc<Self>) {
        let Some(window) = self.window() else {
            return;
        };
        match window.show() {
            Ok(()) => {
                fullscreen::ensure_main_window_not_topmost(&window);
                self.confirm_gpu(&window);
            }
            Err(error) => self.fail_on_gpu(error.to_string()),
        }
    }

    /// As for the first window shown at start: Slint can go on with no window
    /// when the GPU surface fails, so check for the native one.
    fn confirm_gpu(self: &Rc<Self>, window: &YapfastWindow) {
        if !self.gpu {
            return;
        }
        let shell = Rc::downgrade(self);
        let weak = window.as_weak();
        slint::Timer::single_shot(GPU_START_CONFIRMATION, move || {
            if let Some(shell) = shell.upgrade()
                && weak
                    .upgrade()
                    .is_some_and(|window| !window.window().has_winit_window())
            {
                shell.fail_on_gpu("the window did not appear".to_owned());
            }
        });
    }

    /// A window failed to appear: with the GPU, Yapfast restarts with Skia
    /// Software, which shows it.
    fn fail_on_gpu(&self, reason: String) {
        tracing::error!(%reason, "could not show the window");
        if self.gpu {
            *self.gpu_failure.borrow_mut() = Some(reason);
            let _ = slint::quit_event_loop();
        }
    }

    pub(super) fn window(&self) -> Option<YapfastWindow> {
        self.window
            .borrow()
            .as_ref()
            .map(ComponentHandle::clone_strong)
    }

    /// What every window does beyond its callbacks: closes to the tray, and
    /// restarts Yapfast.
    fn watch(self: &Rc<Self>, window: &YapfastWindow) {
        let shell = Rc::downgrade(self);
        window.window().on_close_requested(move || {
            let shell = shell.clone();
            // Not from inside the window's own handler, which drops it.
            slint::Timer::single_shot(Duration::ZERO, move || {
                if let Some(shell) = shell.upgrade() {
                    shell.close();
                }
            });
            slint::CloseRequestResponse::KeepWindowShown
        });
        let shell = Rc::downgrade(self);
        window.on_restart(move || {
            if let Some(shell) = shell.upgrade() {
                shell.restart.set(true);
            }
            let _ = slint::quit_event_loop();
        });
    }

    /// The window's close button: Yapfast goes on in the tray, or without a tray
    /// to show it, or with the setting off, quits.
    pub(super) fn close(&self) {
        let to_tray = {
            let adapter = self.adapter.borrow();
            adapter.layout.close_to_tray.unwrap_or(true)
                && adapter.tray.as_ref().is_some_and(Tray::available)
        };
        if !to_tray {
            tracing::info!("window closed without a tray to close to; quitting");
            let _ = slint::quit_event_loop();
            return;
        }
        self.drop_window();
    }

    /// Drops the window, its component, models' views and renderer, keeping
    /// where it was for the next.
    pub(super) fn drop_window(&self) {
        let Some(window) = self.window.borrow_mut().take() else {
            return;
        };
        let top = window.get_top_item();
        *self.view.borrow_mut() = Some(View {
            top: (!window.invoke_timeline_at_end() && !top.is_empty()).then_some(top),
        });
        let mut adapter = self.adapter.borrow_mut();
        placement::moved(&mut adapter, &window);
        adapter.detach(&window);
        drop(adapter);
        window.window().purge_caches();
        #[cfg(windows)]
        crate::keybinds::clear_focus_window(window.window());
        crate::icon::detach_window_icons(&window);
        // A shown window keeps itself alive; hide it, then drop the last handle.
        let weak = window.as_weak();
        if let Err(error) = window.hide() {
            tracing::warn!(%error, "could not hide the window");
        }
        drop(window);
        crate::icon::cleanup_window_icons();
        FOCUSED.set(false);
        super::SURFACE_PAUSED.set(false);
        i_slint_renderer_skia::yapfast_let_go_of_caches();
        tracing::info!(released = weak.upgrade().is_none(), "window closed");
    }

    /// Brings the window to the front, making it again if it was closed.
    pub(super) fn open(self: &Rc<Self>) -> Option<YapfastWindow> {
        if let Some(window) = self.window() {
            let _ = window.show();
            crate::icon::reapply_window_icon(&window);
            window.window().set_minimized(false);
            fullscreen::ensure_main_window_not_topmost(&window);
            window.window().with_winit_window(|winit| {
                winit.focus_window();
                #[cfg(target_os = "linux")]
                {
                    use slint::winit_030::winit::{
                        raw_window_handle::{HasDisplayHandle, RawDisplayHandle},
                        window::UserAttentionType,
                    };
                    // On Wayland focus_window is a no-op; winit requests
                    // xdg_activation through request_user_attention instead.
                    if winit.display_handle().is_ok_and(|display| {
                        matches!(display.as_raw(), RawDisplayHandle::Wayland(_))
                    }) {
                        winit.request_user_attention(Some(UserAttentionType::Informational));
                    }
                }
            });
            self.adapter.borrow_mut().open_pending_link(&window);
            return Some(window);
        }
        match self.make() {
            Ok(window) => Some(window),
            Err(error) => {
                self.fail_on_gpu(error.to_string());
                None
            }
        }
    }

    /// Keeps a Discord link a later start handed this one until Discord
    /// is online and a window can open it.
    fn queue_link(self: &Rc<Self>, link: String) {
        #[cfg(feature = "discord")]
        if yapfast_core::discord::discord_route(&link).is_some() {
            self.adapter.borrow_mut().pending_link = Some(link);
            return;
        }
        #[cfg(not(feature = "discord"))]
        let _ = link;
        tracing::warn!("a later start handed Yapfast a link it can't open");
    }

    /// Opens the window on a conversation, as a clicked notification does.
    fn open_room(self: &Rc<Self>, room: String) {
        if let Some(window) = self.open() {
            if room == super::updater::UPDATE_NOTIFICATION_ROOM {
                window.set_settings_section(11);
                window.set_settings_open(true);
                return;
            }
            window.set_settings_open(false);
            self.adapter
                .borrow_mut()
                .action(&window, Action::OpenChat(room));
        }
    }

    /// Makes the window again, as the closed one was: the same size and place,
    /// the conversation scrolled to the same message, and everything else from
    /// the application's state.
    fn make(self: &Rc<Self>) -> Result<YapfastWindow, slint::PlatformError> {
        let window = yapfast::window()?;
        let view = self.view.borrow_mut().take();
        let mut adapter = self.adapter.borrow_mut();
        adapter.visibility.stop_timers();
        title_bar::show(&window, adapter.layout.system_title_bar);
        if let Some(placement) = &adapter.layout.window {
            placement::place(&window, placement);
        }
        drop(adapter);
        window.show()?;
        fullscreen::ensure_main_window_not_topmost(&window);
        self.confirm_gpu(&window);
        prepare(&window);
        window.set_graphics_notice(self.notice.clone());
        window.set_gpu_running(self.gpu);
        window.global::<Popup>().set_fade(self.gpu);
        self.adapter.borrow_mut().attach(&window);
        bind_callbacks(&window, &self.adapter);
        watch_window(&window, &self.adapter);
        self.watch(&window);
        self.adapter.borrow_mut().refresh(&window);
        self.adapter.borrow_mut().open_pending_link(&window);
        let adapter = self.adapter.borrow();
        let state = &adapter.app.state;
        if let Some(top) = view.and_then(|view| view.top)
            && let Some(index) = state
                .messages
                .iter()
                .position(|message| message.item == top.as_str())
        {
            show_message(&window, index, &top, false);
        }
        if state.shows_text() {
            window.invoke_focus_composer();
        }
        drop(adapter);
        *self.window.borrow_mut() = Some(window.clone_strong());
        tracing::info!("window opened again");
        Ok(window)
    }

    /// Does what a button in the window would, with the window or without it.
    fn act(&self, action: Action) {
        let mut adapter = self.adapter.borrow_mut();
        match self.window() {
            Some(window) => adapter.action(&window, action),
            None => {
                let effects = adapter.app.dispatch(action);
                adapter.execute(effects);
                adapter.show_tray();
            }
        }
    }
}

/// Makes the window again where it was, on Appearance as the setting that
/// asked for it, for a change Slint can't make to the shown window.
pub(super) fn remake_window() {
    let Some(shell) = SHELL.with(|shell| shell.borrow().upgrade()) else {
        return;
    };
    shell.drop_window();
    if let Some(window) = shell.open() {
        window.set_settings_section(7);
        window.set_settings_open(true);
    }
}

/// Yapfast started again on this folder, and the new start asked for the
/// window: shows it, taking the focus with the token the desktop gave that
/// start.
pub(super) fn launched(launch: crate::instance::Launch) {
    let crate::instance::Launch { token, link } = launch;
    let Some(shell) = SHELL.with(|shell| shell.borrow().upgrade()) else {
        return;
    };
    tracing::info!("Yapfast started again; showing the window");
    if let Some(link) = link {
        shell.queue_link(link);
    }
    let Some(window) = shell.window() else {
        crate::instance::give_next_window(token);
        shell.open();
        return;
    };
    shell.open();
    #[cfg(target_os = "linux")]
    if let Some(token) = token {
        window
            .window()
            .with_winit_window(|winit| crate::instance::activate(winit, &token));
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (window, token);
}

/// What the person chose in the tray.
fn chosen(choice: Choice) {
    let Some(shell) = SHELL.with(|shell| shell.borrow().upgrade()) else {
        return;
    };
    match choice {
        Choice::Open => {
            shell.open();
        }
        Choice::Disconnect => shell.act(Action::Voice(voice::Command::Leave)),
        Choice::Quit => {
            let _ = slint::quit_event_loop();
        }
        Choice::Available => {
            let available = shell
                .adapter
                .borrow()
                .tray
                .as_ref()
                .is_some_and(Tray::available);
            match shell.window() {
                Some(window) => window.set_tray_available(available),
                // Without a tray to open it from, the window can't stay closed.
                None if !available => {
                    tracing::info!("the tray went; opening the window");
                    shell.open();
                }
                None => {}
            }
        }
    }
}

impl Adapter {
    /// The window closed: what only it used stops with it. The models stay, so
    /// the next window shows them without building them again.
    pub(super) fn detach(&mut self, window: &YapfastWindow) {
        self.save_scroll_snapshot(window);
        self.scroll_room = None;
        self.pending_scroll_restore = None;
        self.flush_layout();
        self.visibility.stop_timers();
        self.stop_resource_monitor(Some(window));
        self.fullscreen.reset();
        self.converters
            .get_mut()
            .detach(&self.app.state.voice, &self.popout);
        self.stream_wake = None;
        self.clear_presented_frames(window);
        self.release_invisible_video_demand();
        self.media_cover_source = None;
        crate::keybinds::pause(false);
        self.meter = None;
        #[cfg(feature = "discord")]
        {
            self.gate_meter = None;
        }
        self.stop_camera_test(Some(window), false);
        self.cancel_voice_recording(Some(window));
        self.viewer_image = None;
        if let Some(dialog) = self.dialog.take() {
            dialog.abort();
        }
        pictures::sweep_now(true);
        if self.pictures.capacity() > self.pictures.len().saturating_mul(2) + 64 {
            self.pictures.shrink_to_fit();
        }
        self.window = slint::Weak::default();
        #[cfg(windows)]
        self.visibility
            .schedule_memory_release(&self.runtime, super::visibility::MINIMIZED_DEBOUNCE);
        #[cfg(not(windows))]
        slint::Timer::single_shot(Duration::from_millis(500), || release_memory(|| true));
    }

    /// Rings for a DM call that rings this account, except in Do Not Disturb,
    /// which shows the call without ringing.
    pub(super) fn ring(&mut self) {
        #[cfg(feature = "discord")]
        {
            let state = &self.app.state;
            if ringing(state).next().is_none()
                || state.do_not_disturb()
                || self.streamer_mode_active()
            {
                self.ringer = None;
            } else if self.ringer.is_none() {
                self.ringer = yapfast_core::ring::Ringer::start(
                    yapfast_core::ring::Tone::Incoming,
                    state.voice.speaker.as_deref(),
                )
                .inspect_err(|error| tracing::warn!(%error, "could not ring"))
                .ok();
            }
        }
    }

    /// Updates only the native taskbar unread badge without mutating Slint
    /// properties (safe while the window surface is paused/occluded).
    pub(super) fn show_taskbar_badge(&self, window: &YapfastWindow) {
        let badge_count = if self.layout.taskbar_unread_badge.unwrap_or(true) {
            unread_badge_count(&self.app.state.rooms)
        } else {
            0
        };
        crate::icon::set_unread_badge(window, badge_count);
    }

    /// The window's title, counting the mentions waiting, as a browser
    /// tab's does; every message in a DM counts as one.
    pub(super) fn show_title(&self, window: &YapfastWindow) {
        let waiting: u64 = self.app.state.rooms.iter().map(|room| room.mentions).sum();
        let title = match waiting {
            0 => "Yapfast".to_owned(),
            1..=99 => format!("({waiting}) Yapfast"),
            _ => "(99+) Yapfast".to_owned(),
        };
        if window.get_window_title() != title.as_str() {
            window.set_window_title(title.into());
        }
        self.show_taskbar_badge(window);
    }

    /// The tray icon's unread dot, for a mention or an unread DM as Discord
    /// counts them, and Disconnect in its menu during a call.
    pub(super) fn show_tray(&self) {
        let state = &self.app.state;
        let Some(tray) = &self.tray else { return };
        tray.show(Shown {
            unread: state
                .rooms
                .iter()
                .any(|room| room.mentions > 0 || (room.direct && !room.muted && room.unread > 0)),
            call: state.voice.active(),
        });
    }
}

impl Drop for Shell {
    fn drop(&mut self) {
        if let Some(window) = self.window.borrow_mut().take() {
            crate::icon::detach_window_icons(&window);
            drop(window);
        }
        crate::icon::cleanup_window_icons();
    }
}

pub(super) fn unread_badge_count(rooms: &[std::sync::Arc<yapfast_core::chat::ChatRoom>]) -> u64 {
    rooms
        .iter()
        .map(|room| {
            if room.direct && !room.muted {
                room.mentions.max(room.unread)
            } else {
                room.mentions
            }
        })
        .sum()
}

/// Gives back memory freed with the window. On Linux glibc keeps freed heap
/// for reuse until trimmed. On Windows `trim()` runs `HeapOptimizeResources`
/// and `SetProcessWorkingSetSize` trims pages the window used without blocking
/// on a synchronous `HeapCompact`.
pub(super) fn release_memory(still_hidden: impl Fn() -> bool) {
    if !still_hidden() {
        return;
    }
    trim();
    #[cfg(windows)]
    if still_hidden() {
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, SetProcessWorkingSetSize};
        // SAFETY: acts on this process's own working set; -1 asks Windows to
        // trim unneeded pages.
        let ok = unsafe { SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX) };
        if ok == 0 {
            tracing::debug!(
                error = %std::io::Error::last_os_error(),
                "SetProcessWorkingSetSize trim failed"
            );
        }
    }
    tracing::info!("memory released");
}
