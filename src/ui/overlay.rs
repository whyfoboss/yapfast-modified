//! Lightweight borderless click-through voice overlay (disabled by default).
//!
//! On Windows, uses a pure native Win32 layered popup (`WS_POPUP`,
//! `WS_EX_TOPMOST | WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE`, plus
//! `WS_EX_TRANSPARENT` outside Adjust Position mode) rendered with a Skia CPU
//! premultiplied BGRA surface (`CreateDIBSection`) and presented atomically via
//! `UpdateLayeredWindow(..., ULW_ALPHA)`. This guarantees true per-pixel alpha
//! transparency on BOTH `skia-direct3d` and `skia-software`, zero DWM titlebar
//! buttons or rectangular backing, zero DLL injection (anti-cheat safe for
//! VAC/Vanguard/EAC/BattlEye), zero taskbar/Alt+Tab presence, and 0.00% idle CPU.

use std::fmt::Write as _;
use std::hash::{Hash, Hasher};

use super::*;
use yapfast_ui::OverlayPersonRow;
#[cfg(all(not(windows), not(test)))]
use yapfast_ui::VoiceOverlayWindow;

pub(super) const DEFAULT_OVERLAY_OPACITY: u8 = 72;
pub(super) const MIN_OVERLAY_OPACITY: u8 = 25;
pub(super) const MAX_OVERLAY_OPACITY: u8 = 100;

pub(super) const DEFAULT_OVERLAY_SCALE: u16 = 100;
pub(super) const MIN_OVERLAY_SCALE: u16 = 70;
pub(super) const MAX_OVERLAY_SCALE: u16 = 150;

const BASE_WIDTH: f32 = 280.0;
const BASE_ROW_HEIGHT: f32 = 32.0;
const BASE_ROW_SPACING: f32 = 6.0;
const BASE_OUTER_PAD: f32 = 12.0;
const BASE_EDGE_MARGIN: f32 = 12.0;
#[cfg_attr(test, allow(dead_code))]
const BASE_EDIT_RADIUS: f32 = 14.0;
const MAX_OVERLAY_ROWS: usize = 10;

/// Callback invoked whenever the user finishes (or flushes) a drag in Adjust
/// Position mode: `(normalized_x, normalized_y, optional_monitor_rect)`.
pub(super) type PositionSavedCb = Rc<dyn Fn(f32, f32, Option<[i32; 4]>)>;

/// Callback invoked asynchronously on the UI thread when Windows foreground
/// focus or minimize state changes while the overlay is armed for a running game.
#[cfg_attr(not(all(windows, not(test))), allow(dead_code))]
pub(super) type ForegroundChangedCb = Rc<dyn Fn()>;

/// User configuration and transient edit state for the in-game voice overlay.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct OverlayConfig {
    pub enabled: bool,
    pub speaking_only: bool,
    /// Overlay opacity percentage (`25..=100`, default `72`).
    pub opacity: u8,
    /// Overlay scale percentage (`70..=150`, default `100`).
    pub scale: u16,
    /// Normalized horizontal position in `0.0..=1.0` within the target work area.
    pub pos_x: f32,
    /// Normalized vertical position in `0.0..=1.0` within the target work area.
    pub pos_y: f32,
    /// Monitor rectangle `[left, top, right, bottom]` where the user last dragged
    /// the overlay in Adjust Position mode. Used ONLY as the fallback monitor for
    /// Adjust Position when no game is running; normal in-game mode always follows
    /// the running game's monitor.
    pub monitor_rect: Option<[i32; 4]>,
    /// Interactive Adjust Position drag mode (dashed translucent container, demo rows).
    pub edit_mode: bool,
}

impl Default for OverlayConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            speaking_only: false,
            opacity: DEFAULT_OVERLAY_OPACITY,
            scale: DEFAULT_OVERLAY_SCALE,
            pos_x: 0.0,
            pos_y: 0.0,
            monitor_rect: None,
            edit_mode: false,
        }
    }
}

impl OverlayConfig {
    pub(super) fn sanitized(self) -> Self {
        Self {
            enabled: self.enabled,
            speaking_only: self.speaking_only,
            opacity: self.opacity.clamp(MIN_OVERLAY_OPACITY, MAX_OVERLAY_OPACITY),
            scale: self.scale.clamp(MIN_OVERLAY_SCALE, MAX_OVERLAY_SCALE),
            pos_x: if self.pos_x.is_finite() {
                self.pos_x.clamp(0.0, 1.0)
            } else {
                0.0
            },
            pos_y: if self.pos_y.is_finite() {
                self.pos_y.clamp(0.0, 1.0)
            } else {
                0.0
            },
            monitor_rect: self
                .monitor_rect
                .filter(|&[l, t, r, b]| r > l && b > t && (r - l) >= 320 && (b - t) >= 200),
            edit_mode: self.enabled && self.edit_mode,
        }
    }

    #[cfg_attr(test, allow(dead_code))]
    fn opacity_f32(self) -> f32 {
        f32::from(self.opacity) / 100.0
    }

    #[cfg_attr(test, allow(dead_code))]
    fn scale_f32(self) -> f32 {
        f32::from(self.scale) / 100.0
    }
}

/// Migrates legacy 4-corner index (`0..=3`) to normalized `(x, y)` coordinates.
pub(super) fn normalized_from_corner(corner: u8) -> (f32, f32) {
    match corner {
        1 => (1.0, 0.0),
        2 => (0.0, 1.0),
        3 => (1.0, 1.0),
        _ => (0.0, 0.0),
    }
}

/// Whether the voice overlay session is armed (either in Adjust Position mode,
/// or in a voice channel while a detected game is running).
///
/// While armed in normal in-game mode, the lightweight Win32 foreground hook
/// stays installed and an already-created overlay window is hidden (`SW_HIDE`)
/// without tearing down its HWND/DIB surface when the user Alt+Tabs out of the game.
pub(super) fn should_arm_overlay(
    config: &OverlayConfig,
    voice_active: bool,
    has_real_game: bool,
) -> bool {
    if !config.enabled {
        return false;
    }
    if config.edit_mode {
        return true;
    }
    voice_active && has_real_game
}

/// Whether the voice overlay should currently be displayed on screen.
///
/// - Disabled -> never shown.
/// - Adjust Position (`edit_mode`) -> always shown (with demo rows when not in
///   voice, and even when no game is focused) so the user can drag freely.
/// - Normal in-game mode -> shown ONLY while in a voice channel AND a real game
///   is running AND that game's window is currently the foreground window.
pub(super) fn should_show_overlay(
    config: &OverlayConfig,
    voice_active: bool,
    has_real_game: bool,
    game_focused: bool,
) -> bool {
    if !config.enabled {
        return false;
    }
    if config.edit_mode {
        return true;
    }
    voice_active && has_real_game && game_focused
}

/// Physical screen rectangle in pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ScreenRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl ScreenRect {
    pub(super) fn width(self) -> i32 {
        (self.right - self.left).max(0)
    }

    pub(super) fn height(self) -> i32 {
        (self.bottom - self.top).max(0)
    }

    #[cfg_attr(not(all(windows, not(test))), allow(dead_code))]
    fn as_array(self) -> [i32; 4] {
        [self.left, self.top, self.right, self.bottom]
    }

    fn intersect(self, other: Self) -> Option<Self> {
        let left = self.left.max(other.left);
        let top = self.top.max(other.top);
        let right = self.right.min(other.right);
        let bottom = self.bottom.min(other.bottom);
        (right > left && bottom > top).then_some(Self {
            left,
            top,
            right,
            bottom,
        })
    }
}

/// Computes logical window `(width, height)` for `count` rows at `scale`.
pub(super) fn logical_size(count: usize, scale: f32) -> (f32, f32) {
    let scale = scale.clamp(
        f32::from(MIN_OVERLAY_SCALE) / 100.0,
        f32::from(MAX_OVERLAY_SCALE) / 100.0,
    );
    let rows = count.clamp(1, MAX_OVERLAY_ROWS) as f32;
    let w = (BASE_WIDTH * scale).round();
    let h = ((rows * BASE_ROW_HEIGHT + (rows - 1.0) * BASE_ROW_SPACING + BASE_OUTER_PAD * 2.0)
        * scale)
        .round()
        .clamp((56.0 * scale).round(), (480.0 * scale).round());
    (w, h)
}

/// Resolves the target placement rectangle for an active game on a monitor.
///
/// Fullscreen and borderless-fullscreen games use the full monitor rectangle;
/// windowed games attach inside the clamped visible game window; minimized or
/// not-yet-windowed games fall back to the monitor's work area.
pub(super) fn resolve_game_target_rect(
    monitor_rect: ScreenRect,
    work_rect: ScreenRect,
    window_rect: Option<ScreenRect>,
) -> ScreenRect {
    if let Some(win) = window_rect {
        if win.width() >= monitor_rect.width().saturating_sub(8)
            && win.height() >= monitor_rect.height().saturating_sub(8)
        {
            return monitor_rect;
        }
        if win.width() >= 320
            && win.height() >= 200
            && let Some(clamped) = win.intersect(monitor_rect)
            && clamped.width() >= 320
            && clamped.height() >= 200
        {
            return clamped;
        }
    }
    work_rect
}

/// Places an overlay of `(overlay_w, overlay_h)` physical pixels inside `target`
/// at normalized coordinates `(nx, ny)` in `0.0..=1.0`, guaranteed never to clip
/// outside the target rectangle.
pub(super) fn place_in_rect(
    target: ScreenRect,
    overlay_w: i32,
    overlay_h: i32,
    dpi_scale: f32,
    nx: f32,
    ny: f32,
) -> (i32, i32) {
    let pad = (BASE_EDGE_MARGIN * dpi_scale.max(1.0)).round() as i32;
    let eff_pad_x = pad.min((target.width() - overlay_w).max(0) / 2);
    let eff_pad_y = pad.min((target.height() - overlay_h).max(0) / 2);
    let min_x = target.left + eff_pad_x;
    let max_x = (target.right - overlay_w - eff_pad_x).max(min_x);
    let min_y = target.top + eff_pad_y;
    let max_y = (target.bottom - overlay_h - eff_pad_y).max(min_y);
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
    let x = min_x + ((max_x - min_x) as f32 * nx).round() as i32;
    let y = min_y + ((max_y - min_y) as f32 * ny).round() as i32;
    (x, y)
}

/// Inverse of [`place_in_rect`]: converts top-left physical screen coordinates
/// back into normalized `(x, y)` in `0.0..=1.0` relative to `target`.
pub(super) fn normalize_in_rect(
    target: ScreenRect,
    pos_x: i32,
    pos_y: i32,
    overlay_w: i32,
    overlay_h: i32,
    dpi_scale: f32,
) -> (f32, f32) {
    let pad = (BASE_EDGE_MARGIN * dpi_scale.max(1.0)).round() as i32;
    let eff_pad_x = pad.min((target.width() - overlay_w).max(0) / 2);
    let eff_pad_y = pad.min((target.height() - overlay_h).max(0) / 2);
    let min_x = target.left + eff_pad_x;
    let max_x = (target.right - overlay_w - eff_pad_x).max(min_x);
    let min_y = target.top + eff_pad_y;
    let max_y = (target.bottom - overlay_h - eff_pad_y).max(min_y);
    let nx = if max_x > min_x {
        ((pos_x - min_x) as f32 / (max_x - min_x) as f32).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let ny = if max_y > min_y {
        ((pos_y - min_y) as f32 / (max_y - min_y) as f32).clamp(0.0, 1.0)
    } else {
        0.0
    };
    (nx, ny)
}

/// Generates a crisp vector SVG path string of evenly spaced dashes along a
/// rounded rectangle perimeter for Adjust Position mode.
pub(super) fn dashed_rounded_rect_path(
    width: f32,
    height: f32,
    radius: f32,
    inset: f32,
    dash: f32,
    gap: f32,
) -> String {
    let x0 = inset;
    let y0 = inset;
    let x1 = (width - inset).max(x0 + 2.0);
    let y1 = (height - inset).max(y0 + 2.0);
    let w = x1 - x0;
    let h = y1 - y0;
    let r = radius.clamp(0.0, (w * 0.5).min(h * 0.5));
    let sw = (w - 2.0 * r).max(0.0);
    let sh = (h - 2.0 * r).max(0.0);
    let arc = std::f32::consts::FRAC_PI_2 * r;

    let lengths = [sw, arc, sh, arc, sw, arc, sh, arc];
    let total: f32 = lengths.iter().sum();
    if total <= 1.0 || dash <= 0.1 {
        return String::new();
    }

    let sample = |mut s: f32| -> (f32, f32) {
        s = s.rem_euclid(total);
        // 0: top straight
        if s <= sw {
            return (x0 + r + s, y0);
        }
        s -= sw;
        // 1: top-right arc (-90 deg -> 0 deg)
        if s <= arc && r > 0.0 {
            let a = -std::f32::consts::FRAC_PI_2 + (s / r);
            return (x1 - r + r * a.cos(), y0 + r + r * a.sin());
        }
        s -= arc;
        // 2: right straight
        if s <= sh {
            return (x1, y0 + r + s);
        }
        s -= sh;
        // 3: bottom-right arc (0 deg -> 90 deg)
        if s <= arc && r > 0.0 {
            let a = s / r;
            return (x1 - r + r * a.cos(), y1 - r + r * a.sin());
        }
        s -= arc;
        // 4: bottom straight
        if s <= sw {
            return (x1 - r - s, y1);
        }
        s -= sw;
        // 5: bottom-left arc (90 deg -> 180 deg)
        if s <= arc && r > 0.0 {
            let a = std::f32::consts::FRAC_PI_2 + (s / r);
            return (x0 + r + r * a.cos(), y1 - r + r * a.sin());
        }
        s -= arc;
        // 6: left straight
        if s <= sh {
            return (x0, y1 - r - s);
        }
        s -= sh;
        // 7: top-left arc (180 deg -> 270 deg)
        if r > 0.0 {
            let a = std::f32::consts::PI + (s / r).min(std::f32::consts::FRAC_PI_2);
            (x0 + r + r * a.cos(), y0 + r + r * a.sin())
        } else {
            (x0, y0)
        }
    };

    let period = (dash + gap.max(1.0)).max(2.0);
    let cycles = ((total / period).round() as usize).max(8);
    let step = total / cycles as f32;
    let seg_dash = step * (dash / period);
    let sub_step = (r * 0.28).clamp(1.5, 4.0);

    let mut path = String::with_capacity(cycles * 28);
    for i in 0..cycles {
        let start = i as f32 * step;
        let end = start + seg_dash;
        let (sx, sy) = sample(start);
        let _ = write!(path, "M {sx:.1} {sy:.1}");
        let mut cur = start + sub_step;
        while cur < end {
            let (px, py) = sample(cur);
            let _ = write!(path, " L {px:.1} {py:.1}");
            cur += sub_step;
        }
        let (ex, ey) = sample(end);
        let _ = write!(path, " L {ex:.1} {ey:.1} ");
    }
    path
}

/// Demo rows displayed during Adjust Position when the user is not in a voice channel.
pub(super) fn demo_rows() -> Vec<OverlayPersonRow> {
    vec![
        OverlayPersonRow {
            id: "demo-1".into(),
            name: "Alex".into(),
            initial: "A".into(),
            tint: tint("demo-1"),
            picture: slint::Image::default(),
            speaking: true,
            locally_muted: false,
            muted: false,
            deafened: false,
            camera: true,
            streaming: true,
        },
        OverlayPersonRow {
            id: "demo-2".into(),
            name: "Sunn".into(),
            initial: "S".into(),
            tint: tint("demo-2"),
            picture: slint::Image::default(),
            speaking: false,
            locally_muted: false,
            muted: true,
            deafened: true,
            camera: false,
            streaming: true,
        },
        OverlayPersonRow {
            id: "demo-3".into(),
            name: "Kate".into(),
            initial: "K".into(),
            tint: tint("demo-3"),
            picture: slint::Image::default(),
            speaking: false,
            locally_muted: false,
            muted: true,
            deafened: false,
            camera: false,
            streaming: false,
        },
    ]
}

fn build_rows(
    voice: &yapfast_core::voice::State,
    config: &OverlayConfig,
) -> (Vec<OverlayPersonRow>, Vec<Option<String>>) {
    let mut rows = Vec::new();
    let mut avatar_urls = Vec::new();
    if voice.active() {
        for p in voice
            .participants
            .iter()
            .filter(|p| {
                config.edit_mode
                    || !config.speaking_only
                    || (p.speaking && !p.muted && !p.server_muted)
            })
            .take(MAX_OVERLAY_ROWS)
        {
            rows.push(OverlayPersonRow {
                id: p.id.as_str().into(),
                name: p.user.as_str().into(),
                initial: initial(&p.user),
                tint: tint(&p.id),
                picture: p
                    .avatar
                    .as_deref()
                    .map(super::pictures::avatar_picture)
                    .unwrap_or_default(),
                speaking: p.speaking && !p.muted && !p.server_muted,
                locally_muted: !p.local && yapfast_core::volume::muted(&p.person),
                muted: p.muted || p.server_muted,
                deafened: p.deafened || p.server_deafened,
                camera: p.video.is_some(),
                streaming: p.streaming || (p.local && voice.sharing.is_some()),
            });
            avatar_urls.push(p.avatar.clone());
        }
    }

    if rows.is_empty() && config.edit_mode {
        let demo = demo_rows();
        let urls = vec![None; demo.len()];
        (demo, urls)
    } else {
        (rows, avatar_urls)
    }
}

fn rows_signature(rows: &[OverlayPersonRow], avatar_urls: &[Option<String>]) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for (idx, row) in rows.iter().enumerate() {
        row.id.as_str().hash(&mut hasher);
        row.name.as_str().hash(&mut hasher);
        avatar_urls
            .get(idx)
            .and_then(Option::as_deref)
            .hash(&mut hasher);
        let size = row.picture.size();
        size.width.hash(&mut hasher);
        size.height.hash(&mut hasher);
        row.speaking.hash(&mut hasher);
        row.locally_muted.hash(&mut hasher);
        row.muted.hash(&mut hasher);
        row.deafened.hash(&mut hasher);
        row.camera.hash(&mut hasher);
        row.streaming.hash(&mut hasher);
    }
    hasher.finish()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(all(windows, not(test))), allow(dead_code))]
