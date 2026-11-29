//! Yapfast's icon on its window. Linux desktops find it from the window's app ID,
//! which names the desktop entry in packaging/linux, which an AppImage installs
//! for itself (`crate::desktop_entry`); Windows shows the executable's icon
//! (build.rs) in Explorer, and the window loads the same one.

use slint::winit_030::winit::window::WindowAttributes;

/// The window's app ID on Linux, and the name of its desktop entry and icon.
pub const APP_ID: &str = "io.github.yapfast.Yapfast";

/// Gives each window Slint makes the icon.
pub fn attributes(attributes: WindowAttributes) -> WindowAttributes {
    platform::attributes(attributes)
}

/// Sets the initial theme colours used before the native window is created.
pub fn set_initial_theme(accent: slint::Color, foreground: slint::Color) {
    #[cfg(windows)]
    platform::set_initial_theme(accent, foreground);
    #[cfg(not(windows))]
    let _ = (accent, foreground);
}

/// Reapplies the current theme icons onto an existing native window.
pub fn reapply_window_icon(window: &yapfast_ui::YapfastWindow) {
    #[cfg(windows)]
    platform::reapply_window_icon(window);
    #[cfg(not(windows))]
    let _ = window;
}

/// Updates only the in-memory running window icon while previewing unsaved theme colours,
/// without writing `.ico` files to disk or spawning shortcut refresh scripts.
pub fn preview_theme(
    window: &yapfast_ui::YapfastWindow,
    accent: slint::Color,
    foreground: slint::Color,
) {
    #[cfg(windows)]
    platform::preview_theme(window, accent, foreground);
    #[cfg(not(windows))]
    let _ = (window, accent, foreground);
}

/// Matches the window icon, tray, toast, and Windows shortcuts to the selected theme.
pub fn apply_theme(
    window: &yapfast_ui::YapfastWindow,
    accent: slint::Color,
    foreground: slint::Color,
) {
    #[cfg(windows)]
    platform::apply_theme(window, accent, foreground);
    #[cfg(not(windows))]
    let _ = (window, accent, foreground);
}

#[cfg(test)]
fn themed_svg(accent: slint::Color, foreground: slint::Color) -> String {
    themed_svg_sized(64, accent, foreground)
}

