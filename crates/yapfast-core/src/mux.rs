//! Pure-Rust container muxers for auto-compressed uploads (`.mp4`) and
//! Go Live Instant Replay clips (`.mp4`, `.webm`, `.mkv`), with zero external
//! binaries or extra crate dependencies.
//!
//! - H.264 (+ optional 48 kHz Opus) -> fast-start ISO BMFF `.mp4` (`ftyp` + `moov` + `mdat`)
//! - VP8 / VP9 / AV1 (+ optional 48 kHz Opus) -> `.webm`
//! - H.265 / HEVC (+ optional 48 kHz Opus) -> `.mkv`

use anyhow::{Result, ensure};

/// Video codec stored in a muxed container.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoCodec {
    H264,
    H265,
    Vp8,
    Vp9,
    Av1,
}

#[cfg(feature = "discord")]
impl From<yapfast_discord::rtp::Codec> for VideoCodec {
    fn from(codec: yapfast_discord::rtp::Codec) -> Self {
        match codec {
            yapfast_discord::rtp::Codec::H264 => Self::H264,
            yapfast_discord::rtp::Codec::H265 => Self::H265,
            yapfast_discord::rtp::Codec::Vp8 => Self::Vp8,
            yapfast_discord::rtp::Codec::Av1 => Self::Av1,
        }
    }
}

/// One compressed video frame.
#[derive(Clone, Debug)]
pub struct VideoSample {
    /// Presentation time in milliseconds from the clip start.
    pub pts_ms: u64,
    /// Fallback frame duration in milliseconds (used for the final frame).
    pub duration_ms: u32,
    pub keyframe: bool,
    /// H.264/H.265 Annex B access unit, or raw VP8/VP9/AV1 frame bytes.
    pub data: Vec<u8>,
}

/// One compressed 48 kHz Opus packet.
#[derive(Clone, Debug)]
pub struct AudioSample {
    /// Presentation time in milliseconds from the clip start.
    pub pts_ms: u64,
    /// Decoded sample count at 48 kHz (typically 960 = 20 ms).
    pub duration_samples: u32,
    pub data: Vec<u8>,
}

/// Tracks and metadata to mux into a single media container.
pub struct MuxInput<'a> {
    pub codec: VideoCodec,
    pub width: u32,
    pub height: u32,
    pub video: &'a [VideoSample],
    /// Channel count for the optional Opus audio track (1 or 2; 2 for Go Live).
    pub audio_channels: u8,
    pub audio: &'a [AudioSample],
    /// Optional fallback parameter sets (Annex B SPS/PPS for H.264, VPS/SPS/PPS for H.265)
    /// when keyframes omit them.
    pub extra_params: Option<&'a [u8]>,
}

/// Standard Opus pre-skip at 48 kHz (6.5 ms).
const OPUS_PRE_SKIP: u16 = 312;
const OPUS_RATE: u32 = 48_000;

/// File extension best matching `codec`.
pub const fn container_ext(codec: VideoCodec) -> &'static str {
    match codec {
        VideoCodec::H264 => "mp4",
        VideoCodec::Vp8 | VideoCodec::Vp9 | VideoCodec::Av1 => "webm",
        VideoCodec::H265 => "mkv",
    }
}

/// Muxes `input` into the native container for `input.codec`, returning `(ext, bytes)`.
pub fn mux_for_codec(input: &MuxInput<'_>) -> Result<(&'static str, Vec<u8>)> {
    let ext = container_ext(input.codec);
    let bytes = match input.codec {
        VideoCodec::H264 => mux_mp4_h264(input)?,
        VideoCodec::Vp8 | VideoCodec::Vp9 | VideoCodec::Av1 | VideoCodec::H265 => {
            mux_matroska(input)?
        }
    };
    Ok((ext, bytes))
}

/// Splits an Annex B byte stream (`00 00 01` or `00 00 00 01` start codes) into raw NAL slices.
pub fn split_annexb_nals(data: &[u8]) -> Vec<&[u8]> {
    let mut nals = Vec::new();
    let len = data.len();
    let mut i = 0;
    let mut nal_start: Option<usize> = None;
    while i + 2 < len {
        let code_len = if data[i] == 0 && data[i + 1] == 0 {
            if data[i + 2] == 1 {
                Some(3)
            } else if i + 3 < len && data[i + 2] == 0 && data[i + 3] == 1 {
                Some(4)
            } else {
                None
            }
        } else {
            None
        };
        if let Some(code_len) = code_len {
            if let Some(start) = nal_start {
                let mut end = i;
                while end > start && data[end - 1] == 0 {
                    end -= 1;
                }
                if end > start {
                    nals.push(&data[start..end]);
                }
            }
            i += code_len;
            nal_start = Some(i);
        } else {
            i += 1;
        }
    }
    if let Some(start) = nal_start {
        let mut end = len;
        while end > start && data[end - 1] == 0 {
            end -= 1;
        }
        if end > start {
            nals.push(&data[start..end]);
        }
    }
    nals
}

fn scan_h264_nals<'a>(bytes: &'a [u8], sps: &mut Option<&'a [u8]>, pps: &mut Option<&'a [u8]>) {
    for nal in split_annexb_nals(bytes) {
        if let Some(&hdr) = nal.first() {
            match hdr & 0x1f {
                7 if sps.is_none() => *sps = Some(nal),
                8 if pps.is_none() => *pps = Some(nal),
                _ => {}
            }
        }
    }
}

fn find_h264_params<'a>(input: &'a MuxInput<'a>) -> Option<(&'a [u8], &'a [u8])> {
    let (mut sps, mut pps) = (None, None);
    for sample in input.video {
        if sps.is_some() && pps.is_some() {
            break;
        }
        if sample.keyframe {
            scan_h264_nals(&sample.data, &mut sps, &mut pps);
        }
    }
    if sps.is_none() || pps.is_none() {
        for sample in input.video.iter().take(8) {
            scan_h264_nals(&sample.data, &mut sps, &mut pps);
            if sps.is_some() && pps.is_some() {
                break;
            }
        }
    }
    if (sps.is_none() || pps.is_none())
        && let Some(extra) = input.extra_params
    {
        scan_h264_nals(extra, &mut sps, &mut pps);
    }
    Some((sps?, pps?))
}

fn build_avcc(sps: &[u8], pps: &[u8]) -> Result<Vec<u8>> {
    ensure!(
        sps.len() >= 4,
        "H.264 SPS is too short ({} bytes)",
        sps.len()
    );
    ensure!(
        sps.len() <= usize::from(u16::MAX) && pps.len() <= usize::from(u16::MAX),
        "H.264 parameter set exceeds 64 KiB"
    );
    let mut out = Vec::with_capacity(11 + sps.len() + pps.len());
    out.push(1); // configurationVersion
    out.push(sps[1]); // AVCProfileIndication
    out.push(sps[2]); // profile_compatibility
    out.push(sps[3]); // AVCLevelIndication
    out.push(0xFF); // 6 bits reserved (1s) + lengthSizeMinusOne = 3 (4-byte NAL length)
    out.push(0xE1); // 3 bits reserved (1s) + numOfSequenceParameterSets = 1
    out.extend_from_slice(&(sps.len() as u16).to_be_bytes());
    out.extend_from_slice(sps);
    out.push(1); // numOfPictureParameterSets = 1
    out.extend_from_slice(&(pps.len() as u16).to_be_bytes());
    out.extend_from_slice(pps);
    Ok(out)
}

fn annexb_to_length_prefixed(annexb: &[u8], is_hevc: bool) -> Vec<u8> {
    let nals = split_annexb_nals(annexb);
    let mut out = Vec::with_capacity(annexb.len() + nals.len() * 4);
    for nal in &nals {
        let Some(&hdr) = nal.first() else {
            continue;
        };
        let is_param_or_aud = if is_hevc {
            matches!((hdr >> 1) & 0x3f, 32..=35)
        } else {
            matches!(hdr & 0x1f, 7..=9)
        };
        if is_param_or_aud {
            continue;
        }
        out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
        out.extend_from_slice(nal);
    }
    if out.is_empty() {
        for nal in &nals {
            out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
            out.extend_from_slice(nal);
        }
    }
    out
}

fn scan_hevc_nals<'a>(
    bytes: &'a [u8],
    vps: &mut Option<&'a [u8]>,
    sps: &mut Option<&'a [u8]>,
    pps: &mut Option<&'a [u8]>,
) {
    for nal in split_annexb_nals(bytes) {
        if let Some(&hdr) = nal.first() {
            match (hdr >> 1) & 0x3f {
                32 if vps.is_none() => *vps = Some(nal),
                33 if sps.is_none() => *sps = Some(nal),
                34 if pps.is_none() => *pps = Some(nal),
                _ => {}
            }
        }
    }
}

fn find_hevc_params<'a>(input: &'a MuxInput<'a>) -> Option<(&'a [u8], &'a [u8], &'a [u8])> {
    let (mut vps, mut sps, mut pps) = (None, None, None);
    for sample in input.video {
        if vps.is_some() && sps.is_some() && pps.is_some() {
            break;
        }
        if sample.keyframe {
            scan_hevc_nals(&sample.data, &mut vps, &mut sps, &mut pps);
        }
    }
    if (vps.is_none() || sps.is_none() || pps.is_none())
        && let Some(extra) = input.extra_params
    {
        scan_hevc_nals(extra, &mut vps, &mut sps, &mut pps);
    }
    Some((vps?, sps?, pps?))
}

fn remove_emulation_prevention(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut zeros = 0u32;
    for &b in data {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        if b == 0 {
            zeros = zeros.saturating_add(1);
        } else {
            zeros = 0;
        }
        out.push(b);
    }
    out
}

