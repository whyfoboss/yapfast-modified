//! Moving pictures shown in the window, such as a camera in a call: each is
//! made at the size it's shown, straight into memory the UI shows without a
//! copy, in a few buffers [`Feed`] reuses frame after frame.

use std::{
    any::Any,
    ffi::{c_int, c_uchar, c_uint},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Instant,
};

/// YUV-to-RGB color matrix carried alongside planar I420 samples.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ColorMatrix {
    #[default]
    Bt601,
    Bt709,
    Bt2020,
}

/// Color matrix and luma/chroma range for an [`I420`] picture.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ColorInfo {
    pub matrix: ColorMatrix,
    pub full_range: bool,
}

impl ColorInfo {
    pub const BT601_LIMITED: Self = Self {
        matrix: ColorMatrix::Bt601,
        full_range: false,
    };
    pub const BT709_LIMITED: Self = Self {
        matrix: ColorMatrix::Bt709,
        full_range: false,
    };
    pub const BT709_FULL: Self = Self {
        matrix: ColorMatrix::Bt709,
        full_range: true,
    };

    pub const fn from_raw(bits: u32) -> Self {
        let matrix = match bits & 3 {
            1 => ColorMatrix::Bt709,
            2 => ColorMatrix::Bt2020,
            _ => ColorMatrix::Bt601,
        };
        Self {
            matrix,
            full_range: (bits & 4) != 0,
        }
    }

    pub const fn to_raw(self) -> u32 {
        let matrix = match self.matrix {
            ColorMatrix::Bt601 => 0,
            ColorMatrix::Bt709 => 1,
            ColorMatrix::Bt2020 => 2,
        };
        matrix | if self.full_range { 4 } else { 0 }
    }
}

/// A picture's planes as native code lays them out; see `native/picture.c`.
#[repr(C)]
pub(crate) struct RawPicture {
    pub width: c_int,
    pub height: c_int,
    pub y: *const c_uchar,
    pub u: *const c_uchar,
    pub v: *const c_uchar,
    pub y_stride: c_int,
    pub u_stride: c_int,
    pub v_stride: c_int,
    pub color: c_uint,
}

unsafe extern "C" {
    #[cfg_attr(not(feature = "discord"), allow(dead_code))]
    fn yapfast_i420_pack(
        picture: *const RawPicture,
        out: *mut c_uchar,
        width: c_int,
        height: c_int,
    );
    #[cfg_attr(not(feature = "discord"), allow(dead_code))]
    fn yapfast_i420_scale(
        picture: *const RawPicture,
        dst_y: *mut c_uchar,
        dst_y_stride: c_int,
        dst_u: *mut c_uchar,
        dst_u_stride: c_int,
        dst_v: *mut c_uchar,
        dst_v_stride: c_int,
        width: c_int,
        height: c_int,
    );
    fn yapfast_i420_to_rgba(
        picture: *const RawPicture,
        scratch: *mut c_uchar,
        rgba: *mut c_uchar,
        stride: c_int,
        width: c_int,
        height: c_int,
    );
}

/// An I420 picture's planes, borrowed from whoever made it.
#[derive(Clone, Copy)]
pub struct I420<'a> {
    pub width: u32,
    pub height: u32,
    pub y: &'a [u8],
    pub u: &'a [u8],
    pub v: &'a [u8],
    /// Bytes a row of luma, then of each chroma plane.
    pub strides: [u32; 3],
    pub color: ColorInfo,
}

impl<'a> I420<'a> {
    pub(crate) fn packed_len(width: u32, height: u32) -> usize {
        width as usize * height as usize
            + 2 * width.div_ceil(2) as usize * height.div_ceil(2) as usize
    }

    #[cfg(test)]
    pub(crate) fn from_packed(width: u32, height: u32, pixels: &'a [u8]) -> Self {
        Self::from_packed_with_color(width, height, pixels, ColorInfo::default())
    }

    pub(crate) fn from_packed_with_color(
        width: u32,
        height: u32,
        pixels: &'a [u8],
        color: ColorInfo,
    ) -> Self {
        let (y, chroma) = pixels.split_at(width as usize * height as usize);
        let (u, v) = chroma.split_at(chroma.len() / 2);
        Self {
            width,
            height,
            y,
            u,
            v,
            strides: [width, width.div_ceil(2), width.div_ceil(2)],
            color,
        }
    }

    #[cfg_attr(not(feature = "discord"), allow(dead_code))]
    pub(crate) fn pack(&self, out: &mut [u8], width: u32, height: u32) {
        self.check_planes();
        assert_eq!(out.len(), Self::packed_len(width, height));
        // SAFETY: the borrowed planes and destination hold the declared dimensions.
        unsafe {
            yapfast_i420_pack(
                &self.raw(),
                out.as_mut_ptr(),
                width as c_int,
                height as c_int,
            )
        }
    }

