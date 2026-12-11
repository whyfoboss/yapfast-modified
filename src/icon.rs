//! Yapfast's window, taskbar, and shortcut icons. Linux desktops find the
//! static app icon from `APP_ID`; Windows supports themed SVG logos, custom
//! user images (`PNG`/`ICO`/`JPEG`/`WebP`), and a live taskbar unread badge.

#[cfg(windows)]
use std::hash::{Hash, Hasher};
use std::{
    io::{Cursor, Read},
    path::Path,
    sync::Arc,
};

use image::{ImageEncoder, ImageFormat, ImageReader, Rgba, RgbaImage};
use serde::{Deserialize, Serialize};
use slint::winit_030::winit::window::WindowAttributes;

/// The window's app ID on Linux, and the name of its desktop entry and icon.
pub const APP_ID: &str = "io.github.yapfast.Yapfast";
/// Maximum custom image file size accepted for app/tray icons (8 MiB).
pub const MAX_CUSTOM_ICON_BYTES: u64 = 8 * 1024 * 1024;
/// Maximum width or height accepted for custom images before decoding.
pub const MAX_CUSTOM_ICON_DIM: u32 = 4096;
/// Normalized square canvas edge for cached custom icons.
pub const TARGET_ICON_SIZE: u32 = 256;

/// How the user wants the application or tray icon rendered.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum IconChoice {
    #[default]
    FollowTheme,
    Default,
    Theme {
        id: String,
    },
    Custom {
        path: String,
    },
}

/// Decoded RGBA8 icon pixels (typically `256 x 256` normalized).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RgbaPixels {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

/// Resolved source for rendering the window/taskbar or tray icon.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IconSource {
    Logo {
        accent: u32,
        foreground: u32,
    },
    Custom {
        revision: u64,
        pixels: Arc<RgbaPixels>,
    },
}

impl Default for IconSource {
    fn default() -> Self {
        Self::Logo {
            accent: 0xffff_bf47,
            foreground: 0xff1d_1607,
        }
    }
}

impl IconSource {
    pub fn from_colors(accent: slint::Color, foreground: slint::Color) -> Self {
        Self::Logo {
            accent: accent.as_argb_encoded(),
            foreground: foreground.as_argb_encoded(),
        }
    }

    #[cfg(windows)]
    pub fn cache_tag(&self) -> String {
        match self {
            Self::Logo { accent, foreground } => format!(
                "v3-{:06x}-{:06x}",
                accent & 0x00ff_ffff,
                foreground & 0x00ff_ffff
            ),
            Self::Custom { revision, pixels } => {
                let mut h = std::collections::hash_map::DefaultHasher::new();
                revision.hash(&mut h);
                pixels.width.hash(&mut h);
                pixels.height.hash(&mut h);
                pixels.data.hash(&mut h);
                format!("v3-custom-{:016x}", h.finish())
            }
        }
    }
}

/// Gives each window Slint makes the icon.
pub fn attributes(attributes: WindowAttributes) -> WindowAttributes {
    platform::attributes(attributes)
}

/// Sets the initial icon source before the native window is created.
pub fn set_initial_source(source: IconSource) {
    #[cfg(windows)]
    platform::set_initial_source(source);
    #[cfg(target_os = "linux")]
    {
        platform::set_source(source.clone());
        crate::notify::set_icon_source(source);
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    crate::notify::set_icon_source(source);
}

/// Reapplies the current icon onto an existing native window.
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
    apply_icon_source(window, IconSource::from_colors(accent, foreground), false);
}

/// Applies `source` as the window/taskbar icon (and shortcuts/toast when `write_disk`).
pub fn apply_icon_source(window: &yapfast_ui::YapfastWindow, source: IconSource, write_disk: bool) {
    #[cfg(windows)]
    platform::apply_icon_source(window, source, write_disk);
    #[cfg(target_os = "linux")]
    {
        let _ = (window, write_disk);
        platform::set_source(source.clone());
        crate::notify::set_icon_source(source);
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = (window, write_disk);
        crate::notify::set_icon_source(source);
    }
}

/// Applies `source` without calling `reapply_window_icon` synchronously when the
/// caller already runs a single post-show reapply (e.g. cold startup).
pub fn apply_icon_source_without_reapply(
    window: &yapfast_ui::YapfastWindow,
    source: IconSource,
    write_disk: bool,
) {
    #[cfg(windows)]
    platform::apply_icon_source_without_reapply(window, source, write_disk);
    #[cfg(not(windows))]
    apply_icon_source(window, source, write_disk);
}

/// Resolves Windows PowerShell strictly from System32 to prevent binary planting.
#[cfg(windows)]
pub fn system_powershell_path() -> anyhow::Result<std::path::PathBuf> {
    platform::system_powershell_path()
}

/// Updates the taskbar unread counter badge (`0` clears it, `1..=9` draws the digit,
/// `>= 10` draws `9+`). Rebuilds `ICON_BIG` only when the bucket changes.
pub fn set_unread_badge(window: &yapfast_ui::YapfastWindow, count: u64) {
    #[cfg(windows)]
    platform::set_unread_badge(window, count);
    #[cfg(not(windows))]
    let _ = (window, count);
}

/// Releases tracked native window `HICON` handles cleanly.
pub fn cleanup_window_icons() {
    #[cfg(windows)]
    platform::cleanup_window_icons();
}

/// Clears native window and class icon references while `window` is still valid,
/// before calling `cleanup_window_icons()` on teardown.
pub fn detach_window_icons(window: &yapfast_ui::YapfastWindow) {
    #[cfg(windows)]
    platform::detach_window_icons(window);
    #[cfg(not(windows))]
    let _ = window;
}

/// Maps raw unread count to badge bucket: `0` = none, `1..=9` = digit, `10` = `9+`.
#[cfg(any(windows, test))]
pub fn badge_bucket(count: u64) -> u8 {
    match count {
        0 => 0,
        1..=9 => count as u8,
        _ => 10,
    }
}

/// Imports and validates a custom icon (`PNG`, `ICO`, `JPEG`, `WebP`) up to
/// `8 MiB` and `4096 x 4096`, normalizes it into a `256 x 256` RGBA canvas,
/// writes it atomically to `dest_png`, and returns its decoded pixels.
/// On failure, returns a localized error message without modifying `dest_png`.
pub fn import_custom_icon(src: &Path, dest_png: &Path) -> Result<Arc<RgbaPixels>, String> {
    let ru = yapfast_core::clock::language() == yapfast_core::clock::Language::Russian;
    let meta = std::fs::metadata(src).map_err(|e| {
        if ru {
            format!("Не удалось открыть файл изображения: {e}")
        } else {
            format!("Could not read image file: {e}")
        }
    })?;
    if meta.len() > MAX_CUSTOM_ICON_BYTES {
        return Err(if ru {
            "Файл иконки слишком большой (максимум 8 МБ).".into()
        } else {
            "Icon image file is too large (8 MiB maximum).".into()
        });
    }
    let file = std::fs::File::open(src).map_err(|e| {
        if ru {
            format!("Не удалось открыть файл изображения: {e}")
        } else {
            format!("Could not open image file: {e}")
        }
    })?;
    let mut bytes = Vec::with_capacity(meta.len().min(MAX_CUSTOM_ICON_BYTES) as usize);
    file.take(MAX_CUSTOM_ICON_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| {
            if ru {
                format!("Ошибка чтения файла изображения: {e}")
            } else {
                format!("Failed reading image file: {e}")
            }
        })?;
    if bytes.len() as u64 > MAX_CUSTOM_ICON_BYTES {
        return Err(if ru {
            "Файл иконки слишком большой (максимум 8 МБ).".into()
        } else {
            "Icon image file is too large (8 MiB maximum).".into()
        });
    }

    let decoded = decode_custom_image(&bytes, ru)?;
    let normalized = normalize_square_rgba(&decoded, TARGET_ICON_SIZE);
    let mut png = Vec::new();
    image::codecs::png::PngEncoder::new(&mut png)
        .write_image(
            normalized.as_raw(),
            normalized.width(),
            normalized.height(),
            image::ExtendedColorType::Rgba8,
        )
        .map_err(|e| {
            if ru {
                format!("Не удалось сохранить иконку: {e}")
            } else {
                format!("Could not encode normalized icon: {e}")
            }
        })?;
    if let Some(parent) = dest_png.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let partial = dest_png.with_extension("png.part");
    std::fs::write(&partial, &png).map_err(|e| {
        if ru {
            format!("Не удалось записать файл иконки: {e}")
        } else {
            format!("Could not write normalized icon: {e}")
        }
    })?;
    if let Err(e) = std::fs::rename(&partial, dest_png) {
        let _ = std::fs::remove_file(&partial);
        return Err(if ru {
            format!("Не удалось обновить файл иконки: {e}")
        } else {
            format!("Could not finalize normalized icon: {e}")
        });
    }
    Ok(Arc::new(RgbaPixels {
        width: TARGET_ICON_SIZE,
        height: TARGET_ICON_SIZE,
        data: normalized.into_raw(),
    }))
}

