//! Decoding a watched Go Live stream: VP8 with libvpx and H264 with FFmpeg,
//! both inside libwebrtc, through native/decode.c; AV1 with libwebrtc's
//! dav1d, through native/av1.c; and H265 with the HEVC decoder of
//! vendor/ffmpeg-src's FFmpeg, through native/hevc.c, where it's built.

use std::ffi::{c_int, c_uchar, c_uint};

use anyhow::{Result, bail};
use livekit::webrtc::native::yuv_helper;
use yapfast_discord::rtp::Codec;

#[repr(C)]
struct Raw {
    _private: [u8; 0],
}

#[repr(C)]
struct RawPicture {
    width: c_int,
    height: c_int,
    y: *const c_uchar,
    u: *const c_uchar,
    v: *const c_uchar,
    y_stride: c_int,
    u_stride: c_int,
    v_stride: c_int,
}

unsafe extern "C" {
    fn yapfast_decoder_new(codec: c_int, threads: c_uint) -> *mut Raw;
    fn yapfast_decoder_decode(
        decoder: *mut Raw,
        data: *const c_uchar,
        size: usize,
        picture: *mut RawPicture,
    ) -> c_int;
    fn yapfast_decoder_flush(decoder: *mut Raw);
    fn yapfast_decoder_free(decoder: *mut Raw);
    fn yapfast_av1_new(threads: c_uint) -> *mut Raw;
    fn yapfast_av1_decode(
        decoder: *mut Raw,
        data: *const c_uchar,
        size: usize,
        picture: *mut RawPicture,
    ) -> c_int;
    fn yapfast_av1_flush(decoder: *mut Raw);
    fn yapfast_av1_free(decoder: *mut Raw);
}

#[cfg(hevcdec)]
unsafe extern "C" {
    fn yapfast_hevc_new(threads: c_uint) -> *mut Raw;
    fn yapfast_hevc_decode(
        decoder: *mut Raw,
        data: *const c_uchar,
        size: usize,
        picture: *mut RawPicture,
    ) -> c_int;
    fn yapfast_hevc_flush(decoder: *mut Raw);
    fn yapfast_hevc_free(decoder: *mut Raw);
}

type DecodeFn = unsafe extern "C" fn(*mut Raw, *const c_uchar, usize, *mut RawPicture) -> c_int;
type FlushFn = unsafe extern "C" fn(*mut Raw);
type FreeFn = unsafe extern "C" fn(*mut Raw);

#[derive(Debug)]
pub struct UnsupportedFormat {
    codec: Codec,
    code: c_int,
}

impl std::fmt::Display for UnsupportedFormat {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "could not decode a {:?} frame ({})",
            self.codec, self.code
        )
    }
}

impl std::error::Error for UnsupportedFormat {}

#[derive(Debug)]
pub struct CorruptFrame {
    codec: Codec,
}

impl std::fmt::Display for CorruptFrame {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "discarded a corrupt {:?} picture", self.codec)
    }
}

impl std::error::Error for CorruptFrame {}

/// Whether `error` came from a valid frame whose pixel format or dimensions
/// this decoder does not render (such as 10-bit Main 10 HDR).
pub fn is_unsupported_format(error: &anyhow::Error) -> bool {
    error.downcast_ref::<UnsupportedFormat>().is_some()
}

/// Whether `error` indicates the decoder discarded an error-concealed or
/// reference-damaged picture rather than showing artifacts.
pub fn is_corrupt_frame(error: &anyhow::Error) -> bool {
    error.downcast_ref::<CorruptFrame>().is_some()
}
/// The codecs a viewer tells Discord it decodes, most wanted first: AV1
/// everywhere, H265 only where FFmpeg's HEVC decoder is built in, on Linux
/// and Windows.
pub const DECODES: &[Codec] = if cfg!(hevcdec) {
    &[Codec::Av1, Codec::H265, Codec::H264, Codec::Vp8]
} else {
    &[Codec::Av1, Codec::H264, Codec::Vp8]
};