fn extract_av1_seq_header_obu(data: &[u8]) -> Option<&[u8]> {
    let mut pos = 0usize;
    while pos < data.len() {
        let header = data[pos];
        if header & 0x80 != 0 {
            return None;
        }
        let obu_type = (header >> 3) & 0x0f;
        let has_extension = header & 0x04 != 0;
        let has_size = header & 0x02 != 0;
        let start = pos;
        pos += 1;
        if has_extension {
            pos = pos.checked_add(1)?;
        }
        if !has_size {
            return (obu_type == 1 && start < data.len()).then_some(&data[start..]);
        }
        let mut size = 0usize;
        let mut shift = 0u32;
        let mut done = false;
        while pos < data.len() && shift <= 28 {
            let b = data[pos];
            pos += 1;
            size |= usize::from(b & 0x7f) << shift;
            if b & 0x80 == 0 {
                done = true;
                break;
            }
            shift += 7;
        }
        if !done {
            return None;
        }
        let end = pos.checked_add(size)?;
        if end > data.len() {
            return None;
        }
        if obu_type == 1 {
            return Some(&data[start..end]);
        }
        pos = end;
    }
    None
}

fn build_av1c(data: &[u8]) -> Option<Vec<u8>> {
    let seq_obu = extract_av1_seq_header_obu(data)?;
    // Parse minimal AV1 sequence header profile/level/bit-depth fields for av1C.
    let header = seq_obu[0];
    let mut off = 1usize;
    if header & 0x04 != 0 {
        off += 1;
    }
    if header & 0x02 != 0 {
        while off < seq_obu.len() {
            let b = seq_obu[off];
            off += 1;
            if b & 0x80 == 0 {
                break;
            }
        }
    }
    let payload = seq_obu.get(off..)?;
    if payload.len() < 3 {
        return None;
    }
    let seq_profile = (payload[0] >> 5) & 0x07;
    let still_picture = (payload[0] >> 4) & 0x01;
    let reduced_still = (payload[0] >> 3) & 0x01;
    let (seq_level_idx_0, seq_tier_0) = if reduced_still != 0 {
        (((payload[0] & 0x07) << 2) | ((payload[1] >> 6) & 0x03), 0u8)
    } else {
        let timing_info = (payload[0] >> 2) & 0x01;
        if timing_info != 0 {
            // Too variable for a tiny fixed offset; emit safe Main profile defaults with raw seq_obu.
            (8u8, 0u8)
        } else {
            let initial_display_delay = (payload[0] >> 1) & 0x01;
            let op_cnt = ((payload[0] & 0x01) << 4) | ((payload[1] >> 4) & 0x0f);
            let _ = (initial_display_delay, op_cnt);
            // Fallback level 4.0 (idx 8) / tier 0 if multi-op or complex header; decoder reads seq_obu too.
            (8u8, 0u8)
        }
    };
    let _ = still_picture;
    let mut out = Vec::with_capacity(4 + seq_obu.len());
    out.push(0x81); // marker(1)=1 | version(7)=1
    out.push((seq_profile << 5) | (seq_level_idx_0 & 0x1f));
    out.push((seq_tier_0 << 7) | 0x0C); // high_bitdepth=0, twelve_bit=0, monochrome=0, chroma_subsampling_x=1, y=1
    out.push(0x00);
    out.extend_from_slice(seq_obu);
    Some(out)
}

struct BitReader<'a> {
    bytes: &'a [u8],
    bit_pos: usize,
}

impl<'a> BitReader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, bit_pos: 0 }
    }

    fn read_bits(&mut self, count: usize) -> Option<u32> {
        if count > 32 {
            return None;
        }
        let mut val = 0u32;
        for _ in 0..count {
            let byte = *self.bytes.get(self.bit_pos / 8)?;
            let shift = 7 - (self.bit_pos % 8);
            val = (val << 1) | u32::from((byte >> shift) & 1);
            self.bit_pos += 1;
        }
        Some(val)
    }

    fn read_ue(&mut self) -> Option<u32> {
        let mut zeros = 0usize;
        while self.read_bits(1)? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        if zeros == 0 {
            return Some(0);
        }
        let suffix = self.read_bits(zeros)?;
        ((1u32 << zeros) - 1).checked_add(suffix)
    }
}

fn parse_hevc_sps_color(rbsp: &[u8]) -> Option<(u8, u8, u8)> {
    // rbsp[0]: sps_video_parameter_set_id(4) | sps_max_sub_layers_minus1(3) | sps_temporal_id_nesting_flag(1)
    let mut r = BitReader::new(rbsp);
    let _vps_id = r.read_bits(4)?;
    let max_sub_layers_minus1 = r.read_bits(3)?;
    let _nesting = r.read_bits(1)?;
    // profile_tier_level(1, max_sub_layers_minus1)
    r.read_bits(2)?; // general_profile_space
    r.read_bits(1)?; // general_tier_flag
    r.read_bits(5)?; // general_profile_idc
    r.read_bits(32)?; // general_profile_compatibility_flags
    r.read_bits(32)?; // constraint_indicator_flags high
    r.read_bits(16)?; // constraint_indicator_flags low
    r.read_bits(8)?; // general_level_idc
    let mut sub_profile = [false; 8];
    let mut sub_level = [false; 8];
    for i in 0..(max_sub_layers_minus1 as usize).min(7) {
        sub_profile[i] = r.read_bits(1)? != 0;
        sub_level[i] = r.read_bits(1)? != 0;
    }
    if max_sub_layers_minus1 > 0 {
        for _ in max_sub_layers_minus1..8 {
            r.read_bits(2)?;
        }
    }
    for i in 0..(max_sub_layers_minus1 as usize).min(7) {
        if sub_profile[i] {
            r.read_bits(32)?;
            r.read_bits(32)?;
            r.read_bits(24)?;
        }
        if sub_level[i] {
            r.read_bits(8)?;
        }
    }
    let _sps_id = r.read_ue()?;
    let chroma_format_idc = r.read_ue()?.min(3) as u8;
    if chroma_format_idc == 3 {
        let _separate_colour_plane = r.read_bits(1)?;
    }
    let _pic_width = r.read_ue()?;
    let _pic_height = r.read_ue()?;
    let conformance_window = r.read_bits(1)?;
    if conformance_window != 0 {
        let _ = (r.read_ue()?, r.read_ue()?, r.read_ue()?, r.read_ue()?);
    }
    let bit_depth_luma_minus8 = r.read_ue()?.min(7) as u8;
    let bit_depth_chroma_minus8 = r.read_ue()?.min(7) as u8;
    Some((
        chroma_format_idc,
        bit_depth_luma_minus8,
        bit_depth_chroma_minus8,
    ))
}

fn build_hvcc(vps: &[u8], sps: &[u8], pps: &[u8]) -> Result<Vec<u8>> {
    ensure!(
        vps.len() <= usize::from(u16::MAX)
            && sps.len() <= usize::from(u16::MAX)
            && pps.len() <= usize::from(u16::MAX),
        "HEVC parameter set exceeds 64 KiB"
    );
    // Extract profile_tier_level(1, max_sub_layers_minus1) and chroma/bit-depth from SPS RBSP.
    let rbsp = if sps.len() > 2 {
        remove_emulation_prevention(&sps[2..])
    } else {
        Vec::new()
    };
    let (ptl_head, compat, constraint, level) = if rbsp.len() >= 13 {
        (
            rbsp[1],
            [rbsp[2], rbsp[3], rbsp[4], rbsp[5]],
            [rbsp[6], rbsp[7], rbsp[8], rbsp[9], rbsp[10], rbsp[11]],
            rbsp[12],
        )
    } else {
        // Safe Main profile Level 4.1 fallback.
        (1u8, [0x60, 0, 0, 0], [0x90, 0, 0, 0, 0, 0], 123u8)
    };
    let (chroma_format_idc, bit_depth_luma_minus8, bit_depth_chroma_minus8) =
        parse_hevc_sps_color(&rbsp).unwrap_or((1, 0, 0));
    let mut out = Vec::with_capacity(23 + 3 * 5 + vps.len() + sps.len() + pps.len());
    out.push(1); // configurationVersion
    out.push(ptl_head); // general_profile_space(2) | tier(1) | profile_idc(5)
    out.extend_from_slice(&compat);
    out.extend_from_slice(&constraint);
    out.push(level);
    out.extend_from_slice(&[0xF0, 0x00]); // min_spatial_segmentation_idc = 0
    out.push(0xFC); // parallelismType = 0
    out.push(0xFC | (chroma_format_idc & 0x03)); // chromaFormat
    out.push(0xF8 | (bit_depth_luma_minus8 & 0x07)); // bitDepthLumaMinus8
    out.push(0xF8 | (bit_depth_chroma_minus8 & 0x07)); // bitDepthChromaMinus8
    out.extend_from_slice(&[0x00, 0x00]); // avgFrameRate = 0
    out.push(0x0F); // constantFrameRate=0, numTemporalLayers=1, temporalIdNested=1, lengthSizeMinusOne=3
    out.push(3); // numOfArrays (VPS, SPS, PPS)
    for (nal_type, nal) in [(32u8, vps), (33u8, sps), (34u8, pps)] {
        out.push(0x80 | nal_type); // array_completeness = 1
        out.extend_from_slice(&1u16.to_be_bytes());
        out.extend_from_slice(&(nal.len() as u16).to_be_bytes());
        out.extend_from_slice(nal);
    }
    Ok(out)
}

fn opus_head_bytes(channels: u8) -> [u8; 19] {
    let ch = channels.clamp(1, 2);
    let mut buf = [0u8; 19];
    buf[0..8].copy_from_slice(b"OpusHead");
    buf[8] = 1; // version
    buf[9] = ch;
    buf[10..12].copy_from_slice(&OPUS_PRE_SKIP.to_le_bytes());
    buf[12..16].copy_from_slice(&OPUS_RATE.to_le_bytes());
    buf[16..18].copy_from_slice(&0i16.to_le_bytes());
    buf[18] = 0; // mapping family 0
    buf
}

fn dops_box_payload(channels: u8) -> [u8; 11] {
    let ch = channels.clamp(1, 2);
    let mut buf = [0u8; 11];
    buf[0] = 0; // ISOBMFF OpusSpecificBox version = 0
    buf[1] = ch;
    buf[2..4].copy_from_slice(&OPUS_PRE_SKIP.to_be_bytes());
    buf[4..8].copy_from_slice(&OPUS_RATE.to_be_bytes());
    buf[8..10].copy_from_slice(&0i16.to_be_bytes());
    buf[10] = 0; // ChannelMappingFamily = 0
    buf
}