#[cfg(any(windows, test))]
fn themed_svg_sized(size: u32, accent: slint::Color, foreground: slint::Color) -> String {
    let rgb = |c: slint::Color| format!("#{:02x}{:02x}{:02x}", c.red(), c.green(), c.blue());
    include_str!("../packaging/icon.svg")
        .replacen(
            r#"width="64" height="64""#,
            &format!(r#"width="{size}" height="{size}""#),
            1,
        )
        .replace("#ffbf47", &rgb(accent))
        .replace("#1d1607", &rgb(foreground))
}

#[cfg(any(windows, test))]
pub(crate) fn render_rgba(
    size: u32,
    accent: slint::Color,
    foreground: slint::Color,
) -> Option<slint::SharedPixelBuffer<slint::Rgba8Pixel>> {
    let svg = themed_svg_sized(size, accent, foreground);
    slint::Image::load_from_svg_data(svg.as_bytes())
        .ok()?
        .to_rgba8()
}

#[cfg(any(windows, test))]
pub(crate) fn render_png(
    size: u32,
    accent: slint::Color,
    foreground: slint::Color,
) -> Option<Vec<u8>> {
    use image::ImageEncoder;
    let pixels = render_rgba(size, accent, foreground)?;
    let mut png = Vec::new();
    image::codecs::png::PngEncoder::new(&mut png)
        .write_image(
            pixels.as_bytes(),
            pixels.width(),
            pixels.height(),
            image::ExtendedColorType::Rgba8,
        )
        .ok()?;
    Some(png)
}

#[cfg(any(windows, test))]
fn build_multi_ico(entries: &[(u32, &[u8])]) -> Vec<u8> {
    let count = u16::try_from(entries.len()).unwrap_or(0);
    let mut ico = Vec::new();
    ico.extend_from_slice(&[0, 0, 1, 0]);
    ico.extend_from_slice(&count.to_le_bytes());
    let mut offset = 6usize + entries.len() * 16;
    for &(size, png) in entries {
        let dim = if size >= 256 { 0u8 } else { size as u8 };
        ico.extend_from_slice(&[dim, dim, 0, 0]);
        ico.extend_from_slice(&1u16.to_le_bytes());
        ico.extend_from_slice(&32u16.to_le_bytes());
        ico.extend_from_slice(&(png.len() as u32).to_le_bytes());
        ico.extend_from_slice(&(offset as u32).to_le_bytes());
        offset += png.len();
    }
    for &(_, png) in entries {
        ico.extend_from_slice(png);
    }
    ico
}

#[cfg(any(windows, test))]
fn should_update_shortcuts(
    applied_path: &std::path::Path,
    exe: &std::path::Path,
    ico_path: &std::path::Path,
) -> bool {
    let expected = format!("{}\n{}", exe.display(), ico_path.display());
    std::fs::read_to_string(applied_path).ok().as_deref() != Some(expected.as_str())
}

#[cfg(target_os = "linux")]
mod platform {
    use slint::winit_030::winit::window::{Icon, WindowAttributes};

    /// X11 shows the window's own icon where the desktop entry isn't
    /// installed; Wayland takes the icon only from the entry, and ignores it.
    pub fn attributes(attributes: WindowAttributes) -> WindowAttributes {
        let icon = slint::Image::load_from_svg_data(include_bytes!("../packaging/icon.svg"))
            .ok()
            .and_then(|image| image.to_rgba8())
            .and_then(|pixels| {
                Icon::from_rgba(pixels.as_bytes().to_vec(), pixels.width(), pixels.height()).ok()
            });
        attributes.with_window_icon(icon)
    }
}

#[cfg(windows)]
mod platform {
    use slint::winit_030::winit::{
        dpi::PhysicalSize,
        platform::windows::{IconExtWindows, WindowAttributesExtWindows},
        raw_window_handle::{HasWindowHandle, RawWindowHandle},
        window::{Icon, WindowAttributes},
    };
    use slint::{ComponentHandle, winit_030::WinitWindowAccessor};
    use std::sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    };
    use windows_sys::Win32::{
        Foundation::HWND,
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Shell::{
                SHCNE_ASSOCCHANGED, SHCNE_UPDATEITEM, SHCNF_IDLIST, SHCNF_PATHW, SHChangeNotify,
            },
            WindowsAndMessaging::{
                CreateIcon, DestroyIcon, GCLP_HICON, GCLP_HICONSM, GetSystemMetrics, HICON,
                ICON_BIG, ICON_SMALL, SM_CXICON, SM_CXSMICON, SYSTEM_METRICS_INDEX, SendMessageW,
                SetClassLongPtrW, WM_SETICON,
            },
        },
    };

    /// The icon in packaging/windows/yapfast.rc.
    const ICON: u16 = 1;
    static SHORTCUT_UPDATE: Mutex<()> = Mutex::new(());
    static ICON_VERSION: AtomicU64 = AtomicU64::new(0);
    static THEME_COLORS: Mutex<(u32, u32)> = Mutex::new((0xffff_bf47, 0xff1d_1607));
    static WINDOW_ICONS: Mutex<(isize, isize)> = Mutex::new((0, 0));

    fn theme_colors() -> (slint::Color, slint::Color) {
        let (accent, foreground) = *THEME_COLORS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        (
            slint::Color::from_argb_encoded(accent),
            slint::Color::from_argb_encoded(foreground),
        )
    }

    pub fn set_initial_theme(accent: slint::Color, foreground: slint::Color) {
        *THEME_COLORS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) =
            (accent.as_argb_encoded(), foreground.as_argb_encoded());
        crate::tray::set_icon_theme(accent, foreground);
        crate::notify::set_icon_theme(accent, foreground);
    }

    fn create_hicon(
        metric: SYSTEM_METRICS_INDEX,
        accent: slint::Color,
        foreground: slint::Color,
    ) -> HICON {
        // SAFETY: GetSystemMetrics only reads a system metric.
        let side = (unsafe { GetSystemMetrics(metric) } as u32).clamp(16, 256);
        let Some(pixels) = super::render_rgba(side, accent, foreground) else {
            return std::ptr::null_mut();
        };
        let colour: Vec<u8> = pixels
            .as_slice()
            .iter()
            .flat_map(|pixel| [pixel.b, pixel.g, pixel.r, pixel.a])
            .collect();
        // Rows of the 1-bit mask are padded to 16 bits; zeroed so alpha controls transparency.
        let mask = vec![0u8; side.div_ceil(16) as usize * 2 * side as usize];
        // SAFETY: both buffers cover `side` rows of `side` pixels for the process instance.
        unsafe {
            CreateIcon(
                GetModuleHandleW(std::ptr::null()),
                side as i32,
                side as i32,
                1,
                32,
                mask.as_ptr(),
                colour.as_ptr(),
            )
        }
    }

    pub fn reapply_window_icon(window: &yapfast_ui::YapfastWindow) {
        let (accent, foreground) = theme_colors();
        let small = create_hicon(SM_CXSMICON, accent, foreground);
        let large = create_hicon(SM_CXICON, accent, foreground);
        let mut applied = false;
        let _ = window.window().with_winit_window(|winit| {
            let Ok(handle) = winit.window_handle() else {
                return;
            };
            let RawWindowHandle::Win32(win32) = handle.as_raw() else {
                return;
            };
            let hwnd = win32.hwnd.get() as HWND;
            // SAFETY: `hwnd` is a valid live window handle belonging to this thread and the new
            // `HICON` handles stay alive in `WINDOW_ICONS` until replaced and destroyed below.
            unsafe {
                if !small.is_null() {
                    SendMessageW(hwnd, WM_SETICON, ICON_SMALL as usize, small as isize);
                    SetClassLongPtrW(hwnd, GCLP_HICONSM, small as isize);
                }
                if !large.is_null() {
                    SendMessageW(hwnd, WM_SETICON, ICON_BIG as usize, large as isize);
                    SetClassLongPtrW(hwnd, GCLP_HICON, large as isize);
                }
            }
            applied = true;
        });
        if !applied {
            // SAFETY: unapplied handles created above must be freed immediately.
            unsafe {
                if !small.is_null() {
                    DestroyIcon(small);
                }
                if !large.is_null() {
                    DestroyIcon(large);
                }
            }
            return;
        }
        let mut slot = WINDOW_ICONS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let old_small = if !small.is_null() {
            std::mem::replace(&mut slot.0, small as isize)
        } else {
            0
        };
        let old_large = if !large.is_null() {
            std::mem::replace(&mut slot.1, large as isize)
        } else {
            0
        };
        drop(slot);
        // SAFETY: old handles have already been replaced on both the window and class.
        unsafe {
            if old_small != 0 {
                DestroyIcon(old_small as HICON);
            }
            if old_large != 0 {
                DestroyIcon(old_large as HICON);
            }
        }
    }

    fn icon_at(
        metric: SYSTEM_METRICS_INDEX,
        accent: slint::Color,
        foreground: slint::Color,
    ) -> Option<Icon> {
        // SAFETY: GetSystemMetrics only reads a setting.
        let side = (unsafe { GetSystemMetrics(metric) } as u32).clamp(16, 256);
        super::render_rgba(side, accent, foreground)
            .and_then(|pixels| {
                Icon::from_rgba(pixels.as_bytes().to_vec(), pixels.width(), pixels.height()).ok()
            })
            .or_else(|| Icon::from_resource(ICON, Some(PhysicalSize::new(side, side))).ok())
    }

    pub fn preview_theme(
        window: &yapfast_ui::YapfastWindow,
        accent: slint::Color,
        foreground: slint::Color,
    ) {
        set_initial_theme(accent, foreground);
        reapply_window_icon(window);
    }

    pub fn apply_theme(
        window: &yapfast_ui::YapfastWindow,
        accent: slint::Color,
        foreground: slint::Color,
    ) {
        use std::os::windows::process::CommandExt;

        preview_theme(window, accent, foreground);
        if cfg!(test) {
            return;
        }

        let Some(local) = std::env::var_os("LOCALAPPDATA") else {
            return;
        };
        let directory = std::path::PathBuf::from(local)
            .join("Yapfast")
            .join("theme-icons");
        if std::fs::create_dir_all(&directory).is_err() {
            return;
        }
        let path = directory.join(format!(
            "v2-{:06x}-{:06x}.ico",
            accent.as_argb_encoded() & 0xffffff,
            foreground.as_argb_encoded() & 0xffffff
        ));
        if !path.exists() {
            let (Some(png16), Some(png32), Some(png48), Some(png64), Some(png256)) = (
                super::render_png(16, accent, foreground),
                super::render_png(32, accent, foreground),
                super::render_png(48, accent, foreground),
                super::render_png(64, accent, foreground),
                super::render_png(256, accent, foreground),
            ) else {
                return;
            };
            let ico = super::build_multi_ico(&[
                (16, &png16),
                (32, &png32),
                (48, &png48),
                (64, &png64),
                (256, &png256),
            ]);
            if std::fs::write(&path, ico).is_err() {
                return;
            }
        }
        let Ok(exe) = std::env::current_exe() else {
            return;
        };
        let applied_path = directory.join("applied.txt");
        if !super::should_update_shortcuts(&applied_path, &exe, &path) {
            return;
        }
        let expected_applied = format!("{}\n{}", exe.display(), path.display());
        let script = r#"[Console]::OutputEncoding=[Text.UTF8Encoding]::new(); $w=New-Object -ComObject WScript.Shell; $paths=@((Join-Path $env:APPDATA 'Microsoft\Windows\Start Menu\Programs\Yapfast.lnk'),(Join-Path ([Environment]::GetFolderPath('Desktop')) 'Yapfast.lnk')); $pins=Join-Path $env:APPDATA 'Microsoft\Internet Explorer\Quick Launch\User Pinned\TaskBar'; if(Test-Path -LiteralPath $pins){$paths+=@(Get-ChildItem -LiteralPath $pins -Filter '*.lnk' | ForEach-Object FullName)}; foreach($p in $paths){if(Test-Path -LiteralPath $p){$s=$w.CreateShortcut($p); if([string]::Equals($s.TargetPath,$env:YAPFAST_ICON_EXE,[StringComparison]::OrdinalIgnoreCase)){$s.IconLocation=$env:YAPFAST_ICON_PATH+',0';$s.Save(); Write-Output $p}}}"#;
        let version = ICON_VERSION.fetch_add(1, Ordering::Relaxed) + 1;
        std::thread::spawn(move || {
            let Ok(_guard) = SHORTCUT_UPDATE.lock() else {
                return;
            };
            if ICON_VERSION.load(Ordering::Relaxed) != version {
                return;
            }
            if !super::should_update_shortcuts(&applied_path, &exe, &path) {
                return;
            }
            let updated = std::process::Command::new("powershell.exe")
                .args(["-NoProfile", "-NonInteractive", "-Command", script])
                .env("YAPFAST_ICON_EXE", &exe)
                .env("YAPFAST_ICON_PATH", &path)
                .creation_flags(0x08000000)
                .output();
            if let Ok(output) = updated
                && output.status.success()
            {
                use std::os::windows::ffi::OsStrExt;
                let mut refreshed = false;
                for shortcut in String::from_utf8_lossy(&output.stdout).lines() {
                    if shortcut.trim().is_empty() {
                        continue;
                    }
                    let path: Vec<u16> = std::ffi::OsStr::new(shortcut)
                        .encode_wide()
                        .chain(Some(0))
                        .collect();
                    // SAFETY: the path is null-terminated and lives through the call.
                    unsafe {
                        SHChangeNotify(
                            SHCNE_UPDATEITEM as i32,
                            SHCNF_PATHW,
                            path.as_ptr().cast(),
                            std::ptr::null(),
                        )
                    };
                    refreshed = true;
                }
                if refreshed {
                    let _ = std::fs::write(&applied_path, expected_applied);
                    super::prune_old_icons(&directory, &path);
                    // SAFETY: standard Explorer icon-cache flush notification with null IDLISTs.
                    unsafe {
                        SHChangeNotify(
                            SHCNE_ASSOCCHANGED as i32,
                            SHCNF_IDLIST,
                            std::ptr::null(),
                            std::ptr::null(),
                        );
                    }
                }
            }
        });
    }

    /// The title bar's small icon and the taskbar's large one, each rendered at
    /// the size Windows draws it for the saved theme.
    pub fn attributes(attributes: WindowAttributes) -> WindowAttributes {
        let (accent, foreground) = theme_colors();
        attributes
            .with_window_icon(icon_at(SM_CXSMICON, accent, foreground))
            .with_taskbar_icon(icon_at(SM_CXICON, accent, foreground))
    }
}

