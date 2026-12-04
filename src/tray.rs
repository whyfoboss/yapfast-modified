//! Yapfast's icon in the system tray, which keeps Yapfast running with its window
//! closed: a StatusNotifierItem on Linux, on the session bus Yapfast is given,
//! and a notification-area icon on Windows. Clicking it opens the window; its
//! menu opens Yapfast, leaves a call and quits.

use std::cell::Cell;

/// What the tray asks for, or says. Each runs on Slint's event loop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Choice {
    Open,
    Disconnect,
    Quit,
    /// A tray came or went, which decides what closing the window does.
    Available,
}

/// What the icon and its menu show.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Shown {
    /// A mention or a DM waits unread: the icon has a dot.
    pub unread: bool,
    /// In a call: the menu offers Disconnect.
    pub call: bool,
}

pub struct Tray {
    platform: platform::Tray,
    shown: Cell<Shown>,
}

impl Tray {
    /// Puts Yapfast's icon in the tray. `chosen` runs on Slint's event loop with
    /// what the person picked. `None` where there's no tray to use.
    pub fn start(chosen: fn(Choice)) -> Option<Self> {
        let platform = platform::Tray::start(chosen)?;
        Some(Self {
            platform,
            shown: Cell::new(Shown::default()),
        })
    }

    /// Whether a tray shows the icon now, so the window can close into it.
    pub fn available(&self) -> bool {
        self.platform.available()
    }

    /// Shows the unread dot and the call's Disconnect, telling the tray only
    /// when they change.
    pub fn show(&self, shown: Shown) {
        if self.shown.replace(shown) != shown {
            self.platform.show(shown);
        }
    }
}

/// Yapfast's logo in Yap's marigold, `size` pixels square, with a red dot for
/// unread messages cut into its corner.
#[cfg(test)]
fn logo(size: u32, unread: bool) -> Option<slint::SharedPixelBuffer<slint::Rgba8Pixel>> {
    logo_in_colours(size, unread, 0xffbf47, 0x1d1607)
}

fn logo_in_colours(
    size: u32,
    unread: bool,
    accent: u32,
    foreground: u32,
) -> Option<slint::SharedPixelBuffer<slint::Rgba8Pixel>> {
    let accent = format!("#{:06x}", accent & 0xffffff);
    let foreground = format!("#{:06x}", foreground & 0xffffff);
    let mask = if unread {
        r#" mask="url(#unread)""#
    } else {
        ""
    };
    let body = format!(
        r#"<g{mask}><path fill="{accent}" stroke="{accent}" stroke-width="3" stroke-linejoin="round" d="M50,14 L58,27 L73,19 L72,35 L88,38 L77,50 L87,62 L71,64 L69,78 L56,71 L38,88 L40,71 L26,74 L30,60 L14,52 L27,43 L18,29 L35,31 L37,17 Z" /><circle cx="38" cy="51" r="5" fill="{foreground}" /><circle cx="51" cy="51" r="5" fill="{foreground}" /><circle cx="64" cy="51" r="5" fill="{foreground}" /></g>"#
    );
    let svg = if unread {
        format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="{size}" height="{size}" viewBox="12 12 78 78"><mask id="unread"><rect x="0" y="0" width="100" height="100" fill="#fff" /><circle cx="74" cy="26" r="20" fill="#000" /></mask>{body}<circle cx="74" cy="26" r="14" fill="#f0545e" /></svg>"##
        )
    } else {
        format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="{size}" height="{size}" viewBox="12 12 78 78">{body}</svg>"#
        )
    };
    slint::Image::load_from_svg_data(svg.as_bytes())
        .ok()?
        .to_rgba8()
}

#[cfg(any(target_os = "linux", windows, test))]
fn logo_rgba(
    size: u32,
    unread: bool,
    accent: u32,
    foreground: u32,
) -> Option<slint::SharedPixelBuffer<slint::Rgba8Pixel>> {
    logo_in_colours(size, unread, accent, foreground)
}

#[cfg(any(target_os = "linux", windows, test))]
fn source_pixels(
    size: u32,
    unread: bool,
    source: &crate::icon::IconSource,
) -> Option<slint::SharedPixelBuffer<slint::Rgba8Pixel>> {
    match source {
        crate::icon::IconSource::Logo { accent, foreground } => {
            logo_rgba(size, unread, *accent, *foreground)
        }
        crate::icon::IconSource::Custom { .. } => {
            let mut rgba = crate::icon::render_source_rgba(size, source)?;
            if unread {
                rgba = crate::icon::compose_tray_unread_dot(&rgba, size);
            }
            let mut buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(size, size);
            if rgba.len() == buf.as_bytes().len() {
                buf.make_mut_bytes().copy_from_slice(&rgba);
            }
            Some(buf)
        }
    }
}