pub struct Decoder {
    raw: *mut Raw,
    codec: Codec,
    decode: DecodeFn,
    flush: FlushFn,
    free: FreeFn,
}

// SAFETY: no library keeps thread-local state; one thread uses the decoder at a time.
unsafe impl Send for Decoder {}

/// A decoded picture, valid until the decoder's next frame.
pub struct Picture<'a> {
    pub width: u32,
    pub height: u32,
    y: &'a [u8],
    u: &'a [u8],
    v: &'a [u8],
    strides: [u32; 3],
}

impl Decoder {
    /// A decoder on up to four threads, for a stream shown large.
    pub fn new(codec: Codec) -> Result<Self> {
        let threads = std::thread::available_parallelism().map_or(1, |cores| cores.get().min(4));
        Self::with_threads(codec, threads as u32)
    }

    /// A decoder on `threads` threads; each keeps frames of its own.
    pub fn with_threads(codec: Codec, threads: u32) -> Result<Self> {
        let threads = threads.max(1) as c_uint;
        // SAFETY: plain values; null means the codec couldn't start.
        let (raw, decode, flush, free): (_, DecodeFn, FlushFn, FreeFn) = match codec {
            Codec::Vp8 => (
                unsafe { yapfast_decoder_new(0, threads) },
                yapfast_decoder_decode,
                yapfast_decoder_flush,
                yapfast_decoder_free,
            ),
            Codec::H264 => (
                unsafe { yapfast_decoder_new(1, threads) },
                yapfast_decoder_decode,
                yapfast_decoder_flush,
                yapfast_decoder_free,
            ),
            #[cfg(hevcdec)]
            Codec::H265 => (
                unsafe { yapfast_hevc_new(threads) },
                yapfast_hevc_decode,
                yapfast_hevc_flush,
                yapfast_hevc_free,
            ),
            // Not in DECODES, so Discord sends this viewer H264.
            #[cfg(not(hevcdec))]
            Codec::H265 => bail!("this build of Yapfast can't decode H265"),
            Codec::Av1 => (
                unsafe { yapfast_av1_new(threads) },
                yapfast_av1_decode,
                yapfast_av1_flush,
                yapfast_av1_free,
            ),
        };
        if raw.is_null() {
            bail!("could not start the {codec:?} decoder");
        }
        Ok(Self {
            raw,
            codec,
            decode,
            flush,
            free,
        })
    }

    pub fn codec(&self) -> Codec {
        self.codec
    }

    /// Discards queued/reference decoder state before decoding a fresh
    /// keyframe (for example after packet loss, decode error, or parameter/size
    /// changes when the sender restarts its encoder).
    pub fn flush(&mut self) {
        // SAFETY: `self.raw` is a valid live decoder matching `self.flush`.
        unsafe { (self.flush)(self.raw) };
    }

    /// Decodes a whole frame. None while the decoder holds it back.
    pub fn decode(&mut self, frame: &[u8]) -> Result<Option<Picture<'_>>> {
        let mut raw = RawPicture {
            width: 0,
            height: 0,
            y: std::ptr::null(),
            u: std::ptr::null(),
            v: std::ptr::null(),
            y_stride: 0,
            u_stride: 0,
            v_stride: 0,
        };
        // SAFETY: the frame outlives the call; the picture points into the
        // decoder, which `Picture` borrows.
        let decoded = unsafe { (self.decode)(self.raw, frame.as_ptr(), frame.len(), &mut raw) };
        match decoded {
            -4 => bail!(CorruptFrame { codec: self.codec }),
            -2 => bail!(UnsupportedFormat {
                codec: self.codec,
                code: decoded,
            }),
            ..0 => bail!("could not decode a {:?} frame ({decoded})", self.codec),
            0 => Ok(None),
            _ => {
                if raw.width <= 0
                    || raw.height <= 0
                    || raw.y_stride <= 0
                    || raw.u_stride <= 0
                    || raw.v_stride <= 0
                {
                    bail!("the {:?} decoder gave an empty picture", self.codec);
                }
                let (width, height) = (raw.width as u32, raw.height as u32);
                let chroma = height.div_ceil(2) as usize;
                // SAFETY: the decoder's planes hold `height` rows of luma and
                // half as many of each chroma plane, at these strides.
                let plane = |data: *const c_uchar, stride: c_int, rows: usize| unsafe {
                    std::slice::from_raw_parts(data, stride as usize * rows)
                };
                Ok(Some(Picture {
                    width,
                    height,
                    y: plane(raw.y, raw.y_stride, height as usize),
                    u: plane(raw.u, raw.u_stride, chroma),
                    v: plane(raw.v, raw.v_stride, chroma),
                    strides: [
                        raw.y_stride as u32,
                        raw.u_stride as u32,
                        raw.v_stride as u32,
                    ],
                }))
            }
        }
    }
}

