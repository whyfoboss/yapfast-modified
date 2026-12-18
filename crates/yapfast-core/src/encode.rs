//! Encoding for Go Live and the camera, through native/vp8.c with the libvpx
//! inside libwebrtc, native/h264.c with x264 (vendor/x264-src), and
//! native/hwenc.c with FFmpeg's hardware encoders (vendor/ffmpeg-src) where
//! the GPU has one. Frames arrive as RGBA or I420 and leave as VP8 frames,
//! H264 or H265 access units in Annex B form, or AV1 temporal units of OBUs
//! that give their sizes.

use std::ffi::{c_int, c_long, c_longlong, c_uchar, c_uint, c_ulong};

use anyhow::{Result, bail};
use livekit::webrtc::{
    native::yuv_helper,
    video_frame::{I420Buffer, VideoBuffer},
};
use yapfast_discord::rtp::Codec;
// FFmpeg's and x264's libraries, which native/hwenc.c and native/h264.c
// call: linked only while named.
#[cfg(hwenc)]
use ffmpeg_src as _;
use x264_src as _;

#[repr(C)]
struct Raw {
    _private: [u8; 0],
}

type Encode = unsafe extern "C" fn(
    *mut Raw,
    *const c_uchar,
    c_int,
    *const c_uchar,
    c_int,
    *const c_uchar,
    c_int,
    c_longlong,
    c_ulong,
    c_int,
    *mut c_uchar,
    usize,
    *mut c_int,
) -> c_long;
type SetBitrate = unsafe extern "C" fn(*mut Raw, c_uint) -> c_int;
type Free = unsafe extern "C" fn(*mut Raw);

unsafe extern "C" {
    fn yapfast_vp8_new(
        width: c_uint,
        height: c_uint,
        fps: c_uint,
        kbps: c_uint,
        threads: c_uint,
    ) -> *mut Raw;
    #[allow(clippy::too_many_arguments)]
    fn yapfast_vp8_encode(
        encoder: *mut Raw,
        y: *const c_uchar,
        y_stride: c_int,
        u: *const c_uchar,
        u_stride: c_int,
        v: *const c_uchar,
        v_stride: c_int,
        pts: c_longlong,
        duration: c_ulong,
        keyframe: c_int,
        out: *mut c_uchar,
        capacity: usize,
        is_key: *mut c_int,
    ) -> c_long;
    fn yapfast_vp8_set_bitrate(encoder: *mut Raw, kbps: c_uint) -> c_int;
    fn yapfast_vp8_free(encoder: *mut Raw);
    fn yapfast_h264_new(
        width: c_uint,
        height: c_uint,
        fps: c_uint,
        kbps: c_uint,
        threads: c_uint,
        effort: c_uint,
    ) -> *mut Raw;
    #[allow(clippy::too_many_arguments)]
    fn yapfast_h264_encode(
        encoder: *mut Raw,
        y: *const c_uchar,
        y_stride: c_int,
        u: *const c_uchar,
        u_stride: c_int,
        v: *const c_uchar,
        v_stride: c_int,
        pts: c_longlong,
        duration: c_ulong,
        keyframe: c_int,
        out: *mut c_uchar,
        capacity: usize,
        is_key: *mut c_int,
    ) -> c_long;
    fn yapfast_h264_set_bitrate(encoder: *mut Raw, kbps: c_uint) -> c_int;
    fn yapfast_h264_free(encoder: *mut Raw);
}