struct TargetPlacementKey {
    monitor: isize,
    rect: ScreenRect,
    dpi_scale_bits: u32,
}

pub(super) struct OverlayManager {
    #[cfg(all(windows, not(test)))]
    native: Option<win32::NativeOverlayWindow>,
    #[cfg(all(windows, not(test)))]
    foreground_hook: Option<win32::ForegroundHook>,
    #[cfg(all(windows, not(test)))]
    on_foreground_changed: Option<ForegroundChangedCb>,
    #[cfg(all(windows, not(test)))]
    rows_cache: Vec<OverlayPersonRow>,
    #[cfg(all(windows, not(test)))]
    live_color: slint::Color,
    #[cfg(all(not(windows), not(test)))]
    window: Option<VoiceOverlayWindow>,
    #[cfg(any(test, not(windows)))]
    model: Rc<VecModel<OverlayPersonRow>>,
    last_sig: u64,
    last_config: OverlayConfig,
    last_count: usize,
    last_game_pids: Vec<u32>,
    /// True when armed in normal in-game mode and `speaking_only` temporarily
    /// yields 0 rows — keeps the native window and DIB surface allocated while
    /// hidden (`SW_HIDE`) to avoid allocation churn between sentences.
    suspended_empty: bool,
    /// True when armed in normal in-game mode (voice + running game) while the
    /// foreground window is NOT an active detected game — keeps the native window
    /// hidden (`SW_HIDE`, zero teardown churn) and stops periodic polling (`0.00%`
    /// idle CPU) while waiting on the event-driven Win32 foreground hook.
    suspended_unfocused: bool,
    #[cfg(all(windows, not(test)))]
    last_target: Option<TargetPlacementKey>,
    #[cfg(all(not(windows), not(test)))]
    last_dash_key: Option<(u32, u32, u16)>,
    #[cfg(test)]
    visible_in_test: bool,
    #[cfg(test)]
    window_allocated_in_test: bool,
    #[cfg(test)]
    creation_count_in_test: usize,
    #[cfg(test)]
    test_game_focused: Option<bool>,
    #[cfg(test)]
    foreground_hook_installed_in_test: bool,
}

impl Default for OverlayManager {
    fn default() -> Self {
        Self {
            #[cfg(all(windows, not(test)))]
            native: None,
            #[cfg(all(windows, not(test)))]
            foreground_hook: None,
            #[cfg(all(windows, not(test)))]
            on_foreground_changed: None,
            #[cfg(all(windows, not(test)))]
            rows_cache: Vec::new(),
            #[cfg(all(windows, not(test)))]
            live_color: slint::Color::from_rgb_u8(0x27, 0xb5, 0x63),
            #[cfg(all(not(windows), not(test)))]
            window: None,
            #[cfg(any(test, not(windows)))]
            model: Rc::new(VecModel::default()),
            last_sig: 0,
            last_config: OverlayConfig::default(),
            last_count: 0,
            last_game_pids: Vec::new(),
            suspended_empty: false,
            suspended_unfocused: false,
            #[cfg(all(windows, not(test)))]
            last_target: None,
            #[cfg(all(not(windows), not(test)))]
            last_dash_key: None,
            #[cfg(test)]
            visible_in_test: false,
            #[cfg(test)]
            window_allocated_in_test: false,
            #[cfg(test)]
            creation_count_in_test: 0,
            #[cfg(test)]
            test_game_focused: None,
            #[cfg(test)]
            foreground_hook_installed_in_test: false,
        }
    }
}

impl OverlayManager {
    /// Registers the UI-thread callback invoked when Windows foreground focus
    /// or minimize state changes while the overlay is armed for a game.
    #[cfg_attr(not(all(windows, not(test))), allow(dead_code))]
    pub(super) fn set_on_foreground_changed(&mut self, cb: ForegroundChangedCb) {
        #[cfg(all(windows, not(test)))]
        {
            self.on_foreground_changed = Some(cb);
        }
        #[cfg(not(all(windows, not(test))))]
        {
            let _ = cb;
        }
    }

    #[cfg_attr(not(all(windows, not(test))), allow(dead_code))]
    pub(super) fn has_foreground_callback(&self) -> bool {
        #[cfg(all(windows, not(test)))]
        {
            self.on_foreground_changed.is_some()
        }
        #[cfg(not(all(windows, not(test))))]
        {
            true
        }
    }

    fn sync_foreground_hook(&mut self, want: bool) {
        #[cfg(test)]
        {
            self.foreground_hook_installed_in_test = want;
        }
        #[cfg(all(windows, not(test)))]
        {
            if want {
                if self.foreground_hook.is_none()
                    && let Some(cb) = self.on_foreground_changed.clone()
                {
                    self.foreground_hook = win32::ForegroundHook::install(cb);
                }
            } else if self.foreground_hook.is_some() {
                self.foreground_hook = None;
            }
        }
        #[cfg(all(not(windows), not(test)))]
        {
            let _ = want;
        }
    }