/// Loads a previously normalized `256 x 256` custom PNG from disk.
pub fn load_cached_custom_icon(path: &Path) -> Option<Arc<RgbaPixels>> {
    let bytes = std::fs::read(path).ok()?;
    if bytes.len() as u64 > MAX_CUSTOM_ICON_BYTES {
        return None;
    }
    let img = image::load_from_memory_with_format(&bytes, ImageFormat::Png).ok()?;
    let rgba = normalize_square_rgba(&img.to_rgba8(), TARGET_ICON_SIZE);
    Some(Arc::new(RgbaPixels {
        width: TARGET_ICON_SIZE,
        height: TARGET_ICON_SIZE,
        data: rgba.into_raw(),
    }))
}

fn decode_custom_image(bytes: &[u8], ru: bool) -> Result<RgbaImage, String> {
    if bytes.len() >= 4 && bytes[..4] == [0, 0, 1, 0] {
        return parse_ico_largest(bytes, ru);
    }
    let reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|_| unsupported_msg(ru))?;
    let format = reader.format().ok_or_else(|| unsupported_msg(ru))?;
    if !matches!(
        format,
        ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::WebP
    ) {
        return Err(unsupported_msg(ru));
    }
    let (w, h) = reader.into_dimensions().map_err(|_| corrupt_msg(ru))?;
    if w == 0 || h == 0 || w > MAX_CUSTOM_ICON_DIM || h > MAX_CUSTOM_ICON_DIM {
        return Err(dim_msg(ru));
    }
    let reader = ImageReader::with_format(Cursor::new(bytes), format);
    let img = reader.decode().map_err(|_| corrupt_msg(ru))?;
    Ok(img.to_rgba8())
}

fn unsupported_msg(ru: bool) -> String {
    if ru {
        "Поддерживаются только изображения PNG, ICO, JPEG и WebP.".into()
    } else {
        "Only PNG, ICO, JPEG, and WebP images are supported.".into()
    }
}

fn corrupt_msg(ru: bool) -> String {
    if ru {
        "Файл изображения повреждён или не может быть декодирован.".into()
    } else {
        "Image file is corrupted or could not be decoded.".into()
    }
}

fn dim_msg(ru: bool) -> String {
    if ru {
        "Размер изображения должен быть от 1x1 до 4096x4096 пикселей.".into()
    } else {
        "Image dimensions must be between 1x1 and 4096x4096 pixels.".into()
    }
}

fn parse_ico_largest(bytes: &[u8], ru: bool) -> Result<RgbaImage, String> {
    if bytes.len() < 6 {
        return Err(corrupt_msg(ru));
    }
    let count = u16::from_le_bytes([bytes[4], bytes[5]]) as usize;
    if count == 0 || count > 256 {
        return Err(corrupt_msg(ru));
    }
    let table_end = 6usize
        .checked_add(count.checked_mul(16).ok_or_else(|| corrupt_msg(ru))?)
        .ok_or_else(|| corrupt_msg(ru))?;
    if bytes.len() < table_end {
        return Err(corrupt_msg(ru));
    }
    let mut best: Option<(u32, u16, &[u8])> = None;
    for i in 0..count {
        let entry = &bytes[6 + i * 16..6 + (i + 1) * 16];
        let w = if entry[0] == 0 {
            256
        } else {
            u32::from(entry[0])
        };
        let h = if entry[1] == 0 {
            256
        } else {
            u32::from(entry[1])
        };
        let bpp = u16::from_le_bytes([entry[6], entry[7]]);
        let len = u32::from_le_bytes([entry[8], entry[9], entry[10], entry[11]]) as usize;
        let offset = u32::from_le_bytes([entry[12], entry[13], entry[14], entry[15]]) as usize;
        let end = offset.checked_add(len).ok_or_else(|| corrupt_msg(ru))?;
        let Some(slice) = bytes.get(offset..end) else {
            return Err(corrupt_msg(ru));
        };
        let score = w.max(h);
        if best.is_none_or(|(bw, bbpp, _)| score > bw || (score == bw && bpp > bbpp)) {
            best = Some((score, bpp, slice));
        }
    }
    let (_, _, payload) = best.ok_or_else(|| corrupt_msg(ru))?;
    if payload.starts_with(b"\x89PNG\r\n\x1a\n") {
        let reader = ImageReader::with_format(Cursor::new(payload), ImageFormat::Png);
        let (w, h) = reader.into_dimensions().map_err(|_| corrupt_msg(ru))?;
        if w == 0 || h == 0 || w > MAX_CUSTOM_ICON_DIM || h > MAX_CUSTOM_ICON_DIM {
            return Err(dim_msg(ru));
        }
        return ImageReader::with_format(Cursor::new(payload), ImageFormat::Png)
            .decode()
            .map(|img| img.to_rgba8())
            .map_err(|_| corrupt_msg(ru));
    }
    decode_ico_dib(payload, ru)
}

fn decode_ico_dib(payload: &[u8], ru: bool) -> Result<RgbaImage, String> {
    if payload.len() < 40 {
        return Err(corrupt_msg(ru));
    }
    let header_len = u32::from_le_bytes(payload[0..4].try_into().unwrap()) as usize;
    if header_len < 40 || payload.len() < header_len {
        return Err(corrupt_msg(ru));
    }
    let width = i32::from_le_bytes(payload[4..8].try_into().unwrap());
    let total_height = i32::from_le_bytes(payload[8..12].try_into().unwrap());
    let bpp = u16::from_le_bytes(payload[14..16].try_into().unwrap());
    let compression = u32::from_le_bytes(payload[16..20].try_into().unwrap());
    if compression != 0 || width <= 0 || total_height <= 1 {
        return Err(corrupt_msg(ru));
    }
    let w = width as u32;
    let h = (total_height / 2) as u32;
    if w == 0 || h == 0 || w > MAX_CUSTOM_ICON_DIM || h > MAX_CUSTOM_ICON_DIM {
        return Err(dim_msg(ru));
    }
    if !matches!(bpp, 24 | 32) {
        return Err(corrupt_msg(ru));
    }
    let stride = ((w as usize) * (bpp as usize / 8)).div_ceil(4) * 4;
    let xor_bytes = stride
        .checked_mul(h as usize)
        .ok_or_else(|| corrupt_msg(ru))?;
    let xor_start = header_len;
    let xor_end = xor_start
        .checked_add(xor_bytes)
        .ok_or_else(|| corrupt_msg(ru))?;
    let xor_data = payload
        .get(xor_start..xor_end)
        .ok_or_else(|| corrupt_msg(ru))?;
    let and_stride = (w as usize).div_ceil(32) * 4;
    let and_bytes = and_stride
        .checked_mul(h as usize)
        .ok_or_else(|| corrupt_msg(ru))?;
    let and_data = payload.get(xor_end..xor_end.saturating_add(and_bytes));

    let mut out = RgbaImage::new(w, h);
    for y in 0..h {
        // DIB rows are stored bottom-up.
        let src_row = (h - 1 - y) as usize;
        let row_off = src_row * stride;
        for x in 0..w {
            let px = row_off + (x as usize) * (bpp as usize / 8);
            let b = xor_data[px];
            let g = xor_data[px + 1];
            let r = xor_data[px + 2];
            let a = if bpp == 32 {
                xor_data[px + 3]
            } else if let Some(and) = and_data {
                let bit_byte = and[src_row * and_stride + (x as usize) / 8];
                if (bit_byte & (0x80 >> (x % 8))) != 0 {
                    0
                } else {
                    255
                }
            } else {
                255
            };
            out.put_pixel(x, y, Rgba([r, g, b, a]));
        }
    }
    Ok(out)
}