#[cfg(hwenc)]
unsafe extern "C" {
    fn yapfast_hwenc_new(
        codec: c_uint,
        width: c_uint,
        height: c_uint,
        fps: c_uint,
        kbps: c_uint,
        report: *mut std::ffi::c_char,
        report_size: usize,
    ) -> *mut Raw;
    #[allow(clippy::too_many_arguments)]
    fn yapfast_hwenc_encode(
        encoder: *mut Raw,
        y: *const c_uchar,
        y_stride: c_int,
        u: *const c_uchar,
        u_stride: c_int,
        v: *const c_uchar,
        v_stride: c_int,
        pts: c_longlong,
        duration: c_ulong,
        keyframe: c_int,
        out: *mut c_uchar,
        capacity: usize,
        is_key: *mut c_int,
    ) -> c_long;
    fn yapfast_hwenc_set_bitrate(encoder: *mut Raw, kbps: c_uint) -> c_int;
    fn yapfast_hwenc_free(encoder: *mut Raw);
}

#[cfg(all(windows, hwenc))]
unsafe extern "C" {
    fn yapfast_hwenc_new_d3d11(
        codec: c_uint,
        width: c_uint,
        height: c_uint,
        fps: c_uint,
        kbps: c_uint,
        device: *mut std::ffi::c_void,
        context: *mut std::ffi::c_void,
        vendor: c_uint,
        report: *mut std::ffi::c_char,
        report_size: usize,
    ) -> *mut Raw;
    fn yapfast_hwenc_d3d11_surface(
        encoder: *mut Raw,
        texture: *mut *mut std::ffi::c_void,
        slice: *mut c_uint,
    ) -> c_int;
    fn yapfast_hwenc_encode_d3d11(
        encoder: *mut Raw,
        keyframe: c_int,
        out: *mut c_uchar,
        capacity: usize,
        is_key: *mut c_int,
    ) -> c_long;
}

/// RTP's video clock.
pub const CLOCK: u64 = 90_000;

/// How much work the H264 encoder puts into each frame.
/// VP8 takes no effort.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Effort {
    #[default]
    Light,
    High,
    /// x264's ultrafast preset for live camera frames.
    Fastest,
}

pub struct Encoder {
    raw: *mut Raw,
    #[cfg(all(windows, hwenc))]
    d3d11: bool,
    codec: Codec,
    effort: Effort,
    /// Which encoder runs: "libvpx", "x264", or FFmpeg's name for a
    /// hardware one, such as "h264_nvenc".
    engine: String,
    encode: Encode,
    set_bitrate: SetBitrate,
    free: Free,
    /// The bitrate aimed for, in kbit/s.
    kbps: u32,
    width: u32,
    height: u32,
    fps: u32,
    /// The frame as I420, for [`Self::encode`]: a full-size luma plane, then
    /// two quarter-size chroma planes. Empty until it's first needed: the
    /// screen and the camera arrive as I420.
    planes: Vec<u8>,
    out: Vec<u8>,
}

// SAFETY: no library keeps thread-local state past a call; one thread uses
// the encoder at a time.
unsafe impl Send for Encoder {}

/// One encoded frame.
pub struct Frame<'a> {
    pub data: &'a [u8],
    pub keyframe: bool,
}

/// An opened encoder's handle and functions, and its name.
type Opened = (*mut Raw, Encode, SetBitrate, Free, String);

impl Encoder {
    /// An encoder for `width` by `height` frames, which must be even. With
    /// `hardware`, H264 goes to the GPU's encoder where there is one, and to
    /// x264 otherwise. H265 and AV1 have only the GPU's.
    pub fn new(
        codec: Codec,
        width: u32,
        height: u32,
        fps: u32,
        kbps: u32,
        effort: Effort,
        hardware: bool,
    ) -> Result<Self> {
        Self::from_backend(codec, width, height, fps, kbps, effort, || {
            match hardware.then(|| open_hardware(codec, width, height, fps, kbps)) {
                Some(Some(opened)) => Ok(opened),
                _ => open_software(codec, width, height, fps, kbps, effort),
            }
        })
    }