// ---------------------------------------------------------------------------
// Fast-start ISO BMFF MP4 muxer (H.264 `avc1` + optional `Opus`)
// ---------------------------------------------------------------------------

fn write_box(out: &mut Vec<u8>, kind: &[u8; 4], body: &[u8]) {
    let total = (8usize + body.len()) as u32;
    out.extend_from_slice(&total.to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(body);
}

fn write_full_box(out: &mut Vec<u8>, kind: &[u8; 4], version: u8, flags: u32, body: &[u8]) {
    let total = (12usize + body.len()) as u32;
    out.extend_from_slice(&total.to_be_bytes());
    out.extend_from_slice(kind);
    let vf = (u32::from(version) << 24) | (flags & 0x00FF_FFFF);
    out.extend_from_slice(&vf.to_be_bytes());
    out.extend_from_slice(body);
}

fn unity_matrix() -> [u8; 36] {
    let mut m = [0u8; 36];
    m[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    m[16..20].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    m[32..36].copy_from_slice(&0x4000_0000u32.to_be_bytes());
    m
}

fn rle_stts(deltas: &[u32]) -> Vec<u8> {
    let mut runs: Vec<(u32, u32)> = Vec::new();
    for &d in deltas {
        let d = d.max(1);
        if let Some(last) = runs.last_mut()
            && last.1 == d
        {
            last.0 += 1;
        } else {
            runs.push((1, d));
        }
    }
    let mut body = Vec::with_capacity(4 + runs.len() * 8);
    body.extend_from_slice(&(runs.len() as u32).to_be_bytes());
    for (count, delta) in runs {
        body.extend_from_slice(&count.to_be_bytes());
        body.extend_from_slice(&delta.to_be_bytes());
    }
    let mut box_bytes = Vec::with_capacity(12 + body.len());
    write_full_box(&mut box_bytes, b"stts", 0, 0, &body);
    box_bytes
}

fn build_dinf() -> Vec<u8> {
    let mut url = Vec::with_capacity(12);
    write_full_box(&mut url, b"url ", 0, 1, &[]);
    let mut dref_body = Vec::with_capacity(4 + url.len());
    dref_body.extend_from_slice(&1u32.to_be_bytes());
    dref_body.extend_from_slice(&url);
    let mut dref = Vec::with_capacity(12 + dref_body.len());
    write_full_box(&mut dref, b"dref", 0, 0, &dref_body);
    let mut dinf = Vec::with_capacity(8 + dref.len());
    write_box(&mut dinf, b"dinf", &dref);
    dinf
}

fn build_stsc_single_chunk(sample_count: u32) -> Vec<u8> {
    let mut body = Vec::with_capacity(16);
    body.extend_from_slice(&1u32.to_be_bytes()); // entry_count
    body.extend_from_slice(&1u32.to_be_bytes()); // first_chunk
    body.extend_from_slice(&sample_count.to_be_bytes()); // samples_per_chunk
    body.extend_from_slice(&1u32.to_be_bytes()); // sample_description_index
    let mut out = Vec::with_capacity(28);
    write_full_box(&mut out, b"stsc", 0, 0, &body);
    out
}

fn build_stsz(sizes: &[u32]) -> Vec<u8> {
    let mut body = Vec::with_capacity(8 + sizes.len() * 4);
    body.extend_from_slice(&0u32.to_be_bytes()); // sample_size = 0 (variable)
    body.extend_from_slice(&(sizes.len() as u32).to_be_bytes());
    for &sz in sizes {
        body.extend_from_slice(&sz.to_be_bytes());
    }
    let mut out = Vec::with_capacity(12 + body.len());
    write_full_box(&mut out, b"stsz", 0, 0, &body);
    out
}

fn build_chunk_offset(offset: u64, use_co64: bool) -> Vec<u8> {
    if use_co64 {
        let mut body = Vec::with_capacity(12);
        body.extend_from_slice(&1u32.to_be_bytes());
        body.extend_from_slice(&offset.to_be_bytes());
        let mut out = Vec::with_capacity(24);
        write_full_box(&mut out, b"co64", 0, 0, &body);
        out
    } else {
        let mut body = Vec::with_capacity(8);
        body.extend_from_slice(&1u32.to_be_bytes());
        body.extend_from_slice(&(offset as u32).to_be_bytes());
        let mut out = Vec::with_capacity(20);
        write_full_box(&mut out, b"stco", 0, 0, &body);
        out
    }
}

/// Muxes H.264 video (+ optional 48 kHz Opus audio) into a fast-start `.mp4` file.
pub fn mux_mp4_h264(input: &MuxInput<'_>) -> Result<Vec<u8>> {
    ensure!(input.codec == VideoCodec::H264, "MP4 muxer expects H.264");
    ensure!(!input.video.is_empty(), "cannot mux an empty video");
    ensure!(
        input.width > 0
            && input.height > 0
            && input.width <= u32::from(u16::MAX)
            && input.height <= u32::from(u16::MAX),
        "invalid video dimensions {}x{}",
        input.width,
        input.height
    );
    let (sps, pps) =
        find_h264_params(input).ok_or_else(|| anyhow::anyhow!("missing H.264 SPS/PPS"))?;
    let avcc_payload = build_avcc(sps, pps)?;

    let mut video_payload = Vec::new();
    let mut video_sizes = Vec::with_capacity(input.video.len());
    let mut video_deltas = Vec::with_capacity(input.video.len());
    let mut sync_samples = Vec::new();
    let base_pts = input.video[0].pts_ms;
    for (idx, sample) in input.video.iter().enumerate() {
        let converted = annexb_to_length_prefixed(&sample.data, false);
        ensure!(!converted.is_empty(), "H.264 sample {idx} had no NAL units");
        video_sizes.push(u32::try_from(converted.len())?);
        video_payload.extend_from_slice(&converted);
        let delta = if let Some(next) = input.video.get(idx + 1) {
            let diff = next.pts_ms.saturating_sub(sample.pts_ms);
            if diff == 0 {
                sample.duration_ms.clamp(1, 1000)
            } else {
                diff.clamp(1, 60_000) as u32
            }
        } else {
            sample.duration_ms.clamp(1, 1000)
        };
        video_deltas.push(delta);
        if sample.keyframe {
            sync_samples.push((idx + 1) as u32);
        }
    }
    let video_dur_ms: u64 = video_deltas.iter().map(|&d| u64::from(d)).sum();

    let mut audio_payload = Vec::new();
    let mut audio_sizes = Vec::with_capacity(input.audio.len());
    let mut audio_deltas = Vec::with_capacity(input.audio.len());
    let mut first_audio_pts: Option<u64> = None;
    let mut audio_end_ms: u64 = 0;
    const OPUS_SILENCE_20MS: [u8; 3] = [0xF8, 0xFF, 0xFE];
    const MAX_GAP_FILL_MS: u64 = 60_000;
    for pkt in input.audio {
        if pkt.data.is_empty() {
            continue;
        }
        let pkt_pts_rel = pkt.pts_ms.saturating_sub(base_pts);
        if let Some(start_ms) = first_audio_pts {
            let expected_pts = start_ms.saturating_add(audio_end_ms);
            if pkt_pts_rel > expected_pts.saturating_add(30) {
                let gap = (pkt_pts_rel - expected_pts).min(MAX_GAP_FILL_MS);
                let silence_pkts = gap / 20;
                for _ in 0..silence_pkts {
                    audio_sizes.push(OPUS_SILENCE_20MS.len() as u32);
                    audio_payload.extend_from_slice(&OPUS_SILENCE_20MS);
                    audio_deltas.push(960);
                    audio_end_ms = audio_end_ms.saturating_add(20);
                }
            }
        } else {
            first_audio_pts = Some(pkt_pts_rel);
        }
        let dur_samples = pkt.duration_samples.max(1);
        audio_sizes.push(u32::try_from(pkt.data.len())?);
        audio_payload.extend_from_slice(&pkt.data);
        audio_deltas.push(dur_samples);
        audio_end_ms =
            audio_end_ms.saturating_add((u64::from(dur_samples) * 1000) / u64::from(OPUS_RATE));
    }
    let has_audio = !audio_sizes.is_empty();
    let audio_dur_samples: u64 = audio_deltas.iter().map(|&d| u64::from(d)).sum();
    let audio_dur_ms = (audio_dur_samples * 1000) / u64::from(OPUS_RATE);
    let audio_offset_ms = first_audio_pts.unwrap_or(0);
    let movie_dur_ms = video_dur_ms.max(audio_offset_ms.saturating_add(audio_dur_ms));

    // ftyp box
    let mut ftyp = Vec::with_capacity(32);
    let mut ftyp_body = Vec::with_capacity(24);
    ftyp_body.extend_from_slice(b"isom");
    ftyp_body.extend_from_slice(&0x0000_0200u32.to_be_bytes());
    ftyp_body.extend_from_slice(b"isomiso2avc1mp41");
    write_box(&mut ftyp, b"ftyp", &ftyp_body);

    let mdat_payload_len = video_payload.len() as u64 + audio_payload.len() as u64;
    let use_co64 = (mdat_payload_len + 1024 * 1024) > u64::from(u32::MAX);
    let mdat_large = (mdat_payload_len + 8) > u64::from(u32::MAX);
    let mdat_header_len = if mdat_large { 16u64 } else { 8u64 };

    let build_moov = |video_offset: u64, audio_offset: u64| -> Vec<u8> {
        let mut moov_body = Vec::new();
        // mvhd (version 0, 1000 Hz timescale)
        let mut mvhd_body = Vec::with_capacity(96);
        mvhd_body.extend_from_slice(&0u32.to_be_bytes()); // creation_time
        mvhd_body.extend_from_slice(&0u32.to_be_bytes()); // modification_time
        mvhd_body.extend_from_slice(&1000u32.to_be_bytes()); // timescale
        mvhd_body.extend_from_slice(&(movie_dur_ms.min(u64::from(u32::MAX)) as u32).to_be_bytes());
        mvhd_body.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // rate 1.0
        mvhd_body.extend_from_slice(&0x0100u16.to_be_bytes()); // volume 1.0
        mvhd_body.extend_from_slice(&[0u8; 10]); // reserved
        mvhd_body.extend_from_slice(&unity_matrix());
        mvhd_body.extend_from_slice(&[0u8; 24]); // pre_defined
        let next_track_id: u32 = if has_audio { 3 } else { 2 };
        mvhd_body.extend_from_slice(&next_track_id.to_be_bytes());
        write_full_box(&mut moov_body, b"mvhd", 0, 0, &mvhd_body);

        // Video trak (track_id = 1)
        {
            let mut trak_body = Vec::new();
            let mut tkhd_body = Vec::with_capacity(80);
            tkhd_body.extend_from_slice(&0u32.to_be_bytes()); // creation
            tkhd_body.extend_from_slice(&0u32.to_be_bytes()); // modification
            tkhd_body.extend_from_slice(&1u32.to_be_bytes()); // track_id
            tkhd_body.extend_from_slice(&0u32.to_be_bytes()); // reserved
            tkhd_body
                .extend_from_slice(&(video_dur_ms.min(u64::from(u32::MAX)) as u32).to_be_bytes());
            tkhd_body.extend_from_slice(&[0u8; 8]); // reserved
            tkhd_body.extend_from_slice(&0u16.to_be_bytes()); // layer
            tkhd_body.extend_from_slice(&0u16.to_be_bytes()); // alternate_group
            tkhd_body.extend_from_slice(&0u16.to_be_bytes()); // volume (video = 0)
            tkhd_body.extend_from_slice(&0u16.to_be_bytes()); // reserved
            tkhd_body.extend_from_slice(&unity_matrix());
            tkhd_body.extend_from_slice(&(input.width << 16).to_be_bytes());
            tkhd_body.extend_from_slice(&(input.height << 16).to_be_bytes());
            write_full_box(&mut trak_body, b"tkhd", 0, 3, &tkhd_body);

            // mdia
            let mut mdia_body = Vec::new();
            let mut mdhd_body = Vec::with_capacity(20);
            mdhd_body.extend_from_slice(&0u32.to_be_bytes());
            mdhd_body.extend_from_slice(&0u32.to_be_bytes());
            mdhd_body.extend_from_slice(&1000u32.to_be_bytes());
            mdhd_body
                .extend_from_slice(&(video_dur_ms.min(u64::from(u32::MAX)) as u32).to_be_bytes());
            mdhd_body.extend_from_slice(&0x55C4u16.to_be_bytes()); // language "und"
            mdhd_body.extend_from_slice(&0u16.to_be_bytes());
            write_full_box(&mut mdia_body, b"mdhd", 0, 0, &mdhd_body);

            let mut hdlr_body = Vec::with_capacity(33);
            hdlr_body.extend_from_slice(&0u32.to_be_bytes());
            hdlr_body.extend_from_slice(b"vide");
            hdlr_body.extend_from_slice(&[0u8; 12]);
            hdlr_body.extend_from_slice(b"VideoHandler\0");
            write_full_box(&mut mdia_body, b"hdlr", 0, 0, &hdlr_body);

            let mut minf_body = Vec::new();
            write_full_box(&mut minf_body, b"vmhd", 0, 1, &[0u8; 8]);
            minf_body.extend_from_slice(&build_dinf());

            // stbl
            let mut stbl_body = Vec::new();
            // stsd -> avc1 -> avcC
            let mut avcc_box = Vec::with_capacity(8 + avcc_payload.len());
            write_box(&mut avcc_box, b"avcC", &avcc_payload);
            let mut avc1_body = Vec::with_capacity(78 + avcc_box.len());
            avc1_body.extend_from_slice(&[0u8; 6]); // reserved
            avc1_body.extend_from_slice(&1u16.to_be_bytes()); // data_ref_index
            avc1_body.extend_from_slice(&[0u8; 16]); // pre_defined + reserved
            avc1_body.extend_from_slice(&(input.width as u16).to_be_bytes());
            avc1_body.extend_from_slice(&(input.height as u16).to_be_bytes());
            avc1_body.extend_from_slice(&0x0048_0000u32.to_be_bytes()); // 72 dpi
            avc1_body.extend_from_slice(&0x0048_0000u32.to_be_bytes()); // 72 dpi
            avc1_body.extend_from_slice(&0u32.to_be_bytes()); // reserved
            avc1_body.extend_from_slice(&1u16.to_be_bytes()); // frame_count
            avc1_body.extend_from_slice(&[0u8; 32]); // compressorname
            avc1_body.extend_from_slice(&0x0018u16.to_be_bytes()); // depth = 24
            avc1_body.extend_from_slice(&(-1i16).to_be_bytes()); // pre_defined = -1
            avc1_body.extend_from_slice(&avcc_box);
            let mut avc1_box = Vec::with_capacity(8 + avc1_body.len());
            write_box(&mut avc1_box, b"avc1", &avc1_body);
            let mut stsd_body = Vec::with_capacity(4 + avc1_box.len());
            stsd_body.extend_from_slice(&1u32.to_be_bytes());
            stsd_body.extend_from_slice(&avc1_box);
            write_full_box(&mut stbl_body, b"stsd", 0, 0, &stsd_body);

            stbl_body.extend_from_slice(&rle_stts(&video_deltas));
            if !sync_samples.is_empty() {
                let mut stss_body = Vec::with_capacity(4 + sync_samples.len() * 4);
                stss_body.extend_from_slice(&(sync_samples.len() as u32).to_be_bytes());
                for &idx in &sync_samples {
                    stss_body.extend_from_slice(&idx.to_be_bytes());
                }
                write_full_box(&mut stbl_body, b"stss", 0, 0, &stss_body);
            }
            stbl_body.extend_from_slice(&build_stsc_single_chunk(video_sizes.len() as u32));
            stbl_body.extend_from_slice(&build_stsz(&video_sizes));
            stbl_body.extend_from_slice(&build_chunk_offset(video_offset, use_co64));
            write_box(&mut minf_body, b"stbl", &stbl_body);

            write_box(&mut mdia_body, b"minf", &minf_body);
            write_box(&mut trak_body, b"mdia", &mdia_body);
            write_box(&mut moov_body, b"trak", &trak_body);
        }

        // Audio trak (track_id = 2, 48 kHz Opus)
        if has_audio {
            let mut trak_body = Vec::new();
            let mut tkhd_body = Vec::with_capacity(80);
            tkhd_body.extend_from_slice(&0u32.to_be_bytes());
            tkhd_body.extend_from_slice(&0u32.to_be_bytes());
            tkhd_body.extend_from_slice(&2u32.to_be_bytes());
            tkhd_body.extend_from_slice(&0u32.to_be_bytes());
            let track_dur = audio_offset_ms
                .saturating_add(audio_dur_ms)
                .min(u64::from(u32::MAX)) as u32;
            tkhd_body.extend_from_slice(&track_dur.to_be_bytes());
            tkhd_body.extend_from_slice(&[0u8; 8]);
            tkhd_body.extend_from_slice(&0u16.to_be_bytes());
            tkhd_body.extend_from_slice(&1u16.to_be_bytes()); // alternate_group
            tkhd_body.extend_from_slice(&0x0100u16.to_be_bytes()); // volume 1.0
            tkhd_body.extend_from_slice(&0u16.to_be_bytes());
            tkhd_body.extend_from_slice(&unity_matrix());
            tkhd_body.extend_from_slice(&0u32.to_be_bytes());
            tkhd_body.extend_from_slice(&0u32.to_be_bytes());
            write_full_box(&mut trak_body, b"tkhd", 0, 3, &tkhd_body);

            if audio_offset_ms > 20 {
                let mut elst_body = Vec::with_capacity(4 + 24);
                elst_body.extend_from_slice(&2u32.to_be_bytes());
                // Empty edit for leading delay
                elst_body.extend_from_slice(
                    &(audio_offset_ms.min(u64::from(u32::MAX)) as u32).to_be_bytes(),
                );
                elst_body.extend_from_slice(&(-1i32).to_be_bytes());
                elst_body.extend_from_slice(&1u16.to_be_bytes());
                elst_body.extend_from_slice(&0u16.to_be_bytes());
                // Media edit
                elst_body.extend_from_slice(
                    &(audio_dur_ms.min(u64::from(u32::MAX)) as u32).to_be_bytes(),
                );
                elst_body.extend_from_slice(&0i32.to_be_bytes());
                elst_body.extend_from_slice(&1u16.to_be_bytes());
                elst_body.extend_from_slice(&0u16.to_be_bytes());
                let mut elst = Vec::with_capacity(12 + elst_body.len());
                write_full_box(&mut elst, b"elst", 0, 0, &elst_body);
                write_box(&mut trak_body, b"edts", &elst);
            }

            let mut mdia_body = Vec::new();
            let mut mdhd_body = Vec::with_capacity(20);
            mdhd_body.extend_from_slice(&0u32.to_be_bytes());
            mdhd_body.extend_from_slice(&0u32.to_be_bytes());
            mdhd_body.extend_from_slice(&OPUS_RATE.to_be_bytes());
            mdhd_body.extend_from_slice(
                &(audio_dur_samples.min(u64::from(u32::MAX)) as u32).to_be_bytes(),
            );
            mdhd_body.extend_from_slice(&0x55C4u16.to_be_bytes());
            mdhd_body.extend_from_slice(&0u16.to_be_bytes());
            write_full_box(&mut mdia_body, b"mdhd", 0, 0, &mdhd_body);

            let mut hdlr_body = Vec::with_capacity(33);
            hdlr_body.extend_from_slice(&0u32.to_be_bytes());
            hdlr_body.extend_from_slice(b"soun");
            hdlr_body.extend_from_slice(&[0u8; 12]);
            hdlr_body.extend_from_slice(b"SoundHandler\0");
            write_full_box(&mut mdia_body, b"hdlr", 0, 0, &hdlr_body);

            let mut minf_body = Vec::new();
            write_full_box(&mut minf_body, b"smhd", 0, 0, &[0u8; 4]);
            minf_body.extend_from_slice(&build_dinf());

            let mut stbl_body = Vec::new();
            let dops_payload = dops_box_payload(input.audio_channels);
            let mut dops_box = Vec::with_capacity(8 + dops_payload.len());
            write_box(&mut dops_box, b"dOps", &dops_payload);
            let mut opus_body = Vec::with_capacity(28 + dops_box.len());
            opus_body.extend_from_slice(&[0u8; 6]); // reserved
            opus_body.extend_from_slice(&1u16.to_be_bytes()); // data_ref_index
            opus_body.extend_from_slice(&[0u8; 8]); // reserved
            opus_body.extend_from_slice(&u16::from(input.audio_channels.clamp(1, 2)).to_be_bytes());
            opus_body.extend_from_slice(&16u16.to_be_bytes()); // sample_size
            opus_body.extend_from_slice(&0u16.to_be_bytes()); // pre_defined
            opus_body.extend_from_slice(&0u16.to_be_bytes()); // reserved
            opus_body.extend_from_slice(&(OPUS_RATE << 16).to_be_bytes());
            opus_body.extend_from_slice(&dops_box);
            let mut opus_box = Vec::with_capacity(8 + opus_body.len());
            write_box(&mut opus_box, b"Opus", &opus_body);
            let mut stsd_body = Vec::with_capacity(4 + opus_box.len());
            stsd_body.extend_from_slice(&1u32.to_be_bytes());
            stsd_body.extend_from_slice(&opus_box);
            write_full_box(&mut stbl_body, b"stsd", 0, 0, &stsd_body);

            stbl_body.extend_from_slice(&rle_stts(&audio_deltas));
            stbl_body.extend_from_slice(&build_stsc_single_chunk(audio_sizes.len() as u32));
            stbl_body.extend_from_slice(&build_stsz(&audio_sizes));
            stbl_body.extend_from_slice(&build_chunk_offset(audio_offset, use_co64));
            write_box(&mut minf_body, b"stbl", &stbl_body);

            write_box(&mut mdia_body, b"minf", &minf_body);
            write_box(&mut trak_body, b"mdia", &mdia_body);
            write_box(&mut moov_body, b"trak", &trak_body);
        }

        let mut moov = Vec::with_capacity(8 + moov_body.len());
        write_box(&mut moov, b"moov", &moov_body);
        moov
    };

    let moov_size = build_moov(0, 0).len() as u64;
    let video_offset = ftyp.len() as u64 + moov_size + mdat_header_len;
    let audio_offset = video_offset + video_payload.len() as u64;
    let moov = build_moov(video_offset, audio_offset);
    ensure!(
        moov.len() as u64 == moov_size,
        "MP4 moov size changed during offset patching"
    );

    let total_bytes = ftyp.len()
        + moov.len()
        + mdat_header_len as usize
        + video_payload.len()
        + audio_payload.len();
    let mut out = Vec::with_capacity(total_bytes);
    out.extend_from_slice(&ftyp);
    out.extend_from_slice(&moov);
    if mdat_large {
        out.extend_from_slice(&1u32.to_be_bytes());
        out.extend_from_slice(b"mdat");
        out.extend_from_slice(&(mdat_payload_len + 16).to_be_bytes());
    } else {
        out.extend_from_slice(&((mdat_payload_len + 8) as u32).to_be_bytes());
        out.extend_from_slice(b"mdat");
    }
    out.extend_from_slice(&video_payload);
    out.extend_from_slice(&audio_payload);
    Ok(out)
}

// ---------------------------------------------------------------------------
// Matroska / WebM muxer (VP8, VP9, AV1, H.265, H.264 + optional 48 kHz Opus)
// ---------------------------------------------------------------------------

const EBML: u32 = 0x1A45_DFA3;
const EBML_VERSION: u32 = 0x4286;
const EBML_READ_VERSION: u32 = 0x42F7;
const EBML_MAX_ID_LENGTH: u32 = 0x42F2;
const EBML_MAX_SIZE_LENGTH: u32 = 0x42F3;
const DOC_TYPE: u32 = 0x4282;
const DOC_TYPE_VERSION: u32 = 0x4287;
const DOC_TYPE_READ_VERSION: u32 = 0x4285;
const SEGMENT: u32 = 0x1853_8067;
const INFO: u32 = 0x1549_A966;
const TIMESTAMP_SCALE: u32 = 0x2A_D7B1;
const DURATION: u32 = 0x4489;
const MUXING_APP: u32 = 0x4D80;
const WRITING_APP: u32 = 0x5741;
const TRACKS: u32 = 0x1654_AE6B;
const TRACK_ENTRY: u32 = 0xAE;
const TRACK_NUMBER: u32 = 0xD7;
const TRACK_UID: u32 = 0x73C5;
const TRACK_TYPE: u32 = 0x83;
const FLAG_LACING: u32 = 0x9C;
const CODEC_ID: u32 = 0x86;
const CODEC_PRIVATE: u32 = 0x63A2;
const CODEC_DELAY: u32 = 0x56AA;
const SEEK_PRE_ROLL: u32 = 0x56BB;
const VIDEO: u32 = 0xE0;
const PIXEL_WIDTH: u32 = 0xB0;
const PIXEL_HEIGHT: u32 = 0xBA;
const AUDIO: u32 = 0xE1;
const SAMPLING_FREQUENCY: u32 = 0xB5;
const CHANNELS: u32 = 0x9F;
const CLUSTER: u32 = 0x1F43_B675;
const TIMESTAMP: u32 = 0xE7;
const SIMPLE_BLOCK: u32 = 0xA3;

const CLUSTER_MAX_MS: u64 = 28_000;
const CLUSTER_KEYFRAME_SPLIT_MS: u64 = 5_000;

struct MkvBlock {
    track: u8,
    time_ms: u64,
    keyframe: bool,
    data: Vec<u8>,
}

/// Muxes video (+ optional 48 kHz Opus audio) into `.webm` (VP8/VP9/AV1) or `.mkv` (H.265/H.264).
pub fn mux_matroska(input: &MuxInput<'_>) -> Result<Vec<u8>> {
    ensure!(!input.video.is_empty(), "cannot mux an empty video");
    ensure!(
        input.width > 0 && input.height > 0,
        "invalid video dimensions {}x{}",
        input.width,
        input.height
    );
    let doc_type: &[u8] = match input.codec {
        VideoCodec::Vp8 | VideoCodec::Vp9 | VideoCodec::Av1 => b"webm",
        VideoCodec::H264 | VideoCodec::H265 => b"matroska",
    };
    let (codec_id, codec_private): (&[u8], Option<Vec<u8>>) = match input.codec {
        VideoCodec::Vp8 => (b"V_VP8", None),
        VideoCodec::Vp9 => (b"V_VP9", None),
        VideoCodec::Av1 => {
            let av1c = input
                .video
                .iter()
                .find(|s| s.keyframe)
                .and_then(|s| build_av1c(&s.data))
                .or_else(|| input.extra_params.and_then(build_av1c));
            (b"V_AV1", av1c)
        }
        VideoCodec::H264 => {
            let (sps, pps) =
                find_h264_params(input).ok_or_else(|| anyhow::anyhow!("missing H.264 SPS/PPS"))?;
            (b"V_MPEG4/ISO/AVC", Some(build_avcc(sps, pps)?))
        }
        VideoCodec::H265 => {
            let (vps, sps, pps) = find_hevc_params(input)
                .ok_or_else(|| anyhow::anyhow!("missing H.265 VPS/SPS/PPS"))?;
            (b"V_MPEGH/ISO/HEVC", Some(build_hvcc(vps, sps, pps)?))
        }
    };

    let base_pts = input.video[0].pts_ms;
    let mut blocks: Vec<MkvBlock> = Vec::with_capacity(input.video.len() + input.audio.len());
    let mut duration_ms = 0u64;
    for sample in input.video {
        let time_ms = sample.pts_ms.saturating_sub(base_pts);
        duration_ms = duration_ms.max(time_ms.saturating_add(u64::from(sample.duration_ms.max(1))));
        let data = match input.codec {
            VideoCodec::H264 => annexb_to_length_prefixed(&sample.data, false),
            VideoCodec::H265 => annexb_to_length_prefixed(&sample.data, true),
            VideoCodec::Vp8 | VideoCodec::Vp9 | VideoCodec::Av1 => sample.data.clone(),
        };
        if data.is_empty() {
            continue;
        }
        blocks.push(MkvBlock {
            track: 1,
            time_ms,
            keyframe: sample.keyframe,
            data,
        });
    }
    ensure!(!blocks.is_empty(), "no muxable video frames");

    let mut has_audio = false;
    for pkt in input.audio {
        if pkt.data.is_empty() {
            continue;
        }
        has_audio = true;
        let time_ms = pkt.pts_ms.saturating_sub(base_pts);
        let pkt_ms = (u64::from(pkt.duration_samples.max(1)) * 1000) / u64::from(OPUS_RATE);
        duration_ms = duration_ms.max(time_ms.saturating_add(pkt_ms));
        blocks.push(MkvBlock {
            track: 2,
            time_ms,
            keyframe: true,
            data: pkt.data.clone(),
        });
    }
    // Stable sort preserves arrival order for same-millisecond packets.
    blocks.sort_by_key(|b| (b.time_ms, b.track));

    let mut header = Vec::new();
    ebml_uint(&mut header, EBML_VERSION, 1);
    ebml_uint(&mut header, EBML_READ_VERSION, 1);
    ebml_uint(&mut header, EBML_MAX_ID_LENGTH, 4);
    ebml_uint(&mut header, EBML_MAX_SIZE_LENGTH, 8);
    ebml_bytes(&mut header, DOC_TYPE, doc_type);
    ebml_uint(&mut header, DOC_TYPE_VERSION, 4);
    ebml_uint(&mut header, DOC_TYPE_READ_VERSION, 2);

    let mut info = Vec::new();
    ebml_uint(&mut info, TIMESTAMP_SCALE, 1_000_000);
    ebml_head(&mut info, DURATION, 8);
    info.extend_from_slice(&(duration_ms as f64).to_be_bytes());
    ebml_bytes(&mut info, MUXING_APP, b"Yapfast");
    ebml_bytes(&mut info, WRITING_APP, b"Yapfast");

    let mut video_el = Vec::new();
    ebml_uint(&mut video_el, PIXEL_WIDTH, u64::from(input.width));
    ebml_uint(&mut video_el, PIXEL_HEIGHT, u64::from(input.height));

    let mut vtrack = Vec::new();
    ebml_uint(&mut vtrack, TRACK_NUMBER, 1);
    ebml_uint(&mut vtrack, TRACK_UID, 1);
    ebml_uint(&mut vtrack, TRACK_TYPE, 1);
    ebml_uint(&mut vtrack, FLAG_LACING, 0);
    ebml_bytes(&mut vtrack, CODEC_ID, codec_id);
    if let Some(priv_data) = &codec_private {
        ebml_bytes(&mut vtrack, CODEC_PRIVATE, priv_data);
    }
    ebml_bytes(&mut vtrack, VIDEO, &video_el);

    let mut tracks = Vec::new();
    ebml_bytes(&mut tracks, TRACK_ENTRY, &vtrack);

    if has_audio {
        let ch = input.audio_channels.clamp(1, 2);
        let mut audio_el = Vec::new();
        ebml_head(&mut audio_el, SAMPLING_FREQUENCY, 8);
        audio_el.extend_from_slice(&f64::from(OPUS_RATE).to_be_bytes());
        ebml_uint(&mut audio_el, CHANNELS, u64::from(ch));

        let mut atrack = Vec::new();
        ebml_uint(&mut atrack, TRACK_NUMBER, 2);
        ebml_uint(&mut atrack, TRACK_UID, 2);
        ebml_uint(&mut atrack, TRACK_TYPE, 2);
        ebml_uint(&mut atrack, FLAG_LACING, 0);
        ebml_bytes(&mut atrack, CODEC_ID, b"A_OPUS");
        ebml_uint(&mut atrack, CODEC_DELAY, 6_500_000); // 312 samples @ 48kHz in ns
        ebml_uint(&mut atrack, SEEK_PRE_ROLL, 80_000_000); // 80ms in ns
        let head = opus_head_bytes(ch);
        ebml_bytes(&mut atrack, CODEC_PRIVATE, &head);
        ebml_bytes(&mut atrack, AUDIO, &audio_el);
        ebml_bytes(&mut tracks, TRACK_ENTRY, &atrack);
    }

    let mut clusters: Vec<&[MkvBlock]> = Vec::new();
    let mut rest = blocks.as_slice();
    while let Some(first) = rest.first() {
        let count = rest
            .iter()
            .enumerate()
            .skip(1)
            .find_map(|(idx, blk)| {
                let elapsed = blk.time_ms.saturating_sub(first.time_ms);
                let split = elapsed >= CLUSTER_MAX_MS
                    || (blk.track == 1 && blk.keyframe && elapsed >= CLUSTER_KEYFRAME_SPLIT_MS);
                split.then_some(idx)
            })
            .unwrap_or(rest.len());
        let (cluster, after) = rest.split_at(count);
        clusters.push(cluster);
        rest = after;
    }

    let block_len = |blk: &MkvBlock| 4 + blk.data.len() as u64;
    let cluster_size = |cluster: &[MkvBlock]| {
        ebml_element_size(TIMESTAMP, ebml_uint_size(cluster[0].time_ms))
            + cluster
                .iter()
                .map(|blk| ebml_element_size(SIMPLE_BLOCK, block_len(blk)))
                .sum::<u64>()
    };
    let segment_size = ebml_element_size(INFO, info.len() as u64)
        + ebml_element_size(TRACKS, tracks.len() as u64)
        + clusters
            .iter()
            .map(|c| ebml_element_size(CLUSTER, cluster_size(c)))
            .sum::<u64>();

    let mut out = Vec::with_capacity(
        (ebml_element_size(EBML, header.len() as u64) + segment_size + 16) as usize,
    );
    ebml_bytes(&mut out, EBML, &header);
    ebml_head(&mut out, SEGMENT, segment_size);
    ebml_bytes(&mut out, INFO, &info);
    ebml_bytes(&mut out, TRACKS, &tracks);
    for cluster in clusters {
        let start = cluster[0].time_ms;
        ebml_head(&mut out, CLUSTER, cluster_size(cluster));
        ebml_uint(&mut out, TIMESTAMP, start);
        for blk in cluster {
            ebml_head(&mut out, SIMPLE_BLOCK, block_len(blk));
            out.push(0x80 | blk.track);
            let rel = i16::try_from(blk.time_ms.saturating_sub(start)).unwrap_or(i16::MAX);
            out.extend_from_slice(&rel.to_be_bytes());
            out.push(if blk.keyframe { 0x80 } else { 0 });
            out.extend_from_slice(&blk.data);
        }
    }
    Ok(out)
}

fn ebml_id_size(id: u32) -> u64 {
    u64::from(4 - id.leading_zeros() / 8)
}

fn ebml_length_size(size: u64) -> u64 {
    (1..8)
        .find(|&bytes| size < (1 << (7 * bytes)) - 1)
        .unwrap_or(8)
}

fn ebml_element_size(id: u32, size: u64) -> u64 {
    ebml_id_size(id) + ebml_length_size(size) + size
}

fn ebml_uint_size(value: u64) -> u64 {
    u64::from((8 - value.leading_zeros() / 8).max(1))
}

fn ebml_head(out: &mut Vec<u8>, id: u32, size: u64) {
    out.extend_from_slice(&id.to_be_bytes()[4 - ebml_id_size(id) as usize..]);
    let length = ebml_length_size(size);
    let marked = size | (1 << (7 * length));
    out.extend_from_slice(&marked.to_be_bytes()[8 - length as usize..]);
}

fn ebml_bytes(out: &mut Vec<u8>, id: u32, contents: &[u8]) {
    ebml_head(out, id, contents.len() as u64);
    out.extend_from_slice(contents);
}

fn ebml_uint(out: &mut Vec<u8>, id: u32, value: u64) {
    let size = ebml_uint_size(value);
    ebml_head(out, id, size);
    out.extend_from_slice(&value.to_be_bytes()[8 - size as usize..]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn annexb_splits_three_and_four_byte_start_codes() {
        let stream = [
            0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1E, // 4-byte SPS
            0, 0, 1, 0x68, 0xCE, // 3-byte PPS
            0, 0, 0, 1, 0x65, 0x88, 0x99, // 4-byte IDR
        ];
        let nals = split_annexb_nals(&stream);
        assert_eq!(nals.len(), 3);
        assert_eq!(nals[0], &[0x67, 0x42, 0x00, 0x1E]);
        assert_eq!(nals[1], &[0x68, 0xCE]);
        assert_eq!(nals[2], &[0x65, 0x88, 0x99]);
    }

    #[test]
    fn mkv_h265_builds_valid_ebml_and_hvcc_headers() {
        // Synthetic VPS (32 -> 0x40), SPS (33 -> 0x42), PPS (34 -> 0x44), IDR (19 -> 0x26).
        let mut frame = Vec::new();
        frame.extend_from_slice(&[0, 0, 0, 1, 0x40, 0x01, 0x0C, 0x01]);
        frame.extend_from_slice(&[
            0, 0, 0, 1, 0x42, 0x01, 0x01, 0x01, 0x60, 0, 0, 0, 0x90, 0, 0, 0, 0, 0, 0x7B,
        ]);
        frame.extend_from_slice(&[0, 0, 0, 1, 0x44, 0x01, 0xC1, 0x73]);
        frame.extend_from_slice(&[0, 0, 0, 1, 0x26, 0x01, 0xAF, 0x01, 0x02]);
        let input = MuxInput {
            codec: VideoCodec::H265,
            width: 1280,
            height: 720,
            video: &[VideoSample {
                pts_ms: 0,
                duration_ms: 33,
                keyframe: true,
                data: frame,
            }],
            audio_channels: 2,
            audio: &[AudioSample {
                pts_ms: 0,
                duration_samples: 960,
                data: vec![0xFC, 0xFF, 0xFE],
            }],
            extra_params: None,
        };
        let (ext, bytes) = mux_for_codec(&input).unwrap();
        assert_eq!(ext, "mkv");
        assert_eq!(&bytes[..4], &[0x1A, 0x45, 0xDF, 0xA3]);
        assert!(bytes.windows(8).any(|w| w == b"matroska"));
        assert!(bytes.windows(16).any(|w| w == b"V_MPEGH/ISO/HEVC"));
        assert!(bytes.windows(6).any(|w| w == b"A_OPUS"));
        assert!(bytes.windows(8).any(|w| w == b"OpusHead"));
    }

    #[cfg(feature = "discord")]
    #[test]
    fn mp4_h264_with_opus_roundtrips_through_video_decoder() {
        use crate::encode::{Effort, Encoder};
        use crate::video::{Next, Video};
        use yapfast_discord::{opus, rtp::Codec};

        let (width, height) = (160u32, 96u32);
        let mut enc = Encoder::new(Codec::H264, width, height, 30, 400, Effort::Fastest, false)
            .expect("x264 encoder");
        let mut rgba = vec![0u8; (width * height * 4) as usize];
        let mut samples = Vec::new();
        for i in 0..6u64 {
            for px in rgba.chunks_exact_mut(4) {
                px[0] = (40 + i as u8 * 30).min(240);
                px[1] = 80;
                px[2] = 160;
                px[3] = 255;
            }
            if let Some(frame) = enc.encode(&rgba, i * 3000, i == 0).unwrap() {
                samples.push(VideoSample {
                    pts_ms: i * 33,
                    duration_ms: 33,
                    keyframe: frame.keyframe,
                    data: frame.data.to_vec(),
                });
            }
        }
        assert!(!samples.is_empty());

        let mut opus_enc = opus::Encoder::new(2, opus::Application::Audio, 64_000).unwrap();
        let pcm = vec![0.1f32; 960 * 2];
        let mut pkt_buf = [0u8; 4000];
        let mut audio = Vec::new();
        for i in 0..10u64 {
            let n = opus_enc.encode_float(&pcm, &mut pkt_buf).unwrap();
            audio.push(AudioSample {
                pts_ms: i * 20,
                duration_samples: 960,
                data: pkt_buf[..n].to_vec(),
            });
        }

        let (ext, mp4) = mux_for_codec(&MuxInput {
            codec: VideoCodec::H264,
            width,
            height,
            video: &samples,
            audio_channels: 2,
            audio: &audio,
            extra_params: None,
        })
        .unwrap();
        assert_eq!(ext, "mp4");
        assert_eq!(&mp4[4..8], b"ftyp");

        let mut decoded = Video::open(std::io::Cursor::new(mp4), true).expect("open muxed mp4");
        assert_eq!((decoded.width, decoded.height), (width, height));
        assert_eq!(decoded.sound, Some((48_000, 2)));
        let mut pictures = 0usize;
        let mut sounds = 0usize;
        let mut out_rgba = vec![0u8; (width * height * 4) as usize];
        loop {
            match decoded.decode().unwrap() {
                Next::Picture(_) => {
                    decoded.picture(&mut out_rgba, width, height).unwrap();
                    pictures += 1;
                }
                Next::Sound(_) => {
                    if !decoded.sound().samples.is_empty() {
                        sounds += 1;
                    }
                }
                Next::End => break,
            }
        }
        assert!(
            pictures >= 3,
            "decoded {pictures} video pictures from muxed MP4"
        );
        assert!(
            sounds >= 1,
            "decoded {sounds} Opus audio packets from muxed MP4"
        );
    }

    #[cfg(feature = "discord")]
    #[test]
    fn webm_vp8_with_opus_roundtrips_through_video_decoder() {
        use crate::encode::{Effort, Encoder};
        use crate::video::{Next, Video};
        use yapfast_discord::{opus, rtp::Codec};

        let (width, height) = (128u32, 96u32);
        let mut enc = Encoder::new(Codec::Vp8, width, height, 30, 300, Effort::Light, false)
            .expect("libvpx encoder");
        let rgba = vec![120u8; (width * height * 4) as usize];
        let mut samples = Vec::new();
        for i in 0..4u64 {
            if let Some(frame) = enc.encode(&rgba, i * 3000, i == 0).unwrap() {
                samples.push(VideoSample {
                    pts_ms: i * 33,
                    duration_ms: 33,
                    keyframe: frame.keyframe,
                    data: frame.data.to_vec(),
                });
            }
        }
        let mut opus_enc = opus::Encoder::new(2, opus::Application::Audio, 64_000).unwrap();
        let pcm = vec![0.05f32; 960 * 2];
        let mut pkt_buf = [0u8; 4000];
        let n = opus_enc.encode_float(&pcm, &mut pkt_buf).unwrap();
        let (ext, webm) = mux_for_codec(&MuxInput {
            codec: VideoCodec::Vp8,
            width,
            height,
            video: &samples,
            audio_channels: 2,
            audio: &[AudioSample {
                pts_ms: 0,
                duration_samples: 960,
                data: pkt_buf[..n].to_vec(),
            }],
            extra_params: None,
        })
        .unwrap();
        assert_eq!(ext, "webm");
        let mut decoded = Video::open(std::io::Cursor::new(webm), true).expect("open muxed webm");
        assert_eq!((decoded.width, decoded.height), (width, height));
        let mut pictures = 0usize;
        while let Ok(next) = decoded.decode() {
            match next {
                Next::Picture(_) => pictures += 1,
                Next::Sound(_) => {}
                Next::End => break,
            }
        }
        assert!(
            pictures >= 2,
            "decoded {pictures} VP8 pictures from muxed WebM"
        );
    }

    #[cfg(feature = "discord")]
    fn parse_ebml_vint(data: &[u8], pos: usize, mask_len: bool) -> Option<(u64, usize)> {
        let first = *data.get(pos)?;
        let len = (first.leading_zeros() as usize) + 1;
        if len > 8 || pos + len > data.len() {
            return None;
        }
        let mut val = if mask_len {
            u64::from(first & (0xFFu8.checked_shr(len as u32).unwrap_or(0)))
        } else {
            u64::from(first)
        };
        for &b in &data[pos + 1..pos + len] {
            val = (val << 8) | u64::from(b);
        }
        Some((val, len))
    }

    #[cfg(feature = "discord")]
    fn extract_mkv_hevc_and_opus(bytes: &[u8]) -> (Vec<u8>, u32, u32, Vec<Vec<u8>>, Vec<Vec<u8>>) {
        let mut pos = 0usize;
        let (hdr_id, hdr_len) = parse_ebml_vint(bytes, pos, false).expect("EBML header");
        assert_eq!(hdr_id, 0x1A45_DFA3);
        pos += hdr_len;
        let (hdr_sz, hdr_sz_len) = parse_ebml_vint(bytes, pos, true).expect("EBML size");
        pos += hdr_sz_len + hdr_sz as usize;
        let (seg_id, seg_len) = parse_ebml_vint(bytes, pos, false).expect("Segment id");
        assert_eq!(seg_id, 0x1853_8067);
        pos += seg_len;
        let (seg_sz, seg_sz_len) = parse_ebml_vint(bytes, pos, true).expect("Segment size");
        pos += seg_sz_len;
        let seg_end = (pos + seg_sz as usize).min(bytes.len());

        let mut hvcc = Vec::new();
        let mut width = 0u32;
        let mut height = 0u32;
        let mut video_track = 0u64;
        let mut audio_track = 0u64;
        let mut video_blocks = Vec::new();
        let mut audio_blocks = Vec::new();

        while pos < seg_end {
            let Some((id, id_len)) = parse_ebml_vint(bytes, pos, false) else {
                break;
            };
            pos += id_len;
            let Some((sz, sz_len)) = parse_ebml_vint(bytes, pos, true) else {
                break;
            };
            pos += sz_len;
            let elem_end = (pos + sz as usize).min(seg_end);
            match id {
                0x1654_AE6B => {
                    // Tracks
                    let mut tp = pos;
                    while tp < elem_end {
                        let (eid, elen) = parse_ebml_vint(bytes, tp, false).unwrap();
                        tp += elen;
                        let (esz, esz_len) = parse_ebml_vint(bytes, tp, true).unwrap();
                        tp += esz_len;
                        let te_end = (tp + esz as usize).min(elem_end);
                        if eid == 0xAE {
                            let mut ep = tp;
                            let mut track_no = 0u64;
                            let mut codec_id = String::new();
                            let mut priv_data = Vec::new();
                            while ep < te_end {
                                let (fid, flen) = parse_ebml_vint(bytes, ep, false).unwrap();
                                ep += flen;
                                let (fsz, fsz_len) = parse_ebml_vint(bytes, ep, true).unwrap();
                                ep += fsz_len;
                                let fslice = &bytes[ep..(ep + fsz as usize).min(te_end)];
                                match fid {
                                    0xD7 => {
                                        track_no = fslice
                                            .iter()
                                            .fold(0u64, |acc, &b| (acc << 8) | u64::from(b));
                                    }
                                    0x86 => codec_id = String::from_utf8_lossy(fslice).into_owned(),
                                    0x63A2 => priv_data = fslice.to_vec(),
                                    0xE0 => {
                                        let mut vp = 0usize;
                                        while vp < fslice.len() {
                                            let (vid, vlen) =
                                                parse_ebml_vint(fslice, vp, false).unwrap();
                                            vp += vlen;
                                            let (vsz, vsz_len) =
                                                parse_ebml_vint(fslice, vp, true).unwrap();
                                            vp += vsz_len;
                                            let vslice =
                                                &fslice[vp..(vp + vsz as usize).min(fslice.len())];
                                            let val = vslice
                                                .iter()
                                                .fold(0u32, |acc, &b| (acc << 8) | u32::from(b));
                                            if vid == 0xB0 {
                                                width = val;
                                            } else if vid == 0xBA {
                                                height = val;
                                            }
                                            vp += vsz as usize;
                                        }
                                    }
                                    _ => {}
                                }
                                ep += fsz as usize;
                            }
                            if codec_id == "V_MPEGH/ISO/HEVC" {
                                video_track = track_no;
                                hvcc = priv_data;
                            } else if codec_id == "A_OPUS" {
                                audio_track = track_no;
                            }
                        }
                        tp = te_end;
                    }
                }
                0x1F43_B675 => {
                    // Cluster
                    let mut cp = pos;
                    while cp < elem_end {
                        let (cid, clen) = parse_ebml_vint(bytes, cp, false).unwrap();
                        cp += clen;
                        let (csz, csz_len) = parse_ebml_vint(bytes, cp, true).unwrap();
                        cp += csz_len;
                        let cend = (cp + csz as usize).min(elem_end);
                        if cid == 0xA3 {
                            let (trk, tlen) = parse_ebml_vint(bytes, cp, true).unwrap();
                            let payload = &bytes[cp + tlen + 3..cend];
                            if trk == video_track {
                                video_blocks.push(payload.to_vec());
                            } else if trk == audio_track {
                                audio_blocks.push(payload.to_vec());
                            }
                        }
                        cp = cend;
                    }
                }
                _ => {}
            }
            pos = elem_end;
        }
        (hvcc, width, height, video_blocks, audio_blocks)
    }

    #[cfg(feature = "discord")]
    #[test]
    fn mp4_h264_static_gap_and_opus_silence_roundtrips_through_video_decoder() {
        use crate::encode::{Effort, Encoder};
        use crate::video::{Next, Video};
        use yapfast_discord::{opus, rtp::Codec};

        let (width, height) = (160u32, 96u32);
        let mut enc = Encoder::new(Codec::H264, width, height, 30, 400, Effort::Fastest, false)
            .expect("x264 encoder");
        let mut samples = Vec::new();
        for (idx, (pts_ms, luma)) in [(0u64, 40u8), (4_000, 140), (4_033, 220)]
            .into_iter()
            .enumerate()
        {
            let mut rgba = vec![0u8; (width * height * 4) as usize];
            for px in rgba.chunks_exact_mut(4) {
                px[0] = luma;
                px[1] = luma;
                px[2] = luma;
                px[3] = 255;
            }
            if let Some(frame) = enc.encode(&rgba, pts_ms * 90, idx == 0).unwrap() {
                samples.push(VideoSample {
                    pts_ms,
                    duration_ms: 33,
                    keyframe: frame.keyframe,
                    data: frame.data.to_vec(),
                });
            }
        }
        assert_eq!(samples.len(), 3);
        let mut opus_enc = opus::Encoder::new(2, opus::Application::Audio, 64_000).unwrap();
        let pcm = vec![0.1f32; 960 * 2];
        let mut pkt_buf = [0u8; 4000];
        let n = opus_enc.encode_float(&pcm, &mut pkt_buf).unwrap();
        let audio = vec![
            AudioSample {
                pts_ms: 0,
                duration_samples: 960,
                data: pkt_buf[..n].to_vec(),
            },
            AudioSample {
                pts_ms: 500,
                duration_samples: 960,
                data: pkt_buf[..n].to_vec(),
            },
        ];

        let (ext, mp4) = mux_for_codec(&MuxInput {
            codec: VideoCodec::H264,
            width,
            height,
            video: &samples,
            audio_channels: 2,
            audio: &audio,
            extra_params: None,
        })
        .unwrap();
        assert_eq!(ext, "mp4");
        let mut decoded = Video::open(std::io::Cursor::new(mp4), true).expect("open gap mp4");
        assert_eq!((decoded.width, decoded.height), (width, height));
        assert_eq!(decoded.sound, Some((48_000, 2)));
        let mut out_rgba = vec![0u8; (width * height * 4) as usize];
        let mut lumas = Vec::new();
        let mut sound_samples = 0usize;
        while let Ok(next) = decoded.decode() {
            match next {
                Next::Picture(_) => {
                    decoded.picture(&mut out_rgba, width, height).unwrap();
                    lumas.push(out_rgba[0]);
                }
                Next::Sound(_) => {
                    sound_samples += decoded.sound().samples.len();
                }
                Next::End => break,
            }
        }
        assert!(lumas.len() >= 3, "decoded {lumas:?}");
        assert!(lumas.first().unwrap().abs_diff(*lumas.last().unwrap()) > 100);
        // 500ms gap filled with DTX silence packets must exceed two 20ms packets.
        assert!(
            sound_samples > 960 * 2 * 10,
            "sound_samples={sound_samples}"
        );
    }

    #[cfg(feature = "discord")]
    #[test]
    fn mkv_h265_with_opus_roundtrips_through_hevc_decoder() {
        use crate::decode::Decoder;
        use crate::encode::{Effort, Encoder};
        use yapfast_discord::{opus, rtp::Codec};

        let (width, height) = (320u32, 180u32);
        let Ok(mut enc) = Encoder::new(Codec::H265, width, height, 30, 600, Effort::Light, true)
        else {
            eprintln!("skipping HEVC MKV roundtrip: no hardware H.265 encoder on this host");
            return;
        };
        let mut samples = Vec::new();
        for (i, shade) in [32u8, 120, 220, 64, 180, 240].into_iter().enumerate() {
            let mut rgba = vec![0u8; (width * height * 4) as usize];
            for px in rgba.chunks_exact_mut(4) {
                px[0] = shade;
                px[1] = shade;
                px[2] = shade;
                px[3] = 255;
            }
            if let Some(frame) = enc.encode(&rgba, i as u64 * 3_000, i == 0).unwrap() {
                samples.push(VideoSample {
                    pts_ms: i as u64 * 33,
                    duration_ms: 33,
                    keyframe: frame.keyframe,
                    data: frame.data.to_vec(),
                });
            }
        }
        assert!(samples.len() >= 3);
        let mut opus_enc = opus::Encoder::new(2, opus::Application::Audio, 64_000).unwrap();
        let pcm = vec![0.1f32; 960 * 2];
        let mut pkt_buf = [0u8; 4000];
        let n = opus_enc.encode_float(&pcm, &mut pkt_buf).unwrap();
        let audio = vec![AudioSample {
            pts_ms: 0,
            duration_samples: 960,
            data: pkt_buf[..n].to_vec(),
        }];

        let (ext, mkv) = mux_for_codec(&MuxInput {
            codec: VideoCodec::H265,
            width,
            height,
            video: &samples,
            audio_channels: 2,
            audio: &audio,
            extra_params: None,
        })
        .unwrap();
        assert_eq!(ext, "mkv");
        let (hvcc, parsed_w, parsed_h, video_blocks, audio_blocks) =
            extract_mkv_hevc_and_opus(&mkv);
        assert_eq!((parsed_w, parsed_h), (width, height));
        assert!(hvcc.len() > 23 && hvcc[0] == 1);
        assert!(!audio_blocks.is_empty());

        // Rebuild Annex-B parameter prefix from hvcC arrays and decode every block.
        let mut params = Vec::new();
        let num_arrays = hvcc[22] as usize;
        let mut hp = 23usize;
        for _ in 0..num_arrays {
            let num_nals = u16::from_be_bytes([hvcc[hp + 1], hvcc[hp + 2]]) as usize;
            hp += 3;
            for _ in 0..num_nals {
                let len = u16::from_be_bytes([hvcc[hp], hvcc[hp + 1]]) as usize;
                hp += 2;
                params.extend_from_slice(&[0, 0, 0, 1]);
                params.extend_from_slice(&hvcc[hp..hp + len]);
                hp += len;
            }
        }

        let mut decoder = Decoder::new(Codec::H265).expect("HEVC decoder");
        let mut lumas = Vec::new();
        for (idx, block) in video_blocks.iter().enumerate() {
            let mut annexb = Vec::new();
            if idx == 0 {
                annexb.extend_from_slice(&params);
            }
            let mut bp = 0usize;
            while bp + 4 <= block.len() {
                let nlen = u32::from_be_bytes(block[bp..bp + 4].try_into().unwrap()) as usize;
                bp += 4;
                assert!(bp + nlen <= block.len());
                annexb.extend_from_slice(&[0, 0, 0, 1]);
                annexb.extend_from_slice(&block[bp..bp + nlen]);
                bp += nlen;
            }
            if let Some(pic) = decoder.decode(&annexb).expect("decode HEVC block") {
                assert_eq!((pic.width, pic.height), (width, height));
                lumas.push(pic.i420().y[0]);
            }
        }
        assert!(lumas.len() >= 3, "decoded HEVC lumas={lumas:?}");
        assert!(lumas.iter().max().unwrap() - lumas.iter().min().unwrap() > 80);

        let mut opus_dec = opus::Decoder::new(2).unwrap();
        let mut out_pcm = vec![0i16; 960 * 2];
        let decoded_samples = opus_dec
            .decode(&audio_blocks[0], &mut out_pcm, false)
            .unwrap();
        assert!(decoded_samples > 0);
    }

    #[cfg(feature = "discord")]
    #[test]
    fn webm_av1_with_opus_roundtrips_through_video_decoder() {
        use crate::encode::{Effort, Encoder};
        use crate::video::{Next, Video};
        use yapfast_discord::{opus, rtp::Codec};

        let (width, height) = (320u32, 180u32);
        let Ok(mut enc) = Encoder::new(Codec::Av1, width, height, 30, 600, Effort::Light, true)
        else {
            eprintln!("skipping AV1 WebM roundtrip: no hardware AV1 encoder on this host");
            return;
        };
        let mut samples = Vec::new();
        for (i, shade) in [32u8, 128, 224, 64, 192, 240].into_iter().enumerate() {
            let mut rgba = vec![0u8; (width * height * 4) as usize];
            for px in rgba.chunks_exact_mut(4) {
                px[0] = shade;
                px[1] = shade;
                px[2] = shade;
                px[3] = 255;
            }
            if let Some(frame) = enc.encode(&rgba, i as u64 * 3_000, i == 0).unwrap() {
                samples.push(VideoSample {
                    pts_ms: i as u64 * 33,
                    duration_ms: 33,
                    keyframe: frame.keyframe,
                    data: frame.data.to_vec(),
                });
            }
        }
        assert!(samples.len() >= 3);
        let mut opus_enc = opus::Encoder::new(2, opus::Application::Audio, 64_000).unwrap();
        let pcm = vec![0.1f32; 960 * 2];
        let mut pkt_buf = [0u8; 4000];
        let n = opus_enc.encode_float(&pcm, &mut pkt_buf).unwrap();

        let (ext, webm) = mux_for_codec(&MuxInput {
            codec: VideoCodec::Av1,
            width,
            height,
            video: &samples,
            audio_channels: 2,
            audio: &[AudioSample {
                pts_ms: 0,
                duration_samples: 960,
                data: pkt_buf[..n].to_vec(),
            }],
            extra_params: None,
        })
        .unwrap();
        assert_eq!(ext, "webm");
        assert!(webm.windows(5).any(|w| w == b"V_AV1"));
        let mut decoded = Video::open(std::io::Cursor::new(webm), true).expect("open AV1 webm");
        assert_eq!((decoded.width, decoded.height), (width, height));
        assert_eq!(decoded.sound, Some((48_000, 2)));
        let mut out_rgba = vec![0u8; (width * height * 4) as usize];
        let mut lumas = Vec::new();
        while let Ok(next) = decoded.decode() {
            match next {
                Next::Picture(_) => {
                    decoded.picture(&mut out_rgba, width, height).unwrap();
                    lumas.push(out_rgba[0]);
                }
                Next::Sound(_) => {}
                Next::End => break,
            }
        }
        assert!(lumas.len() >= 3, "decoded AV1 lumas={lumas:?}");
        assert!(lumas.iter().max().unwrap() - lumas.iter().min().unwrap() > 80);
    }
}