fn normalize_square_rgba(src: &RgbaImage, side: u32) -> RgbaImage {
    let (w, h) = src.dimensions();
    if w == side && h == side {
        return src.clone();
    }
    let max_dim = w.max(h).max(1);
    let new_w = ((u64::from(w) * u64::from(side)) / u64::from(max_dim)).max(1) as u32;
    let new_h = ((u64::from(h) * u64::from(side)) / u64::from(max_dim)).max(1) as u32;
    let resized = image::imageops::resize(src, new_w, new_h, image::imageops::FilterType::Lanczos3);
    let mut canvas = RgbaImage::new(side, side);
    let ox = (side - new_w) / 2;
    let oy = (side - new_h) / 2;
    image::imageops::overlay(&mut canvas, &resized, i64::from(ox), i64::from(oy));
    canvas
}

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

#[cfg(test)]
fn themed_svg(accent: slint::Color, foreground: slint::Color) -> String {
    themed_svg_sized(64, accent, foreground)
}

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

/// Renders `source` into an exact `size x size` RGBA8 byte buffer.
pub fn render_source_rgba(size: u32, source: &IconSource) -> Option<Vec<u8>> {
    match source {
        IconSource::Logo { accent, foreground } => render_rgba(
            size,
            slint::Color::from_argb_encoded(*accent),
            slint::Color::from_argb_encoded(*foreground),
        )
        .map(|buf| buf.as_bytes().to_vec()),
        IconSource::Custom { pixels, .. } => {
            if pixels.width == size && pixels.height == size {
                return Some(pixels.data.clone());
            }
            let img = RgbaImage::from_raw(pixels.width, pixels.height, pixels.data.clone())?;
            let resized =
                image::imageops::resize(&img, size, size, image::imageops::FilterType::Lanczos3);
            Some(resized.into_raw())
        }
    }
}

/// Renders `source` as a PNG byte vector at `size x size`.
#[cfg(any(windows, test))]
pub fn render_source_png(size: u32, source: &IconSource) -> Option<Vec<u8>> {
    let rgba = render_source_rgba(size, source)?;
    let mut png = Vec::new();
    image::codecs::png::PngEncoder::new(&mut png)
        .write_image(&rgba, size, size, image::ExtendedColorType::Rgba8)
        .ok()?;
    Some(png)
}

#[cfg(test)]
pub(crate) fn render_png(
    size: u32,
    accent: slint::Color,
    foreground: slint::Color,
) -> Option<Vec<u8>> {
    render_source_png(size, &IconSource::from_colors(accent, foreground))
}

/// Renders `source` at `size x size` RGBA8, optionally compositing the
/// top-right unread badge (`1..=9` or `10` = `9+`) with a clean transparent gap.
#[cfg(any(windows, test))]
pub fn render_source_with_badge_rgba(
    size: u32,
    source: &IconSource,
    bucket: u8,
) -> Option<Vec<u8>> {
    if bucket == 0 {
        return render_source_rgba(size, source);
    }
    match source {
        IconSource::Logo { accent, foreground } => render_logo_with_badge_rgba(
            size,
            slint::Color::from_argb_encoded(*accent),
            slint::Color::from_argb_encoded(*foreground),
            bucket,
        ),
        IconSource::Custom { .. } => {
            let base = render_source_rgba(size, source)?;
            Some(compose_taskbar_badge(&base, size, bucket))
        }
    }
}

#[cfg(any(windows, test))]
fn render_logo_with_badge_rgba(
    size: u32,
    accent: slint::Color,
    foreground: slint::Color,
    bucket: u8,
) -> Option<Vec<u8>> {
    let base = themed_svg_sized(size, accent, foreground);
    let (badge, overlay) = badge_parts(size, bucket)?;
    let start_tag_end = base.find('>')? + 1;
    let close_idx = base.rfind("</svg>")?;
    let head = &base[..start_tag_end];
    let inner = &base[start_tag_end..close_idx];
    let svg = format!(
        r##"{head}<defs><mask id="badge-cut"><rect x="12" y="12" width="78" height="78" fill="#ffffff"/>{badge} fill="#000000" stroke="#000000" stroke-width="6"/></mask></defs><g mask="url(#badge-cut)">{inner}</g>{overlay}</svg>"##
    );
    slint::Image::load_from_svg_data(svg.as_bytes())
        .ok()?
        .to_rgba8()
        .map(|buf| buf.as_bytes().to_vec())
}

/// Alpha-composites an unread counter badge (`1..=9` or `10` = `9+`) onto the
/// top-right corner of a `side x side` RGBA8 icon buffer with a transparent
/// cutout gap around the pill.
#[cfg(any(windows, test))]
pub fn compose_taskbar_badge(base_rgba: &[u8], side: u32, bucket: u8) -> Vec<u8> {
    let mut out = base_rgba.to_vec();
    if bucket == 0 || side == 0 || out.len() != (side as usize) * (side as usize) * 4 {
        return out;
    }
    let Some((badge, overlay_body)) = badge_parts(side, bucket) else {
        return out;
    };
    let cutout_svg = format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="{side}" height="{side}" viewBox="12 12 78 78">{badge} fill="#ffffff" stroke="#ffffff" stroke-width="6"/></svg>"##
    );
    if let Some(mask) = slint::Image::load_from_svg_data(cutout_svg.as_bytes())
        .ok()
        .and_then(|img| img.to_rgba8())
    {
        cutout_rgba(&mut out, mask.as_bytes());
    }
    let overlay_svg = format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="{side}" height="{side}" viewBox="12 12 78 78">{overlay_body}</svg>"##
    );
    let Some(overlay) = slint::Image::load_from_svg_data(overlay_svg.as_bytes())
        .ok()
        .and_then(|img| img.to_rgba8())
    else {
        return out;
    };
    blend_rgba(&mut out, overlay.as_bytes());
    out
}

#[cfg(any(windows, test))]
fn cutout_rgba(dst: &mut [u8], mask: &[u8]) {
    for (d, m) in dst.chunks_exact_mut(4).zip(mask.chunks_exact(4)) {
        let ma = u32::from(m[3]);
        if ma == 0 {
            continue;
        }
        if ma == 255 {
            d.copy_from_slice(&[0, 0, 0, 0]);
            continue;
        }
        let keep = 255 - ma;
        let out_a = ((u32::from(d[3]) * keep + 127) / 255) as u8;
        if out_a == 0 {
            d.copy_from_slice(&[0, 0, 0, 0]);
        } else {
            d[3] = out_a;
        }
    }
}

/// Alpha-composites a red unread indicator dot onto the top-right corner of
/// a custom `side x side` tray icon.
pub fn compose_tray_unread_dot(base_rgba: &[u8], side: u32) -> Vec<u8> {
    let mut out = base_rgba.to_vec();
    if side == 0 || out.len() != (side as usize) * (side as usize) * 4 {
        return out;
    }
    let svg = format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="{side}" height="{side}" viewBox="0 0 100 100"><circle cx="74" cy="26" r="22" fill="#111215" /><circle cx="74" cy="26" r="16" fill="#f0545e" /></svg>"##
    );
    if let Some(overlay) = slint::Image::load_from_svg_data(svg.as_bytes())
        .ok()
        .and_then(|img| img.to_rgba8())
    {
        blend_rgba(&mut out, overlay.as_bytes());
    }
    out
}