#[cfg(any(windows, test))]
fn prune_old_icons(directory: &std::path::Path, keep: &std::path::Path) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    let keep_name = keep.file_name();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) == Some("ico")
            && path.file_name() != keep_name
        {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn theme_colours_replace_both_parts_of_the_icon() {
        let svg = super::themed_svg(
            slint::Color::from_rgb_u8(255, 255, 255),
            slint::Color::from_rgb_u8(0, 0, 0),
        );
        assert!(svg.contains("#ffffff"));
        assert!(svg.contains("#000000"));
        assert!(!svg.contains("#ffbf47"));
        assert!(!svg.contains("#1d1607"));
        assert!(slint::Image::load_from_svg_data(svg.as_bytes()).is_ok());
    }

    #[test]
    fn themed_multi_size_ico_has_all_five_sizes() {
        let accent = slint::Color::from_rgb_u8(255, 255, 255);
        let fg = slint::Color::from_rgb_u8(0, 0, 0);
        let png16 = super::render_png(16, accent, fg).unwrap();
        let png32 = super::render_png(32, accent, fg).unwrap();
        let png48 = super::render_png(48, accent, fg).unwrap();
        let png64 = super::render_png(64, accent, fg).unwrap();
        let png256 = super::render_png(256, accent, fg).unwrap();
        let ico = super::build_multi_ico(&[
            (16, &png16),
            (32, &png32),
            (48, &png48),
            (64, &png64),
            (256, &png256),
        ]);
        assert_eq!(u16::from_le_bytes([ico[4], ico[5]]), 5);
        assert_eq!(ico[6], 16);
        assert_eq!(ico[6 + 16], 32);
        assert_eq!(ico[6 + 32], 48);
        assert_eq!(ico[6 + 48], 64);
        assert_eq!(ico[6 + 64], 0, "256px width is encoded as 0 in ICO");
    }

    #[test]
    fn shortcut_cache_skips_when_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let applied = dir.path().join("applied.txt");
        let exe = std::path::Path::new("C:\\Yapfast\\yapfast.exe");
        let ico = std::path::Path::new("C:\\Icons\\a.ico");
        assert!(super::should_update_shortcuts(&applied, exe, ico));
        std::fs::write(&applied, format!("{}\n{}", exe.display(), ico.display())).unwrap();
        assert!(!super::should_update_shortcuts(&applied, exe, ico));
        let ico2 = std::path::Path::new("C:\\Icons\\b.ico");
        assert!(super::should_update_shortcuts(&applied, exe, ico2));
    }

    #[test]
    fn prune_old_icons_keeps_current_ico_and_non_ico_files() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("v2-111111-222222.ico");
        let keep = dir.path().join("v2-333333-444444.ico");
        let note = dir.path().join("applied.txt");
        std::fs::write(&old, b"old").unwrap();
        std::fs::write(&keep, b"keep").unwrap();
        std::fs::write(&note, b"note").unwrap();
        super::prune_old_icons(dir.path(), &keep);
        assert!(!old.exists());
        assert!(keep.exists());
        assert!(note.exists());
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
mod platform {
    pub fn attributes(
        attributes: slint::winit_030::winit::window::WindowAttributes,
    ) -> slint::winit_030::winit::window::WindowAttributes {
        attributes
    }
}