    /// Scales the picture into caller-owned I420 planes without allocating per frame.
    #[cfg_attr(not(feature = "discord"), allow(dead_code))]
    pub(crate) fn scale_into(
        &self,
        dst_y: &mut [u8],
        dst_u: &mut [u8],
        dst_v: &mut [u8],
        strides: [u32; 3],
        width: u32,
        height: u32,
    ) {
        self.check_planes();
        check_plane_slices([dst_y, dst_u, dst_v], strides, width, height);
        // SAFETY: source and destination planes hold the checked dimensions and strides.
        unsafe {
            yapfast_i420_scale(
                &self.raw(),
                dst_y.as_mut_ptr(),
                strides[0] as c_int,
                dst_u.as_mut_ptr(),
                strides[1] as c_int,
                dst_v.as_mut_ptr(),
                strides[2] as c_int,
                width as c_int,
                height as c_int,
            );
        }
    }

    /// Validates a foreign [`RawPicture`] header before creating Rust slices over
    /// its planes: checks non-null plane pointers, positive bounded dimensions,
    /// chroma dimensions, stride >= row width, and checked byte lengths within
    /// `isize::MAX`.
    pub(crate) fn validate_raw_planes(
        raw: &RawPicture,
    ) -> anyhow::Result<(u32, u32, usize, usize, usize)> {
        const MAX_PLANE_DIM: u32 = 16_384;
        if raw.width <= 0 || raw.height <= 0 {
            anyhow::bail!(
                "invalid I420 picture dimensions {}x{}",
                raw.width,
                raw.height
            );
        }
        let (width, height) = (raw.width as u32, raw.height as u32);
        if width > MAX_PLANE_DIM || height > MAX_PLANE_DIM {
            anyhow::bail!("I420 picture dimensions {width}x{height} exceed limit");
        }
        if raw.y.is_null() || raw.u.is_null() || raw.v.is_null() {
            anyhow::bail!("I420 picture contains null plane pointer");
        }
        let chroma_w = width.div_ceil(2);
        let chroma_h = height.div_ceil(2) as usize;
        if raw.y_stride <= 0 || raw.u_stride <= 0 || raw.v_stride <= 0 {
            anyhow::bail!(
                "I420 picture has non-positive stride ({}, {}, {})",
                raw.y_stride,
                raw.u_stride,
                raw.v_stride
            );
        }
        let (ys, us, vs) = (
            raw.y_stride as usize,
            raw.u_stride as usize,
            raw.v_stride as usize,
        );
        if ys < width as usize || us < chroma_w as usize || vs < chroma_w as usize {
            anyhow::bail!(
                "I420 plane stride smaller than row width ({width}x{height}, strides {ys}/{us}/{vs})"
            );
        }
        let checked_len =
            |stride: usize, rows: usize, cols: usize, name: &str| -> anyhow::Result<usize> {
                let len = stride
                    .checked_mul(rows - 1)
                    .and_then(|n| n.checked_add(cols))
                    .filter(|&n| n > 0 && n <= isize::MAX as usize)
                    .ok_or_else(|| anyhow::anyhow!("I420 {name} plane byte length overflow"))?;
                Ok(len)
            };
        let y_len = checked_len(ys, height as usize, width as usize, "Y")?;
        let u_len = checked_len(us, chroma_h, chroma_w as usize, "U")?;
        let v_len = checked_len(vs, chroma_h, chroma_w as usize, "V")?;
        Ok((width, height, y_len, u_len, v_len))
    }

    /// The planes `raw` points at, or none for an empty or malformed picture.
    ///
    /// # Safety
    /// `raw`'s planes must point to valid readable allocations covering at least
    /// the last active sample on the last row (not trailing padding), in a single
    /// allocation per plane and immutable throughout `'a`.
    pub(crate) unsafe fn from_raw(raw: &RawPicture) -> Option<Self> {
        let (width, height, y_len, u_len, v_len) = Self::validate_raw_planes(raw).ok()?;
        // SAFETY: validated non-null, stride >= row width, checked lengths <= isize::MAX,
        // and caller upholds allocation extent and lifetime `'a`.
        unsafe {
            Some(Self {
                width,
                height,
                y: std::slice::from_raw_parts(raw.y, y_len),
                u: std::slice::from_raw_parts(raw.u, u_len),
                v: std::slice::from_raw_parts(raw.v, v_len),
                strides: [
                    raw.y_stride as u32,
                    raw.u_stride as u32,
                    raw.v_stride as u32,
                ],
                color: ColorInfo::from_raw(raw.color),
            })
        }
    }

    pub(crate) fn raw(&self) -> RawPicture {
        RawPicture {
            width: self.width as c_int,
            height: self.height as c_int,
            y: self.y.as_ptr(),
            u: self.u.as_ptr(),
            v: self.v.as_ptr(),
            y_stride: self.strides[0] as c_int,
            u_stride: self.strides[1] as c_int,
            v_stride: self.strides[2] as c_int,
            color: self.color.to_raw() as c_uint,
        }
    }

    /// Writes the picture scaled to `width` by `height` as RGBA into `rgba`,
    /// `width * 4` bytes a row, scaling through `scratch`, which it sizes
    /// once and keeps for the next picture.
    pub fn to_rgba(&self, scratch: &mut Vec<u8>, rgba: &mut [u8], width: u32, height: u32) {
        assert!(rgba.len() >= width as usize * height as usize * 4);
        self.check_planes();
        if (width, height) != (self.width, self.height) {
            let chroma = width.div_ceil(2) as usize * height.div_ceil(2) as usize;
            scratch.resize(width as usize * height as usize + 2 * chroma, 0);
        }
        let raw = self.raw();
        // SAFETY: the planes outlive the call, `scratch` holds an I420
        // picture of the target size when it's needed, and `rgba` its RGBA.
        unsafe {
            yapfast_i420_to_rgba(
                &raw,
                scratch.as_mut_ptr(),
                rgba.as_mut_ptr(),
                (width * 4) as c_int,
                width as c_int,
                height as c_int,
            );
        }
    }