fn blend_rgba(dst: &mut [u8], src: &[u8]) {
    for (d, s) in dst.chunks_exact_mut(4).zip(src.chunks_exact(4)) {
        let sa = u32::from(s[3]);
        if sa == 0 {
            continue;
        }
        if sa == 255 {
            d.copy_from_slice(s);
            continue;
        }
        let inv = 255 - sa;
        let da = u32::from(d[3]);
        let dst_weight = (da * inv + 127) / 255;
        let out_a = sa + dst_weight;
        if out_a == 0 {
            d.copy_from_slice(&[0, 0, 0, 0]);
            continue;
        }
        for c in 0..3 {
            let num = u32::from(s[c]) * sa + u32::from(d[c]) * dst_weight;
            d[c] = ((num + out_a / 2) / out_a).min(255) as u8;
        }
        d[3] = out_a.min(255) as u8;
    }
}

#[cfg(any(windows, test))]
// Outlines from Atkinson Hyperlegible Next Bold, centered at the origin.
const BADGE_DIGITS: [(&str, f32); 9] = [
    (
        "M1.4 48.3V-18.1H-21.3V-34.2Q-13.8 -34.2 -8.6 -35.1Q-3.4 -36 0.2 -38.9Q3.8 -41.9 6.4 -48.3H21.3V48.3Z",
        42.6,
    ),
    (
        "M-36.6 48.3V31.5Q-22.3 21.2 -10.5 11.8Q1.2 2.5 8.3 -6.1Q15.4 -14.7 15.4 -22.4Q15.4 -28.5 11.3 -31.6Q7.2 -34.8 1.2 -34.8Q-3.8 -34.8 -8.4 -32.1Q-12.9 -29.3 -14.5 -22.1L-33 -28.8Q-29.4 -38.9 -20.1 -44.4Q-10.8 -50 2.1 -50Q11.8 -50 19.4 -46.7Q27 -43.5 31.4 -37.3Q35.8 -31.1 35.8 -22.1Q35.8 -12 30 -3Q24.2 5.9 13.7 14.5Q3.3 23 -10.8 31.4H36.6V48.3Z",
        73.3,
    ),
    (
        "M-0.4 50Q-13.2 50 -23 44.4Q-32.9 38.9 -37 27.7L-18.5 21.2Q-16.8 28.3 -11.6 31.6Q-6.5 34.8 0 34.8Q7.4 34.8 11.8 31.1Q16.3 27.3 16.3 20.5Q16.3 14.9 13.2 11.6Q10 8.4 4.6 7Q-0.9 5.6 -7.7 5.6H-11.3V-9H-7.7Q2.6 -9 8.7 -12.6Q14.9 -16.3 14.9 -22.8Q14.9 -28.8 10.1 -31.8Q5.3 -34.8 -0.9 -34.8Q-6.9 -34.8 -11.6 -31.9Q-16.2 -28.9 -17.6 -22.1L-35.8 -28.8Q-33.2 -36 -27.8 -40.7Q-22.4 -45.4 -15.2 -47.7Q-7.9 -50 0.1 -50Q9 -50 17 -47.3Q25 -44.7 30.1 -39Q35.1 -33.4 35.1 -24.6Q35.1 -16.3 30.6 -10.8Q26.2 -5.2 19.1 -2.5Q28.2 0.6 32.6 6.8Q37 13 37 20.2Q37 30.2 31.7 36.8Q26.4 43.5 17.8 46.7Q9.2 50 -0.4 50Z",
        74.0,
    ),
    (
        "M6.4 48.3V27.2H-40.7V12L6.4 -48.3H26.5V9.4H40.7V27.2H26.5V48.3ZM-18.9 9.4H6.4V-21.8Z",
        81.4,
    ),
    (
        "M-1 50Q-14 50 -23.5 44.2Q-32.9 38.4 -37.1 27.9L-19.4 21.5Q-17.3 28.8 -12.7 31.8Q-8.1 34.8 -2 34.8Q5.8 34.8 11.1 30.1Q16.3 25.3 16.3 16.3Q16.3 10.1 13.7 6Q11.1 1.9 7.1 -0.1Q3 -2 -1.6 -2Q-7.4 -2 -11.6 0.7Q-15.8 3.3 -18.1 7.7L-36.1 1.2L-30.1 -48.3H32.8V-31.5H-13.4L-15.9 -11.7Q-12.4 -14.5 -7 -15.8Q-1.6 -17.2 3.8 -17.2Q12.3 -17.2 19.9 -13.4Q27.6 -9.7 32.4 -2.2Q37.1 5.2 37.1 16.3Q37.1 27.5 31.8 34.9Q26.4 42.3 17.8 46.2Q9.1 50 -1 50Z",
        74.3,
    ),
    (
        "M0.7 50Q-12.3 50 -20.8 43.9Q-29.3 37.7 -33.5 27.2Q-37.6 16.6 -37.6 3.3Q-37.6 -7.5 -35.3 -17.1Q-33.1 -26.7 -28.3 -34.2Q-23.4 -41.6 -15.6 -45.8Q-7.8 -50 3.3 -50Q15.2 -50 22.3 -45.6Q29.3 -41.2 33.1 -34.2L14.9 -27.7Q13.3 -31.1 9.8 -32.9Q6.4 -34.8 2 -34.8Q-6.4 -34.8 -11.5 -27.9Q-16.6 -21 -16.8 -7.9Q-13.4 -11.7 -7.8 -14.3Q-2.2 -16.9 5.3 -16.9Q14.3 -16.9 21.6 -12.8Q28.9 -8.7 33.2 -1.3Q37.6 6.1 37.6 15.6Q37.6 25.6 32.8 33.4Q28 41.2 19.7 45.6Q11.4 50 0.7 50ZM0.6 34.7Q8.1 34.7 12.4 29.7Q16.8 24.7 16.8 16.6Q16.8 8.7 12.4 3.6Q8.1 -1.4 0.4 -1.4Q-7.1 -1.4 -11.6 3.5Q-16 8.4 -16 16.6Q-16 24.7 -11.6 29.7Q-7.1 34.7 0.6 34.7Z",
        75.1,
    ),
    (
        "M-25.4 48.3 14.2 -31.4H-35.6V-48.3H35.6V-31.4L-2.1 48.3Z",
        71.2,
    ),
    (
        "M0 50Q-11.1 50 -19.9 46.3Q-28.8 42.6 -33.9 35.8Q-39 29 -39 19.4Q-39 10.7 -34.7 4.6Q-30.3 -1.4 -22.3 -5.9Q-24.7 -9.4 -26.2 -13.6Q-27.6 -17.8 -27.6 -22.4Q-27.6 -30.1 -24.1 -36.3Q-20.5 -42.5 -14.3 -46.2Q-8.1 -50 0 -50Q8.1 -50 14.3 -46.2Q20.5 -42.5 24.1 -36.3Q27.6 -30.1 27.6 -22.4Q27.6 -17.8 26.2 -13.6Q24.7 -9.4 22.3 -5.9Q30.3 -1.6 34.7 4.6Q39 10.7 39 19.4Q39 29 33.9 35.8Q28.8 42.6 19.9 46.3Q11.1 50 0 50ZM0 -11.4Q4.5 -11.4 7.7 -14.6Q11 -17.8 11 -22.3Q11 -26.9 7.7 -30.1Q4.5 -33.2 0 -33.2Q-4.5 -33.2 -7.7 -30.1Q-11 -26.9 -11 -22.3Q-11 -17.8 -7.7 -14.6Q-4.5 -11.4 0 -11.4ZM0 33.2Q8.1 33.2 13.1 29.3Q18.1 25.3 18.1 18.9Q18.1 12.4 13.1 8.7Q8.1 5.1 0 5.1Q-8.1 5.1 -13.1 8.7Q-18.1 12.4 -18.1 18.9Q-18.1 25.3 -13.1 29.3Q-8.1 33.2 0 33.2Z",
        78.0,
    ),
    (
        "M-14.6 48.3 1.6 20.1Q-8.4 20.5 -16.7 16Q-25 11.4 -30 3.3Q-35 -4.8 -35 -14.7Q-35 -24.3 -30.3 -32.2Q-25.6 -40.2 -17.7 -44.9Q-9.8 -49.6 -0.1 -49.6Q9.5 -49.6 17.6 -44.9Q25.6 -40.2 30.3 -32.2Q35 -24.3 35 -14.7Q35 -9.1 33.2 -3.3Q31.4 2.6 26.9 11L6.6 48.3ZM0.1 2.3Q4.8 2.3 8.6 0Q12.4 -2.3 14.7 -6.1Q17.1 -10 17.1 -14.6Q17.1 -18.4 15 -22.3Q13 -26.3 9.2 -28.9Q5.3 -31.5 0 -31.5Q-5.1 -31.5 -8.8 -29.1Q-12.6 -26.7 -14.7 -22.9Q-16.8 -19.1 -16.8 -14.6Q-16.8 -9.7 -14.4 -5.9Q-12 -2 -8.1 0.1Q-4.2 2.3 0.1 2.3Z",
        69.9,
    ),
];

