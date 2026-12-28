//! Slint presentation and event-loop adapter for the shared application.
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    path::PathBuf,
    rc::Rc,
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result};
use slint::{
    ComponentHandle, Model, ModelRc, SharedString, VecModel, winit_030::WinitWindowAccessor,
};
use yapfast_core::{
    application::{
        Action, AddFriend, AppState, Application, BAN_HISTORY, ChannelAsk, ChannelInput,
        ClearAfter, Compose, Cosmetics, DmScreen, Effect, INVITE_AGES, INVITE_USES, ListedCategory,
        MenuChoice, Navigation, NewDm, PersonAsk, Place, ProfileText, ProfileView, Relation,
        RoleInput, Search, StickerUse, TIMEOUT_TIMES,
    },
    backend::Backend,
    chat::{
        ChannelKind, ChannelSettings, ChatMessage, Command, Delivery, EmbedField, Event, Picture,
        Placement, Presence, ProfilePicture, ProfileRole, Reacts, Role, VideoCommand,
    },
    clock, discord, links, mention,
    meter::{self, InputMeter},
    network::Network,
    runtime::BackgroundRuntime,
    sounds::{self, Sound, SoundSet},
    spoiler,
    voice::{self, Phase},
};

use crate::drop::Drag;
use crate::{autostart, custom_emoji, emoji, emoji_text, graphics, zoom};

#[cfg(feature = "discord")]
mod account_settings;
mod app_commands;
mod appearance;
mod away;
mod browser;
mod call_link;
mod call_timer;
mod callbacks;
mod channel_settings;
mod custom_sounds;
mod emoji_animation;
mod emoji_grid;
mod font;
mod fullscreen;
mod games;
mod gifs;
mod i18n;
mod keybinds;
mod media_fx;
mod menus;
mod messages;
mod monitor;
#[cfg(windows)]
mod move_loop;
mod name_style;
mod overlay;
mod pictures;
mod placement;
mod polls;
mod popout;
mod profile;
mod refresh;
mod search;
mod server_settings;
mod settings_search;
mod shell;
mod stickers;
mod tabs;
mod theme;
mod theme_pkg;
mod tiles;
mod title_bar;
mod updater;
mod visibility;
mod yapfast;

pub use updater::launch_installer as launch_update_installer;

use callbacks::bind_callbacks;
use messages::*;
pub(crate) use pictures::picture as slint_image;
use pictures::*;
use profile::*;
use refresh::{AccountCardShown, Reach, SidebarShown, SwitcherShown};
use tiles::{Focus, Pip, Stage, Tiles};
use yapfast_ui::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum WindowKind {
    Main,
    Popout,
    #[cfg_attr(any(test, windows), allow(dead_code))]
    Overlay,
}

thread_local! {
    pub(super) static NEXT_WINDOW_KIND: Cell<WindowKind> = const { Cell::new(WindowKind::Main) };
}

/// How the desktop window ended.
pub enum Exit {
    Closed,
    /// GPU rendering failed; restart with Skia Software for this reason.
    UseSoftware(String),
    /// The renderer setting changed; restart to use it.
    Restart,
    /// Launch a verified downloaded update installer and restart.
    InstallUpdate(updater::PendingUpdate),
}

/// Slint releases the first window after at most 500 ms of desktop appearance
/// queries; this leaves time for the window, its GPU surface and first frames.
/// Skia disables partial repainting while a rendering notifier is installed,
/// so startup is confirmed by the native window rather than by a frame.
const GPU_START_CONFIRMATION: Duration = Duration::from_secs(3);

// Flickable animates a discrete wheel step for 180 ms.
const WHEEL_HOVER_DELAY: Duration = Duration::from_millis(200);
// Viewport movement within this window after a wheel event counts as wheel-driven scrolling.
const WHEEL_SCROLL_WINDOW: Duration = Duration::from_millis(300);

#[derive(Default)]
struct WheelHover {
    cursor: Rc<Cell<Option<slint::winit_030::winit::dpi::PhysicalPosition<f64>>>>,
    last_wheel: Cell<Option<std::time::Instant>>,
    timer: slint::Timer,
    recover_timer: slint::Timer,
}

impl WheelHover {
    fn note_wheel(&self) {
        if self.cursor.get().is_some() {
            self.last_wheel.set(Some(std::time::Instant::now()));
        }
    }

    fn recover(&self, window: &YapfastWindow) {
        if self.timer.running() || self.recover_timer.running() || self.cursor.get().is_none() {
            return;
        }
        let window = window.as_weak();
        let cursor = self.cursor.clone();
        self.recover_timer
            .start(slint::TimerMode::SingleShot, Duration::ZERO, move || {
                let Some(window) = window.upgrade() else {
                    return;
                };
                if !window.global::<Tip>().get_wheel_scrolling()
                    && !window.get_browsing()
                    && let Some(position) = cursor.get()
                {
                    let position =
                        position.to_logical::<f32>(f64::from(window.window().scale_factor()));
                    window
                        .window()
                        .dispatch_event(slint::platform::WindowEvent::PointerMoved {
                            position: slint::LogicalPosition::new(position.x, position.y),
                        });
                }
            });
    }

    fn viewport_scrolled(&self, window: &YapfastWindow) {
        if self.cursor.get().is_some()
            && self
                .last_wheel
                .get()
                .is_some_and(|at| at.elapsed() <= WHEEL_SCROLL_WINDOW)
        {
            self.recover_timer.stop();
            self.scroll(window);
        }
    }

    fn scroll(&self, window: &YapfastWindow) {
        if self.timer.running() {
            self.timer.restart();
            return;
        }
        let tip = window.global::<Tip>();
        tip.set_wheel_scrolling(true);
        tip.set_text(SharedString::default());
        window.invoke_clear_message_hover();
        let window = window.as_weak();
        let cursor = self.cursor.clone();
        self.timer
            .start(slint::TimerMode::SingleShot, WHEEL_HOVER_DELAY, move || {
                let Some(window) = window.upgrade() else {
                    return;
                };
                window.global::<Tip>().set_wheel_scrolling(false);
                if let Some(position) = cursor.get()
                    && !window.get_browsing()
                {
                    let position =
                        position.to_logical::<f32>(f64::from(window.window().scale_factor()));
                    window
                        .window()
                        .dispatch_event(slint::platform::WindowEvent::PointerMoved {
                            position: slint::LogicalPosition::new(position.x, position.y),
                        });
                }
            });
    }

    fn leave(&self, window: &YapfastWindow) {
        self.cursor.set(None);
        self.last_wheel.set(None);
        self.timer.stop();
        self.recover_timer.stop();
        let tip = window.global::<Tip>();
        tip.set_text(SharedString::default());
        tip.set_wheel_scrolling(false);
    }
}

pub fn run(
    runtime: BackgroundRuntime,
    root: PathBuf,
    preview: bool,
    renderer: Option<graphics::Renderer>,
    gpu_failure: Option<String>,
    background: bool,
    open_link: Option<String>,
) -> Result<Exit> {
    let (plan, placement, system_title_bar, active_proxy, mut instance, startup_layout) = {
        let mut layout = Layout::read(&root);
        apply_network_bypass(&layout);
        let active_proxy = apply_startup_network(&layout);
        let _ = apply_network_prime(&layout);
        let instance = if preview {
            crate::instance::Instance::default()
        } else {
            match crate::instance::claim(
                &root,
                !layout.multiple_windows,
                background,
                open_link.clone(),
            ) {
                crate::instance::Start::Run(instance) => instance,
                crate::instance::Start::Handed => return Ok(Exit::Closed),
            }
        };
        let plan = graphics::plan(renderer, layout.gpu_rendering, gpu_failure);
        if plan.forget_gpu {
            layout.gpu_rendering = false;
            layout.write(&root);
        }
        let default_theme = crate::ui::yapfast::enabled().then_some("bonfire");
        let (palette_id, chosen) = theme::chosen(
            layout.theme.as_deref().or(default_theme),
            &layout.custom_themes,
        );
        let chosen = theme::adapt_for_ui(layout.ui_theme.as_deref(), palette_id, chosen);
        let app_source =
            layout.resolve_icon_source(&root, &layout.app_icon, chosen, layout.ui_theme.as_deref());
        let tray_source = if layout.tray_uses_app_icon.unwrap_or(true) {
            app_source.clone()
        } else {
            layout.resolve_icon_source(&root, &layout.tray_icon, chosen, layout.ui_theme.as_deref())
        };
        crate::icon::set_initial_source(app_source);
        crate::tray::set_icon_source(tray_source);
        let placement = layout.window;
        let system_title_bar = layout.system_title_bar;
        title_bar::choose(system_title_bar);
        (
            plan,
            placement,
            system_title_bar,
            active_proxy,
            instance,
            layout,
        )
    };
    decode_into_slint_buffers();
    pictures::make_frames_in_slint_buffers();
    // Request the graphics API explicitly so Slint cannot silently replace a
    // failed GPU surface; Yapfast owns the fallback and tells the user about it.
    // Windows draws the GPU setting with Direct3D 12; see [`graphics`].
    let selector = slint::BackendSelector::new().backend_name("winit".into());
    let (selector, renderer) = match plan.renderer {
        graphics::Renderer::Gpu if cfg!(windows) => (
            selector.renderer_name("skia".into()).require_d3d(),
            "skia-direct3d",
        ),
        graphics::Renderer::Gpu => (selector.renderer_name("skia-opengl".into()), "skia-opengl"),
        graphics::Renderer::Software => (
            selector.renderer_name("skia-software".into()),
            "skia-software",
        ),
    };
    selector
        .with_winit_window_attributes_hook(|attributes| match NEXT_WINDOW_KIND.get() {
            WindowKind::Main => crate::instance::attributes(title_bar::attributes(
                crate::icon::attributes(attributes),
            ))
            .with_window_level(slint::winit_030::winit::window::WindowLevel::Normal),
            WindowKind::Popout => crate::icon::attributes(attributes)
                .with_decorations(true)
                .with_resizable(true),
            WindowKind::Overlay => {
                let attrs = attributes
                    .with_transparent(true)
                    .with_decorations(false)
                    .with_resizable(false)
                    .with_active(false);
                #[cfg(windows)]
                {
                    use slint::winit_030::winit::platform::windows::WindowAttributesExtWindows;
                    attrs.with_skip_taskbar(true)
                }
                #[cfg(not(windows))]
                {
                    attrs
                }
            }
        })
        .select()
        .context("could not select the Slint desktop backend")?;
    slint::set_xdg_app_id(crate::icon::APP_ID).context("could not set Yapfast's app ID")?;
    let gpu = plan.renderer == graphics::Renderer::Gpu;
    let failed = |error: slint::PlatformError, context: &'static str| -> Result<Exit> {
        let reason = error.to_string();
        if gpu {
            tracing::error!(%reason, "GPU rendering failed; restarting with Skia Software");
            Ok(Exit::UseSoftware(reason))
        } else {
            Err(anyhow::Error::new(error).context(context))
        }
    };
    // Started at sign-in, Yapfast goes to the tray with the saved session.
    // Without one there's nothing to do there but sign in, which needs the window.
    let background_restore = (background && open_link.is_none() && !preview)
        .then(|| yapfast_core::chat::can_restore(&root));
    let hidden = background_restore == Some(true);
    // Before the window maps, as the desktop looks up its icon then.
    #[cfg(target_os = "linux")]
    if !preview {
        crate::desktop_entry::install();
    }
    let window = match yapfast::window() {
        Ok(window) => window,
        Err(error) => return failed(error, "could not create the Yapfast window"),
    };
    title_bar::show(&window, system_title_bar);
    if let Some(placement) = &placement {
        placement::place(&window, placement);
    }
    if !hidden && let Err(error) = window.show() {
        return failed(error, "could not show Yapfast");
    }
    tracing::debug!(target: "yapfast_startup", hidden, "desktop window created");
    if !preview {
        AUTOSTART.set(autostart::SUPPORTED);
        PROTOCOL.set(cfg!(feature = "discord") && crate::protocol::SUPPORTED);
        // A native test window or isolated `--data-dir` instance must not
        // repoint the desktop's link handler or sign-in entry to it.
        if !isolated_display() && autostart::should_refresh_system_integrations(std::env::args()) {
            if PROTOCOL.get() {
                crate::protocol::refresh(&root);
            }
            autostart::refresh();
        }
    }
    prepare(&window);
    let adapter = Adapter::new_with_layout(Arc::new(runtime), root, &window, startup_layout)?;
    {
        let mut guard = adapter.borrow_mut();
        guard.active_proxy = active_proxy;
        sync_proxy_restart_flag(&window, &guard.layout, &guard.active_proxy);
        sync_network_connectivity_ui(&window, &guard.layout, &guard.active_proxy, false);
    }
    bind_callbacks(&window, &adapter);
    watch_window(&window, &adapter);
    adapter.borrow_mut().watch_away();
    adapter.borrow_mut().watch_keybinds(&window);
    adapter.borrow_mut().start_background_watchers(&window);
    adapter.borrow().show_protocol(&window);
    if !preview && adapter.borrow().layout.auto_update {
        let weak_ctrl = adapter.clone();
        let weak_win = window.as_weak();
        slint::Timer::single_shot(Duration::from_secs(4), move || {
            updater::start_check(&weak_ctrl, &weak_win, false);
        });
        updater::sync_periodic_timer(&adapter, &window.as_weak(), preview);
    }
    if !preview {
        adapter.borrow_mut().pending_link = open_link;
    }
    if preview {
        adapter.borrow_mut().action(&window, Action::Preview);
    } else if background_restore
        .unwrap_or_else(|| yapfast_core::chat::can_restore(&adapter.borrow().root))
    {
        window.set_restore_available(true);
        adapter.borrow_mut().action(&window, Action::Restore);
    } else {
        adapter.borrow_mut().refresh(&window);
        window.invoke_focus_sign_in();
    }
    let notice = SharedString::from(plan.notice.unwrap_or_default());
    window.set_graphics_notice(notice.clone());
    window.set_gpu_running(gpu);
    window.global::<Popup>().set_fade(gpu);
    // Slint 1.18 keeps its event loop running when it creates a window late and
    // the GPU surface fails, leaving no window. Check for the native window.
    let missing_window = Rc::new(Cell::new(false));
    if gpu && !hidden {
        let missing_window = missing_window.clone();
        let weak = window.as_weak();
        // A window already closed to the tray had appeared.
        slint::Timer::single_shot(GPU_START_CONFIRMATION, move || {
            if weak
                .upgrade()
                .is_some_and(|window| !window.window().has_winit_window())
            {
                missing_window.set(true);
                let _ = slint::quit_event_loop();
            }
        });
    }
    let shell = shell::Shell::new(window, adapter.clone(), notice, gpu);
    if hidden {
        shell.start_in_tray();
    }
    instance.listen(|launch| {
        let _ = slint::invoke_from_event_loop(move || shell::launched(launch));
    });
    tracing::info!(renderer, hidden, "starting the Slint desktop window");
    let _control = test_control().map(|path| control(path, shell.clone()));
    // Until quit: closing the window to the tray doesn't end Yapfast.
    let result = slint::run_event_loop_until_quit();
    let restart = shell.restarting();
    let install_update = shell.take_install_update();
    let late_gpu_failure = shell.gpu_failure();
    drop(shell);
    let mut adapter = adapter.borrow_mut();
    if adapter.layout_dirty {
        adapter.layout.write(&adapter.root);
        adapter.layout_dirty = false;
    }
    placement::flush(&adapter);
    // The icon goes before Yapfast does, not when Windows next looks at it.
    adapter.overlay_track_timer.stop();
    adapter.overlay.hide();
    adapter.tray = None;
    adapter.stop_backend();
    #[cfg(feature = "discord")]
    yapfast_core::yapfast_discord::net::shutdown_connectivity();
    // A window made late, as from the tray after starting in it, failed on the GPU.
    if result.is_ok()
        && let Some(reason) = late_gpu_failure
    {
        tracing::error!(%reason, "GPU rendering failed; restarting with Skia Software");
        return Ok(Exit::UseSoftware(reason));
    }
    match result {
        Err(error) => failed(error, "Slint's desktop event loop failed"),
        Ok(()) if missing_window.get() => failed(
            "the window did not appear".into(),
            "Yapfast's window did not appear",
        ),
        Ok(()) if install_update.is_some() => Ok(Exit::InstallUpdate(install_update.unwrap())),
        Ok(()) if restart => Ok(Exit::Restart),
        Ok(()) => Ok(Exit::Closed),
    }
}

/// Only the private test compositor can request a different initial size.
fn isolated_display() -> bool {
    std::env::var("YAPFAST_FRAMEWORK_ISOLATED_DISPLAY").as_deref() == Ok("1")
}

fn prepare(window: &YapfastWindow) {
    window.set_build_version(env!("CARGO_PKG_VERSION").into());
    // The entry is the setting, so each window reads it as it is.
    let autostart = AUTOSTART.get();
    let autostart_mode = if autostart {
        autostart::mode()
    } else {
        autostart::Mode::Off
    };
    window.set_autostart_available(autostart);
    window.set_start_on_sign_in(autostart && autostart_mode != autostart::Mode::Off);
    if autostart && autostart_mode != autostart::Mode::Off {
        window.set_start_minimized(autostart_mode == autostart::Mode::Minimized);
    }
    window.set_autostart_note(autostart_hint(autostart));
    // Without Matrix everything is Discord's, so its badge would say nothing.
    window
        .global::<Badges>()
        .set_discord(cfg!(feature = "matrix"));
    if isolated_display()
        && let Ok(size) = std::env::var("YAPFAST_UI_TEST_SIZE")
        && let Some((width, height)) = size.split_once('x')
        && let (Ok(width), Ok(height)) = (width.parse::<u32>(), height.parse::<u32>())
        && width >= 800
        && height >= 560
    {
        window
            .window()
            .set_size(slint::PhysicalSize::new(width, height));
    }
    window.set_emoji_font(emoji::family().into());
    emoji_text::register();
    window
        .global::<Twemoji>()
        .on_text(|text| emoji_text::text(&text).into());
    copy_whole_messages(window);
    mark_autoscrolls(window);
    type_anywhere(window);
}

pub(super) fn autostart_hint(available: bool) -> SharedString {
    if available && autostart::disabled_by_system() {
        i18n::tr(
            "Autostart is disabled in system Startup Apps (Task Manager). Turn it on here or there to re-enable.",
            "Автозапуск отключён в системных настройках «Автозагрузка» (Диспетчер задач). Включите его здесь или там, чтобы снова активировать.",
        )
        .into()
    } else {
        SharedString::default()
    }
}

const DEFAULT_PRIME_PACKETS: &str = "00, 01";
const DEFAULT_PRIME_DELAY_MS: u32 = 50;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum DiscordBypassSetting {
    #[default]
    AutoTurkey,
    Off,
}

impl DiscordBypassSetting {
    fn from_index(index: i32) -> Self {
        match index {
            1 => Self::Off,
            _ => Self::AutoTurkey,
        }
    }

    fn to_index(self) -> i32 {
        match self {
            Self::AutoTurkey => 0,
            Self::Off => 1,
        }
    }

    #[cfg(feature = "discord")]
    fn to_mode(self) -> yapfast_core::yapfast_discord::connectivity::BypassMode {
        match self {
            Self::AutoTurkey => yapfast_core::yapfast_discord::connectivity::BypassMode::AutoTurkey,
            Self::Off => yapfast_core::yapfast_discord::connectivity::BypassMode::Off,
        }
    }
}

fn apply_network_bypass(layout: &Layout) {
    #[cfg(feature = "discord")]
    {
        yapfast_core::yapfast_discord::net::set_bypass_mode(layout.discord_bypass.to_mode());
    }
    #[cfg(not(feature = "discord"))]
    {
        let _ = layout;
    }
}

fn sync_network_connectivity_ui(
    window: &YapfastWindow,
    layout: &Layout,
    active_proxy: &str,
    reconnect_needed: bool,
) {
    window.set_discord_bypass_mode(layout.discord_bypass.to_index());
    window.set_discord_bypass_reconnect_needed(reconnect_needed);

    #[cfg(feature = "discord")]
    {
        use yapfast_core::yapfast_discord::connectivity::{
            BypassKind, BypassMode, FailureStage, Stage, StageStatus,
        };

        let snap = yapfast_core::yapfast_discord::net::connectivity_snapshot();
        let mut notes = Vec::new();
        if !active_proxy.trim().is_empty() {
            notes.push(i18n::tr(
                "Manual proxy takes precedence for Discord HTTPS, Gateway WebSockets, and media/CDN. If the manual proxy fails, automatic bypass will not silently bypass it. Voice & Go Live UDP stays direct (not proxied).",
                "Ручной прокси имеет приоритет для Discord HTTPS, Gateway WebSocket и медиа/CDN. При ошибке ручного прокси автообход не обходит его молча. Голосовой и видео UDP-трафик идёт напрямую (без прокси).",
            ));
        }
        if layout.voice_udp_prime {
            notes.push(i18n::tr(
                "Custom UDP priming packets and delay are enabled and take precedence over automatic UDP recovery.",
                "Включены ручные настройки UDP priming — они имеют приоритет над автоматическим восстановлением UDP.",
            ));
        }
        if reconnect_needed {
            notes.push(i18n::tr(
                "Mode changed. Click Reconnect to apply it to the active Discord session (or rejoin an active call/stream).",
                "Режим изменён. Нажмите «Переподключиться», чтобы применить его к активной сессии Discord (для текущего звонка или стрима — переподключитесь к каналу).",
            ));
        }
        window.set_discord_bypass_override_note(notes.join(" ").into());

        let fmt_failure = |stage: FailureStage| -> &'static str {
            match stage {
                FailureStage::Dns => i18n::tr("DNS resolution failed", "сбой DNS"),
                FailureStage::Tcp => i18n::tr("TCP unreachable", "TCP недоступен"),
                FailureStage::TlsHandshake => {
                    i18n::tr("TLS handshake blocked/stalled", "сбой TLS handshake")
                }
                FailureStage::Certificate => {
                    i18n::tr("TLS certificate rejected", "сертификат TLS отклонён")
                }
                FailureStage::UdpDiscovery => {
                    i18n::tr("UDP address discovery failed", "сбой UDP discovery")
                }
                FailureStage::ManualProxy => {
                    i18n::tr("manual proxy failed", "ошибка ручного прокси")
                }
                FailureStage::Cancelled => i18n::tr("cancelled", "отменено"),
            }
        };

        let fmt_bypass = |kind: BypassKind| -> &'static str {
            match kind {
                BypassKind::Doh => i18n::tr("DoH", "DoH"),
                BypassKind::TlsFragment => i18n::tr("TLS split", "фрагментация TLS"),
                BypassKind::DohAndTlsFragment => {
                    i18n::tr("DoH + TLS split", "DoH + фрагментация TLS")
                }
                BypassKind::AutoUdpPrime => i18n::tr("auto UDP priming", "авто UDP priming"),
                BypassKind::ManualUdpPrime => i18n::tr("manual UDP priming", "ручной UDP priming"),
            }
        };

        let fmt_stage = |status: StageStatus| -> String {
            match status {
                StageStatus::Untested => i18n::tr("Not tested", "Не проверялось").to_owned(),
                StageStatus::Direct => i18n::tr(
                    "Direct (bypass not needed)",
                    "Напрямую (обход не потребовался)",
                )
                .to_owned(),
                StageStatus::BypassUsed(kind) => format!(
                    "{} ({})",
                    i18n::tr("Bypass used", "Использован обход"),
                    fmt_bypass(kind)
                ),
                StageStatus::ManualProxy => {
                    i18n::tr("Via manual proxy", "Через ручной прокси").to_owned()
                }
                StageStatus::Failed(reason) => {
                    format!("{}: {}", i18n::tr("Failed", "Ошибка"), fmt_failure(reason))
                }
            }
        };

        let mode_line = match snap.mode {
            BypassMode::AutoTurkey => i18n::tr("Mode: Auto", "Режим: Авто"),
            BypassMode::Off => i18n::tr("Mode: Off", "Режим: Выкл."),
        };

        let media_note = if snap.voice_media_outbound || snap.voice_media_inbound {
            format!(
                " [{}]",
                match (snap.voice_media_outbound, snap.voice_media_inbound) {
                    (true, true) => i18n::tr("media in+out ok", "медиа вход+выход ОК"),
                    (true, false) => i18n::tr("media out ok", "медиа выход ОК"),
                    (false, true) => i18n::tr("media in ok", "медиа вход ОК"),
                    (false, false) => "",
                }
            )
        } else {
            String::new()
        };

        let mut lines = vec![
            mode_line.to_owned(),
            format!("{}: {}", i18n::tr("DNS", "DNS"), fmt_stage(snap.dns)),
            format!("{}: {}", i18n::tr("API", "API"), fmt_stage(snap.api)),
            format!(
                "{}: {}",
                i18n::tr("Gateway", "Gateway"),
                fmt_stage(snap.gateway)
            ),
            format!(
                "{}: {}",
                i18n::tr("CDN / Media", "CDN / Медиа"),
                fmt_stage(snap.cdn)
            ),
            format!(
                "{}: {}{}",
                i18n::tr("Voice / Go Live", "Голос / Go Live"),
                fmt_stage(snap.voice_stream),
                media_note
            ),
        ];

        if let Some((stage, reason)) = snap.first_failure {
            let stage_name = match stage {
                Stage::Dns => i18n::tr("DNS", "DNS"),
                Stage::Api => i18n::tr("API", "API"),
                Stage::Gateway => i18n::tr("Gateway", "Gateway"),
                Stage::Cdn => i18n::tr("CDN / Media", "CDN / Медиа"),
                Stage::VoiceStream => i18n::tr("Voice / Go Live", "Голос / Go Live"),
            };
            lines.push(format!(
                "{}: {} ({})",
                i18n::tr("First failing stage", "Первый этап с ошибкой"),
                stage_name,
                fmt_failure(reason)
            ));
        }

        window.set_discord_bypass_has_failure(snap.first_failure.is_some());
        window.set_discord_bypass_status_text(lines.join("\n").into());
    }
    #[cfg(not(feature = "discord"))]
    {
        window.set_discord_bypass_override_note(SharedString::default());
        window.set_discord_bypass_has_failure(false);
        window.set_discord_bypass_status_text(SharedString::default());
    }
}

fn apply_startup_network(layout: &Layout) -> String {
    let raw = layout.network_proxy.as_deref().unwrap_or("").trim();
    #[cfg(feature = "discord")]
    {
        if raw.is_empty() {
            yapfast_core::yapfast_discord::net::set_proxy(None);
            return String::new();
        }
        match yapfast_core::yapfast_discord::net::Proxy::parse(raw) {
            Ok(proxy) => {
                tracing::info!(proxy = %proxy.redacted(), "configured Discord network proxy");
                yapfast_core::yapfast_discord::net::set_proxy(Some(proxy));
                raw.to_owned()
            }
            Err(error) => {
                tracing::warn!(%error, "ignoring invalid saved proxy URL");
                yapfast_core::yapfast_discord::net::set_proxy(None);
                String::new()
            }
        }
    }
    #[cfg(not(feature = "discord"))]
    {
        let _ = raw;
        String::new()
    }
}

#[cfg(feature = "discord")]
fn translate_prime_error(err: &anyhow::Error) -> String {
    let msg = err.to_string();
    if msg.contains("empty") {
        i18n::tr(
            "Enter at least one hex byte or clear the custom first packet.",
            "Введите хотя бы один hex-байт или очистите поле кастомного первого пакета.",
        )
        .to_owned()
    } else if msg.contains("even number") {
        i18n::tr(
            "Each hex packet must have an even number of hex digits (e.g. 00, deadbeef).",
            "Каждый hex-пакет должен содержать чётное число цифр (например, 00, deadbeef).",
        )
        .to_owned()
    } else if msg.contains("At most") {
        i18n::tr(
            "Too many priming packets (maximum 16).",
            "Слишком много priming-пакетов (максимум 16).",
        )
        .to_owned()
    } else if msg.contains("at most") {
        i18n::tr(
            "Each priming packet must be at most 1200 bytes.",
            "Размер одного priming-пакета не должен превышать 1200 байт.",
        )
        .to_owned()
    } else {
        i18n::tr(
            "Packets must be comma-separated hex bytes (e.g. 00, 01).",
            "Пакеты должны быть указаны как hex-байты через запятую (например, 00, 01).",
        )
        .to_owned()
    }
}

#[cfg(feature = "discord")]
fn translate_proxy_error(err: &anyhow::Error) -> String {
    let msg = err.to_string();
    if msg.contains("Unsupported proxy scheme") {
        i18n::tr(
            "Unsupported proxy scheme. Use http://, https://, socks5:// or socks5h://.",
            "Неподдерживаемая схема прокси. Используйте http://, https://, socks5:// или socks5h://.",
        )
        .to_owned()
    } else if msg.contains("host") {
        i18n::tr(
            "Proxy URL must include a valid host.",
            "URL прокси должен содержать корректный хост.",
        )
        .to_owned()
    } else if msg.contains("port") {
        i18n::tr(
            "Proxy port must be between 1 and 65535.",
            "Порт прокси должен быть от 1 до 65535.",
        )
        .to_owned()
    } else if msg.contains("path, query, or fragment") {
        i18n::tr(
            "Proxy URL cannot contain a path, query string, or fragment.",
            "URL прокси не должен содержать путь, query-параметры или фрагмент.",
        )
        .to_owned()
    } else if msg.contains("255 bytes") {
        i18n::tr(
            "SOCKS5 username and password must be at most 255 bytes each.",
            "Логин и пароль SOCKS5 не должны превышать 255 байт каждый.",
        )
        .to_owned()
    } else {
        i18n::tr(
            "Invalid proxy URL. Expected format: http://, https://, socks5:// or socks5h://host:port.",
            "Некорректный URL прокси. Ожидается формат: http://, https://, socks5:// или socks5h://host:port.",
        )
        .to_owned()
    }
}

fn apply_network_prime(layout: &Layout) -> Result<(), String> {
    #[cfg(feature = "discord")]
    {
        if !layout.voice_udp_prime {
            yapfast_core::yapfast_discord::net::set_prime(None);
            return Ok(());
        }
        let packets = layout
            .voice_udp_prime_packets
            .as_deref()
            .unwrap_or(DEFAULT_PRIME_PACKETS);
        let first = layout.voice_udp_prime_first_packet.as_deref().unwrap_or("");
        let delay = layout
            .voice_udp_prime_delay_ms
            .unwrap_or(DEFAULT_PRIME_DELAY_MS);
        match yapfast_core::yapfast_discord::net::Prime::from_inputs(first, packets, delay) {
            Ok(prime) => {
                yapfast_core::yapfast_discord::net::set_prime(Some(prime));
                Ok(())
            }
            Err(error) => {
                yapfast_core::yapfast_discord::net::set_prime(None);
                Err(translate_prime_error(&error))
            }
        }
    }
    #[cfg(not(feature = "discord"))]
    {
        let _ = layout;
        Ok(())
    }
}

fn validate_proxy_text(raw: &str) -> Result<(), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    #[cfg(feature = "discord")]
    {
        yapfast_core::yapfast_discord::net::Proxy::parse(trimmed)
            .map(|_| ())
            .map_err(|error| translate_proxy_error(&error))
    }
    #[cfg(not(feature = "discord"))]
    {
        let _ = trimmed;
        Ok(())
    }
}

fn sync_proxy_restart_flag(window: &YapfastWindow, layout: &Layout, active_proxy: &str) {
    let saved = layout.network_proxy.as_deref().unwrap_or("").trim();
    window.set_network_proxy_restart_needed(saved != active_proxy);
}

/// The most backend events applied together before the window refreshes, so
/// a long burst still lets the window keep up.
const EVENT_BATCH: usize = 256;

/// How long the zoom level shows after it changes.
const ZOOM_NOTE: Duration = Duration::from_millis(1200);

fn is_f_key(
    logical: &slint::winit_030::winit::keyboard::Key,
    physical: slint::winit_030::winit::keyboard::PhysicalKey,
) -> bool {
    use slint::winit_030::winit::keyboard::{Key, KeyCode, PhysicalKey};
    match logical {
        Key::Character(text) if text.chars().all(|letter| letter.is_ascii_alphabetic()) => {
            text.eq_ignore_ascii_case("f")
        }
        _ => physical == PhysicalKey::Code(KeyCode::KeyF),
    }
}

/// What the mouse's back and forward buttons do, as Alt+Left and Alt+Right
/// do.
fn side_button_action(button: slint::winit_030::winit::event::MouseButton) -> Option<Action> {
    use slint::winit_030::winit::event::MouseButton;
    match button {
        MouseButton::Back => Some(Action::NavigateBack),
        MouseButton::Forward => Some(Action::NavigateForward),
        _ => None,
    }
}

fn dispatch_shortcut(
    adapter: &std::rc::Weak<RefCell<Adapter>>,
    window: &YapfastWindow,
    shortcut: crate::shortcuts::ShortcutAction,
) {
    use crate::shortcuts::{BrowseShortcut, ShortcutAction};
    match shortcut {
        ShortcutAction::ToggleShortcuts => {
            window.set_shortcuts_open(!window.get_shortcuts_open());
        }
        ShortcutAction::CloseShortcuts => {
            window.set_shortcuts_open(false);
        }
        ShortcutAction::ToggleSettings => {
            let next = !window.get_settings_open();
            window.set_settings_open(next);
            if next {
                window.invoke_refresh_devices();
            }
        }
        ShortcutAction::ToggleInbox => {
            let next = !window.get_inbox_open();
            window.set_inbox_open(next);
            if next {
                window.invoke_inbox_opened();
            }
        }
        ShortcutAction::ToggleMute => window.invoke_toggle_mute(),
        ShortcutAction::ToggleDeafen => window.invoke_toggle_deafen(),
        ShortcutAction::ToggleMembers => window.invoke_toggle_member_list_panel(),
        ShortcutAction::StepChannel(delta) => {
            if let Some(adapter) = adapter.upgrade() {
                adapter
                    .borrow_mut()
                    .action(window, Action::StepChannel(delta));
            }
        }
        ShortcutAction::StepServer(delta) => {
            if let Some(adapter) = adapter.upgrade() {
                adapter
                    .borrow_mut()
                    .action(window, Action::StepServer(delta));
            }
        }
        ShortcutAction::MarkChannelRead => {
            if let Some(adapter) = adapter.upgrade() {
                let target = adapter.borrow().app.state.selected.clone();
                if let Some(id) = target {
                    adapter.borrow_mut().action(window, Action::MarkRead(id));
                }
            }
        }
        ShortcutAction::MarkServerRead => {
            if let Some(adapter) = adapter.upgrade() {
                let target = match &adapter.borrow().app.state.navigation {
                    yapfast_core::application::Navigation::Server(id) => Some(id.clone()),
                    yapfast_core::application::Navigation::DirectMessages => None,
                };
                if let Some(id) = target {
                    adapter.borrow_mut().action(window, Action::MarkRead(id));
                }
            }
        }
        ShortcutAction::Browse(kind) => {
            let name = match kind {
                BrowseShortcut::Edit => "edit",
                BrowseShortcut::Reply => "reply",
                BrowseShortcut::Thread => "thread",
                BrowseShortcut::Pin => "pin",
                BrowseShortcut::Forward => "forward",
                BrowseShortcut::Copy => "copy",
                BrowseShortcut::Delete => "delete",
            };
            window.invoke_trigger_browse_shortcut(name.into());
        }
    }
}

/// Carries out `action` once the event that asked for it is done.
fn navigate(
    adapter: &std::rc::Weak<RefCell<Adapter>>,
    window: &slint::Weak<YapfastWindow>,
    action: Action,
) {
    let (adapter, window) = (adapter.clone(), window.clone());
    slint::Timer::single_shot(Duration::ZERO, move || {
        if let (Some(adapter), Some(window)) = (adapter.upgrade(), window.upgrade()) {
            adapter.borrow_mut().action(&window, action);
        }
    });
}

/// Follows the native window's focus, for notifications, zooms the window
/// with Ctrl and +, - and 0 or the scroll wheel, keeping the level in the
/// layout, opens the quick switcher with Ctrl+K, and takes files dropped on
/// it.
fn watch_window(window: &YapfastWindow, adapter: &Rc<RefCell<Adapter>>) {
    use slint::winit_030::{
        EventResult,
        winit::{
            event::{ElementState, KeyEvent, WindowEvent},
            keyboard::{Key, KeyCode, NamedKey, PhysicalKey},
        },
    };
    /// The K key: the letter K in the keyboard's layout, or in a layout
    /// without Latin letters, the key in its place.
    fn is_k(key: &KeyEvent) -> bool {
        match &key.logical_key {
            Key::Character(text) if text.chars().all(|letter| letter.is_ascii_alphabetic()) => {
                text.eq_ignore_ascii_case("k")
            }
            _ => key.physical_key == PhysicalKey::Code(KeyCode::KeyK),
        }
    }
    /// The F key: the letter F in the keyboard's layout, or in a non-Latin
    /// layout (such as Russian), the physical key in its place.
    fn is_f(key: &KeyEvent) -> bool {
        is_f_key(&key.logical_key, key.physical_key)
    }
    let saved = zoom::saved(adapter.borrow().layout.zoom);
    let adapter = Rc::downgrade(adapter);
    let (to, weak) = (adapter.clone(), window.as_weak());
    DRAGGED.set(Some(Box::new(move |drag| {
        if let (Some(adapter), Some(window)) = (to.upgrade(), weak.upgrade()) {
            adapter.borrow_mut().drag(&window, drag);
        }
    })));
    // The winit window exists once the event loop runs.
    let weak = window.as_weak();
    slint::Timer::single_shot(Duration::ZERO, move || {
        let Some(window) = weak.upgrade() else { return };
        #[cfg(windows)]
        crate::keybinds::register_focus_window(window.window());
        fullscreen::ensure_main_window_not_topmost(&window);
        // A window that opens focused gets no event saying so, and animation
        // would wait for one; ask it instead.
        let focused = {
            use slint::winit_030::WinitWindowAccessor as _;
            window
                .window()
                .with_winit_window(|winit| winit.has_focus())
                .unwrap_or(false)
        };
        FOCUSED.set(focused);
        window.set_window_focused(focused);
        SURFACE_PAUSED.set(false);
        visibility::set_occluded_hint(false);
        show_motion(&window);
        if let Some(adapter) = adapter.upgrade()
            && let Ok(mut adapter) = adapter.try_borrow_mut()
        {
            adapter.refresh_visibility(&window);
        }
        // The display's own scale factor, which the zoom multiplies.
        let base = Rc::new(Cell::new(window.window().scale_factor()));
        let level = Rc::new(Cell::new(
            saved
                .min(zoom::most(window.window().size(), base.get()))
                .max(zoom::LEVELS[0]),
        ));
        zoom::apply(window.window(), base.get(), level.get());
        let note = Rc::new(slint::Timer::default());
        let mut keys = zoom::Keys::default();
        let wheel_hover = Rc::new(WheelHover::default());
        {
            let wheel_hover = wheel_hover.clone();
            let weak = window.as_weak();
            window.global::<Tip>().on_viewport_scrolled(move || {
                if let Some(window) = weak.upgrade() {
                    wheel_hover.viewport_scrolled(&window);
                }
            });
        }
        // The winit window exists by the first event it sends.
        #[cfg(target_os = "linux")]
        let mut watching = false;
        // Files dropped together arrive one at a time, then go as one drop.
        let dropped = Rc::new(RefCell::new(Vec::new()));
        let mut hovering = false;
        // winit doesn't say where files hover, so the pointer is asked.
        let pointer: Rc<RefCell<Option<crate::drop::Pointer>>> = Rc::default();
        let following = Rc::new(slint::Timer::default());
        let mut made = false;
        let placing = Rc::new(Cell::new(false));
        let weak = window.as_weak();
        window
            .window()
            .on_winit_window_event(move |slint_window, event| {
                // Slint gives the window its display's scale as winit makes it,
                // which can come after the zoom above, so the zoom goes back on
                // top with the window's first event. On Wayland a scale other
                // than 1 also comes as ScaleFactorChanged, below; 1 never does.
                if !made {
                    made = true;
                    #[cfg(windows)]
                    crate::keybinds::register_focus_window(slint_window);
                    let (weak, base, level) = (weak.clone(), base.clone(), level.clone());
                    slint::Timer::single_shot(Duration::ZERO, move || {
                        let Some(window) = weak.upgrade() else { return };
                        if std::env::var("SLINT_SCALE_FACTOR").is_err()
                            && let Some(scale) = window
                                .window()
                                .with_winit_window(zoom::window_display_scale)
                        {
                            base.set(scale);
                        }
                        zoom::apply(window.window(), base.get(), level.get());
                        crate::icon::reapply_window_icon(&window);
                        fullscreen::ensure_main_window_not_topmost(&window);
                    });
                }
                #[cfg(target_os = "linux")]
                if !watching {
                    watching = true;
                    let weak = weak.clone();
                    slint::Timer::single_shot(Duration::ZERO, move || {
                        if let Some(window) = weak.upgrade() {
                            watch_wayland_drops(&window);
                        }
                    });
                }
                // winit takes drops on X11 and Windows; see watch_wayland_drops.
                match event {
                    WindowEvent::HoveredFile(_) if !hovering => {
                        hovering = true;
                        let found = slint_window
                            .with_winit_window(crate::drop::Pointer::of)
                            .flatten();
                        if let Some(moved) = found.as_ref().and_then(crate::drop::Pointer::at) {
                            dragged(moved);
                        }
                        if found.is_some() {
                            *pointer.borrow_mut() = found;
                            let pointer = pointer.clone();
                            following.start(
                                slint::TimerMode::Repeated,
                                Duration::from_millis(40),
                                move || {
                                    let moved = pointer.borrow().as_ref().and_then(|p| p.at());
                                    if let Some(moved) = moved {
                                        dragged(moved);
                                    }
                                },
                            );
                        }
                        dragged(Drag::Entered);
                    }
                    WindowEvent::HoveredFileCancelled => {
                        hovering = false;
                        following.stop();
                        pointer.take();
                        dragged(Drag::Left);
                    }
                    WindowEvent::DroppedFile(path) => {
                        hovering = false;
                        following.stop();
                        // Where it was let go.
                        if let Some(moved) = pointer.take().as_ref().and_then(|p| p.at()) {
                            dragged(moved);
                        }
                        if dropped.borrow().is_empty() {
                            let dropped = dropped.clone();
                            slint::Timer::single_shot(Duration::ZERO, move || {
                                dragged(Drag::Dropped(dropped.take()));
                            });
                        }
                        dropped.borrow_mut().push(path.clone());
                    }
                    _ => {}
                }
                if let Some(window) = weak.upgrade() {
                    match event {
                        WindowEvent::KeyboardInput { .. } => {
                            window.global::<FocusRing>().set_keyboard(true);
                        }
                        WindowEvent::MouseInput { .. } => {
                            window.global::<FocusRing>().set_keyboard(false);
                        }
                        _ => {}
                    }
                }
                if away::is_use(event)
                    && let (Some(adapter), Some(window)) = (adapter.upgrade(), weak.upgrade())
                    && let Ok(mut adapter) = adapter.try_borrow_mut()
                {
                    adapter.used(&window);
                }
                if let WindowEvent::Focused(focused) = event {
                    FOCUSED.set(*focused);
                    #[cfg(feature = "discord")]
                    yapfast_core::yapfast_discord::game_detection::trigger_scan();
                    if *focused {
                        visibility::set_occluded_hint(false);
                    }
                    if let Some(window) = weak.upgrade() {
                        fullscreen::ensure_main_window_not_topmost(&window);
                        window.set_window_focused(*focused);
                        show_motion(&window);
                        if *focused {
                            attention(&window, false);
                        } else {
                            pictures::sweep_now(true);
                        }
                        if let Some(adapter) = adapter.upgrade() {
                            if let Ok(mut adapter) = adapter.try_borrow_mut() {
                                if !*focused {
                                    adapter.close_stream_preview(&window);
                                }
                                adapter.action(&window, Action::WindowFocused(*focused));
                                adapter.sync_overlay(&window);
                            }
                            visibility::refresh_visibility_soon(&adapter, &window);
                        }
                    }
                }
                if let WindowEvent::Occluded(occluded) = event {
                    visibility::set_occluded_hint(*occluded);
                }
                if matches!(
                    event,
                    WindowEvent::Resized(_)
                        | WindowEvent::Occluded(_)
                        | WindowEvent::Moved(_)
                        | WindowEvent::CursorEntered { .. }
                ) && let (Some(adapter), Some(window)) = (adapter.upgrade(), weak.upgrade())
                {
                    show_motion(&window);
                    visibility::refresh_visibility_soon(&adapter, &window);
                }
                if matches!(event, WindowEvent::Moved(_) | WindowEvent::Resized(_)) {
                    #[cfg(windows)]
                    move_loop::moved(&weak);
                    // Once for the events a move or resize sends together.
                    if !placing.replace(true) {
                        let (weak, adapter, placing, base, level) = (
                            weak.clone(),
                            adapter.clone(),
                            placing.clone(),
                            base.clone(),
                            level.clone(),
                        );
                        slint::Timer::single_shot(Duration::ZERO, move || {
                            placing.set(false);
                            if let (Some(adapter), Some(window)) =
                                (adapter.upgrade(), weak.upgrade())
                            {
                                let mut ad = adapter.borrow_mut();
                                if !ad.fullscreen.blocks_placement() && !window.get_stage_full() {
                                    window.set_window_maximized(window.window().is_maximized());
                                    placement::moved(&mut ad, &window);
                                }
                                ad.overlay.sync_monitor(Some(&window));
                            }
                            // A window held to one display's density, as by
                            // Windows' HIGHDPIAWARE compatibility setting, is
                            // sent no ScaleFactorChanged on the others. The
                            // monitor it has come to still names its own
                            // scale, so a move can already mean another one.
                            if cfg!(windows)
                                && let Some(window) = weak.upgrade()
                                && std::env::var("SLINT_SCALE_FACTOR").is_err()
                                && let Some(scale) = window
                                    .window()
                                    .with_winit_window(zoom::window_display_scale)
                                && (scale - base.get()).abs() >= f32::EPSILON
                            {
                                base.set(scale);
                                zoom::apply(window.window(), base.get(), level.get());
                            }
                        });
                    }
                }
                // Moving to a display of another density: Slint takes its scale,
                // and then the zoom goes back on top.
                if let WindowEvent::ScaleFactorChanged { scale_factor, .. } = event
                    && std::env::var("SLINT_SCALE_FACTOR").is_err()
                {
                    base.set(*scale_factor as f32);
                    let (weak, adapter, base, level) =
                        (weak.clone(), adapter.clone(), base.clone(), level.clone());
                    slint::Timer::single_shot(Duration::ZERO, move || {
                        if let Some(window) = weak.upgrade() {
                            zoom::apply(window.window(), base.get(), level.get());
                            if let Some(adapter) = adapter.upgrade()
                                && let Ok(mut ad) = adapter.try_borrow_mut()
                            {
                                ad.overlay.sync_monitor(Some(&window));
                            }
                        }
                    });
                }
                let keybind = crate::keybinds::window_event(event);
                if let WindowEvent::KeyboardInput { .. } = event
                    && let Some(window) = weak.upgrade()
                {
                    let ring = window.global::<FocusRing>();
                    if ring.get_suppress_activate() != keybind.pressed {
                        ring.set_suppress_activate(keybind.pressed);
                    }
                }
                // While a keybind records, only the recorder sees its keys.
                if let Some(window) = weak.upgrade()
                    && keybinds::record(&window, &adapter, event)
                {
                    return EventResult::PreventDefault;
                }
                // Always allow Escape or F11 to leave call full-screen even if focus moved.
                if let WindowEvent::KeyboardInput { event: key, .. } = event
                    && key.state == ElementState::Pressed
                    && matches!(
                        key.physical_key,
                        PhysicalKey::Code(KeyCode::Escape | KeyCode::F11)
                    )
                    && let Some(window) = weak.upgrade()
                    && window.get_stage_full()
                {
                    if !key.repeat {
                        let weak = weak.clone();
                        slint::Timer::single_shot(Duration::ZERO, move || {
                            if let Some(window) = weak.upgrade() {
                                window.set_stage_full(false);
                            }
                        });
                    }
                    return EventResult::PreventDefault;
                }
                // Ctrl+K opens the quick switcher, or closes it, wherever the
                // focus is, as in Discord; not over the settings or a link
                // that asks before it opens, which the window keeps. Those
                // the application keeps, it checks itself.
                if let WindowEvent::KeyboardInput { event: key, .. } = event
                    && !keybind.matched
                    && key.state == ElementState::Pressed
                    && keys.control_only()
                    && is_k(key)
                    && let Some(window) = weak.upgrade()
                    && window.get_workspace()
                    && !window.get_settings_open()
                    && !window.get_shortcuts_open()
                    && (!window.get_modal_open() || window.get_switcher_open())
                    && window.get_leaving_link().is_empty()
                {
                    if !key.repeat {
                        let (adapter, weak) = (adapter.clone(), weak.clone());
                        slint::Timer::single_shot(Duration::ZERO, move || {
                            if let (Some(adapter), Some(window)) =
                                (adapter.upgrade(), weak.upgrade())
                            {
                                adapter.borrow_mut().action(&window, Action::ToggleSwitcher);
                            }
                        });
                    }
                    return EventResult::PreventDefault;
                }
                // Ctrl+F focuses and selects the header search field when the
                // active chat supports search and no modal or recorder covers it.
                if let WindowEvent::KeyboardInput { event: key, .. } = event
                    && !keybind.matched
                    && key.state == ElementState::Pressed
                    && keys.control_only()
                    && is_f(key)
                    && let Some(window) = weak.upgrade()
                    && window.get_workspace()
                    && !window.get_settings_open()
                    && !window.get_modal_open()
                    && !window.get_bot_modal_open()
                    && window.get_leaving_link().is_empty()
                    && window.get_can_search()
                {
                    if !key.repeat {
                        let weak = weak.clone();
                        slint::Timer::single_shot(Duration::ZERO, move || {
                            if let Some(window) = weak.upgrade() {
                                window.invoke_focus_search();
                            }
                        });
                    }
                    return EventResult::PreventDefault;
                }
                // Dispatch layout-independent built-in app shortcuts strictly after
                // custom global keybinds (`!keybind.matched`) and respecting focused text inputs.
                if let WindowEvent::KeyboardInput { event: key, .. } = event
                    && !keybind.matched
                    && key.state == ElementState::Pressed
                    && let PhysicalKey::Code(code) = key.physical_key
                    && let Some(window) = weak.upgrade()
                {
                    if window.get_tabs_plugin()
                        && window.get_workspace()
                        && !window.get_switcher_open()
                        && !window.get_settings_open()
                        && !window.get_shortcuts_open()
                        && !window.get_modal_open()
                        && window.get_leaving_link().is_empty()
                        && window.get_keybind_recording() < 0
                        && !window.get_talk_recording()
                    {
                        let mods = keys.modifiers();
                        let ctrl_only = mods.control && !mods.alt && !mods.shift && !mods.meta;
                        let ctrl_shift = mods.control && mods.shift && !mods.alt && !mods.meta;
                        let handled = match (code, ctrl_only, ctrl_shift) {
                            (KeyCode::KeyT, true, false) => Some(0i32),
                            (KeyCode::KeyW, true, false) => Some(1),
                            (KeyCode::KeyT, false, true) => Some(2),
                            (KeyCode::Tab, true, false) => Some(3),
                            (KeyCode::Tab, false, true) => Some(4),
                            (KeyCode::PageUp, false, true) => Some(5),
                            (KeyCode::PageDown, false, true) => Some(6),
                            (KeyCode::Digit1, true, false) => Some(10),
                            (KeyCode::Digit2, true, false) => Some(11),
                            (KeyCode::Digit3, true, false) => Some(12),
                            (KeyCode::Digit4, true, false) => Some(13),
                            (KeyCode::Digit5, true, false) => Some(14),
                            (KeyCode::Digit6, true, false) => Some(15),
                            (KeyCode::Digit7, true, false) => Some(16),
                            (KeyCode::Digit8, true, false) => Some(17),
                            (KeyCode::Digit9, true, false) => Some(18),
                            _ => None,
                        };
                        if let Some(op) = handled {
                            if !key.repeat {
                                let (adapter, weak) = (adapter.clone(), weak.clone());
                                slint::Timer::single_shot(Duration::ZERO, move || {
                                    let (Some(adapter), Some(window)) =
                                        (adapter.upgrade(), weak.upgrade())
                                    else {
                                        return;
                                    };
                                    let mut ad = adapter.borrow_mut();
                                    match op {
                                        0 => {
                                            if ad.layout.tabs_plugin {
                                                ad.open_new_friends_tab(&window);
                                            }
                                        }
                                        1 => {
                                            let active = window.get_active_tab_index();
                                            if active >= 0 {
                                                ad.close_tab(&window, active as usize);
                                            }
                                        }
                                        2 => ad.reopen_closed_tab(&window),
                                        3 => ad.cycle_tab(&window, true),
                                        4 => ad.cycle_tab(&window, false),
                                        5 => {
                                            let cur = window.get_active_tab_index();
                                            if cur > 0 {
                                                let _ = ad
                                                    .tabs
                                                    .reorder(cur as usize, (cur - 1) as usize);
                                                ad.push_tabs(&window);
                                            }
                                        }
                                        6 => {
                                            let cur = window.get_active_tab_index();
                                            let total = window.get_open_tabs().row_count() as i32;
                                            if cur >= 0 && cur + 1 < total {
                                                let _ = ad
                                                    .tabs
                                                    .reorder(cur as usize, (cur + 1) as usize);
                                                ad.push_tabs(&window);
                                            }
                                        }
                                        10..=18 => {
                                            let total = window.get_open_tabs().row_count();
                                            if total > 0 {
                                                let idx = if op == 18 {
                                                    total - 1
                                                } else {
                                                    (op - 10) as usize
                                                };
                                                if idx < total {
                                                    ad.activate_tab(&window, idx);
                                                }
                                            }
                                        }
                                        _ => {}
                                    }
                                });
                            }
                            return EventResult::PreventDefault;
                        }
                    }
                    let ctx = crate::shortcuts::ShortcutContext {
                        workspace: window.get_workspace(),
                        settings_open: window.get_settings_open(),
                        shortcuts_open: window.get_shortcuts_open(),
                        modal_open: window.get_modal_open(),
                        leaving_link: !window.get_leaving_link().is_empty(),
                        recording: window.get_keybind_recording() >= 0
                            || window.get_talk_recording(),
                        text_input_focused: i_slint_core::window::WindowInner::from_pub(
                            window.window(),
                        )
                        .text_input_focused(),
                        browsing: window.get_browsing(),
                        voice_active: window.get_voice_active(),
                        has_room: window.get_room_selected(),
                        has_server: !window.get_dms_selected()
                            && !window.get_sidebar_title().is_empty(),
                    };
                    if let Some(shortcut) = crate::shortcuts::resolve(code, keys.modifiers(), &ctx)
                    {
                        if !key.repeat {
                            let (adapter, weak) = (adapter.clone(), weak.clone());
                            slint::Timer::single_shot(Duration::ZERO, move || {
                                let Some(window) = weak.upgrade() else {
                                    return;
                                };
                                dispatch_shortcut(&adapter, &window, shortcut);
                            });
                        }
                        return EventResult::PreventDefault;
                    }
                }
                let outcome = keys.event(event);
                // Shift turns a message's hover bar into its quick actions,
                // as in Discord's client, wherever the focus is.
                match event {
                    WindowEvent::CursorMoved { position, .. } => {
                        wheel_hover.cursor.set(Some(*position));
                    }
                    WindowEvent::CursorLeft { .. } => {
                        if let Some(window) = weak.upgrade() {
                            wheel_hover.leave(&window);
                        }
                    }
                    WindowEvent::MouseWheel { delta, .. } => {
                        let cursor = wheel_hover.cursor.get();
                        wheel_hover.note_wheel();
                        if let Some(window) = weak.upgrade() {
                            wheel_hover.recover(&window);
                        }
                        let scroll_speed = SCROLL_SPEED.get().clamp(50, 300);
                        let mut scaled_wheel = false;
                        if matches!(outcome, zoom::Outcome::Pass)
                            && scroll_speed != 100
                            && let Some(position) = cursor
                        {
                            let factor = scroll_speed as f32 / 100.0;
                            let scale = slint_window.scale_factor();
                            let logical = position.to_logical::<f32>(f64::from(scale));
                            let logical_pos = slint::LogicalPosition::new(logical.x, logical.y);
                            let (dx, dy) = match delta {
                                slint::winit_030::winit::event::MouseScrollDelta::LineDelta(
                                    x,
                                    y,
                                ) => (*x * 60.0 * factor, *y * 60.0 * factor),
                                slint::winit_030::winit::event::MouseScrollDelta::PixelDelta(
                                    pos,
                                ) => {
                                    let l = pos.to_logical::<f32>(f64::from(scale));
                                    (l.x * factor, l.y * factor)
                                }
                            };
                            slint_window.dispatch_event(
                                slint::platform::WindowEvent::PointerScrolled {
                                    position: logical_pos,
                                    delta_x: dx,
                                    delta_y: dy,
                                },
                            );
                            scaled_wheel = true;
                        }
                        if scaled_wheel {
                            return EventResult::PreventDefault;
                        }
                    }
                    _ => {}
                }
                if let Some(window) = weak.upgrade()
                    && window.get_alt_held() != keys.alt()
                {
                    let alt = keys.alt();
                    window.set_alt_held(alt);
                    if !alt && let Some(adapter) = adapter.upgrade() {
                        let mut ad = adapter.borrow_mut();
                        ad.peek_due.stop();
                        ad.peek_pending = None;
                        if ad.app.state.peek.is_some() {
                            ad.action(&window, Action::ClosePeek);
                        }
                    }
                }
                if let Some(window) = weak.upgrade()
                    && window.get_shift_held() != keys.shift()
                {
                    window.set_shift_held(keys.shift());
                    // The buttons change under a pointer that stays put, and
                    // Slint looks again only when it moves; ask it to now, so
                    // the tooltip and highlight belong to what a click does.
                    // Not while the keyboard walks the messages, whose choice
                    // a row newly under the pointer would take.
                    if let Some(position) = wheel_hover.cursor.get()
                        && !window.get_browsing()
                        && !wheel_hover.timer.running()
                    {
                        let position =
                            position.to_logical::<f32>(f64::from(slint_window.scale_factor()));
                        let position = slint::LogicalPosition::new(position.x, position.y);
                        let weak = weak.clone();
                        slint::Timer::single_shot(Duration::ZERO, move || {
                            if let Some(window) = weak.upgrade() {
                                window.window().dispatch_event(
                                    slint::platform::WindowEvent::PointerMoved { position },
                                );
                            }
                        });
                    }
                }
                // Alt+Left and Alt+Right go back and forward through the
                // conversations visited, as in Discord.
                if let WindowEvent::KeyboardInput { event: key, .. } = event
                    && !keybind.matched
                    && key.state == ElementState::Pressed
                    && keys.alt_only()
                    && let Key::Named(named @ (NamedKey::ArrowLeft | NamedKey::ArrowRight)) =
                        key.logical_key
                    && let Some(window) = weak.upgrade()
                    && window.get_workspace()
                    && !window.get_settings_open()
                    && !window.get_modal_open()
                    && !window.get_shortcuts_open()
                {
                    if !key.repeat {
                        navigate(
                            &adapter,
                            &weak,
                            if named == NamedKey::ArrowLeft {
                                Action::NavigateBack
                            } else {
                                Action::NavigateForward
                            },
                        );
                    }
                    return EventResult::PreventDefault;
                }
                // Clicking outside the Go-to-result input clears its focus and
                // focus ring while still delivering the click to its target.
                if let WindowEvent::MouseInput {
                    state: ElementState::Pressed,
                    button: slint::winit_030::winit::event::MouseButton::Left,
                    ..
                } = event
                    && let Some(position) = wheel_hover.cursor.get()
                    && let Some(window) = weak.upgrade()
                    && window.get_search_jump_focused()
                {
                    let scale = slint_window.scale_factor();
                    let logical = position.to_logical::<f32>(f64::from(scale));
                    let (x, y, w, h) = (
                        window.get_search_jump_x(),
                        window.get_search_jump_y(),
                        window.get_search_jump_width(),
                        window.get_search_jump_height(),
                    );
                    let inside = logical.x >= x
                        && logical.x <= x + w
                        && logical.y >= y
                        && logical.y <= y + h;
                    if !inside {
                        window.invoke_blur_search_jump();
                    }
                }
                // So do the mouse's back and forward buttons. The release is
                // kept from the window too, so that it isn't taken for a click.
                if let WindowEvent::MouseInput { state, button, .. } = event
                    && let Some(action) = side_button_action(*button)
                    && let Some(window) = weak.upgrade()
                    && window.get_workspace()
                    && !window.get_settings_open()
                    && !window.get_modal_open()
                    && !window.get_shortcuts_open()
                {
                    if *state == ElementState::Pressed {
                        #[cfg(windows)]
                        if let Some(adapter) = adapter.upgrade()
                            && let Ok(adapter) = adapter.try_borrow()
                            && adapter
                                .keybinds
                                .as_ref()
                                .is_some_and(|watcher| watcher.reserves_mouse(*button))
                        {
                            return EventResult::PreventDefault;
                        }
                        navigate(&adapter, &weak, action);
                    }
                    return EventResult::PreventDefault;
                }
                let step = match outcome {
                    _ if keybind.matched => {
                        if let WindowEvent::KeyboardInput { event: key, .. } = event
                            && (!matches!(key.logical_key, Key::Character(_))
                                || keys.has_modifiers())
                        {
                            return EventResult::PreventDefault;
                        }
                        return EventResult::Propagate;
                    }
                    zoom::Outcome::Pass => return EventResult::Propagate,
                    zoom::Outcome::Taken => return EventResult::PreventDefault,
                    zoom::Outcome::Step(step) => step,
                };
                let most = zoom::most(slint_window.size(), base.get());
                let next = zoom::stepped(level.get(), step, most);
                if let Some(window) = weak.upgrade() {
                    window.set_zoom_note(format!("{}%", (next * 100.).round()).into());
                    let weak = weak.clone();
                    note.start(slint::TimerMode::SingleShot, ZOOM_NOTE, move || {
                        if let Some(window) = weak.upgrade() {
                            window.set_zoom_note(SharedString::default());
                        }
                    });
                }
                if next != level.get() {
                    level.set(next);
                    zoom::apply(slint_window, base.get(), next);
                    if let Some(adapter) = adapter.upgrade() {
                        let mut adapter = adapter.borrow_mut();
                        adapter.layout.zoom = Some(next);
                        adapter.write_layout_soon();
                    }
                }
                EventResult::PreventDefault
            });
    });
}

/// Files dragged over the window, which the current window takes.
fn dragged(drag: Drag) {
    DRAGGED.with_borrow(|dragged| {
        if let Some(dragged) = dragged {
            dragged(drag);
        }
    });
}

/// On Wayland, where winit takes no drops, a data device on winit's own
/// connection does, once for every window, as it's the seat's.
#[cfg(target_os = "linux")]
fn watch_wayland_drops(window: &YapfastWindow) {
    use slint::winit_030::WinitWindowAccessor;
    use slint::winit_030::winit::raw_window_handle::{HasDisplayHandle, RawDisplayHandle};
    thread_local! {
        static WATCHING: Cell<bool> = const { Cell::new(false) };
    }
    if WATCHING.get() {
        return;
    }
    let found = window.window().with_winit_window(|window| {
        match window.display_handle().map(|handle| handle.as_raw()) {
            Ok(RawDisplayHandle::Wayland(handle)) => Some(handle.display),
            _ => None,
        }
    });
    let Some(Some(display)) = found else {
        return;
    };
    WATCHING.set(true);
    // SAFETY: winit's display stays connected while its event loop runs,
    // which is as long as Yapfast does.
    unsafe {
        crate::drop::wayland::watch(display, |drag| {
            let _ = slint::invoke_from_event_loop(move || dragged(drag));
        });
    }
}

thread_local! {
    /// Takes files dragged over the window; see [`dragged`].
    static DRAGGED: RefCell<Option<TakeDrag>> = const { RefCell::new(None) };
    /// Whether Yapfast's window has the keyboard focus, so notifications can wait.
    static FOCUSED: Cell<bool> = const { Cell::new(false) };
    /// True once the window enters low-memory hidden/occluded pause.
    static SURFACE_PAUSED: Cell<bool> = const { Cell::new(false) };
    /// Settings offer starting at sign-in: the platform can, and this isn't the preview.
    static AUTOSTART: Cell<bool> = const { Cell::new(false) };
    /// Settings offer claiming Discord's protocol links: the platform
    /// can, this build speaks Discord, and this isn't the preview.
    static PROTOCOL: Cell<bool> = const { Cell::new(false) };
    /// When animations play, as the settings say.
    static ANIMATE: Cell<Animate> = const { Cell::new(Animate::Focused) };
    /// Opens a conversation from a clicked notification, in the current window.
    static OPEN: RefCell<Option<OpenRoom>> = const { RefCell::new(None) };
}

type OpenRoom = Box<dyn Fn(String)>;
type TakeDrag = Box<dyn Fn(Drag)>;

fn open_from_notification(room: String) {
    OPEN.with(|open| {
        if let Some(open) = open.borrow().as_ref() {
            open(room);
        }
    });
}

/// Sends keys nothing took, such as after a menu closes, to the composer, as Discord does.
fn type_anywhere(window: &YapfastWindow) {
    let window = window.as_weak();
    i_slint_core::yapfast_typing::on_unclaimed(move |text| {
        let Some(window) = window.upgrade() else {
            return false;
        };
        if text.chars().eq([char::from(slint::platform::Key::Escape)]) {
            return window.invoke_escape_composing();
        }
        // Stepping through the messages, only letters and digits leave them.
        if window.get_browsing() && !text.chars().all(|c| c.is_ascii_alphanumeric()) {
            return false;
        }
        // Keys claimed by active user keybinds shouldn't pull focus into the composer.
        if crate::keybinds::pressed_bound_key()
            || (window.get_voice_active()
                && !window.get_muted()
                && crate::keybinds::pressed_talk_key())
        {
            return false;
        }
        window.invoke_type_into_composer()
    });
}

/// Lets a selection of text copy the messages it covers whole, including those scrolled out of
/// view, which the list no longer shows.
fn copy_whole_messages(window: &YapfastWindow) {
    let window = window.as_weak();
    i_slint_core::yapfast_selection::set_row_text(move |row| {
        Some(message_text(
            &window.upgrade()?.get_messages().row_data(row)?,
        ))
    });
}

/// Marks where a middle click started scrolling, until the scroll ends.
fn mark_autoscrolls(window: &YapfastWindow) {
    let window = window.as_weak();
    i_slint_core::yapfast_autoscroll::on_marker(move |scrolled, marker| {
        let Some(window) = window.upgrade() else {
            return;
        };
        if !std::ptr::eq(scrolled, window.window()) {
            return;
        }
        let shown = window.global::<Autoscroll>();
        if let Some(marker) = marker {
            shown.set_x(marker.position.x);
            shown.set_y(marker.position.y);
            shown.set_vertical(marker.vertical);
            shown.set_horizontal(marker.horizontal);
        }
        shown.set_shown(marker.is_some());
    });
}

/// A message as a selection covering it copies it, reading as its row shows it: texts beside
/// each other joined by a space, others by line breaks, and each picture as `[Picture]`.
fn message_text(row: &MessageRow) -> String {
    let plain = i_slint_core::yapfast_selection::plain;
    let mut lines = Vec::new();
    if row.first {
        lines.push(format!(
            "{} {}",
            plain(&row.author_styled),
            plain(&row.time_styled)
        ));
    }
    // Text in blocks reads as each block's.
    let text = |styled: &slint::StyledText, blocks: &ModelRc<TextBlock>| {
        if blocks.row_count() == 0 {
            return plain(styled);
        }
        let blocks: Vec<String> = blocks.iter().map(|block| plain(&block.text)).collect();
        blocks.join("\n")
    };
    if !row.body.is_empty() {
        lines.push(text(&row.styled, &row.blocks));
    }
    let pictures = |count: usize| std::iter::repeat_n("[Picture]".to_string(), count);
    lines.extend(pictures(row.images.row_count()));
    for embed in row.embeds.iter() {
        let mut card = Vec::new();
        let texts = [
            (embed.has_provider, &embed.provider),
            (embed.has_author, &embed.author),
            (embed.has_title, &embed.title),
        ];
        card.extend(
            texts
                .iter()
                .filter(|(shown, _)| *shown)
                .map(|(_, text)| plain(text)),
        );
        if embed.has_description {
            card.push(text(&embed.description, &embed.description_blocks));
        }
        for fields in embed.field_rows.iter() {
            let (names, values): (Vec<_>, Vec<_>) = fields
                .fields
                .iter()
                .map(|field| (plain(&field.name), text(&field.value, &field.value_blocks)))
                .unzip();
            card.push(names.join(" "));
            card.push(values.join(" "));
        }
        card.extend(pictures(embed.images.row_count()));
        if embed.has_footer {
            card.push(plain(&embed.footer));
        }
        // The thumbnail sits level with the card's first text, to its right.
        if embed.has_thumbnail {
            card.insert(card.len().min(1), "[Picture]".into());
        }
        lines.extend(card);
    }
    for card in row.cards.iter() {
        for each in card.rows.iter() {
            lines.extend(each.blocks.iter().map(|block| plain(&block.text)));
            if each.has_thumbnail {
                lines.push("[Picture]".into());
            }
            lines.extend(pictures(each.images.row_count()));
            lines.extend(each.files.iter().map(|file| file.name.to_string()));
            let buttons = each
                .buttons
                .iter()
                .chain(each.has_button.then_some(each.button.clone()));
            let labels: Vec<_> = buttons.map(|button| button.label.to_string()).collect();
            if !labels.is_empty() {
                lines.push(labels.join(" "));
            }
            if !each.select.is_empty() {
                lines.push(each.select.to_string());
            }
        }
    }
    lines.join("\n")
}

/// A command file through which the private test compositor can hide, destroy
/// and recreate the window while Yapfast keeps running, close it as its close
/// button does and open it as the tray does, and add a file to the next
/// message with `stage PATH`, as a paste would: the private display has no
/// clipboard, file chooser or window decorations to do it with.
fn test_control() -> Option<PathBuf> {
    isolated_display()
        .then(|| std::env::var_os("YAPFAST_UI_TEST_CONTROL"))
        .flatten()
        .map(PathBuf::from)
}

/// Run each new line of the command file.
fn control(path: PathBuf, shell: Rc<shell::Shell>) -> slint::Timer {
    let handled = Cell::new(0);
    let timer = slint::Timer::default();
    timer.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(500),
        move || {
            let Ok(text) = std::fs::read_to_string(&path) else {
                return;
            };
            for command in text.lines().skip(handled.get()) {
                handled.set(handled.get() + 1);
                tracing::info!(command, "test window control");
                let window = shell.window();
                let adapter = &shell.adapter;
                let result = match command {
                    "hide" => window.map_or(Ok(()), |window| window.hide()),
                    "show" => window.map_or(Ok(()), |window| window.show()),
                    // Drops the window without giving the memory back, which
                    // `trim` then does.
                    "destroy" => {
                        drop(window);
                        shell.drop_window();
                        Ok(())
                    }
                    // As the window's close button: to the tray, or quit.
                    "close" => {
                        drop(window);
                        shell.close();
                        Ok(())
                    }
                    // As the tray's Open Yapfast.
                    "create" | "open" => {
                        drop(window);
                        shell.open();
                        Ok(())
                    }
                    "trim" => {
                        trim();
                        Ok(())
                    }
                    "stats" => {
                        allocator_stats();
                        Ok(())
                    }
                    // `theme ID` chooses a theme, built in or custom, as Appearance does.
                    command if command.starts_with("theme ") => {
                        let id = &command["theme ".len()..];
                        match window {
                            Some(window) if !adapter.borrow_mut().choose_theme(&window, id) => {
                                Err("no such theme".into())
                            }
                            _ => Ok(()),
                        }
                    }
                    command if command.starts_with("search ") => {
                        let query = command["search ".len()..].to_owned();
                        if let Some(window) = window {
                            adapter.borrow_mut().action(&window, Action::Search(query));
                        }
                        Ok(())
                    }
                    command if command.starts_with("search-jump ") => {
                        let position = command["search-jump ".len()..].trim().to_owned();
                        if let Some(window) = window {
                            adapter
                                .borrow_mut()
                                .action(&window, Action::SearchStartAt(position));
                        }
                        Ok(())
                    }
                    "close-search" => {
                        if let Some(window) = window {
                            let mut ad = adapter.borrow_mut();
                            ad.search_bindings.clear();
                            ad.action(&window, Action::CloseSearch);
                        }
                        Ok(())
                    }
                    "jump-position" => {
                        if let Some(window) = window {
                            tracing::info!(
                                target: "yapfast_memory",
                                top = window.get_jump_view_start(),
                                height = window.get_jump_view_height(),
                                viewport = window.get_jump_view_extent(),
                                remaining = window.get_jump_settling(),
                                "target message geometry"
                            );
                        }
                        Ok(())
                    }
                    "mem-stats" => {
                        let adapter = adapter.borrow();
                        let state = &adapter.app.state;
                        let core_pictures = state.pictures.len();
                        let core_picture_bytes: usize =
                            state.pictures.values().map(|p| p.rgba.len()).sum();
                        let search_previews: usize = state
                            .search
                            .as_ref()
                            .map(|s| {
                                s.results
                                    .iter()
                                    .flat_map(|h| h.message.attachments.iter())
                                    .filter(|a| a.preview.is_some())
                                    .count()
                            })
                            .unwrap_or(0);
                        let search_preview_bytes: usize = state
                            .search
                            .as_ref()
                            .map(|s| {
                                s.results
                                    .iter()
                                    .flat_map(|h| h.message.attachments.iter())
                                    .filter_map(|a| a.preview.as_ref())
                                    .map(|p| p.rgba.len())
                                    .sum()
                            })
                            .unwrap_or(0);
                        let (preview_entries, preview_bytes) = pictures::preview_cache_stats();
                        let ui_pictures = adapter.pictures.len();
                        let message_rows = adapter.models.messages.row_count();
                        let aside_rows = adapter.models.aside_messages.row_count();
                        let search_rows = adapter.models.search_results.row_count();
                        let pin_rows = adapter.models.pins.row_count();
                        tracing::info!(
                            target: "yapfast_memory",
                            core_pictures,
                            core_picture_bytes,
                            search_previews,
                            search_preview_bytes,
                            preview_entries,
                            preview_bytes,
                            ui_pictures,
                            message_rows,
                            aside_rows,
                            search_rows,
                            pin_rows,
                            "memory stats"
                        );
                        Ok(())
                    }
                    "quit" => slint::quit_event_loop().map_err(|error| error.to_string().into()),
                    // Exercises normal Go Live without reading a real screen.
                    #[cfg(feature = "discord")]
                    "share-test-pattern"
                        if yapfast_core::yapfast_discord::client::test_server().is_some()
                            && std::env::var("YAPFAST_STREAM_TEST_PATTERN").as_deref()
                                == Ok("1") =>
                    {
                        if let Some(window) = window {
                            adapter.borrow_mut().action(
                                &window,
                                Action::Voice(voice::Command::GoLive(
                                    voice::StreamQuality::default(),
                                )),
                            );
                        }
                        Ok(())
                    }
                    // `pick avatar PATH` or `pick banner PATH` chooses a
                    // picture in the server profile editor, `pick icon PATH`
                    // a server's icon in its settings, and `pick emoji` and
                    // `pick sticker` a new emoji's or sticker's.
                    command if command.starts_with("pick ") => {
                        let (kind, path) =
                            command["pick ".len()..].split_once(' ').unwrap_or_default();
                        let path = PathBuf::from(path);
                        let action = match kind {
                            "icon" => Action::PickServerPicture {
                                kind: yapfast_core::chat::ServerPicture::Icon,
                                path,
                            },
                            "server-banner" => Action::PickServerPicture {
                                kind: yapfast_core::chat::ServerPicture::Banner,
                                path,
                            },
                            "splash" => Action::PickServerPicture {
                                kind: yapfast_core::chat::ServerPicture::Splash,
                                path,
                            },
                            "role-icon" => Action::PickServerPicture {
                                kind: yapfast_core::chat::ServerPicture::RoleIcon,
                                path,
                            },
                            "emoji" => Action::PickServerPicture {
                                kind: yapfast_core::chat::ServerPicture::Emoji,
                                path,
                            },
                            "sticker" => Action::PickServerPicture {
                                kind: yapfast_core::chat::ServerPicture::Sticker,
                                path,
                            },
                            "banner" => Action::PickProfilePicture {
                                kind: ProfilePicture::Banner,
                                path,
                            },
                            _ => Action::PickProfilePicture {
                                kind: ProfilePicture::Avatar,
                                path,
                            },
                        };
                        if let Some(window) = window {
                            adapter.borrow_mut().action(&window, action);
                        }
                        Ok(())
                    }
                    command if command.starts_with("stage ") => {
                        if let Some(window) = window {
                            let path = PathBuf::from(&command["stage ".len()..]);
                            adapter
                                .borrow_mut()
                                .action(&window, Action::Stage(vec![path]));
                        }
                        Ok(())
                    }
                    // A file for the thread beside's next message.
                    command if command.starts_with("stage-aside ") => {
                        if let Some(window) = window {
                            let path = PathBuf::from(&command["stage-aside ".len()..]);
                            adapter
                                .borrow_mut()
                                .action(&window, Action::StageAside(vec![path]));
                        }
                        Ok(())
                    }
                    _ => Ok(()),
                };
                if let Err(error) = result {
                    tracing::error!(command, %error, "test window control failed");
                }
            }
        },
    );
    timer
}

/// Return freed heap pages to the system, to separate memory still in use from
/// memory glibc keeps for reuse.
fn trim() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        unsafe extern "C" {
            fn malloc_trim(pad: usize) -> std::ffi::c_int;
        }
        // SAFETY: malloc_trim only releases free memory held by the allocator.
        unsafe { malloc_trim(0) };
    }
    // Windows keeps what a burst of allocations freed, ready for the next
    // burst, in heaps the low-fragmentation heap makes for those sizes.
    // `HeapCompact` joins freed blocks but returns none of the heaps;
    // `HeapOptimizeResources` gives back what they hold, which is what lets a
    // closed picker's memory go.
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Memory::{HeapOptimizeResources, HeapSetInformation};
        // HEAP_OPTIMIZE_RESOURCES_INFORMATION, which windows-sys doesn't name.
        #[repr(C)]
        struct OptimizeResources {
            version: u32,
            flags: u32,
        }
        // HEAP_OPTIMIZE_RESOURCES_CURRENT_VERSION.
        const CURRENT_VERSION: u32 = 1;
        let info = OptimizeResources {
            version: CURRENT_VERSION,
            flags: 0,
        };
        // SAFETY: the information is the one HeapOptimizeResources takes, a
        // null heap handle means every heap of the process, and optimizing
        // them moves nothing in use.
        let ok = unsafe {
            HeapSetInformation(
                std::ptr::null_mut(),
                HeapOptimizeResources,
                std::ptr::from_ref(&info).cast(),
                std::mem::size_of::<OptimizeResources>(),
            )
        };
        if ok == 0 {
            tracing::debug!(
                error = %std::io::Error::last_os_error(),
                "HeapSetInformation(HeapOptimizeResources) failed"
            );
        }
    }
}

/// A picker of many pictures closed: once the frame without it is drawn,
/// Skia lets go of what it kept to draw them, and then the heap gives back
/// what that and the picker freed. Without this the memory stays with the
/// process until something else needs it.
pub(super) fn let_go_after_picker(window: &YapfastWindow) {
    let weak = window.as_weak();
    slint::Timer::single_shot(Duration::from_secs(1), move || {
        i_slint_renderer_skia::yapfast_let_go_of_caches();
        if let Some(window) = weak.upgrade() {
            window.window().request_redraw();
        }
        trim_over(&[500, 2_000, 5_000]);
    });
}

/// Trim now, then again after each of `delays` milliseconds: the last
/// downloads, decodes and animations of a closed picker free their memory as
/// they finish, after the trim the close itself made.
fn trim_over(delays: &'static [u64]) {
    let Some((&delay, rest)) = delays.split_first() else {
        return;
    };
    slint::Timer::single_shot(Duration::from_millis(delay), move || {
        trim();
        trim_over(rest);
    });
}

/// Print the allocator's per-arena totals to standard error: memory held from
/// the system against memory in use.
fn allocator_stats() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        unsafe extern "C" {
            fn malloc_stats();
        }
        // SAFETY: malloc_stats only reads allocator state and writes to stderr.
        unsafe { malloc_stats() };
    }
}

/// The layout a person chose, such as the sidebar width, kept beside the session.
const LAYOUT: &str = "layout.json";

/// A sticker this device kept, as `layout.json` keeps it.
#[derive(Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
struct KeptSticker {
    id: String,
    name: String,
    /// Discord's `format_type`, which its picture's address takes.
    format: u64,
    /// Its picture at the picker's tile size.
    picture: String,
}

/// A sticker this device sent, and how often, as `layout.json` keeps it.
#[derive(Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
struct KeptStickerUse {
    id: String,
    name: String,
    /// Discord's `format_type`, which its picture's address takes.
    format: u64,
    /// Its picture at the picker's tile size.
    picture: String,
    uses: u32,
}

/// A user-created or locally edited server folder on the rail, persisted in `layout.json`.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct LocalFolder {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<u32>,
    pub servers: Vec<String>,
}

/// One locally saved message bookmark persisted in `Layout`.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct SavedBookmark {
    pub(super) id: String,
    pub(super) room: String,
    pub(super) room_name: String,
    pub(super) author: String,
    pub(super) body: String,
    pub(super) time: String,
}

#[derive(Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct Layout {
    sidebar_width: Option<f32>,
    /// The width of a Discord thread shown beside its channel.
    aside_width: Option<f32>,
    /// The expression picker's width, the GIFs and the emoji alike, as its
    /// left edge last dragged it wider. `gif_picker_width` named it while only
    /// the GIFs took it.
    #[serde(alias = "gif_picker_width")]
    picker_width: Option<f32>,
    /// The member list shows until someone closes it.
    members_hidden: bool,
    /// So does the profile beside a one-to-one DM.
    profile_panel_hidden: bool,
    /// How far the whole window is zoomed, as one of [`zoom::LEVELS`]; 100%
    /// unless changed.
    zoom: Option<f32>,
    /// Each server's last selected channel, by server ID.
    channels: HashMap<String, String>,
    /// Each server's collapsed channel categories, by server ID: a Discord
    /// category by its room id, any other by its heading.
    collapsed: HashMap<String, std::collections::BTreeSet<String>>,
    /// The rail's open folders, by folder ID.
    open_folders: std::collections::BTreeSet<String>,
    server_rail_order: Vec<String>,
    /// Locally created or edited server folders on the rail.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    local_folders: Vec<LocalFolder>,
    /// How often this device added each reaction, for the frequent reactions.
    reactions: HashMap<String, u32>,
    /// The stickers this device sent, and how often, for Frequently Used.
    sticker_uses: Vec<KeptStickerUse>,
    /// The stickers this device keeps, for Favorites.
    sticker_favorites: Vec<KeptSticker>,
    /// List Discord channels hidden from this account, locked.
    show_hidden_channels: bool,
    /// Reading in Yapfast marks Discord channels read on Discord; on unless turned off.
    sync_discord_reads: Option<bool>,
    /// Discord shows this account idle after 10 minutes nobody uses Yapfast;
    /// on unless turned off.
    show_idle: Option<bool>,
    /// Games this device names itself: an executable, by file name or full
    /// path, and the game to show for it.
    game_executables: Vec<(String, String)>,
    /// Configured rules for game activity detection and sharing.
    #[serde(default)]
    pub game_activity_rules: Vec<yapfast_core::activity::GameActivityRule>,
    /// Preferred application ID (executable name lowercased) to prioritize when multiple games run.
    #[serde(default)]
    pub preferred_activity_id: Option<String>,
    /// Opt-in Custom Activity plugin (off by default -> zero timers/overhead).
    #[serde(default)]
    pub custom_activity_plugin: bool,
    /// User-configured Rich Presence payload when `custom_activity_plugin` is enabled.
    #[serde(default)]
    pub custom_activity: yapfast_core::activity::CustomActivity,
    /// Unified drag-and-drop activity priority order (lowercased IDs, highest first).
    #[serde(default)]
    pub activity_priority_order: Vec<String>,
    /// Active simulated scenario index (1..=10) for testing / Fake Discord preview; None = live detection.
    #[serde(default)]
    pub active_simulated_scenario: Option<i32>,
    /// Preferred music player for Windows SMTC selection (`None` / `"auto"` = automatic).
    #[serde(default)]
    pub preferred_music_player: Option<String>,
    /// Keep showing music activity while playback is paused (`None` / `Some(true)` = on).
    #[serde(default)]
    pub keep_music_while_paused: Option<bool>,
    /// Opt-in compact music player dock on themes without a built-in player.
    #[serde(default)]
    pub compact_music_dock: bool,
    /// Collapsed state of the compact music player dock across theme changes.
    #[serde(default)]
    pub media_dock_collapsed: bool,
    /// Messages from people this account blocked don't show at all.
    hide_blocked: bool,
    /// Messages from people this account blocked show in full without a collapsed row.
    #[serde(default)]
    show_blocked: bool,
    /// Hide friends' server voice channel activity from the DM list and Friends screen.
    #[serde(default)]
    hide_voice_activity: bool,
    /// Server usernames take their highest role's colour (including enhanced
    /// role gradients); on unless turned off. Kept in sync with
    /// [`Self::role_color_settings`] for backwards compatibility.
    role_colors: Option<bool>,
    /// Granular per-surface toggles for the `Role colours everywhere` plugin.
    #[serde(default)]
    role_color_settings: Option<RoleColorSettings>,
    /// Retain deleted messages and previous versions of edited messages in memory.
    message_logger: bool,
    /// A call from someone's menu starts without asking first.
    skip_call_prompt: bool,
    /// The member list's Activity panel shows only its header.
    activity_cards_hidden: bool,
    /// A message that notifies while Yapfast isn't in front flashes the
    /// taskbar; on unless turned off.
    flash_taskbar: Option<bool>,
    /// Shows the unread counter badge (1..9, 9+) on the taskbar icon; on unless turned off.
    #[serde(default)]
    taskbar_unread_badge: Option<bool>,
    /// DMs pinned to the top of the DM list, by room ID, the first pinned first.
    pinned: Vec<String>,
    /// Message times as 9:41 PM rather than 21:41.
    twelve_hour_clock: bool,
    /// Message times with their seconds, as 21:41:05.
    clock_seconds: bool,
    /// The order of day, month and year, as an index into
    /// [`yapfast_core::clock::DateFormat::ALL`]; follows the clock unless chosen.
    date_format: Option<i32>,
    /// Message text: 0 small, 1 default, 2 large.
    text_size: Option<i32>,
    /// Exact chat message font size in pixels (`12..=24`), compatible with legacy `text_size`.
    #[serde(default)]
    message_font_px: Option<i32>,
    /// Mouse wheel scroll speed percentage (`50..=300`, default 100).
    #[serde(default)]
    scroll_speed: Option<i32>,
    /// Manual reduced motion toggle (used when `sync_reduced_motion` is false).
    #[serde(default)]
    reduced_motion: Option<bool>,
    /// Follow OS reduced-motion setting automatically (default true).
    #[serde(default)]
    sync_reduced_motion: Option<bool>,
    /// Link previews under messages; on unless turned off.
    link_previews: Option<bool>,
    /// A gem by each server booster in the member list; on unless turned off.
    boost_gems: Option<bool>,
    /// Replies mention the person they reply to; on unless turned off.
    reply_ping: Option<bool>,
    /// Tracking comes out of links in sent messages; on unless turned off.
    strip_tracking: Option<bool>,
    /// Alt-hover read-only channel/DM peek preview in the sidebar; on unless turned off.
    #[serde(default)]
    peek_channels: Option<bool>,
    /// Clicking the DM search bar opens Quick Switcher (Ctrl+K) instead of local filter.
    #[serde(default)]
    dm_search_switcher: Option<bool>,
    /// Nameplates show; on unless turned off.
    nameplates: Option<bool>,
    /// Long messages fold to a few lines, with Show more; off unless turned
    /// on.
    collapse_long: bool,
    /// When animations play.
    animate: Animate,
    /// BetterAnimations navigation transitions (chat, DM, and server switches).
    #[serde(default)]
    better_animations: bool,
    /// Configurable Better Animations styles, speed, and opt-in high-FPS mode.
    #[serde(default)]
    anim: BetterAnimSettings,
    /// The profile switches, each as [`Cosmetics`] starts it unless changed.
    profile_effects: Option<bool>,
    decorations: Option<bool>,
    moving_cosmetics: Option<bool>,
    name_styles: Option<bool>,
    server_tags: Option<bool>,
    profile_frames: Option<bool>,
    /// Joining a call turns the microphone on; on unless turned off.
    unmute_on_join: Option<bool>,
    /// Joining a call deafens.
    deafen_on_join: bool,
    /// Your voice is evened out in calls; on unless turned off.
    level_voice: Option<bool>,
    /// What takes out noise in Discord calls, and how far; DeepFilterNet,
    /// at Medium, unless changed.
    noise_suppression: yapfast_core::noise::Suppressor,
    noise_strength: yapfast_core::noise::Strength,
    /// Discord calls take the room's reverb out of the microphone.
    reduce_room_echo: bool,
    /// The quietest speech Discord calls send, in dBFS; -60 unless changed.
    input_sensitivity: Option<i32>,
    /// Whether calls send the voice the gate hears or only while keys are
    /// held, the keys, and how long the microphone sends after they come up,
    /// in ms; Discord's 20 unless changed.
    input_mode: InputMode,
    push_to_talk_key: Option<crate::keybinds::Shortcut>,
    push_to_talk_release_delay: Option<u32>,
    /// Play subtle tones on Push-to-Talk press/release (default true).
    #[serde(default)]
    ptt_sounds: Option<bool>,
    /// Attenuation percentage (0..=100) ducking Go Live & soundboard audio while someone speaks.
    #[serde(default)]
    voice_attenuation: u32,
    /// Borderless in-game voice overlay (explicitly disabled by default).
    #[serde(default)]
    voice_overlay_enabled: bool,
    /// Legacy 4-corner index kept for one-way migration when `voice_overlay_x`/`y` are unset.
    #[serde(default, skip_serializing)]
    voice_overlay_corner: u8,
    /// Show only actively speaking participants in the voice overlay.
    #[serde(default)]
    voice_overlay_speaking_only: bool,
    /// Voice overlay opacity percentage (`25..=100`, default `72`).
    #[serde(default)]
    voice_overlay_opacity: Option<u8>,
    /// Voice overlay scale percentage (`70..=150`, default `100`).
    #[serde(default)]
    voice_overlay_scale: Option<u16>,
    /// Normalized horizontal overlay position (`0.0..=1.0`) relative to the target work area.
    #[serde(default)]
    voice_overlay_x: Option<f32>,
    /// Normalized vertical overlay position (`0.0..=1.0`) relative to the target work area.
    #[serde(default)]
    voice_overlay_y: Option<f32>,
    /// Last Adjust Position monitor bounds `[left, top, right, bottom]` used as fallback
    /// monitor when reopening Adjust Position without a running game.
    #[serde(default)]
    voice_overlay_monitor_rect: Option<[i32; 4]>,
    /// Manual Streamer Mode toggle.
    #[serde(default)]
    streamer_mode: bool,
    /// Automatically enable Streamer Mode when OBS/Streamlabs/XSplit or Go Live is active.
    #[serde(default)]
    streamer_mode_auto_obs: bool,
    // Never overwrite a legacy file if its private records could not be secured.
    #[serde(skip)]
    protect_legacy_layout: bool,
    /// Independent animation category toggles (Stage 5.7, backward-compatible defaults).
    #[serde(default)]
    anim_ui_menus: Option<bool>,
    #[serde(default)]
    anim_avatars: Option<bool>,
    #[serde(default)]
    anim_gifs: Option<bool>,
    #[serde(default)]
    anim_emoji: Option<bool>,
    #[serde(default)]
    anim_profile_effects: Option<bool>,
    /// Persisted one-time user consent for sending channel messages to external Google Translate.
    #[serde(skip)]
    translator_external_consent: bool,
    #[serde(default)]
    translation_grants: std::collections::BTreeMap<String, std::collections::BTreeSet<String>>,
    /// Explicit opt-in for including Message Logger deleted/edit data in Chat Export (default OFF).
    #[serde(default)]
    export_include_logger: bool,
    /// The Keybinds page's keybinds, in its order.
    keybinds: Vec<crate::keybinds::Binding>,
    /// How loud every call sends the microphone and plays, as sliders'
    /// percentages from 0% to 200%; 100% unless changed.
    microphone_volume: Option<u8>,
    speaker_volume: Option<u8>,
    /// How loud people sound in calls, and their streams, by Discord or
    /// Matrix user id; see [`yapfast_core::volume`]. Unlisted people are as they
    /// come.
    volumes: std::collections::BTreeMap<String, f32>,
    stream_volumes: std::collections::BTreeMap<String, f32>,
    /// Independent local media preferences. Active sources stay in the call.
    #[serde(default)]
    media_fx: yapfast_core::media_fx::Preferences,
    /// Those muted for this account alone, from their menu in a call.
    muted_people: std::collections::BTreeSet<String>,
    #[serde(default)]
    mute_owner: Option<String>,
    #[serde(default)]
    account_mutes: std::collections::BTreeMap<String, std::collections::BTreeSet<String>>,
    /// Those whose soundboard sounds this account doesn't hear, from the
    /// same menu.
    soundboard_muted_people: std::collections::BTreeSet<String>,
    /// Whether the server rail shows the compact "read all" button.
    #[serde(default)]
    read_all_notifications_button: bool,
    /// Others do not see when this account is typing.
    #[serde(default)]
    dont_show_typing: Option<bool>,
    /// Built-in Server Member Count plugin toggle.
    #[serde(default)]
    member_count_plugin: Option<bool>,
    /// Built-in Extended Volume plugin toggle (unlocks 400% voice + stream boost).
    #[serde(default)]
    extended_volume_plugin: bool,
    /// Experimental Fake Deafen plugin toggle for Discord voice controls.
    #[serde(default)]
    fake_deafen_plugin: Option<bool>,
    /// Built-in Stream Clips (30s Instant Replay) plugin toggle (off by default -> 0 extra RAM).
    #[serde(default)]
    instant_replay_plugin: bool,
    /// Experimental browser-style Tabs plugin toggle (off by default).
    #[serde(default)]
    tabs_plugin: bool,
    /// Built-in Message Translator plugin toggle (off by default).
    #[serde(default)]
    translator_plugin: bool,
    /// Built-in Chat Export (HTML / Markdown) plugin toggle (off by default).
    #[serde(default)]
    chat_export_plugin: bool,
    /// Automatic check for GitHub release updates on startup (`whyfoboss/yapfast-modified`).
    #[serde(default)]
    auto_update: bool,
    /// Release version explicitly skipped by the user for background badges/toasts.
    #[serde(default)]
    skipped_update_version: Option<String>,
    /// Saved interface language (`"en"` or `"ru"`).
    #[serde(default)]
    language: Option<String>,
    /// Preferred message translation target language (`"auto"`, `"en"`, `"ru"`, ...).
    #[serde(default)]
    translate_target_lang: Option<String>,
    /// Channels and DMs with auto-translation enabled.
    #[serde(skip)]
    auto_translate_rooms: std::collections::BTreeSet<String>,
    /// Auto-compress oversized image/video uploads: Ask (default), Auto, or Off.
    #[serde(default)]
    upload_compression: yapfast_core::compress::CompressionMode,
    /// Old typing setting; kept for migration when reading old layouts, not serialized.
    #[serde(default, skip_serializing)]
    share_typing: Option<bool>,
    /// Desktop notifications, and whether they say what messages say; on unless
    /// turned off.
    notifications: Option<bool>,
    notification_text: Option<bool>,
    /// Whether notifications played the desktop's sound, before Yapfast had its own;
    /// read once, to keep messages quiet for someone who turned it off.
    #[serde(skip_serializing)]
    notification_sound: Option<bool>,
    /// The instrument Yapfast's sounds play on, and how loud they are as a slider's
    /// percentage from 0% to 200%; [`DEFAULT_SOUND_VOLUME`] unless changed.
    sound_set: SoundSet,
    sound_volume: Option<u8>,
    /// Each sound has its own volume too, against that one; [`Self::each_sound`]
    /// holds them.
    adjust_each_sound: bool,
    /// Each sound's own volume as a percentage up to 100%, if it isn't 100%.
    each_sound: std::collections::BTreeMap<Sound, u8>,
    /// Yapfast draws with Skia GPU from its next start; see [`graphics`].
    gpu_rendering: bool,
    /// Screen sharing encodes on the GPU where it has an encoder; on unless
    /// turned off.
    gpu_encoding: Option<bool>,
    /// Show the local Go Live preview at full stream resolution and frame rate.
    #[serde(default)]
    enhanced_live_preview: bool,
    /// One-time migration marker upgrading legacy `enhanced_live_preview: false`
    /// configs to full native stream preview quality by default.
    #[serde(default)]
    live_preview_native_migrated: bool,
    /// Privacy: suppress capturing and uploading outgoing Go Live stream previews.
    #[serde(default)]
    hide_stream_preview: bool,
    /// Show codec, resolution, FPS, and bitrate overlay on watched Go Live streams on hover.
    #[serde(default)]
    show_stream_stats: bool,
    /// When autostart is enabled, start Yapfast minimized to the tray (`--minimized`).
    #[serde(default)]
    start_minimized: bool,
    /// Built-in process-scoped Discord block bypass mode (`auto_turkey` by default, or `off`).
    #[serde(default)]
    discord_bypass: DiscordBypassSetting,
    /// Send UDP priming packets (Drover) before voice/stream IP discovery.
    #[serde(default)]
    voice_udp_prime: bool,
    /// Comma-separated hex packets for UDP priming (`00, 01` by default).
    #[serde(default)]
    voice_udp_prime_packets: Option<String>,
    /// Optional extra first custom hex packet sent before [`Self::voice_udp_prime_packets`].
    #[serde(default)]
    voice_udp_prime_first_packet: Option<String>,
    /// Pause in ms between priming packets and UDP IP discovery (capped at 500 ms).
    #[serde(default)]
    voice_udp_prime_delay_ms: Option<u32>,
    /// Optional proxy URL (`http://`, `https://`, `socks5://`, `socks5h://`) for Discord HTTP/WS/hCaptcha.
    #[serde(default)]
    network_proxy: Option<String>,
    /// The custom visual UI theme chosen (`default`, `dark-plus`, etc.).
    #[serde(default)]
    ui_theme: Option<String>,
    /// The colour palette chosen, by its id; Yap/Bonfire unless chosen.
    theme: Option<String>,
    /// User-chosen UI font family overriding theme default.
    #[serde(default)]
    ui_font: Option<String>,
    /// Stored custom font filename inside `<root>/fonts/`.
    #[serde(default)]
    ui_font_file: Option<String>,
    /// Enable per-slot custom notification and call sounds.
    #[serde(default)]
    custom_sound_set: bool,
    /// The person's own themes, in the order Appearance shows them.
    custom_themes: Vec<theme::Custom>,
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    theme_media: std::collections::BTreeMap<String, appearance::ThemeMedia>,
    /// Application/taskbar icon selection (FollowTheme / Default / Theme / Custom).
    #[serde(default)]
    app_icon: crate::icon::IconChoice,
    /// Whether the tray icon mirrors `app_icon`; defaults to true when `None`.
    #[serde(default)]
    tray_uses_app_icon: Option<bool>,
    /// Independent tray icon selection used when `tray_uses_app_icon` is false.
    #[serde(default)]
    tray_icon: crate::icon::IconChoice,
    /// Closing the window leaves Yapfast in the system tray; on unless turned off.
    close_to_tray: Option<bool>,
    /// Starting Yapfast again on this folder starts another, rather than
    /// showing the running one's window; see [`crate::instance`].
    multiple_windows: bool,
    /// Menus offer Copy ID, as Discord's Developer Mode does; off unless
    /// turned on.
    developer_mode: bool,
    /// The desktop draws the window's title bar; unset, Yapfast draws its own
    /// on desktops that give windows one. See [`title_bar`].
    system_title_bar: Option<bool>,
    /// Where the window was when Yapfast last ran, and how big.
    window: Option<placement::Placement>,
}

/// Granular per-surface toggles for `Role colours everywhere`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct RoleColorSettings {
    pub enabled: bool,
    pub settings_expanded: bool,
    pub messages: bool,
    pub replies: bool,
    pub mentions: bool,
    pub mention_suggestions: bool,
    pub member_list: bool,
    pub activity_panel: bool,
    pub voice_sidebar: bool,
    pub voice_call: bool,
    pub voice_stage: bool,
    pub profiles: bool,
    pub search_pins_peek: bool,
    pub threads_forums: bool,
    pub typing: bool,
    pub gradients: bool,
}

impl Default for RoleColorSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            settings_expanded: false,
            messages: true,
            replies: true,
            mentions: true,
            mention_suggestions: true,
            member_list: true,
            activity_panel: true,
            voice_sidebar: true,
            voice_call: true,
            voice_stage: true,
            profiles: true,
            search_pins_peek: true,
            threads_forums: true,
            typing: true,
            gradients: true,
        }
    }
}

impl RoleColorSettings {
    fn messages(self) -> bool {
        self.enabled && self.messages
    }

    fn replies(self) -> bool {
        self.enabled && self.replies
    }

    fn mentions(self) -> bool {
        self.enabled && self.mentions
    }

    fn mention_suggestions(self) -> bool {
        self.enabled && self.mention_suggestions
    }

    fn member_list(self) -> bool {
        self.enabled && self.member_list
    }

    fn activity_panel(self) -> bool {
        self.enabled && self.activity_panel
    }

    fn voice_sidebar(self) -> bool {
        self.enabled && self.voice_sidebar
    }

    fn voice_call(self) -> bool {
        self.enabled && self.voice_call
    }

    fn voice_stage(self) -> bool {
        self.enabled && self.voice_stage
    }

    fn profiles(self) -> bool {
        self.enabled && self.profiles
    }

    fn search_pins_peek(self) -> bool {
        self.enabled && self.search_pins_peek
    }

    fn threads_forums(self) -> bool {
        self.enabled && self.threads_forums
    }

    fn typing(self) -> bool {
        self.enabled && self.typing
    }

    fn gradients(self) -> bool {
        self.enabled && self.gradients
    }

    fn message_zones(self) -> messages::MessageRoleColors {
        messages::MessageRoleColors {
            messages: self.messages(),
            replies: self.replies(),
            mentions: self.mentions(),
            gradients: self.gradients(),
        }
    }
}

/// Sub-settings for Better Animations and the opt-in High-FPS toggle.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct BetterAnimSettings {
    #[serde(default = "BetterAnimSettings::legacy_version")]
    version: u8,
    switch_style: i32,
    workspace_style: i32,
    #[serde(default = "BetterAnimSettings::missing_tooltip")]
    tooltip_style: i32,
    sidebar_style: i32,
    message_style: i32,
    easing_choice: i32,
    modal_style: i32,
    menu_style: i32,
    hover_style: i32,
    hover_nudge: bool,
    speed: i32,
    high_fps: bool,
    settings_expanded: bool,
}

impl Default for BetterAnimSettings {
    fn default() -> Self {
        Self {
            version: 4,
            switch_style: 1,
            workspace_style: 1,
            tooltip_style: 1,
            sidebar_style: 0,
            message_style: 0,
            easing_choice: 0,
            modal_style: 1,
            menu_style: 1,
            hover_style: 1,
            hover_nudge: false,
            speed: 1,
            high_fps: false,
            settings_expanded: false,
        }
    }
}

impl BetterAnimSettings {
    const fn legacy_version() -> u8 {
        0
    }

    const fn missing_tooltip() -> i32 {
        -1
    }

    /// Migrates v0 navigation switch preset indices after removing Curtain and
    /// horizontal Cube Turn so existing configs land on the closest equivalent.
    fn migrate(&mut self) {
        if self.version == 0 {
            self.workspace_style = match self.workspace_style {
                0 => 0,
                3 => 2,
                5 => 3,
                1 | 2 | 4 => 1,
                _ => 1,
            };
            self.switch_style = match self.switch_style {
                0 => 0,
                2 => 2,
                3 => 3,
                5 => 4,
                1 | 4 => 1,
                _ => 1,
            };
        }
        if self.version < 2 {
            self.tooltip_style = match self.tooltip_style {
                1 => 3,
                2..=5 => self.tooltip_style - 1,
                -1 => 1,
                _ => 0,
            };
            self.version = 2;
        } else if self.tooltip_style == Self::missing_tooltip() {
            self.tooltip_style = 1;
        }
        if self.version < 3 {
            // Both former staged presets now use Layer Build.
            self.menu_style = self.menu_style.clamp(0, 5);
            self.version = 3;
        }
        if self.version < 4 {
            // Nudge moved to an independent toggle (`hover_nudge`) so it can combine
            // with one other hover effect (at most 2 active).
            if self.hover_style == 3 && !self.hover_nudge {
                self.hover_nudge = true;
                self.hover_style = 0;
            }
            self.version = 4;
        } else if self.hover_style == 3 {
            self.hover_nudge = true;
            self.hover_style = 0;
        }
    }
}

/// Yapfast's sounds start as they're made: 12 dB under full scale at the loudest.
const DEFAULT_SOUND_VOLUME: u8 = 100;

/// The noise suppression settings' choices, in the order they show.
const SUPPRESSORS: [yapfast_core::noise::Suppressor; 3] = [
    yapfast_core::noise::Suppressor::DeepFilterNet,
    yapfast_core::noise::Suppressor::RNNoise,
    yapfast_core::noise::Suppressor::Off,
];
const STRENGTHS: [yapfast_core::noise::Strength; 3] = [
    yapfast_core::noise::Strength::Full,
    yapfast_core::noise::Strength::Medium,
    yapfast_core::noise::Strength::Light,
];

/// How calls decide when to send the microphone, as Discord's Input Mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum InputMode {
    #[default]
    VoiceActivity,
    PushToTalk,
}

const INPUT_MODES: [InputMode; 2] = [InputMode::VoiceActivity, InputMode::PushToTalk];

/// When GIFs, animated emoji and stickers play. Held still, an animation
/// decodes no frame past the one showing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
enum Animate {
    /// While Yapfast's window has the focus, as in Discord, so they hold still
    /// on another screen.
    #[default]
    Focused,
    Always,
    Never,
}

/// The animation settings' choices, in the order they show.
const ANIMATES: [Animate; 3] = [Animate::Focused, Animate::Always, Animate::Never];

thread_local! {
    /// Mouse wheel scroll multiplier in percent (`50..=300`, default 100).
    static SCROLL_SPEED: Cell<i32> = const { Cell::new(100) };
    /// Effective reduced-motion state (either manual or synced from OS).
    static REDUCED_MOTION: Cell<bool> = const { Cell::new(false) };
}

/// Queries the host OS reduced-motion preference without spawning subprocesses.
pub(super) fn os_reduced_motion() -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            SPI_GETCLIENTAREAANIMATION, SystemParametersInfoW,
        };
        let mut enabled: i32 = 1;
        // SAFETY: `enabled` is a valid aligned `i32` (`BOOL`) out-parameter for
        // `SPI_GETCLIENTAREAANIMATION`.
        let ok = unsafe {
            SystemParametersInfoW(
                SPI_GETCLIENTAREAANIMATION,
                0,
                (&mut enabled as *mut i32).cast(),
                0,
            )
        };
        ok != 0 && enabled == 0
    }
    #[cfg(target_os = "linux")]
    {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")));
        if let Some(base) = base {
            for rel in ["gtk-4.0/settings.ini", "gtk-3.0/settings.ini"] {
                if let Ok(text) = std::fs::read_to_string(base.join(rel)) {
                    for line in text.lines() {
                        let line = line.trim();
                        if let Some((key, value)) = line.split_once('=')
                            && key.trim().eq_ignore_ascii_case("gtk-enable-animations")
                        {
                            let val = value.trim();
                            return val == "0" || val.eq_ignore_ascii_case("false");
                        }
                    }
                }
            }
        }
        false
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        false
    }
}

/// Asks the desktop to flash Yapfast's taskbar entry, or stops it: an urgency
/// hint on X11, an activation request on Wayland, a flash on Windows.
fn attention(window: &YapfastWindow, wanted: bool) {
    use slint::winit_030::winit::window::UserAttentionType;
    window.window().with_winit_window(|winit| {
        winit.request_user_attention(wanted.then_some(UserAttentionType::Informational));
    });
}

/// Plays animations or holds them still, as the setting and the focus say.
fn show_motion(window: &YapfastWindow) {
    let paused = SURFACE_PAUSED.get();
    let playing = !paused
        && match ANIMATE.get() {
            Animate::Focused => FOCUSED.get(),
            Animate::Always => true,
            Animate::Never => false,
        };
    let minimized = window
        .window()
        .with_winit_window(|native| native.is_minimized().unwrap_or(false))
        .unwrap_or(false);
    let playing = playing && !minimized;
    window
        .global::<Motion>()
        .set_surface_paused(paused || minimized);
    window
        .global::<Motion>()
        .set_window_focused(FOCUSED.get() && !paused && !minimized);
    window.global::<Motion>().set_playing(playing);
    window
        .global::<Motion>()
        .set_never(ANIMATE.get() == Animate::Never);
    // Animated emoji hold still with everything else, at once rather than at
    // the next refresh.
    i_slint_core::yapfast_emoji::set_playing(
        playing && window.get_anim_emoji() && !REDUCED_MOTION.get(),
    );
}

/// Where a setting's value is among its choices.
fn choice<T: PartialEq>(choices: &[T], value: T) -> i32 {
    choices
        .iter()
        .position(|choice| *choice == value)
        .unwrap_or(0) as i32
}

#[cfg(test)]
static VOLUME_TEST_LOCK: std::sync::RwLock<()> = std::sync::RwLock::new(());

/// Calls send the microphone and play at the volume sliders' values.
fn play_call_volumes(window: &YapfastWindow) {
    let gain = |value: i32| yapfast_core::volume::from_slider(value.clamp(0, 200) as f32);
    yapfast_core::volume::set_microphone(gain(window.get_microphone_volume()));
    yapfast_core::volume::set_speakers(gain(window.get_speaker_volume()));
}

/// The choice a setting shows at an index; the first if there's none.
fn chosen<T: Copy>(choices: &[T], index: i32) -> T {
    choices
        .get(usize::try_from(index).unwrap_or(0))
        .copied()
        .unwrap_or(choices[0])
}

impl Layout {
    fn role_colors(&self) -> RoleColorSettings {
        self.role_color_settings
            .unwrap_or_else(|| RoleColorSettings {
                enabled: self.role_colors.unwrap_or(true),
                ..RoleColorSettings::default()
            })
    }

    #[cfg_attr(not(test), allow(dead_code))]
    fn role_colors_everywhere(&self) -> bool {
        self.role_colors().enabled
    }

    fn set_role_colors_everywhere(&mut self, on: bool) {
        let mut settings = self.role_colors();
        settings.enabled = on;
        self.role_colors = Some(on);
        self.role_color_settings = Some(settings);
    }

    fn apply_role_colors(&self, window: &YapfastWindow) {
        let settings = self.role_colors();
        window.set_role_colors_everywhere(settings.enabled);
        let config = window.global::<RoleColorConfig>();
        config.set_settings_expanded(settings.settings_expanded);
        config.set_messages(settings.messages);
        config.set_replies(settings.replies);
        config.set_mentions(settings.mentions);
        config.set_mention_suggestions(settings.mention_suggestions);
        config.set_member_list(settings.member_list);
        config.set_activity_panel(settings.activity_panel);
        config.set_voice_sidebar(settings.voice_sidebar);
        config.set_voice_call(settings.voice_call);
        config.set_voice_stage(settings.voice_stage);
        config.set_profiles(settings.profiles);
        config.set_search_pins_peek(settings.search_pins_peek);
        config.set_threads_forums(settings.threads_forums);
        config.set_typing(settings.typing);
        config.set_gradients(settings.gradients);
    }

    fn read_role_colors(&mut self, window: &YapfastWindow) {
        let config = window.global::<RoleColorConfig>();
        let enabled = window.get_role_colors_everywhere();
        let settings = RoleColorSettings {
            enabled,
            settings_expanded: config.get_settings_expanded(),
            messages: config.get_messages(),
            replies: config.get_replies(),
            mentions: config.get_mentions(),
            mention_suggestions: config.get_mention_suggestions(),
            member_list: config.get_member_list(),
            activity_panel: config.get_activity_panel(),
            voice_sidebar: config.get_voice_sidebar(),
            voice_call: config.get_voice_call(),
            voice_stage: config.get_voice_stage(),
            profiles: config.get_profiles(),
            search_pins_peek: config.get_search_pins_peek(),
            threads_forums: config.get_threads_forums(),
            typing: config.get_typing(),
            gradients: config.get_gradients(),
        };
        self.role_colors = Some(enabled);
        self.role_color_settings = Some(settings);
    }

    /// Hands the date format to what formats times.
    fn apply_date_format(&self) {
        clock::set_date_format(self.date_format.and_then(|index| {
            clock::DateFormat::ALL
                .get(usize::try_from(index).ok()?)
                .copied()
        }));
    }

    pub(super) fn anim_ui_menus_enabled(&self) -> bool {
        self.anim_ui_menus.unwrap_or(self.better_animations)
    }

    pub(super) fn anim_avatars_enabled(&self) -> bool {
        self.anim_avatars.unwrap_or(true)
    }

    pub(super) fn anim_gifs_enabled(&self) -> bool {
        self.anim_gifs.unwrap_or(true)
    }

    pub(super) fn anim_emoji_enabled(&self) -> bool {
        self.anim_emoji.unwrap_or(true)
    }

    pub(super) fn anim_profile_effects_enabled(&self) -> bool {
        self.anim_profile_effects
            .unwrap_or(self.profile_effects.unwrap_or(true))
    }

    fn language_choice(&self) -> clock::Language {
        resolve_initial_language(self.language.as_deref(), detect_system_locale_once())
    }

    fn apply_language(&self, window: &YapfastWindow) -> clock::Language {
        let lang = self.language_choice();
        clock::set_language(lang);
        let ru = lang == clock::Language::Russian;
        window.global::<I18n>().set_ru(ru);
        let index = i32::from(ru);
        if window.get_language() != index {
            window.set_language(index);
        }
        self.apply_translate_languages(window, ru);
        lang
    }

    fn apply_translate_languages(&self, window: &YapfastWindow, ru: bool) {
        let labels: Vec<SharedString> = yapfast_core::translate::TARGET_LANGUAGES
            .iter()
            .map(|lang| SharedString::from(if ru { lang.ru } else { lang.en }))
            .collect();
        window.set_translate_languages(ModelRc::new(VecModel::from(labels)));
        let code = self.translate_target_lang.as_deref().unwrap_or("auto");
        let idx = yapfast_core::translate::target_language_index(code);
        window.set_translate_language_index(idx as i32);
    }

    /// The voice gate's sensitivity, in whole dBFS from -80 to 0.
    fn sensitivity(&self) -> i32 {
        self.input_sensitivity
            .unwrap_or(yapfast_core::noise::DEFAULT_SENSITIVITY as i32)
            .clamp(-80, 0)
    }

    fn voice_overlay_opacity_pct(&self) -> u8 {
        self.voice_overlay_opacity
            .unwrap_or(overlay::DEFAULT_OVERLAY_OPACITY)
            .clamp(overlay::MIN_OVERLAY_OPACITY, overlay::MAX_OVERLAY_OPACITY)
    }

    fn voice_overlay_scale_pct(&self) -> u16 {
        self.voice_overlay_scale
            .unwrap_or(overlay::DEFAULT_OVERLAY_SCALE)
            .clamp(overlay::MIN_OVERLAY_SCALE, overlay::MAX_OVERLAY_SCALE)
    }

    fn voice_overlay_pos(&self) -> (f32, f32) {
        let (fallback_x, fallback_y) = overlay::normalized_from_corner(self.voice_overlay_corner);
        let x = self
            .voice_overlay_x
            .filter(|v| v.is_finite())
            .map_or(fallback_x, |v| v.clamp(0.0, 1.0));
        let y = self
            .voice_overlay_y
            .filter(|v| v.is_finite())
            .map_or(fallback_y, |v| v.clamp(0.0, 1.0));
        (x, y)
    }

    fn overlay_config(&self, edit_mode: bool) -> overlay::OverlayConfig {
        let (pos_x, pos_y) = self.voice_overlay_pos();
        overlay::OverlayConfig {
            enabled: self.voice_overlay_enabled,
            speaking_only: self.voice_overlay_speaking_only,
            opacity: self.voice_overlay_opacity_pct(),
            scale: self.voice_overlay_scale_pct(),
            pos_x,
            pos_y,
            monitor_rect: self.voice_overlay_monitor_rect,
            edit_mode: self.voice_overlay_enabled && edit_mode,
        }
        .sanitized()
    }

    /// The keybinds to watch: the Voice page's push-to-talk keys and the
    /// Keybinds page's, each set and doing something. Push to talk's only in
    /// push to talk, where they do something, as Discord's.
    fn watched_keybinds(&self) -> Vec<crate::keybinds::Watched> {
        let talking = self.input_mode == InputMode::PushToTalk;
        let talk = self
            .push_to_talk_key
            .iter()
            .filter(|_| talking)
            .map(|keys| crate::keybinds::Watched {
                id: crate::keybinds::TALK_SHORTCUT.to_owned(),
                action: crate::keybinds::Action::PushToTalk,
                keys: keys.clone(),
            });
        let others = self.keybinds.iter().filter_map(|binding| {
            if !binding.enabled {
                return None;
            }
            let keys = binding.keys.clone()?;
            match binding.action {
                crate::keybinds::Action::Unassigned => None,
                crate::keybinds::Action::PushToTalk if !talking => None,
                action => Some(crate::keybinds::Watched {
                    id: binding.shortcut_id(),
                    action,
                    keys,
                }),
            }
        });
        talk.chain(others).collect()
    }

    /// How long the microphone sends after the push-to-talk key comes up, in ms.
    fn release_delay(&self) -> u32 {
        self.push_to_talk_release_delay
            .unwrap_or(yapfast_core::push_to_talk::DEFAULT_RELEASE_DELAY)
            .min(yapfast_core::push_to_talk::MOST_RELEASE_DELAY)
    }

    pub fn dont_show_typing(&self) -> bool {
        self.dont_show_typing.unwrap_or(false)
    }

    fn read(root: &std::path::Path) -> Self {
        let mut layout: Self = std::fs::read(root.join(LAYOUT))
            .ok()
            .map(|bytes| {
                let mut layout = Self::read_fields(&bytes);
                if let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes)
                    && let Some(legacy) = value.get("bookmarks")
                    && !legacy.as_array().is_some_and(Vec::is_empty)
                {
                    // There was no owner field in this format. Never use channel membership
                    // as proof; keep an exact, private recovery copy, not an account inbox.
                    layout.protect_legacy_layout = preserve_unassigned(root, legacy).is_err();
                    if !layout.protect_legacy_layout {
                        layout.write(root);
                    } else {
                        tracing::warn!(
                            "could not secure legacy bookmarks; retaining original settings"
                        );
                    }
                }
                layout
            })
            .unwrap_or_default();
        if layout.notification_sound.take() == Some(false) {
            layout.adjust_each_sound = true;
            layout.each_sound.insert(Sound::Message, 0);
            layout.each_sound.insert(Sound::Mention, 0);
        }
        if layout.dont_show_typing.is_none() {
            layout.dont_show_typing = layout.share_typing.take().map(|shared| !shared);
        }
        if layout.game_activity_rules.is_empty() && !layout.game_executables.is_empty() {
            layout.game_activity_rules = layout
                .game_executables
                .iter()
                .map(
                    |(executable, name)| yapfast_core::activity::GameActivityRule {
                        executable: executable.clone(),
                        name: name.clone(),
                        enabled: true,
                        priority: 0,
                        custom_name: Some(name.clone()),
                    },
                )
                .collect();
        }
        if layout.activity_priority_order.is_empty()
            && let Some(preferred) = layout.preferred_activity_id.as_ref()
        {
            let key = preferred.trim().to_lowercase();
            if !key.is_empty() {
                layout.activity_priority_order.push(key);
            }
        }
        theme::tidy(&mut layout.custom_themes);
        if theme::retired_theme(layout.ui_theme.as_deref()) {
            layout.ui_theme = Some("default".to_owned());
        }
        if theme::retired_theme(layout.theme.as_deref()) {
            layout.theme = Some("bonfire".to_owned());
        }
        if layout.ui_theme.is_none() {
            layout.ui_theme =
                theme::migrated_ui_theme(layout.theme.as_deref(), &layout.custom_themes);
        }
        layout.anim.migrate();
        if let Some(settings) = layout.role_color_settings {
            layout.role_colors = Some(settings.enabled);
        } else {
            layout.role_color_settings = Some(RoleColorSettings {
                enabled: layout.role_colors.unwrap_or(true),
                ..RoleColorSettings::default()
            });
        }
        if !layout.live_preview_native_migrated {
            layout.enhanced_live_preview = true;
            layout.live_preview_native_migrated = true;
        }
        layout
    }

    fn read_fields(bytes: &[u8]) -> Self {
        if let Ok(layout) = serde_json::from_slice(bytes) {
            return layout;
        }
        let Ok(serde_json::Value::Object(mut fields)) = serde_json::from_slice(bytes) else {
            tracing::warn!("layout.json does not contain a settings object");
            return Self::default();
        };
        fields.retain(|key, value| {
            let single = serde_json::Map::from_iter([(key.clone(), value.clone())]);
            serde_json::from_value::<Self>(serde_json::Value::Object(single)).is_ok()
        });
        if fields.contains_key("picker_width") {
            fields.remove("gif_picker_width");
        }
        tracing::warn!("recovered readable settings from layout.json");
        serde_json::from_value(serde_json::Value::Object(fields)).unwrap_or_default()
    }

    /// The profile switches, as saved.
    fn cosmetics(&self) -> Cosmetics {
        let default = Cosmetics::default();
        Cosmetics {
            effects: self.profile_effects.unwrap_or(default.effects),
            decorations: self.decorations.unwrap_or(default.decorations),
            moving: self.moving_cosmetics.unwrap_or(default.moving),
            name_styles: self.name_styles.unwrap_or(default.name_styles),
            server_tags: self.server_tags.unwrap_or(default.server_tags),
            frames: self.profile_frames.unwrap_or(default.frames),
        }
    }

    /// Sets Settings' profile switches as saved, and whether collectibles'
    /// animated pictures may be asked for.
    fn effective_message_font_px(&self) -> i32 {
        self.message_font_px
            .map(|px| px.clamp(12, 24))
            .unwrap_or_else(|| match self.text_size.unwrap_or(1) {
                0 => 14,
                2 => 18,
                _ => 0,
            })
    }

    fn effective_reduced_motion(&self) -> bool {
        if self.sync_reduced_motion.unwrap_or(true) {
            os_reduced_motion()
        } else {
            self.reduced_motion.unwrap_or(false)
        }
    }

    fn show_cosmetics(&self, window: &YapfastWindow) {
        let reduced = self.effective_reduced_motion();
        REDUCED_MOTION.set(reduced);
        let cosmetics = self.cosmetics();
        let looks = window.global::<Looks>();
        let allow_profile_effects = self.anim_profile_effects_enabled();
        let allow_ui_menus = self.anim_ui_menus_enabled();
        let allow_avatars = self.anim_avatars_enabled();
        let allow_gifs = self.anim_gifs_enabled();
        let allow_emoji = self.anim_emoji_enabled();
        looks.set_profile_effects(cosmetics.effects && allow_profile_effects);
        looks.set_decorations(cosmetics.decorations);
        looks.set_moving(cosmetics.moving && !reduced);
        looks.set_name_styles(cosmetics.name_styles);
        looks.set_server_tags(cosmetics.server_tags);
        looks.set_profile_frames(cosmetics.frames);
        let effective = self.better_animations && !reduced;
        looks.set_better_animations(effective);
        let anim = window.global::<AnimConfig>();
        anim.set_anim_ui_menus(allow_ui_menus && !reduced);
        window.set_anim_avatars(allow_avatars);
        window.set_anim_gifs(allow_gifs);
        window.set_anim_emoji(allow_emoji);
        window.set_anim_profile_effects(allow_profile_effects);
        anim.set_switch_style(self.anim.switch_style.clamp(0, 4));
        anim.set_workspace_style(self.anim.workspace_style.clamp(0, 3));
        anim.set_tooltip_style(self.anim.tooltip_style.clamp(0, 4));
        anim.set_sidebar_style(self.anim.sidebar_style.clamp(0, 3));
        anim.set_message_style(self.anim.message_style.clamp(0, 3));
        anim.set_easing_choice(self.anim.easing_choice.clamp(0, 3));
        anim.set_modal_style(self.anim.modal_style.clamp(0, 5));
        anim.set_menu_style(self.anim.menu_style.clamp(0, 5));
        let hover_style = match self.anim.hover_style {
            1 | 2 | 4 | 5 => self.anim.hover_style,
            _ => 0,
        };
        anim.set_hover_style(hover_style);
        anim.set_hover_nudge(self.anim.hover_nudge || self.anim.hover_style == 3);
        anim.set_speed(self.anim.speed.clamp(0, 4));
        anim.set_high_fps(self.anim.high_fps);
        anim.set_settings_expanded(self.anim.settings_expanded);
        pictures::set_moving_collectibles(cosmetics.moving && allow_profile_effects && !reduced);
        pictures::set_animation_gates(allow_avatars && !reduced, allow_gifs && !reduced);
    }

    /// Reads Settings' profile switches.
    fn read_cosmetics(&mut self, window: &YapfastWindow) {
        let was_reduced = REDUCED_MOTION.get();
        let reduced = self.effective_reduced_motion();
        REDUCED_MOTION.set(reduced);
        let looks = window.global::<Looks>();
        if self.anim_profile_effects_enabled() {
            self.profile_effects = Some(looks.get_profile_effects());
        }
        self.decorations = Some(looks.get_decorations());
        if !reduced && !was_reduced {
            self.moving_cosmetics = Some(looks.get_moving());
            self.better_animations = looks.get_better_animations();
        }
        self.name_styles = Some(looks.get_name_styles());
        self.server_tags = Some(looks.get_server_tags());
        self.profile_frames = Some(looks.get_profile_frames());
        looks.set_moving(self.cosmetics().moving && !reduced);
        let effective = self.better_animations && !reduced;
        looks.set_better_animations(effective);
        let anim = window.global::<AnimConfig>();
        let hover_style = match anim.get_hover_style() {
            1 | 2 | 4 | 5 => anim.get_hover_style(),
            _ => 0,
        };
        self.anim = BetterAnimSettings {
            version: 4,
            switch_style: anim.get_switch_style().clamp(0, 4),
            workspace_style: anim.get_workspace_style().clamp(0, 3),
            tooltip_style: anim.get_tooltip_style().clamp(0, 4),
            sidebar_style: anim.get_sidebar_style().clamp(0, 3),
            message_style: anim.get_message_style().clamp(0, 3),
            easing_choice: anim.get_easing_choice().clamp(0, 3),
            modal_style: anim.get_modal_style().clamp(0, 5),
            menu_style: anim.get_menu_style().clamp(0, 5),
            hover_style,
            hover_nudge: anim.get_hover_nudge(),
            speed: anim.get_speed().clamp(0, 4),
            high_fps: anim.get_high_fps(),
            settings_expanded: anim.get_settings_expanded(),
        };
        self.show_cosmetics(window);
    }

    /// Applies internal legacy game rules and disabled-game exclusions.
    fn apply_custom_games(&self, _window: &YapfastWindow) {
        discord::set_custom_games(&self.game_executables);
        #[cfg(feature = "discord")]
        {
            yapfast_core::yapfast_discord::game_detection::custom_games::set_disabled(
                self.game_activity_rules
                    .iter()
                    .filter(|rule| !rule.enabled)
                    .flat_map(|rule| {
                        [
                            Some(&rule.executable),
                            Some(&rule.name),
                            rule.custom_name.as_ref(),
                        ]
                        .into_iter()
                        .flatten()
                        .cloned()
                    }),
            );
            let priority_groups: Vec<Vec<String>> = self
                .activity_priority_order
                .iter()
                .map(|entry| {
                    let mut aliases = vec![entry.clone()];
                    for rule in &self.game_activity_rules {
                        if rule.executable.eq_ignore_ascii_case(entry)
                            || rule.name.eq_ignore_ascii_case(entry)
                            || rule
                                .custom_name
                                .as_deref()
                                .is_some_and(|custom| custom.eq_ignore_ascii_case(entry))
                        {
                            aliases.push(rule.executable.clone());
                            aliases.push(rule.name.clone());
                            if let Some(custom) = &rule.custom_name {
                                aliases.push(custom.clone());
                            }
                        }
                    }
                    aliases
                })
                .collect();
            yapfast_core::yapfast_discord::game_detection::custom_games::set_priority_order(
                priority_groups,
            );
        }
    }

    /// Synchronizes the Custom Activity plugin switch and draft fields to the window.
    fn apply_custom_activity(&self, window: &YapfastWindow) {
        window.set_custom_activity_plugin(self.custom_activity_plugin);
        window.set_custom_activity_enabled(self.custom_activity.enabled);
        window.set_custom_activity_kind(self.custom_activity.kind.index());
        window.set_custom_activity_name(self.custom_activity.name.as_str().into());
        window.set_custom_activity_details(self.custom_activity.details.as_str().into());
        window.set_custom_activity_state(self.custom_activity.state.as_str().into());
        window.set_custom_activity_large_image(self.custom_activity.large_image.as_str().into());
        window.set_custom_activity_large_text(self.custom_activity.large_text.as_str().into());
        window.set_custom_activity_small_image(self.custom_activity.small_image.as_str().into());
        window.set_custom_activity_small_text(self.custom_activity.small_text.as_str().into());
        window.set_custom_activity_stream_url(self.custom_activity.stream_url.as_str().into());
        window.set_custom_activity_elapsed(self.custom_activity.show_elapsed);
    }

    /// A sound's own volume as a percentage: 100% unless adjusted.
    fn each_sound(&self, sound: Sound) -> u8 {
        self.each_sound
            .get(&sound)
            .copied()
            .filter(|_| self.adjust_each_sound)
            .unwrap_or(100)
    }

    /// How loud a sound plays, as a gain.
    fn sound_gain(&self, sound: Sound) -> f32 {
        sounds::gain(self.sound_volume.unwrap_or(DEFAULT_SOUND_VOLUME))
            * sounds::gain(self.each_sound(sound))
    }

    fn active_theme_media(&self) -> Option<&appearance::ThemeMedia> {
        self.theme
            .as_deref()
            .and_then(|id| self.theme_media.get(id))
    }

    fn effective_theme_style(&self) -> (theme::Style, Option<String>) {
        if let Some(theme_id) = self.theme.as_deref()
            && let Some(custom) = self.custom_themes.iter().find(|entry| entry.id == theme_id)
        {
            let base = custom.base_ui_theme.as_deref().or(self.ui_theme.as_deref());
            let style = theme::ui_style(base).with_overrides(&custom.style_overrides);
            let family = self
                .active_theme_media()
                .and_then(appearance::ThemeMedia::family)
                .or(custom.style_overrides.font_family.as_deref());
            return (style, family.map(str::to_owned));
        }
        (theme::ui_style(self.ui_theme.as_deref()), None)
    }

    // Appearance checks can apply these preferences without changing global audio gains.
    fn apply_appearance(&self, window: &YapfastWindow) {
        // Before the first frame, which the event loop draws. A window made
        // again, after closing to the tray, keeps the theme this way too.
        let ui_theme = theme::chosen_ui_theme(self.ui_theme.as_deref());
        let default_theme = window
            .global::<ClientStyle>()
            .get_enabled()
            .then_some("bonfire");
        let (id, chosen) =
            theme::chosen(self.theme.as_deref().or(default_theme), &self.custom_themes);
        let ui_theme = self
            .custom_themes
            .iter()
            .find(|entry| entry.id == id)
            .and_then(|entry| entry.base_ui_theme.as_deref())
            .and_then(theme::find_ui_theme)
            .unwrap_or(ui_theme);
        let chosen = theme::adapt_for_ui(Some(ui_theme.id), id, chosen);
        chosen.apply(window);
        let (style, theme_font) = self.effective_theme_style();
        let active_font = self
            .ui_font
            .as_deref()
            .filter(|f| !f.trim().is_empty())
            .or(theme_font.as_deref());
        style.apply_with_font(window, active_font);
        window.set_ui_theme_id(ui_theme.id.into());
        window.set_ui_themes(theme::ui_theme_cards());
        window.set_theme_id(id.into());
        window.set_themes(theme::cards(&self.custom_themes));
        window.set_ui_font_name(active_font.unwrap_or("").into());
        if let Some(width) = self.sidebar_width {
            window.set_sidebar_width(width);
        }
    }

    fn resolve_icon_source(
        &self,
        root: &std::path::Path,
        choice: &crate::icon::IconChoice,
        active_theme: theme::Theme,
        ui_theme_id: Option<&str>,
    ) -> crate::icon::IconSource {
        match choice {
            crate::icon::IconChoice::FollowTheme => {
                crate::icon::IconSource::from_colors(active_theme.accent, active_theme.on_accent)
            }
            crate::icon::IconChoice::Default => crate::icon::IconSource::default(),
            crate::icon::IconChoice::Theme { id } => {
                let (tid, t) = theme::chosen(Some(id.as_str()), &self.custom_themes);
                let adapted = theme::adapt_for_ui(ui_theme_id, tid, t);
                crate::icon::IconSource::from_colors(adapted.accent, adapted.on_accent)
            }
            crate::icon::IconChoice::Custom { path } => {
                let mut components = std::path::Path::new(path).components();
                let valid_file = match (components.next(), components.next()) {
                    (Some(std::path::Component::Normal(file_name)), None) => Some(file_name),
                    _ => None,
                };
                valid_file
                    .map(|file_name| root.join("icons").join(file_name))
                    .and_then(|candidate| {
                        crate::icon::load_cached_custom_icon(&candidate).map(|pixels| {
                            use std::hash::{Hash, Hasher};
                            let mut h = std::collections::hash_map::DefaultHasher::new();
                            candidate.hash(&mut h);
                            if let Ok(meta) = std::fs::metadata(&candidate) {
                                meta.len().hash(&mut h);
                                if let Ok(modified) = meta.modified() {
                                    modified
                                        .duration_since(std::time::UNIX_EPOCH)
                                        .ok()
                                        .map(|d| d.as_nanos())
                                        .hash(&mut h);
                                }
                            }
                            crate::icon::IconSource::Custom {
                                revision: h.finish(),
                                pixels,
                            }
                        })
                    })
                    .unwrap_or_else(|| {
                        crate::icon::IconSource::from_colors(
                            active_theme.accent,
                            active_theme.on_accent,
                        )
                    })
            }
        }
    }

    fn apply_icons(&self, root: &std::path::Path, window: &YapfastWindow, write_disk: bool) {
        self.apply_icons_inner(root, window, write_disk, true);
    }

    fn apply_icons_startup(&self, root: &std::path::Path, window: &YapfastWindow) {
        self.apply_icons_inner(root, window, true, false);
    }

    fn apply_icons_inner(
        &self,
        root: &std::path::Path,
        window: &YapfastWindow,
        write_disk: bool,
        reapply_window: bool,
    ) {
        let ui_theme = theme::chosen_ui_theme(self.ui_theme.as_deref());
        let default_theme = window
            .global::<ClientStyle>()
            .get_enabled()
            .then_some("bonfire");
        let (id, chosen) =
            theme::chosen(self.theme.as_deref().or(default_theme), &self.custom_themes);
        let chosen = theme::adapt_for_ui(Some(ui_theme.id), id, chosen);
        let app_source = self.resolve_icon_source(root, &self.app_icon, chosen, Some(ui_theme.id));
        let tray_source = if self.tray_uses_app_icon.unwrap_or(true) {
            app_source.clone()
        } else {
            self.resolve_icon_source(root, &self.tray_icon, chosen, Some(ui_theme.id))
        };
        if reapply_window {
            crate::icon::apply_icon_source(window, app_source.clone(), write_disk);
        } else {
            crate::icon::apply_icon_source_without_reapply(window, app_source.clone(), write_disk);
        }
        crate::tray::set_icon_source(tray_source.clone());
        self.sync_icon_ui(window, &app_source, &tray_source);
    }

    fn sync_icon_ui(
        &self,
        window: &YapfastWindow,
        app_source: &crate::icon::IconSource,
        tray_source: &crate::icon::IconSource,
    ) {
        fn encode_choice(choice: &crate::icon::IconChoice) -> (i32, &str) {
            match choice {
                crate::icon::IconChoice::FollowTheme => (0, ""),
                crate::icon::IconChoice::Default => (1, ""),
                crate::icon::IconChoice::Theme { id } => (2, id.as_str()),
                crate::icon::IconChoice::Custom { .. } => (3, ""),
            }
        }
        let render_preview = |source: &crate::icon::IconSource| -> slint::Image {
            crate::icon::render_source_rgba(64, source)
                .map(|rgba| {
                    let mut buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(64, 64);
                    if rgba.len() == buf.as_bytes().len() {
                        buf.make_mut_bytes().copy_from_slice(&rgba);
                    }
                    slint::Image::from_rgba8(buf)
                })
                .unwrap_or_default()
        };
        let (app_mode, app_theme) = encode_choice(&self.app_icon);
        window.set_app_icon_mode(app_mode);
        window.set_app_icon_theme_id(app_theme.into());
        window.set_app_icon_preview(render_preview(app_source));
        window.set_tray_uses_app_icon(self.tray_uses_app_icon.unwrap_or(true));
        let (tray_mode, tray_theme) = encode_choice(&self.tray_icon);
        window.set_tray_icon_mode(tray_mode);
        window.set_tray_icon_theme_id(tray_theme.into());
        window.set_tray_icon_preview(render_preview(tray_source));
    }

    fn apply(&self, window: &YapfastWindow) {
        self.apply_language(window);
        self.apply_date_format();
        self.apply_custom_games(window);
        self.apply_custom_activity(window);
        window.set_show_idle(self.show_idle.unwrap_or(true));
        let (hide_blocked, show_blocked) = if self.show_blocked {
            (false, true)
        } else {
            (self.hide_blocked, false)
        };
        window.set_hide_blocked(hide_blocked);
        window.set_show_blocked(show_blocked);
        window.set_hide_voice_activity(self.hide_voice_activity);
        self.apply_role_colors(window);
        window.set_message_logger(self.message_logger);
        window.set_skip_call_prompt(self.skip_call_prompt);
        window.set_activity_cards_hidden(self.activity_cards_hidden);
        window.set_flash_taskbar(self.flash_taskbar.unwrap_or(true));
        window.set_taskbar_unread_badge(self.taskbar_unread_badge.unwrap_or(true));
        self.apply_appearance(window);
        if let Some(width) = self.aside_width {
            window.set_aside_width(width);
        }
        if let Some(width) = self.picker_width {
            window.set_picker_width(width);
        }
        window.set_member_list(!self.members_hidden);
        window.set_profile_panel(!self.profile_panel_hidden);
        window.set_twelve_hour_clock(self.twelve_hour_clock);
        window.set_clock_seconds(self.clock_seconds);
        window.set_date_format(self.date_format.unwrap_or(-1));
        let font_px = self.effective_message_font_px();
        window.set_message_font_px(font_px);
        window.set_text_size(if font_px == 0 {
            self.text_size.unwrap_or(1).clamp(0, 2)
        } else if font_px <= 14 {
            0
        } else if font_px >= 18 {
            2
        } else {
            1
        });
        let scroll_speed = self.scroll_speed.unwrap_or(100).clamp(50, 300);
        window.set_scroll_speed(scroll_speed);
        SCROLL_SPEED.set(scroll_speed);
        let sync_rm = self.sync_reduced_motion.unwrap_or(true);
        let manual_rm = self.reduced_motion.unwrap_or(false);
        window.set_sync_reduced_motion(sync_rm);
        window.set_reduced_motion(manual_rm);
        window.set_os_reduced_motion(os_reduced_motion());
        window.set_link_previews(self.link_previews.unwrap_or(true));
        window.set_boost_gems(self.boost_gems.unwrap_or(true));
        window.set_reply_ping_default(self.reply_ping.unwrap_or(true));
        window.set_strip_tracking(self.strip_tracking.unwrap_or(true));
        window.set_peek_channels(self.peek_channels.unwrap_or(true));
        window.set_dm_search_switcher(self.dm_search_switcher.unwrap_or(false));
        window.set_show_nameplates(self.nameplates.unwrap_or(true));
        window.set_collapse_long(self.collapse_long);
        window.set_upload_compression(self.upload_compression.to_index());
        window.set_animate(choice(&ANIMATES, self.animate));
        ANIMATE.set(self.animate);
        self.show_cosmetics(window);
        show_motion(window);
        window.set_unmute_on_join(self.unmute_on_join.unwrap_or(true));
        window.set_deafen_on_join(self.deafen_on_join);
        window.set_level_voice(self.level_voice.unwrap_or(true));
        yapfast_core::leveling::set_enabled(self.level_voice.unwrap_or(true));
        window.set_noise_suppression(choice(&SUPPRESSORS, self.noise_suppression));
        window.set_noise_strength(choice(&STRENGTHS, self.noise_strength));
        yapfast_core::noise::set(self.noise_suppression);
        yapfast_core::noise::set_strength(self.noise_strength);
        window.set_dereverb(self.reduce_room_echo);
        yapfast_core::noise::set_dereverb(self.reduce_room_echo);
        let sensitivity = self.sensitivity();
        window.set_sensitivity(sensitivity);
        yapfast_core::noise::set_sensitivity(sensitivity as f32);
        window.set_input_mode(choice(&INPUT_MODES, self.input_mode));
        yapfast_core::push_to_talk::set_on(self.input_mode == InputMode::PushToTalk);
        window.set_talk_key(
            self.push_to_talk_key
                .as_ref()
                .map(crate::keybinds::Shortcut::name)
                .unwrap_or_default()
                .into(),
        );
        window.set_talk_delay(self.release_delay() as i32);
        yapfast_core::push_to_talk::set_release_delay(self.release_delay());
        let ptt_sounds = self.ptt_sounds.unwrap_or(true);
        window.set_ptt_sounds(ptt_sounds);
        yapfast_core::push_to_talk::set_sounds(ptt_sounds);
        let attenuation = self.voice_attenuation.min(100);
        window.set_voice_attenuation(attenuation as i32);
        yapfast_core::push_to_talk::set_attenuation(attenuation);
        window.set_voice_overlay_enabled(self.voice_overlay_enabled);
        window.set_voice_overlay_speaking_only(self.voice_overlay_speaking_only);
        window.set_voice_overlay_opacity(i32::from(self.voice_overlay_opacity_pct()));
        window.set_voice_overlay_scale(i32::from(self.voice_overlay_scale_pct()));
        window.set_voice_overlay_positioning(false);
        window.set_streamer_mode(self.streamer_mode);
        window.set_streamer_mode_auto_obs(self.streamer_mode_auto_obs);
        window
            .global::<StreamerMode>()
            .set_active(self.streamer_mode);
        window.set_microphone_volume(self.microphone_volume.unwrap_or(100).into());
        window.set_speaker_volume(self.speaker_volume.unwrap_or(100).into());
        play_call_volumes(window);
        for (person, volume) in &self.volumes {
            yapfast_core::volume::set(yapfast_core::volume::Kind::Voice, person, *volume);
        }
        for (person, volume) in &self.stream_volumes {
            yapfast_core::volume::set(yapfast_core::volume::Kind::Stream, person, *volume);
        }
        for person in &self.muted_people {
            yapfast_core::volume::mute(person, true);
        }
        for person in &self.soundboard_muted_people {
            yapfast_core::volume::mute_soundboard(person, true);
        }
        window.set_dont_show_typing(self.dont_show_typing());
        window.set_member_count_plugin(self.member_count_plugin.unwrap_or(false));
        yapfast_core::volume::set_extended(self.extended_volume_plugin);
        window.set_extended_volume_plugin(self.extended_volume_plugin);
        window.set_fake_deafen_plugin(self.fake_deafen_plugin.unwrap_or(false));
        window.set_instant_replay_plugin(self.instant_replay_plugin);
        media_fx::show(window, self.media_fx);
        window.set_tabs_plugin(self.tabs_plugin);
        window.set_translator_plugin(self.translator_plugin);
        window.set_translator_consented(self.translator_external_consent);
        window.set_chat_export_plugin(self.chat_export_plugin);
        window.set_export_include_logger(self.export_include_logger);
        window.set_preferred_music_player_index(music_player_index(
            self.preferred_music_player.as_deref(),
        ));
        window.set_keep_music_while_paused(self.keep_music_while_paused.unwrap_or(true));
        window.set_compact_music_dock(self.compact_music_dock);
        window
            .global::<yapfast_ui::MediaPlayer>()
            .set_collapsed(self.media_dock_collapsed);
        window.set_auto_update(self.auto_update);
        window.set_read_all_notifications_button(self.read_all_notifications_button);
        window.set_notifications(self.notifications.unwrap_or(true));
        window.set_notification_text(self.notification_text.unwrap_or(true));
        window.set_sound_set(choice(&SoundSet::ALL, self.sound_set));
        window.set_sound_volume(self.sound_volume.unwrap_or(DEFAULT_SOUND_VOLUME).into());
        window.set_adjust_each_sound(self.adjust_each_sound);
        window.set_custom_sound_set(self.custom_sound_set);
        window.set_gpu_rendering(self.gpu_rendering);
        window.set_gpu_encoding(self.gpu_encoding.unwrap_or(true));
        window.set_enhanced_live_preview(self.enhanced_live_preview);
        window.set_hide_stream_preview(self.hide_stream_preview);
        window.set_show_stream_stats(self.show_stream_stats);
        #[cfg(feature = "discord")]
        {
            yapfast_core::stream_worker::set_hardware_encoding(self.gpu_encoding.unwrap_or(true));
            yapfast_core::stream_worker::set_enhanced_live_preview(self.enhanced_live_preview);
            yapfast_core::stream_worker::set_hide_stream_preview(self.hide_stream_preview);
            yapfast_core::stream_worker::set_instant_replay(self.instant_replay_plugin);
        }
        if autostart::mode() == autostart::Mode::Off {
            window.set_start_minimized(self.start_minimized);
        }
        apply_network_bypass(self);
        window.set_discord_bypass_mode(self.discord_bypass.to_index());
        window.set_voice_udp_prime(self.voice_udp_prime);
        window.set_voice_udp_prime_packets(
            self.voice_udp_prime_packets
                .as_deref()
                .unwrap_or(DEFAULT_PRIME_PACKETS)
                .into(),
        );
        window.set_voice_udp_prime_first_packet(
            self.voice_udp_prime_first_packet
                .as_deref()
                .unwrap_or("")
                .into(),
        );
        window.set_voice_udp_prime_delay_ms(
            self.voice_udp_prime_delay_ms
                .unwrap_or(DEFAULT_PRIME_DELAY_MS)
                .min(500) as i32,
        );
        window
            .set_voice_udp_prime_error(apply_network_prime(self).err().unwrap_or_default().into());
        let saved_proxy = self.network_proxy.as_deref().unwrap_or("").trim();
        window.set_network_proxy(saved_proxy.into());
        window.set_network_proxy_error(
            validate_proxy_text(saved_proxy)
                .err()
                .unwrap_or_default()
                .into(),
        );
        window.set_close_to_tray(self.close_to_tray.unwrap_or(true));
        window.set_multiple_windows(self.multiple_windows);
        window.set_developer_mode(self.developer_mode);
        title_bar::show(window, self.system_title_bar);
        let each: Vec<i32> = Sound::ALL
            .iter()
            .map(|sound| self.each_sound.get(sound).copied().unwrap_or(100).into())
            .collect();
        window.set_each_sound(ModelRc::new(VecModel::from(each)));
    }

    /// A message's row as these preferences show it: its time on the chosen clock, with its
    /// date when it's from another day, its link previews only when they're on, and its
    /// author's name style and server tag only as the profile switches let them show.
    fn restyle(&self, message: &ChatMessage, mut row: MessageRow) -> MessageRow {
        let cosmetics = self.cosmetics();
        if !cosmetics.name_styles {
            row.name_style = ModelRc::default();
        }
        if !cosmetics.server_tags {
            row.tag = SharedString::default();
            row.tag_badge = SharedString::default();
        }
        if message.timestamp != 0 {
            let (twelve_hour, with_seconds) = (self.twelve_hour_clock, self.clock_seconds);
            let now = yapfast_core::clock::now_ms() / 1000;
            let sent = yapfast_core::clock::sent(message.timestamp, now, twelve_hour, with_seconds);
            // The gutter beside a grouped message is narrow, so it shows only the clock time,
            // without AM and PM.
            let time = yapfast_core::clock::time_with(message.timestamp, twelve_hour, with_seconds);
            let short_time = time.split_whitespace().next().unwrap_or_default();
            row.short_time_seconds = short_time.matches(':').count() >= 2;
            row.short_time = short_time.into();
            if let Some(notice) = &message.notice
                && !message.blocked
            {
                row.styled = notice_text(message, notice, &sent, self.role_colors().messages());
            }
            row.time_styled = slint::StyledText::from_plain_text(&sent);
            row.time = sent.into();
        }
        if !self.link_previews.unwrap_or(true) {
            row.embeds = ModelRc::default();
            // A bot's card can be the whole message; say it's there.
            if message.body.trim().is_empty()
                && !message.attachments.iter().any(|attachment| {
                    matches!(
                        attachment.placement,
                        Placement::Message | Placement::Sticker
                    )
                })
                && let Some(embed) = message.embeds.first()
            {
                row.hidden_card = if embed.title.is_empty() {
                    i18n::tr(
                        "A card, hidden while link previews are off.",
                        "Карточка скрыта, пока предпросмотр ссылок выключен.",
                    )
                    .into()
                } else if i18n::is_ru() {
                    format!(
                        "Карточка «{}» скрыта, пока предпросмотр ссылок выключен.",
                        embed.title
                    )
                    .into()
                } else {
                    format!(
                        "A card, \"{}\", hidden while link previews are off.",
                        embed.title
                    )
                    .into()
                };
            }
        }
        row
    }

    /// A lost layout only costs the person their arrangement; it never stops Yapfast.
    fn write(&self, root: &std::path::Path) {
        use std::io::Write as _;

        if self.protect_legacy_layout {
            return;
        }
        let result = std::fs::create_dir_all(root).and_then(|()| {
            let mut beside = tempfile::NamedTempFile::new_in(root)?;
            beside.write_all(&serde_json::to_vec(self).expect("layout serializes"))?;
            beside.persist(root.join(LAYOUT))?;
            Ok::<(), std::io::Error>(())
        });
        if let Err(error) = result {
            tracing::warn!(%error, "could not store the window layout");
        }
    }
}

#[derive(Default)]
struct Models {
    servers: Rc<VecModel<ServerRow>>,
    rooms: Rc<VecModel<RoomRow>>,
    /// Discord friend requests and message requests, on the requests screen.
    requests_incoming: Rc<VecModel<RequestRow>>,
    requests_sent: Rc<VecModel<RequestRow>>,
    requests_spam: Rc<VecModel<RequestRow>>,
    messages: Rc<VecModel<MessageRow>>,
    /// The messages of the thread beside the open channel.
    aside_messages: Rc<VecModel<MessageRow>>,
    roster: Rc<VecModel<MemberRow>>,
    /// What the members are doing, in the panel above the member list.
    roster_activity: Rc<VecModel<MemberActivityRow>>,
    /// What waits in the title bar's inbox, while it is open.
    inbox: Rc<VecModel<InboxRow>>,
    inbox_bookmarks: Rc<VecModel<BookmarkRow>>,
    forum_filter_tags: Rc<VecModel<PostTagChoice>>,
    search_filter_chips: Rc<VecModel<SearchChip>>,
    voice_record_bars: Rc<VecModel<f32>>,
    mentions: Rc<VecModel<MentionRow>>,
    new_dm_people: Rc<VecModel<ContactRow>>,
    /// The open DM's pinned messages, what its search found, and the
    /// friends its picker offers.
    pins: Rc<VecModel<FoundRow>>,
    /// The open channel's list of its threads.
    thread_rows: Rc<VecModel<ThreadRow>>,
    /// The open forum's posts.
    post_rows: Rc<VecModel<PostRow>>,
    /// The form for a post's chosen tags, and those it offers.
    post_chosen_tags: Rc<VecModel<PostTagChoice>>,
    post_tag_choices: Rc<VecModel<PostTagChoice>>,
    /// The Reactions window's reactions, and who reacted with the chosen one.
    reaction_pills: Rc<VecModel<ReactionPill>>,
    reactor_rows: Rc<VecModel<ReactorRow>>,
    /// The answers of the poll being made.
    poll_answers: Rc<VecModel<PollAnswerDraft>>,
    search_results: Rc<VecModel<FoundRow>>,
    search_pages: Rc<VecModel<SearchPageButton>>,
    search_filter_suggestions: Rc<VecModel<SearchFilterItem>>,
    saved_accounts: Rc<VecModel<SavedAccountRow>>,
    peek_messages: Rc<VecModel<PeekMessageRow>>,
    history_entries: Rc<VecModel<EditHistoryRow>>,
    add_people: Rc<VecModel<PickRow>>,
    role_members: Rc<VecModel<MemberRow>>,
    bar_reactions: Rc<VecModel<EmojiCell>>,
    menu_reactions: Rc<VecModel<EmojiCell>>,
    emoji_rows: Rc<VecModel<EmojiRow>>,
    /// What the picker's grid draws of `emoji_rows`: the emoji and headings
    /// of the rows in sight and a row or two around them; see `emoji_grid`.
    emoji_tiles: Rc<VecModel<EmojiTile>>,
    emoji_headings: Rc<VecModel<EmojiRow>>,
    /// The picker's sidebar, built with the grid it jumps through.
    emoji_sections: Rc<VecModel<EmojiSection>>,
    emoji_suggestions: Rc<VecModel<EmojiCell>>,
    forward_targets: Rc<VecModel<PlaceRow>>,
    report_options: Rc<VecModel<ReportOptionRow>>,
    report_checks: Rc<VecModel<ReportCheckRow>>,
    switcher_places: Rc<VecModel<PlaceRow>>,
    participants: Rc<VecModel<PersonRow>>,
    /// The GIF picker's tiles.
    gif_tiles: Rc<VecModel<GifTile>>,
    /// The sticker picker's tiles: its stickers and their collections'
    /// headings.
    sticker_tiles: Rc<VecModel<StickerGridTile>>,
    /// The collections down each picker's left, which its rail jumps to: the
    /// emoji picker's and the sticker picker's, the same rail's.
    sticker_sections: Rc<VecModel<RailSection>>,
    emoji_rail: Rc<VecModel<RailSection>>,
    /// Who watches this account's stream, and the one it watches, as rows of
    /// `participants`.
    share_viewers: Rc<VecModel<PersonRow>>,
    watch_viewers: Rc<VecModel<PersonRow>>,
    /// Per-stream viewers in `voice.watching` order, indexed by `PersonRow.watched-index`.
    watch_stream_viewers: Rc<VecModel<StreamViewersRow>>,
    /// Each participant's newest camera picture, in the same order.
    participant_frames: Rc<VecModel<slint::Image>>,
    /// Each participant's newest stream picture, in the same order.
    stream_frames: Rc<VecModel<slint::Image>>,
    /// The streams in tiles of their own, as indexes of their participants.
    stream_tiles: Rc<VecModel<i32>>,
    /// Actively watched remote streams, for the CallControls stop-watching menu.
    watched_streams: Rc<VecModel<WatchedStreamRow>>,
    /// Who is in the open DM's call, shown above its messages.
    call_people: Rc<VecModel<PersonRow>>,
    /// Active + ringing group call participants shown on the floating IncomingCall card.
    incoming_people: Rc<VecModel<PersonRow>>,
    /// The call's soundboard: headings and rows of sounds.
    soundboard_rows: Rc<VecModel<SoundRow>>,
    /// The sounds Settings offers as an entrance sound, likewise, and the
    /// servers to choose one for.
    entrance_rows: Rc<VecModel<SoundRow>>,
    entrance_servers: Rc<VecModel<SharedString>>,
    /// Discord friends: all of them, and those around.
    friends: Rc<VecModel<FriendRow>>,
    friends_online: Rc<VecModel<FriendRow>>,
    /// Those the Discord account blocked, for Settings.
    blocked: Rc<VecModel<BlockedRow>>,
    /// Browse Channels' rows, after its search.
    browse_rows: Rc<VecModel<BrowseRow>>,
    microphones: Rc<VecModel<SharedString>>,
    speakers: Rc<VecModel<SharedString>>,
    cameras: Rc<VecModel<SharedString>>,
    /// Each device's name as last listed, by id, for a chosen device that
    /// isn't connected; see [`device_rows`].
    device_names: HashMap<String, SharedString>,
    staged: Rc<VecModel<StagedFile>>,
    aside_staged: Rc<VecModel<StagedFile>>,
    settings_search_hits: Rc<VecModel<SettingsSearchHit>>,
    open_tabs: Rc<VecModel<TabRow>>,
}

impl Models {
    fn attach(&self, window: &YapfastWindow) {
        window.set_servers(ModelRc::from(self.servers.clone()));
        window.set_rooms(ModelRc::from(self.rooms.clone()));
        window.set_requests_incoming(ModelRc::from(self.requests_incoming.clone()));
        window.set_requests_sent(ModelRc::from(self.requests_sent.clone()));
        window.set_requests_spam(ModelRc::from(self.requests_spam.clone()));
        window.set_messages(ModelRc::from(self.messages.clone()));
        window.set_aside_messages(ModelRc::from(self.aside_messages.clone()));
        window.set_roster(ModelRc::from(self.roster.clone()));
        window.set_roster_activity(ModelRc::from(self.roster_activity.clone()));
        window.set_inbox_rows(ModelRc::from(self.inbox.clone()));
        window.set_inbox_bookmarks(ModelRc::from(self.inbox_bookmarks.clone()));
        window.set_forum_filter_tags(ModelRc::from(self.forum_filter_tags.clone()));
        window.set_search_filter_chips(ModelRc::from(self.search_filter_chips.clone()));
        window.set_voice_record_bars(ModelRc::from(self.voice_record_bars.clone()));
        window.set_mentions(ModelRc::from(self.mentions.clone()));
        window.set_new_dm_people(ModelRc::from(self.new_dm_people.clone()));
        window.set_pins(ModelRc::from(self.pins.clone()));
        window.set_thread_rows(ModelRc::from(self.thread_rows.clone()));
        window.set_post_rows(ModelRc::from(self.post_rows.clone()));
        window.set_post_chosen_tags(ModelRc::from(self.post_chosen_tags.clone()));
        window.set_post_tag_choices(ModelRc::from(self.post_tag_choices.clone()));
        window.set_reaction_pills(ModelRc::from(self.reaction_pills.clone()));
        window.set_reactor_rows(ModelRc::from(self.reactor_rows.clone()));
        window.set_poll_answers(ModelRc::from(self.poll_answers.clone()));
        window.set_search_results(ModelRc::from(self.search_results.clone()));
        window.set_search_pages(ModelRc::from(self.search_pages.clone()));
        window.set_search_filter_suggestions(ModelRc::from(self.search_filter_suggestions.clone()));
        window.set_saved_accounts(ModelRc::from(self.saved_accounts.clone()));
        window.set_peek_messages(ModelRc::from(self.peek_messages.clone()));
        window.set_history_entries(ModelRc::from(self.history_entries.clone()));
        window.set_add_people(ModelRc::from(self.add_people.clone()));
        window.set_role_members(ModelRc::from(self.role_members.clone()));
        window.set_bar_reactions(ModelRc::from(self.bar_reactions.clone()));
        window.set_menu_reactions(ModelRc::from(self.menu_reactions.clone()));
        window.set_emoji_rows(ModelRc::from(self.emoji_rows.clone()));
        window.set_emoji_tiles(ModelRc::from(self.emoji_tiles.clone()));
        window.set_emoji_headings(ModelRc::from(self.emoji_headings.clone()));
        window.set_emoji_sections(ModelRc::from(self.emoji_sections.clone()));
        window.set_emoji_suggestions(ModelRc::from(self.emoji_suggestions.clone()));
        window.set_forward_targets(ModelRc::from(self.forward_targets.clone()));
        window.set_report_options(ModelRc::from(self.report_options.clone()));
        window.set_report_checks(ModelRc::from(self.report_checks.clone()));
        window.set_switcher_places(ModelRc::from(self.switcher_places.clone()));
        window.set_participants(ModelRc::from(self.participants.clone()));
        window.set_gif_tiles(ModelRc::from(self.gif_tiles.clone()));
        window.set_sticker_tiles(ModelRc::from(self.sticker_tiles.clone()));
        window.set_sticker_sections(ModelRc::from(self.sticker_sections.clone()));
        window.set_emoji_rail_sections(ModelRc::from(self.emoji_rail.clone()));
        window.set_share_viewers(ModelRc::from(self.share_viewers.clone()));
        window.set_watch_viewers(ModelRc::from(self.watch_viewers.clone()));
        window.set_watch_stream_viewers(ModelRc::from(self.watch_stream_viewers.clone()));
        window.set_participant_frames(ModelRc::from(self.participant_frames.clone()));
        window.set_stream_frames(ModelRc::from(self.stream_frames.clone()));
        window.set_stream_tiles(ModelRc::from(self.stream_tiles.clone()));
        window.set_watched_streams(ModelRc::from(self.watched_streams.clone()));
        window.set_call_people(ModelRc::from(self.call_people.clone()));
        window.set_incoming_people(ModelRc::from(self.incoming_people.clone()));
        window.set_soundboard_rows(ModelRc::from(self.soundboard_rows.clone()));
        window.set_entrance_rows(ModelRc::from(self.entrance_rows.clone()));
        window.set_entrance_servers(ModelRc::from(self.entrance_servers.clone()));
        window.set_friends(ModelRc::from(self.friends.clone()));
        window.set_friends_online(ModelRc::from(self.friends_online.clone()));
        window.set_blocked_people(ModelRc::from(self.blocked.clone()));
        window.set_browse_rows(ModelRc::from(self.browse_rows.clone()));
        window.set_microphones(ModelRc::from(self.microphones.clone()));
        window.set_speakers(ModelRc::from(self.speakers.clone()));
        window.set_cameras(ModelRc::from(self.cameras.clone()));
        window.set_staged(ModelRc::from(self.staged.clone()));
        window.set_aside_staged(ModelRc::from(self.aside_staged.clone()));
        window.set_settings_search_hits(ModelRc::from(self.settings_search_hits.clone()));
        window.set_open_tabs(ModelRc::from(self.open_tabs.clone()));
    }
}

/// An embedded SVG icon parsed lazily on first use, so unopened context menus
/// and rare channel states never parse SVGs or hold `resvg` trees at startup.
struct LazyIcon {
    svg: &'static [u8],
    loaded: std::cell::OnceCell<slint::Image>,
}

impl LazyIcon {
    const fn new(svg: &'static [u8]) -> Self {
        Self {
            svg,
            loaded: std::cell::OnceCell::new(),
        }
    }

    pub(super) fn image(&self) -> &slint::Image {
        self.loaded
            .get_or_init(|| slint::Image::load_from_svg_data(self.svg).unwrap_or_default())
    }
}

impl std::ops::Deref for LazyIcon {
    type Target = slint::Image;

    fn deref(&self) -> &Self::Target {
        self.image()
    }
}

impl PartialEq<LazyIcon> for slint::Image {
    fn eq(&self, other: &LazyIcon) -> bool {
        self == other.image()
    }
}

/// A kind of Discord channel's icon, alone and with a lock or a warning
/// sign at its top right, as Discord's client marks a channel @everyone is
/// kept out of and an age-restricted one.
struct ChannelIcon {
    plain: LazyIcon,
    private: LazyIcon,
    age_restricted: LazyIcon,
}

impl ChannelIcon {
    const fn new(
        plain: &'static [u8],
        private: &'static [u8],
        age_restricted: &'static [u8],
    ) -> Self {
        Self {
            plain: LazyIcon::new(plain),
            private: LazyIcon::new(private),
            age_restricted: LazyIcon::new(age_restricted),
        }
    }
}

struct Icons {
    dm: LazyIcon,
    chat: LazyIcon,
    text: ChannelIcon,
    /// A boxed ID, for Copy ID.
    id: LazyIcon,
    thread: LazyIcon,
    forum: ChannelIcon,
    voice: ChannelIcon,
    announcement: ChannelIcon,
    media: ChannelIcon,
    /// A stage channel's, which Discord doesn't mark age-restricted.
    stage: ChannelIcon,
    rules: LazyIcon,
    lock: LazyIcon,
    read: LazyIcon,
    call: LazyIcon,
    profile: LazyIcon,
    copy: LazyIcon,
    befriend: LazyIcon,
    cancel: LazyIcon,
    pin: LazyIcon,
    unpin: LazyIcon,
    note: LazyIcon,
    nickname: LazyIcon,
    unfriend: LazyIcon,
    ignore: LazyIcon,
    show: LazyIcon,
    block: LazyIcon,
    mute: LazyIcon,
    unmute: LazyIcon,
    // A server member's menu.
    mention: LazyIcon,
    rename: LazyIcon,
    roles: LazyIcon,
    timeout: LazyIcon,
    kick: LazyIcon,
    ban: LazyIcon,
    /// A Discord server's Audit Log, Members and Invites.
    history: LazyIcon,
    members: LazyIcon,
    invites: LazyIcon,
    /// A Discord server's Emoji; its Stickers have `note`.
    emoji: LazyIcon,
    /// Transfer Ownership in a member's menu.
    crown: LazyIcon,
    // A Discord server's and channel's menus.
    create: LazyIcon,
    create_category: LazyIcon,
    settings: LazyIcon,
    edit: LazyIcon,
    duplicate: LazyIcon,
    delete: LazyIcon,
    leave: LazyIcon,
    // Someone's menu in a voice channel.
    mic_off: LazyIcon,
    soundboard: LazyIcon,
    deafen: LazyIcon,
    move_to: LazyIcon,
    disconnect: LazyIcon,
    translate: LazyIcon,
    export: LazyIcon,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum NavKind {
    Channel,
    Workspace,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum NavPhase {
    Idle,
    Exiting { kind: NavKind, target: String },
    Entering { kind: NavKind, target: String },
}

struct NavTransition {
    phase: NavPhase,
    kind: NavKind,
    target: Option<String>,
    epoch: u64,
    timer: slint::Timer,
}

impl Default for NavTransition {
    fn default() -> Self {
        Self {
            phase: NavPhase::Idle,
            kind: NavKind::Channel,
            target: None,
            epoch: 0,
            timer: slint::Timer::default(),
        }
    }
}

impl NavTransition {
    pub(super) fn is_exiting(&self) -> bool {
        matches!(self.phase, NavPhase::Exiting { .. })
    }

    pub(super) fn is_workspace_exiting(&self) -> bool {
        matches!(
            self.phase,
            NavPhase::Exiting {
                kind: NavKind::Workspace,
                ..
            }
        )
    }
}

/// Pending or active hover preview target for a live Go Live stream.
#[derive(Clone)]
struct StreamPreviewTarget {
    room: String,
    user: String,
    name: String,
    initial: String,
    tint: slint::Color,
    avatar: slint::Image,
    local: bool,
    x: f32,
    y: f32,
}

#[cfg(all(test, feature = "discord"))]
type TestTranslation = (String, tokio::sync::oneshot::Sender<String>);

/// Maximum number of per-room scroll positions retained in memory.
const MAX_SAVED_SCROLLS: usize = 128;

#[derive(Clone, Debug, PartialEq)]
struct SavedScroll {
    item: SharedString,
    /// Offset of the top visible row's start relative to the viewport top (<= 0).
    offset: f32,
    /// Bottom visible row item when leaving, used for initial bottom-aligned seek.
    bottom: Option<SharedString>,
}

struct Adapter {
    // Cancel the UI event receiver before releasing the actor and runtime.
    events: Option<slint::JoinHandle<()>>,
    backend: Option<Backend>,
    runtime: Arc<BackgroundRuntime>,
    root: PathBuf,
    layout: Layout,
    pub activity_manager: yapfast_core::activity::ActivityManager,
    #[cfg(all(windows, not(test)))]
    media_listener: Option<yapfast_core::activity::windows_smtc::winrt::WindowsSmtcListener>,
    media_task: Option<slint::JoinHandle<()>>,
    invite_camera: bool,
    #[cfg(all(windows, not(test)))]
    invite_devices: Option<slint::JoinHandle<()>>,
    media_controller: Option<yapfast_core::activity::windows_smtc::SmtcController>,
    media_cover_source: Option<std::sync::Weak<yapfast_core::chat::Picture>>,
    pending_media_seek: Option<yapfast_core::activity::windows_smtc::PendingMediaSeek>,
    media_seek_id: u64,
    media_seek_due: slint::Timer,
    media_seek_coalesce: slint::Timer,
    media_seek_deferred: bool,
    #[cfg(feature = "discord")]
    published_music: Option<yapfast_core::yapfast_discord::own_activity::MusicPlayback>,
    #[cfg(feature = "discord")]
    published_custom_activity: Option<yapfast_core::yapfast_discord::own_activity::CustomPresence>,
    /// The rows of the emoji picker's grid that may hold pictures it drew, first
    /// and last: see `fill_shown_glyphs`.
    emoji_rows_filled: (usize, usize),
    /// Which of the picker's rows it shows, and which emoji each of its
    /// buttons is showing.
    emoji_grid: emoji_grid::EmojiGrid,
    app: Application,
    models: Models,
    icons: Icons,
    weak: std::rc::Weak<RefCell<Self>>,
    window: slint::Weak<YapfastWindow>,
    away: away::Away,
    call_timer: call_timer::CallTimer,
    voice_notice: Option<u64>,
    voice_notice_timer: slint::Timer,
    /// Ticks ActivityClock while a profile on screen times an activity.
    activity_clock: slint::Timer,
    navigation: Navigation,
    /// Whether the forward dialog was open at the last refresh.
    forwarding: bool,
    /// What the message menu's Apps rows were built for: the room and its
    /// command index, by address, and the app icons they still lack. A
    /// menu opening builds them again; see `show_app_menu_commands`.
    app_menu: Option<(String, usize, Vec<String>)>,
    selection_version: u64,
    /// The conversation just shown was still loading, when its composer is
    /// disabled and takes no focus; it takes it once the messages come.
    focus_when_ready: bool,
    first_chat_logged: bool,
    reset_version: u64,
    /// The timeline shown, which tells the messages that changed since.
    messages: Arc<Vec<Arc<ChatMessage>>>,
    /// The rows built for those messages, as the list shows them.
    rows: Vec<MessageRow>,
    /// The same for the thread beside the open channel.
    aside_messages: Arc<Vec<Arc<ChatMessage>>>,
    aside_rows: Vec<MessageRow>,
    /// The width the thread beside the channel last fitted its rows to.
    aside_fit: i32,
    /// The thread's rows are built again at its next showing, as the
    /// timeline's were.
    aside_restyle: bool,
    translations_version: u64,
    aside_translations_version: u64,
    /// What the sidebar showed last, so it's built again only once that changes.
    surface: Option<tiles::Surface>,
    sidebar: Option<SidebarShown>,
    /// What the member roster showed last, so 500+ member rows are skipped on unrelated refreshes.
    members_shown: Option<refresh::MembersShown>,
    /// Signature of `saved_accounts` last written into `models.saved_accounts`.
    #[cfg(feature = "discord")]
    saved_accounts_sig: u64,
    /// `AppState::picture_changes` last synced to `AVATAR_SOURCES` and `PictureStore.revision`.
    avatar_sources_version: u64,
    /// `AppState::picture_changes` last synced to `AVATAR_SOURCES` while hidden for the overlay.
    overlay_avatar_sources_version: u64,
    /// The account's own profile its card showed last, so the card is built
    /// again only once that or one of its pictures changes.
    account_profile_shown: Option<AccountCardShown>,
    /// What the quick switcher listed last, while it's open.
    switcher: Option<SwitcherShown>,
    nav_transition: NavTransition,
    /// The room ids of the rows a Discord server's channel list drags and
    /// drops, by their places; see RoomRow.
    places: Vec<String>,
    /// The channel or category being dragged there, by room id.
    arranging: Option<String>,
    /// The voice channel of the call the rail last showed, so a voice event
    /// builds the rail again only when the call moves.
    rail_call: Option<String>,
    /// A hash of what the friends picker's rows were built from, so they're
    /// built again only once that changes.
    picker_shown: Option<u64>,
    /// The bot picker rows last shown; unchanged syncs keep their widgets.
    bot_select_shown: Option<u64>,
    /// The same for the list of threads, and the minute it was built in,
    /// as its rows say how long ago each was active.
    threads_shown: Option<u64>,
    /// The same for the open forum's posts.
    forum_shown: Option<u64>,
    /// The topic the header shows, so it's styled again only once it changes.
    topic_shown: Option<Arc<yapfast_core::chat::Topic>>,
    /// The forum's guidelines as the form for a post last showed them, and
    /// the tags it offered and had.
    guidelines_shown: Option<Arc<yapfast_core::chat::Topic>>,
    post_tags_shown: Option<(Vec<yapfast_core::chat::ForumTag>, Vec<String>)>,
    /// Debounces Alt-hover channel Peek so sweeping across the sidebar never spams HTTP.
    peek_due: slint::Timer,
    peek_pending: Option<(String, f32, f32)>,
    /// Tracks borderless full-screen state and preserves pre-fullscreen maximized/placement.
    fullscreen: fullscreen::FullscreenState,
    /// Hover stream preview timers and bridge state (open delay, close grace, 10s live refresh).
    stream_preview_open_due: slint::Timer,
    stream_preview_close_due: slint::Timer,
    stream_preview_refresh_due: slint::Timer,
    stream_preview_pending: Option<StreamPreviewTarget>,
    stream_preview_active: Option<StreamPreviewTarget>,
    stream_preview_row_hovered: bool,
    stream_preview_card_hovered: bool,
    stream_preview_version: u64,
    /// Shows pictures that arrived, together with those that follow them closely.
    pictures_due: slint::Timer,
    /// A custom emoji's picture arrived for the emoji picker, shown with
    /// those that come a few frames after it.
    emoji_due: slint::Timer,
    /// A layout change waiting to be written; see [`Adapter::write_layout_soon`].
    layout_due: slint::Timer,
    #[cfg(windows)]
    media_heap_due: slint::Timer,
    #[cfg(windows)]
    voice_heap_release: Option<yapfast_core::runtime::BackgroundTask<()>>,
    layout_dirty: bool,
    idle_trim_due: slint::Timer,
    visibility: visibility::Tracker,
    search_bindings: Vec<yapfast_core::chat::SearchUserBinding>,
    search_shown_gen: u64,
    search_shown_page_rev: i32,
    search_row_sigs: Vec<(String, u64)>,
    pins_row_sigs: Vec<(String, u64)>,
    search_viewport_sent: Option<(u64, i32, usize, usize)>,
    search_found_members_sig: u64,
    /// Writes the layout once the window holds still after moving or resizing.
    placement_due: slint::Timer,
    /// When a paused video last stopped delivering pictures, after which ticks stop.
    video_quiet_since: Cell<Option<std::time::Instant>>,
    /// Keeps Windows' multimedia timer at 1 ms while a call, stream, camera, or
    /// video player is active so 60+ FPS frame pacing is not quantized to ~32 FPS.
    high_res_timer: Option<yapfast_core::timer::HighResTimerGuard>,
    /// Forces the next `stream_tick` after leaving low-memory visibility mode
    /// to re-read the latest frame from every active stream's `Frames` buffer.
    stream_refresh_needed: Cell<bool>,
    stream_wake: Option<Arc<dyn Fn() + Send + Sync>>,
    /// The size, in pixels, of the cell the video playing shows in when it
    /// isn't full screen.
    video_cell: Cell<(u32, u32)>,
    /// Server icons and avatars already handed to Slint, by address.
    pictures: HashMap<String, slint::Image>,
    /// The emoji the open card shows, so the card is built again as what
    /// Discord says of its server arrives.
    emoji_card: Option<emoji_text::Target>,
    /// Pictures a picker's tiles draw, shown together once they settle.
    picker_due: slint::Timer,
    /// The sticker whose card is open, by its message's item and its
    /// attachment's index.
    sticker_card: Option<(String, usize)>,
    /// The animated emoji on screen: the frames they need and the clock they
    /// draw from, which stops while the window is unfocused, idle or minimised.
    animations: emoji_animation::Animations,
    /// `AppState::picture_changes` when the message rows were last built.
    pictures_seen: u64,
    /// The last jump to a message the timeline made; see `AppState::jump`.
    jumped: Option<(String, u64)>,
    /// Room id and chronological order key of the viewport midpoint captured
    /// immediately before `Action::Jump` / `Action::JumpInRoom`.
    /// `AppState::unread_jump` when the timeline last brought the first
    /// unread message to its top.
    unread_jumped: u64,
    /// Room whose timeline is currently mounted in the window, plus bounded
    /// per-room scroll anchors preserved across DM/group/server switches.
    scroll_room: Option<String>,
    saved_scrolls: HashMap<String, SavedScroll>,
    saved_scroll_order: std::collections::VecDeque<String>,
    pending_scroll_restore: Option<String>,
    /// The newest messages are on their way in place of a window of older
    /// ones, and show at the end the moment they come. Following the
    /// window's end until then would load earlier pages as they go in.
    latest_due: bool,
    /// Spoilers clicked, and what was picked or shown on polls; see
    /// `message_row`.
    revealed: HashSet<String>,
    /// The minute the timeline was last checked for a poll's time left, and
    /// for a new day, which moves its messages' times to yesterday.
    clock_minute: u64,
    /// The preferences that shape message rows changed, so they're built again.
    restyle: bool,
    /// Appearance's theme editor, while it's open.
    theme_editor: Option<theme::Editor>,
    /// Where the `@` of the word being mentioned is in the composer text.
    mention_at: Option<usize>,
    /// What the composer's mentions were last coloured for.
    mentions_marked: [Option<refresh::MentionsMarked>; i_slint_core::yapfast_marks::SLOTS],
    /// Suggestions for the `@` here were closed with Escape; they stay closed until
    /// the cursor leaves the word.
    mention_dismissed: Option<usize>,
    /// The `:name` being typed in the composer: where its `:` is, and the name.
    emoji_word: Option<(usize, String)>,
    /// Like `mention_dismissed`, for the `:` here.
    emoji_dismissed: Option<usize>,
    /// The suggestions are for the composer of the thread beside the channel,
    /// typed in last, rather than the channel's.
    suggesting_aside: bool,
    /// The room whose composer last reported its cursor, and the cursor's byte
    /// offset, where the picker's emoji go.
    caret: Option<(String, usize)>,
    notifier: crate::notify::Notifier,
    /// The viewer's image, converted for Slint while it shows.
    viewer_image: Option<(Arc<Picture>, slint::Image)>,
    /// The size the viewer opened an image at, by item and attachment, kept
    /// so the full image replaces the preview without the image moving.
    viewer_size: Option<(String, usize, u32, u32)>,
    /// One open or save dialog at a time; tracks active dialog state so overlapping
    /// triggers do not silently abort an open Save dialog.
    dialog: Option<slint::JoinHandle<()>>,
    dialog_open: Rc<Cell<bool>>,
    /// Reads the microphone while the input menu shows its level.
    meter: Option<InputMeter>,
    /// Films with the chosen camera while voice settings try it.
    camera_test: Option<(yapfast_core::camera::Camera, yapfast_core::picture::Feed)>,
    camera_test_gen: u64,
    camera_test_opening: Option<u64>,
    camera_test_wanted: bool,
    video_placement_epoch: Cell<u64>,
    high_res_timer_reason: &'static str,
    /// Account-scoped bookmarks loaded for `account_bookmarks_key` (never leaking across accounts).
    account_bookmarks: Vec<SavedBookmark>,
    account_bookmarks_key: Option<String>,
    /// Periodic 1 Hz sampler active ONLY while Advanced Resource Monitor is open and visible.
    resource_monitor_timer: slint::Timer,
    monitor: monitor::Monitor,
    /// Target stream user ID waiting in the 4/4 stream replacement dialog.
    pending_stream_limit_target: Option<voice::StreamRequest>,
    /// Lightweight session-only state for the experimental Tabs plugin.
    tabs: tabs::TabManager,
    /// Room ID waiting for one-time external Google Translate auto-translate consent.
    translation_session: Option<(String, u64)>,
    #[cfg(all(test, feature = "discord"))]
    test_translator: Option<std::sync::mpsc::Sender<TestTranslation>>,
    pending_auto_translate_room: Option<String>,
    bookmarks_unreadable: bool,
    /// Films for a preview call with the camera on.
    preview_camera: Option<yapfast_core::camera::Camera>,
    /// Whose camera picture each place in the call's grid holds.
    frame_ids: Vec<String>,
    /// The soundboard's sounds as its rows show them, and the pictures'
    /// revision then, so the rows are made again only when either changes.
    soundboard_shown: Option<(Arc<[voice::SoundGroup]>, u64)>,
    /// The same for the entrance sounds Settings offers; the servers it
    /// offers them for, "All servers" first as none; and the soundboard
    /// volume shown, so the slider moves only when Discord's does.
    entrance_shown: Option<(Arc<[voice::SoundGroup]>, u64)>,
    entrance_servers: Vec<Option<String>>,
    soundboard_volume_shown: Option<f32>,
    /// Where the call's tiles are, as the grid last said.
    tiles: Option<Tiles>,
    /// The call's tile shown large, and whose stream was watched when the
    /// call last showed, so a stream starts large.
    call_focus: Option<tiles::Focus>,
    watched: Option<String>,
    watched_streams: Vec<String>,
    /// Watched stream user IDs that have produced at least one clean frame while
    /// connected (cleared on stop/reconnect), so multi-second occlusion restore
    /// avoids flashing the loading spinner while frames republish.
    live_watched_streams: RefCell<HashSet<String>>,
    /// Runs the microphone through Discord's processing while voice settings
    /// show the voice gate's sensitivity.
    #[cfg(feature = "discord")]
    gate_meter: Option<yapfast_core::discord_audio::GateMeter>,
    /// Local microphone-to-speaker loopback while Voice Settings' Mic Test runs.
    #[cfg(feature = "discord")]
    mic_test: Option<yapfast_core::discord_audio::MicTest>,
    /// Prior deafen state saved when Mic Test temporarily deafens an active call.
    #[cfg(feature = "discord")]
    mic_test_saved_deafen: Option<bool>,
    /// Watches the keybinds while any is set, with or without the window.
    keybinds: Option<crate::keybinds::Watcher>,
    /// Shared target updated on tray recreate so long-lived keybind hooks
    /// never dispatch to a dropped window.
    keybind_window: Arc<std::sync::Mutex<slint::Weak<YapfastWindow>>>,
    /// Previews of the pictures waiting in the composer, by file; `None` while
    /// one is read, or when it can't be.
    thumbnails: HashMap<PathBuf, Option<pictures::Thumbnail>>,
    /// Where pasted pictures are saved until they're sent; removed as Yapfast closes.
    pasted: Option<tempfile::TempDir>,
    /// Number of clipboard paste jobs currently staging files into `pasted`.
    paste_in_flight: usize,
    /// Files are dragged over the window.
    drag_over: bool,
    /// Latest consumed Instant Replay clip notice id from `voice::State`.
    clip_notice_id: u64,
    /// Latest Instant Replay clip notice id already routed to the stream popout.
    popout_clip_notice_id: u64,
    /// Single nearest-deadline timer that marks inactive tabs dormant after idle timeout.
    tab_idle_timer: slint::Timer,
    tab_idle_deadline: Option<std::time::Instant>,
    /// Bumped whenever `models.participants` changes membership, name, or avatar picture.
    participants_model_epoch: u64,
    #[cfg(test)]
    pub(super) clip_dir_override: Option<PathBuf>,
    #[cfg(test)]
    pub(super) revealed_clip_paths: Vec<PathBuf>,
    #[cfg(test)]
    pub(super) capture_commands: Option<Vec<Command>>,
    /// Transient local notice (e.g. saved clip or auto-compression summary).
    local_notice: Option<String>,
    local_notice_action: Option<(String, PathBuf)>,
    local_notice_timer: slint::Timer,
    /// Temporary folder holding locally compressed attachments until exit.
    compressed_dir: Option<tempfile::TempDir>,
    /// Oversized media waiting for user confirmation in `Ask` compression mode.
    pending_compression: Option<PendingCompression>,
    /// Active background compression job cancellation & progress handle.
    compression_control: Option<Arc<yapfast_core::compress::CompressControl>>,
    /// `(aside, room_id)` for the currently running background compression job.
    compression_target: Option<(bool, String)>,
    compression_run: u64,
    compression_timer: slint::Timer,
    /// Ringing for a DM call that rings this account.
    #[cfg(feature = "discord")]
    ringer: Option<yapfast_core::ring::Ringer>,
    /// Yapfast's icon in the system tray, where the window can close to.
    tray: Option<crate::tray::Tray>,
    /// Linking a Discord account by QR code; dropping it stops the linking.
    #[cfg(feature = "discord")]
    linking: Option<yapfast_core::runtime::BackgroundTask<()>>,
    /// Counts linking runs, so a replaced run's last words are ignored.
    #[cfg(feature = "discord")]
    link_run: u64,
    /// The code shown for linking, by the address it carries.
    #[cfg(feature = "discord")]
    link_code: Option<(String, slint::Image)>,
    /// What the GIF picker's grid shows.
    gifs: gifs::Shown,
    /// What the sticker picker's grid shows.
    stickers: stickers::Shown,
    /// A Discord link handed to this start before Discord is online.
    pending_link: Option<String>,
    /// Normalized proxy URL active for this process (never logged with credentials).
    active_proxy: String,
    updater: updater::UpdaterState,
    /// Per-slot custom sound PCM store (empty unless `layout.custom_sound_set` is on).
    custom_sounds: custom_sounds::CustomSoundStore,
    theme_sounds: custom_sounds::CustomSoundStore,
    editor_media: appearance::ThemeMedia,
    editor_media_epoch: u64,
    sound_preview: Option<yapfast_core::sounds::SoundPreview>,
    /// Active 30s marketplace preview trial with saved baseline for guaranteed rollback.
    theme_trial: Option<appearance::ThemeTrial>,
    marketplace_query: String,
    /// Populated lazily only when Appearance opens so startup cost stays near zero.
    appearance_synced: bool,
    fonts_loaded: bool,
    available_fonts: Vec<String>,
    /// Structural signature for `models.participants` so VAD speaking ticks update
    /// only changed speaking/status fields without rebuilding every row.
    participants_structural_sig: u64,
    /// Cached video/stream stage signature so speaking ticks do not wake stream ticks.
    stage_video_sig: u64,
    /// Cached signatures for stage stream lists and viewer strips so speaking ticks skip rebuilds.
    stage_models_sig: u64,
    share_viewers_sig: u64,
    focused_watch_viewers_sig: u64,
    per_stream_viewers_sig: u64,
    /// Cached device-list signatures for microphones, speakers, and cameras.
    voice_devices_sig: [u64; 3],
    /// Tracks `Arc<Picture>` pointers rendered in `models.participants` so same-size avatar swaps refresh.
    voice_avatar_ptrs: HashMap<String, usize>,
    converters: RefCell<callbacks::Converters>,
    camera_reclaim: slint::Timer,
    camera_feeds: Vec<Option<yapfast_core::picture::Feed>>,
    popout: popout::PopoutManager,
    overlay: overlay::OverlayManager,
    overlay_positioning: bool,
    overlay_game_pids: Vec<u32>,
    overlay_track_timer: slint::Timer,
    #[cfg(feature = "discord")]
    overlay_games_task: Option<slint::JoinHandle<()>>,
    #[cfg(feature = "discord")]
    overlay_monitor_wanted: Option<tokio::sync::watch::Sender<bool>>,
    /// Pending attachment saves `(original_name, chosen_name, item, index)` so
    /// `Event::Saved` errors surface locally on the matching `FileCard`.
    pending_saves: std::collections::VecDeque<(String, String, String, i32)>,
    #[cfg(feature = "discord")]
    voice_recorder: Option<ActiveVoiceRecording>,
    #[cfg(feature = "discord")]
    voice_recording_seq: u64,
    voice_record_timer: slint::Timer,
    obs_running: bool,
    ptt_edge_task: Option<slint::JoinHandle<()>>,
    obs_task: Option<slint::JoinHandle<()>>,
    invite_cards_sig: u64,
}

impl Adapter {
    /// Keeps Windows' 1 ms timer resolution active whenever live calls,
    /// active video playback, or a visible settings camera preview are running.
    fn sync_high_res_timer(&mut self) {
        let reason = if self.app.state.voice.active() {
            "voice_call"
        } else if self.app.state.video.as_ref().is_some_and(|v| v.playing) {
            "video_player"
        } else if self.camera_test.is_some() && !SURFACE_PAUSED.get() {
            "camera_preview"
        } else {
            ""
        };
        let needed = !reason.is_empty();
        self.high_res_timer_reason = reason;
        match (needed, self.high_res_timer.is_some()) {
            (true, false) => {
                self.high_res_timer = Some(yapfast_core::timer::HighResTimerGuard::acquire());
            }
            (false, true) => {
                self.high_res_timer = None;
            }
            _ => {}
        }
    }

    /// Releases camera preview off the UI thread so DirectShow/capture `join()` never
    /// stalls interaction, cancels any in-flight async open, and updates timer resolution.
    pub(super) fn stop_camera_test(
        &mut self,
        window: Option<&YapfastWindow>,
        keep_wanted_for_resume: bool,
    ) {
        self.camera_test_gen = self.camera_test_gen.wrapping_add(1);
        self.camera_test_opening = None;
        if !keep_wanted_for_resume {
            self.camera_test_wanted = false;
        }
        if let Some((camera, feed)) = self.camera_test.take() {
            feed.set_frame_wake(None);
            feed.show_at(None);
            feed.release();
            drop(self.runtime.spawn_blocking(move || drop(camera)));
        }
        if let Some(window) = window {
            window.set_camera_preview(slint::Image::default());
        } else if let Some(window) = self.window.upgrade() {
            window.set_camera_preview(slint::Image::default());
        }
        self.sync_high_res_timer();
    }

    fn suspend_camera(&self, feed: &yapfast_core::picture::Feed) {
        feed.set_frame_wake(None);
        feed.show_large(false);
        if !feed.suspend() || self.camera_reclaim.running() {
            return;
        }
        // One shared, non-extending grace period: never accumulate timers as
        // tiles move in and out of view during a scroll.
        let weak = self.weak.clone();
        self.camera_reclaim.start(
            slint::TimerMode::SingleShot,
            Duration::from_secs(2),
            move || {
                if let Some(adapter) = weak.upgrade() {
                    for person in &adapter.borrow().app.state.voice.participants {
                        if let Some(feed) = &person.video
                            && feed.shown_at().is_none()
                        {
                            feed.release();
                        }
                    }
                }
            },
        );
    }

    /// Clears requested visibility, wake callbacks, and presentation buffers for
    /// incoming cameras and watched streams that have no visible consumer (preserving
    /// any stream/camera still shown in an independent Popout window).
    pub(super) fn release_invisible_video_demand(&self) {
        let popout_target = self.popout.active_target();
        let voice = &self.app.state.voice;
        for person in &voice.participants {
            if let Some(feed) = &person.video {
                self.suspend_camera(feed);
                if !self.visibility.is_low_memory() {
                    feed.release();
                }
            }
        }
        for watching in &voice.watching {
            if let Some(frames) = watching.frames.as_ref()
                && popout_target != Some(watching.user.as_str())
            {
                frames.set_watch_visible(false);
            }
        }
        if let Some(sharing) = voice.sharing.as_ref()
            && popout_target != Some("__local__")
        {
            sharing.frames.set_preview_visible(false);
        }
        self.video_placement_epoch
            .set(self.video_placement_epoch.get().wrapping_add(1));
        self.stream_refresh_needed.set(true);
    }

    /// What the channel's composer holds, or the thread's beside it with `aside`.
    fn composer_text(&self, aside: bool) -> String {
        let state = &self.app.state;
        if aside {
            state.aside_draft()
        } else {
            state.draft()
        }
        .to_owned()
    }

    /// Puts `text` in the channel's composer, or the thread's beside it.
    fn set_composer_text(&mut self, window: &YapfastWindow, aside: bool, text: String) {
        let action = if aside {
            Action::SetAsideDraft(text)
        } else {
            Action::SetDraft(text)
        };
        self.action(window, action);
    }

    #[cfg(test)]
    fn new(
        runtime: Arc<BackgroundRuntime>,
        root: PathBuf,
        window: &YapfastWindow,
    ) -> Result<Rc<RefCell<Self>>> {
        let layout = Layout::read(&root);
        Self::new_with_layout(runtime, root, window, layout)
    }

    fn new_with_layout(
        runtime: Arc<BackgroundRuntime>,
        root: PathBuf,
        window: &YapfastWindow,
        mut layout: Layout,
    ) -> Result<Rc<RefCell<Self>>> {
        #[cfg(test)]
        yapfast_core::silence_audio();
        let icons = Icons {
            dm: LazyIcon::new(include_bytes!("../ui/icons/message-circle.svg")),
            chat: LazyIcon::new(include_bytes!("../ui/icons/message-square-text.svg")),
            text: ChannelIcon::new(
                include_bytes!("../ui/icons/hash.svg"),
                include_bytes!("../ui/icons/hash-lock.svg"),
                include_bytes!("../ui/icons/hash-warning.svg"),
            ),
            id: LazyIcon::new(include_bytes!("../ui/icons/id-filled.svg")),
            thread: LazyIcon::new(include_bytes!("../ui/icons/thread.svg")),
            forum: ChannelIcon::new(
                include_bytes!("../ui/icons/message-square-text.svg"),
                include_bytes!("../ui/icons/message-square-text-lock.svg"),
                include_bytes!("../ui/icons/message-square-text-warning.svg"),
            ),
            voice: ChannelIcon::new(
                include_bytes!("../ui/icons/volume-2.svg"),
                include_bytes!("../ui/icons/volume-2-lock.svg"),
                include_bytes!("../ui/icons/volume-2-warning.svg"),
            ),
            announcement: ChannelIcon::new(
                include_bytes!("../ui/icons/megaphone.svg"),
                include_bytes!("../ui/icons/megaphone-lock.svg"),
                include_bytes!("../ui/icons/megaphone-warning.svg"),
            ),
            media: ChannelIcon::new(
                include_bytes!("../ui/icons/image.svg"),
                include_bytes!("../ui/icons/image-lock.svg"),
                include_bytes!("../ui/icons/image-warning.svg"),
            ),
            stage: ChannelIcon::new(
                include_bytes!("../ui/icons/stage.svg"),
                include_bytes!("../ui/icons/stage-lock.svg"),
                include_bytes!("../ui/icons/stage.svg"),
            ),
            rules: LazyIcon::new(include_bytes!("../ui/icons/rules.svg")),
            lock: LazyIcon::new(include_bytes!("../ui/icons/lock.svg")),
            read: LazyIcon::new(include_bytes!("../ui/icons/check.svg")),
            call: LazyIcon::new(include_bytes!("../ui/icons/phone.svg")),
            profile: LazyIcon::new(include_bytes!("../ui/icons/user.svg")),
            copy: LazyIcon::new(include_bytes!("../ui/icons/copy.svg")),
            befriend: LazyIcon::new(include_bytes!("../ui/icons/user-plus.svg")),
            cancel: LazyIcon::new(include_bytes!("../ui/icons/x.svg")),
            pin: LazyIcon::new(include_bytes!("../ui/icons/pin.svg")),
            unpin: LazyIcon::new(include_bytes!("../ui/icons/pin-off.svg")),
            note: LazyIcon::new(include_bytes!("../ui/icons/sticky-note.svg")),
            nickname: LazyIcon::new(include_bytes!("../ui/icons/user-pen.svg")),
            unfriend: LazyIcon::new(include_bytes!("../ui/icons/user-minus.svg")),
            ignore: LazyIcon::new(include_bytes!("../ui/icons/eye-off.svg")),
            show: LazyIcon::new(include_bytes!("../ui/icons/eye.svg")),
            block: LazyIcon::new(include_bytes!("../ui/icons/ban.svg")),
            mute: LazyIcon::new(include_bytes!("../ui/icons/bell-off.svg")),
            unmute: LazyIcon::new(include_bytes!("../ui/icons/bell.svg")),
            mention: LazyIcon::new(include_bytes!("../ui/icons/at-sign.svg")),
            rename: LazyIcon::new(include_bytes!("../ui/icons/pencil.svg")),
            roles: LazyIcon::new(include_bytes!("../ui/icons/shield.svg")),
            timeout: LazyIcon::new(include_bytes!("../ui/icons/clock.svg")),
            kick: LazyIcon::new(include_bytes!("../ui/icons/user-x.svg")),
            ban: LazyIcon::new(include_bytes!("../ui/icons/gavel.svg")),
            history: LazyIcon::new(include_bytes!("../ui/icons/history.svg")),
            members: LazyIcon::new(include_bytes!("../ui/icons/users.svg")),
            invites: LazyIcon::new(include_bytes!("../ui/icons/link.svg")),
            emoji: LazyIcon::new(include_bytes!("../ui/icons/smile.svg")),
            crown: LazyIcon::new(include_bytes!("../ui/icons/crown.svg")),
            create: LazyIcon::new(include_bytes!("../ui/icons/circle-plus.svg")),
            create_category: LazyIcon::new(include_bytes!("../ui/icons/folder-plus.svg")),
            settings: LazyIcon::new(include_bytes!("../ui/icons/settings.svg")),
            edit: LazyIcon::new(include_bytes!("../ui/icons/pencil.svg")),
            duplicate: LazyIcon::new(include_bytes!("../ui/icons/copy-plus.svg")),
            delete: LazyIcon::new(include_bytes!("../ui/icons/trash-2.svg")),
            leave: LazyIcon::new(include_bytes!("../ui/icons/log-out.svg")),
            mic_off: LazyIcon::new(include_bytes!("../ui/icons/mic-off.svg")),
            soundboard: LazyIcon::new(include_bytes!("../ui/icons/soundboard.svg")),
            deafen: LazyIcon::new(include_bytes!("../ui/icons/headphone-off.svg")),
            move_to: LazyIcon::new(include_bytes!("../ui/icons/forward.svg")),
            disconnect: LazyIcon::new(include_bytes!("../ui/icons/phone-off.svg")),
            translate: LazyIcon::new(include_bytes!("../ui/icons/languages.svg")),
            export: LazyIcon::new(include_bytes!("../ui/icons/download.svg")),
        };
        let models = Models::default();
        models.attach(window);
        Self::restore_theme_font(&mut layout, &root);
        if let Some(font_file) = layout.ui_font_file.as_deref()
            && let Some(family) = font::load_saved_custom_font(&root, font_file)
            && layout.ui_font.is_none()
        {
            layout.ui_font = Some(family);
        }
        let custom_sounds = if layout.custom_sound_set {
            custom_sounds::CustomSoundStore::load_all(&root)
        } else {
            custom_sounds::CustomSoundStore::default()
        };
        let theme_sounds = Self::active_theme_sound_store(&layout, &root);
        theme_sounds.sync_ringtones(&custom_sounds);
        let discord_sound_dir = root.join("discord-sounds");
        sounds::set_discord_sound_dir(discord_sound_dir.clone());
        #[cfg(feature = "discord")]
        {
            yapfast_core::ring::set_discord_sound_set(layout.sound_set == SoundSet::Discord);
            if layout.sound_set == SoundSet::Discord {
                sounds::ensure_discord_sounds_cached(&runtime.handle(), discord_sound_dir);
            }
        }
        {
            #[cfg(test)]
            let _vol = VOLUME_TEST_LOCK
                .read()
                .unwrap_or_else(|error| error.into_inner());
            layout.apply(window);
            layout.apply_icons_startup(&root, window);
        }
        window.set_custom_sounds(custom_sounds.rows(&root));
        let mut app = Application::default();
        app.remember_reaction_uses(layout.reactions.clone());
        app.remember_sticker_favorites(
            layout
                .sticker_favorites
                .iter()
                .map(|kept| yapfast_core::chat::Sticker {
                    id: kept.id.clone(),
                    name: kept.name.clone(),
                    format: kept.format,
                    picture: kept.picture.clone(),
                    usable: true,
                })
                .collect(),
        );
        app.remember_sticker_uses(
            layout
                .sticker_uses
                .iter()
                .map(|used| StickerUse {
                    sticker: yapfast_core::chat::Sticker {
                        id: used.id.clone(),
                        name: used.name.clone(),
                        format: used.format,
                        picture: used.picture.clone(),
                        usable: true,
                    },
                    uses: used.uses,
                })
                .collect(),
        );
        app.dispatch(Action::ShowHiddenChannels(layout.show_hidden_channels));
        app.dispatch(Action::ShowProfilePanel(!layout.profile_panel_hidden));
        app.dispatch(Action::SyncDiscordReads(
            layout.sync_discord_reads.unwrap_or(true),
        ));
        app.dispatch(Action::ReplyPing(layout.reply_ping.unwrap_or(true)));
        if layout.show_blocked {
            layout.hide_blocked = false;
        }
        app.dispatch(Action::HideBlocked(layout.hide_blocked));
        app.dispatch(Action::ShowBlocked(layout.show_blocked));
        app.dispatch(Action::SetMessageLogger(layout.message_logger));
        app.dispatch(Action::SkipCallPrompt(layout.skip_call_prompt));
        app.dispatch(Action::ActivityCardsHidden(layout.activity_cards_hidden));
        app.dispatch(Action::SetCosmetics(layout.cosmetics()));
        app.dispatch(Action::StripTracking(layout.strip_tracking.unwrap_or(true)));
        app.dispatch(Action::HideNameplates(!layout.nameplates.unwrap_or(true)));
        app.dispatch(Action::SetPinned(layout.pinned.clone()));
        app.dispatch(Action::SetFakeDeafenPlugin(
            layout.fake_deafen_plugin.unwrap_or(false),
        ));
        app.dispatch(Action::SetTranslatorPlugin(layout.translator_plugin));
        app.dispatch(Action::SetChatExportPlugin(layout.chat_export_plugin));
        app.dispatch(Action::SetTranslateTargetLang(
            layout
                .translate_target_lang
                .clone()
                .unwrap_or_else(|| "auto".into()),
        ));
        app.dispatch(Action::SetExportIncludeLogger(layout.export_include_logger));
        layout.show_cosmetics(window);
        let notifier = crate::notify::Notifier::start(open_from_notification, &root);
        let mut activity_manager = yapfast_core::activity::ActivityManager::new();
        for rule in &layout.game_activity_rules {
            activity_manager.set_rule(
                &rule.executable,
                rule.enabled,
                rule.priority,
                rule.custom_name.clone(),
            );
        }
        activity_manager.set_priority_order(layout.activity_priority_order.clone());
        activity_manager.set_preferred_app(layout.preferred_activity_id.clone());
        activity_manager
            .set_keep_music_while_paused(layout.keep_music_while_paused.unwrap_or(true));
        activity_manager.set_preferred_music_player(layout.preferred_music_player.clone());
        activity_manager.set_custom_activity(
            layout
                .custom_activity_plugin
                .then(|| layout.custom_activity.clone()),
        );
        if let Some(idx) = layout.active_simulated_scenario {
            activity_manager
                .set_simulated_scenario(yapfast_core::activity::SimulatedScenario::from_index(idx));
        }
        Ok(Rc::new_cyclic(|weak| {
            RefCell::new(Self {
                events: None,
                backend: None,
                runtime,
                root,
                layout,
                activity_manager,
                emoji_rows_filled: (0, 0),
                emoji_grid: Default::default(),
                app,
                models,
                icons,
                weak: weak.clone(),
                window: window.as_weak(),
                away: away::Away::default(),
                call_timer: call_timer::CallTimer::default(),
                voice_notice: None,
                voice_notice_timer: slint::Timer::default(),
                activity_clock: slint::Timer::default(),
                navigation: Navigation::default(),
                forwarding: false,
                app_menu: None,
                selection_version: 0,
                focus_when_ready: false,
                first_chat_logged: false,
                reset_version: 0,
                messages: Arc::new(Vec::new()),
                rows: Vec::new(),
                surface: None,
                sidebar: None,
                account_profile_shown: None,
                #[cfg(feature = "discord")]
                published_music: None,
                #[cfg(feature = "discord")]
                published_custom_activity: None,
                switcher: None,
                nav_transition: NavTransition::default(),
                places: Vec::new(),
                arranging: None,
                rail_call: None,
                picker_shown: None,
                bot_select_shown: None,
                threads_shown: None,
                forum_shown: None,
                topic_shown: None,
                guidelines_shown: None,
                post_tags_shown: None,
                #[cfg(all(windows, not(test)))]
                media_listener: None,
                media_task: None,
                invite_camera: false,
                #[cfg(all(windows, not(test)))]
                invite_devices: None,
                media_controller: None,
                media_cover_source: None,
                pending_media_seek: None,
                media_seek_id: 0,
                media_seek_due: slint::Timer::default(),
                media_seek_coalesce: slint::Timer::default(),
                media_seek_deferred: false,
                pictures_due: slint::Timer::default(),
                peek_due: slint::Timer::default(),
                peek_pending: None,
                fullscreen: fullscreen::FullscreenState::default(),
                stream_preview_open_due: slint::Timer::default(),
                stream_preview_close_due: slint::Timer::default(),
                stream_preview_refresh_due: slint::Timer::default(),
                stream_preview_pending: None,
                stream_preview_active: None,
                stream_preview_row_hovered: false,
                stream_preview_card_hovered: false,
                stream_preview_version: 0,
                emoji_due: slint::Timer::default(),
                layout_due: slint::Timer::default(),
                #[cfg(windows)]
                media_heap_due: slint::Timer::default(),
                #[cfg(windows)]
                voice_heap_release: None,
                layout_dirty: false,
                active_proxy: String::new(),
                idle_trim_due: slint::Timer::default(),
                visibility: visibility::Tracker::default(),
                search_bindings: Vec::new(),
                search_shown_gen: 0,
                search_shown_page_rev: -1,
                search_row_sigs: Vec::new(),
                pins_row_sigs: Vec::new(),
                search_viewport_sent: None,
                search_found_members_sig: 0,
                members_shown: None,
                #[cfg(feature = "discord")]
                saved_accounts_sig: u64::MAX,
                avatar_sources_version: u64::MAX,
                overlay_avatar_sources_version: u64::MAX,
                placement_due: slint::Timer::default(),
                video_quiet_since: Cell::new(None),
                high_res_timer: None,
                stream_refresh_needed: Cell::new(false),
                stream_wake: None,
                video_cell: Cell::new((0, 0)),
                pictures: HashMap::new(),
                emoji_card: None,
                picker_due: slint::Timer::default(),
                sticker_card: None,
                animations: emoji_animation::Animations::new(),
                pictures_seen: 0,
                jumped: None,
                unread_jumped: 0,
                scroll_room: None,
                saved_scrolls: HashMap::new(),
                saved_scroll_order: std::collections::VecDeque::new(),
                pending_scroll_restore: None,
                latest_due: false,
                revealed: HashSet::new(),
                clock_minute: 0,
                restyle: false,
                theme_editor: None,
                aside_messages: Arc::new(Vec::new()),
                aside_fit: 0,
                aside_rows: Vec::new(),
                aside_restyle: false,
                translations_version: 0,
                aside_translations_version: 0,
                mention_at: None,
                mentions_marked: [None, None],
                mention_dismissed: None,
                emoji_word: None,
                emoji_dismissed: None,
                suggesting_aside: false,
                caret: None,
                notifier,
                viewer_image: None,
                viewer_size: None,
                dialog: None,
                dialog_open: Rc::new(Cell::new(false)),
                meter: None,
                camera_test: None,
                camera_test_gen: 0,
                camera_test_opening: None,
                camera_test_wanted: false,
                video_placement_epoch: Cell::new(0),
                high_res_timer_reason: "",
                account_bookmarks: Vec::new(),
                account_bookmarks_key: None,
                resource_monitor_timer: slint::Timer::default(),
                monitor: Default::default(),
                pending_stream_limit_target: None,
                tabs: tabs::TabManager::default(),
                translation_session: None,
                #[cfg(all(test, feature = "discord"))]
                test_translator: None,
                pending_auto_translate_room: None,
                bookmarks_unreadable: false,
                preview_camera: None,
                frame_ids: vec![],
                soundboard_shown: None,
                entrance_shown: None,
                entrance_servers: vec![],
                soundboard_volume_shown: None,
                tiles: None,
                call_focus: None,
                watched: None,
                watched_streams: Vec::new(),
                live_watched_streams: RefCell::new(HashSet::new()),
                #[cfg(feature = "discord")]
                gate_meter: None,
                #[cfg(feature = "discord")]
                mic_test: None,
                #[cfg(feature = "discord")]
                mic_test_saved_deafen: None,
                keybinds: None,
                keybind_window: Arc::new(std::sync::Mutex::new(window.as_weak())),
                thumbnails: HashMap::new(),
                pasted: None,
                paste_in_flight: 0,
                drag_over: false,
                clip_notice_id: 0,
                popout_clip_notice_id: 0,
                tab_idle_timer: slint::Timer::default(),
                tab_idle_deadline: None,
                participants_model_epoch: 0,
                #[cfg(test)]
                clip_dir_override: None,
                #[cfg(test)]
                revealed_clip_paths: Vec::new(),
                #[cfg(test)]
                capture_commands: None,
                local_notice: None,
                local_notice_action: None,
                local_notice_timer: slint::Timer::default(),
                compressed_dir: None,
                pending_compression: None,
                compression_control: None,
                compression_target: None,
                compression_run: 0,
                compression_timer: slint::Timer::default(),
                #[cfg(feature = "discord")]
                ringer: None,
                tray: None,
                #[cfg(feature = "discord")]
                linking: None,
                #[cfg(feature = "discord")]
                link_run: 0,
                #[cfg(feature = "discord")]
                link_code: None,
                gifs: gifs::Shown::default(),
                stickers: stickers::Shown::default(),
                pending_link: None,
                updater: updater::UpdaterState::default(),
                custom_sounds,
                theme_sounds,
                editor_media: appearance::ThemeMedia::default(),
                editor_media_epoch: 0,
                sound_preview: None,
                theme_trial: None,
                marketplace_query: String::new(),
                appearance_synced: false,
                fonts_loaded: false,
                available_fonts: Vec::new(),
                participants_structural_sig: 0,
                stage_video_sig: 0,
                stage_models_sig: 0,
                share_viewers_sig: 0,
                focused_watch_viewers_sig: 0,
                per_stream_viewers_sig: 0,
                voice_devices_sig: [0; 3],
                voice_avatar_ptrs: HashMap::new(),
                converters: Default::default(),
                camera_feeds: Vec::new(),
                camera_reclaim: Default::default(),
                popout: popout::PopoutManager::default(),
                overlay: overlay::OverlayManager::default(),
                overlay_positioning: false,
                overlay_game_pids: Vec::new(),
                overlay_track_timer: slint::Timer::default(),
                #[cfg(feature = "discord")]
                overlay_games_task: None,
                #[cfg(feature = "discord")]
                overlay_monitor_wanted: None,
                pending_saves: std::collections::VecDeque::new(),
                #[cfg(feature = "discord")]
                voice_recorder: None,
                #[cfg(feature = "discord")]
                voice_recording_seq: 0,
                voice_record_timer: slint::Timer::default(),
                obs_running: false,
                ptt_edge_task: None,
                obs_task: None,
                invite_cards_sig: 0,
            })
        }))
    }

    /// Populates Appearance/Marketplace/Font settings models lazily on first open.
    pub(super) fn ensure_appearance_synced(&mut self, window: &YapfastWindow) {
        if self.appearance_synced {
            return;
        }
        self.appearance_synced = true;
        self.sync_font_ui_state(window);
        self.refresh_marketplace_model(window);
        self.sync_editor_base_options(window);
    }

    pub(super) fn streamer_mode_active(&self) -> bool {
        self.layout.streamer_mode
            || (self.layout.streamer_mode_auto_obs
                && (self.obs_running || self.app.state.voice.sharing.is_some()))
    }

    pub(super) fn sync_streamer_mode(&self, window: &YapfastWindow) {
        window
            .global::<StreamerMode>()
            .set_active(self.streamer_mode_active());
    }

    fn start_background_watchers(&mut self, window: &YapfastWindow) {
        // Play subtle Push-to-Talk press/release tones off the keybind hook thread.
        let adapter = self.weak.clone();
        let mut ptt_rx = yapfast_core::push_to_talk::subscribe_ptt_edges();
        self.ptt_edge_task = slint::spawn_local(async move {
            while ptt_rx.changed().await.is_ok() {
                let (seq, held) = *ptt_rx.borrow_and_update();
                if seq == 0 {
                    continue;
                }
                if let Some(adapter) = adapter.upgrade()
                    && let Ok(ad) = adapter.try_borrow()
                    && yapfast_core::push_to_talk::sounds_enabled()
                    && ad.app.state.voice.active()
                    && !ad.app.state.voice.muted
                    && !ad.app.state.voice.deafened
                {
                    ad.play(if held { Sound::PttOn } else { Sound::PttOff });
                }
            }
        })
        .ok();

        #[cfg(feature = "discord")]
        {
            let adapter = self.weak.clone();
            let weak_win = window.as_weak();
            let mut obs_rx = yapfast_core::yapfast_discord::game_detection::subscribe_obs_running();
            self.obs_running = *obs_rx.borrow();
            self.sync_streamer_mode(window);
            self.obs_task = slint::spawn_local(async move {
                while obs_rx.changed().await.is_ok() {
                    let running = *obs_rx.borrow_and_update();
                    if let (Some(adapter), Some(win)) = (adapter.upgrade(), weak_win.upgrade())
                        && let Ok(mut ad) = adapter.try_borrow_mut()
                    {
                        ad.obs_running = running;
                        ad.sync_streamer_mode(&win);
                    }
                }
            })
            .ok();

            let (want_tx, want_rx) = tokio::sync::watch::channel(
                self.layout.voice_overlay_enabled && self.app.state.voice.active(),
            );
            self.overlay_monitor_wanted = Some(want_tx);
            {
                let _enter = self.runtime.handle().enter();
                yapfast_core::yapfast_discord::game_detection::start_overlay_monitor(want_rx);
            }
            let adapter = self.weak.clone();
            let mut games_rx =
                yapfast_core::yapfast_discord::game_detection::subscribe_overlay_games();
            self.overlay_game_pids = games_rx.borrow().iter().map(|g| g.pid).collect();
            self.overlay_games_task = slint::spawn_local(async move {
                while games_rx.changed().await.is_ok() {
                    let pids: Vec<u32> =
                        games_rx.borrow_and_update().iter().map(|g| g.pid).collect();
                    apply_overlay_game_pids(adapter.clone(), pids);
                }
            })
            .ok();
        }
    }

    fn overlay_live_color(&self, window: Option<&YapfastWindow>) -> slint::Color {
        if let Some(window) = window {
            return theme::Theme::shown(window).live;
        }
        let ui_theme = theme::chosen_ui_theme(self.layout.ui_theme.as_deref());
        let default_theme =
            (!ui_theme.default_palette.is_empty()).then_some(ui_theme.default_palette);
        let (_, chosen) = theme::chosen(
            self.layout.theme.as_deref().or(default_theme),
            &self.layout.custom_themes,
        );
        chosen.live
    }

    pub(super) fn sync_overlay(&mut self, window: &YapfastWindow) {
        self.sync_overlay_opt(Some(window));
    }

    fn sync_overlay_headless(&mut self) {
        let overlay_active = (self.layout.voice_overlay_enabled
            && self.app.state.voice.active()
            && !self.overlay_game_pids.is_empty())
            || self.overlay_positioning;
        let changes = self.app.state.picture_changes;
        if overlay_active
            && self.avatar_sources_version != changes
            && self.overlay_avatar_sources_version != changes
        {
            pictures::refresh_avatar_sources(&self.app.state);
            self.overlay_avatar_sources_version = changes;
        }
        self.sync_overlay_opt(None);
    }

    fn sync_overlay_opt(&mut self, window: Option<&YapfastWindow>) {
        if !self.layout.voice_overlay_enabled && self.overlay_positioning {
            self.overlay_positioning = false;
            if let Some(win) = window {
                win.set_voice_overlay_positioning(false);
            }
        }
        #[cfg(all(feature = "discord", not(test)))]
        {
            let active = yapfast_core::yapfast_discord::game_detection::active_overlay_games();
            if self.overlay_game_pids.len() != active.len()
                || self
                    .overlay_game_pids
                    .iter()
                    .zip(active.iter())
                    .any(|(pid, game)| *pid != game.pid)
            {
                self.overlay_game_pids.clear();
                self.overlay_game_pids.extend(active.iter().map(|g| g.pid));
            }
        }
        #[cfg(feature = "discord")]
        if let Some(wanted) = &self.overlay_monitor_wanted {
            let need_monitor = self.layout.voice_overlay_enabled && self.app.state.voice.active();
            let activated = wanted.send_if_modified(|prev| {
                if *prev == need_monitor {
                    false
                } else {
                    *prev = need_monitor;
                    true
                }
            }) && need_monitor;
            if activated {
                yapfast_core::yapfast_discord::game_detection::trigger_scan();
            }
        }
        let config = self.layout.overlay_config(self.overlay_positioning);
        let live_color = self.overlay_live_color(window);
        if !self.overlay.has_foreground_callback() {
            let weak_ad = self.weak.clone();
            self.overlay.set_on_foreground_changed(Rc::new(move || {
                let Some(ad_rc) = weak_ad.upgrade() else {
                    return;
                };
                if let Ok(mut ad) = ad_rc.try_borrow_mut() {
                    let win = ad.window.upgrade();
                    ad.sync_overlay_opt(win.as_ref());
                } else {
                    let weak_ad = weak_ad.clone();
                    slint::Timer::single_shot(Duration::ZERO, move || {
                        if let Some(ad_rc) = weak_ad.upgrade()
                            && let Ok(mut ad) = ad_rc.try_borrow_mut()
                        {
                            let win = ad.window.upgrade();
                            ad.sync_overlay_opt(win.as_ref());
                        }
                    });
                }
            }));
        }
        let weak_ad = self.weak.clone();
        let on_position_saved: overlay::PositionSavedCb = Rc::new(move |nx, ny, monitor_rect| {
            save_overlay_position(weak_ad.clone(), nx, ny, monitor_rect);
        });
        self.overlay.sync(
            window,
            live_color,
            &self.app.state.voice,
            config,
            &self.overlay_game_pids,
            &on_position_saved,
        );
        if self.overlay.needs_game_tracking() {
            if !self.overlay_track_timer.running() {
                let weak_ad = self.weak.clone();
                self.overlay_track_timer.start(
                    slint::TimerMode::Repeated,
                    Duration::from_millis(1500),
                    move || {
                        if let Some(ad_rc) = weak_ad.upgrade()
                            && let Ok(mut ad) = ad_rc.try_borrow_mut()
                        {
                            let win = ad.window.upgrade();
                            ad.overlay.sync_monitor(win.as_ref());
                            if !ad.overlay.needs_game_tracking() {
                                ad.overlay_track_timer.stop();
                            }
                        }
                    },
                );
            }
        } else if self.overlay_track_timer.running() {
            self.overlay_track_timer.stop();
        }
    }

    /// Starts, changes or stops watching the keybinds as settings say, and
    /// shows where they work.
    fn watch_keybinds(&mut self, window: &YapfastWindow) {
        *self
            .keybind_window
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = window.as_weak();
        let wanted = self.layout.watched_keybinds();
        let current = self
            .keybinds
            .as_ref()
            .map(crate::keybinds::Watcher::watched)
            .unwrap_or_default();
        if current != wanted.as_slice() {
            // The old one goes first, ending its portal session.
            self.keybinds = None;
            if !wanted.is_empty() {
                let target = self.keybind_window.clone();
                let toggled: crate::keybinds::Toggled = Arc::new(move |action| {
                    let weak = target
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .clone();
                    let _ = weak.upgrade_in_event_loop(move |window| {
                        keybinds::toggled(&window, action);
                    });
                });
                let target = self.keybind_window.clone();
                self.keybinds = Some(crate::keybinds::Watcher::start(
                    wanted,
                    &self.runtime,
                    toggled,
                    move |_| {
                        let weak = target
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .clone();
                        let _ = weak.upgrade_in_event_loop(|window| {
                            window.invoke_keybind_status_changed();
                        });
                    },
                ));
            }
        }
        self.show_keybinds(window);
    }

    /// Shows the keybinds, and where they work.
    fn show_keybinds(&self, window: &YapfastWindow) {
        let watched = self
            .keybinds
            .as_ref()
            .map(crate::keybinds::Watcher::watched)
            .unwrap_or_default();
        let status = self.keybinds.as_ref().map(crate::keybinds::Watcher::status);
        let talk = watched
            .iter()
            .any(|watched| watched.id == crate::keybinds::TALK_SHORTCUT);
        window.set_talk_note(
            status
                .as_ref()
                .filter(|_| talk)
                .map(crate::keybinds::Status::talk_note)
                .unwrap_or_default()
                .into(),
        );
        keybinds::show(window, &self.layout.keybinds, watched, status.as_ref());
    }

    /// Makes recorded keys the push-to-talk keybind.
    fn set_talk_key(&mut self, window: &YapfastWindow, keys: crate::keybinds::Shortcut) {
        tracing::info!(keys = keys.name(), "push-to-talk keybind recorded");
        window.set_talk_key(keys.name().into());
        self.layout.push_to_talk_key = Some(keys);
        self.layout.write(&self.root);
        self.watch_keybinds(window);
    }

    /// Shows whether Discord protocol links open here, as the desktop
    /// has it rather than as a setting remembers it.
    fn show_protocol(&self, window: &YapfastWindow) {
        let offered = PROTOCOL.get();
        window.set_discord_links_available(offered);
        window.set_discord_links(offered && crate::protocol::discord_enabled(&self.root));
    }

    /// Present the existing models and state in a new window.
    fn attach(&mut self, window: &YapfastWindow) {
        crate::keybinds::pause(false);
        window.set_talk_recording(false);
        window.set_keybind_recording(-1);
        self.models.attach(window);
        {
            #[cfg(test)]
            let _vol = VOLUME_TEST_LOCK
                .read()
                .unwrap_or_else(|error| error.into_inner());
            self.layout.apply(window);
            self.layout.apply_icons(&self.root, window, false);
        }
        self.updater.apply(window);
        sync_proxy_restart_flag(window, &self.layout, &self.active_proxy);
        sync_network_connectivity_ui(window, &self.layout, &self.active_proxy, false);
        self.watch_keybinds(window);
        self.show_protocol(window);
        // The theme being edited goes unsaved with the old window, and rows
        // may carry its mention colour; the refresh after attaching builds
        // them again.
        if self.theme_editor.take().is_some() {
            self.restyle_mentions();
        }
        // These tell what the old window already showed, which the new one
        // doesn't: the sidebar's title and search placeholder, the topic and
        // the linking code are set only when they change.
        self.sidebar = None;
        self.topic_shown = None;
        #[cfg(feature = "discord")]
        {
            self.link_code = None;
        }
        self.window = window.as_weak();
        window.set_popout_active(self.popout.active_target().is_some());
    }

    /// Ctrl+V in the composer, or with `aside` the thread beside's: files and
    /// pictures on the clipboard wait to go with the message, and anything
    /// else is pasted as text.
    fn paste(&mut self, aside: bool) {
        let mut created = false;
        if self.pasted.is_none() {
            self.pasted = tempfile::Builder::new()
                .prefix("yapfast-pasted-")
                .tempdir()
                .inspect_err(
                    |error| tracing::warn!(%error, "could not make a folder for pasted pictures"),
                )
                .ok();
            created = self.pasted.is_some();
        }
        let folder = self.pasted.as_ref().map(|dir| dir.path().to_owned());
        if created && let Some(current) = folder.clone() {
            self.runtime.spawn_blocking(move || {
                cleanup_orphaned_pasted_dirs(&current);
            });
        }
        self.paste_in_flight = self.paste_in_flight.saturating_add(1);
        let reading = self
            .runtime
            .spawn_blocking(move || match crate::paste::read() {
                crate::paste::Clipboard::Files(files) => Some(files),
                crate::paste::Clipboard::Picture(bytes, extension) => {
                    // A folder for each paste, so each picture is image.png, as in Discord.
                    let folder = tempfile::Builder::new()
                        .prefix("")
                        .tempdir_in(folder?)
                        .ok()?
                        .keep();
                    let path = folder.join(format!("image.{extension}"));
                    if std::fs::write(&path, bytes).is_err() {
                        let _ = std::fs::remove_dir_all(&folder);
                        return None;
                    }
                    Some(vec![path])
                }
                crate::paste::Clipboard::Other => None,
            });
        let weak = self.weak.clone();
        let task = slint::spawn_local(async move {
            let files = reading.await.ok().flatten();
            let Some(adapter) = weak.upgrade() else {
                return;
            };
            {
                let mut adapter = adapter.borrow_mut();
                adapter.paste_in_flight = adapter.paste_in_flight.saturating_sub(1);
            }
            let window = adapter.borrow().window.upgrade();
            let Some(window) = window else {
                return;
            };
            match files {
                Some(files) => adapter
                    .borrow_mut()
                    .stage_or_compress(&window, files, aside),
                None if aside => window.set_aside_paste_tick(window.get_aside_paste_tick() + 1),
                None => window.invoke_paste_composer_text(),
            }
        });
        if let Err(error) = task {
            self.paste_in_flight = self.paste_in_flight.saturating_sub(1);
            tracing::error!(%error, "could not read the clipboard");
        }
    }

    /// Removes per-paste subdirectories inside `self.pasted` that are no longer
    /// referenced by any staged composer attachment, forum post, or command/modal file.
    fn prune_pasted_files(&self) {
        if self.paste_in_flight > 0
            || self.app.state.sending.is_some()
            || self
                .app
                .state
                .new_post
                .as_ref()
                .is_some_and(|post| post.posting)
        {
            return;
        }
        let Some(root) = self.pasted.as_ref().map(|dir| dir.path()) else {
            return;
        };
        let mut active: std::collections::HashSet<&std::path::Path> =
            self.app.state.all_staged_paths().collect();
        if let Some(modal) = self.app.state.interaction_modal.as_ref() {
            for field in &modal.fields {
                for file in &field.files {
                    active.insert(file.as_path());
                }
            }
        }
        if let Some(command) = self.app.state.command_draft() {
            for option in &command.options {
                if let Some(path) = option.file.as_deref() {
                    active.insert(path);
                }
            }
        }
        let Ok(entries) = std::fs::read_dir(root) else {
            return;
        };
        for entry in entries.flatten() {
            let dir = entry.path();
            if !active.iter().any(|path| path.starts_with(&dir)) {
                let _ = std::fs::remove_dir_all(&dir);
            }
        }
    }

    /// Files dragged over the window go with the next message, as they do
    /// in Discord's client: all of them, or none and why. Those over the
    /// thread beside the channel go with its message.
    fn drag(&mut self, window: &YapfastWindow, drag: Drag) {
        let state = &self.app.state;
        match drag {
            Drag::Entered => {
                self.drag_over = true;
                window.set_drop_refusal(SharedString::default());
                self.show_drop_target(window);
            }
            Drag::Moved { x, y } => {
                // From the platform's logical pixels to the zoomed window's.
                let platform = window
                    .window()
                    .with_winit_window(|winit| winit.scale_factor())
                    .unwrap_or(1.);
                let zoom = f64::from(window.window().scale_factor()) / platform;
                let aside = window.invoke_over_aside((x / zoom) as f32, (y / zoom) as f32);
                if aside != window.get_drop_aside() {
                    window.set_drop_aside(aside);
                    if self.drag_over {
                        self.show_drop_target(window);
                    }
                }
            }
            Drag::Left => {
                self.drag_over = false;
                window.set_dragging(false);
            }
            Drag::Dropped(paths) => {
                self.drag_over = false;
                window.set_dragging(false);
                let aside = window.get_drop_aside();
                let (can_attach, refusal, limit, staged_count) = if aside {
                    (
                        state.aside_can_attach(),
                        state.aside_drop_refusal(&paths),
                        state.aside_room().map_or(0, |r| r.upload_limit),
                        state.aside_staged().len(),
                    )
                } else {
                    (
                        state.can_attach(),
                        state.drop_refusal(&paths),
                        state.selected_room().map_or(0, |r| r.upload_limit),
                        state.staged().len(),
                    )
                };
                let stage = if aside {
                    Action::StageAside
                } else {
                    Action::Stage
                };
                // Staging says why it can't, as in a message being edited.
                if !can_attach {
                    self.action(window, stage(paths));
                } else if let Some(refusal) = refusal {
                    let can_auto_compress = limit > 0
                        && self.layout.upload_compression
                            != yapfast_core::compress::CompressionMode::Off
                        && staged_count + paths.len() <= yapfast_core::chat::MAX_FILES
                        && paths
                            .iter()
                            .any(|p| yapfast_core::compress::needs_compression(p, limit).is_some())
                        && {
                            let rest: Vec<PathBuf> = paths
                                .iter()
                                .filter(|p| {
                                    yapfast_core::compress::needs_compression(p, limit).is_none()
                                })
                                .cloned()
                                .collect();
                            yapfast_core::chat::Refusal::of(&rest, staged_count, limit).is_none()
                        };
                    if can_auto_compress {
                        self.stage_or_compress(window, paths, aside);
                        if aside {
                            window.invoke_focus_aside_composer();
                        } else {
                            window.invoke_focus_composer();
                        }
                    } else {
                        window.set_drop_refusal(refusal.title().into());
                        window.set_drop_refusal_help(refusal.help().into());
                    }
                } else {
                    self.action(window, stage(paths));
                    if aside {
                        window.invoke_focus_aside_composer();
                    } else {
                        window.invoke_focus_composer();
                    }
                }
            }
        }
    }

    pub(super) fn show_local_notice(&mut self, window: &YapfastWindow, text: String, seconds: u64) {
        self.set_local_notice(window, text, None, seconds);
    }

    pub(super) fn show_local_notice_with_action(
        &mut self,
        window: &YapfastWindow,
        text: String,
        action_label: String,
        action_path: PathBuf,
        seconds: u64,
    ) {
        self.set_local_notice(window, text, Some((action_label, action_path)), seconds);
    }

    fn set_local_notice(
        &mut self,
        window: &YapfastWindow,
        text: String,
        action: Option<(String, PathBuf)>,
        seconds: u64,
    ) {
        self.local_notice = Some(text);
        self.local_notice_action = action;
        self.sync_notice(window);
        self.local_notice_timer.stop();
        let weak = self.weak.clone();
        self.local_notice_timer.start(
            slint::TimerMode::SingleShot,
            Duration::from_secs(seconds.max(2)),
            move || {
                if let Some(adapter) = weak.upgrade()
                    && let Ok(mut ad) = adapter.try_borrow_mut()
                    && let Some(window) = ad.window.upgrade()
                {
                    ad.clear_local_notice(&window);
                }
            },
        );
    }

    pub(super) fn clear_local_notice(&mut self, window: &YapfastWindow) {
        self.local_notice = None;
        self.local_notice_action = None;
        self.local_notice_timer.stop();
        self.sync_notice(window);
    }

    fn sync_notice(&self, window: &YapfastWindow) {
        let local = self.local_notice.as_deref();
        let notice = local
            .or(self.app.state.notice.as_deref())
            .unwrap_or_default();
        window.set_notice(notice.into());
        let action = if local.is_some() {
            self.local_notice_action
                .as_ref()
                .map(|(label, _)| label.as_str())
                .unwrap_or_default()
        } else {
            ""
        };
        window.set_notice_action(action.into());
    }

    fn current_compression_room_id(&self, aside: bool) -> Option<&str> {
        if aside {
            self.app.state.aside_room().map(|r| r.id.as_str())
        } else {
            self.app.state.selected_room().map(|r| r.id.as_str())
        }
    }

    /// Cancels any active voice-message recording and releases its timer and
    /// microphone handle immediately.
    pub(super) fn cancel_voice_recording(&mut self, window: Option<&YapfastWindow>) {
        self.voice_record_timer.stop();
        #[cfg(feature = "discord")]
        {
            self.voice_recording_seq = self.voice_recording_seq.wrapping_add(1);
            if let Some(active) = self.voice_recorder.take() {
                active.recorder.request_stop();
                self.runtime
                    .handle()
                    .spawn_blocking(move || active.recorder.cancel());
            }
        }
        if let Some(win) = window {
            win.set_voice_recording(false);
            win.set_voice_record_time("0:00".into());
        } else if let Some(win) = self.window.upgrade() {
            win.set_voice_recording(false);
            win.set_voice_record_time("0:00".into());
        }
        self.models.voice_record_bars.set_vec(Vec::new());
    }

    /// Cancels an active voice-message recording if the user switched rooms,
    /// switched accounts, logged out, or lost write permission in the origin room.
    pub(super) fn reconcile_voice_recording(&mut self, window: Option<&YapfastWindow>) {
        #[cfg(feature = "discord")]
        {
            let invalid = self.voice_recorder.as_ref().is_some_and(|active| {
                self.app.state.selected.as_deref() != Some(active.room.as_str())
                    || self.app.state.discord_user != active.account
                    || self.app.discord_generation() != active.discord_generation
                    || !self.app.state.discord_linked
                    || !self.app.state.can_write()
            });
            if invalid {
                self.cancel_voice_recording(window);
            }
        }
        #[cfg(not(feature = "discord"))]
        {
            let _ = window;
        }
    }

    /// Dismisses an open prompt or cancels an active compression job if its
    /// originating channel/thread was switched away from or closed.
    pub(super) fn reconcile_compression_target(&mut self, window: &YapfastWindow) {
        if let Some(pending) = self.pending_compression.as_ref()
            && self.current_compression_room_id(pending.aside) != Some(pending.room_id.as_str())
        {
            self.dismiss_compression_prompt(window);
        }
        if let Some((aside, room_id)) = self.compression_target.as_ref()
            && self.current_compression_room_id(*aside) != Some(room_id.as_str())
        {
            self.stop_active_compression(window, false);
        }
    }

    /// Stages attachments directly when within the server upload limit; only
    /// engages auto-compression UI when a compressible image/video exceeds it.
    pub(super) fn stage_or_compress(
        &mut self,
        window: &YapfastWindow,
        paths: Vec<PathBuf>,
        aside: bool,
    ) {
        let (can_attach, room_id, limit) = if aside {
            let room = self.app.state.aside_room();
            (
                self.app.state.aside_can_attach(),
                room.map(|r| r.id.clone()),
                room.map_or(0, |r| r.upload_limit),
            )
        } else {
            let room = self.app.state.selected_room();
            (
                self.app.state.can_attach(),
                room.map(|r| r.id.clone()),
                room.map_or(0, |r| r.upload_limit),
            )
        };
        let stage_action = if aside {
            Action::StageAside
        } else {
            Action::Stage
        };
        let Some(room_id) = room_id else {
            self.action(window, stage_action(paths));
            return;
        };
        if !can_attach
            || limit == 0
            || self.layout.upload_compression == yapfast_core::compress::CompressionMode::Off
        {
            self.action(window, stage_action(paths));
            return;
        }
        let mut ready = Vec::new();
        let mut oversized: Vec<(PathBuf, u64)> = Vec::new();
        for path in paths {
            if let Some((_, size)) = yapfast_core::compress::needs_compression(&path, limit) {
                oversized.push((path, size));
            } else {
                ready.push(path);
            }
        }
        if oversized.is_empty() {
            self.action(window, stage_action(ready));
            return;
        }
        if !ready.is_empty() {
            self.action(window, stage_action(ready));
        }
        let first_name = oversized[0]
            .0
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("file")
            .to_owned();
        let display_name = if oversized.len() > 1 {
            format!("{first_name} (+{})", oversized.len() - 1)
        } else {
            first_name
        };
        let detail = format!("{} / {}", format_mb(oversized[0].1), format_mb(limit));
        let pending = PendingCompression {
            paths: oversized.into_iter().map(|(p, _)| p).collect(),
            aside,
            room_id,
            limit,
        };
        match self.layout.upload_compression {
            yapfast_core::compress::CompressionMode::Ask => {
                self.pending_compression = Some(pending);
                window.set_compression_aside(aside);
                window.set_compression_prompt_file(display_name.into());
                window.set_compression_prompt_detail(detail.into());
                window.set_compression_prompt_open(true);
            }
            yapfast_core::compress::CompressionMode::Auto => {
                self.start_compression(window, pending);
            }
            yapfast_core::compress::CompressionMode::Off => {}
        }
    }

    pub(super) fn dismiss_compression_prompt(&mut self, window: &YapfastWindow) {
        self.pending_compression = None;
        window.set_compression_prompt_open(false);
        window.set_compression_prompt_file(SharedString::default());
        window.set_compression_prompt_detail(SharedString::default());
        if self.compression_control.is_none() {
            window.set_compression_aside(false);
        }
    }

    pub(super) fn confirm_compression_prompt(&mut self, window: &YapfastWindow) {
        let Some(pending) = self.pending_compression.take() else {
            window.set_compression_prompt_open(false);
            return;
        };
        window.set_compression_prompt_open(false);
        if self.current_compression_room_id(pending.aside) != Some(pending.room_id.as_str()) {
            if self.compression_control.is_none() {
                window.set_compression_aside(false);
            }
            return;
        }
        self.start_compression(window, pending);
    }

    pub(super) fn cancel_compression(&mut self, window: &YapfastWindow) {
        self.stop_active_compression(window, true);
    }

    fn stop_active_compression(&mut self, window: &YapfastWindow, notify: bool) {
        if let Some(control) = self.compression_control.take() {
            control.cancel();
        }
        self.compression_target = None;
        self.compression_run = self.compression_run.wrapping_add(1);
        self.compression_timer.stop();
        window.set_compression_active(false);
        window.set_compression_progress(0.0);
        window.set_compression_detail(SharedString::default());
        if self.pending_compression.is_none() {
            window.set_compression_aside(false);
        }
        if notify {
            self.show_local_notice(
                window,
                i18n::tr("Compression cancelled.", "Сжатие отменено.").to_owned(),
                4,
            );
        }
    }

    fn start_compression(&mut self, window: &YapfastWindow, pending: PendingCompression) {
        if let Some(prev) = self.compression_control.take() {
            prev.cancel();
        }
        self.compression_run = self.compression_run.wrapping_add(1);
        let run_id = self.compression_run;
        self.compression_timer.stop();
        if self.compressed_dir.is_none() {
            self.compressed_dir = tempfile::Builder::new()
                .prefix("yapfast-compressed-")
                .tempdir()
                .ok();
        }
        let Some(out_dir) = self.compressed_dir.as_ref().map(|d| d.path().to_owned()) else {
            self.compression_target = None;
            window.set_compression_aside(false);
            self.show_local_notice(
                window,
                i18n::tr(
                    "Could not create a temporary folder for compression.",
                    "Не удалось создать временную папку для сжатия.",
                )
                .to_owned(),
                6,
            );
            return;
        };
        let control = Arc::new(yapfast_core::compress::CompressControl::new());
        self.compression_control = Some(control.clone());
        self.compression_target = Some((pending.aside, pending.room_id.clone()));
        let first_name = pending
            .paths
            .first()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .unwrap_or("file")
            .to_owned();
        let active_name = Arc::new(std::sync::Mutex::new(first_name.clone()));
        let total = pending.paths.len().max(1);
        let completed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        window.set_compression_aside(pending.aside);
        window.set_compression_file(first_name.into());
        window.set_compression_progress(0.0);
        window.set_compression_detail("0%".into());
        window.set_compression_active(true);

        {
            let weak_win = window.as_weak();
            let poll_control = control.clone();
            let poll_name = active_name.clone();
            let poll_done = completed.clone();
            self.compression_timer.start(
                slint::TimerMode::Repeated,
                Duration::from_millis(100),
                move || {
                    let Some(window) = weak_win.upgrade() else {
                        return;
                    };
                    let done = poll_done.load(std::sync::atomic::Ordering::Relaxed);
                    let cur = f32::from(poll_control.progress_pct().min(100) as u16) / 100.0;
                    let overall = ((done as f32 + cur) / total as f32).clamp(0.0, 1.0);
                    let pct = (overall * 100.0).round() as u32;
                    window.set_compression_progress(overall);
                    window.set_compression_detail(format!("{pct}%").into());
                    if let Ok(name) = poll_name.lock()
                        && window.get_compression_file().as_str() != name.as_str()
                    {
                        window.set_compression_file(name.as_str().into());
                    }
                },
            );
        }

        let job_control = control.clone();
        let job_name = active_name.clone();
        let job_done = completed.clone();
        let paths = pending.paths;
        let limit = pending.limit;
        let aside = pending.aside;
        let room_id = pending.room_id;
        let job = self.runtime.spawn_blocking(move || {
            let mut outputs = Vec::new();
            let mut first_err: Option<String> = None;
            let mut was_cancelled = false;
            for path in paths {
                if job_control.is_cancelled() {
                    was_cancelled = true;
                    break;
                }
                let name = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("file")
                    .to_owned();
                if let Ok(mut guard) = job_name.lock() {
                    *guard = name;
                }
                job_control.set_progress(0);
                match yapfast_core::compress::compress_to_limit(
                    &path,
                    limit,
                    &out_dir,
                    &job_control,
                ) {
                    Ok(done) => outputs.push(done),
                    Err(err) if yapfast_core::compress::is_cancelled(&err) => {
                        was_cancelled = true;
                        break;
                    }
                    Err(err) => {
                        tracing::warn!(error = format!("{err:#}"), "upload compression failed");
                        if first_err.is_none() {
                            first_err = Some(format!("{err:#}"));
                        }
                    }
                }
                job_done.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            (outputs, first_err, was_cancelled)
        });

        let weak = self.weak.clone();
        if slint::spawn_local(async move {
            let result = job.await;
            let Some(adapter) = weak.upgrade() else {
                return;
            };
            let mut ad = adapter.borrow_mut();
            if ad.compression_run != run_id {
                return;
            }
            ad.compression_timer.stop();
            ad.compression_control = None;
            ad.compression_target = None;
            let Some(window) = ad.window.upgrade() else {
                return;
            };
            window.set_compression_active(false);
            window.set_compression_progress(0.0);
            window.set_compression_detail(SharedString::default());
            if ad.pending_compression.is_none() {
                window.set_compression_aside(false);
            }
            let Ok((outputs, first_err, was_cancelled)) = result else {
                return;
            };
            if was_cancelled {
                return;
            }
            // Drop output if the originating channel or thread was switched/closed mid-encode.
            if ad.current_compression_room_id(aside) != Some(room_id.as_str()) {
                return;
            }
            if !outputs.is_empty() {
                let stage = if aside {
                    Action::StageAside
                } else {
                    Action::Stage
                };
                let notice = if outputs.len() == 1 {
                    let f = &outputs[0];
                    let name = f
                        .path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("file");
                    if i18n::is_ru() {
                        format!(
                            "Сжато {name}: {} → {} ({})",
                            format_mb(f.original_bytes),
                            format_mb(f.compressed_bytes),
                            f.engine
                        )
                    } else {
                        format!(
                            "Compressed {name}: {} → {} ({})",
                            format_mb(f.original_bytes),
                            format_mb(f.compressed_bytes),
                            f.engine
                        )
                    }
                } else if i18n::is_ru() {
                    format!("Сжато файлов: {}", outputs.len())
                } else {
                    format!("Compressed {} files", outputs.len())
                };
                let staged_paths: Vec<PathBuf> = outputs.into_iter().map(|f| f.path).collect();
                ad.action(&window, stage(staged_paths));
                ad.show_local_notice(&window, notice, 6);
            }
            if let Some(err) = first_err {
                let msg = if i18n::is_ru() {
                    format!("Не удалось сжать файл: {err}")
                } else {
                    format!("Could not compress file: {err}")
                };
                ad.show_local_notice(&window, msg, 7);
            }
        })
        .is_err()
        {
            self.compression_timer.stop();
            self.compression_control = None;
            self.compression_target = None;
            window.set_compression_active(false);
            window.set_compression_aside(false);
        }
    }

    /// Where files dragged over the window would go, and whether they can.
    fn show_drop_target(&self, window: &YapfastWindow) {
        let state = &self.app.state;
        if window.get_drop_aside() {
            let destination = state.aside_room().map(|room| state.destination(room));
            window.set_drop_destination(destination.unwrap_or_default().into());
            window.set_dragging(state.aside_can_attach());
        } else {
            window.set_drop_destination(state.upload_destination().into());
            window.set_dragging(state.can_attach());
        }
    }

    /// Run a native file dialog on Slint's executor without silently aborting
    /// an already-open dialog.
    fn dialog(&mut self, task: impl std::future::Future<Output = ()> + 'static) {
        if self.dialog_open.get() {
            return;
        }
        let flag = self.dialog_open.clone();
        flag.set(true);
        struct DialogGuard(Rc<Cell<bool>>);
        impl Drop for DialogGuard {
            fn drop(&mut self) {
                self.0.set(false);
            }
        }
        match slint::spawn_local(async move {
            let _guard = DialogGuard(flag);
            task.await;
        }) {
            Ok(handle) => self.dialog = Some(handle),
            Err(error) => {
                self.dialog_open.set(false);
                tracing::error!(%error, "could not open the file dialog");
                self.app.state.notice = Some("Yapfast could not open a file dialog.".into());
            }
        }
    }

    fn stop_backend(&mut self) {
        if let Some(events) = self.events.take() {
            events.abort();
        }
        self.backend = None;
        #[cfg(feature = "discord")]
        {
            self.published_music = None;
            self.published_custom_activity = None;
            yapfast_core::yapfast_discord::net::reset_connectivity_session();
        }
    }

    fn execute(&mut self, effects: Vec<Effect>) {
        for effect in effects {
            match effect {
                Effect::Start(start) => {
                    self.stop_backend();
                    self.app.remember_channels(self.layout.channels.clone());
                    let (backend, mut events) =
                        Backend::start(self.runtime.clone(), self.root.clone(), start);
                    #[cfg(feature = "discord")]
                    let _ = backend.send(Command::Discord(
                        yapfast_core::chat::DiscordCommand::SetMessageLogger(
                            self.layout.message_logger,
                        ),
                    ));
                    self.backend = Some(backend);
                    let weak = self.weak.clone();
                    // Network work stays on Tokio. Only channel delivery runs on
                    // Slint's executor, which wakes on an event and never polls idle.
                    // Events still apply without a window, so the call and chat go on.
                    match slint::spawn_local(async move {
                        while let Some(event) = events.recv().await {
                            let Some(adapter) = weak.upgrade() else {
                                return;
                            };
                            let window = adapter.borrow().window.upgrade();
                            let mut adapter = adapter.borrow_mut();
                            let mut reach = adapter.apply(event);
                            // What else has arrived meanwhile applies too, before
                            // one refresh: a burst, such as a page of avatars,
                            // lays the window out once rather than per event.
                            for _ in 1..EVENT_BATCH {
                                match events.try_recv() {
                                    Ok(event) => reach = reach.and(adapter.apply(event)),
                                    Err(_) => break,
                                }
                            }
                            // Without a window, a call still rings, and the tray shows
                            // what's unread and offers Disconnect in a call. While in
                            // low-memory visibility mode (minimized or occluded), defer
                            // Slint property updates so hidden frames never re-fault RAM.
                            match window {
                                Some(window) if adapter.visibility.is_low_memory() => {
                                    adapter.defer_hidden_update(&window);
                                }
                                Some(window) => {
                                    adapter.show(&window, reach);
                                    adapter.open_pending_link(&window);
                                }
                                None => {
                                    adapter.ring();
                                    adapter.sync_overlay_headless();
                                }
                            }
                            adapter.show_tray();
                        }
                        if let Some(adapter) = weak.upgrade() {
                            let window = adapter.borrow().window.upgrade();
                            let mut adapter = adapter.borrow_mut();
                            adapter.app.stopped();
                            adapter.backend = None;
                            if let Some(window) = window {
                                adapter.refresh(&window);
                            }
                        }
                    }) {
                        Ok(task) => self.events = Some(task),
                        Err(error) => {
                            tracing::error!(%error, "could not connect backend events to Slint");
                            self.backend = None;
                            self.app.stopped();
                        }
                    }
                }
                Effect::PreviewCamera(filming) => {
                    self.preview_camera = None;
                    if let Some((camera, feed)) = filming {
                        let sink = Box::new(feed.mirrored_sink());
                        match yapfast_core::camera::Camera::open(camera.as_deref(), sink) {
                            Ok(camera) => self.preview_camera = Some(camera),
                            Err(error) => self.app.state.voice.error = Some(error.to_string()),
                        }
                    }
                }
                Effect::ListDevices => {
                    let weak = self.weak.clone();
                    // Listing starts the platform's audio service, which can block.
                    let listing = self.runtime.spawn_blocking(|| {
                        voice::list_devices().map_err(|error| error.to_string())
                    });
                    let task = slint::spawn_local(async move {
                        let devices = listing
                            .await
                            .unwrap_or_else(|_| Err("Could not list audio devices.".into()));
                        if let Some(adapter) = weak.upgrade() {
                            let window = adapter.borrow().window.upgrade();
                            let mut adapter = adapter.borrow_mut();
                            adapter.app.preview_devices(devices);
                            if let Some(window) = window {
                                adapter.refresh(&window);
                            }
                        }
                    });
                    if let Err(error) = task {
                        tracing::error!(%error, "could not list audio devices for the preview");
                    }
                }
                Effect::LinkDiscord => {
                    #[cfg(feature = "discord")]
                    self.link_discord(None);
                }
                #[cfg_attr(not(feature = "discord"), allow(unused_variables))]
                Effect::LinkDiscordToken(token) => {
                    #[cfg(feature = "discord")]
                    self.link_discord(Some(token));
                }
                Effect::OpenPage(page) => browser::open(&page),
                Effect::CopyPicture(picture) => {
                    let window = self.window.clone();
                    crate::copy::picture(picture, move |_| {
                        let _ = window.upgrade_in_event_loop(move |window| {
                            window.set_notice(
                                i18n::tr(
                                    "Could not copy image to clipboard.",
                                    "Не удалось скопировать изображение в буфер обмена.",
                                )
                                .into(),
                            );
                        });
                    });
                }
                Effect::StopDiscordLink => {
                    #[cfg(feature = "discord")]
                    {
                        self.linking = None;
                        self.link_run += 1;
                    }
                }
                Effect::Notify(alert) => {
                    if self.streamer_mode_active() {
                        continue;
                    }
                    // A message sounds unless it's in the conversation in front;
                    // a call rings instead.
                    let reading =
                        FOCUSED.get() && self.app.state.selected.as_ref() == Some(&alert.room);
                    if !alert.call && !reading {
                        self.sound(if alert.mention {
                            Sound::Mention
                        } else {
                            Sound::Message
                        });
                    }
                    // Only while Yapfast isn't in front: there the lists show what's new.
                    if !FOCUSED.get()
                        && !alert.call
                        && self.layout.flash_taskbar.unwrap_or(true)
                        && let Some(window) = self.window.upgrade()
                    {
                        attention(&window, true);
                    }
                    if self.layout.notifications.unwrap_or(true) && !FOCUSED.get() {
                        let style = crate::notify::Style {
                            text: self.layout.notification_text.unwrap_or(true),
                        };
                        self.notifier.show(alert, style);
                    }
                }
                Effect::Sound(sound) => self.sound(sound),
                Effect::OwnStreamSound(sound) => self.play(sound),
                Effect::Backend(Command::Typing { .. }) if self.layout.dont_show_typing() => {}
                Effect::Backend(command) => {
                    #[cfg(test)]
                    if let Some(buf) = self.capture_commands.as_mut() {
                        buf.push(command);
                        continue;
                    }
                    let result = match &self.backend {
                        Some(backend) => backend.send(command),
                        None => Err(command),
                    };
                    if let Err(command) = result {
                        self.app.backend_failed(&command);
                    }
                }
                Effect::TranslateMessage {
                    request_id,
                    room,
                    item,
                    text,
                    target_lang,
                } => {
                    #[cfg(feature = "discord")]
                    {
                        let weak = self.weak.clone();
                        let Some(mut cancel) = self.app.translation_permit(request_id) else {
                            continue;
                        };
                        #[cfg(test)]
                        let Some(provider) = self.test_translator.clone() else {
                            continue;
                        };
                        #[cfg(not(test))]
                        let target = target_lang.clone();
                        let pending = self.runtime.spawn(async move {
                            let send = async move {
                                #[cfg(not(test))]
                                {
                                    yapfast_core::yapfast_discord::translate::translate(
                                        &text, &target,
                                    )
                                    .await
                                    .map(|out| (out.text, out.source_lang))
                                    .map_err(|err| err.to_string())
                                }
                                #[cfg(test)]
                                {
                                    let (tx, rx) = tokio::sync::oneshot::channel();
                                    provider.send((text, tx)).map_err(|_| String::new())?;
                                    rx.await.map(|text| (text, None)).map_err(|_| String::new())
                                }
                            };
                            tokio::select! {
                                biased;
                                _ = cancel.changed() => Err(String::new()),
                                result = send => result,
                            }
                        });
                        let fallback_room = room.clone();
                        let fallback_item = item.clone();
                        let fallback_lang = target_lang.clone();
                        if slint::spawn_local(async move {
                            let result = pending
                                .await
                                .unwrap_or_else(|_| Err("Translation cancelled.".into()));
                            Self::deliver_translation(
                                &weak,
                                request_id,
                                room,
                                item,
                                target_lang,
                                result,
                            );
                        })
                        .is_err()
                        {
                            self.app.dispatch(Action::TranslationReady {
                                request_id,
                                room: fallback_room,
                                item: fallback_item,
                                target_lang: fallback_lang,
                                result: Err("Translation could not be scheduled.".into()),
                            });
                        }
                    }
                    #[cfg(not(feature = "discord"))]
                    {
                        let _ = text;
                        let weak = self.weak.clone();
                        let unavailable = i18n::tr(
                            "Translation is unavailable in this build.",
                            "Перевод недоступен в этой сборке.",
                        )
                        .to_owned();
                        let fallback_room = room.clone();
                        let fallback_item = item.clone();
                        let fallback_lang = target_lang.clone();
                        let fallback_err = unavailable.clone();
                        if slint::spawn_local(async move {
                            Self::deliver_translation(
                                &weak,
                                request_id,
                                room,
                                item,
                                target_lang,
                                Err(unavailable),
                            );
                        })
                        .is_err()
                        {
                            self.app.dispatch(Action::TranslationReady {
                                request_id,
                                room: fallback_room,
                                item: fallback_item,
                                target_lang: fallback_lang,
                                result: Err(fallback_err),
                            });
                        }
                    }
                }
                Effect::ExportChat(data) => {
                    let permit = self.app.export_permit();
                    let weak = self.weak.clone();
                    let runtime = self.runtime.clone();
                    let suggested =
                        yapfast_core::export::suggested_filename(&data.room_name, "html");
                    self.dialog(async move {
                        let file = rfd::AsyncFileDialog::new()
                            .set_title(i18n::tr("Export Chat", "Экспортировать чат"))
                            .set_file_name(&suggested)
                            .add_filter(
                                i18n::tr("HTML Document", "HTML-документ"),
                                &["html", "htm"],
                            )
                            .add_filter("Markdown", &["md", "markdown"])
                            .save_file()
                            .await;
                        let Some(file) = file else {
                            return;
                        };
                        let path = file.path().to_path_buf();
                        let format = yapfast_core::export::ExportFormat::from_path(&path);
                        let write_path = path.clone();
                        let result = runtime
                            .spawn_blocking(move || {
                                yapfast_core::export::write_atomic_if(
                                    &write_path,
                                    &data,
                                    format,
                                    permit,
                                )
                                .map_err(|err| err.to_string())
                            })
                            .await
                            .unwrap_or_else(|err| Err(err.to_string()));
                        Self::deliver_export_notice(&weak, &path, result);
                    });
                }
            }
        }
    }

    fn deliver_translation(
        weak: &std::rc::Weak<RefCell<Self>>,
        request_id: u64,
        room: String,
        item: String,
        target_lang: String,
        result: Result<(String, Option<String>), String>,
    ) {
        let Some(adapter) = weak.upgrade() else {
            return;
        };
        // Drop the immutable Ref before taking borrow_mut() below.
        let window = adapter.borrow().window.upgrade();
        if let Some(window) = window {
            adapter.borrow_mut().action(
                &window,
                Action::TranslationReady {
                    request_id,
                    room,
                    item,
                    target_lang,
                    result,
                },
            );
        }
    }

    fn deliver_export_notice(
        weak: &std::rc::Weak<RefCell<Self>>,
        path: &std::path::Path,
        result: Result<(), String>,
    ) {
        let Some(adapter) = weak.upgrade() else {
            return;
        };
        // Drop the immutable Ref before taking borrow_mut() below.
        let window = adapter.borrow().window.upgrade();
        let Some(window) = window else {
            return;
        };
        match result {
            Ok(()) => {
                let name = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("chat.html");
                let notice = if i18n::is_ru() {
                    format!("Чат экспортирован: {name}")
                } else {
                    format!("Chat exported: {name}")
                };
                adapter.borrow_mut().show_local_notice(&window, notice, 6);
            }
            Err(err) => {
                tracing::warn!(%err, "failed to export chat");
                let notice = if i18n::is_ru() {
                    format!("Не удалось экспортировать чат: {err}")
                } else {
                    format!("Could not export chat: {err}")
                };
                adapter.borrow_mut().show_local_notice(&window, notice, 6);
            }
        }
    }

    /// Starts linking a Discord account, by QR code or with a pasted token,
    /// replacing any linking under way. The work runs on Tokio; its progress
    /// reaches the app on Slint's executor.
    #[cfg(feature = "discord")]
    fn link_discord(&mut self, token: Option<String>) {
        self.link_run += 1;
        let run = self.link_run;
        let (task, mut progress) = yapfast_core::discord_link::start(&self.runtime, token);
        self.linking = Some(task);
        let weak = self.weak.clone();
        let task = slint::spawn_local(async move {
            while let Some(step) = progress.recv().await {
                let Some(adapter) = weak.upgrade() else {
                    return;
                };
                let window = adapter.borrow().window.upgrade();
                let mut adapter = adapter.borrow_mut();
                if adapter.link_run != run {
                    return;
                }
                let effects = adapter.app.linking(step);
                adapter.execute(effects);
                if let Some(window) = window {
                    adapter.refresh(&window);
                }
            }
        });
        if let Err(error) = task {
            tracing::error!(%error, "could not follow linking Discord");
            self.linking = None;
        }
    }

    /// Plays one of Yapfast's sounds as the person set them.
    fn sound(&self, sound: Sound) {
        if self.streamer_mode_active() && matches!(sound, Sound::Message | Sound::Mention) {
            return;
        }
        if should_play_sound(&self.app.state.voice, sound) {
            self.play(sound);
        }
    }

    /// Out of a call, mutes or deafens the next one, or stops doing so, with
    /// the sound it makes in a call. Unmuting undeafens, as in a call.
    fn toggle_on_join(&mut self, window: &YapfastWindow, deafen: bool) {
        let layout = &mut self.layout;
        let sound = if deafen {
            layout.deafen_on_join = !layout.deafen_on_join;
            if layout.deafen_on_join {
                Sound::Deafen
            } else {
                Sound::Undeafen
            }
        } else if layout.deafen_on_join {
            (layout.deafen_on_join, layout.unmute_on_join) = (false, Some(true));
            Sound::Undeafen
        } else {
            let unmute = !layout.unmute_on_join.unwrap_or(true);
            layout.unmute_on_join = Some(unmute);
            if unmute { Sound::Unmute } else { Sound::Mute }
        };
        window.set_unmute_on_join(layout.unmute_on_join.unwrap_or(true));
        window.set_deafen_on_join(layout.deafen_on_join);
        layout.write(&self.root);
        self.play(sound);
    }

    /// Computes and saves `unmute_on_join` / `deafen_on_join` for a user
    /// voice mute or deafen command. Must be called BEFORE `self.action(...)`
    /// because preview calls mutate `self.app.state.voice` synchronously while
    /// real Discord/Matrix calls only report the new state later via worker
    /// `Event::Voice` snapshots.
    pub(super) fn remember_voice_command(
        &mut self,
        window: &YapfastWindow,
        command: &voice::Command,
    ) {
        let voice = &self.app.state.voice;
        if !voice.active() {
            return;
        }
        let local = voice.participants.iter().find(|person| person.local);
        let server_muted = local.is_some_and(|person| person.server_muted);
        let server_deafened = local.is_some_and(|person| person.server_deafened);
        let (deafen, unmute) = match *command {
            voice::Command::Mute(muted) => {
                if server_deafened || server_muted {
                    return;
                }
                if !muted {
                    (false, true)
                } else if voice.deafened {
                    (true, false)
                } else {
                    (false, false)
                }
            }
            voice::Command::Deafen(deafened) => {
                if server_deafened {
                    return;
                }
                if deafened {
                    let muted_before = if voice.deafened {
                        voice.muted_before_deafen
                    } else {
                        voice.muted
                    };
                    (true, !muted_before)
                } else {
                    let should_unmute = voice.deafened && !voice.muted_before_deafen;
                    let muted = if should_unmute { false } else { voice.muted };
                    (false, !muted)
                }
            }
            _ => return,
        };
        if self.layout.deafen_on_join == deafen && self.layout.unmute_on_join == Some(unmute) {
            return;
        }
        self.layout.deafen_on_join = deafen;
        self.layout.unmute_on_join = Some(unmute);
        window.set_unmute_on_join(unmute);
        window.set_deafen_on_join(deafen);
        self.layout.write(&self.root);
    }

    /// Re-applies saved `unmute_on_join` when a call connects, guarding
    /// deferred callbacks against state changes or leaving before they fire.
    pub(super) fn apply_join_unmuted(&mut self, window: &YapfastWindow) {
        let voice = &self.app.state.voice;
        let local = voice.participants.iter().find(|person| person.local);
        if voice.phase == Phase::Connected
            && !self.layout.deafen_on_join
            && self.layout.unmute_on_join.unwrap_or(true)
            && voice.muted
            && !local.is_some_and(|person| person.server_muted || person.server_deafened)
        {
            self.action(window, Action::UnmuteOnJoin);
        }
    }

    /// Re-applies saved `deafen_on_join` when a call connects, guarding
    /// deferred callbacks against state changes or leaving before they fire.
    pub(super) fn apply_join_deafened(&mut self, window: &YapfastWindow) {
        let voice = &self.app.state.voice;
        let local = voice.participants.iter().find(|person| person.local);
        if voice.phase == Phase::Connected
            && self.layout.deafen_on_join
            && !voice.deafened
            && !local.is_some_and(|person| person.server_deafened)
        {
            let muted_before = !self.layout.unmute_on_join.unwrap_or(true);
            self.action(window, Action::DeafenOnJoinRemember { muted_before });
        }
    }

    /// Plays a sound on the call's speakers, at the volume set for it.
    fn play(&self, sound: Sound) {
        let gain = self.layout.sound_gain(sound);
        let speaker = self.app.state.voice.speaker.as_deref();
        if let Some(pcm) = self
            .theme_sounds
            .get_event(sound)
            .or_else(|| self.custom_sounds.get_event(sound))
        {
            sounds::play_decoded(pcm, gain, speaker);
            return;
        }
        sounds::play(self.layout.sound_set, sound, gain, speaker);
    }

    /// Opens a Discord link handed to this start once Discord is online
    /// and no dialog is open. Any app or web page can hand Yapfast a
    /// link, so one never takes an open dialog's place: an Authorize or
    /// Join click meant for what the dialog showed would otherwise land
    /// on what the link opened instead. The opening is scheduled, as its
    /// callback borrows this adapter.
    fn open_pending_link(&mut self, window: &YapfastWindow) {
        if !self.app.state.discord_online || self.app.state.dialog_open() {
            return;
        }
        let Some(link) = self.pending_link.take() else {
            return;
        };
        let window = window.as_weak();
        slint::Timer::single_shot(Duration::ZERO, move || {
            if let Some(window) = window.upgrade() {
                window.invoke_open_link(link.into());
            }
        });
    }

    pub(super) fn select_room_transition(&mut self, window: &YapfastWindow, id: String) {
        let is_voice = self.app.state.rooms.iter().any(|r| {
            r.id == id && (r.voice || (r.direct && r.capabilities.dm_calls && !r.request))
        });
        let in_call =
            self.app.state.voice.active() && self.app.state.voice.room.as_deref() == Some(&id);

        if self.nav_transition.phase == NavPhase::Idle
            && self.app.state.selected.as_deref() == Some(&id)
            && (!is_voice || in_call)
        {
            return;
        }

        if self.nav_transition.target.as_deref() == Some(&id) {
            return;
        }

        let outgoing = self.app.state.selected.clone().unwrap_or_default();

        // 1. Immediate Core/Network navigation at T=0
        let effects = self.app.dispatch(Action::SelectRoom(id.clone()));
        self.execute(effects);

        if self.app.state.selected.as_deref() != Some(&id) || outgoing == id {
            // Voice channel join/leave without text chat navigation,
            // or rejoining the currently selected voice room in place.
            self.refresh(window);
            return;
        }

        self.start_channel_transition(window, id, outgoing);
    }

    fn clear_cube_transition(window: &YapfastWindow) {
        window.set_cube_active(false);
        window.set_cube_phase(0);
        window.set_outgoing_cube_messages(ModelRc::default());
    }

    fn start_channel_transition(&mut self, window: &YapfastWindow, id: String, outgoing: String) {
        let animated = self.layout.better_animations
            && !self.layout.effective_reduced_motion()
            && !window.global::<Motion>().get_surface_paused()
            && self.layout.anim.switch_style != 0;

        if !animated {
            Self::clear_cube_transition(window);
            self.nav_transition.phase = NavPhase::Idle;
            self.nav_transition.target = None;
            self.nav_transition.timer.stop();
            window.set_nav_motion_phase(0);
            self.refresh(window);
            return;
        }

        if self.layout.anim.switch_style == 2 && !outgoing.is_empty() {
            // Snapshot up to the last 10 outgoing messages (sharing existing Arc pixels/strings)
            // before refresh replaces models.messages with the incoming channel.
            let total = self.models.messages.row_count();
            let snapshot: Vec<MessageRow> = (total.saturating_sub(10)..total)
                .filter_map(|index| self.models.messages.row_data(index))
                .collect();
            self.nav_transition.timer.stop();
            self.nav_transition.epoch += 1;
            let epoch = self.nav_transition.epoch;
            self.nav_transition.kind = NavKind::Channel;
            self.nav_transition.target = Some(id.clone());
            self.nav_transition.phase = NavPhase::Entering {
                kind: NavKind::Channel,
                target: id,
            };
            window.set_outgoing_cube_messages(ModelRc::new(VecModel::from(snapshot)));
            window.set_cube_phase(1);
            window.set_cube_active(true);
            window.set_nav_motion_direction(0);
            window.set_nav_motion_phase(0);
            self.refresh(window);
            let weak = self.weak.clone();
            let window_weak = window.as_weak();
            self.nav_transition.timer.start(
                slint::TimerMode::SingleShot,
                Duration::ZERO,
                move || {
                    let Some(adapter) = weak.upgrade() else {
                        return;
                    };
                    let Some(window) = window_weak.upgrade() else {
                        return;
                    };
                    adapter.borrow_mut().on_cube_turn_start(&window, epoch);
                },
            );
            return;
        }

        Self::clear_cube_transition(window);

        if outgoing.is_empty() {
            // No outgoing channel was visible; enter immediately with the rising animation
            self.nav_transition.timer.stop();
            self.nav_transition.epoch += 1;
            let epoch = self.nav_transition.epoch;
            self.nav_transition.kind = NavKind::Channel;
            self.nav_transition.phase = NavPhase::Entering {
                kind: NavKind::Channel,
                target: id,
            };
            window.set_nav_motion_direction(0);
            window.set_nav_motion_phase(2);
            self.refresh(window);
            let weak = self.weak.clone();
            let window_weak = window.as_weak();
            self.nav_transition.timer.start(
                slint::TimerMode::SingleShot,
                Duration::ZERO,
                move || {
                    let Some(adapter) = weak.upgrade() else {
                        return;
                    };
                    let Some(window) = window_weak.upgrade() else {
                        return;
                    };
                    adapter.borrow_mut().on_nav_enter_start(&window, epoch);
                },
            );
            return;
        }

        self.nav_transition.target = Some(id.clone());

        if matches!(
            self.nav_transition.phase,
            NavPhase::Exiting {
                kind: NavKind::Channel,
                ..
            }
        ) {
            // Already exiting towards a previous target (e.g. rapid click A -> B -> C):
            // Update target to C, let the running exit timer complete smoothly to opacity 0.
            return;
        }

        self.nav_transition.timer.stop();
        self.nav_transition.epoch += 1;
        let epoch = self.nav_transition.epoch;
        self.nav_transition.kind = NavKind::Channel;
        self.nav_transition.phase = NavPhase::Exiting {
            kind: NavKind::Channel,
            target: id,
        };

        window.set_nav_motion_direction(0); // 0 = Vertical
        window.set_nav_motion_phase(1); // 1 = Exiting
        // Defer full UI refresh until on_nav_exit_complete (hidden swap) so frame 0 stays smooth.

        let exit_ms = window.get_nav_exit_ms().max(0) as u64;
        let weak = self.weak.clone();
        let window_weak = window.as_weak();
        self.nav_transition.timer.start(
            slint::TimerMode::SingleShot,
            Duration::from_millis(exit_ms),
            move || {
                let Some(adapter) = weak.upgrade() else {
                    return;
                };
                let Some(window) = window_weak.upgrade() else {
                    return;
                };
                adapter.borrow_mut().on_nav_exit_complete(&window, epoch);
            },
        );
    }

    pub(super) fn navigate_transition(&mut self, window: &YapfastWindow, navigation: Navigation) {
        if self.app.state.navigation == navigation {
            return;
        }

        let target_str = match &navigation {
            Navigation::DirectMessages => "dms".to_string(),
            Navigation::Server(id) => id.clone(),
        };

        if self.nav_transition.phase == NavPhase::Idle
            && self.nav_transition.target.as_deref() == Some(&target_str)
        {
            return;
        }

        // 1. Immediate Core/Network navigation at T=0
        let effects = self.app.dispatch(Action::Navigate(navigation));
        self.execute(effects);

        self.start_workspace_transition(window, target_str);
    }

    fn start_workspace_transition(&mut self, window: &YapfastWindow, target_str: String) {
        let animated = self.layout.better_animations
            && !self.layout.effective_reduced_motion()
            && !window.global::<Motion>().get_surface_paused()
            && self.layout.anim.workspace_style != 0;

        if !animated {
            Self::clear_cube_transition(window);
            self.nav_transition.phase = NavPhase::Idle;
            self.nav_transition.target = None;
            self.nav_transition.timer.stop();
            window.set_nav_motion_phase(0);
            self.refresh(window);
            return;
        }

        Self::clear_cube_transition(window);
        self.nav_transition.target = Some(target_str.clone());

        if matches!(
            self.nav_transition.phase,
            NavPhase::Exiting {
                kind: NavKind::Workspace,
                ..
            }
        ) {
            // Already exiting towards a previous workspace: update target to latest
            return;
        }

        self.nav_transition.timer.stop();
        self.nav_transition.epoch += 1;
        let epoch = self.nav_transition.epoch;
        self.nav_transition.kind = NavKind::Workspace;
        self.nav_transition.phase = NavPhase::Exiting {
            kind: NavKind::Workspace,
            target: target_str,
        };

        window.set_nav_motion_direction(1); // 1 = Horizontal
        window.set_nav_motion_phase(1); // 1 = Exiting
        // Defer full UI refresh until on_nav_exit_complete (hidden swap) so frame 0 stays smooth.

        let exit_ms = window.get_nav_exit_ms().max(0) as u64;
        let weak = self.weak.clone();
        let window_weak = window.as_weak();
        self.nav_transition.timer.start(
            slint::TimerMode::SingleShot,
            Duration::from_millis(exit_ms),
            move || {
                let Some(adapter) = weak.upgrade() else {
                    return;
                };
                let Some(window) = window_weak.upgrade() else {
                    return;
                };
                adapter.borrow_mut().on_nav_exit_complete(&window, epoch);
            },
        );
    }

    pub(super) fn open_transition(&mut self, window: &YapfastWindow, id: String) {
        let Some(room) = self
            .app
            .state
            .rooms
            .iter()
            .find(|room| room.id == id)
            .cloned()
        else {
            self.action(window, Action::Open(id));
            return;
        };
        let target_nav = if room.direct {
            Navigation::DirectMessages
        } else if let Some(server) = self
            .app
            .state
            .servers
            .iter()
            .find(|s| s.channels.contains(&id))
        {
            Navigation::Server(server.id.clone())
        } else {
            self.app.state.navigation.clone()
        };

        if self.app.state.navigation != target_nav {
            let target_str = match &target_nav {
                Navigation::DirectMessages => "dms".to_string(),
                Navigation::Server(server_id) => server_id.clone(),
            };

            // 1. Immediate Core/Network navigation at T=0
            let effects = self.app.dispatch(Action::Open(id));
            self.execute(effects);

            self.start_workspace_transition(window, target_str);
        } else {
            let same_room = self.app.state.selected.as_deref() == Some(&id);
            if self.nav_transition.phase == NavPhase::Idle
                && same_room
                && !self.app.state.voice_chat
                && self.app.state.dm_screen.is_none()
                && self.app.state.browse.is_none()
            {
                return;
            }

            if self.nav_transition.target.as_deref() == Some(&id) {
                return;
            }

            let outgoing = self.app.state.selected.clone().unwrap_or_default();

            // 1. Immediate Core/Network navigation at T=0
            let effects = self.app.dispatch(Action::Open(id.clone()));
            self.execute(effects);

            if self.app.state.selected.as_deref() != Some(&id) || outgoing == id {
                self.refresh(window);
                return;
            }

            self.start_channel_transition(window, id, outgoing);
        }
    }

    fn on_nav_exit_complete(&mut self, window: &YapfastWindow, epoch: u64) {
        if self.nav_transition.epoch != epoch || !self.nav_transition.is_exiting() {
            return;
        }

        let kind = self.nav_transition.kind;
        let target = self.nav_transition.target.clone().unwrap_or_default();
        self.nav_transition.phase = NavPhase::Entering { kind, target };

        // Force Slint into EnteringPrep state (opacity: 0, offset position, no animation)
        window.set_nav_motion_phase(2);

        // Apply new content while completely hidden
        self.refresh(window);

        // On the next event loop turn (Duration::ZERO), start ease-out animation
        let weak = self.weak.clone();
        let window_weak = window.as_weak();
        self.nav_transition
            .timer
            .start(slint::TimerMode::SingleShot, Duration::ZERO, move || {
                let Some(adapter) = weak.upgrade() else {
                    return;
                };
                let Some(window) = window_weak.upgrade() else {
                    return;
                };
                adapter.borrow_mut().on_nav_enter_start(&window, epoch);
            });
    }

    fn on_nav_enter_start(&mut self, window: &YapfastWindow, epoch: u64) {
        if self.nav_transition.epoch != epoch
            || !matches!(self.nav_transition.phase, NavPhase::Entering { .. })
        {
            return;
        }

        // Set nav_motion_phase to 0 (Visible / Enter ease-out animation starts!)
        window.set_nav_motion_phase(0);

        // Focus composer for the new channel
        if self.app.state.shows_text() {
            window.invoke_focus_composer();
        }

        let enter_ms = window.get_nav_enter_ms().max(0) as u64;
        let weak = self.weak.clone();
        let window_weak = window.as_weak();
        self.nav_transition.timer.start(
            slint::TimerMode::SingleShot,
            Duration::from_millis(enter_ms),
            move || {
                let Some(adapter) = weak.upgrade() else {
                    return;
                };
                let Some(window) = window_weak.upgrade() else {
                    return;
                };
                adapter.borrow_mut().on_nav_enter_complete(&window, epoch);
            },
        );
    }

    fn on_nav_enter_complete(&mut self, window: &YapfastWindow, epoch: u64) {
        if self.nav_transition.epoch != epoch {
            return;
        }

        self.nav_transition.phase = NavPhase::Idle;
        self.nav_transition.target = None;
        window.set_nav_motion_phase(0);
        self.schedule_idle_trim(window);
    }

    fn on_cube_turn_start(&mut self, window: &YapfastWindow, epoch: u64) {
        if self.nav_transition.epoch != epoch || !window.get_cube_active() {
            return;
        }
        window.set_cube_phase(2);
        if self.app.state.shows_text() {
            window.invoke_focus_composer();
        }
        let duration_ms = window.get_cube_duration_ms().max(0) as u64;
        let weak = self.weak.clone();
        let window_weak = window.as_weak();
        self.nav_transition.timer.start(
            slint::TimerMode::SingleShot,
            Duration::from_millis(duration_ms + 30),
            move || {
                let Some(adapter) = weak.upgrade() else {
                    return;
                };
                let Some(window) = window_weak.upgrade() else {
                    return;
                };
                adapter.borrow_mut().on_cube_turn_complete(&window, epoch);
            },
        );
    }

    fn on_cube_turn_complete(&mut self, window: &YapfastWindow, epoch: u64) {
        if self.nav_transition.epoch != epoch {
            return;
        }
        Self::clear_cube_transition(window);
        self.nav_transition.phase = NavPhase::Idle;
        self.nav_transition.target = None;
        self.schedule_idle_trim(window);
    }

    pub(super) fn cancel_nav_transition(&mut self, window: &YapfastWindow) {
        self.nav_transition.timer.stop();
        self.nav_transition.phase = NavPhase::Idle;
        self.nav_transition.target = None;
        window.set_nav_motion_phase(0);
        Self::clear_cube_transition(window);
    }

    /// Whether `(room, user)` is currently listed as sharing a live stream.
    fn is_streamer_live(&self, room: &str, user: &str) -> bool {
        let state = &self.app.state;
        if state.voice.room.as_deref() == Some(room) {
            return state
                .voice
                .participants
                .iter()
                .any(|person| person.id == user && person.streaming);
        }
        state
            .rooms
            .iter()
            .find(|entry| entry.id == room)
            .is_some_and(|entry| {
                entry
                    .people
                    .iter()
                    .any(|person| person.id == user && person.streaming && !person.elsewhere)
            })
    }

    /// Opens the hover stream preview card for `target` and schedules a 10 s
    /// thumbnail refresh while the popover remains visible for a remote stream.
    fn open_stream_preview(&mut self, window: &YapfastWindow, target: StreamPreviewTarget) {
        self.stream_preview_open_due.stop();
        self.stream_preview_close_due.stop();
        self.stream_preview_refresh_due.stop();
        self.stream_preview_pending = None;
        self.stream_preview_active = Some(target.clone());

        window.set_stream_preview_x(target.x);
        window.set_stream_preview_y(target.y);
        window.set_stream_preview_room(target.room.as_str().into());
        window.set_stream_preview_user(target.user.as_str().into());
        window.set_stream_preview_name(target.name.as_str().into());
        window.set_stream_preview_initial(target.initial.as_str().into());
        window.set_stream_preview_tint(target.tint);
        window.set_stream_preview_avatar(target.avatar.clone());
        window.set_stream_preview_local(target.local);
        window.set_stream_preview_watching(
            self.app
                .state
                .voice
                .watching
                .iter()
                .any(|w| w.user == target.user),
        );
        window.set_stream_preview_open(true);

        if target.local {
            if self.app.state.stream_preview.is_some() {
                self.action(window, Action::ClearStreamPreview);
            }
            self.show_stream_preview(window);
            return;
        }

        self.stream_preview_version = self
            .stream_preview_version
            .saturating_add(1)
            .max(yapfast_core::clock::now_ms());
        let version = self.stream_preview_version;
        self.action(
            window,
            Action::FetchStreamPreview {
                room: target.room.clone(),
                user: target.user.clone(),
                version,
            },
        );

        let adapter_weak = self.weak.clone();
        let window_weak = window.as_weak();
        self.stream_preview_refresh_due.start(
            slint::TimerMode::Repeated,
            Duration::from_secs(10),
            move || {
                let (Some(adapter), Some(window)) = (adapter_weak.upgrade(), window_weak.upgrade())
                else {
                    return;
                };
                let mut ad = adapter.borrow_mut();
                if !window.get_stream_preview_open() {
                    ad.close_stream_preview(&window);
                    return;
                }
                let Some(active) = ad.stream_preview_active.clone() else {
                    ad.stream_preview_refresh_due.stop();
                    return;
                };
                if active.local {
                    ad.stream_preview_refresh_due.stop();
                    return;
                }
                if !ad.is_streamer_live(&active.room, &active.user) {
                    ad.close_stream_preview(&window);
                    return;
                }
                ad.stream_preview_version = ad
                    .stream_preview_version
                    .saturating_add(1)
                    .max(yapfast_core::clock::now_ms());
                let version = ad.stream_preview_version;
                ad.action(
                    &window,
                    Action::FetchStreamPreview {
                        room: active.room,
                        user: active.user,
                        version,
                    },
                );
            },
        );
    }

    /// Closes the hover stream preview card, stops all timers, releases the
    /// preview texture, and cancels any in-flight thumbnail fetch.
    fn close_stream_preview(&mut self, window: &YapfastWindow) {
        self.stream_preview_open_due.stop();
        self.stream_preview_close_due.stop();
        self.stream_preview_refresh_due.stop();
        self.stream_preview_pending = None;
        self.stream_preview_active = None;
        self.stream_preview_row_hovered = false;
        self.stream_preview_card_hovered = false;
        window.set_stream_preview_open(false);
        window.set_stream_preview_image(slint::Image::default());
        window.set_stream_preview_loading(false);
        window.set_stream_preview_unavailable(false);
        if self.app.state.stream_preview.is_some() {
            self.action(window, Action::ClearStreamPreview);
        }
    }

    fn action(&mut self, window: &YapfastWindow, action: Action) {
        // A keystroke in the composer changes only the composer, and one in
        // the profile editor only the editor; the rest of the window
        // stays as it is.
        let composing = matches!(action, Action::SetDraft(_) | Action::MentionQuery(_));
        let bot_input = matches!(
            action,
            Action::SetModalField { .. }
                | Action::SearchSelect(_)
                | Action::ToggleSelect(_)
                | Action::RemoveModalFile { .. }
        );
        let verification_input = matches!(
            action,
            Action::SetVerificationTerms { .. }
                | Action::SetVerificationText { .. }
                | Action::SetVerificationChoice { .. }
        );
        let profiling = matches!(action, Action::WriteProfile { .. });
        // Typing on Roles changes only the settings, too.
        let setting = matches!(
            action,
            Action::WriteServerSetting { .. }
                | Action::WriteMfa(_)
                | Action::Roles(
                    RoleInput::Name(_)
                        | RoleInput::Search(_)
                        | RoleInput::PermissionSearch(_)
                        | RoleInput::MemberSearch(_)
                        | RoleInput::FindCandidates(_)
                )
        );
        // As is typing in a channel's settings.
        let channel_setting = matches!(
            action,
            Action::ChannelSettings(
                ChannelInput::Name(_) | ChannelInput::Topic(_) | ChannelInput::FindMembers(_)
            )
        );
        // Pictures asked for and scroll-viewport subscriptions change nothing on screen
        // until backend responses arrive.
        let quiet = matches!(
            action,
            Action::LoadPictures(_)
                | Action::LoadPicturesFirst(_)
                | Action::KeepEmojiPictures(_)
                | Action::CacheEmojiPictures
                | Action::MembersViewport { .. }
                | Action::SearchViewport { .. }
        );
        // Timeline scroll viewport updates only need animated emoji tracking if items changed.
        let visible_messages = matches!(action, Action::VisibleMessages { .. });
        let peeking = matches!(action, Action::PeekChannel(_) | Action::ClosePeek);
        let stream_previewing = matches!(
            action,
            Action::FetchStreamPreview { .. } | Action::ClearStreamPreview
        );
        let maybe_prune_pasted = matches!(
            action,
            Action::Unstage(_)
                | Action::UnstageAside(_)
                | Action::CloseNewPost
                | Action::RemoveModalFile { .. }
        );
        #[cfg(windows)]
        let previous_heap = self.media_heap_state();
        let effects = self.app.dispatch(action);
        if maybe_prune_pasted {
            self.prune_pasted_files();
        }
        let had_effects = !effects.is_empty();
        self.execute(effects);
        self.reconcile_compression_target(window);
        self.reconcile_voice_recording(Some(window));
        #[cfg(windows)]
        self.update_media_heap_release(previous_heap);
        if quiet {
            return;
        }
        if visible_messages {
            if had_effects {
                self.show_emoji_animations(window);
            }
            return;
        }
        if self.visibility.is_low_memory() {
            self.defer_hidden_update(window);
            self.show_tray();
            return;
        }
        if peeking {
            self.show_peek(window);
            return;
        }
        if stream_previewing {
            self.show_stream_preview(window);
            return;
        }
        if channel_setting {
            self.show_channel_settings(window);
        } else if composing {
            self.show_composer(window);
        } else if bot_input {
            self.show_bot_interactions(window);
        } else if verification_input {
            self.show_verification(window);
        } else if profiling {
            self.show_profile_editor(window);
        } else if setting {
            self.show_server_settings(window);
            self.show_mfa(window);
        } else {
            self.refresh(window);
        }
        // A handed link may have waited for the dialog this closed.
        self.open_pending_link(window);
    }

    /// Keeps non-visual side effects (ringing, call timer bookkeeping, solo-DM
    /// leave timer, high-res audio timer, taskbar badge) and separate floating
    /// windows (in-game voice overlay, stream popout) current while the main
    /// window is in low-memory mode without mutating main-window Slint models.
    fn defer_hidden_update(&mut self, window: &YapfastWindow) {
        self.visibility.mark_deferred_refresh();
        self.sync_high_res_timer();
        self.ring();
        let timed = matches!(
            self.app.state.voice.phase,
            Phase::Connected | Phase::Reconnecting
        )
        .then(|| self.app.state.voice.room.clone())
        .flatten();
        self.time_call(window, timed.as_deref());
        self.sync_solo_dm_leave(window);
        self.show_taskbar_badge(window);
        self.popout.sync_call(window, &self.app.state.voice);
        self.sync_popout_clip_notices();
        let overlay_active = (self.layout.voice_overlay_enabled
            && self.app.state.voice.active()
            && !self.overlay_game_pids.is_empty())
            || self.overlay_positioning;
        let changes = self.app.state.picture_changes;
        if overlay_active
            && self.avatar_sources_version != changes
            && self.overlay_avatar_sources_version != changes
        {
            pictures::refresh_avatar_sources(&self.app.state);
            self.overlay_avatar_sources_version = changes;
        }
        self.sync_overlay(window);
    }

    /// Applies a backend event; the caller shows what it can have changed after.
    fn apply(&mut self, event: Event) -> Reach {
        if let Event::Saved { name, result, .. } = &event {
            let matched = self
                .pending_saves
                .iter()
                .position(|(orig, chosen, _, _)| orig == name || chosen == name)
                .and_then(|pos| self.pending_saves.remove(pos))
                .or_else(|| self.pending_saves.pop_front());
            if let (Some((_, _, item, index)), Some(window)) = (matched, self.window.upgrade()) {
                let errors = window.global::<AttachmentErrors>();
                match result {
                    Ok(()) => {
                        if errors.get_item().as_str() == item && errors.get_index() == index {
                            errors.set_item(SharedString::default());
                            errors.set_index(-1);
                            errors.set_message(SharedString::default());
                        }
                    }
                    Err(err) => {
                        errors.set_item(item.into());
                        errors.set_index(index);
                        errors.set_message((*err).into());
                    }
                }
            }
        }
        let maybe_prune_pasted = matches!(
            event,
            Event::SendResult { result: Ok(()), .. } | Event::ForumPosted { result: Ok(_), .. }
        );
        #[cfg(windows)]
        let previous_heap = self.media_heap_state();
        let reach = Reach::of_for_state(&event, &self.app.state);
        let effects = self.app.apply(event);
        if self.window.upgrade().is_none() && self.popout.active_target().is_some() {
            let voice = &self.app.state.voice;
            if self.popout.source_changed(voice) {
                if !self.popout.source_alive(voice) {
                    self.popout.close_detached();
                }
                self.converters.get_mut().detach(voice, &self.popout);
            }
            self.sync_popout_clip_notices();
        }
        if maybe_prune_pasted {
            self.prune_pasted_files();
        }
        #[cfg(windows)]
        self.update_media_heap_release(previous_heap);
        // What it set off, such as opening a DM that just started, can change
        // anything; a sound changes nothing on screen.
        let reach = if effects
            .iter()
            .all(|effect| matches!(effect, Effect::Sound(_) | Effect::OwnStreamSound(_)))
        {
            reach
        } else {
            Reach::EVERYTHING
        };
        self.execute(effects);
        self.reconcile_voice_recording(None);
        reach
    }

    #[cfg(windows)]
    fn media_heap_state(&self) -> MediaHeapState {
        let state = &self.app.state;
        MediaHeapState {
            watching: state.voice.watching.len(),
            sharing: state.voice.sharing.is_some(),
            video_open: state.video.is_some(),
            search_open: state.search.is_some(),
            profile_open: state.profile.is_some(),
            settings_open: self.window.upgrade().is_some_and(|w| w.get_settings_open()),
            voice_phase: state.voice.phase,
        }
    }

    #[cfg(windows)]
    fn update_media_heap_release(&mut self, previous: MediaHeapState) {
        let current = self.media_heap_state();
        if current == previous {
            return;
        }
        let voice_started = current.voice_phase != previous.voice_phase
            && matches!(
                current.voice_phase,
                Phase::Joining | Phase::Connected | Phase::Reconnecting
            );
        if voice_started
            || current.watching > previous.watching
            || (current.sharing && !previous.sharing)
            || (current.video_open && !previous.video_open)
            || (current.search_open && !previous.search_open)
            || (current.profile_open && !previous.profile_open)
            || (current.settings_open && !previous.settings_open)
        {
            self.media_heap_due.stop();
            self.voice_heap_release = None;
            return;
        }
        let voice_left = current.voice_phase == Phase::Disconnected
            && matches!(
                previous.voice_phase,
                Phase::Connected | Phase::Reconnecting | Phase::Leaving
            );
        let media_stopped = current.watching < previous.watching
            || (previous.sharing && !current.sharing)
            || (previous.video_open && !current.video_open)
            || (previous.search_open && !current.search_open)
            || (previous.profile_open && !current.profile_open)
            || (previous.settings_open && !current.settings_open);
        if !voice_left && !media_stopped {
            return;
        }
        // Let WASAPI, closed stream surfaces, and closed UI panels settle
        // before freeing Skia caches and returning unused Windows heap blocks.
        let delay = Duration::from_secs(if voice_left { 3 } else { 2 });
        self.voice_heap_release = None;
        let weak_adapter = self.weak.clone();
        let weak_window = self.window.clone();
        self.media_heap_due
            .start(slint::TimerMode::SingleShot, delay, move || {
                if let Some(window) = weak_window.upgrade() {
                    window.window().purge_caches();
                    if !SURFACE_PAUSED.get() {
                        window.window().request_redraw();
                    }
                } else {
                    i_slint_renderer_skia::yapfast_let_go_of_caches();
                }
                if let Some(adapter) = weak_adapter.upgrade()
                    && let Ok(mut adapter) = adapter.try_borrow_mut()
                {
                    let runtime = adapter.runtime.clone();
                    adapter.voice_heap_release = Some(runtime.spawn(async {
                        let _ = tokio::task::spawn_blocking(|| {
                            let started = std::time::Instant::now();
                            trim();
                            tracing::debug!(
                                elapsed_us = started.elapsed().as_micros() as u64,
                                "released idle media heap"
                            );
                        })
                        .await;
                    }));
                }
            });
    }

    pub(super) fn schedule_idle_trim(&mut self, window: &YapfastWindow) {
        let weak_adapter = self.weak.clone();
        let weak_window = window.as_weak();
        self.idle_trim_due.start(
            slint::TimerMode::SingleShot,
            Duration::from_secs(4),
            move || {
                let mut active_call = false;
                if let Some(adapter) = weak_adapter.upgrade()
                    && let Ok(mut adapter) = adapter.try_borrow_mut()
                {
                    active_call = adapter.app.state.voice.active();
                    let Adapter { app, pictures, .. } = &mut *adapter;
                    app.trim_offscreen_pictures(false);
                    pictures.retain(|url, _| app.state.pictures.contains_key(url));
                    if pictures.capacity() > pictures.len().saturating_mul(2) + 64 {
                        pictures.shrink_to_fit();
                    }
                    pictures::sweep_now(false);
                    #[cfg(windows)]
                    {
                        let runtime = adapter.runtime.clone();
                        adapter.voice_heap_release = Some(runtime.spawn(async {
                            let _ = tokio::task::spawn_blocking(|| {
                                trim();
                            })
                            .await;
                        }));
                    }
                }
                if active_call {
                    return;
                }
                if let Some(window) = weak_window.upgrade() {
                    window.window().purge_caches();
                    if !SURFACE_PAUSED.get() {
                        window.window().request_redraw();
                    }
                } else {
                    i_slint_renderer_skia::yapfast_let_go_of_caches();
                }
            },
        );
    }
}

#[cfg(feature = "discord")]
fn apply_overlay_game_pids(weak_ad: std::rc::Weak<RefCell<Adapter>>, pids: Vec<u32>) {
    let apply = |ad: &mut Adapter, pids: Vec<u32>| {
        if ad.overlay_game_pids != pids {
            ad.overlay_game_pids = pids;
            let win = ad.window.upgrade();
            ad.sync_overlay_opt(win.as_ref());
        }
    };
    let Some(ad_rc) = weak_ad.upgrade() else {
        return;
    };
    if let Ok(mut ad) = ad_rc.try_borrow_mut() {
        apply(&mut ad, pids);
    } else {
        slint::Timer::single_shot(Duration::ZERO, move || {
            if let Some(ad_rc) = weak_ad.upgrade() {
                let mut ad = ad_rc.borrow_mut();
                apply(&mut ad, pids);
            }
        });
    }
}

fn save_overlay_position(
    weak_ad: std::rc::Weak<RefCell<Adapter>>,
    nx: f32,
    ny: f32,
    monitor_rect: Option<[i32; 4]>,
) {
    let nx = if nx.is_finite() {
        nx.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let ny = if ny.is_finite() {
        ny.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let persist = move |ad: &mut Adapter| {
        ad.layout.voice_overlay_x = Some(nx);
        ad.layout.voice_overlay_y = Some(ny);
        if let Some(rect) = monitor_rect {
            ad.layout.voice_overlay_monitor_rect = Some(rect);
        }
        ad.layout.write(&ad.root);
        let win = ad.window.upgrade();
        ad.sync_overlay_opt(win.as_ref());
    };
    let Some(ad_rc) = weak_ad.upgrade() else {
        return;
    };
    if let Ok(mut ad) = ad_rc.try_borrow_mut() {
        persist(&mut ad);
    } else {
        slint::Timer::single_shot(Duration::ZERO, move || {
            if let Some(ad_rc) = weak_ad.upgrade() {
                let mut ad = ad_rc.borrow_mut();
                persist(&mut ad);
            }
        });
    }
}

#[cfg(windows)]
#[derive(Clone, Copy, PartialEq, Eq)]
struct MediaHeapState {
    watching: usize,
    sharing: bool,
    video_open: bool,
    search_open: bool,
    profile_open: bool,
    settings_open: bool,
    voice_phase: Phase,
}

/// How long a layout change waits for the next before `layout.json` is
/// written, so changes that come together write the file once.
const LAYOUT_WRITE: Duration = Duration::from_millis(1000);

impl Adapter {
    /// Writes the layout once changes to it have stopped for [`LAYOUT_WRITE`]:
    /// each change starts the wait over. Dropping the adapter writes one
    /// still waiting.
    fn write_layout_soon(&mut self) {
        self.layout_dirty = true;
        let weak = self.weak.clone();
        self.layout_due
            .start(slint::TimerMode::SingleShot, LAYOUT_WRITE, move || {
                if let Some(adapter) = weak.upgrade() {
                    adapter.borrow_mut().flush_layout();
                }
            });
    }

    /// Writes a layout change still waiting, at once.
    fn flush_layout(&mut self) {
        self.layout_due.stop();
        if std::mem::take(&mut self.layout_dirty) {
            self.layout.write(&self.root);
        }
    }
}

impl Drop for Adapter {
    fn drop(&mut self) {
        self.popout.close_detached();
        self.cancel_voice_recording(None);
        self.flush_layout();
        self.updater.cancel();
        #[cfg(all(windows, not(test)))]
        if let Some(task) = self.invite_devices.take() {
            task.abort();
        }
        if let Some(task) = self.media_task.take() {
            task.abort();
        }
        self.media_controller = None;
        #[cfg(all(windows, not(test)))]
        {
            self.media_listener = None;
        }
        self.stop_backend();
    }
}

#[cfg(feature = "discord")]
pub(super) struct ActiveVoiceRecording {
    pub(super) recorder: yapfast_core::voice_recorder::VoiceRecorder,
    pub(super) room: String,
    pub(super) account: Option<String>,
    pub(super) discord_generation: u64,
    pub(super) session_id: u64,
}

struct PendingCompression {
    paths: Vec<PathBuf>,
    aside: bool,
    room_id: String,
    limit: u64,
}

fn format_mb(bytes: u64) -> String {
    let mb = bytes as f64 / (1024.0 * 1024.0);
    if i18n::is_ru() {
        format!("{mb:.1} МБ")
    } else {
        format!("{mb:.1} MB")
    }
}

pub(super) fn default_clip_base_path(root: &std::path::Path) -> PathBuf {
    let base_dir = {
        #[cfg(windows)]
        {
            std::env::var_os("USERPROFILE")
                .map(PathBuf::from)
                .map(|home| {
                    let videos = home.join("Videos");
                    if videos.is_dir() {
                        videos.join("Yapfast Clips")
                    } else {
                        home.join("Downloads").join("Yapfast Clips")
                    }
                })
        }
        #[cfg(not(windows))]
        {
            std::env::var_os("HOME").map(PathBuf::from).map(|home| {
                let videos = home.join("Videos");
                if videos.is_dir() {
                    videos.join("Yapfast Clips")
                } else {
                    home.join("Yapfast Clips")
                }
            })
        }
    }
    .unwrap_or_else(|| root.join("clips"));
    let stamp = chrono::Local::now().format("clip-%Y%m%d-%H%M%S");
    base_dir.join(stamp.to_string())
}

/// Removes orphaned `yapfast-pasted-*` temp directories left behind by earlier
/// crashed runs once they are older than 24 hours, leaving `current` untouched.
fn cleanup_orphaned_pasted_dirs(current: &std::path::Path) {
    let cutoff = std::time::Duration::from_secs(24 * 3600);
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path == current {
            continue;
        }
        let is_pasted = entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with("yapfast-pasted-"));
        if !is_pasted {
            continue;
        }
        let stale = entry
            .metadata()
            .ok()
            .filter(|meta| meta.is_dir())
            .and_then(|meta| meta.modified().ok())
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age >= cutoff);
        if stale {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
}

/// The DM calls ringing this account: those it isn't in already and hasn't locally silenced.
fn ringing(
    state: &yapfast_core::application::AppState,
) -> impl Iterator<Item = &yapfast_core::chat::ChatRoom> {
    let voice = &state.voice;
    state
        .rooms
        .iter()
        .map(std::sync::Arc::as_ref)
        .filter(|room| {
            room.incoming
                && !state.is_call_silenced(&room.id)
                && !(voice.active() && voice.room.as_ref() == Some(&room.id))
        })
}

/// Shows a DM call ringing this account in another conversation over
/// everything.
fn show_incoming(
    window: &YapfastWindow,
    state: &yapfast_core::application::AppState,
    pictures: &mut HashMap<String, slint::Image>,
    incoming_people_model: &Rc<VecModel<PersonRow>>,
) {
    // The open DM's own call answers in its panel.
    let shown = ringing(state).find(|room| state.selected.as_ref() != Some(&room.id));
    window.set_incoming_open(shown.is_some());
    if let Some(room) = shown {
        window.set_incoming_room(room.id.as_str().into());
        window.set_incoming_name(room.name.as_str().into());
        window.set_incoming_detail(
            if room.person.is_some() || room.people.is_empty() {
                i18n::tr("Incoming call", "Входящий звонок").into()
            } else if i18n::is_ru() {
                if room.people.len() == 1 {
                    format!("{} звонит", who_names(&room.people))
                } else {
                    format!("{} звонят", who_names(&room.people))
                }
            } else {
                format!("{} calling", who_is_here(&room.people))
            }
            .into(),
        );
        window.set_incoming_initial(initial(&room.name));
        window.set_incoming_tint(tint(&room.id));
        let main_avatar_url = room.avatar.as_deref().or_else(|| {
            room.people
                .iter()
                .chain(room.ringing.iter())
                .find_map(|p| p.avatar.as_deref().filter(|u| !u.is_empty()))
        });
        window.set_incoming_picture(cached_picture(pictures, state, main_avatar_url));
        let people_rows: Vec<PersonRow> = if room.person.is_none() {
            let mut seen = HashSet::new();
            let mut rows = Vec::with_capacity(room.people.len() + room.ringing.len());
            for person in &room.people {
                if !seen.insert(person.id.as_str()) {
                    continue;
                }
                rows.push(PersonRow {
                    id: person.id.as_str().into(),
                    name: person.name.as_str().into(),
                    initial: initial(&person.name),
                    tint: tint(&person.id),
                    picture: cached_picture(pictures, state, person.avatar.as_deref()),
                    connected: true,
                    ringing: false,
                    ..Default::default()
                });
            }
            for person in &room.ringing {
                if !seen.insert(person.id.as_str()) {
                    continue;
                }
                rows.push(PersonRow {
                    id: person.id.as_str().into(),
                    name: person.name.as_str().into(),
                    initial: initial(&person.name),
                    tint: tint(&person.id),
                    picture: cached_picture(pictures, state, person.avatar.as_deref()),
                    connected: false,
                    ringing: true,
                    ..Default::default()
                });
            }
            rows
        } else {
            Vec::new()
        };
        update_model(incoming_people_model, people_rows);
    } else {
        update_model(incoming_people_model, Vec::new());
    }
}

fn who_names(people: &[yapfast_core::chat::VoicePerson]) -> String {
    let names: Vec<&str> = people.iter().map(|person| person.name.as_str()).collect();
    if i18n::is_ru() {
        return match names.as_slice() {
            [one] => (*one).to_owned(),
            [first, second] => format!("{first} и {second}"),
            [first, second, third] => format!("{first}, {second} и {third}"),
            [first, second, rest @ ..] => format!("{first}, {second} и ещё {}", rest.len()),
            [] => String::new(),
        };
    }
    match names.as_slice() {
        [one] => (*one).to_owned(),
        [first, second] => format!("{first} and {second}"),
        [first, second, third] => format!("{first}, {second} and {third}"),
        [first, second, rest @ ..] => format!("{first}, {second} and {} others", rest.len()),
        [] => String::new(),
    }
}

fn who_is_here(people: &[yapfast_core::chat::VoicePerson]) -> String {
    let names = who_names(people);
    if i18n::is_ru() {
        return names;
    }
    match people.len() {
        0 => names,
        1 => format!("{names} is"),
        _ => format!("{names} are"),
    }
}

fn mention_badge(room: &yapfast_core::chat::ChatRoom) -> SharedString {
    count_badge(room.mentions)
}

/// A count as a badge shows it: nothing for none, and at most "99+".
fn count_badge(count: u64) -> SharedString {
    match count {
        0 => SharedString::default(),
        count if count > 99 => "99+".into(),
        count => count.to_string().into(),
    }
}

/// Avatar tints: mid tones that keep a white initial legible.
const TINTS: [(u8, u8, u8); 8] = [
    (0xc2, 0x55, 0x4d),
    (0xb8, 0x6e, 0x22),
    (0x3a, 0x93, 0x57),
    (0x2b, 0x8a, 0x98),
    (0x4a, 0x74, 0xc9),
    (0x7a, 0x5f, 0xc9),
    (0xb3, 0x4f, 0x8c),
    (0x64, 0x6b, 0x7a),
];

/// The same name always gets the same tint. People are keyed by display name,
/// which is all a reply quote carries, so a quote matches its author's avatar.
fn tint(key: &str) -> slint::Color {
    let hash = key
        .to_lowercase()
        .bytes()
        .fold(0x811c_9dc5_u32, |hash, byte| {
            (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
        });
    // FNV-1a mixes its high bits far better than its low ones.
    let (red, green, blue) = TINTS[(hash >> 20) as usize % TINTS.len()];
    slint::Color::from_rgb_u8(red, green, blue)
}

fn display_part(name: &str) -> &str {
    name.strip_prefix('@')
        .and_then(|rest| rest.split_once(':'))
        .map_or(name, |(local, _)| local)
}

/// A server icon shows the first letter of up to three words, as in "Co-op crew" → "CC", in capitals like Discord.
fn initials(name: &str) -> SharedString {
    let mut words = name
        .split_whitespace()
        .filter_map(|word| word.chars().next());
    let mut text: String = words
        .next()
        .map(|first| first.to_uppercase().collect())
        .unwrap_or_else(|| "?".into());
    text.extend(words.take(2).flat_map(char::to_uppercase));
    text.into()
}

use yapfast_core::chat::file_size;

/// An attachment's place in a message, the attachment, and its preview once
/// it has arrived.
type Preview<'a> = (
    usize,
    &'a yapfast_core::chat::Attachment,
    Option<&'a Arc<Picture>>,
);

/// The size Discord shows stickers at, as their pictures are made.
const STICKER_SIZE: i32 = 160;

/// The line under a Discord DM in the list: the person's custom status or
/// what they're doing on one line, or a group's size; and the address of the
/// picture of the status's custom emoji.
fn dm_detail(room: &yapfast_core::chat::ChatRoom) -> (SharedString, SharedString) {
    if !room.direct || room.network != Network::Discord {
        return Default::default();
    }
    if room.person.is_none() {
        return (
            format!("{} members", room.members).into(),
            SharedString::default(),
        );
    }
    activity_line(room.activity.as_deref())
}

/// A count with its noun, such as "1 member" or "12 members".
fn count_of(count: u64, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

/// `count` with its thousands marked, as Discord writes "3,999".
fn grouped(count: u64) -> String {
    let digits = count.to_string();
    let mut grouped = String::with_capacity(digits.len() + digits.len() / 3);
    for (at, digit) in digits.char_indices() {
        if at > 0 && (digits.len() - at).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    grouped
}

/// A status on one line, as Discord shows it under a name; the profile keeps
/// its own line breaks.
fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// How the UI names a presence; empty when there's none.
/// `new`, unless it has the same rows as `old`, which then stays. Slint tells
/// lists apart by identity, so a row or profile holding an equal but new list
/// would count as changed and be laid out again, losing its hover and focus.
fn same_list<T: Clone + PartialEq + 'static>(old: &ModelRc<T>, new: ModelRc<T>) -> ModelRc<T> {
    let equal = old.row_count() == new.row_count() && old.iter().eq(new.iter());
    if equal { old.clone() } else { new }
}

/// Keeps a list showing the same rows, by `key`, in the same order, and
/// updates changed rows in place so virtualized `ListView` scroll positions stay put.
fn same_rows<T: Clone + PartialEq + 'static, K: PartialEq>(
    old: &ModelRc<T>,
    new: ModelRc<T>,
    key: impl Fn(&T) -> K,
) -> ModelRc<T> {
    let same = old.row_count() == new.row_count()
        && old
            .iter()
            .zip(new.iter())
            .all(|(old, new)| key(&old) == key(&new));
    if !same {
        return new;
    }
    for (index, row) in new.iter().enumerate() {
        if old.row_data(index).as_ref() != Some(&row) {
            old.set_row_data(index, row);
        }
    }
    old.clone()
}

/// The width role chips fill in the profile card and the full profile: the
/// cards' widths less their padding.
const PROFILE_CARD_WIDTH: f32 = 300. - 2. * 16.;
const PROFILE_LARGE_WIDTH: f32 = 600. - 2. * 24.;

/// How many emoji the composer suggests for a `:name` word.
const EMOJI_SUGGESTIONS: usize = 10;

/// The link that shows a blocked message, followed by its item.
const BLOCKED_LINK: &str = "yapfast:blocked/";

fn initial(text: &str) -> SharedString {
    text.chars()
        .next()
        .unwrap_or('?')
        .to_uppercase()
        .to_string()
        .into()
}

/// WebRTC names its default entry "default: Device"; show it as "Default (Device)".
/// How a PulseAudio device list's default entry's id starts: the default
/// device's name, as WebRTC lists it, after `default: `.
const DEFAULT_DEVICE: &str = "name:default: ";

fn device_label(name: &str) -> SharedString {
    match name.strip_prefix("default: ") {
        Some(device) => format!("Default ({device})").into(),
        None => name.into(),
    }
}

/// A device picker's rows, and the chosen one's index. Without a choice,
/// voice uses WebRTC's default device, which it lists first. A chosen device
/// that isn't connected, such as Bluetooth headphones that went away, shows
/// last as not connected, by the name it was last listed with, rather than
/// as no device or as another one. `names` keeps those names. The default
/// entry's id names the device that was the default, and the default it
/// plays on may have changed since, so it stays the default entry.
fn device_rows(
    devices: &[voice::Device],
    chosen: Option<&str>,
    names: &mut HashMap<String, SharedString>,
) -> (Vec<SharedString>, i32) {
    let mut rows: Vec<SharedString> = devices
        .iter()
        .map(|device| device_label(&device.name))
        .collect();
    for (device, row) in devices.iter().zip(&rows) {
        if names.get(&device.id) != Some(row) {
            names.insert(device.id.clone(), row.clone());
        }
    }
    let index = match chosen {
        None => (!devices.is_empty()).then_some(0),
        Some(chosen) => Some(
            devices
                .iter()
                .position(|device| device.id == chosen)
                .or_else(|| {
                    let default = |id: &str| id.starts_with(DEFAULT_DEVICE);
                    default(chosen)
                        .then(|| devices.iter().position(|device| default(&device.id)))
                        .flatten()
                })
                .unwrap_or_else(|| {
                    let name = names
                        .get(chosen)
                        .cloned()
                        .or_else(|| chosen.strip_prefix(voice::NAMED).map(device_label))
                        .unwrap_or_else(|| "Chosen device".into());
                    rows.push(format!("{name} (not connected)").into());
                    rows.len() - 1
                }),
        ),
    };
    let index = index
        .and_then(|index| i32::try_from(index).ok())
        .unwrap_or(-1);
    (rows, index)
}

/// Repaints the popup on top and the shadow around it, telling Slint they're
/// dirty: it repaints the regions it is told of otherwise, which a popup's
/// contents moving or resizing leaves short of the shadow they draw outside
/// it. A popup in a window of its own repaints the window whole.
fn repaint_popup(window: &YapfastWindow) {
    use i_slint_core::lengths::{LogicalPoint, LogicalRect, LogicalSize};
    use i_slint_core::window::{PopupWindowLocation, WindowInner};
    /// How far a popup's shadow reaches past it: its 24px blur and 8px drop.
    const SHADOW: f32 = 32.;
    let native = window.window();
    let inner = WindowInner::from_pub(native);
    let size = native.size().to_logical(native.scale_factor());
    let whole = LogicalRect::new(
        LogicalPoint::new(0., 0.),
        LogicalSize::new(size.width, size.height),
    );
    let dirty = inner
        .active_popups()
        .last()
        .and_then(|popup| match &popup.location {
            PopupWindowLocation::ChildWindow(place) => {
                let geometry = i_slint_core::item_tree::ItemTreeRc::borrow_pin(&popup.component)
                    .as_ref()
                    .item_geometry(0);
                Some(LogicalRect::new(*place, geometry.size).inflate(SHADOW, SHADOW))
            }
            PopupWindowLocation::TopLevel(_) => None,
        })
        .and_then(|popup| popup.intersection(&whole))
        .unwrap_or(whole);
    inner
        .window_adapter()
        .renderer()
        .mark_dirty_region(i_slint_core::partial_renderer::DirtyRegion::from(dirty));
    native.request_redraw();
}

fn update_model<T: Clone + PartialEq + 'static>(model: &VecModel<T>, rows: Vec<T>) {
    let common = model.row_count().min(rows.len());
    for (index, row) in rows.iter().take(common).enumerate() {
        if model.row_data(index).as_ref() != Some(row) {
            model.set_row_data(index, row.clone());
        }
    }
    while model.row_count() > rows.len() {
        model.remove(model.row_count() - 1);
    }
    for row in rows.into_iter().skip(common) {
        model.push(row);
    }
}

/// Shows `rows` on the model's rows as on slots, each named by its key: a row
/// that a slot already shows stays in it, and is set only where it changed; one
/// new takes the slot of one gone. `slots` names the key each slot shows. So a
/// grid given the tiles in sight sets the slots of those that scrolled in, and
/// its elements stay, where a model shifted along would set every row, and a
/// list view would make the new ones and drop the old.
fn update_model_by_slot<K: Copy + Eq + std::hash::Hash, T: Clone + PartialEq + 'static>(
    model: &VecModel<T>,
    slots: &mut Vec<K>,
    rows: Vec<(K, T)>,
) {
    // A model set apart from the slots, as one emptied, starts them over.
    if slots.len() != model.row_count() {
        slots.clear();
        model.set_vec(Vec::new());
    }
    let wanted: HashMap<K, usize> = rows
        .iter()
        .enumerate()
        .map(|(index, (key, _))| (*key, index))
        .collect();
    let mut placed = vec![false; rows.len()];
    let mut free = Vec::new();
    for (slot, key) in slots.iter().enumerate() {
        match wanted.get(key) {
            Some(&index) if !placed[index] => {
                placed[index] = true;
                if model.row_data(slot).as_ref() != Some(&rows[index].1) {
                    model.set_row_data(slot, rows[index].1.clone());
                }
            }
            _ => free.push(slot),
        }
    }
    let mut free = free.into_iter();
    for ((key, row), placed) in rows.into_iter().zip(placed) {
        if placed {
            continue;
        }
        if let Some(slot) = free.next() {
            slots[slot] = key;
            model.set_row_data(slot, row);
        } else {
            slots.push(key);
            model.push(row);
        }
    }
    // Slots left over go from the end, the last ones moving into those left
    // empty before them.
    let mut left: std::collections::VecDeque<usize> = free.collect();
    while let Some(&hole) = left.front() {
        let last = slots.len() - 1;
        if left.back() == Some(&last) {
            left.pop_back();
        } else {
            slots[hole] = slots[last];
            if let Some(row) = model.row_data(last) {
                model.set_row_data(hole, row);
            }
            left.pop_front();
        }
        slots.pop();
        model.remove(last);
    }
}

/// Updates a list of rows that have ids, keeping each row in its place:
/// rows that came or went before or after the rest are inserted or removed,
/// so loading older messages above leaves the rows below untouched, and the
/// rest are set only where they changed.
fn update_model_by_id<T: Clone + PartialEq + 'static>(
    model: &VecModel<T>,
    rows: Vec<T>,
    id: impl Fn(&T) -> SharedString,
) {
    let shown: Vec<SharedString> = model.iter().map(|row| id(&row)).collect();
    let same = |old: usize, new: usize| shown[old] == id(&rows[new]);
    let common = shown.len().min(rows.len());
    let before = (0..common).take_while(|&index| same(index, index)).count();
    let after = (0..common - before)
        .take_while(|&back| same(shown.len() - 1 - back, rows.len() - 1 - back))
        .count();
    for _ in before..shown.len() - after {
        model.remove(before);
    }
    let added = rows.len() - after;
    for (index, row) in rows.into_iter().enumerate() {
        if (before..added).contains(&index) {
            model.insert(index, row);
        } else if model.row_data(index).as_ref() != Some(&row) {
            model.set_row_data(index, row);
        }
    }
}

/// Whether `sound` should play given the current voice state. Muting or
/// deafening in a call only silences live voice/stream audio — call events
/// (join/leave, streams, viewers), toggles, and notifications keep playing.
fn should_play_sound(_voice: &voice::State, _sound: Sound) -> bool {
    true
}

/// Resolves the initial UI language deterministically: an explicitly saved preference
/// always wins; otherwise a Russian Windows UI locale selects Russian and any other
/// or unavailable locale falls back to English.
pub(super) fn resolve_initial_language(
    saved: Option<&str>,
    system_locale: Option<&str>,
) -> clock::Language {
    if let Some(pref) = saved.map(str::trim).filter(|s| !s.is_empty()) {
        return if pref.eq_ignore_ascii_case("ru") || pref.to_ascii_lowercase().starts_with("ru-") {
            clock::Language::Russian
        } else {
            clock::Language::English
        };
    }
    if let Some(sys) = system_locale {
        let lower = sys.trim().to_ascii_lowercase();
        if lower == "ru" || lower.starts_with("ru-") || lower.starts_with("ru_") {
            return clock::Language::Russian;
        }
    }
    clock::Language::English
}

/// Queries the Windows UI language once per process (cached in `OnceLock` so zero
/// repeated Win32 calls happen on refresh).
fn detect_system_locale_once() -> Option<&'static str> {
    static LOCALE: std::sync::OnceLock<Option<&'static str>> = std::sync::OnceLock::new();
    *LOCALE.get_or_init(|| {
        #[cfg(test)]
        {
            None
        }
        #[cfg(all(windows, not(test)))]
        {
            // SAFETY: Win32 `GetUserDefaultUILanguage` takes no pointers and returns a LANGID.
            #[link(name = "kernel32")]
            unsafe extern "system" {
                fn GetUserDefaultUILanguage() -> u16;
            }
            let lang_id = unsafe { GetUserDefaultUILanguage() };
            let primary = lang_id & 0x03ff;
            // LANG_RUSSIAN = 0x19
            if primary == 0x19 {
                return Some("ru");
            }
            Some("en")
        }
        #[cfg(all(not(windows), not(test)))]
        {
            None
        }
    })
}

fn preserve_unassigned(root: &std::path::Path, records: &serde_json::Value) -> std::io::Result<()> {
    use std::io::Write;
    let dir = root.join("bookmarks");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("unassigned.json");
    let bytes = serde_json::to_vec(records)?;
    if !path.try_exists()? {
        let mut temp = tempfile::NamedTempFile::new_in(&dir)?;
        temp.write_all(&bytes)?;
        temp.as_file().sync_all()?;
        temp.persist_noclobber(&path).map_err(|e| e.error)?;
    }
    if std::fs::read(path)? != bytes {
        return Err(std::io::ErrorKind::AlreadyExists.into());
    }
    Ok(())
}

fn bookmark_file_path(root: &std::path::Path, key: &str) -> PathBuf {
    // Preserve canonical Discord snowflake paths. Hex is injective even on NTFS.
    let name = if key
        .strip_prefix("discord-")
        .is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
    {
        key.to_owned()
    } else {
        use std::fmt::Write;
        let mut name = String::from("id-");
        for byte in key.bytes() {
            let _ = write!(name, "{byte:02x}");
        }
        name
    };
    root.join("bookmarks").join(format!("{name}.json"))
}

fn read_account_bookmarks(
    root: &std::path::Path,
    key: &str,
) -> std::io::Result<Vec<SavedBookmark>> {
    match std::fs::read(bookmark_file_path(root, key)) {
        Ok(data) => {
            serde_json::from_slice(&data).map_err(|_| std::io::ErrorKind::InvalidData.into())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

fn write_account_bookmarks_atomic(
    root: &std::path::Path,
    account_key: &str,
    bookmarks: &[SavedBookmark],
) -> std::io::Result<()> {
    let dir = root.join("bookmarks");
    std::fs::create_dir_all(&dir)?;
    let target = bookmark_file_path(root, account_key);
    let mut temp = tempfile::NamedTempFile::new_in(&dir)?;
    let bytes = serde_json::to_vec_pretty(bookmarks).map_err(std::io::Error::other)?;
    use std::io::Write;
    temp.write_all(&bytes)?;
    temp.as_file().sync_all()?;
    temp.persist(&target).map(|_| ()).map_err(|e| e.error)
}

impl Adapter {
    fn active_account_key(&self) -> Option<String> {
        if self.app.state.switching_account {
            return None;
        }
        if let Some(id) = self
            .app
            .state
            .discord_user
            .as_deref()
            .filter(|s| !s.is_empty())
        {
            return Some(format!("discord-{id}"));
        }
        self.app
            .state
            .account
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(|id| format!("matrix-{id}"))
    }

    fn sync_privacy_session(&mut self, window: &YapfastWindow) {
        let generation = self.app.discord_generation();
        let current = self
            .app
            .state
            .discord_user
            .as_deref()
            .filter(|s| !s.is_empty() && !self.app.state.switching_account);
        if self
            .translation_session
            .as_ref()
            .map(|(user, g)| (user.as_str(), *g))
            == current.map(|user| (user, generation))
        {
            return;
        }
        self.translation_session = current.map(|user| (user.to_owned(), generation));
        self.pending_auto_translate_room = None;
        window.set_translate_consent_open(false);
        self.account_bookmarks.clear();
        self.account_bookmarks_key = None;
        self.bookmarks_unreadable = false;
        update_model(&self.models.inbox_bookmarks, Vec::new());
        let saved = current.and_then(|id| self.layout.translation_grants.get(id));
        let allowed = saved.is_some();
        self.layout.translator_external_consent = allowed;
        window.set_translator_consented(allowed);
        self.layout.auto_translate_rooms = saved.cloned().unwrap_or_default();
        self.app
            .dispatch(Action::SetAutoTranslationConsent(allowed));
        self.app.dispatch(Action::SetAutoTranslateRooms(
            self.layout.auto_translate_rooms.iter().cloned().collect(),
        ));
    }

    fn persist_translation_rooms(&mut self) {
        if let Some((id, _)) = &self.translation_session {
            if self.layout.translator_external_consent {
                self.layout.auto_translate_rooms = self
                    .app
                    .state
                    .auto_translate_rooms
                    .iter()
                    .cloned()
                    .collect();
                self.layout
                    .translation_grants
                    .insert(id.clone(), self.layout.auto_translate_rooms.clone());
            } else {
                self.layout.auto_translate_rooms.clear();
                self.layout.translation_grants.remove(id);
            }
            self.layout.write(&self.root);
        }
    }

    pub(super) fn sync_account_bookmarks(&mut self) {
        let key = self.active_account_key();
        if key == self.account_bookmarks_key {
            return;
        }
        self.account_bookmarks.clear();
        self.bookmarks_unreadable = false;
        self.account_bookmarks_key = key;
        if let Some(key) = &self.account_bookmarks_key {
            match read_account_bookmarks(&self.root, key) {
                Ok(items) => self.account_bookmarks = items,
                Err(err) => {
                    self.bookmarks_unreadable = true;
                    tracing::warn!(kind=?err.kind(),"bookmark store unavailable; writes blocked");
                    self.app.state.notice = Some(
                        i18n::tr(
                            "Could not read bookmarks. The file was left unchanged.",
                            "Не удалось прочитать закладки. Файл не изменён.",
                        )
                        .into(),
                    );
                }
            }
        }
    }

    pub(super) fn active_bookmarks(&self) -> &[SavedBookmark] {
        if self.account_bookmarks_key.is_some()
            && self.account_bookmarks_key == self.active_account_key()
        {
            &self.account_bookmarks
        } else {
            &[]
        }
    }

    fn commit_bookmarks(&mut self, window: &YapfastWindow, items: Vec<SavedBookmark>) {
        if let Some(key) = self.active_account_key()
            && Some(&key) == self.account_bookmarks_key.as_ref()
            && !self.bookmarks_unreadable
            && read_account_bookmarks(&self.root, &key)
                .is_ok_and(|old| old == self.account_bookmarks)
            && write_account_bookmarks_atomic(&self.root, &key, &items).is_ok()
        {
            self.account_bookmarks = items;
        } else {
            self.show_local_notice(
                window,
                i18n::tr(
                    "Could not save bookmarks. Check the account and file access.",
                    "Не удалось сохранить закладки. Проверьте аккаунт и доступ к файлу.",
                )
                .into(),
                5,
            );
        }
    }
}

pub(super) fn music_player_index(pref: Option<&str>) -> i32 {
    match pref.and_then(yapfast_core::activity::windows_smtc::normalize_preferred_player) {
        Some("SoundCloud") => 1,
        Some("Spotify") => 2,
        Some("Apple Music") => 3,
        Some("YouTube Music") => 4,
        Some("Yandex Music") => 5,
        _ => 0,
    }
}

pub(super) fn music_player_from_index(idx: i32) -> Option<String> {
    match idx {
        1 => Some("SoundCloud".to_owned()),
        2 => Some("Spotify".to_owned()),
        3 => Some("Apple Music".to_owned()),
        4 => Some("YouTube Music".to_owned()),
        5 => Some("Yandex Music".to_owned()),
        _ => None,
    }
}

#[cfg(test)]
mod tests;