    fn from_backend(
        codec: Codec,
        width: u32,
        height: u32,
        fps: u32,
        kbps: u32,
        effort: Effort,
        open: impl FnOnce() -> Result<Opened>,
    ) -> Result<Self> {
        if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            bail!("{codec:?} frames need an even size, not {width}x{height}");
        }
        if fps == 0 {
            bail!("{codec:?} encoder requires fps > 0");
        }
        if width > c_int::MAX as u32 || height > c_int::MAX as u32 {
            bail!("{codec:?} frame size {width}x{height} exceeds FFI bounds");
        }
        let pixels = usize::try_from(width)
            .ok()
            .and_then(|w| usize::try_from(height).ok().and_then(|h| w.checked_mul(h)))
            .ok_or_else(|| anyhow::anyhow!("{codec:?} frame size {width}x{height} overflowed"))?;
        let out_len = pixels
            .checked_mul(2)
            .and_then(|n| n.checked_add(4096))
            .ok_or_else(|| anyhow::anyhow!("{codec:?} output buffer size overflowed"))?;
        let (raw, encode, set_bitrate, free, engine) = open()?;
        Ok(Self {
            raw,
            #[cfg(all(windows, hwenc))]
            d3d11: false,
            codec,
            effort,
            engine,
            encode,
            set_bitrate,
            free,
            kbps,
            width,
            height,
            fps,
            planes: Vec::new(),
            // Even a keyframe of noise fits.
            out: vec![0; out_len],
        })
    }

    #[cfg(all(windows, hwenc))]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new_d3d11(
        codec: Codec,
        size: (u32, u32),
        fps: u32,
        kbps: u32,
        effort: Effort,
        device: &windows::Win32::Graphics::Direct3D11::ID3D11Device,
        context: &windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext,
        vendor: u32,
    ) -> Result<Self> {
        use windows::core::Interface;
        let mut encoder = Self::from_backend(codec, size.0, size.1, fps, kbps, effort, || {
            let number = match codec {
                Codec::H264 => 0,
                Codec::H265 => 1,
                Codec::Av1 => 2,
                Codec::Vp8 => bail!("VP8 has no D3D11 encoder"),
            };
            let mut report = [0u8; 512];
            // SAFETY: both COM interfaces are live and the shim takes its own references.
            let raw = unsafe {
                yapfast_hwenc_new_d3d11(
                    number,
                    size.0,
                    size.1,
                    fps,
                    kbps,
                    device.as_raw(),
                    context.as_raw(),
                    vendor,
                    report.as_mut_ptr().cast(),
                    report.len(),
                )
            };
            let engine = std::ffi::CStr::from_bytes_until_nul(&report)
                .map(|text| text.to_string_lossy().into_owned())
                .unwrap_or_default();
            if raw.is_null() {
                bail!("could not open the {codec:?} D3D11 encoder: {engine}");
            }
            Ok((
                raw,
                yapfast_hwenc_encode,
                yapfast_hwenc_set_bitrate,
                yapfast_hwenc_free,
                engine,
            ))
        })?;
        encoder.d3d11 = true;
        Ok(encoder)
    }

    #[cfg(all(windows, hwenc))]
    pub(crate) fn encode_d3d11(
        &mut self,
        keyframe: bool,
        render: impl FnOnce(&windows::Win32::Graphics::Direct3D11::ID3D11Texture2D, u32) -> Result<()>,
    ) -> Result<Option<Frame<'_>>> {
        use windows::{Win32::Graphics::Direct3D11::ID3D11Texture2D, core::Interface};
        anyhow::ensure!(self.d3d11, "the encoder does not accept D3D11 surfaces");
        let mut raw = std::ptr::null_mut();
        let mut slice = 0;
        // SAFETY: the live D3D11 encoder owns its rented AVFrame until submission.
        let status = unsafe { yapfast_hwenc_d3d11_surface(self.raw, &mut raw, &mut slice) };
        anyhow::ensure!(status >= 0, "could not rent an encoder surface ({status})");
        // SAFETY: the rented AVFrame keeps the texture live for the render call.
        let texture = unsafe { ID3D11Texture2D::from_raw_borrowed(&raw) }
            .ok_or_else(|| anyhow::anyhow!("the encoder returned a null D3D11 texture"))?;
        render(texture, slice)?;
        let mut is_key = 0;
        // SAFETY: the frame has been rendered and out is writable through its given capacity.
        let size = unsafe {
            yapfast_hwenc_encode_d3d11(
                self.raw,
                keyframe.into(),
                self.out.as_mut_ptr(),
                self.out.len(),
                &mut is_key,
            )
        };
        if size < 0 {
            bail!(
                "the {:?} encoder refused a D3D11 frame ({size})",
                self.codec
            );
        }
        self.frame((size > 0).then_some((size as usize, is_key != 0)))
    }

    /// Which encoder runs: "libvpx", "x264", or FFmpeg's name for a
    /// hardware one, such as "h264_nvenc".
    pub fn engine(&self) -> &str {
        &self.engine
    }

    fn hardware(&self) -> bool {
        !matches!(self.engine.as_str(), "libvpx" | "x264")
    }

    /// Puts `opened` in place of the encoder running now.
    fn replace(&mut self, opened: Opened) {
        // SAFETY: raw came from its codec's constructor and is freed once.
        unsafe { (self.free)(self.raw) };
        (
            self.raw,
            self.encode,
            self.set_bitrate,
            self.free,
            self.engine,
        ) = opened;
    }

    pub fn codec(&self) -> Codec {
        self.codec
    }

    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// The bitrate aimed for, in kbit/s.
    pub fn bitrate(&self) -> u32 {
        self.kbps
    }

    /// Aims for `kbps` from the next frame on, without a keyframe.
    pub fn set_bitrate(&mut self, kbps: u32) -> Result<()> {
        // SAFETY: raw came from this codec's constructor and is still live.
        if unsafe { (self.set_bitrate)(self.raw, kbps) } != 0 {
            bail!("the {:?} encoder refused {kbps} kbit/s", self.codec);
        }
        self.kbps = kbps;
        Ok(())
    }

    /// Encodes RGBA pixels of the encoder's size, shown at `pts` in
    /// [`CLOCK`] units. None when the encoder skipped the frame.
    pub fn encode(&mut self, rgba: &[u8], pts: u64, keyframe: bool) -> Result<Option<Frame<'_>>> {
        let (width, height) = (self.width, self.height);
        let pixels = (width * height) as usize;
        if rgba.len() < pixels * 4 {
            bail!("a frame smaller than the encoder's");
        }
        let mut planes = std::mem::take(&mut self.planes);
        planes.resize(pixels + pixels / 2, 0);
        let (y, chroma) = planes.split_at_mut(pixels);
        let (u, v) = chroma.split_at_mut(pixels / 4);
        // libyuv names formats by their order in a little-endian word: its
        // ABGR is R, G, B, A in memory.
        yuv_helper::abgr_to_i420(
            rgba,
            width * 4,
            y,
            width,
            u,
            width / 2,
            v,
            width / 2,
            width as i32,
            height as i32,
        );
        let encoded =
            self.encode_planes([(y, width), (u, width / 2), (v, width / 2)], pts, keyframe);
        self.planes = planes;
        self.frame(encoded?)
    }

    /// Encodes an I420 picture of the encoder's size, like [`Self::encode`].
    pub fn encode_i420(
        &mut self,
        picture: &I420Buffer,
        pts: u64,
        keyframe: bool,
    ) -> Result<Option<Frame<'_>>> {
        if (picture.width(), picture.height()) != (self.width, self.height) {
            bail!("a picture of another size than the encoder's");
        }
        let (y, u, v) = picture.data();
        let (y_stride, u_stride, v_stride) = picture.strides();
        let encoded =
            self.encode_planes([(y, y_stride), (u, u_stride), (v, v_stride)], pts, keyframe);
        self.frame(encoded?)
    }

    /// Encodes a camera's picture, at least the encoder's size: its top left
    /// corner, when it's larger, as a picture an odd size loses a row or a
    /// column.
    pub fn encode_picture(
        &mut self,
        picture: &crate::picture::I420<'_>,
        pts: u64,
        keyframe: bool,
    ) -> Result<Option<Frame<'_>>> {
        if picture.width < self.width || picture.height < self.height {
            bail!("a picture smaller than the encoder's");
        }
        if let Err(reason) = picture.validate_planes() {
            bail!("{reason}");
        }
        let [y_stride, u_stride, v_stride] = picture.strides;
        let encoded = self.encode_planes(
            [
                (picture.y, y_stride),
                (picture.u, u_stride),
                (picture.v, v_stride),
            ],
            pts,
            keyframe,
        );
        self.frame(encoded?)
    }

    fn verify_planes_for_ffi(&self, planes: [(&[u8], u32); 3]) -> Result<()> {
        let w = self.width as usize;
        let h = self.height as usize;
        let expected = [(w, h), (w / 2, h / 2), (w / 2, h / 2)];
        for ((slice, stride), (min_w, rows)) in planes.into_iter().zip(expected) {
            if stride > c_int::MAX as u32 {
                bail!("encoder plane stride exceeds c_int::MAX");
            }
            let stride = stride as usize;
            if stride < min_w {
                bail!("encoder plane stride is smaller than frame width");
            }
            let needed = stride
                .checked_mul(rows)
                .ok_or_else(|| anyhow::anyhow!("encoder plane size overflowed"))?;
            if slice.len() < needed {
                bail!("encoder plane buffer is shorter than frame dimensions");
            }
        }
        Ok(())
    }

    /// Encodes three planes, each with its stride, into `out`: the encoded
    /// size and whether it's a keyframe, or None when the frame was skipped.
    /// When a hardware H264 encoder fails, x264 takes over from this frame,
    /// with a keyframe; H265 and AV1 have nothing to take over.
    fn encode_planes(
        &mut self,
        planes: [(&[u8], u32); 3],
        pts: u64,
        keyframe: bool,
    ) -> Result<Option<(usize, bool)>> {
        match self.encode_once(planes, pts, keyframe) {
            Err(error) if self.hardware() && self.codec == Codec::H264 => {
                tracing::warn!(engine = self.engine, %error, "the GPU's encoder failed; encoding with x264");
                let (codec, width, height, fps) = (self.codec, self.width, self.height, self.fps);
                let opened = open_software(codec, width, height, fps, self.kbps, self.effort)?;
                self.replace(opened);
                self.encode_once(planes, pts, true)
            }
            encoded => encoded,
        }
    }

    fn encode_once(
        &mut self,
        [(y, y_stride), (u, u_stride), (v, v_stride)]: [(&[u8], u32); 3],
        pts: u64,
        keyframe: bool,
    ) -> Result<Option<(usize, bool)>> {
        self.verify_planes_for_ffi([(y, y_stride), (u, u_stride), (v, v_stride)])?;
        let mut is_key: c_int = 0;
        #[cfg(all(windows, hwenc))]
        anyhow::ensure!(!self.d3d11, "the encoder requires a D3D11 surface");
        // SAFETY: the planes hold a picture of this encoder's size at these
        // strides, and the output buffer is sized for its frames; all stay
        // put during the call.
        let written = unsafe {
            (self.encode)(
                self.raw,
                y.as_ptr(),
                y_stride as c_int,
                u.as_ptr(),
                u_stride as c_int,
                v.as_ptr(),
                v_stride as c_int,
                pts as c_longlong,
                (CLOCK / u64::from(self.fps)) as c_ulong,
                c_int::from(keyframe),
                self.out.as_mut_ptr(),
                self.out.len(),
                &mut is_key,
            )
        };
        match written {
            ..0 => bail!("{:?} encoding failed ({written})", self.codec),
            0 => Ok(None),
            _ => Ok(Some((written as usize, is_key != 0))),
        }
    }

    fn frame(&self, encoded: Option<(usize, bool)>) -> Result<Option<Frame<'_>>> {
        Ok(encoded.map(|(size, keyframe)| Frame {
            data: &self.out[..size],
            keyframe,
        }))
    }
}