    pub(crate) fn check_planes(&self) {
        check_plane_slices(
            [self.y, self.u, self.v],
            self.strides,
            self.width,
            self.height,
        );
    }

    #[cfg_attr(not(feature = "discord"), allow(dead_code))]
    pub(crate) fn validate_planes(&self) -> Result<(), &'static str> {
        validate_plane_slices(
            [self.y, self.u, self.v],
            self.strides,
            self.width,
            self.height,
        )
    }
}

fn validate_plane_slices(
    planes: [&[u8]; 3],
    strides: [u32; 3],
    width: u32,
    height: u32,
) -> Result<(), &'static str> {
    let (w, h) = (width as usize, height as usize);
    let rows = [h, h.div_ceil(2), h.div_ceil(2)];
    let widths = [w, w.div_ceil(2), w.div_ceil(2)];
    for (index, plane) in planes.into_iter().enumerate() {
        let stride = strides[index] as usize;
        if stride < widths[index] {
            return Err("I420 plane stride is smaller than plane width");
        }
        if rows[index] == 0 || widths[index] == 0 || stride > c_int::MAX as usize {
            return Err("invalid I420 dimensions");
        }
        let needed = stride
            .checked_mul(rows[index] - 1)
            .and_then(|n| n.checked_add(widths[index]))
            .ok_or("I420 plane dimensions overflowed usize")?;
        if plane.len() < needed {
            return Err("I420 plane slice is shorter than its final row");
        }
    }
    Ok(())
}

fn check_plane_slices(planes: [&[u8]; 3], strides: [u32; 3], width: u32, height: u32) {
    if let Err(reason) = validate_plane_slices(planes, strides, width, height) {
        panic!("{reason}");
    }
}

/// The size a `width` by `height` picture takes to fit inside `bounds`,
/// keeping its shape, never larger than it is, at even sizes.
pub fn fit(width: u32, height: u32, (max_width, max_height): (u32, u32)) -> (u32, u32) {
    let scale = f64::min(
        1.0,
        f64::min(
            f64::from(max_width) / f64::from(width.max(1)),
            f64::from(max_height) / f64::from(height.max(1)),
        ),
    );
    let even = |value: f64| ((value as u32) & !1).max(2);
    (
        even(f64::from(width) * scale),
        even(f64::from(height) * scale),
    )
}

/// Memory a frame's RGBA pixels are made in, which the UI shows as it is.
pub trait FrameBuffer: Any + Send {
    fn size(&self) -> (u32, u32);
    /// The pixels to write, `width * 4` bytes a row.
    fn pixels_mut(&mut self) -> &mut [u8];
}

/// A frame buffer without a UI: a plain vector.
struct Plain {
    size: (u32, u32),
    pixels: Vec<u8>,
}

impl FrameBuffer for Plain {
    fn size(&self) -> (u32, u32) {
        self.size
    }

    fn pixels_mut(&mut self) -> &mut [u8] {
        &mut self.pixels
    }
}

/// Makes a buffer for a `width` by `height` frame.
pub type MakeFrame = fn(u32, u32) -> Box<dyn FrameBuffer>;

static MAKE_FRAME: OnceLock<MakeFrame> = OnceLock::new();

/// Makes every frame buffer with `make` from now on: the UI's own kind, so
/// it shows them without a copy.
pub fn set_frame_buffers(make: MakeFrame) {
    let _ = MAKE_FRAME.set(make);
}

fn make_frame(width: u32, height: u32) -> Box<dyn FrameBuffer> {
    match MAKE_FRAME.get() {
        Some(make) => make(width, height),
        None => Box::new(Plain {
            size: (width, height),
            pixels: vec![0; width as usize * height as usize * 4],
        }),
    }
}

/// The most buffers a feed keeps: one being written, one waiting for the
/// UI, the one on screen, and the one before it, which the renderer may
/// still hold until it draws the new one.
const BUFFERS: usize = 4;

/// One place on screen a moving picture shows, such as someone's tile in a
/// call: the size the UI shows it at, and its newest frame. Whoever makes
/// the pictures writes frames at that size; the UI takes the newest when it
/// draws. Neither waits on the other for longer than a swap.
#[derive(Clone, Default)]
pub struct Feed(Arc<Shared>);

type FrameWake = Arc<dyn Fn() + Send + Sync>;

struct Shared {
    frame_wake: Mutex<Option<FrameWake>>,
    /// The size shown, in pixels, as width and height in a word; zero while
    /// it isn't on screen.
    shown_at: AtomicU64,
    /// Whether it shows large, as the call's focused tile.
    large: AtomicBool,
    buffers: Mutex<Buffers>,
    /// Told whenever the size shown changes, or whether it's large, for a
    /// sender to match.
    shown: Option<Arc<tokio::sync::Notify>>,
    created_at: Instant,
}

impl Default for Shared {
    fn default() -> Self {
        Self {
            frame_wake: Mutex::default(),
            shown_at: AtomicU64::default(),
            large: AtomicBool::default(),
            buffers: Mutex::default(),
            shown: None,
            created_at: Instant::now(),
        }
    }
}