impl Picture<'_> {
    /// The picture's planes, as a feed's sink takes them.
    pub fn i420(&self) -> crate::picture::I420<'_> {
        crate::picture::I420 {
            width: self.width,
            height: self.height,
            y: self.y,
            u: self.u,
            v: self.v,
            strides: self.strides,
        }
    }

    /// Writes the picture as RGBA, `width * 4` bytes a row.
    pub fn to_rgba(&self, out: &mut [u8]) {
        // libyuv's ABGR is R, G, B, A in memory.
        yuv_helper::i420_to_abgr(
            self.y,
            self.strides[0],
            self.u,
            self.strides[1],
            self.v,
            self.strides[2],
            out,
            self.width * 4,
            self.width as i32,
            self.height as i32,
        );
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // SAFETY: raw came from the constructor `free` belongs with, and
        // is freed once.
        unsafe { (self.free)(self.raw) };
    }
}

/// Extracts parameter-set NAL units / sequence headers carried inside a
/// keyframe so callers can detect encoder restarts or resolution/profile
/// switches (for example when a streamer Alt-Tabs) and flush reference state.
pub(crate) fn extract_stream_params(codec: Codec, frame: &[u8]) -> Option<Vec<u8>> {
    match codec {
        Codec::H264 => extract_annexb_params(frame, |header| matches!(header & 0x1f, 7 | 8)),
        Codec::H265 => {
            extract_annexb_params(frame, |header| matches!((header >> 1) & 0x3f, 32..=34))
        }
        Codec::Av1 => {
            let elements = yapfast_discord::rtp::obu_elements(frame)?;
            let mut out = Vec::new();
            for element in elements {
                if element.first().is_some_and(|h| (h >> 3) & 0x0f == 1) {
                    out.extend_from_slice(&(element.len() as u32).to_le_bytes());
                    out.extend_from_slice(&element);
                }
            }
            (!out.is_empty()).then_some(out)
        }
        Codec::Vp8 => None,
    }
}

/// Tracks H264 SPS (7) and PPS (8) independently so keyframes that omit or
/// reorder parameter sets do not falsely flush the decoder, while genuine
/// parameter-set changes still flush and recreated decoders keep cached sets.
#[derive(Default)]
pub(crate) struct H264ParamCache {
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
}

impl H264ParamCache {
    pub(crate) fn clear(&mut self) {
        self.sps = None;
        self.pps = None;
    }

    /// Scans `frame` for SPS/PPS NALs, updates the cache, and returns whether
    /// any previously cached parameter set actually changed bytes.
    pub(crate) fn update(&mut self, frame: &[u8]) -> bool {
        let mut changed = false;
        visit_annexb_nals(frame, |nal| {
            let Some(&header) = nal.first() else {
                return;
            };
            let slot = match header & 0x1f {
                7 => &mut self.sps,
                8 => &mut self.pps,
                _ => return,
            };
            if slot.as_deref().is_some_and(|prev| prev != nal) {
                changed = true;
            }
            if slot.as_deref() != Some(nal) {
                *slot = Some(nal.to_vec());
            }
        });
        changed
    }