#[cfg(any(windows, test))]
const BADGE_PLUS: (&str, f32) = (
    "M-8.6 35.8V8.5H-36.8V-8.7H-8.6V-35.8H8.6V-8.7H36.8V8.5H8.6V35.8Z",
    73.6,
);

#[cfg(any(windows, test))]
fn badge_label(bucket: u8, x: f32, y: f32, height: f32) -> String {
    let (digit, digit_width) = BADGE_DIGITS[usize::from(bucket.min(9) - 1)];
    let scale = height / 100.0;
    if bucket <= 9 {
        // The stem of 1 puts its ink off-center even when its bounds are centered.
        let (x, y) = if bucket == 1 {
            (x - 7.5 * scale, y + 4.0 * scale)
        } else {
            (x, y)
        };
        return format!(
            r##"<path transform="translate({x} {y}) scale({scale})" fill="#ffffff" d="{digit}"/>"##
        );
    }
    let (plus, plus_width) = BADGE_PLUS;
    let digit_x = -(24.0 + plus_width) / 2.0;
    let plus_x = (24.0 + digit_width) / 2.0;
    format!(
        r##"<g transform="translate({x} {y}) scale({scale})" fill="#ffffff"><path transform="translate({digit_x} 0)" d="{digit}"/><path transform="translate({plus_x} 0)" d="{plus}"/></g>"##
    )
}