/// Applies a resolved `IconSource` to the tray icon across platforms.
pub fn set_icon_source(source: crate::icon::IconSource) {
    #[cfg(windows)]
    windows::set_icon_source(source);
    #[cfg(target_os = "linux")]
    linux::set_icon_source(source);
    #[cfg(not(any(windows, target_os = "linux")))]
    let _ = source;
}

/// Applies theme accent/foreground colours as a logo tray icon.
#[allow(dead_code)]
pub fn set_icon_theme(accent: slint::Color, foreground: slint::Color) {
    set_icon_source(crate::icon::IconSource::from_colors(accent, foreground));
}

#[cfg(target_os = "linux")]
use linux as platform;
#[cfg(not(any(target_os = "linux", windows)))]
use none as platform;
#[cfg(windows)]
use windows as platform;

#[cfg(target_os = "linux")]
mod linux {
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    };

    use ksni::{MenuItem, menu::StandardItem};

    use super::{Choice, Shown};

    /// The tray's sizes of the icon; the tray scales the nearest.
    const SIZES: [u32; 2] = [32, 64];

    enum Update {
        Shown(Shown),
        Icons([Vec<ksni::Icon>; 2]),
    }

    struct LinuxState {
        source: crate::icon::IconSource,
        updates: Option<mpsc::Sender<Update>>,
    }

    static LINUX_STATE: Mutex<Option<LinuxState>> = Mutex::new(None);

    fn build_icons(source: &crate::icon::IconSource) -> [Vec<ksni::Icon>; 2] {
        let make = |unread| {
            SIZES
                .iter()
                .filter_map(|&size| super::source_pixels(size, unread, source))
                .map(|pixels| ksni::Icon {
                    width: pixels.width() as i32,
                    height: pixels.height() as i32,
                    // ARGB, in network byte order.
                    data: pixels
                        .as_slice()
                        .iter()
                        .flat_map(|pixel| [pixel.a, pixel.r, pixel.g, pixel.b])
                        .collect(),
                })
                .collect()
        };
        [make(false), make(true)]
    }

    pub fn set_icon_source(source: crate::icon::IconSource) {
        let sender = {
            let mut guard = LINUX_STATE
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let state = guard.get_or_insert_with(|| LinuxState {
                source: source.clone(),
                updates: None,
            });
            state.source = source.clone();
            state.updates.clone()
        };
        if let Some(tx) = sender {
            let _ = tx.send(Update::Icons(build_icons(&source)));
        }
    }

    pub struct Tray {
        updates: mpsc::Sender<Update>,
        /// Registered with a running StatusNotifierWatcher.
        online: Arc<AtomicBool>,
    }

    impl Tray {
        pub fn start(chosen: fn(Choice)) -> Option<Self> {
            let source = {
                let guard = LINUX_STATE
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                guard
                    .as_ref()
                    .map(|state| state.source.clone())
                    .unwrap_or_default()
            };
            let online = Arc::new(AtomicBool::new(false));
            let item = Item {
                shown: Shown::default(),
                icons: build_icons(&source),
                chosen,
                online: online.clone(),
            };
            let (updates, rx) = mpsc::channel();
            {
                let mut guard = LINUX_STATE
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let state = guard.get_or_insert_with(|| LinuxState {
                    source,
                    updates: None,
                });
                state.updates = Some(updates.clone());
            }
            // Registering waits on the bus, and so does each update.
            let started = std::thread::Builder::new()
                .name("yapfast-tray".into())
                .spawn(move || run(item, rx));
            if let Err(error) = started {
                tracing::warn!(%error, "could not start the tray icon");
                return None;
            }
            Some(Self { updates, online })
        }

        pub fn available(&self) -> bool {
            self.online.load(Ordering::Relaxed)
        }

        pub fn show(&self, shown: Shown) {
            let _ = self.updates.send(Update::Shown(shown));
        }
    }

    fn run(item: Item, updates: mpsc::Receiver<Update>) {
        use ksni::blocking::TrayMethods;
        let online = item.online.clone();
        let chosen = item.chosen;
        // Until registering says otherwise; it reports a missing watcher.
        online.store(true, Ordering::Relaxed);
        // A tray that starts after Yapfast, or comes back, still gets the icon.
        let handle = match item.assume_sni_available(true).spawn() {
            Ok(handle) => handle,
            Err(error) => {
                online.store(false, Ordering::Relaxed);
                tracing::info!(%error, "no tray icon; closing the window quits Yapfast");
                return;
            }
        };
        if online.load(Ordering::Relaxed) {
            tracing::info!("tray icon shown");
            choose(chosen, Choice::Available);
        }
        for update in updates {
            match update {
                Update::Shown(shown) => {
                    handle.update(|item| item.shown = shown);
                }
                Update::Icons(icons) => {
                    handle.update(|item| item.icons = icons);
                }
            }
        }
        handle.shutdown().wait();
    }

    struct Item {
        shown: Shown,
        /// The icon without the unread dot, and with it.
        icons: [Vec<ksni::Icon>; 2],
        chosen: fn(Choice),
        online: Arc<AtomicBool>,
    }

    fn choose(chosen: fn(Choice), choice: Choice) {
        let _ = slint::invoke_from_event_loop(move || chosen(choice));
    }

    impl ksni::Tray for Item {
        fn id(&self) -> String {
            "yapfast".into()
        }

        fn title(&self) -> String {
            "Yapfast".into()
        }

        fn category(&self) -> ksni::Category {
            ksni::Category::Communications
        }

        fn icon_pixmap(&self) -> Vec<ksni::Icon> {
            self.icons[usize::from(self.shown.unread)].clone()
        }

        fn tool_tip(&self) -> ksni::ToolTip {
            ksni::ToolTip {
                title: "Yapfast".into(),
                description: if self.shown.unread {
                    yapfast_core::clock::tr("Unread messages", "Непрочитанные сообщения").into()
                } else {
                    String::new()
                },
                ..Default::default()
            }
        }

        fn activate(&mut self, _x: i32, _y: i32) {
            choose(self.chosen, Choice::Open);
        }

        fn menu(&self) -> Vec<MenuItem<Self>> {
            let item = |label: &str, choice| {
                StandardItem {
                    label: label.into(),
                    activate: Box::new(move |item: &mut Self| choose(item.chosen, choice)),
                    ..Default::default()
                }
                .into()
            };
            let mut menu = vec![item(
                yapfast_core::clock::tr("Open Yapfast", "Открыть Yapfast"),
                Choice::Open,
            )];
            if self.shown.call {
                menu.push(item(
                    yapfast_core::clock::tr("Disconnect", "Отключиться"),
                    Choice::Disconnect,
                ));
            }
            menu.push(MenuItem::Separator);
            menu.push(item(yapfast_core::clock::tr("Quit", "Выйти"), Choice::Quit));
            menu
        }

        fn watcher_online(&self) {
            tracing::info!("tray icon shown");
            self.online.store(true, Ordering::Relaxed);
            choose(self.chosen, Choice::Available);
        }

        fn watcher_offline(&self, reason: ksni::OfflineReason) -> bool {
            tracing::info!(?reason, "no tray to show the icon");
            self.online.store(false, Ordering::Relaxed);
            choose(self.chosen, Choice::Available);
            // Wait for it to come back.
            true
        }
    }
}