    /// Prepends cached SPS/PPS that are absent from `frame` after a decoder recreation.
    pub(crate) fn prepend_missing<'a>(
        &self,
        frame: &'a [u8],
        scratch: &'a mut Vec<u8>,
    ) -> &'a [u8] {
        let (mut has_sps, mut has_pps) = (false, false);
        visit_annexb_nals(frame, |nal| {
            if let Some(&header) = nal.first() {
                match header & 0x1f {
                    7 => has_sps = true,
                    8 => has_pps = true,
                    _ => {}
                }
            }
        });
        let need_sps = !has_sps && self.sps.is_some();
        let need_pps = !has_pps && self.pps.is_some();
        if !need_sps && !need_pps {
            return frame;
        }
        scratch.clear();
        if need_sps && let Some(sps) = &self.sps {
            scratch.extend_from_slice(&[0, 0, 0, 1]);
            scratch.extend_from_slice(sps);
        }
        if need_pps && let Some(pps) = &self.pps {
            scratch.extend_from_slice(&[0, 0, 0, 1]);
            scratch.extend_from_slice(pps);
        }
        scratch.extend_from_slice(frame);
        scratch.as_slice()
    }
}

/// Tracks H265 VPS (32), SPS (33), and PPS (34) independently so an open-GOP
/// CRA that omits VPS does not falsely trigger a decoder flush, while genuine
/// parameter-set changes still flush and decoder recreations keep cached sets.
#[derive(Default)]
pub(crate) struct HevcParamCache {
    vps: Option<Vec<u8>>,
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
}

impl HevcParamCache {
    pub(crate) fn clear(&mut self) {
        self.vps = None;
        self.sps = None;
        self.pps = None;
    }

    /// Scans `frame` for VPS/SPS/PPS NALs, updates the cache, and returns
    /// whether any previously cached parameter set actually changed bytes.
    pub(crate) fn update(&mut self, frame: &[u8]) -> bool {
        let mut changed = false;
        visit_annexb_nals(frame, |nal| {
            let Some(&header) = nal.first() else {
                return;
            };
            let slot = match (header >> 1) & 0x3f {
                32 => &mut self.vps,
                33 => &mut self.sps,
                34 => &mut self.pps,
                _ => return,
            };
            if slot.as_deref().is_some_and(|prev| prev != nal) {
                changed = true;
            }
            if slot.as_deref() != Some(nal) {
                *slot = Some(nal.to_vec());
            }
        });
        changed
    }

    /// Prepends cached VPS/SPS/PPS that are absent from `frame` (for example
    /// when a fresh decoder starts on a CRA that relies on earlier parameter sets).
    pub(crate) fn prepend_missing<'a>(
        &self,
        frame: &'a [u8],
        scratch: &'a mut Vec<u8>,
    ) -> &'a [u8] {
        let (mut has_vps, mut has_sps, mut has_pps) = (false, false, false);
        visit_annexb_nals(frame, |nal| {
            if let Some(&header) = nal.first() {
                match (header >> 1) & 0x3f {
                    32 => has_vps = true,
                    33 => has_sps = true,
                    34 => has_pps = true,
                    _ => {}
                }
            }
        });
        let need_vps = !has_vps && self.vps.is_some();
        let need_sps = !has_sps && self.sps.is_some();
        let need_pps = !has_pps && self.pps.is_some();
        if !need_vps && !need_sps && !need_pps {
            return frame;
        }
        scratch.clear();
        if need_vps && let Some(vps) = &self.vps {
            scratch.extend_from_slice(&[0, 0, 0, 1]);
            scratch.extend_from_slice(vps);
        }
        if need_sps && let Some(sps) = &self.sps {
            scratch.extend_from_slice(&[0, 0, 0, 1]);
            scratch.extend_from_slice(sps);
        }
        if need_pps && let Some(pps) = &self.pps {
            scratch.extend_from_slice(&[0, 0, 0, 1]);
            scratch.extend_from_slice(pps);
        }
        scratch.extend_from_slice(frame);
        scratch.as_slice()
    }
}