#[derive(Default)]
struct Buffers {
    /// Written and not taken yet.
    fresh: Option<Box<dyn FrameBuffer>>,
    /// A notification awaits the presenter's next attempt, even if the fresh buffer is being reused.
    wake_pending: bool,
    /// On screen, and the one before it.
    shown: Option<Box<dyn FrameBuffer>>,
    retired: Option<Box<dyn FrameBuffer>>,
    spare: Vec<Box<dyn FrameBuffer>>,
    /// Buffers made, including the one being written.
    made: usize,
}

impl Buffers {
    fn give_back(&mut self, buffer: Box<dyn FrameBuffer>) {
        self.spare.push(buffer);
    }
}

impl std::fmt::Debug for Feed {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Feed")
            .field("shown_at", &self.shown_at())
            .finish_non_exhaustive()
    }
}

impl PartialEq for Feed {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for Feed {}

impl Feed {
    pub fn new() -> Self {
        Self::default()
    }

    /// A feed that tells `shown` whenever the size it shows at changes, or
    /// whether it shows large, so whoever sends its pictures can send them
    /// to match, or stop.
    pub fn watched(shown: Arc<tokio::sync::Notify>) -> Self {
        Self(Arc::new(Shared {
            shown: Some(shown),
            ..Shared::default()
        }))
    }

    /// The UI shows the feed at `width` by `height` pixels, or nowhere.
    pub fn show_at(&self, size: Option<(u32, u32)>) {
        let word = size.map_or(0, |(width, height)| {
            u64::from(width) << 32 | u64::from(height)
        });
        if self.0.shown_at.swap(word, Ordering::Relaxed) != word {
            if size.is_none() {
                self.release();
            }
            if let Some(shown) = &self.0.shown {
                shown.notify_one();
            }
        }
    }

    /// Like hiding, but keep at most the last displayed frame for a short
    /// surface transition. The presenter must release it after its grace period.
    pub fn suspend(&self) -> bool {
        if self.0.shown_at.swap(0, Ordering::Relaxed) == 0 {
            return false;
        }
        let retained = {
            let mut buffers = self.lock();
            let shown = buffers.shown.take();
            let made = usize::from(shown.is_some());
            *buffers = Buffers {
                shown,
                made,
                ..Default::default()
            };
            made != 0
        };
        if let Some(shown) = &self.0.shown {
            shown.notify_one();
        }
        retained
    }

    /// The UI shows the feed large, as the tile in focus, or not.
    pub fn show_large(&self, large: bool) {
        if self.0.large.swap(large, Ordering::Relaxed) != large
            && let Some(shown) = &self.0.shown
        {
            shown.notify_one();
        }
    }

    /// Whether the UI shows the feed large.
    pub fn shown_large(&self) -> bool {
        self.0.large.load(Ordering::Relaxed)
    }

    /// The size the UI shows the feed at, in pixels, while it's on screen.
    pub fn shown_at(&self) -> Option<(u32, u32)> {
        let word = self.0.shown_at.load(Ordering::Relaxed);
        (word != 0).then_some(((word >> 32) as u32, word as u32))
    }

    pub(crate) fn created_at(&self) -> Instant {
        self.0.created_at
    }

    /// The size a `width` by `height` picture is made at for this feed:
    /// fitted inside where it shows. None while it isn't on screen.
    pub fn size_for(&self, width: u32, height: u32) -> Option<(u32, u32)> {
        self.shown_at().map(|bounds| fit(width, height, bounds))
    }

    /// Wakes the presenter when a new frame is ready. If a fresh frame already
    /// arrived before the wake callback was attached, fires immediately so the
    /// feed can never deadlock on a stale `wake_pending` flag.
    pub fn set_frame_wake(&self, wake: Option<FrameWake>) {
        let wake_clone = wake.clone();
        *self
            .0
            .frame_wake
            .lock()
            .unwrap_or_else(|err| err.into_inner()) = wake;
        let should_wake = {
            let mut buffers = self.lock();
            if wake_clone.is_some() && buffers.fresh.is_some() {
                buffers.wake_pending = true;
                true
            } else {
                buffers.wake_pending = false;
                false
            }
        };
        if should_wake && let Some(wake) = wake_clone {
            wake();
        }
    }

    /// Clears any latched `wake_pending` flag without consuming the buffered
    /// frame (e.g. when a tick runs while the surface is temporarily hidden).
    pub fn clear_wake(&self) {
        self.lock().wake_pending = false;
    }

    /// Makes the next frame, `width` by `height` RGBA pixels, with `fill`.
    pub fn write(&self, width: u32, height: u32, fill: impl FnOnce(&mut [u8])) {
        self.write_current(width, height, None, false, fill)
    }