    pub(super) fn sync(
        &mut self,
        main_window: Option<&YapfastWindow>,
        live_color: slint::Color,
        voice: &yapfast_core::voice::State,
        config: OverlayConfig,
        game_pids: &[u32],
        on_position_saved: &PositionSavedCb,
    ) {
        let config = config.sanitized();
        let has_real_game = !game_pids.is_empty();
        if !should_arm_overlay(&config, voice.active(), has_real_game) {
            self.hide();
            return;
        }

        let want_foreground_hook = !config.edit_mode && voice.active() && has_real_game;
        self.sync_foreground_hook(want_foreground_hook);

        #[cfg(test)]
        let game_focused = if config.edit_mode {
            true
        } else {
            self.test_game_focused.unwrap_or(has_real_game)
        };
        #[cfg(all(windows, not(test)))]
        let foreground_game = if config.edit_mode {
            None
        } else {
            if let Some(native) = &self.native {
                native.set_on_position_saved(on_position_saved.clone());
                if self.last_config.edit_mode {
                    native.flush_drag();
                    native.set_edit_mode(false);
                }
            }
            win32::foreground_game_window(
                game_pids,
                self.native.as_ref().map(win32::NativeOverlayWindow::hwnd),
            )
        };
        #[cfg(all(windows, not(test)))]
        let game_focused = foreground_game.is_some();
        #[cfg(all(not(windows), not(test)))]
        let game_focused = has_real_game;

        if !should_show_overlay(&config, voice.active(), has_real_game, game_focused) {
            self.suspend_unfocused(config, game_pids);
            return;
        }

        let (rows, avatar_urls) = build_rows(voice, &config);
        if rows.is_empty() && !config.edit_mode {
            self.suspend_empty(config, game_pids);
            return;
        }

        let sig = rows_signature(&rows, &avatar_urls);
        let count = rows.len();

        #[cfg(test)]
        {
            let _ = (main_window, live_color, on_position_saved);
            if !self.window_allocated_in_test {
                self.window_allocated_in_test = true;
                self.creation_count_in_test += 1;
            }
            if !self.visible_in_test || sig != self.last_sig {
                self.last_sig = sig;
                update_model(&self.model, rows);
            }
            self.suspended_empty = false;
            self.suspended_unfocused = false;
            self.last_config = config;
            self.last_count = count;
            self.last_game_pids.clear();
            self.last_game_pids.extend_from_slice(game_pids);
            self.visible_in_test = true;
        }

        #[cfg(all(windows, not(test)))]
        {
            let was_edit = self.last_config.edit_mode;
            let resuming_from_suspend = std::mem::replace(&mut self.suspended_empty, false)
                | std::mem::replace(&mut self.suspended_unfocused, false);
            let live_color_changed = self.live_color != live_color;
            self.live_color = live_color;

            self.last_game_pids.clear();
            self.last_game_pids.extend_from_slice(game_pids);

            let just_created = self.native.is_none();
            if let Some(native) = &self.native {
                native.set_on_position_saved(on_position_saved.clone());
                if !config.edit_mode && was_edit {
                    native.flush_drag();
                }
            }

            let Some((target, dpi_scale)) = win32::resolve_target(
                self.native.as_ref().map(win32::NativeOverlayWindow::hwnd),
                main_window,
                &self.last_game_pids,
                foreground_game,
                config.edit_mode,
                config.monitor_rect,
                just_created,
            ) else {
                if !config.edit_mode {
                    self.suspend_unfocused(config, game_pids);
                }
                return;
            };

            let (logical_w, logical_h) = logical_size(count, config.scale_f32());
            let phys_w = (logical_w * dpi_scale).round().max(1.0) as i32;
            let phys_h = (logical_h * dpi_scale).round().max(1.0) as i32;
            let (x, y) = place_in_rect(
                target.rect,
                phys_w,
                phys_h,
                dpi_scale,
                config.pos_x,
                config.pos_y,
            );

            if just_created {
                match win32::NativeOverlayWindow::create(
                    x,
                    y,
                    phys_w,
                    phys_h,
                    config.edit_mode,
                    on_position_saved.clone(),
                ) {
                    Some(native) => {
                        self.native = Some(native);
                    }
                    None => {
                        tracing::warn!("could not create native voice overlay window");
                        return;
                    }
                }
            }

            let rows_changed = just_created || resuming_from_suspend || sig != self.last_sig;
            if rows_changed {
                self.last_sig = sig;
                self.rows_cache = rows;
            }

            let dragging = self
                .native
                .as_ref()
                .is_some_and(win32::NativeOverlayWindow::is_dragging);

            let size_changed = just_created
                || count != self.last_count
                || config.scale != self.last_config.scale
                || self
                    .last_target
                    .is_none_or(|prev| prev.dpi_scale_bits != target.dpi_scale_bits);
            let visual_changed = rows_changed
                || size_changed
                || live_color_changed
                || config.edit_mode != was_edit
                || config.opacity != self.last_config.opacity;
            let pos_changed = just_created
                || resuming_from_suspend
                || size_changed
                || config.edit_mode != was_edit
                || (config.pos_x - self.last_config.pos_x).abs() > 0.0005
                || (config.pos_y - self.last_config.pos_y).abs() > 0.0005
                || self.last_target != Some(target);

            self.last_config = config;
            self.last_count = count;
            self.last_target = Some(target);

            if let Some(native) = &mut self.native {
                native.set_edit_mode(config.edit_mode);
                if visual_changed {
                    let pos = if dragging {
                        native.current_pos().unwrap_or((x, y))
                    } else {
                        (x, y)
                    };
                    native.paint_and_present(
                        pos.0,
                        pos.1,
                        phys_w,
                        phys_h,
                        dpi_scale,
                        &self.rows_cache,
                        config,
                        self.live_color,
                        just_created || resuming_from_suspend,
                    );
                } else if !dragging && pos_changed {
                    native.move_to(x, y, just_created || resuming_from_suspend);
                }
            }
        }

        #[cfg(all(not(windows), not(test)))]
        {
            let _ = (live_color, on_position_saved);
            let was_edit = self.last_config.edit_mode;
            let resuming_from_suspend = std::mem::replace(&mut self.suspended_empty, false)
                | std::mem::replace(&mut self.suspended_unfocused, false);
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
                if let Some(main_win) = main_window {
                    theme::Theme::shown(main_win).set(&win.global::<yapfast_ui::Theme>());
                }
                win.window()
                    .on_close_requested(|| slint::CloseRequestResponse::KeepWindowShown);
                if let Err(err) = win.show() {
                    tracing::warn!(%err, "could not show voice overlay window");
                    return;
                }
                self.window = Some(win);
            }

            if just_created || resuming_from_suspend || sig != self.last_sig {
                self.last_sig = sig;
                update_model(&self.model, rows);
            }

            let scale = config.scale_f32();
            let opacity = config.opacity_f32();
            let (logical_w, logical_h) = logical_size(count, scale);
            let dash_key = (logical_w as u32, logical_h as u32, config.scale);

            if let Some(win) = &self.window {
                if just_created || config.edit_mode != was_edit {
                    win.set_edit_mode(config.edit_mode);
                }
                if just_created || config.opacity != self.last_config.opacity {
                    win.set_overlay_opacity(opacity);
                }
                if just_created || config.scale != self.last_config.scale {
                    win.set_overlay_scale(scale);
                }
                if config.edit_mode {
                    if just_created || !was_edit || self.last_dash_key != Some(dash_key) {
                        let path = dashed_rounded_rect_path(
                            logical_w,
                            logical_h,
                            BASE_EDIT_RADIUS * scale,
                            1.0,
                            6.5 * scale,
                            4.5 * scale,
                        );
                        win.set_dash_w(logical_w);
                        win.set_dash_h(logical_h);
                        win.set_dash_path(path.into());
                        self.last_dash_key = Some(dash_key);
                    }
                } else if self.last_dash_key.take().is_some() {
                    win.set_dash_path(SharedString::default());
                }
            }

            self.last_game_pids.clear();
            self.last_game_pids.extend_from_slice(game_pids);
            self.last_config = config;
            self.last_count = count;
        }
    }

    /// Temporarily hides an already-created overlay window while `speaking_only`
    /// yields 0 rows without tearing down the native HWND or DIB surface.
    fn suspend_empty(&mut self, config: OverlayConfig, game_pids: &[u32]) {
        #[cfg(all(windows, not(test)))]
        let was_hidden = self.suspended_empty || self.suspended_unfocused;
        #[cfg(any(test, not(windows)))]
        if self.last_count > 0 {
            update_model(&self.model, Vec::new());
        }
        #[cfg(all(windows, not(test)))]
        if self.last_count > 0 {
            self.rows_cache.clear();
        }
        self.last_sig = 0;
        self.last_count = 0;
        self.last_config = config;
        self.last_game_pids.clear();
        self.last_game_pids.extend_from_slice(game_pids);
        self.suspended_empty = true;
        self.suspended_unfocused = false;
        #[cfg(test)]
        {
            self.visible_in_test = false;
        }
        #[cfg(all(windows, not(test)))]
        if let Some(native) = &self.native {
            native.flush_drag();
            if !was_hidden {
                native.hide_without_teardown();
            }
        }
    }

    /// Temporarily hides an already-created overlay window while the foreground
    /// window is NOT an active detected game (e.g. Alt+Tabbed to Firefox,
    /// Yapfast, Explorer, or desktop), without tearing down the native HWND,
    /// DIB surface, or Win32 foreground hook.
    fn suspend_unfocused(&mut self, config: OverlayConfig, game_pids: &[u32]) {
        #[cfg(not(test))]
        let was_hidden = self.suspended_empty || self.suspended_unfocused;
        self.last_sig = 0;
        self.last_config = config;
        self.last_game_pids.clear();
        self.last_game_pids.extend_from_slice(game_pids);
        self.suspended_unfocused = true;
        self.suspended_empty = false;
        #[cfg(test)]
        {
            self.visible_in_test = false;
        }
        #[cfg(all(windows, not(test)))]
        if let Some(native) = &self.native {
            native.flush_drag();
            native.set_edit_mode(false);
            if !was_hidden {
                native.hide_without_teardown();
            }
        }
        #[cfg(all(not(windows), not(test)))]
        if !was_hidden && let Some(win) = &self.window {
            let _ = win.hide();
        }
    }

    /// True while the overlay is visibly shown in normal in-game mode (over a
    /// currently foreground game) and should track game window/monitor changes
    /// and maintain topmost z-order.
    pub(super) fn needs_game_tracking(&self) -> bool {
        #[cfg(test)]
        {
            self.visible_in_test
                && !self.suspended_empty
                && !self.suspended_unfocused
                && !self.last_config.edit_mode
                && !self.last_game_pids.is_empty()
        }
        #[cfg(all(windows, not(test)))]
        {
            self.native.is_some()
                && !self.suspended_empty
                && !self.suspended_unfocused
                && !self.last_config.edit_mode
                && !self.last_game_pids.is_empty()
        }
        #[cfg(all(not(windows), not(test)))]
        {
            self.window.is_some()
                && !self.suspended_empty
                && !self.suspended_unfocused
                && !self.last_config.edit_mode
                && !self.last_game_pids.is_empty()
        }
    }

    /// Re-positions and re-scales a visible voice overlay if the foreground
    /// game's window/monitor (or edit monitor) changed, and re-asserts
    /// `HWND_TOPMOST` ONLY while a detected game is actively foreground.
    pub(super) fn sync_monitor(&mut self, main_window: Option<&YapfastWindow>) {
        #[cfg(not(all(windows, not(test))))]
        {
            let _ = main_window;
        }
        #[cfg(all(windows, not(test)))]
        {
            if self.suspended_empty || self.suspended_unfocused {
                return;
            }
            let (is_dragging, overlay_hwnd) = match &self.native {
                Some(native) => (native.is_dragging(), native.hwnd()),
                None => return,
            };
            if is_dragging {
                return;
            }
            let foreground_game = if self.last_config.edit_mode {
                None
            } else {
                match win32::foreground_game_window(&self.last_game_pids, Some(overlay_hwnd)) {
                    Some(game) => Some(game),
                    None => {
                        let cfg = self.last_config;
                        let pids = self.last_game_pids.clone();
                        self.suspend_unfocused(cfg, &pids);
                        return;
                    }
                }
            };
            let Some((target, dpi_scale)) = win32::resolve_target(
                Some(overlay_hwnd),
                main_window,
                &self.last_game_pids,
                foreground_game,
                self.last_config.edit_mode,
                self.last_config.monitor_rect,
                false,
            ) else {
                return;
            };
            let Some(native) = &mut self.native else {
                return;
            };
            if Some(target) != self.last_target {
                let dpi_changed = self
                    .last_target
                    .is_none_or(|prev| prev.dpi_scale_bits != target.dpi_scale_bits);
                self.last_target = Some(target);
                let (logical_w, logical_h) =
                    logical_size(self.last_count, self.last_config.scale_f32());
                let phys_w = (logical_w * dpi_scale).round().max(1.0) as i32;
                let phys_h = (logical_h * dpi_scale).round().max(1.0) as i32;
                let (x, y) = place_in_rect(
                    target.rect,
                    phys_w,
                    phys_h,
                    dpi_scale,
                    self.last_config.pos_x,
                    self.last_config.pos_y,
                );
                if dpi_changed {
                    native.paint_and_present(
                        x,
                        y,
                        phys_w,
                        phys_h,
                        dpi_scale,
                        &self.rows_cache,
                        self.last_config,
                        self.live_color,
                        false,
                    );
                } else {
                    native.move_to(x, y, false);
                }
            } else if !self.last_config.edit_mode && !self.last_game_pids.is_empty() {
                native.ensure_topmost();
            }
        }
    }

    pub(super) fn apply_theme(&mut self, theme: &theme::Theme) {
        #[cfg(all(windows, not(test)))]
        {
            if self.live_color == theme.live {
                return;
            }
            self.live_color = theme.live;
            if !self.suspended_empty
                && !self.suspended_unfocused
                && let Some(native) = &mut self.native
                && let Some(target) = self.last_target
            {
                let dpi_scale = f32::from_bits(target.dpi_scale_bits).max(1.0);
                let (logical_w, logical_h) =
                    logical_size(self.last_count, self.last_config.scale_f32());
                let phys_w = (logical_w * dpi_scale).round().max(1.0) as i32;
                let phys_h = (logical_h * dpi_scale).round().max(1.0) as i32;
                let pos = native.current_pos().unwrap_or_else(|| {
                    place_in_rect(
                        target.rect,
                        phys_w,
                        phys_h,
                        dpi_scale,
                        self.last_config.pos_x,
                        self.last_config.pos_y,
                    )
                });
                native.paint_and_present(
                    pos.0,
                    pos.1,
                    phys_w,
                    phys_h,
                    dpi_scale,
                    &self.rows_cache,
                    self.last_config,
                    self.live_color,
                    false,
                );
            }
        }
        #[cfg(all(not(windows), not(test)))]
        if let Some(win) = &self.window {
            theme.set(&win.global::<yapfast_ui::Theme>());
        }
        #[cfg(test)]
        {
            let _ = theme;
        }
    }

    pub(super) fn hide(&mut self) {
        self.sync_foreground_hook(false);
        #[cfg(all(windows, not(test)))]
        if let Some(native) = self.native.take() {
            native.flush_drag();
            drop(native);
        }
        #[cfg(all(windows, not(test)))]
        {
            self.rows_cache.clear();
            self.last_target = None;
        }
        #[cfg(all(not(windows), not(test)))]
        {
            if let Some(win) = self.window.take() {
                let _ = win.hide();
            }
            self.last_dash_key = None;
        }
        #[cfg(any(test, not(windows)))]
        if self.last_count > 0 {
            update_model(&self.model, Vec::new());
        }
        self.suspended_empty = false;
        self.suspended_unfocused = false;
        self.last_sig = 0;
        self.last_count = 0;
        self.last_game_pids.clear();
        self.last_config.edit_mode = false;
        #[cfg(test)]
        {
            self.visible_in_test = false;
            self.window_allocated_in_test = false;
        }
    }

    #[cfg(test)]
    pub(super) fn is_visible(&self) -> bool {
        self.visible_in_test
    }

    #[cfg(test)]
    pub(super) fn is_allocated(&self) -> bool {
        self.window_allocated_in_test
    }

    #[cfg(test)]
    pub(super) fn is_suspended_empty(&self) -> bool {
        self.suspended_empty
    }

    #[cfg(test)]
    pub(super) fn is_suspended_unfocused(&self) -> bool {
        self.suspended_unfocused
    }

    #[cfg(test)]
    pub(super) fn set_test_game_focused(&mut self, focused: Option<bool>) {
        self.test_game_focused = focused;
    }

    #[cfg(test)]
    pub(super) fn is_foreground_hook_installed(&self) -> bool {
        self.foreground_hook_installed_in_test
    }

    #[cfg(test)]
    pub(super) fn creation_count(&self) -> usize {
        self.creation_count_in_test
    }

    #[cfg(test)]
    pub(super) fn rows(&self) -> Vec<OverlayPersonRow> {
        (0..self.model.row_count())
            .filter_map(|i| self.model.row_data(i))
            .collect()
    }
}

#[cfg(all(windows, not(test)))]
mod win32 {
    use super::*;
    use skia_safe::{
        AlphaType, BlendMode, ClipOp, Color, ColorSpace, ColorType, Data, FilterMode, Font,
        FontMgr, Image, ImageInfo, MipmapMode, Paint, PaintCap, PaintStyle, Path, Point, RRect,
        Rect, SamplingOptions, Typeface,
        canvas::SaveLayerRec,
        font::Edging,
        font_style::{FontStyle, Slant, Weight, Width},
        images, surfaces,
    };
    use slint::winit_030::{
        WinitWindowAccessor,
        winit::raw_window_handle::{HasWindowHandle, RawWindowHandle},
    };
    use std::cell::{Cell, RefCell};
    use std::sync::OnceLock;
    use windows_sys::{
        Win32::{
            Foundation::{
                ERROR_CLASS_ALREADY_EXISTS, GetLastError, HWND, LPARAM, LRESULT, POINT, RECT, SIZE,
                WPARAM,
            },
            Graphics::Gdi::{
                AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
                CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject,
                GetDC, GetMonitorInfoW, HBITMAP, HDC, HGDIOBJ, HMONITOR, MONITOR_DEFAULTTONEAREST,
                MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromRect, MonitorFromWindow,
                ReleaseDC, SelectObject,
            },
            System::LibraryLoader::GetModuleHandleW,
            UI::{
                Input::KeyboardAndMouse::{ReleaseCapture, SetCapture},
                WindowsAndMessaging::{
                    CreateWindowExW, DefWindowProcW, DestroyWindow, EnumWindows, GW_OWNER,
                    GWL_EXSTYLE, GWLP_USERDATA, GetCursorPos, GetForegroundWindow, GetWindow,
                    GetWindowLongPtrW, GetWindowRect, GetWindowThreadProcessId, HTCLIENT,
                    HTTRANSPARENT, HWND_TOPMOST, IDC_ARROW, IDC_SIZEALL, IsIconic, IsWindowVisible,
                    LoadCursorW, MA_NOACTIVATE, RegisterClassExW, SW_HIDE, SW_SHOWNOACTIVATE,
                    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_SHOWWINDOW,
                    SetCursor, SetWindowLongPtrW, SetWindowPos, ShowWindow, ULW_ALPHA,
                    UpdateLayeredWindow, WM_CAPTURECHANGED, WM_CLOSE, WM_LBUTTONDOWN, WM_LBUTTONUP,
                    WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_NCHITTEST, WM_SETCURSOR, WNDCLASSEXW,
                    WS_CLIPSIBLINGS, WS_EX_APPWINDOW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
                    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
                },
            },
        },
        core::BOOL,
    };

    const DWMWA_TRANSITIONS_FORCEDISABLED: u32 = 3;
    const DWMWA_EXTENDED_FRAME_BOUNDS: u32 = 9;
    const DWMWA_CLOAKED: u32 = 14;
    const MDT_EFFECTIVE_DPI: i32 = 0;
    const S_OK: i32 = 0;
    const EVENT_SYSTEM_FOREGROUND: u32 = 0x0003;
    const EVENT_SYSTEM_MINIMIZESTART: u32 = 0x0016;
    const EVENT_SYSTEM_MINIMIZEEND: u32 = 0x0017;
    const WINEVENT_OUTOFCONTEXT: u32 = 0x0000;
    const GA_ROOTOWNER: u32 = 3;