#[cfg(windows)]
mod windows {
    use std::cell::{Cell, RefCell};

    use windows_sys::{
        Win32::{
            Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM},
            System::LibraryLoader::GetModuleHandleW,
            UI::{
                Shell::{
                    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY,
                    NOTIFY_ICON_MESSAGE, NOTIFYICONDATAW, Shell_NotifyIconW,
                },
                WindowsAndMessaging::{
                    AppendMenuW, CreateIcon, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
                    DestroyIcon, DestroyMenu, DestroyWindow, GetCursorPos, GetSystemMetrics, HICON,
                    MF_SEPARATOR, MF_STRING, PostMessageW, RegisterClassW, RegisterWindowMessageW,
                    SM_CXSMICON, SetForegroundWindow, SetMenuDefaultItem, TPM_NONOTIFY,
                    TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenu, WM_APP, WM_CONTEXTMENU,
                    WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP, WM_USER, WNDCLASSW, WS_OVERLAPPED,
                },
            },
        },
        w,
    };

    use super::{Choice, Shown};

    /// The message the icon sends the hidden window with what happened to it.
    const ICON_MESSAGE: u32 = WM_APP + 1;
    /// Keyboard selection, which the shell sends as `NIN_SELECT` and `NIN_KEYSELECT`.
    const NIN_SELECT: u32 = WM_USER;
    const NIN_KEYSELECT: u32 = WM_USER + 1;
    const OPEN: usize = 1;
    const DISCONNECT: usize = 2;
    const QUIT: usize = 3;

    thread_local! {
        /// What the hidden window's procedure needs: the tray runs on the UI
        /// thread, whose message loop winit runs.
        static ICON: RefCell<Option<Icon>> = const { RefCell::new(None) };
        static TASKBAR_CREATED: Cell<u32> = const { Cell::new(0) };
        static SOURCE: RefCell<crate::icon::IconSource> = RefCell::new(crate::icon::IconSource::default());
    }

    pub fn set_icon_source(source: crate::icon::IconSource) {
        let changed = SOURCE.with_borrow_mut(|slot| {
            if *slot == source {
                false
            } else {
                *slot = source;
                true
            }
        });
        if !changed {
            return;
        }
        let size = unsafe { GetSystemMetrics(SM_CXSMICON) }.clamp(16, 256) as u32;
        if !ICON.with_borrow(|slot| slot.is_some()) {
            return;
        }
        let icons = [icon(size, false), icon(size, true)];
        if icons.iter().any(|icon| icon.is_null()) {
            for icon in icons {
                if !icon.is_null() {
                    unsafe { DestroyIcon(icon) };
                }
            }
            return;
        }
        let mut data = ICON.with_borrow_mut(|slot| {
            let current = slot.as_mut().expect("tray exists");
            let previous = std::mem::replace(&mut current.icons, icons);
            current.data.hIcon = current.icons[usize::from(current.shown.unread)];
            (current.data, previous)
        });
        data.0.uFlags = NIF_ICON;
        notify(NIM_MODIFY, &data.0);
        for icon in data.1 {
            unsafe { DestroyIcon(icon) };
        }
    }

    struct Icon {
        data: NOTIFYICONDATAW,
        /// The notification area shows it.
        added: bool,
        /// Without the unread dot, and with it.
        icons: [HICON; 2],
        shown: Shown,
        chosen: fn(Choice),
    }

    pub struct Tray {
        window: HWND,
    }

    impl Tray {
        pub fn start(chosen: fn(Choice)) -> Option<Self> {
            // SAFETY: plain Win32 calls on the UI thread; every pointer passed
            // lives across the call, and the window and icons are released in
            // `drop`.
            unsafe {
                let instance = GetModuleHandleW(std::ptr::null());
                let class = WNDCLASSW {
                    lpfnWndProc: Some(procedure),
                    hInstance: instance,
                    lpszClassName: w!("YapfastTray"),
                    ..std::mem::zeroed()
                };
                RegisterClassW(&class);
                // A hidden top-level window rather than a message-only one,
                // which wouldn't hear that Explorer restarted.
                let window = CreateWindowExW(
                    0,
                    w!("YapfastTray"),
                    w!("Yapfast"),
                    WS_OVERLAPPED,
                    0,
                    0,
                    0,
                    0,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    instance,
                    std::ptr::null(),
                );
                if window.is_null() {
                    tracing::warn!("could not make the tray icon's window");
                    return None;
                }
                TASKBAR_CREATED.set(RegisterWindowMessageW(w!("TaskbarCreated")));
                let size = GetSystemMetrics(SM_CXSMICON).clamp(16, 256) as u32;
                let icons = [icon(size, false), icon(size, true)];
                if icons[0].is_null() || icons[1].is_null() {
                    for h in icons {
                        if !h.is_null() {
                            DestroyIcon(h);
                        }
                    }
                    DestroyWindow(window);
                    tracing::warn!("could not create tray icon HICON");
                    return None;
                }
                let mut data = NOTIFYICONDATAW {
                    cbSize: size_of::<NOTIFYICONDATAW>() as u32,
                    hWnd: window,
                    uID: 1,
                    uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
                    uCallbackMessage: ICON_MESSAGE,
                    hIcon: icons[0],
                    ..std::mem::zeroed()
                };
                for (place, unit) in data.szTip.iter_mut().zip("Yapfast".encode_utf16()) {
                    *place = unit;
                }
                let added = notify(NIM_ADD, &data);
                if !added {
                    tracing::info!("no notification area; closing the window quits Yapfast");
                }
                ICON.set(Some(Icon {
                    data,
                    added,
                    icons,
                    shown: Shown::default(),
                    chosen,
                }));
                Some(Self { window })
            }
        }

        pub fn available(&self) -> bool {
            ICON.with_borrow(|icon| icon.as_ref().is_some_and(|icon| icon.added))
        }

        pub fn show(&self, shown: Shown) {
            let data = ICON.with_borrow_mut(|icon| {
                let icon = icon.as_mut()?;
                icon.shown = shown;
                icon.data.hIcon = icon.icons[usize::from(shown.unread)];
                Some(icon.data)
            });
            if let Some(data) = data {
                notify(NIM_MODIFY, &data);
            }
        }
    }

    impl Drop for Tray {
        fn drop(&mut self) {
            if let Some(icon) = ICON.take() {
                notify(NIM_DELETE, &icon.data);
                for picture in icon.icons {
                    // SAFETY: the pictures are this tray's, and no longer shown.
                    unsafe { DestroyIcon(picture) };
                }
            }
            // SAFETY: the window is this tray's, on this thread.
            unsafe { DestroyWindow(self.window) };
        }
    }

    /// Tells the notification area about the icon. Not while `ICON` is
    /// borrowed: waiting on Explorer, the thread can run the window procedure.
    fn notify(message: NOTIFY_ICON_MESSAGE, data: &NOTIFYICONDATAW) -> bool {
        // SAFETY: the data names this tray's live window and icon.
        unsafe { Shell_NotifyIconW(message, data) != 0 }
    }

    /// The logo as an icon with an alpha channel: colour as BGRA, and an empty
    /// mask, which the alpha replaces.
    fn icon(size: u32, unread: bool) -> HICON {
        let pixels = SOURCE.with_borrow(|source| super::source_pixels(size, unread, source));
        let Some(pixels) = pixels else {
            return std::ptr::null_mut();
        };
        let colour: Vec<u8> = pixels
            .as_slice()
            .iter()
            .flat_map(|pixel| [pixel.b, pixel.g, pixel.r, pixel.a])
            .collect();
        // Rows of the 1-bit mask are padded to 16 bits.
        let mask = vec![0u8; size.div_ceil(16) as usize * 2 * size as usize];
        // SAFETY: both buffers hold `size` rows of `size` pixels.
        unsafe {
            CreateIcon(
                GetModuleHandleW(std::ptr::null()),
                size as i32,
                size as i32,
                1,
                32,
                mask.as_ptr(),
                colour.as_ptr(),
            )
        }
    }

    unsafe extern "system" fn procedure(
        window: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if message == ICON_MESSAGE {
            match lparam as u32 {
                WM_LBUTTONUP | NIN_SELECT | NIN_KEYSELECT => choose(Choice::Open),
                WM_RBUTTONUP | WM_CONTEXTMENU => menu(window),
                _ => {}
            }
            return 0;
        }
        // Explorer started again, with an empty notification area.
        if message == TASKBAR_CREATED.get() && message != 0 {
            if let Some(data) = ICON.with_borrow(|icon| icon.as_ref().map(|icon| icon.data)) {
                let added = notify(NIM_ADD, &data);
                ICON.with_borrow_mut(|icon| {
                    if let Some(icon) = icon {
                        icon.added = added;
                    }
                });
            }
            choose(Choice::Available);
            return 0;
        }
        // SAFETY: the default for every other message.
        unsafe { DefWindowProcW(window, message, wparam, lparam) }
    }

    fn choose(choice: Choice) {
        if let Some(chosen) = ICON.with_borrow(|icon| icon.as_ref().map(|icon| icon.chosen)) {
            // Not from inside the window procedure, which the menu's own loop runs.
            let _ = slint::invoke_from_event_loop(move || chosen(choice));
        }
    }

    /// The icon's menu, at the pointer.
    fn menu(window: HWND) {
        let call = ICON.with_borrow(|icon| icon.as_ref().is_some_and(|icon| icon.shown.call));
        // SAFETY: the menu is made, shown and destroyed here, for a window of
        // this thread.
        let picked = unsafe {
            let menu = CreatePopupMenu();
            let ru = yapfast_core::clock::language() == yapfast_core::clock::Language::Russian;
            AppendMenuW(
                menu,
                MF_STRING,
                OPEN,
                if ru {
                    w!("Открыть Yapfast")
                } else {
                    w!("Open Yapfast")
                },
            );
            if call {
                AppendMenuW(
                    menu,
                    MF_STRING,
                    DISCONNECT,
                    if ru {
                        w!("Отключиться")
                    } else {
                        w!("Disconnect")
                    },
                );
            }
            AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
            AppendMenuW(
                menu,
                MF_STRING,
                QUIT,
                if ru { w!("Выйти") } else { w!("Quit") },
            );
            SetMenuDefaultItem(menu, OPEN as u32, 0);
            let mut at = POINT { x: 0, y: 0 };
            GetCursorPos(&mut at);
            // Without this the menu stays open when clicking elsewhere.
            SetForegroundWindow(window);
            let picked = TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
                at.x,
                at.y,
                0,
                window,
                std::ptr::null(),
            );
            PostMessageW(window, WM_NULL, 0, 0);
            DestroyMenu(menu);
            picked as usize
        };
        match picked {
            OPEN => choose(Choice::Open),
            DISCONNECT => choose(Choice::Disconnect),
            QUIT => choose(Choice::Quit),
            _ => {}
        }
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
mod none {
    use super::{Choice, Shown};