    fn write_current(
        &self,
        width: u32,
        height: u32,
        live: Option<&std::sync::atomic::AtomicBool>,
        require_visible: bool,
        fill: impl FnOnce(&mut [u8]),
    ) {
        let retired = || {
            (require_visible && self.shown_at().is_none())
                || live.is_some_and(|v| !v.load(std::sync::atomic::Ordering::Acquire))
        };
        if retired() {
            return;
        }
        let reuse = {
            let mut buffers = self.lock();
            // A frame the UI hasn't taken was never on screen, so it's free.
            let reused = buffers.fresh.take().or_else(|| buffers.spare.pop());
            match reused {
                Some(buffer) if buffer.size() == (width, height) => Some(buffer),
                // The size changed: that buffer goes, and a new one comes.
                Some(_) => None,
                None if buffers.made >= BUFFERS => {
                    // Every buffer is on screen or about to be; drop this frame.
                    return;
                }
                None => {
                    buffers.made += 1;
                    None
                }
            }
        };
        let mut buffer = reuse.unwrap_or_else(|| make_frame(width, height));
        fill(buffer.pixels_mut());
        let wake = self
            .0
            .frame_wake
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone();
        let should_wake = {
            let mut buffers = self.lock();
            if retired() {
                buffers.made = buffers.made.saturating_sub(1);
                return;
            }
            // Released while this one was written: it counts again.
            buffers.made = buffers.made.max(1);
            if let Some(older) = buffers.fresh.replace(buffer) {
                buffers.give_back(older);
            }
            if wake.is_some() {
                !std::mem::replace(&mut buffers.wake_pending, true)
            } else {
                buffers.wake_pending = false;
                false
            }
        };
        if should_wake && let Some(wake) = wake {
            wake();
        }
    }