    type HWinEventHook = *mut std::ffi::c_void;
    type WinEventProc = unsafe extern "system" fn(
        hwin_event_hook: HWinEventHook,
        event: u32,
        hwnd: HWND,
        id_object: i32,
        id_child: i32,
        id_event_thread: u32,
        dwms_event_time: u32,
    );

    // SVG paths matching `ui/icons/mic-off.svg`, `headphone-off.svg`, and `video.svg`.
    const MIC_OFF_ARC_SVG: &str = "M4.75 10.5v.75a7.25 7.25 0 0 0 14.5 0v-.75M12 18.5v3m-3 0h6";
    const HEADPHONE_OFF_SVG: &str = "M3.72 7.55A10.45 10.45 0 0 0 1.5 12.5v3.3c0 2.9 1.9 5.2 4.7 5.85 1.5.34 2.7-.62 2.48-2.1l-.78-5.15c-.2-1.3-1.26-2.05-2.55-1.84-.46.08-.95.24-1.35.52v-.58c0-1.18.26-2.3.72-3.31a1.25 1.25 0 0 0-1-1.64ZM12 2c-1.56 0-3.04.34-4.37.95a1.25 1.25 0 0 0-.52 1.85l.04.04a1.25 1.25 0 0 0 1.48.35A7.96 7.96 0 0 1 20 12.5v.58c-.4-.28-.89-.44-1.35-.52-.9-.15-1.72.18-2.17.82l4.86 4.86c.74-.72 1.16-1.46 1.16-2.44v-3.3C22.5 6.7 17.8 2 12 2Z";
    const VIDEO_CAM_SVG: &str = "M2 11.5v1c0 3.29 0 4.93.9 6.04a4 4 0 0 0 .56.55c1.1.91 2.75.91 6.04.91s4.93 0 6.04-.9a4 4 0 0 0 .55-.56c.7-.86.86-2.03.9-4.04l.67.33c1.94.97 2.92 1.46 3.63 1.02s.71-1.53.71-3.7v-.3c0-2.17 0-3.26-.71-3.7s-1.69.05-3.63 1.02l-.67.33c-.04-2-.2-3.18-.9-4.04a4 4 0 0 0-.55-.55C14.44 4 12.79 4 9.5 4s-4.93 0-6.04.9a4 4 0 0 0-.55.56C2 6.56 2 8.21 2 11.5";

    #[link(name = "user32")]
    unsafe extern "system" {
        fn SetWinEventHook(
            event_min: u32,
            event_max: u32,
            hmod_win_event_proc: *mut std::ffi::c_void,
            pfn_win_event_proc: Option<WinEventProc>,
            id_process: u32,
            id_thread: u32,
            dw_flags: u32,
        ) -> HWinEventHook;
        fn UnhookWinEvent(hwin_event_hook: HWinEventHook) -> BOOL;
        fn GetAncestor(hwnd: HWND, ga_flags: u32) -> HWND;
    }

    #[link(name = "dwmapi")]
    unsafe extern "system" {
        fn DwmGetWindowAttribute(
            hwnd: HWND,
            dwattribute: u32,
            pvattribute: *mut std::ffi::c_void,
            cbattribute: u32,
        ) -> i32;
        fn DwmSetWindowAttribute(
            hwnd: HWND,
            dwattribute: u32,
            pvattribute: *const std::ffi::c_void,
            cbattribute: u32,
        ) -> i32;
    }

    #[link(name = "shcore")]
    unsafe extern "system" {
        fn GetDpiForMonitor(
            hmonitor: HMONITOR,
            dpitype: i32,
            dpix: *mut u32,
            dpiy: *mut u32,
        ) -> i32;
    }

    thread_local! {
        static TASKBAR_LIST: RefCell<Option<windows::Win32::UI::Shell::ITaskbarList>> =
            const { RefCell::new(None) };
        static SKIA_ASSETS: RefCell<Option<SkiaAssets>> = const { RefCell::new(None) };
        static FOREGROUND_CB: RefCell<Option<ForegroundChangedCb>> = const { RefCell::new(None) };
        static FOREGROUND_PENDING: Cell<bool> = const { Cell::new(false) };
    }

    unsafe extern "system" fn foreground_win_event_proc(
        _hook: HWinEventHook,
        event: u32,
        _hwnd: HWND,
        _id_object: i32,
        _id_child: i32,
        _id_event_thread: u32,
        _dwms_event_time: u32,
    ) {
        if !matches!(
            event,
            EVENT_SYSTEM_FOREGROUND | EVENT_SYSTEM_MINIMIZESTART | EVENT_SYSTEM_MINIMIZEEND
        ) {
            return;
        }
        // Out-of-context WinEvent callbacks fire during Win32 message dispatch
        // (which can occur inside `window.show()` / `SetWindowPos` while `Adapter`
        // is already borrowed). Coalesce bursts and defer to the next UI-loop tick
        // via `Timer::single_shot(Duration::ZERO, ...)` to prevent re-entrant borrows.
        let scheduled = FOREGROUND_PENDING
            .try_with(|pending| !pending.replace(true))
            .unwrap_or(false);
        if !scheduled {
            return;
        }
        slint::Timer::single_shot(Duration::ZERO, || {
            let _ = FOREGROUND_PENDING.try_with(|pending| pending.set(false));
            let cb = FOREGROUND_CB
                .try_with(|slot| slot.borrow().clone())
                .ok()
                .flatten();
            if let Some(cb) = cb {
                cb();
            }
        });
    }

    pub(super) struct ForegroundHook {
        fg_hook: HWinEventHook,
        min_hook: HWinEventHook,
    }

    impl ForegroundHook {
        /// Installs two narrow out-of-context Win32 hooks on this UI thread:
        /// - `EVENT_SYSTEM_FOREGROUND` (`0x0003..=0x0003`)
        /// - `EVENT_SYSTEM_MINIMIZESTART..=EVENT_SYSTEM_MINIMIZEEND` (`0x0016..=0x0017`)
        ///
        /// Uses `WINEVENT_OUTOFCONTEXT` (`0`) intentionally WITHOUT
        /// `WINEVENT_SKIPOWNPROCESS` so Alt+Tabbing from a game directly into
        /// Yapfast or `StreamPopoutWindow` hides the overlay instantaneously (<10ms).
        pub(super) fn install(cb: ForegroundChangedCb) -> Option<Self> {
            FOREGROUND_CB.with(|slot| *slot.borrow_mut() = Some(cb));
            FOREGROUND_PENDING.with(|pending| pending.set(false));
            // SAFETY: both hooks are `WINEVENT_OUTOFCONTEXT` with a static
            // `extern "system"` proc and null module handle; unhooked in `Drop`
            // on this same UI thread.
            let fg_hook = unsafe {
                SetWinEventHook(
                    EVENT_SYSTEM_FOREGROUND,
                    EVENT_SYSTEM_FOREGROUND,
                    std::ptr::null_mut(),
                    Some(foreground_win_event_proc),
                    0,
                    0,
                    WINEVENT_OUTOFCONTEXT,
                )
            };
            let min_hook = unsafe {
                SetWinEventHook(
                    EVENT_SYSTEM_MINIMIZESTART,
                    EVENT_SYSTEM_MINIMIZEEND,
                    std::ptr::null_mut(),
                    Some(foreground_win_event_proc),
                    0,
                    0,
                    WINEVENT_OUTOFCONTEXT,
                )
            };
            if fg_hook.is_null() && min_hook.is_null() {
                FOREGROUND_CB.with(|slot| *slot.borrow_mut() = None);
                return None;
            }
            Some(Self { fg_hook, min_hook })
        }
    }

    impl Drop for ForegroundHook {
        fn drop(&mut self) {
            // SAFETY: unhooks handles created by `SetWinEventHook` on this UI thread.
            unsafe {
                if !self.fg_hook.is_null() {
                    UnhookWinEvent(self.fg_hook);
                }
                if !self.min_hook.is_null() {
                    UnhookWinEvent(self.min_hook);
                }
            }
            let _ = FOREGROUND_CB.try_with(|slot| *slot.borrow_mut() = None);
            let _ = FOREGROUND_PENDING.try_with(|pending| pending.set(false));
        }
    }

    struct SkiaAssets {
        font_mgr: FontMgr,
        tf_semibold: Typeface,
        tf_bold: Typeface,
        tf_extrabold: Typeface,
        mic_local: Option<Path>,
        mic_local_body: Option<Path>,
        mic_off_arc: Option<Path>,
        headphone_off: Option<Path>,
        camera: Option<Path>,
    }

    impl SkiaAssets {
        fn init() -> Self {
            let font_mgr = FontMgr::new();
            let load_tf = |weight: Weight| -> Typeface {
                let style = FontStyle::new(weight, Width::NORMAL, Slant::Upright);
                for family in ["Segoe UI", "Arial", "Tahoma"] {
                    if let Some(tf) = font_mgr.match_family_style(family, style) {
                        return tf;
                    }
                }
                font_mgr
                    .legacy_make_typeface(None, style)
                    .expect("system fallback typeface must exist on Windows")
            };
            Self {
                tf_semibold: load_tf(Weight::SEMI_BOLD),
                tf_bold: load_tf(Weight::BOLD),
                tf_extrabold: load_tf(Weight::EXTRA_BOLD),
                font_mgr,
                mic_local_body: Path::from_svg(
                    "M11.8 3.05A3.8 3.8 0 0 0 6.2 6.4v4.6a3.8 3.8 0 0 0 7.3 1.5A6.3 6.3 0 0 1 11.8 3.05Z",
                ),
                mic_local: Path::from_svg(
                    "M3.8 10.8v.4a6.2 6.2 0 0 0 11.7 2.9M10 17.6v3.4M6.8 21h6.4M21.8 6.8a4.6 4.6 0 1 1-9.2 0a4.6 4.6 0 1 1 9.2 0M14.1 9.9 20.3 3.7",
                ),
                mic_off_arc: Path::from_svg(MIC_OFF_ARC_SVG),
                headphone_off: Path::from_svg(HEADPHONE_OFF_SVG),
                camera: Path::from_svg(VIDEO_CAM_SVG),
            }
        }
    }

    fn with_skia_assets<R>(f: impl FnOnce(&SkiaAssets) -> R) -> R {
        SKIA_ASSETS.with(|cell| {
            let mut slot = cell.borrow_mut();
            let assets = slot.get_or_insert_with(SkiaAssets::init);
            f(assets)
        })
    }

    fn create_taskbar_list() -> Option<windows::Win32::UI::Shell::ITaskbarList> {
        use windows::Win32::{
            Foundation::RPC_E_CHANGED_MODE,
            System::Com::{
                CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
            },
            UI::Shell::{ITaskbarList, TaskbarList},
        };
        // SAFETY: STA COM initialization on the UI thread; `S_FALSE` and
        // `RPC_E_CHANGED_MODE` mean COM is already initialized.
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        if hr.is_err() && hr != RPC_E_CHANGED_MODE {
            return None;
        }
        // SAFETY: `TaskbarList` is a standard in-process shell COM class.
        let taskbar: ITaskbarList =
            unsafe { CoCreateInstance(&TaskbarList, None, CLSCTX_INPROC_SERVER) }.ok()?;
        // SAFETY: `HrInit` must be called once before `ITaskbarList` methods.
        unsafe { taskbar.HrInit() }.ok()?;
        Some(taskbar)
    }

    fn delete_taskbar_tab(hwnd: HWND) {
        use windows::Win32::Foundation::HWND as WinHwnd;
        TASKBAR_LIST.with(|cell| {
            let mut slot = cell.borrow_mut();
            if slot.is_none() {
                *slot = create_taskbar_list();
            }
            if let Some(taskbar) = slot.as_ref() {
                // SAFETY: `hwnd` is a live top-level Win32 window on this UI thread.
                let _ = unsafe { taskbar.DeleteTab(WinHwnd(hwnd)) };
            }
        });
    }

    fn encode_wide_nul(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn overlay_class_wide() -> &'static [u16] {
        static CLASS: OnceLock<Vec<u16>> = OnceLock::new();
        CLASS.get_or_init(|| encode_wide_nul("YapfastVoiceOverlayLayered"))
    }