    pub struct Tray;

    impl Tray {
        pub fn start(_: fn(Choice)) -> Option<Self> {
            None
        }

        pub fn available(&self) -> bool {
            false
        }

        pub fn show(&self, _: Shown) {}
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn themed_tray_icon_keeps_the_unread_indicator_and_foreground() {
        let plain = super::logo_in_colours(32, false, 0xffffff, 0x112233).unwrap();
        let unread = super::logo_in_colours(32, true, 0xffffff, 0x112233).unwrap();
        assert!(
            plain
                .as_slice()
                .iter()
                .any(|pixel| pixel.a == 255 && (pixel.r, pixel.g, pixel.b) == (255, 255, 255))
        );
        assert!(
            plain
                .as_slice()
                .iter()
                .any(|pixel| pixel.a == 255 && (pixel.r, pixel.g, pixel.b) == (0x11, 0x22, 0x33))
        );
        assert!(
            unread
                .as_slice()
                .iter()
                .any(|pixel| pixel.a == 255 && (pixel.r, pixel.g, pixel.b) == (0xf0, 0x54, 0x5e))
        );
    }

    #[test]
    fn the_logo_is_marigold_and_unread_adds_a_red_dot() {
        let plain = super::logo(32, false).unwrap();
        let unread = super::logo(32, true).unwrap();
        assert_eq!((plain.width(), plain.height()), (32, 32));
        let marigold = |pixel: &slint::Rgba8Pixel| {
            pixel.a == 255 && (pixel.r, pixel.g, pixel.b) == (0xff, 0xbf, 0x47)
        };
        let dark = |pixel: &slint::Rgba8Pixel| {
            pixel.a == 255 && (pixel.r, pixel.g, pixel.b) == (0x1d, 0x16, 0x07)
        };
        let red = |pixel: &slint::Rgba8Pixel| {
            pixel.a == 255 && (pixel.r, pixel.g, pixel.b) == (0xf0, 0x54, 0x5e)
        };
        assert!(plain.as_slice().iter().any(marigold));
        assert!(plain.as_slice().iter().any(dark));
        assert!(!plain.as_slice().iter().any(red));
        assert!(unread.as_slice().iter().any(marigold));
        assert!(unread.as_slice().iter().any(dark));
        for size in [16, 32] {
            let unread = super::logo(size, true).unwrap();
            let x = 3 * size / 4;
            let y = size / 4;
            assert!(red(&unread.as_slice()[(y * size + x) as usize]));
            assert!(!red(
                &unread.as_slice()[((size - 1 - y) * size + x) as usize]
            ));
        }
    }

    #[test]
    fn custom_tray_icon_renders_unread_dot_too() {
        let pixels = std::sync::Arc::new(crate::icon::RgbaPixels {
            width: 32,
            height: 32,
            data: [40u8, 80, 160, 255].repeat(32 * 32),
        });
        let source = crate::icon::IconSource::Custom {
            revision: 1,
            pixels,
        };
        let plain = super::source_pixels(32, false, &source).unwrap();
        let unread = super::source_pixels(32, true, &source).unwrap();
        assert_ne!(plain.as_slice(), unread.as_slice());
        assert!(
            unread
                .as_slice()
                .iter()
                .any(|p| p.a == 255 && p.r > 200 && p.g < 120 && p.b < 120)
        );
    }
}