    /// Writes each picture it's given into this feed, at the size it shows.
    /// Off screen, pictures go nowhere.
    pub fn sink(&self) -> impl FnMut(&I420<'_>) + Send + 'static {
        self.sink_with(false, None)
    }

    pub(crate) fn camera_sink(
        &self,
        live: Arc<std::sync::atomic::AtomicBool>,
    ) -> impl FnMut(&I420<'_>) + Send + 'static {
        self.sink_with(false, Some(live))
    }

    /// As [`Self::sink`], mirrored, as people see themselves: a camera
    /// filming its own person shows them as a mirror would.
    pub fn mirrored_sink(&self) -> impl FnMut(&I420<'_>) + Send + 'static {
        self.sink_with(true, None)
    }

    fn sink_with(
        &self,
        mirror: bool,
        live: Option<Arc<std::sync::atomic::AtomicBool>>,
    ) -> impl FnMut(&I420<'_>) + Send + 'static {
        let feed = self.clone();
        let mut scratch = vec![];
        move |picture| {
            if let Some((width, height)) = feed.size_for(picture.width, picture.height) {
                feed.write_current(width, height, live.as_deref(), true, |rgba| {
                    picture.to_rgba(&mut scratch, rgba, width, height);
                    if mirror {
                        for row in rgba.chunks_exact_mut(width as usize * 4) {
                            row.as_chunks_mut::<4>().0.reverse();
                        }
                    }
                });
            }
        }
    }

    /// Calls `show` with the newest frame, if one came since the last call.
    /// The UI shows it until the next frame it takes.
    pub fn take<T>(&self, show: impl FnOnce(&dyn FrameBuffer) -> T) -> Option<T> {
        let mut buffers = self.lock();
        buffers.wake_pending = false;
        let fresh = buffers.fresh.take()?;
        let shown = show(fresh.as_ref());
        // The one before last can't be on screen any more.
        let retired = buffers.shown.replace(fresh);
        if let Some(gone) = std::mem::replace(&mut buffers.retired, retired) {
            buffers.give_back(gone);
        }
        Some(shown)
    }

    /// Shows the last consumed frame again when its UI image was evicted.
    pub fn show_latest<T>(&self, show: impl FnOnce(&dyn FrameBuffer) -> T) -> Option<T> {
        self.lock().shown.as_deref().map(show)
    }

    /// Lets go of every buffer, as when the picture leaves the screen. The
    /// UI keeps its own handle on what it shows.
    pub fn release(&self) {
        *self.lock() = Buffers::default();
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Buffers> {
        self.0
            .buffers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn first(buffer: &dyn FrameBuffer) -> u8 {
        (buffer as &dyn Any)
            .downcast_ref::<Plain>()
            .map_or(0, |plain| plain.pixels[0])
    }

    #[test]
    fn the_newest_frame_shows_and_buffers_come_round_again() {
        let feed = Feed::new();
        assert_eq!(feed.size_for(1280, 720), None, "not on screen");
        feed.show_at(Some((320, 240)));
        assert_eq!(feed.size_for(1280, 720), Some((320, 180)));
        assert!(feed.take(first).is_none());
        feed.write(2, 2, |pixels| pixels.fill(1));
        feed.write(2, 2, |pixels| pixels.fill(2));
        assert_eq!(feed.take(first), Some(2), "only the newest");
        assert!(feed.take(first).is_none(), "taken once");
        for value in 3..20 {
            feed.write(2, 2, |pixels| pixels.fill(value));
            assert_eq!(feed.take(first), Some(value));
        }
        assert!(feed.lock().made <= BUFFERS, "{} buffers", feed.lock().made);
        // Off screen, the buffers go.
        feed.show_at(None);
        assert_eq!(feed.lock().made, 0);
        assert!(feed.lock().shown.is_none());
    }

    #[test]
    fn a_camera_feed_wakes_once_until_the_presenter_takes_the_frame() {
        use std::sync::atomic::AtomicUsize;

        let count = Arc::new(AtomicUsize::new(0));
        let feed = Feed::new();
        let wakes = count.clone();
        feed.set_frame_wake(Some(Arc::new(move || {
            wakes.fetch_add(1, Ordering::Relaxed);
        })));
        feed.write(2, 2, |pixels| pixels.fill(1));
        feed.write(2, 2, |pixels| pixels.fill(2));
        assert_eq!(count.load(Ordering::Relaxed), 1);
        assert_eq!(feed.take(first), Some(2));
        assert!(feed.take(first).is_none());
        feed.write(2, 2, |pixels| pixels.fill(3));
        assert_eq!(count.load(Ordering::Relaxed), 2);
        feed.write(2, 2, |pixels| {
            assert!(
                feed.take(first).is_none(),
                "the pending buffer is being reused"
            );
            pixels.fill(4);
        });
        assert_eq!(count.load(Ordering::Relaxed), 3);
        feed.set_frame_wake(None);
        assert_eq!(feed.take(first), Some(4));
        feed.write(2, 2, |pixels| pixels.fill(5));
        assert_eq!(count.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn a_watched_feed_says_when_its_size_changes() {
        let shown = Arc::new(tokio::sync::Notify::new());
        let feed = Feed::watched(shown.clone());
        let told = || futures_util::FutureExt::now_or_never(shown.notified()).is_some();
        feed.show_at(None);
        assert!(!told(), "nothing changed");
        feed.show_at(Some((320, 180)));
        assert!(told());
        feed.show_at(Some((320, 180)));
        assert!(!told(), "the same size");
        feed.show_at(None);
        assert!(told(), "scrolled away");
        feed.show_large(true);
        assert!(told(), "in focus");
        feed.show_large(true);
        assert!(!told(), "still in focus");
    }

    #[test]
    fn a_new_size_replaces_the_buffers() {
        let feed = Feed::new();
        feed.write(2, 2, |pixels| pixels.fill(1));
        feed.write(4, 2, |pixels| {
            assert_eq!(pixels.len(), 32);
            pixels.fill(5);
        });
        assert_eq!(feed.take(|buffer| buffer.size()), Some((4, 2)));
    }

    #[test]
    fn converts_and_scales_to_rgba() {
        // A 4 by 2 mid-grey picture, shown at 2 by 2.
        let (y, u, v) = ([126u8; 8], [128u8; 2], [128u8; 2]);
        let picture = I420 {
            width: 4,
            height: 2,
            y: &y,
            u: &u,
            v: &v,
            strides: [4, 2, 2],
            color: ColorInfo::default(),
        };
        let (mut scratch, mut rgba) = (vec![], vec![0; 16]);
        picture.to_rgba(&mut scratch, &mut rgba, 2, 2);
        assert!(
            rgba.chunks(4)
                .all(|pixel| pixel[0].abs_diff(128) < 4 && pixel[3] == 255),
            "{rgba:?}"
        );
        assert_eq!(fit(1920, 1080, (640, 640)), (640, 360));
    }

    #[test]
    fn i420_to_rgba_honors_bt709_and_full_range_color_matrices() {
        let mut scratch = Vec::new();
        let mut convert = |y_val: u8, u_val: u8, v_val: u8, color: ColorInfo| -> [u8; 4] {
            let y = [y_val; 16];
            let u = [u_val; 4];
            let v = [v_val; 4];
            let pic = I420 {
                width: 4,
                height: 4,
                y: &y,
                u: &u,
                v: &v,
                strides: [4, 2, 2],
                color,
            };
            let mut rgba = vec![0u8; 4 * 4 * 4];
            pic.to_rgba(&mut scratch, &mut rgba, 4, 4);
            [rgba[0], rgba[1], rgba[2], rgba[3]]
        };

        // BT.709 limited pure red (255, 0, 0) -> Y=63, U=102, V=240.
        let red_709 = convert(63, 102, 240, ColorInfo::BT709_LIMITED);
        let red_601 = convert(63, 102, 240, ColorInfo::BT601_LIMITED);
        assert!(
            red_709[0] >= 248 && red_709[1] <= 8 && red_709[2] <= 8 && red_709[3] == 255,
            "expected accurate BT.709 red, got {red_709:?}"
        );
        assert!(
            red_709[0] > red_601[0] + 12,
            "BT.709 limited red ({red_709:?}) must stay distinct from BT.601 limited ({red_601:?})"
        );

        // BT.709 limited pure blue (0, 0, 255) -> Y=32, U=240, V=118.
        // Note: libyuv x86 SIMD clamps signed 8-bit UB coeff to 127/64 (~243).
        let blue_709 = convert(32, 240, 118, ColorInfo::BT709_LIMITED);
        assert!(
            blue_709[0] <= 8 && blue_709[1] <= 8 && blue_709[2] >= 240 && blue_709[3] == 255,
            "expected accurate BT.709 blue (R/B not swapped), got {blue_709:?}"
        );

        // BT.709 limited pure green (0, 255, 0) -> Y=173, U=42, V=26.
        // Decoding BT.709 green with BT.601 leaks red/blue and shifts tint.
        // Note: libyuv x86 SIMD clamps signed 8-bit UB coeff to 127/64 (B~11).
        let green_709 = convert(173, 42, 26, ColorInfo::BT709_LIMITED);
        let green_601 = convert(173, 42, 26, ColorInfo::BT601_LIMITED);
        assert!(
            green_709[0] <= 6 && green_709[1] >= 248 && green_709[2] <= 12 && green_709[3] == 255,
            "expected accurate BT.709 green, got {green_709:?}"
        );
        assert!(
            green_601[0] > green_709[0] + 10,
            "BT.601 must noticeably leak red on BT.709 green ({green_601:?} vs {green_709:?})"
        );

        // Full-range dark grey (Y=16) must stay visible in full range, not crush to black.
        let dark_full = convert(16, 128, 128, ColorInfo::BT709_FULL);
        let dark_limited = convert(16, 128, 128, ColorInfo::BT709_LIMITED);
        assert!(
            dark_full[0].abs_diff(16) <= 2 && dark_limited[0] <= 2,
            "full range ({dark_full:?}) should preserve Y=16 while limited ({dark_limited:?}) maps it to black"
        );
    }

    #[test]
    fn i420_to_rgba_uses_bilinear_chroma_upsampling_and_odd_sizes() {
        let mut scratch = Vec::new();
        // Two chroma columns: left U=128/V=128 (neutral), right U=128/V=220 (reddish).
        let y = vec![128u8; 4 * 4];
        let u = [128u8; 4];
        let v = [128u8, 220, 128, 220];
        let pic = I420 {
            width: 4,
            height: 4,
            y: &y,
            u: &u,
            v: &v,
            strides: [4, 2, 2],
            color: ColorInfo::BT709_LIMITED,
        };
        let mut rgba = vec![0u8; 4 * 4 * 4];
        pic.to_rgba(&mut scratch, &mut rgba, 4, 4);
        // Row 0 pixels: col 0..3 red channels should show an intermediate step at the chroma boundary
        // rather than a flat [c0 == c1, c2 == c3] nearest-neighbor block.
        let r0 = rgba[0];
        let r1 = rgba[4];
        let r2 = rgba[8];
        let r3 = rgba[12];
        assert!(
            r1 > r0 && r2 > r1 && r3 >= r2,
            "expected bilinear horizontal chroma interpolation across 2x2 block boundary, got R=[{r0}, {r1}, {r2}, {r3}]"
        );

        // Odd sizes (9x7 and 1x1) must convert safely without out-of-bounds reads.
        for (w, h) in [(9u32, 7u32), (1, 1)] {
            let y_odd = vec![126u8; (w * h) as usize];
            let c_len = (w.div_ceil(2) * h.div_ceil(2)) as usize;
            let uv_odd = vec![128u8; c_len];
            let odd = I420 {
                width: w,
                height: h,
                y: &y_odd,
                u: &uv_odd,
                v: &uv_odd,
                strides: [w, w.div_ceil(2), w.div_ceil(2)],
                color: ColorInfo::BT709_FULL,
            };
            let mut out = vec![0u8; (w * h * 4) as usize];
            odd.to_rgba(&mut scratch, &mut out, w, h);
            assert!(out.chunks(4).all(|px| px[3] == 255));
        }
    }

    #[test]
    fn scales_i420_into_reused_planes() {
        let (y, u, v) = ([180u8; 16], [128u8; 4], [128u8; 4]);
        let picture = I420 {
            width: 4,
            height: 4,
            y: &y,
            u: &u,
            v: &v,
            strides: [4, 2, 2],
            color: ColorInfo::default(),
        };
        let (mut dst_y, mut dst_u, mut dst_v) = ([0u8; 4], [0u8; 1], [0u8; 1]);
        picture.scale_into(&mut dst_y, &mut dst_u, &mut dst_v, [2, 1, 1], 2, 2);
        assert!(dst_y.iter().all(|&sample| sample.abs_diff(180) <= 1));
        assert_eq!(dst_u, [128]);
        assert_eq!(dst_v, [128]);
    }

    #[test]
    fn pack_and_scale_1to1_preserve_exact_bytes_across_padded_strides() {
        let (w, h) = (6u32, 4u32);
        let (y_stride, uv_stride) = (10u32, 6u32);
        let mut y = vec![0xeeu8; (y_stride * h) as usize];
        let mut u = vec![0xddu8; (uv_stride * (h / 2)) as usize];
        let mut v = vec![0xccu8; (uv_stride * (h / 2)) as usize];
        for row in 0..h as usize {
            for col in 0..w as usize {
                y[row * y_stride as usize + col] = (row * 16 + col + 1) as u8;
            }
        }
        for row in 0..(h / 2) as usize {
            for col in 0..(w / 2) as usize {
                u[row * uv_stride as usize + col] = (100 + row * 10 + col) as u8;
                v[row * uv_stride as usize + col] = (200 + row * 10 + col) as u8;
            }
        }
        let picture = I420 {
            width: w,
            height: h,
            y: &y,
            u: &u,
            v: &v,
            strides: [y_stride, uv_stride, uv_stride],
            color: ColorInfo::default(),
        };
        let mut packed = vec![0u8; I420::packed_len(w, h)];
        picture.pack(&mut packed, w, h);
        let unpacked = I420::from_packed(w, h, &packed);
        for row in 0..h as usize {
            assert_eq!(
                &unpacked.y[row * w as usize..(row + 1) * w as usize],
                &y[row * y_stride as usize..row * y_stride as usize + w as usize]
            );
        }
        for row in 0..(h / 2) as usize {
            let cw = (w / 2) as usize;
            assert_eq!(
                &unpacked.u[row * cw..(row + 1) * cw],
                &u[row * uv_stride as usize..row * uv_stride as usize + cw]
            );
            assert_eq!(
                &unpacked.v[row * cw..(row + 1) * cw],
                &v[row * uv_stride as usize..row * uv_stride as usize + cw]
            );
        }

        let mut dst_y = vec![0u8; (y_stride * h) as usize];
        let mut dst_u = vec![0u8; (uv_stride * (h / 2)) as usize];
        let mut dst_v = vec![0u8; (uv_stride * (h / 2)) as usize];
        picture.scale_into(
            &mut dst_y,
            &mut dst_u,
            &mut dst_v,
            [y_stride, uv_stride, uv_stride],
            w,
            h,
        );
        for row in 0..h as usize {
            assert_eq!(
                &dst_y[row * y_stride as usize..row * y_stride as usize + w as usize],
                &y[row * y_stride as usize..row * y_stride as usize + w as usize]
            );
        }
    }

    #[test]
    fn frame_written_before_wake_attached_still_wakes_ui() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let feed = Feed::new();
        // Frame arrives before the UI has registered its wake callback.
        feed.write(2, 2, |rgba| rgba.fill(255));

        let wakes = Arc::new(AtomicUsize::new(0));
        let counter = wakes.clone();
        feed.set_frame_wake(Some(Arc::new(move || {
            counter.fetch_add(1, Ordering::Relaxed);
        })));
        assert_eq!(
            wakes.load(Ordering::Relaxed),
            1,
            "attaching wake with a buffered fresh frame must wake immediately"
        );

        // Consuming the frame clears wake_pending so the next frame wakes again.
        assert!(feed.take(|buf| buf.size()).is_some());
        feed.write(2, 2, |rgba| rgba.fill(128));
        assert_eq!(wakes.load(Ordering::Relaxed), 2);

        // Clearing wake while surface is hidden allows the next frame to wake.
        feed.clear_wake();
        feed.write(2, 2, |rgba| rgba.fill(64));
        assert_eq!(wakes.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn raw_plane_validation_rejects_null_negative_short_and_overflow_planes() {
        let y = [16u8; 64];
        let uv = [128u8; 16];
        let valid = RawPicture {
            width: 8,
            height: 8,
            y: y.as_ptr(),
            u: uv.as_ptr(),
            v: uv.as_ptr(),
            y_stride: 8,
            u_stride: 4,
            v_stride: 4,
            color: 0,
        };
        assert_eq!(
            I420::validate_raw_planes(&valid).unwrap(),
            (8, 8, 64, 16, 16)
        );
        // Odd dimensions compute ceil(w/2) x ceil(h/2) chroma.
        let valid_odd = RawPicture {
            width: 7,
            height: 7,
            y_stride: 8,
            u_stride: 4,
            v_stride: 4,
            ..valid
        };
        assert_eq!(
            I420::validate_raw_planes(&valid_odd).unwrap(),
            (7, 7, 55, 16, 16)
        );
        assert!(validate_plane_slices([&y[..54], &uv, &uv], [8, 4, 4], 7, 7).is_err());
        assert!(validate_plane_slices([&y[..55], &uv, &uv], [8, 4, 4], 7, 7).is_ok());
        // Reject null pointers.
        assert!(
            I420::validate_raw_planes(&RawPicture {
                y: std::ptr::null(),
                ..valid
            })
            .is_err()
        );
        assert!(
            I420::validate_raw_planes(&RawPicture {
                u: std::ptr::null(),
                ..valid
            })
            .is_err()
        );
        assert!(
            I420::validate_raw_planes(&RawPicture {
                v: std::ptr::null(),
                ..valid
            })
            .is_err()
        );
        // Reject zero/negative/oversized dimensions.
        assert!(I420::validate_raw_planes(&RawPicture { width: 0, ..valid }).is_err());
        assert!(
            I420::validate_raw_planes(&RawPicture {
                height: -4,
                ..valid
            })
            .is_err()
        );
        assert!(
            I420::validate_raw_planes(&RawPicture {
                width: 20_000,
                ..valid
            })
            .is_err()
        );
        // Reject negative or too-narrow strides (including odd chroma ceil).
        assert!(
            I420::validate_raw_planes(&RawPicture {
                y_stride: -8,
                ..valid
            })
            .is_err()
        );
        assert!(
            I420::validate_raw_planes(&RawPicture {
                y_stride: 7,
                ..valid
            })
            .is_err()
        );
        assert!(
            I420::validate_raw_planes(&RawPicture {
                u_stride: 3,
                ..valid_odd
            })
            .is_err()
        );
        assert!(
            I420::validate_raw_planes(&RawPicture {
                v_stride: 3,
                ..valid
            })
            .is_err()
        );
        // SAFETY: invalid descriptors return `None` before forming slices.
        assert!(
            unsafe {
                I420::from_raw(&RawPicture {
                    y: std::ptr::null(),
                    ..valid
                })
            }
            .is_none()
        );
        assert!(
            unsafe {
                I420::from_raw(&RawPicture {
                    y_stride: 4,
                    ..valid
                })
            }
            .is_none()
        );
    }
}