fn visit_annexb_nals(frame: &[u8], mut on_nal: impl FnMut(&[u8])) {
    let mut i = 0;
    let mut nal_start: Option<usize> = None;
    let len = frame.len();
    while i < len {
        let sc = if i + 4 <= len && frame[i..i + 4] == [0, 0, 0, 1] {
            Some(4)
        } else if i + 3 <= len && frame[i..i + 3] == [0, 0, 1] {
            Some(3)
        } else {
            None
        };
        if let Some(sc_len) = sc {
            if let Some(start) = nal_start {
                on_nal(&frame[start..i]);
            }
            i += sc_len;
            nal_start = Some(i);
        } else {
            i += 1;
        }
    }
    if let Some(start) = nal_start {
        on_nal(&frame[start..len]);
    }
}

fn extract_annexb_params(frame: &[u8], keep: impl Fn(u8) -> bool) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    visit_annexb_nals(frame, |nal| {
        if let Some(&header) = nal.first()
            && keep(header)
        {
            out.extend_from_slice(&(nal.len() as u32).to_le_bytes());
            out.extend_from_slice(nal);
        }
    });
    (!out.is_empty()).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> Vec<u8> {
        std::fs::read(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../testing/fixtures")
                .join(name),
        )
        .unwrap()
    }

    fn check(codec: Codec, frame: &[u8]) {
        let mut decoder = Decoder::new(codec).unwrap();
        let picture = decoder
            .decode(frame)
            .unwrap()
            .expect("a picture from a keyframe");
        assert_eq!((picture.width, picture.height), (320, 180), "{codec:?}");
        let mut rgba = vec![0; 320 * 180 * 4];
        picture.to_rgba(&mut rgba);
        assert!(rgba.chunks_exact(4).all(|pixel| pixel[3] == 255));
        let colours: std::collections::HashSet<_> =
            rgba.chunks_exact(4).map(|pixel| pixel[0] / 32).collect();
        assert!(
            colours.len() > 3,
            "{codec:?} decoded to a picture, not a flat colour"
        );
        assert!(decoder.decode(b"not video").is_err() || codec != Codec::Vp8);
    }

    /// The first access unit of an Annex B recording: up to its second
    /// delimiter, whose NAL header starts with `delimiter`.
    fn first_unit(file: &[u8], delimiter: u8) -> &[u8] {
        let second = (1..file.len() - 4)
            .find(|&at| file[at..at + 5] == [0, 0, 0, 1, delimiter])
            .unwrap();
        &file[..second]
    }

    /// The first temporal unit of an AV1 recording: its OBUs, each giving
    /// its size, up to the second temporal delimiter (type 2).
    fn first_temporal_unit(file: &[u8]) -> Vec<u8> {
        let mut at = 0;
        loop {
            let (mut size, mut used) = (0, 0);
            while file[at + 1 + used] & 0x80 != 0 {
                size |= usize::from(file[at + 1 + used] & 0x7f) << (7 * used);
                used += 1;
            }
            size |= usize::from(file[at + 1 + used]) << (7 * used);
            let next = at + 2 + used + size;
            if at > 0 && (file[at] >> 3) & 0x0f == 2 {
                return file[..at].to_vec();
            }
            at = next;
        }
    }

    #[test]
    fn decodes_the_recorded_streams() {
        let vp8 = fixture("stream-vp8.ivf");
        let header = usize::from(u16::from_le_bytes([vp8[6], vp8[7]]));
        let size = u32::from_le_bytes(vp8[header..header + 4].try_into().unwrap()) as usize;
        check(Codec::Vp8, &vp8[header + 12..header + 12 + size]);
        check(Codec::H264, first_unit(&fixture("stream-h264.h264"), 9));
        // AV1 as it comes, and as DAVE leaves it, the last OBU without its
        // size.
        let unit = first_temporal_unit(&fixture("stream-av1.obu"));
        check(Codec::Av1, &unit);
        let elements = yapfast_discord::rtp::obu_elements(&unit).unwrap();
        let last = elements.last().unwrap();
        // Its header, then a size of one LEB128 byte, or two from 128 on.
        let sized_last = 1 + last.len() + usize::from(last.len() > 128);
        check(
            Codec::Av1,
            &[&unit[..unit.len() - sized_last], last.as_slice()].concat(),
        );
        // H265's delimiter is NAL type 35.
        if cfg!(hevcdec) {
            check(
                Codec::H265,
                first_unit(&fixture("stream-h265.h265"), 35 << 1),
            );
        }
    }

    #[cfg(hevcdec)]
    #[test]
    fn hevc_decoder_survives_repeated_idrs_when_sps_reorders_frames() {
        let mut raw = fixture("stream-h265.h265");
        let mut patched = 0usize;
        for at in 0..raw.len().saturating_sub(32) {
            if raw[at..at + 3] == [0, 0, 1]
                && ((raw[at + 3] >> 1) & 0x3f) == 33
                && raw[at + 28] == 0xa9
            {
                raw[at + 28] = 0x79;
                patched += 1;
            }
        }
        assert!(patched > 0, "patched SPS sps_max_num_reorder_pics to 2");

        let mut delimiters = vec![0usize];
        for at in 1..raw.len().saturating_sub(5) {
            if raw[at..at + 5] == [0, 0, 0, 1, 35 << 1] {
                delimiters.push(at);
            }
        }
        delimiters.push(raw.len());
        let units: Vec<&[u8]> = delimiters
            .windows(2)
            .map(|pair| &raw[pair[0]..pair[1]])
            .collect();
        assert!(units.len() >= 10);

        let mut decoder = Decoder::new(Codec::H265).unwrap();
        let mut pictures = 0usize;
        for round in 0..4 {
            let before = pictures;
            for (index, unit) in units.iter().enumerate() {
                let decoded = decoder
                    .decode(unit)
                    .unwrap_or_else(|err| panic!("round {round} frame {index} failed: {err:#}"));
                if let Some(picture) = decoded {
                    assert_eq!((picture.width, picture.height), (320, 180));
                    pictures += 1;
                }
            }
            assert!(
                pictures > before + units.len() / 2,
                "round {round} produced too few pictures ({pictures} vs {before})"
            );
        }
    }

    #[test]
    fn decoders_reject_corrupt_frames_and_recover_cleanly_after_flush() {
        let h264_raw = fixture("stream-h264.h264");
        let h264_idr = first_unit(&h264_raw, 9);
        let mut h264 = Decoder::new(Codec::H264).unwrap();
        let first = h264.decode(h264_idr).unwrap().expect("clean H264 IDR");
        assert_eq!((first.width, first.height), (320, 180));

        // Feed a truncated/corrupted P-slice NAL (missing macroblocks) after the IDR:
        // decoder must NOT emit a corrupt picture.
        let corrupt_p = [0, 0, 0, 1, 0x41, 0x9a, 0xff, 0x00, 0x7f, 0x13, 0xaa];
        assert!(
            !matches!(h264.decode(&corrupt_p), Ok(Some(_))),
            "corrupt H264 slice must not emit an output picture"
        );

        // Flush stale references and decode a fresh IDR cleanly.
        h264.flush();
        let recovered = h264
            .decode(h264_idr)
            .unwrap()
            .expect("clean H264 IDR after flush");
        assert_eq!((recovered.width, recovered.height), (320, 180));

        // AV1 flush + clean keyframe recovery.
        let av1_unit = first_temporal_unit(&fixture("stream-av1.obu"));
        let mut av1 = Decoder::new(Codec::Av1).unwrap();
        assert!(av1.decode(&av1_unit).unwrap().is_some());
        let _ = av1.decode(&[0x32, 0x03, 0xff, 0xff, 0xff]);
        av1.flush();
        assert!(av1.decode(&av1_unit).unwrap().is_some());

        #[cfg(hevcdec)]
        {
            let h265_raw = fixture("stream-h265.h265");
            let h265_idr = first_unit(&h265_raw, 35 << 1);
            let mut h265 = Decoder::new(Codec::H265).unwrap();
            assert!(h265.decode(h265_idr).unwrap().is_some());
            let corrupt_hevc = [0, 0, 0, 1, 0x02, 0x01, 0xff, 0xee, 0xdd, 0x11];
            assert!(
                !matches!(h265.decode(&corrupt_hevc), Ok(Some(_))),
                "corrupt H265 slice must not emit an output picture"
            );
            h265.flush();
            let recovered = h265
                .decode(h265_idr)
                .unwrap()
                .expect("clean H265 IDR after flush");
            assert_eq!((recovered.width, recovered.height), (320, 180));
        }
    }

    #[test]
    fn extract_stream_params_detects_parameter_set_changes() {
        let a = [
            0, 0, 0, 1, 0x67, 1, 2, 0, 0, 0, 1, 0x68, 3, 0, 0, 0, 1, 0x65, 9,
        ];
        let b = [
            0, 0, 0, 1, 0x67, 1, 9, 0, 0, 0, 1, 0x68, 3, 0, 0, 0, 1, 0x65, 9,
        ];
        let p_only = [0, 0, 0, 1, 0x41, 1, 2, 3];
        assert_ne!(
            extract_stream_params(Codec::H264, &a),
            extract_stream_params(Codec::H264, &b)
        );
        assert_eq!(extract_stream_params(Codec::H264, &p_only), None);

        let h265_a = [0, 0, 0, 1, 32 << 1, 1, 5, 0, 0, 0, 1, 33 << 1, 1, 6];
        let h265_b = [0, 0, 0, 1, 32 << 1, 1, 5, 0, 0, 0, 1, 33 << 1, 1, 7];
        assert_ne!(
            extract_stream_params(Codec::H265, &h265_a),
            extract_stream_params(Codec::H265, &h265_b)
        );
    }

    #[test]
    fn hevc_param_cache_ignores_omitted_vps_and_prepends_cached_sets() {
        let mut cache = HevcParamCache::default();
        let full = [
            0,
            0,
            0,
            1,
            32 << 1,
            1,
            10,
            0,
            0,
            0,
            1,
            33 << 1,
            1,
            20,
            0,
            0,
            0,
            1,
            34 << 1,
            1,
            30,
            0,
            0,
            0,
            1,
            19 << 1,
            1,
            99,
        ];
        assert!(!cache.update(&full));

        // Subsequent CRA carrying only SPS + PPS (no VPS) must NOT trigger a flush.
        let cra_no_vps = [
            0,
            0,
            0,
            1,
            33 << 1,
            1,
            20,
            0,
            0,
            0,
            1,
            34 << 1,
            1,
            30,
            0,
            0,
            0,
            1,
            21 << 1,
            1,
            88,
        ];
        assert!(!cache.update(&cra_no_vps));

        // Prepending missing sets to a bare CRA restores VPS + SPS + PPS.
        let bare_cra = [0, 0, 0, 1, 21 << 1, 1, 77];
        let mut scratch = Vec::new();
        let restored = cache.prepend_missing(&bare_cra, &mut scratch);
        assert_eq!(
            restored,
            &[
                0,
                0,
                0,
                1,
                32 << 1,
                1,
                10,
                0,
                0,
                0,
                1,
                33 << 1,
                1,
                20,
                0,
                0,
                0,
                1,
                34 << 1,
                1,
                30,
                0,
                0,
                0,
                1,
                21 << 1,
                1,
                77,
            ]
        );

        // Actual SPS change still signals flush.
        let sps_changed = [0, 0, 0, 1, 33 << 1, 1, 21, 0, 0, 0, 1, 19 << 1, 1, 99];
        assert!(cache.update(&sps_changed));
    }

    #[test]
    fn h264_param_cache_tracks_sps_and_pps_and_prepends_missing_sets() {
        let mut cache = H264ParamCache::default();
        // SPS (nal_type = 7) + PPS (nal_type = 8) + IDR (nal_type = 5)
        let idr_full = [
            0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1f, // SPS
            0, 0, 0, 1, 0x68, 0xce, 0x38, 0x80, // PPS
            0, 0, 0, 1, 0x65, 0x88, 0x84, // IDR
        ];
        assert!(!cache.update(&idr_full), "initial learn does not flush");
        let mut scratch = Vec::new();
        assert_eq!(cache.prepend_missing(&idr_full, &mut scratch), &idr_full);

        // Subsequent IDR missing SPS/PPS must not trigger flush and must prepend cached sets.
        let bare_idr = [0, 0, 0, 1, 0x65, 0x88, 0x99];
        assert!(!cache.update(&bare_idr));
        let restored = cache.prepend_missing(&bare_idr, &mut scratch);
        assert!(restored.starts_with(&[
            0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1f, 0, 0, 0, 1, 0x68, 0xce, 0x38, 0x80
        ]));
        assert!(restored.ends_with(&bare_idr));

        // Same SPS + PPS again -> no flush.
        assert!(!cache.update(&idr_full));

        // Changed SPS bytes -> signals decoder reset.
        let changed_sps = [
            0, 0, 0, 1, 0x67, 0x64, 0x00, 0x2a, // High profile level 4.2
            0, 0, 0, 1, 0x65, 0x88, 0x84,
        ];
        assert!(cache.update(&changed_sps));
    }

    #[test]
    fn h264_decoder_emits_zero_delay_pictures_on_camera_threads() {
        let recording = fixture("stream-h264.h264");
        let mut starts = recording
            .windows(5)
            .enumerate()
            .filter_map(|(index, bytes)| (bytes == [0, 0, 0, 1, 9]).then_some(index));
        let first = starts.next().unwrap();
        for threads in [2, 4] {
            let mut decoder = Decoder::with_threads(Codec::H264, threads).unwrap();
            let mut start = first;
            let mut pictures = 0;
            let ends = recording
                .windows(5)
                .enumerate()
                .skip(first + 1)
                .filter_map(|(index, bytes)| (bytes == [0, 0, 0, 1, 9]).then_some(index));
            for end in ends.take(10) {
                let picture = decoder
                    .decode(&recording[start..end])
                    .unwrap()
                    .expect("immediate picture");
                assert_eq!((picture.width, picture.height), (320, 180));
                pictures += 1;
                start = end;
            }
            assert_eq!(pictures, 10);
        }
    }

    #[cfg(hevcdec)]
    #[test]
    fn hevc_decoder_emits_zero_delay_pictures_on_four_threads() {
        let raw = fixture("stream-h265.h265");
        let mut delimiters = vec![0usize];
        for at in 1..raw.len().saturating_sub(5) {
            if raw[at..at + 5] == [0, 0, 0, 1, 35 << 1] {
                delimiters.push(at);
            }
        }
        delimiters.push(raw.len());
        let units: Vec<&[u8]> = delimiters
            .windows(2)
            .map(|pair| &raw[pair[0]..pair[1]])
            .collect();
        assert!(units.len() >= 10);

        let mut decoder = Decoder::with_threads(Codec::H265, 4).unwrap();
        let mut decoded = 0usize;
        for (idx, unit) in units.iter().take(10).enumerate() {
            let pic = decoder
                .decode(unit)
                .unwrap_or_else(|e| panic!("frame {idx} failed: {e:#}"))
                .unwrap_or_else(|| {
                    panic!("frame {idx} was delayed/buffered instead of zero-delay")
                });
            assert_eq!((pic.width, pic.height), (320, 180));
            decoded += 1;
        }
        assert_eq!(decoded, 10);
    }
}