#[cfg(any(windows, test))]
fn badge_parts(side: u32, bucket: u8) -> Option<(String, String)> {
    if bucket == 0 {
        return None;
    }
    // At small icon sizes the regular glyph can fall between pixels.
    let (height, label_height) = match (bucket > 9, side < 24) {
        (_, true) => (34, 26.0),
        (true, false) => (31, 22.0),
        (false, false) => (32, 22.0),
    };
    let width = if bucket > 9 { 43 } else { height };
    let left = 90 - width;
    let radius = height as f32 / 2.0;
    let center_x = left as f32 + width as f32 / 2.0;
    let center_y = 12.0 + radius;
    let badge = if bucket > 9 {
        format!(r#"<rect x="{left}" y="12" width="{width}" height="{height}" rx="{radius}""#)
    } else {
        format!(r#"<circle cx="{center_x}" cy="{center_y}" r="{radius}""#)
    };
    let label = badge_label(bucket, center_x, center_y, label_height);
    let overlay = format!(r##"{badge} fill="#d12c43"/>{label}"##);
    Some((badge, overlay))
}

/// Renders a full-canvas taskbar overlay badge for ITaskbarList3::SetOverlayIcon.
#[cfg(any(windows, test))]
pub fn render_taskbar_overlay_rgba(size: u32, bucket: u8) -> Option<Vec<u8>> {
    if bucket == 0 || size == 0 {
        return None;
    }
    let (shape, height) = if bucket > 9 {
        (
            r##"<rect x="6" y="14" width="88" height="72" rx="36" fill="#d12c43"/>"##,
            47.0,
        )
    } else {
        (r##"<circle cx="50" cy="50" r="36" fill="#d12c43"/>"##, 51.0)
    };
    let label = badge_label(bucket, 50.0, 50.0, height);
    let svg = format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="{size}" height="{size}" viewBox="0 0 100 100">{shape}{label}</svg>"#
    );
    slint::Image::load_from_svg_data(svg.as_bytes())
        .ok()?
        .to_rgba8()
        .map(|buf| buf.as_bytes().to_vec())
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
    use std::sync::Mutex;

    static LINUX_SOURCE: Mutex<Option<super::IconSource>> = Mutex::new(None);

    pub fn set_source(source: super::IconSource) {
        *LINUX_SOURCE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(source);
    }

    /// X11 shows the window's own icon where the desktop entry isn't
    /// installed; Wayland takes the icon only from the entry, and ignores it.
    pub fn attributes(attributes: WindowAttributes) -> WindowAttributes {
        let source = LINUX_SOURCE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
            .unwrap_or_default();
        let icon = super::render_source_rgba(super::TARGET_ICON_SIZE, &source).and_then(|pixels| {
            Icon::from_rgba(pixels, super::TARGET_ICON_SIZE, super::TARGET_ICON_SIZE).ok()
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
        atomic::{AtomicU8, AtomicU64, Ordering},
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
    static DESIRED_BADGE_BUCKET: AtomicU8 = AtomicU8::new(0);
    static DESIRED_BADGE_COUNT: AtomicU64 = AtomicU64::new(0);
    static APPLIED_BADGE_BUCKET: AtomicU8 = AtomicU8::new(0);
    static ICON_SOURCE: Mutex<Option<super::IconSource>> = Mutex::new(None);
    static WINDOW_ICONS: Mutex<(isize, isize)> = Mutex::new((0, 0));
    static OVERLAY_ICON: Mutex<isize> = Mutex::new(0);

    thread_local! {
        static TASKBAR_LIST: std::cell::RefCell<Option<windows::Win32::UI::Shell::ITaskbarList3>> =
            const { std::cell::RefCell::new(None) };
    }

    fn current_source() -> super::IconSource {
        ICON_SOURCE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
            .unwrap_or_default()
    }

    pub fn set_initial_source(source: super::IconSource) {
        *ICON_SOURCE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(source.clone());
        crate::notify::set_icon_source(source);
    }

    fn rgba_to_hicon(pixels: &[u8], side: u32) -> HICON {
        let mut colour = Vec::with_capacity(pixels.len());
        for px in pixels.chunks_exact(4) {
            colour.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
        }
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

    fn create_hicon(metric: SYSTEM_METRICS_INDEX, source: &super::IconSource) -> HICON {
        // SAFETY: GetSystemMetrics only reads a system metric.
        let side = (unsafe { GetSystemMetrics(metric) } as u32).clamp(16, 256);
        let Some(pixels) = super::render_source_rgba(side, source) else {
            return std::ptr::null_mut();
        };
        rgba_to_hicon(&pixels, side)
    }

    fn create_overlay_hicon(bucket: u8) -> HICON {
        if bucket == 0 {
            return std::ptr::null_mut();
        }
        // SAFETY: GetSystemMetrics only reads a system metric.
        let side = (unsafe { GetSystemMetrics(SM_CXSMICON) } as u32).clamp(16, 64);
        let Some(pixels) = super::render_taskbar_overlay_rgba(side, bucket) else {
            return std::ptr::null_mut();
        };
        rgba_to_hicon(&pixels, side)
    }

    fn create_taskbar_list() -> Option<windows::Win32::UI::Shell::ITaskbarList3> {
        use windows::Win32::{
            Foundation::RPC_E_CHANGED_MODE,
            System::Com::{
                CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
            },
            UI::Shell::{ITaskbarList3, TaskbarList},
        };
        // SAFETY: standard STA initialization on the UI thread; `S_FALSE` and
        // `RPC_E_CHANGED_MODE` indicate COM is already initialized on this thread.
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        if hr.is_err() && hr != RPC_E_CHANGED_MODE {
            tracing::debug!(
                hresult = format!("{hr:?}"),
                "CoInitializeEx failed for taskbar overlay"
            );
            return None;
        }
        // SAFETY: TaskbarList is a standard in-process shell COM class.
        let taskbar: ITaskbarList3 =
            unsafe { CoCreateInstance(&TaskbarList, None, CLSCTX_INPROC_SERVER) }.ok()?;
        // SAFETY: HrInit must be called once before any ITaskbarList3 methods.
        unsafe { taskbar.HrInit() }.ok()?;
        Some(taskbar)
    }

    fn set_overlay_icon_hwnd(hwnd: HWND, overlay: HICON, description: Option<&[u16]>) -> bool {
        use windows::{
            Win32::{Foundation::HWND as WinHwnd, UI::WindowsAndMessaging::HICON as WinHicon},
            core::PCWSTR,
        };
        let desc = match description {
            Some(wide) => PCWSTR::from_raw(wide.as_ptr()),
            None => PCWSTR::null(),
        };
        TASKBAR_LIST.with(|cell| {
            let mut slot = cell.borrow_mut();
            for attempt in 0..2 {
                if slot.is_none() {
                    *slot = create_taskbar_list();
                }
                let Some(taskbar) = slot.as_ref() else {
                    return false;
                };
                // SAFETY: `hwnd` is a valid live window belonging to this thread,
                // `overlay` is either null or a live `HICON`, and `desc` is either
                // null or points to a null-terminated UTF-16 buffer alive across this call.
                match unsafe { taskbar.SetOverlayIcon(WinHwnd(hwnd), WinHicon(overlay), desc) } {
                    Ok(()) => return true,
                    Err(error) => {
                        *slot = None;
                        if attempt == 1 {
                            tracing::debug!(%error, "ITaskbarList3::SetOverlayIcon failed");
                        }
                    }
                }
            }
            false
        })
    }

    fn apply_taskbar_overlay(
        window: &yapfast_ui::YapfastWindow,
        bucket: u8,
        count: u64,
        force: bool,
    ) {
        if !force && APPLIED_BADGE_BUCKET.load(Ordering::Relaxed) == bucket {
            return;
        }
        let overlay = create_overlay_hicon(bucket);
        if bucket > 0 && overlay.is_null() {
            return;
        }
        let description: Option<Vec<u16>> = (bucket > 0).then(|| {
            let shown = count.max(u64::from(bucket));
            let text = format!("{shown} unread");
            text.encode_utf16().chain(Some(0)).collect()
        });
        let mut applied = false;
        let _ = window.window().with_winit_window(|winit| {
            let Ok(handle) = winit.window_handle() else {
                return;
            };
            let RawWindowHandle::Win32(win32) = handle.as_raw() else {
                return;
            };
            let hwnd = win32.hwnd.get() as HWND;
            applied = set_overlay_icon_hwnd(hwnd, overlay, description.as_deref());
        });
        if !applied {
            if !overlay.is_null() {
                // SAFETY: unapplied handle created above must be freed immediately.
                unsafe { DestroyIcon(overlay) };
            }
            return;
        }
        APPLIED_BADGE_BUCKET.store(bucket, Ordering::Relaxed);
        let old_overlay = {
            let mut slot = OVERLAY_ICON
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            std::mem::replace(&mut *slot, overlay as isize)
        };
        if old_overlay != 0 {
            // SAFETY: previous overlay icon has been replaced on the taskbar.
            unsafe { DestroyIcon(old_overlay as HICON) };
        }
    }

    fn apply_handles(
        window: &yapfast_ui::YapfastWindow,
        small: Option<HICON>,
        large: Option<HICON>,
    ) {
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
                if let Some(small) = small
                    && !small.is_null()
                {
                    SendMessageW(hwnd, WM_SETICON, ICON_SMALL as usize, small as isize);
                    SetClassLongPtrW(hwnd, GCLP_HICONSM, small as isize);
                }
                if let Some(large) = large
                    && !large.is_null()
                {
                    SendMessageW(hwnd, WM_SETICON, ICON_BIG as usize, large as isize);
                    SetClassLongPtrW(hwnd, GCLP_HICON, large as isize);
                }
            }
            applied = true;
        });
        if !applied {
            // SAFETY: unapplied handles created above must be freed immediately.
            unsafe {
                if let Some(small) = small
                    && !small.is_null()
                {
                    DestroyIcon(small);
                }
                if let Some(large) = large
                    && !large.is_null()
                {
                    DestroyIcon(large);
                }
            }
            return;
        }
        let mut slot = WINDOW_ICONS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let old_small = match small {
            Some(h) if !h.is_null() => std::mem::replace(&mut slot.0, h as isize),
            _ => 0,
        };
        let old_large = match large {
            Some(h) if !h.is_null() => std::mem::replace(&mut slot.1, h as isize),
            _ => 0,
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

    pub fn reapply_window_icon(window: &yapfast_ui::YapfastWindow) {
        let source = current_source();
        let small = create_hicon(SM_CXSMICON, &source);
        let large = create_hicon(SM_CXICON, &source);
        apply_handles(window, Some(small), Some(large));
        let bucket = DESIRED_BADGE_BUCKET.load(Ordering::Relaxed);
        let count = DESIRED_BADGE_COUNT.load(Ordering::Relaxed);
        apply_taskbar_overlay(window, bucket, count, true);
    }

    pub fn set_unread_badge(window: &yapfast_ui::YapfastWindow, count: u64) {
        let next = super::badge_bucket(count);
        DESIRED_BADGE_BUCKET.store(next, Ordering::Relaxed);
        DESIRED_BADGE_COUNT.store(count, Ordering::Relaxed);
        apply_taskbar_overlay(window, next, count, false);
    }

    pub fn cleanup_window_icons() {
        let (old_small, old_large) = {
            let mut slot = WINDOW_ICONS
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            (
                std::mem::replace(&mut slot.0, 0),
                std::mem::replace(&mut slot.1, 0),
            )
        };
        let old_overlay = {
            let mut slot = OVERLAY_ICON
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            std::mem::replace(&mut *slot, 0)
        };
        APPLIED_BADGE_BUCKET.store(0, Ordering::Relaxed);
        // SAFETY: called during window teardown or shutdown once the handles are no longer used.
        unsafe {
            if old_small != 0 {
                DestroyIcon(old_small as HICON);
            }
            if old_large != 0 {
                DestroyIcon(old_large as HICON);
            }
            if old_overlay != 0 {
                DestroyIcon(old_overlay as HICON);
            }
        }
    }

    pub fn detach_window_icons(window: &yapfast_ui::YapfastWindow) {
        let _ = window.window().with_winit_window(|winit| {
            let Ok(handle) = winit.window_handle() else {
                return;
            };
            let RawWindowHandle::Win32(win32) = handle.as_raw() else {
                return;
            };
            let hwnd = win32.hwnd.get() as HWND;
            set_overlay_icon_hwnd(hwnd, std::ptr::null_mut(), None);
            // SAFETY: `hwnd` is a valid live window handle belonging to this thread;
            // clearing both window and class icon slots ensures no dangling `HICON`
            // remains after `cleanup_window_icons` calls `DestroyIcon`.
            unsafe {
                SendMessageW(hwnd, WM_SETICON, ICON_SMALL as usize, 0);
                SendMessageW(hwnd, WM_SETICON, ICON_BIG as usize, 0);
                SetClassLongPtrW(hwnd, GCLP_HICONSM, 0);
                SetClassLongPtrW(hwnd, GCLP_HICON, 0);
            }
        });
        APPLIED_BADGE_BUCKET.store(0, Ordering::Relaxed);
    }

    fn icon_at(metric: SYSTEM_METRICS_INDEX, source: &super::IconSource) -> Option<Icon> {
        // SAFETY: GetSystemMetrics only reads a setting.
        let side = (unsafe { GetSystemMetrics(metric) } as u32).clamp(16, 256);
        super::render_source_rgba(side, source)
            .and_then(|pixels| Icon::from_rgba(pixels, side, side).ok())
            .or_else(|| Icon::from_resource(ICON, Some(PhysicalSize::new(side, side))).ok())
    }

    pub fn apply_icon_source(
        window: &yapfast_ui::YapfastWindow,
        source: super::IconSource,
        write_disk: bool,
    ) {
        apply_icon_source_inner(window, source, write_disk, true);
    }

    pub fn apply_icon_source_without_reapply(
        window: &yapfast_ui::YapfastWindow,
        source: super::IconSource,
        write_disk: bool,
    ) {
        apply_icon_source_inner(window, source, write_disk, false);
    }

    /// Resolves Windows PowerShell strictly under System32 without relative PATH/CWD lookup.
    pub fn system_powershell_path() -> anyhow::Result<std::path::PathBuf> {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetSystemDirectoryW(lp_buffer: *mut u16, u_size: u32) -> u32;
        }
        let mut buf = vec![0u16; 260];
        let dir = loop {
            // SAFETY: `buf` is a writable UTF-16 buffer of `buf.len()` elements.
            let len = unsafe { GetSystemDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
            if len == 0 {
                let root = std::env::var_os("SystemRoot")
                    .map(std::path::PathBuf::from)
                    .filter(|p| p.is_absolute())
                    .ok_or_else(|| anyhow::anyhow!("could not resolve Windows system directory"))?;
                break root.join("System32");
            }
            if len < buf.len() {
                use std::os::windows::ffi::OsStringExt;
                break std::path::PathBuf::from(std::ffi::OsString::from_wide(&buf[..len]));
            }
            buf.resize(len + 1, 0);
        };
        let path = dir.join(r"WindowsPowerShell\v1.0\powershell.exe");
        if !path.is_absolute() || !path.is_file() {
            anyhow::bail!("Windows PowerShell not found at {}", path.display());
        }
        Ok(path)
    }

    fn apply_icon_source_inner(
        window: &yapfast_ui::YapfastWindow,
        source: super::IconSource,
        write_disk: bool,
        reapply: bool,
    ) {
        use std::os::windows::process::CommandExt;

        set_initial_source(source.clone());
        if reapply {
            reapply_window_icon(window);
        }
        if !write_disk || cfg!(test) {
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
        let path = directory.join(format!("{}.ico", source.cache_tag()));
        if !path.exists() {
            let (Some(png16), Some(png32), Some(png48), Some(png64), Some(png256)) = (
                super::render_source_png(16, &source),
                super::render_source_png(32, &source),
                super::render_source_png(48, &source),
                super::render_source_png(64, &source),
                super::render_source_png(256, &source),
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
            let Ok(powershell) = system_powershell_path() else {
                return;
            };
            let updated = std::process::Command::new(powershell)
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
                // Cache (exe, ico_path) regardless of whether any `.lnk` existed so
                // portable/dev launches do not re-spawn PowerShell on every cold start.
                let _ = std::fs::write(&applied_path, expected_applied);
                super::prune_old_icons(&directory, &path);
                if refreshed {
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
    /// the size Windows draws it for the saved theme. Unread badges are drawn
    /// separately through `ITaskbarList3::SetOverlayIcon` once the HWND exists.
    pub fn attributes(attributes: WindowAttributes) -> WindowAttributes {
        let source = current_source();
        attributes
            .with_window_icon(icon_at(SM_CXSMICON, &source))
            .with_taskbar_icon(icon_at(SM_CXICON, &source))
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

    #[test]
    fn badge_bucket_maps_counts_to_expected_slots() {
        assert_eq!(super::badge_bucket(0), 0);
        for n in 1..=9 {
            assert_eq!(super::badge_bucket(n), n as u8);
        }
        assert_eq!(super::badge_bucket(10), 10);
        assert_eq!(super::badge_bucket(999), 10);
    }

    #[test]
    fn taskbar_badge_one_centers_its_ink_in_the_circle() {
        let check_ink = |rgba: &[u8], side: u32, center: (f32, f32)| {
            let mut weight = 0.0;
            let mut sum_x = 0.0;
            let mut sum_y = 0.0;
            for (index, pixel) in rgba.chunks_exact(4).enumerate() {
                let ink = f32::from(pixel[1].saturating_sub(0x2c)) * f32::from(pixel[3]);
                let (x, y) = (index as u32 % side, index as u32 / side);
                weight += ink;
                sum_x += (x as f32 + 0.5) * ink;
                sum_y += (y as f32 + 0.5) * ink;
            }
            assert!(weight > 0.0);
            let (x, y) = (sum_x / weight, sum_y / weight);
            assert!(
                (x - center.0).abs() < 0.55 && (y - center.1).abs() < 0.55,
                "ink center ({x}, {y}) at {side}px, expected {center:?}"
            );
        };
        for side in [16_u32, 24, 32, 64] {
            let image = super::render_taskbar_overlay_rgba(side, 1).unwrap();
            let halfway = side as f32 / 2.0;
            check_ink(&image, side, (halfway, halfway));

            let radius = if side < 24 { 17.0 } else { 16.0 };
            let scale = side as f32 / 78.0;
            let image = super::compose_taskbar_badge(&vec![0; (side * side * 4) as usize], side, 1);
            check_ink(&image, side, ((78.0 - radius) * scale, radius * scale));
        }
    }

    #[test]
    fn taskbar_badge_renders_top_right_with_cutout_gap_and_distinct_nine_plus() {
        let px = |buf: &[u8], side: u32, x: u32, y: u32| -> [u8; 4] {
            let i = ((y * side + x) * 4) as usize;
            [buf[i], buf[i + 1], buf[i + 2], buf[i + 3]]
        };
        let is_red = |c: [u8; 4]| c[3] > 180 && c[0] > 160 && c[1] < 90 && c[2] < 110;
        let is_white = |c: [u8; 4]| c[3] > 180 && c[0] > 180 && c[1] > 180 && c[2] > 180;

        // 1. Custom solid image preserves non-badge area, draws red pill in top-right,
        //    and cuts a transparent gap around the pill border.
        let side = 64u32;
        let mut solid = Vec::with_capacity((side * side * 4) as usize);
        for _ in 0..(side * side) {
            solid.extend_from_slice(&[40, 120, 220, 255]);
        }
        let with_three = super::compose_taskbar_badge(&solid, side, 3);
        let with_plus = super::compose_taskbar_badge(&solid, side, 10);
        let with_plus_slice = with_plus.as_slice();
        assert_ne!(with_three, with_plus);
        // Bottom-right must stay untouched blue.
        assert_eq!(px(with_plus_slice, side, 56, 56), [40, 120, 220, 255]);
        // Top-right has red pill pixels.
        let top_right_reds = (side / 2..side)
            .flat_map(|x| (0..side / 2).map(move |y| px(with_plus_slice, side, x, y)))
            .filter(|&c| is_red(c))
            .count();
        assert!(
            top_right_reds > 80,
            "expected red pill in top-right, got {top_right_reds}"
        );
        // Transparent cutout gap around the pill (just below y=43 -> around y=27 on 64px).
        let cutout_gap_pixels = (side / 2..side)
            .flat_map(|x| (0..side * 2 / 3).map(move |y| px(with_plus_slice, side, x, y)))
            .filter(|c| c[3] < 32)
            .count();
        assert!(
            cutout_gap_pixels > 20,
            "expected transparent cutout gap around custom icon pill, got {cutout_gap_pixels}"
        );

        // 2. Logo source keeps custom theme colour while rendering SVG-masked top-right badge,
        //    and `9` and `+` remain clearly separated by a non-white column at 24/32/48/64px.
        let themed = super::IconSource::from_colors(
            slint::Color::from_rgb_u8(0x55, 0xaa, 0xff),
            slint::Color::from_rgb_u8(0x10, 0x10, 0x18),
        );
        for check_side in [24u32, 32, 48, 64] {
            let rendered = super::render_source_with_badge_rgba(check_side, &themed, 10).unwrap();
            let rendered_slice = rendered.as_slice();
            // Theme accent preserved in lower-left of the star.
            let has_theme_blue = (0..check_side)
                .flat_map(|x| {
                    (check_side / 2..check_side).map(move |y| px(rendered_slice, check_side, x, y))
                })
                .any(|c| c[3] > 200 && c[2] > 200 && c[0] < 120);
            assert!(has_theme_blue, "theme icon colour lost at {check_side}px");

            // Scan vertical columns inside the pill for white glyph runs (`9` then gap then `+`).
            let pill_x0 = ((47.0 - 12.0) / 78.0 * check_side as f32).floor() as u32;
            let pill_y0 = 0u32;
            let pill_y1 = (((43.0 - 12.0) / 78.0) * check_side as f32).ceil() as u32;
            let mut saw_nine = false;
            let mut saw_gap_after_nine = false;
            let mut saw_plus = false;
            for x in pill_x0..check_side {
                let col_has_white = (pill_y0..pill_y1.min(check_side))
                    .any(|y| is_white(px(rendered_slice, check_side, x, y)));
                let col_has_red = (pill_y0..pill_y1.min(check_side))
                    .any(|y| is_red(px(rendered_slice, check_side, x, y)));
                if col_has_white {
                    if !saw_nine {
                        saw_nine = true;
                    } else if saw_gap_after_nine {
                        saw_plus = true;
                    }
                } else if saw_nine && col_has_red && !saw_plus {
                    saw_gap_after_nine = true;
                }
            }
            assert!(
                saw_nine && saw_gap_after_nine && saw_plus,
                "9 and + merged at {check_side}px (nine={saw_nine}, gap={saw_gap_after_nine}, plus={saw_plus})"
            );
        }

        // 3. Dedicated taskbar overlay icon renders a compact, readable circle/pill
        //    at 16/24/32/48px with distinct digits and 9/+ separation.
        assert!(super::render_taskbar_overlay_rgba(16, 0).is_none());
        for check_side in [16u32, 24, 32, 48] {
            let mut digits = Vec::with_capacity(9);
            for bucket in 1u8..=9 {
                let img = super::render_taskbar_overlay_rgba(check_side, bucket).unwrap();
                assert_eq!(
                    px(&img, check_side, 0, 0)[3],
                    0,
                    "corner must stay transparent"
                );
                let whites = img
                    .chunks_exact(4)
                    .filter(|c| is_white([c[0], c[1], c[2], c[3]]))
                    .count();
                assert!(
                    whites >= 4,
                    "digit {bucket} too faint at {check_side}px: {whites}"
                );
                assert!(!digits.contains(&img), "duplicate glyph for {bucket}");
                digits.push(img);
                let logo =
                    super::render_source_with_badge_rgba(check_side, &themed, bucket).unwrap();
                assert!(
                    logo.chunks_exact(4)
                        .filter(|c| is_white([c[0], c[1], c[2], c[3]]))
                        .count()
                        >= 4,
                    "window badge digit {bucket} too faint at {check_side}px"
                );
            }
            let single = super::render_taskbar_overlay_rgba(check_side, 3).unwrap();
            assert_eq!(single.len(), (check_side * check_side * 4) as usize);
            let plus = super::render_taskbar_overlay_rgba(check_side, 10).unwrap();
            assert_ne!(single, plus);
            let mut saw_nine = false;
            let mut saw_gap = false;
            let mut saw_plus = false;
            for x in 0..check_side {
                let col_has_white = (0..check_side).any(|y| is_white(px(&plus, check_side, x, y)));
                let col_has_red = (0..check_side).any(|y| is_red(px(&plus, check_side, x, y)));
                if col_has_white {
                    if !saw_nine {
                        saw_nine = true;
                    } else if saw_gap {
                        saw_plus = true;
                    }
                } else if saw_nine && col_has_red && !saw_plus {
                    saw_gap = true;
                }
            }
            assert!(
                saw_nine && saw_gap && saw_plus,
                "overlay 9 and + merged at {check_side}px (nine={saw_nine}, gap={saw_gap}, plus={saw_plus})"
            );
        }
    }

    #[test]
    fn custom_tray_unread_dot_is_in_the_upper_right_at_windows_sizes() {
        for size in [16, 32] {
            let base = [40, 80, 160, 255].repeat(size * size);
            let badged = super::compose_tray_unread_dot(&base, size as u32);
            let x = 3 * size / 4;
            let upper = (size / 4 * size + x) * 4;
            let lower = ((size - 1 - size / 4) * size + x) * 4;
            assert_eq!(badged[upper..upper + 4], [0xf0, 0x54, 0x5e, 0xff]);
            assert_eq!(badged[lower..lower + 4], base[lower..lower + 4]);
        }
    }

    #[test]
    fn import_custom_icon_normalizes_formats_and_preserves_existing_on_error() {
        use image::{ImageFormat, Rgba, RgbaImage};

        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("custom.png");

        // Valid PNG (non-square 80x40) -> normalized to 256x256
        let src_png = dir.path().join("input.png");
        let img = RgbaImage::from_pixel(80, 40, Rgba([200, 40, 20, 255]));
        img.save_with_format(&src_png, ImageFormat::Png).unwrap();
        let normalized = super::import_custom_icon(&src_png, &dest).unwrap();
        assert_eq!((normalized.width, normalized.height), (256, 256));
        assert!(dest.exists());

        // Valid JPEG & WebP
        let src_jpg = dir.path().join("input.jpg");
        image::DynamicImage::ImageRgba8(img.clone())
            .to_rgb8()
            .save_with_format(&src_jpg, ImageFormat::Jpeg)
            .unwrap();
        assert_eq!(
            (
                super::import_custom_icon(&src_jpg, &dest).unwrap().width,
                super::import_custom_icon(&src_jpg, &dest).unwrap().height
            ),
            (256, 256)
        );
        let src_webp = dir.path().join("input.webp");
        img.save_with_format(&src_webp, ImageFormat::WebP).unwrap();
        assert_eq!(
            super::import_custom_icon(&src_webp, &dest).unwrap().width,
            256
        );

        // Valid multi-size ICO
        let mut png32 = Vec::new();
        RgbaImage::from_pixel(32, 32, Rgba([10, 200, 30, 255]))
            .write_to(&mut std::io::Cursor::new(&mut png32), ImageFormat::Png)
            .unwrap();
        let mut png64 = Vec::new();
        RgbaImage::from_pixel(64, 64, Rgba([30, 10, 200, 255]))
            .write_to(&mut std::io::Cursor::new(&mut png64), ImageFormat::Png)
            .unwrap();
        let ico = super::build_multi_ico(&[(32, &png32), (64, &png64)]);
        let src_ico = dir.path().join("input.ico");
        std::fs::write(&src_ico, ico).unwrap();
        let ico_pixels = super::import_custom_icon(&src_ico, &dest).unwrap();
        assert_eq!((ico_pixels.width, ico_pixels.height), (256, 256));
        let dest_before_err = std::fs::read(&dest).unwrap();

        // Corrupt file & oversized file must fail without altering `dest`.
        let bad = dir.path().join("bad.png");
        std::fs::write(&bad, b"not an image").unwrap();
        assert!(super::import_custom_icon(&bad, &dest).is_err());
        assert_eq!(std::fs::read(&dest).unwrap(), dest_before_err);

        let too_big = dir.path().join("big.png");
        let f = std::fs::File::create(&too_big).unwrap();
        f.set_len(super::MAX_CUSTOM_ICON_BYTES + 1).unwrap();
        assert!(super::import_custom_icon(&too_big, &dest).is_err());
        assert_eq!(std::fs::read(&dest).unwrap(), dest_before_err);
    }

    #[cfg(windows)]
    #[test]
    fn system_powershell_path_resolves_absolute_system32_binary() {
        let path = super::system_powershell_path().expect("resolve System32 powershell.exe");
        assert!(path.is_absolute());
        assert!(path.is_file());
        let lower = path.to_string_lossy().to_ascii_lowercase();
        assert!(
            lower.ends_with(r"\system32\windowspowershell\v1.0\powershell.exe"),
            "unexpected powershell path: {lower}"
        );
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