/// libvpx for VP8, x264 for H264.
fn open_software(
    codec: Codec,
    width: u32,
    height: u32,
    fps: u32,
    kbps: u32,
    effort: Effort,
) -> Result<Opened> {
    let threads = std::thread::available_parallelism().map_or(1, |cores| cores.get().min(4)) as u32;
    // SAFETY: plain values; null means the library refused the configuration.
    let opened: Opened = match codec {
        Codec::Vp8 => (
            unsafe { yapfast_vp8_new(width, height, fps, kbps, threads) },
            yapfast_vp8_encode,
            yapfast_vp8_set_bitrate,
            yapfast_vp8_free,
            "libvpx".into(),
        ),
        Codec::H264 => (
            unsafe { yapfast_h264_new(width, height, fps, kbps, threads, effort as c_uint) },
            yapfast_h264_encode,
            yapfast_h264_set_bitrate,
            yapfast_h264_free,
            "x264".into(),
        ),
        Codec::H265 | Codec::Av1 => bail!(
            "{} encodes only on a GPU, and this one has no encoder for it",
            codec.name()
        ),
    };
    if opened.0.is_null() {
        bail!("could not start the {codec:?} encoder");
    }
    Ok(opened)
}

/// The GPU's encoder for `codec`, if it has one that opens.
#[cfg(hwenc)]
fn open_hardware(codec: Codec, width: u32, height: u32, fps: u32, kbps: u32) -> Option<Opened> {
    let number = match codec {
        Codec::H264 => 0,
        Codec::H265 => 1,
        Codec::Av1 => 2,
        Codec::Vp8 => return None,
    };
    let mut report = [0u8; 512];
    // SAFETY: plain values and a buffer of the size given, which the shim
    // ends with a zero.
    let raw = unsafe {
        yapfast_hwenc_new(
            number,
            width,
            height,
            fps,
            kbps,
            report.as_mut_ptr().cast(),
            report.len(),
        )
    };
    let report = std::ffi::CStr::from_bytes_until_nul(&report).map_or_else(
        |_| String::new(),
        |text| text.to_string_lossy().into_owned(),
    );
    if raw.is_null() {
        tracing::info!(?codec, tried = report, "no GPU encoder opened");
        return None;
    }
    tracing::debug!(engine = report, ?codec, "encoding on the GPU");
    Some((
        raw,
        yapfast_hwenc_encode,
        yapfast_hwenc_set_bitrate,
        yapfast_hwenc_free,
        report,
    ))
}