    fn ensure_window_class() -> bool {
        static REGISTERED: OnceLock<bool> = OnceLock::new();
        *REGISTERED.get_or_init(|| {
            let class_name = overlay_class_wide();
            // SAFETY: null retrieves the current executable's HINSTANCE; `LoadCursorW`
            // loads the standard system arrow cursor.
            let hinstance = unsafe { GetModuleHandleW(std::ptr::null()) };
            let hcursor = unsafe { LoadCursorW(std::ptr::null_mut(), IDC_ARROW) };
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                style: 0,
                lpfnWndProc: Some(overlay_wnd_proc),
                hInstance: hinstance,
                hCursor: hcursor,
                lpszClassName: class_name.as_ptr(),
                ..Default::default()
            };
            // SAFETY: `wc` is fully initialized with a static NUL-terminated class name.
            let atom = unsafe { RegisterClassExW(&wc) };
            if atom != 0 {
                true
            } else {
                // SAFETY: reads thread-local Win32 error immediately after `RegisterClassExW`.
                unsafe { GetLastError() == ERROR_CLASS_ALREADY_EXISTS }
            }
        })
    }

    fn rect_to_screen(r: RECT) -> ScreenRect {
        ScreenRect {
            left: r.left,
            top: r.top,
            right: r.right,
            bottom: r.bottom,
        }
    }

    fn monitor_info(monitor: HMONITOR) -> Option<(ScreenRect, ScreenRect)> {
        if monitor.is_null() {
            return None;
        }
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: `monitor` is non-null and `info.cbSize` is initialized.
        if unsafe { GetMonitorInfoW(monitor, &mut info) } == 0 {
            return None;
        }
        Some((rect_to_screen(info.rcMonitor), rect_to_screen(info.rcWork)))
    }

    fn monitor_dpi_scale(monitor: HMONITOR) -> f32 {
        if !monitor.is_null() {
            let mut dpi_x: u32 = 96;
            let mut dpi_y: u32 = 96;
            // SAFETY: `monitor` is a live `HMONITOR`; `dpi_x` and `dpi_y` are valid out pointers.
            if unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) }
                == S_OK
                && dpi_x >= 96
            {
                return (dpi_x as f32 / 96.0).clamp(1.0, 4.0);
            }
        }
        1.0
    }

    unsafe fn is_cloaked(hwnd: HWND) -> bool {
        let mut cloaked: u32 = 0;
        // SAFETY: caller provides a valid Win32 HWND and initialized `u32` buffer.
        let hr = unsafe {
            DwmGetWindowAttribute(
                hwnd,
                DWMWA_CLOAKED,
                (&mut cloaked as *mut u32).cast(),
                std::mem::size_of::<u32>() as u32,
            )
        };
        hr == S_OK && cloaked != 0
    }

    unsafe fn extended_window_rect(hwnd: HWND) -> Option<ScreenRect> {
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        // SAFETY: caller provides a valid Win32 HWND and properly sized `RECT` out buffer.
        let hr = unsafe {
            DwmGetWindowAttribute(
                hwnd,
                DWMWA_EXTENDED_FRAME_BOUNDS,
                (&mut rect as *mut RECT).cast(),
                std::mem::size_of::<RECT>() as u32,
            )
        };
        if hr == S_OK {
            return Some(rect_to_screen(rect));
        }
        // SAFETY: caller provides a valid Win32 HWND and valid `RECT` pointer.
        if unsafe { GetWindowRect(hwnd, &mut rect) } != 0 {
            Some(rect_to_screen(rect))
        } else {
            None
        }
    }

    fn slint_window_hwnd(window: &slint::Window) -> Option<HWND> {
        window
            .with_winit_window(|winit| {
                let RawWindowHandle::Win32(handle) = winit.window_handle().ok()?.as_raw() else {
                    return None;
                };
                Some(handle.hwnd.get() as HWND)
            })
            .flatten()
    }

    pub(super) struct GameWindowCandidate {
        hwnd: HWND,
        visible_rect: Option<ScreenRect>,
    }

    fn owned_game_ancestor(fg: HWND, pids: &[u32]) -> Option<GameWindowCandidate> {
        // Check immediate `GW_OWNER` first, then `GA_ROOTOWNER`.
        // SAFETY: `fg` is a non-null HWND returned by `GetForegroundWindow`.
        let candidates = unsafe { [GetWindow(fg, GW_OWNER), GetAncestor(fg, GA_ROOTOWNER)] };
        for owner in candidates {
            if owner.is_null() || owner == fg {
                continue;
            }
            let mut owner_pid: u32 = 0;
            // SAFETY: `owner` is non-null and `owner_pid` is a valid out pointer.
            unsafe { GetWindowThreadProcessId(owner, &mut owner_pid) };
            if !pids.contains(&owner_pid) {
                continue;
            }
            // SAFETY: `owner` is a live top-level window belonging to a detected game PID.
            if unsafe { IsWindowVisible(owner) == 0 || IsIconic(owner) != 0 || is_cloaked(owner) } {
                continue;
            }
            // SAFETY: `owner` is visible and non-iconic.
            if let Some(rect) = unsafe { extended_window_rect(owner) }
                && rect.width() >= 200
                && rect.height() >= 150
            {
                return Some(GameWindowCandidate {
                    hwnd: owner,
                    visible_rect: Some(rect),
                });
            }
        }
        None
    }

    /// Returns the active foreground game window ONLY when `GetForegroundWindow()`
    /// itself (or its owning game window for an in-game small modal dialog) belongs
    /// to an active detected game PID and is visible, non-iconic, and uncloaked.
    pub(super) fn foreground_game_window(
        pids: &[u32],
        overlay_hwnd: Option<HWND>,
    ) -> Option<GameWindowCandidate> {
        if pids.is_empty() {
            return None;
        }
        // SAFETY: `GetForegroundWindow` takes no arguments and returns a handle or null.
        let fg = unsafe { GetForegroundWindow() };
        if fg.is_null() || overlay_hwnd.is_some_and(|ov| ov == fg) {
            return None;
        }
        // SAFETY: `fg` is a non-null HWND returned by `GetForegroundWindow`.
        if unsafe { IsWindowVisible(fg) == 0 || IsIconic(fg) != 0 || is_cloaked(fg) } {
            return None;
        }
        let mut fg_pid: u32 = 0;
        // SAFETY: `fg` is non-null and `fg_pid` is a valid out pointer.
        unsafe { GetWindowThreadProcessId(fg, &mut fg_pid) };

        if pids.contains(&fg_pid) {
            // SAFETY: `fg` is visible and non-iconic.
            if let Some(rect) = unsafe { extended_window_rect(fg) }
                && rect.width() >= 200
                && rect.height() >= 150
            {
                return Some(GameWindowCandidate {
                    hwnd: fg,
                    visible_rect: Some(rect),
                });
            }
            return owned_game_ancestor(fg, pids);
        }

        owned_game_ancestor(fg, pids)
    }

    struct EnumContext<'a> {
        pids: &'a [u32],
        foreground: HWND,
        best_visible: Option<(HWND, ScreenRect, i64)>,
        fallback_iconic: Option<HWND>,
    }

    unsafe extern "system" fn enum_game_windows(hwnd: HWND, lparam: LPARAM) -> BOOL {
        if lparam == 0 {
            return 0;
        }
        // SAFETY: `lparam` points to the live stack-allocated `EnumContext` for the
        // duration of `EnumWindows` on this thread.
        let ctx = unsafe { &mut *(lparam as *mut EnumContext<'_>) };
        let mut pid: u32 = 0;
        // SAFETY: `hwnd` is supplied by `EnumWindows` and `pid` is a valid out pointer.
        unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
        if !ctx.pids.contains(&pid) {
            return 1;
        }
        // SAFETY: `hwnd` is a top-level window handle supplied by `EnumWindows`.
        if unsafe { IsWindowVisible(hwnd) } == 0 {
            return 1;
        }
        // SAFETY: `hwnd` is a top-level window handle supplied by `EnumWindows`.
        if unsafe { is_cloaked(hwnd) } {
            return 1;
        }
        // SAFETY: `hwnd` is a top-level window handle supplied by `EnumWindows`.
        if unsafe { IsIconic(hwnd) } != 0 {
            ctx.fallback_iconic.get_or_insert(hwnd);
            return 1;
        }
        // SAFETY: `hwnd` is visible and non-iconic.
        let Some(rect) = (unsafe { extended_window_rect(hwnd) }) else {
            return 1;
        };
        let w = rect.width();
        let h = rect.height();
        if w < 200 || h < 150 {
            return 1;
        }
        if hwnd == ctx.foreground {
            ctx.best_visible = Some((hwnd, rect, i64::MAX));
            return 0;
        }
        let area = i64::from(w) * i64::from(h);
        if ctx
            .best_visible
            .is_none_or(|(_, _, best_area)| area > best_area)
        {
            ctx.best_visible = Some((hwnd, rect, area));
        }
        1
    }

    fn find_game_window(pids: &[u32]) -> Option<GameWindowCandidate> {
        if pids.is_empty() {
            return None;
        }
        // SAFETY: `GetForegroundWindow` takes no arguments and returns a handle or null.
        let foreground = unsafe { GetForegroundWindow() };
        let mut ctx = EnumContext {
            pids,
            foreground,
            best_visible: None,
            fallback_iconic: None,
        };
        // SAFETY: `enum_game_windows` is a valid callback and `&mut ctx` remains live
        // until `EnumWindows` returns.
        unsafe {
            EnumWindows(
                Some(enum_game_windows),
                (&mut ctx as *mut EnumContext<'_>) as LPARAM,
            )
        };
        if let Some((hwnd, rect, _)) = ctx.best_visible {
            Some(GameWindowCandidate {
                hwnd,
                visible_rect: Some(rect),
            })
        } else {
            ctx.fallback_iconic.map(|hwnd| GameWindowCandidate {
                hwnd,
                visible_rect: None,
            })
        }
    }

    pub(super) fn resolve_target(
        overlay_hwnd: Option<HWND>,
        main_window: Option<&YapfastWindow>,
        game_pids: &[u32],
        foreground_game: Option<GameWindowCandidate>,
        edit_mode: bool,
        saved_monitor_rect: Option<[i32; 4]>,
        first_show: bool,
    ) -> Option<(TargetPlacementKey, f32)> {
        let main_hwnd = main_window.and_then(|win| slint_window_hwnd(win.window()));

        // - In normal in-game mode (`!edit_mode`), anchor STRICTLY to the
        //   actively foreground game window (`foreground_game`) — NEVER fall
        //   back to background/minimized game windows or the primary monitor.
        // - In Adjust Position (`edit_mode`), stay on the monitor where the
        //   user dragged the overlay after initial show; on initial open, prefer
        //   a running game's monitor, then the last saved drag monitor, then
        //   Yapfast's monitor.
        let (monitor, target_rect) = if edit_mode
            && !first_show
            && let Some(hwnd) = overlay_hwnd
        {
            // SAFETY: `hwnd` is the live overlay window on this UI thread.
            let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
            let (_, work_rc) = monitor_info(monitor)?;
            (monitor, work_rc)
        } else if let Some(game) = foreground_game {
            // SAFETY: `game.hwnd` is the live foreground game window.
            let monitor = unsafe { MonitorFromWindow(game.hwnd, MONITOR_DEFAULTTONEAREST) };
            let (mon_rc, work_rc) = monitor_info(monitor)?;
            let rect = resolve_game_target_rect(mon_rc, work_rc, game.visible_rect);
            (monitor, rect)
        } else if edit_mode {
            if let Some(game) = find_game_window(game_pids) {
                // SAFETY: `game.hwnd` was returned by `EnumWindows`.
                let monitor = unsafe { MonitorFromWindow(game.hwnd, MONITOR_DEFAULTTONEAREST) };
                let (_, work_rc) = monitor_info(monitor)?;
                (monitor, work_rc)
            } else {
                let monitor = if let Some([left, top, right, bottom]) = saved_monitor_rect {
                    let rc = RECT {
                        left,
                        top,
                        right,
                        bottom,
                    };
                    // SAFETY: `rc` is a valid initialized `RECT`; `MONITOR_DEFAULTTONEAREST`
                    // gracefully handles disconnected secondary monitors.
                    unsafe { MonitorFromRect(&rc, MONITOR_DEFAULTTONEAREST) }
                } else {
                    // SAFETY: `main_hwnd` is a live UI-thread window or null with `MONITOR_DEFAULTTOPRIMARY`.
                    unsafe {
                        match main_hwnd {
                            Some(hwnd) => MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST),
                            None => {
                                MonitorFromWindow(std::ptr::null_mut(), MONITOR_DEFAULTTOPRIMARY)
                            }
                        }
                    }
                };
                let (_, work_rc) = monitor_info(monitor)?;
                (monitor, work_rc)
            }
        } else {
            return None;
        };

        let dpi_scale = monitor_dpi_scale(monitor);
        Some((
            TargetPlacementKey {
                monitor: monitor as isize,
                rect: target_rect,
                dpi_scale_bits: dpi_scale.to_bits(),
            },
            dpi_scale,
        ))
    }

    fn normalized_for_hwnd(hwnd: HWND) -> Option<(f32, f32, [i32; 4])> {
        let mut win_rc = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        // SAFETY: `hwnd` is a live UI-thread window and `win_rc` is a valid out buffer.
        if unsafe { GetWindowRect(hwnd, &mut win_rc) } == 0 {
            return None;
        }
        // SAFETY: `hwnd` is a live UI-thread window.
        let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
        let (mon_rc, work_rc) = monitor_info(monitor)?;
        let dpi_scale = monitor_dpi_scale(monitor);
        let overlay_w = (win_rc.right - win_rc.left).max(1);
        let overlay_h = (win_rc.bottom - win_rc.top).max(1);
        let (nx, ny) = normalize_in_rect(
            work_rc,
            win_rc.left,
            win_rc.top,
            overlay_w,
            overlay_h,
            dpi_scale,
        );
        Some((nx, ny, mon_rc.as_array()))
    }

    #[derive(Default)]
    struct NativeDragState {
        active: bool,
        start_cursor: (i32, i32),
        start_win: (i32, i32),
        dirty_norm: Option<(f32, f32, [i32; 4])>,
    }

    struct WndContext {
        edit_mode: Cell<bool>,
        drag: RefCell<NativeDragState>,
        on_position_saved: RefCell<Option<PositionSavedCb>>,
    }

    fn finish_drag(hwnd: HWND, ctx: &WndContext, flush_dirty_only: bool) {
        let saved = {
            let mut drag = ctx.drag.borrow_mut();
            if drag.active {
                drag.active = false;
                if let Some(live) = normalized_for_hwnd(hwnd) {
                    drag.dirty_norm = Some(live);
                }
                drag.dirty_norm.take()
            } else if flush_dirty_only {
                drag.dirty_norm.take()
            } else {
                None
            }
        };
        if let Some((nx, ny, mon_rect)) = saved {
            let cb = ctx.on_position_saved.borrow().clone();
            if let Some(cb) = cb {
                cb(nx, ny, Some(mon_rect));
            }
        }
    }

    unsafe extern "system" fn overlay_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        // SAFETY: reads the `GWLP_USERDATA` pointer installed after `CreateWindowExW`
        // and cleared to 0 before `DestroyWindow` in `NativeOverlayWindow::drop`.
        let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const WndContext;
        if ptr.is_null() {
            // SAFETY: forwards unhandled messages during create/destroy to Win32 default proc.
            return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
        }
        // SAFETY: `ptr` points to the heap-allocated `WndContext` owned by
        // `NativeOverlayWindow` on this UI thread for the full lifetime of `hwnd`.
        let ctx = unsafe { &*ptr };

        match msg {
            WM_MOUSEACTIVATE => MA_NOACTIVATE as LRESULT,
            WM_CLOSE => 0,
            WM_NCHITTEST => {
                if ctx.edit_mode.get() {
                    HTCLIENT as LRESULT
                } else {
                    HTTRANSPARENT as LRESULT
                }
            }
            WM_SETCURSOR => {
                if ctx.edit_mode.get() {
                    // SAFETY: loads and activates the standard 4-way move cursor.
                    unsafe {
                        let cursor = LoadCursorW(std::ptr::null_mut(), IDC_SIZEALL);
                        if !cursor.is_null() {
                            SetCursor(cursor);
                        }
                    }
                    return 1;
                }
                // SAFETY: standard fallback when not in interactive edit mode.
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
            WM_LBUTTONDOWN => {
                if ctx.edit_mode.get() {
                    let mut cursor = POINT { x: 0, y: 0 };
                    let mut rect = RECT {
                        left: 0,
                        top: 0,
                        right: 0,
                        bottom: 0,
                    };
                    // SAFETY: `hwnd` is live on this UI thread; `cursor` and `rect` are valid buffers.
                    let ok = unsafe {
                        GetCursorPos(&mut cursor) != 0 && GetWindowRect(hwnd, &mut rect) != 0
                    };
                    if ok {
                        {
                            let mut drag = ctx.drag.borrow_mut();
                            drag.active = true;
                            drag.start_cursor = (cursor.x, cursor.y);
                            drag.start_win = (rect.left, rect.top);
                            drag.dirty_norm = None;
                        }
                        // SAFETY: captures pointer input on this UI-thread window during drag.
                        unsafe {
                            SetCapture(hwnd);
                        }
                    }
                }
                0
            }
            WM_MOUSEMOVE => {
                let drag_info = {
                    let drag = ctx.drag.borrow();
                    drag.active.then_some((drag.start_cursor, drag.start_win))
                };
                if let Some((start_cursor, start_win)) = drag_info {
                    let mut cursor = POINT { x: 0, y: 0 };
                    // SAFETY: `cursor` is a valid out buffer.
                    if unsafe { GetCursorPos(&mut cursor) } != 0 {
                        let new_x = start_win
                            .0
                            .saturating_add(cursor.x.saturating_sub(start_cursor.0));
                        let new_y = start_win
                            .1
                            .saturating_add(cursor.y.saturating_sub(start_cursor.1));
                        // SAFETY: moves this UI-thread layered window without stealing focus
                        // or altering any other window's Z-order.
                        unsafe {
                            SetWindowPos(
                                hwnd,
                                HWND_TOPMOST,
                                new_x,
                                new_y,
                                0,
                                0,
                                SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
                            );
                        }
                        if let Some(norm) = normalized_for_hwnd(hwnd) {
                            ctx.drag.borrow_mut().dirty_norm = Some(norm);
                        }
                    }
                }
                0
            }
            WM_LBUTTONUP => {
                let was_active = ctx.drag.borrow().active;
                if was_active {
                    // SAFETY: releases mouse capture acquired in `WM_LBUTTONDOWN`.
                    unsafe {
                        ReleaseCapture();
                    }
                    finish_drag(hwnd, ctx, false);
                }
                0
            }
            WM_CAPTURECHANGED => {
                finish_drag(hwnd, ctx, false);
                0
            }
            // SAFETY: forwards all other Win32 messages unchanged.
            _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        }
    }

    struct LayeredSurface {
        mem_dc: HDC,
        dib: HBITMAP,
        old_bmp: HGDIOBJ,
        bits: *mut u8,
        width: i32,
        height: i32,
    }

    impl LayeredSurface {
        fn create(width: i32, height: i32) -> Option<Self> {
            if width <= 0 || height <= 0 {
                return None;
            }
            // SAFETY: acquires the screen DC briefly to create a compatible memory DC and
            // 32-bit top-down BGRA DIBSection, then releases the screen DC immediately.
            unsafe {
                let screen_dc = GetDC(std::ptr::null_mut());
                if screen_dc.is_null() {
                    return None;
                }
                let mem_dc = CreateCompatibleDC(screen_dc);
                ReleaseDC(std::ptr::null_mut(), screen_dc);
                if mem_dc.is_null() {
                    return None;
                }
                let bmi = BITMAPINFO {
                    bmiHeader: BITMAPINFOHEADER {
                        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                        biWidth: width,
                        biHeight: -height, // Top-down DIB matching Skia TopLeft origin.
                        biPlanes: 1,
                        biBitCount: 32,
                        biCompression: BI_RGB,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                let mut raw_bits: *mut std::ffi::c_void = std::ptr::null_mut();
                let dib = CreateDIBSection(
                    mem_dc,
                    &bmi,
                    DIB_RGB_COLORS,
                    &mut raw_bits,
                    std::ptr::null_mut(),
                    0,
                );
                if dib.is_null() || raw_bits.is_null() {
                    if !dib.is_null() {
                        DeleteObject(dib);
                    }
                    DeleteDC(mem_dc);
                    return None;
                }
                let old_bmp = SelectObject(mem_dc, dib);
                let hgdi_error = usize::MAX as HGDIOBJ;
                if old_bmp.is_null() || old_bmp == hgdi_error {
                    DeleteObject(dib);
                    DeleteDC(mem_dc);
                    return None;
                }
                Some(Self {
                    mem_dc,
                    dib,
                    old_bmp,
                    bits: raw_bits.cast::<u8>(),
                    width,
                    height,
                })
            }
        }

        fn pixels_mut(&mut self) -> &mut [u8] {
            let len = (self.width as usize) * (self.height as usize) * 4;
            // SAFETY: `self.bits` is owned by `self.dib` for `len` bytes until `Drop`.
            unsafe { std::slice::from_raw_parts_mut(self.bits, len) }
        }
    }

    impl Drop for LayeredSurface {
        fn drop(&mut self) {
            // SAFETY: restores the original bitmap into `mem_dc` before deleting the DIB and DC.
            unsafe {
                if !self.old_bmp.is_null() {
                    SelectObject(self.mem_dc, self.old_bmp);
                }
                if !self.dib.is_null() {
                    DeleteObject(self.dib);
                }
                if !self.mem_dc.is_null() {
                    DeleteDC(self.mem_dc);
                }
            }
        }
    }

    pub(super) struct NativeOverlayWindow {
        hwnd: HWND,
        ctx: *mut WndContext,
        surface: Option<LayeredSurface>,
        present_failures: u32,
    }

    impl NativeOverlayWindow {
        pub(super) fn create(
            x: i32,
            y: i32,
            w: i32,
            h: i32,
            edit_mode: bool,
            on_position_saved: PositionSavedCb,
        ) -> Option<Self> {
            if !ensure_window_class() {
                return None;
            }
            let class_name = overlay_class_wide();
            let title = encode_wide_nul("Yapfast Voice Overlay");
            let mut ex_style = WS_EX_TOPMOST | WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
            if !edit_mode {
                ex_style |= WS_EX_TRANSPARENT;
            }
            // SAFETY: creates an initially hidden borderless `WS_POPUP` layered window at the
            // exact target rectangle; no `WS_CAPTION` / `WS_BORDER` / `WS_SYSMENU` styles exist.
            let hwnd = unsafe {
                let hinstance = GetModuleHandleW(std::ptr::null());
                CreateWindowExW(
                    ex_style,
                    class_name.as_ptr(),
                    title.as_ptr(),
                    WS_POPUP | WS_CLIPSIBLINGS,
                    x,
                    y,
                    w.max(1),
                    h.max(1),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    hinstance,
                    std::ptr::null(),
                )
            };
            if hwnd.is_null() {
                return None;
            }

            let ctx = Box::into_raw(Box::new(WndContext {
                edit_mode: Cell::new(edit_mode),
                drag: RefCell::new(NativeDragState::default()),
                on_position_saved: RefCell::new(Some(on_position_saved)),
            }));
            // SAFETY: installs `ctx` into `GWLP_USERDATA`, removes any taskbar tab, and disables
            // DWM show/hide fade transitions over games.
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, ctx as isize);
                let disable_transitions: u32 = 1;
                let _ = DwmSetWindowAttribute(
                    hwnd,
                    DWMWA_TRANSITIONS_FORCEDISABLED,
                    (&disable_transitions as *const u32).cast(),
                    std::mem::size_of::<u32>() as u32,
                );
            }
            delete_taskbar_tab(hwnd);

            Some(Self {
                hwnd,
                ctx,
                surface: None,
                present_failures: 0,
            })
        }

        pub(super) fn hwnd(&self) -> HWND {
            self.hwnd
        }

        fn ctx(&self) -> &WndContext {
            // SAFETY: `self.ctx` is owned by `self` and lives until `Drop`.
            unsafe { &*self.ctx }
        }

        pub(super) fn set_on_position_saved(&self, cb: PositionSavedCb) {
            *self.ctx().on_position_saved.borrow_mut() = Some(cb);
        }

        pub(super) fn is_dragging(&self) -> bool {
            self.ctx().drag.borrow().active
        }

        pub(super) fn current_pos(&self) -> Option<(i32, i32)> {
            let mut rc = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            // SAFETY: `self.hwnd` is live on this UI thread.
            (unsafe { GetWindowRect(self.hwnd, &mut rc) } != 0).then_some((rc.left, rc.top))
        }

        pub(super) fn set_edit_mode(&self, edit_mode: bool) {
            self.ctx().edit_mode.set(edit_mode);
            // SAFETY: updates `WS_EX_TRANSPARENT` cleanly on this UI-thread layered popup.
            // Never write `WS_EX_TOPMOST` via `SetWindowLongPtrW` (MSDN requires managing
            // topmost strictly through `CreateWindowExW` / `SetWindowPos`).
            unsafe {
                let ex = GetWindowLongPtrW(self.hwnd, GWL_EXSTYLE);
                let mut desired = (ex & !(WS_EX_APPWINDOW as isize))
                    | (WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE) as isize;
                if edit_mode {
                    desired &= !(WS_EX_TRANSPARENT as isize);
                } else {
                    desired |= WS_EX_TRANSPARENT as isize;
                }
                if desired != ex {
                    SetWindowLongPtrW(self.hwnd, GWL_EXSTYLE, desired);
                }
            }
        }

        pub(super) fn flush_drag(&self) {
            let was_active = self.ctx().drag.borrow().active;
            if was_active {
                // SAFETY: releases mouse capture if currently dragging.
                unsafe {
                    ReleaseCapture();
                }
            }
            finish_drag(self.hwnd, self.ctx(), true);
        }

        pub(super) fn hide_without_teardown(&self) {
            // SAFETY: `SW_HIDE` hides the popup without releasing `HWND` or `DIBSection`.
            unsafe {
                ShowWindow(self.hwnd, SW_HIDE);
            }
        }

        pub(super) fn move_to(&self, x: i32, y: i32, reveal: bool) {
            let mut flags = SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER;
            if reveal {
                flags |= SWP_SHOWWINDOW;
            }
            // SAFETY: repositions this UI-thread topmost window without stealing focus
            // or perturbing any other window's Z-order.
            unsafe {
                SetWindowPos(self.hwnd, HWND_TOPMOST, x, y, 0, 0, flags);
                if reveal {
                    ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
                }
            }
        }

        pub(super) fn ensure_topmost(&self) {
            // SAFETY: re-asserts topmost z-order without moving, resizing, activating,
            // or perturbing any other window's Z-order.
            unsafe {
                SetWindowPos(
                    self.hwnd,
                    HWND_TOPMOST,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
                );
            }
        }

        #[allow(clippy::too_many_arguments)]
        pub(super) fn paint_and_present(
            &mut self,
            x: i32,
            y: i32,
            phys_w: i32,
            phys_h: i32,
            dpi_scale: f32,
            rows: &[OverlayPersonRow],
            config: OverlayConfig,
            live_color: slint::Color,
            reveal: bool,
        ) {
            const MAX_SURFACE_RECREATIONS: u32 = 2;
            if phys_w <= 0 || phys_h <= 0 {
                return;
            }
            for attempt in 0..=1u8 {
                let needs_surface = self
                    .surface
                    .as_ref()
                    .is_none_or(|s| s.width != phys_w || s.height != phys_h);
                if needs_surface {
                    self.surface = LayeredSurface::create(phys_w, phys_h);
                }
                let Some(surface) = self.surface.as_mut() else {
                    tracing::warn!(phys_w, phys_h, "could not create layered overlay surface");
                    return;
                };

                let Some(row_bytes) = (phys_w as usize).checked_mul(4) else {
                    return;
                };
                let info = ImageInfo::new(
                    (phys_w, phys_h),
                    ColorType::BGRA8888,
                    AlphaType::Premul,
                    ColorSpace::new_srgb(),
                );
                {
                    let pixels = surface.pixels_mut();
                    let Some(mut skia_surface) =
                        surfaces::wrap_pixels(&info, pixels, Some(row_bytes), None)
                    else {
                        self.surface = None;
                        return;
                    };
                    render_overlay(
                        skia_surface.canvas(),
                        phys_w as f32 / dpi_scale,
                        phys_h as f32 / dpi_scale,
                        dpi_scale,
                        rows,
                        config,
                        live_color,
                    );
                }

                let pt_dst = POINT { x, y };
                let size = SIZE {
                    cx: phys_w,
                    cy: phys_h,
                };
                let pt_src = POINT { x: 0, y: 0 };
                let blend = BLENDFUNCTION {
                    BlendOp: AC_SRC_OVER as u8,
                    BlendFlags: 0,
                    SourceConstantAlpha: 255,
                    AlphaFormat: AC_SRC_ALPHA as u8,
                };
                // SAFETY: updates the layered window's premultiplied BGRA bitmap atomically
                // via `UpdateLayeredWindow`, captures the exact Win32 error before `ReleaseDC`,
                // and only reveals the window when presentation succeeded.
                let (updated, win32_err) = unsafe {
                    let screen_dc = GetDC(std::ptr::null_mut());
                    if screen_dc.is_null() {
                        (false, GetLastError())
                    } else {
                        let ok = UpdateLayeredWindow(
                            self.hwnd,
                            screen_dc,
                            &pt_dst,
                            &size,
                            surface.mem_dc,
                            &pt_src,
                            0,
                            &blend,
                            ULW_ALPHA,
                        ) != 0;
                        let err = if ok { 0 } else { GetLastError() };
                        ReleaseDC(std::ptr::null_mut(), screen_dc);
                        (ok, err)
                    }
                };
                if updated {
                    self.present_failures = 0;
                    if reveal {
                        // SAFETY: reveals the validated layered window without stealing focus.
                        unsafe {
                            ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
                            SetWindowPos(
                                self.hwnd,
                                HWND_TOPMOST,
                                x,
                                y,
                                phys_w,
                                phys_h,
                                SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_SHOWWINDOW,
                            );
                        }
                    }
                    return;
                }
                self.present_failures = self.present_failures.saturating_add(1);
                if self.present_failures <= 3 || self.present_failures.is_power_of_two() {
                    tracing::warn!(
                        win32_error = win32_err,
                        failures = self.present_failures,
                        phys_w,
                        phys_h,
                        "UpdateLayeredWindow failed; withholding overlay reveal"
                    );
                }
                // Drop potentially invalidated GDI surface and perform at most one bounded
                // recreation attempt per call (capped across calls to avoid infinite retry loops).
                self.surface = None;
                if attempt > 0 || self.present_failures > MAX_SURFACE_RECREATIONS {
                    return;
                }
            }
        }
    }

    impl Drop for NativeOverlayWindow {
        fn drop(&mut self) {
            // SAFETY: clear `GWLP_USERDATA` before `DestroyWindow` so `overlay_wnd_proc` never
            // dereferences `self.ctx` during teardown, then free `self.ctx`.
            unsafe {
                SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
                DestroyWindow(self.hwnd);
                drop(Box::from_raw(self.ctx));
            }
        }
    }

    fn slint_color_to_skia(c: slint::Color) -> Color {
        Color::from_argb(c.alpha(), c.red(), c.green(), c.blue())
    }

    fn make_font(tf: &Typeface, size: f32) -> Font {
        let mut font = Font::from_typeface(tf.clone(), size);
        // Grayscale AA only (never LCD subpixel AA) for clean alpha on UpdateLayeredWindow.
        font.set_edging(Edging::AntiAlias);
        font.set_subpixel(true);
        font
    }

    fn measure_text(assets: &SkiaAssets, text: &str, font: &Font, style: FontStyle) -> f32 {
        let primary_tf = font.typeface();
        if text
            .chars()
            .all(|ch| ch.is_whitespace() || primary_tf.unichar_to_glyph(ch as i32) != 0)
        {
            return font.measure_str(text, None).0;
        }
        let mut total = 0.0f32;
        let size = font.size();
        for ch in text.chars() {
            let mut buf = [0u8; 4];
            let s = ch.encode_utf8(&mut buf);
            if primary_tf.unichar_to_glyph(ch as i32) != 0 {
                total += font.measure_str(s, None).0;
            } else if let Some(fb) =
                assets
                    .font_mgr
                    .match_family_style_character("", style, &[], ch as i32)
            {
                let fb_font = make_font(&fb, size);
                total += fb_font.measure_str(s, None).0;
            } else {
                total += font.measure_str(s, None).0;
            }
        }
        total
    }

    fn draw_text(
        canvas: &skia_safe::Canvas,
        assets: &SkiaAssets,
        text: &str,
        pos: (f32, f32),
        font: &Font,
        style: FontStyle,
        paint: &Paint,
    ) {
        let (x, baseline_y) = pos;
        let primary_tf = font.typeface();
        if text
            .chars()
            .all(|ch| ch.is_whitespace() || primary_tf.unichar_to_glyph(ch as i32) != 0)
        {
            canvas.draw_str(text, (x, baseline_y), font, paint);
            return;
        }
        let mut cursor_x = x;
        let size = font.size();
        let mut run = String::new();
        for ch in text.chars() {
            if primary_tf.unichar_to_glyph(ch as i32) != 0 {
                run.push(ch);
                continue;
            }
            if !run.is_empty() {
                canvas.draw_str(&run, (cursor_x, baseline_y), font, paint);
                cursor_x += font.measure_str(&run, None).0;
                run.clear();
            }
            let mut buf = [0u8; 4];
            let s: &str = ch.encode_utf8(&mut buf);
            if let Some(fb) =
                assets
                    .font_mgr
                    .match_family_style_character("", style, &[], ch as i32)
            {
                let fb_font = make_font(&fb, size);
                canvas.draw_str(s, (cursor_x, baseline_y), &fb_font, paint);
                cursor_x += fb_font.measure_str(s, None).0;
            } else {
                canvas.draw_str(s, (cursor_x, baseline_y), font, paint);
                cursor_x += font.measure_str(s, None).0;
            }
        }
        if !run.is_empty() {
            canvas.draw_str(&run, (cursor_x, baseline_y), font, paint);
        }
    }

    fn elide_text(
        assets: &SkiaAssets,
        text: &str,
        max_w: f32,
        font: &Font,
        style: FontStyle,
    ) -> (String, f32) {
        let full_w = measure_text(assets, text, font, style);
        if full_w <= max_w || text.is_empty() {
            return (text.to_owned(), full_w);
        }
        let ellipsis = "\u{2026}";
        let ell_w = font.measure_str(ellipsis, None).0;
        if ell_w >= max_w {
            return (ellipsis.to_owned(), ell_w);
        }
        let budget = max_w - ell_w;
        let mut out = String::new();
        let mut acc_w = 0.0f32;
        for ch in text.chars() {
            let mut buf = [0u8; 4];
            let s = ch.encode_utf8(&mut buf);
            let ch_w = measure_text(assets, s, font, style);
            if acc_w + ch_w > budget {
                break;
            }
            out.push(ch);
            acc_w += ch_w;
        }
        out.push_str(ellipsis);
        (out, acc_w + ell_w)
    }

    fn slint_image_to_skia(img: &slint::Image) -> Option<Image> {
        let buf = img.to_rgba8_premultiplied()?;
        let w = i32::try_from(buf.width()).ok()?;
        let h = i32::try_from(buf.height()).ok()?;
        if w <= 0 || h <= 0 {
            return None;
        }
        let info = ImageInfo::new(
            (w, h),
            ColorType::RGBA8888,
            AlphaType::Premul,
            ColorSpace::new_srgb(),
        );
        let data = Data::new_copy(buf.as_bytes());
        images::raster_from_data(&info, data, (w as usize) * 4)
    }

    fn draw_mic_off_icon(
        canvas: &skia_safe::Canvas,
        assets: &SkiaAssets,
        x: f32,
        y: f32,
        size: f32,
        color: Color,
    ) {
        let k = size / 24.0;
        canvas.save();
        canvas.translate((x, y));
        canvas.scale((k, k));

        // Mask the mic capsule and arc with the diagonal slash cutout matching `mic-off.svg`.
        let local_bounds = Rect::from_xywh(0.0, 0.0, 24.0, 24.0);
        canvas.save_layer(&SaveLayerRec::default().bounds(&local_bounds));
        let mut fill = Paint::default();
        fill.set_anti_alias(true);
        fill.set_color(color);
        let capsule = RRect::new_rect_xy(Rect::from_xywh(7.5, 1.5, 9.0, 13.5), 4.5, 4.5);
        canvas.draw_rrect(capsule, &fill);

        if let Some(arc) = &assets.mic_off_arc {
            let mut stroke = Paint::default();
            stroke.set_anti_alias(true);
            stroke.set_style(PaintStyle::Stroke);
            stroke.set_stroke_width(2.15);
            stroke.set_stroke_cap(PaintCap::Round);
            stroke.set_color(color);
            canvas.draw_path(arc, &stroke);
        }

        let mut cut = Paint::default();
        cut.set_anti_alias(true);
        cut.set_style(PaintStyle::Stroke);
        cut.set_stroke_width(5.5);
        cut.set_stroke_cap(PaintCap::Round);
        cut.set_blend_mode(BlendMode::Clear);
        canvas.draw_line(Point::new(3.0, 3.0), Point::new(21.0, 21.0), &cut);
        canvas.restore();

        let mut slash = Paint::default();
        slash.set_anti_alias(true);
        slash.set_style(PaintStyle::Stroke);
        slash.set_stroke_width(2.5);
        slash.set_stroke_cap(PaintCap::Round);
        slash.set_color(color);
        canvas.draw_line(Point::new(3.0, 3.0), Point::new(21.0, 21.0), &slash);

        canvas.restore();
    }

    fn draw_headphone_off_icon(
        canvas: &skia_safe::Canvas,
        assets: &SkiaAssets,
        x: f32,
        y: f32,
        size: f32,
        color: Color,
    ) {
        let k = size / 24.0;
        canvas.save();
        canvas.translate((x, y));
        canvas.scale((k, k));
        if let Some(body) = &assets.headphone_off {
            let mut fill = Paint::default();
            fill.set_anti_alias(true);
            fill.set_color(color);
            canvas.draw_path(body, &fill);
        }
        let mut slash = Paint::default();
        slash.set_anti_alias(true);
        slash.set_style(PaintStyle::Stroke);
        slash.set_stroke_width(2.5);
        slash.set_stroke_cap(PaintCap::Round);
        slash.set_color(color);
        canvas.draw_line(Point::new(2.75, 2.75), Point::new(21.25, 21.25), &slash);
        canvas.restore();
    }

    fn draw_camera_icon(
        canvas: &skia_safe::Canvas,
        assets: &SkiaAssets,
        x: f32,
        y: f32,
        size: f32,
        color: Color,
    ) {
        let k = size / 24.0;
        canvas.save();
        canvas.translate((x, y));
        canvas.scale((k, k));
        if let Some(cam) = &assets.camera {
            let mut fill = Paint::default();
            fill.set_anti_alias(true);
            fill.set_color(color);
            canvas.draw_path(cam, &fill);
        }
        canvas.restore();
    }

    fn render_overlay(
        canvas: &skia_safe::Canvas,
        logical_w: f32,
        logical_h: f32,
        dpi_scale: f32,
        rows: &[OverlayPersonRow],
        config: OverlayConfig,
        live_color: slint::Color,
    ) {
        canvas.clear(Color::TRANSPARENT);
        canvas.save();
        canvas.scale((dpi_scale, dpi_scale));

        let s = config.scale_f32();

        // Adjust Position mode: frosted-slate translucent rounded box with crisp white dashes.
        // Normal in-game mode: 100% transparent backdrop (NO outer box or dashed border).
        if config.edit_mode {
            let radius = BASE_EDIT_RADIUS * s;
            let container = RRect::new_rect_xy(Rect::from_wh(logical_w, logical_h), radius, radius);
            let mut bg = Paint::default();
            bg.set_anti_alias(true);
            bg.set_color(Color::from_argb(0x74, 0x26, 0x2a, 0x34));
            canvas.draw_rrect(container, &bg);

            let dash_svg =
                dashed_rounded_rect_path(logical_w, logical_h, radius, 1.0, 6.5 * s, 4.5 * s);
            if let Some(dash_path) = Path::from_svg(&dash_svg) {
                let mut stroke = Paint::default();
                stroke.set_anti_alias(true);
                stroke.set_style(PaintStyle::Stroke);
                stroke.set_stroke_width((1.5 * s).max(1.25));
                stroke.set_stroke_cap(PaintCap::Round);
                stroke.set_color(Color::from_argb(0x88, 0xff, 0xff, 0xff));
                canvas.draw_path(&dash_path, &stroke);
            }
        }

        let opacity = config.opacity_f32().clamp(0.25, 1.0);
        let bounds = Rect::from_wh(logical_w, logical_h);
        canvas.save_layer_alpha_f(Some(bounds), opacity);

        with_skia_assets(|assets| {
            let pad = BASE_OUTER_PAD * s;
            let row_h = BASE_ROW_HEIGHT * s;
            let row_gap = BASE_ROW_SPACING * s;
            let speaking_ring_color = slint_color_to_skia(live_color);

            let semibold_style = FontStyle::new(Weight::SEMI_BOLD, Width::NORMAL, Slant::Upright);
            let bold_style = FontStyle::new(Weight::BOLD, Width::NORMAL, Slant::Upright);
            let font_regular = make_font(&assets.tf_semibold, 13.0 * s);
            let font_speaking = make_font(&assets.tf_bold, 13.0 * s);
            let font_initial = make_font(&assets.tf_bold, 12.0 * s);
            let font_live = make_font(&assets.tf_extrabold, 9.5 * s);
            let (_, live_metrics) = font_live.metrics();
            let live_text_w = font_live.measure_str("LIVE", None).0;
            let live_badge_w = live_text_w + 11.0 * s;
            let live_badge_h = 17.0 * s;

            let mut pill_paint = Paint::default();
            pill_paint.set_anti_alias(true);
            // Distinct deep dark translucent pill so nicknames pop crisply against BOTH
            // the frosted-slate Adjust Position box and any bright/dark game scene.
            pill_paint.set_color(Color::from_argb(0xe0, 0x0e, 0x10, 0x14));

            let mut pill_border = Paint::default();
            pill_border.set_anti_alias(true);
            pill_border.set_style(PaintStyle::Stroke);
            pill_border.set_stroke_width((0.8 * s).max(0.75));
            pill_border.set_color(Color::from_argb(0x1f, 0xff, 0xff, 0xff));

            let mut live_bg = Paint::default();
            live_bg.set_anti_alias(true);
            live_bg.set_color(Color::from_argb(0xff, 0xed, 0x42, 0x45));

            let mut white_text = Paint::default();
            white_text.set_anti_alias(true);
            white_text.set_color(Color::WHITE);

            let mut muted_text = Paint::default();
            muted_text.set_anti_alias(true);
            muted_text.set_color(Color::from_argb(0xeb, 0xf2, 0xf3, 0xf5));

            let icon_color = Color::from_argb(0xcc, 0xff, 0xff, 0xff);
            let sampling = SamplingOptions::new(FilterMode::Linear, MipmapMode::Linear);

            for (idx, row) in rows.iter().take(MAX_OVERLAY_ROWS).enumerate() {
                let row_y = pad + idx as f32 * (row_h + row_gap);
                let center_y = row_y + row_h * 0.5;

                // 1. Circular avatar + green speaking ring.
                let av_cx = pad + 15.0 * s;
                let av_r = 13.0 * s;
                if row.speaking {
                    let mut ring = Paint::default();
                    ring.set_anti_alias(true);
                    ring.set_style(PaintStyle::Stroke);
                    ring.set_stroke_width((2.0 * s).max(1.5));
                    ring.set_color(speaking_ring_color);
                    canvas.draw_circle(Point::new(av_cx, center_y), 14.0 * s, &ring);
                }

                let av_rect =
                    Rect::from_xywh(av_cx - av_r, center_y - av_r, av_r * 2.0, av_r * 2.0);
                let av_clip = RRect::new_rect_xy(av_rect, av_r, av_r);
                canvas.save();
                canvas.clip_rrect(av_clip, ClipOp::Intersect, true);
                if let Some(sk_img) = slint_image_to_skia(&row.picture) {
                    let iw = sk_img.width() as f32;
                    let ih = sk_img.height() as f32;
                    let side = iw.min(ih);
                    let src = Rect::from_xywh((iw - side) * 0.5, (ih - side) * 0.5, side, side);
                    let mut img_paint = Paint::default();
                    img_paint.set_anti_alias(true);
                    canvas.draw_image_rect_with_sampling_options(
                        &sk_img,
                        Some((&src, skia_safe::canvas::SrcRectConstraint::Fast)),
                        av_rect,
                        sampling,
                        &img_paint,
                    );
                } else {
                    let mut tint_paint = Paint::default();
                    tint_paint.set_anti_alias(true);
                    tint_paint.set_color(slint_color_to_skia(row.tint));
                    canvas.draw_rect(av_rect, &tint_paint);

                    let init_str = row.initial.as_str();
                    if !init_str.is_empty() {
                        let iw = measure_text(assets, init_str, &font_initial, bold_style);
                        let (_, im) = font_initial.metrics();
                        let baseline = center_y - (im.ascent + im.descent) * 0.5;
                        draw_text(
                            canvas,
                            assets,
                            init_str,
                            (av_cx - iw * 0.5, baseline),
                            &font_initial,
                            bold_style,
                            &white_text,
                        );
                    }
                }
                canvas.restore();

                // 2. Compact dark translucent pill with name, status icons, and LIVE badge.
                let pill_x = pad + 30.0 * s + 8.0 * s;
                let pill_h = 26.0 * s;
                let pill_y = center_y - pill_h * 0.5;
                let pill_r = pill_h * 0.5;
                let pad_l = 10.0 * s;
                let pad_r = if row.streaming { 5.0 * s } else { 9.0 * s };
                let gap = 5.0 * s;
                let icon_sz = 13.0 * s;
                let cam_sz = 14.0 * s;

                let mut trailing_w = 0.0f32;
                if row.locally_muted {
                    trailing_w += gap + icon_sz;
                }
                if row.muted {
                    trailing_w += gap + icon_sz;
                }
                if row.deafened {
                    trailing_w += gap + icon_sz;
                }
                if row.camera {
                    trailing_w += gap + cam_sz;
                }
                if row.streaming {
                    trailing_w += gap + live_badge_w;
                }

                let max_pill_w = (logical_w - pad - pill_x).max(44.0 * s);
                let max_name_w = (max_pill_w - pad_l - pad_r - trailing_w).max(16.0 * s);
                let (name_font, name_style, name_paint) = if row.speaking {
                    (&font_speaking, bold_style, &white_text)
                } else {
                    (&font_regular, semibold_style, &muted_text)
                };
                let (shown_name, name_w) =
                    elide_text(assets, row.name.as_str(), max_name_w, name_font, name_style);
                let pill_w = (pad_l + name_w + trailing_w + pad_r).clamp(44.0 * s, max_pill_w);
                let pill_rect = Rect::from_xywh(pill_x, pill_y, pill_w, pill_h);
                let pill_rrect = RRect::new_rect_xy(pill_rect, pill_r, pill_r);

                canvas.draw_rrect(pill_rrect, &pill_paint);
                canvas.draw_rrect(pill_rrect, &pill_border);

                let (_, nm) = name_font.metrics();
                let name_baseline = center_y - (nm.ascent + nm.descent) * 0.5;
                let mut cx = pill_x + pad_l;
                draw_text(
                    canvas,
                    assets,
                    &shown_name,
                    (cx, name_baseline),
                    name_font,
                    name_style,
                    name_paint,
                );
                cx += name_w;

                if row.locally_muted {
                    cx += gap;
                    if let Some(path) = &assets.mic_local {
                        let mut pen = Paint::default();
                        pen.set_anti_alias(true);
                        pen.set_color(icon_color);
                        pen.set_style(PaintStyle::Stroke);
                        pen.set_stroke_width(2.0);
                        pen.set_stroke_cap(PaintCap::Round);
                        canvas.save();
                        canvas.translate((cx, center_y - icon_sz * 0.5));
                        canvas.scale((icon_sz / 24., icon_sz / 24.));
                        canvas.draw_path(path, &pen);
                        if let Some(body) = &assets.mic_local_body {
                            pen.set_style(PaintStyle::Fill);
                            canvas.draw_path(body, &pen);
                        }
                        canvas.restore();
                    }
                    cx += icon_sz;
                }
                if row.muted {
                    cx += gap;
                    draw_mic_off_icon(
                        canvas,
                        assets,
                        cx,
                        center_y - icon_sz * 0.5,
                        icon_sz,
                        icon_color,
                    );
                    cx += icon_sz;
                }
                if row.deafened {
                    cx += gap;
                    draw_headphone_off_icon(
                        canvas,
                        assets,
                        cx,
                        center_y - icon_sz * 0.5,
                        icon_sz,
                        icon_color,
                    );
                    cx += icon_sz;
                }
                if row.camera {
                    cx += gap;
                    draw_camera_icon(
                        canvas,
                        assets,
                        cx,
                        center_y - cam_sz * 0.5,
                        cam_sz,
                        icon_color,
                    );
                    cx += cam_sz;
                }
                if row.streaming {
                    cx += gap;
                    let badge_y = center_y - live_badge_h * 0.5;
                    let badge_rect = Rect::from_xywh(cx, badge_y, live_badge_w, live_badge_h);
                    let badge_rrect =
                        RRect::new_rect_xy(badge_rect, live_badge_h * 0.5, live_badge_h * 0.5);
                    canvas.draw_rrect(badge_rrect, &live_bg);
                    let live_baseline =
                        center_y - (live_metrics.ascent + live_metrics.descent) * 0.5;
                    canvas.draw_str(
                        "LIVE",
                        (cx + (live_badge_w - live_text_w) * 0.5, live_baseline),
                        &font_live,
                        &white_text,
                    );
                }
            }
        });

        canvas.restore();
        canvas.restore();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visibility_gate_requires_foreground_game_in_normal_mode_and_allows_edit_mode() {
        let mut cfg = OverlayConfig::default();
        assert!(!should_arm_overlay(&cfg, true, true), "disabled never arms");
        assert!(
            !should_show_overlay(&cfg, true, true, true),
            "disabled never shows"
        );

        cfg.enabled = true;
        assert!(
            !should_arm_overlay(&cfg, true, false),
            "in voice without a real game must NOT arm overlay"
        );
        assert!(
            !should_show_overlay(&cfg, true, false, false),
            "in voice without a real game must NOT show overlay"
        );
        assert!(
            !should_arm_overlay(&cfg, false, true),
            "real game outside voice must NOT arm overlay"
        );
        assert!(
            !should_show_overlay(&cfg, false, true, true),
            "real game outside voice must NOT show overlay"
        );
        assert!(
            should_arm_overlay(&cfg, true, true),
            "in voice + background game arms foreground hook"
        );
        assert!(
            !should_show_overlay(&cfg, true, true, false),
            "background game while Alt+Tabbed out must NOT show overlay"
        );
        assert!(
            should_show_overlay(&cfg, true, true, true),
            "in voice + focused real game shows overlay"
        );

        cfg.edit_mode = true;
        assert!(
            should_arm_overlay(&cfg, false, false),
            "Adjust Position arms immediately outside voice and games"
        );
        assert!(
            should_show_overlay(&cfg, false, false, false),
            "Adjust Position immediately shows overlay even outside voice and games"
        );
        assert!(
            should_show_overlay(&cfg, true, true, false),
            "Adjust Position stays visible even while Yapfast is foreground"
        );

        cfg.enabled = false;
        assert!(
            !should_arm_overlay(&cfg, false, false),
            "disabling overlay overrides edit_mode arming"
        );
        assert!(
            !should_show_overlay(&cfg, false, false, false),
            "disabling overlay overrides edit_mode"
        );
    }

    #[test]
    fn normalized_placement_clamps_and_round_trips_across_monitors() {
        let monitor1 = ScreenRect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let monitor2 = ScreenRect {
            left: 1920,
            top: 0,
            right: 4480,
            bottom: 1440,
        };
        let (lw, lh) = logical_size(3, 1.0);
        let (ow, oh) = (lw as i32, lh as i32);

        // Top-left & bottom-right stay inside bounds with margin
        let (tl_x, tl_y) = place_in_rect(monitor1, ow, oh, 1.0, 0.0, 0.0);
        assert_eq!((tl_x, tl_y), (12, 12));
        let (br_x, br_y) = place_in_rect(monitor1, ow, oh, 1.0, 1.0, 1.0);
        assert_eq!(br_x + ow + 12, 1920);
        assert_eq!(br_y + oh + 12, 1080);

        // Arbitrary normalized position round-trips cleanly on a secondary 1440p monitor
        let (px, py) = place_in_rect(monitor2, ow, oh, 1.25, 0.35, 0.65);
        assert!(px >= monitor2.left && px + ow <= monitor2.right);
        assert!(py >= monitor2.top && py + oh <= monitor2.bottom);
        let (nx, ny) = normalize_in_rect(monitor2, px, py, ow, oh, 1.25);
        assert!((nx - 0.35).abs() < 0.01, "nx={nx}");
        assert!((ny - 0.65).abs() < 0.01, "ny={ny}");

        // Dual 1080p monitor (negative left coordinate secondary monitor) also round-trips cleanly
        let monitor_left = ScreenRect {
            left: -1920,
            top: 0,
            right: 0,
            bottom: 1040,
        };
        let (lx, ly) = place_in_rect(monitor_left, ow, oh, 1.0, 0.8, 0.25);
        assert!(lx >= monitor_left.left && lx + ow <= monitor_left.right);
        let (lnx, lny) = normalize_in_rect(monitor_left, lx, ly, ow, oh, 1.0);
        assert!((lnx - 0.8).abs() < 0.01, "lnx={lnx}");
        assert!((lny - 0.25).abs() < 0.01, "lny={lny}");

        // NaN / out-of-range inputs are safely clamped
        let (safe_x, safe_y) = place_in_rect(monitor1, ow, oh, 1.0, f32::NAN, 99.0);
        assert_eq!(safe_x, 12);
        assert_eq!(safe_y + oh + 12, 1080);
    }

    #[test]
    fn resolve_game_target_rect_distinguishes_fullscreen_windowed_and_minimized() {
        let mon = ScreenRect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let work = ScreenRect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1040,
        };
        // Fullscreen / borderless uses full monitor rect
        assert_eq!(resolve_game_target_rect(mon, work, Some(mon)), mon);
        // Windowed game uses clamped game window rect
        let windowed = ScreenRect {
            left: 300,
            top: 150,
            right: 1580,
            bottom: 870,
        };
        assert_eq!(
            resolve_game_target_rect(mon, work, Some(windowed)),
            windowed
        );
        // Minimized / no visible window falls back to work area (never -32000)
        assert_eq!(resolve_game_target_rect(mon, work, None), work);
    }

    #[test]
    fn legacy_corner_migrates_and_config_sanitizes_bounds() {
        assert_eq!(normalized_from_corner(0), (0.0, 0.0));
        assert_eq!(normalized_from_corner(1), (1.0, 0.0));
        assert_eq!(normalized_from_corner(2), (0.0, 1.0));
        assert_eq!(normalized_from_corner(3), (1.0, 1.0));

        let sanitized = OverlayConfig {
            enabled: false,
            speaking_only: true,
            opacity: 5,
            scale: 300,
            pos_x: -2.0,
            pos_y: f32::INFINITY,
            monitor_rect: Some([100, 100, 100, 100]),
            edit_mode: true,
        }
        .sanitized();
        assert_eq!(sanitized.opacity, MIN_OVERLAY_OPACITY);
        assert_eq!(sanitized.scale, MAX_OVERLAY_SCALE);
        assert_eq!(sanitized.pos_x, 0.0);
        assert_eq!(sanitized.pos_y, 0.0);
        assert_eq!(
            sanitized.monitor_rect, None,
            "degenerate monitor rect must be cleared"
        );
        assert!(!sanitized.edit_mode, "disabled overlay clears edit_mode");

        let valid_mon = OverlayConfig {
            enabled: true,
            monitor_rect: Some([1920, 0, 3840, 1080]),
            ..OverlayConfig::default()
        }
        .sanitized();
        assert_eq!(valid_mon.monitor_rect, Some([1920, 0, 3840, 1080]));
    }

    #[test]
    fn rows_signature_changes_when_avatar_url_changes() {
        let rows = demo_rows();
        let sig_a = rows_signature(
            &rows,
            &[Some("https://cdn.example/a.png".into()), None, None],
        );
        let sig_b = rows_signature(
            &rows,
            &[Some("https://cdn.example/b.png".into()), None, None],
        );
        assert_ne!(sig_a, sig_b);
    }

    #[test]
    fn rows_signature_and_build_rows_reflect_local_mute_without_affecting_local_user() {
        use yapfast_core::voice::{Participant, Phase};
        let mut voice = yapfast_core::voice::State {
            phase: Phase::Connected,
            room: Some("room-1".into()),
            participants: vec![
                Participant {
                    id: "local-1".into(),
                    user: "Me".into(),
                    person: "local-1".into(),
                    local: true,
                    muted: false,
                    deafened: false,
                    server_muted: false,
                    server_deafened: false,
                    speaking: false,
                    connected: true,
                    problem: None,
                    avatar: None,
                    color: None,
                    streaming: false,
                    video: None,
                },
                Participant {
                    id: "peer-1".into(),
                    user: "Alice".into(),
                    person: "peer-1".into(),
                    local: false,
                    muted: false,
                    deafened: false,
                    server_muted: false,
                    server_deafened: false,
                    speaking: true,
                    connected: true,
                    problem: None,
                    avatar: None,
                    color: None,
                    streaming: false,
                    video: None,
                },
            ],
            ..Default::default()
        };
        let cfg = OverlayConfig {
            enabled: true,
            ..OverlayConfig::default()
        };
        yapfast_core::volume::mute("local-1", true);
        yapfast_core::volume::mute("peer-1", false);
        let (rows_unmuted, urls) = build_rows(&voice, &cfg);
        assert!(!rows_unmuted[0].locally_muted);
        assert!(!rows_unmuted[1].locally_muted);
        let sig_unmuted = rows_signature(&rows_unmuted, &urls);

        yapfast_core::volume::mute("peer-1", true);
        let (rows_muted, urls2) = build_rows(&voice, &cfg);
        assert!(!rows_muted[0].locally_muted);
        assert!(rows_muted[1].locally_muted);
        let sig_muted = rows_signature(&rows_muted, &urls2);
        assert_ne!(sig_unmuted, sig_muted);

        yapfast_core::volume::mute("local-1", false);
        yapfast_core::volume::mute("peer-1", false);
        voice.phase = Phase::Disconnected;
    }

    #[test]
    fn dashed_rounded_rect_path_produces_clean_closed_vector_segments() {
        let path = dashed_rounded_rect_path(280.0, 120.0, 14.0, 1.0, 6.5, 4.5);
        assert!(path.starts_with("M "), "path must start with MoveTo");
        assert!(path.contains(" L "), "path must contain LineTo segments");
        assert!(
            path.matches("M ").count() >= 20,
            "perimeter should have evenly distributed dashes"
        );
        assert!(!path.contains("NaN"));
    }

    #[test]
    fn demo_rows_cover_speaking_camera_muted_deafened_and_live_badge() {
        let rows = demo_rows();
        assert!(rows.len() >= 2);
        assert!(rows.iter().any(|r| r.speaking && r.camera && r.streaming));
        assert!(rows.iter().any(|r| r.muted && r.deafened && r.streaming));
    }
}