#[cfg(not(hwenc))]
fn open_hardware(_: Codec, _: u32, _: u32, _: u32, _: u32) -> Option<Opened> {
    None
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: raw came from this codec's constructor and is freed once.
        unsafe { (self.free)(self.raw) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::Decoder;

    /// Four frames of moving colour, the third a forced keyframe, and the
    /// engine that encoded them.
    fn encode_four(
        codec: Codec,
        effort: Effort,
        (width, height): (u32, u32),
        hardware: bool,
    ) -> (Vec<(bool, Vec<u8>)>, String) {
        let mut encoder = Encoder::new(codec, width, height, 30, 500, effort, hardware).unwrap();
        let mut rgba = vec![0u8; (width * height * 4) as usize];
        let mut frames = vec![];
        for frame in 0..4u64 {
            for (index, pixel) in rgba.chunks_exact_mut(4).enumerate() {
                pixel.copy_from_slice(&[(index as u64 + frame * 8) as u8, 90, 200, 255]);
            }
            if frame == 1 {
                encoder.set_bitrate(250).unwrap();
                assert_eq!(encoder.bitrate(), 250);
            }
            let encoded = encoder
                .encode(&rgba, frame * 3000, frame == 2)
                .unwrap()
                .unwrap();
            frames.push((encoded.keyframe, encoded.data.to_vec()));
        }
        assert!(Encoder::new(codec, 63, 36, 30, 500, effort, hardware).is_err());
        (frames, encoder.engine().to_owned())
    }

    #[test]
    fn encodes_vp8_keyframes_and_deltas() {
        let (frames, _) = encode_four(Codec::Vp8, Effort::Light, (64, 36), false);
        for (keyframe, data) in &frames {
            // A keyframe's tag has bit 0 clear, and its size follows the start code.
            assert_eq!(*keyframe, data[0] & 1 == 0);
            if *keyframe {
                assert_eq!(&data[3..6], &[0x9d, 0x01, 0x2a]);
                let size = |at: usize| u16::from_le_bytes([data[at], data[at + 1]]) & 0x3fff;
                assert_eq!((size(6), size(8)), (64, 36));
            }
        }
        let keys: Vec<bool> = frames.iter().map(|(key, _)| *key).collect();
        assert_eq!(keys[..3], [true, false, true]);
    }

    /// Main profile H264 at `size` that decodes: parameter sets and an IDR
    /// first, a forced IDR third. Returns the engine.
    fn check_h264(effort: Effort, size: (u32, u32), hardware: bool) -> String {
        let (frames, engine) = encode_four(Codec::H264, effort, size, hardware);
        {
            let keys: Vec<bool> = frames.iter().map(|(key, _)| *key).collect();
            assert_eq!(keys[..3], [true, false, true]);
            let units = |data| yapfast_discord::rtp::nal_units(data);
            let types =
                |data| -> Vec<u8> { units(data).iter().map(|unit| unit[0] & 0x1f).collect() };
            let first = types(&frames[0].1);
            assert!(
                first.starts_with(&[7, 8]) && first.contains(&5),
                "parameter sets, then an IDR slice: {first:?}"
            );
            // The sequence parameter set's profile_idc: Main, as Discord's
            // client sends.
            assert_eq!(units(&frames[0].1)[0][1], 77);
            assert!(!types(&frames[1].1).contains(&5), "a delta frame");
            let mut decoder = Decoder::new(Codec::H264).unwrap();
            let mut shown = 0;
            for (_, data) in &frames {
                if let Some(picture) = decoder.decode(data).unwrap() {
                    assert_eq!((picture.width, picture.height), size);
                    shown += 1;
                }
            }
            assert!(
                shown >= 3,
                "{shown} pictures from {engine} at {effort:?} effort"
            );
        }
        engine
    }

    #[test]
    fn encodes_main_profile_h264_that_decodes() {
        for effort in [Effort::Light, Effort::High, Effort::Fastest] {
            assert_eq!(check_h264(effort, (64, 36), false), "x264");
        }
    }

    /// H265 on the GPU, where it has an encoder for it: parameter sets and
    /// an IDR first, a delta, then a forced IDR. Yapfast can't decode H265,
    /// so this reads the units' types.
    #[test]
    fn encodes_h265_on_the_gpu() {
        if Encoder::new(Codec::H265, 320, 180, 30, 500, Effort::Light, true).is_err() {
            eprintln!("no GPU encoder for H265 here");
            return;
        }
        assert!(Encoder::new(Codec::H265, 320, 180, 30, 500, Effort::Light, false).is_err());
        let (frames, engine) = encode_four(Codec::H265, Effort::Light, (320, 180), true);
        eprintln!("encoded with {engine}");
        let types = |data| -> Vec<u8> {
            yapfast_discord::rtp::nal_units(data)
                .iter()
                .map(|unit| (unit[0] >> 1) & 0x3f)
                .collect()
        };
        let idr = |types: &[u8]| types.iter().any(|kind| matches!(kind, 19 | 20));
        let first = types(&frames[0].1);
        assert!(
            first.starts_with(&[32, 33, 34]) && idr(&first),
            "VPS, SPS, PPS, IDR: {first:?}"
        );
        assert!(!idr(&types(&frames[1].1)), "a delta frame");
        assert!(idr(&types(&frames[2].1)), "the forced keyframe");
        let keys: Vec<bool> = frames.iter().map(|(key, _)| *key).collect();
        assert_eq!(keys[..3], [true, false, true]);
    }

    /// AV1 on the GPU, where it has an encoder for it: a sequence header
    /// before the first frame and the forced keyframe, not the delta, and
    /// OBUs that packetize whole.
    #[test]
    fn encodes_av1_on_the_gpu() {
        if Encoder::new(Codec::Av1, 320, 180, 30, 500, Effort::Light, true).is_err() {
            eprintln!("no GPU encoder for AV1 here");
            return;
        }
        assert!(Encoder::new(Codec::Av1, 320, 180, 30, 500, Effort::Light, false).is_err());
        let (frames, engine) = encode_four(Codec::Av1, Effort::Light, (320, 180), true);
        eprintln!("encoded with {engine}");
        let sequence = |data| {
            yapfast_discord::rtp::obu_elements(data)
                .expect("OBUs within the frame")
                .first()
                .is_some_and(|element| (element[0] >> 3) & 0x0f == 1)
        };
        let keys: Vec<bool> = frames.iter().map(|(key, _)| *key).collect();
        assert_eq!(keys[..3], [true, false, true]);
        assert!(sequence(&frames[0].1) && sequence(&frames[2].1));
        assert!(!sequence(&frames[1].1), "a delta frame");
    }

    /// The GPU's encoder where this machine has one, x264 where it hasn't:
    /// the same stream either way.
    #[test]
    fn encodes_h264_on_the_gpu_or_falls_back() {
        let engine = check_h264(Effort::Light, (320, 180), true);
        eprintln!("encoded with {engine}");
    }

    #[test]
    fn rejects_invalid_fps_and_overflowing_dimensions() {
        assert!(Encoder::new(Codec::Vp8, 64, 36, 0, 200, Effort::Light, false).is_err());
        assert!(Encoder::new(Codec::H264, 64, 36, 0, 200, Effort::Light, false).is_err());
        assert!(
            Encoder::new(Codec::Vp8, u32::MAX, 36, 30, 200, Effort::Light, false).is_err(),
            "odd/overflowing width must fail cleanly"
        );
        let huge = (c_int::MAX as u32) & !1;
        assert!(
            Encoder::new(Codec::Vp8, huge, huge, 30, 200, Effort::Light, false).is_err(),
            "pixel-count overflow must fail before allocation or FFI"
        );
    }

    #[test]
    fn encode_picture_rejects_short_planes_and_bad_strides_before_ffi() {
        let mut encoder = Encoder::new(Codec::Vp8, 64, 36, 30, 200, Effort::Light, false).unwrap();
        let good_y = vec![0u8; 64 * 36];
        let good_u = vec![128u8; 32 * 18];
        let good_v = vec![128u8; 32 * 18];

        let short_y = crate::picture::I420 {
            width: 64,
            height: 36,
            y: &good_y[..64 * 35],
            u: &good_u,
            v: &good_v,
            strides: [64, 32, 32],
            color: Default::default(),
        };
        assert!(encoder.encode_picture(&short_y, 0, true).is_err());

        let short_u = crate::picture::I420 {
            width: 64,
            height: 36,
            y: &good_y,
            u: &good_u[..32 * 17],
            v: &good_v,
            strides: [64, 32, 32],
            color: Default::default(),
        };
        assert!(encoder.encode_picture(&short_u, 0, true).is_err());

        let bad_stride = crate::picture::I420 {
            width: 64,
            height: 36,
            y: &good_y,
            u: &good_u,
            v: &good_v,
            strides: [32, 32, 32],
            color: Default::default(),
        };
        assert!(encoder.encode_picture(&bad_stride, 0, true).is_err());
    }
}
