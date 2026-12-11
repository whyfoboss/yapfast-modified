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

fn build_hvcc(vps: &[u8], sps: &[u8], pps: &[u8]) -> Result<Vec<u8>> {
    ensure!(
        vps.len() <= usize::from(u16::MAX)
            && sps.len() <= usize::from(u16::MAX)
            && pps.len() <= usize::from(u16::MAX),
        "HEVC parameter set exceeds 64 KiB"
    );
    // Extract profile_tier_level(1, max_sub_layers_minus1) from SPS RBSP (starts at byte 3).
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
    let mut out = Vec::with_capacity(23 + 3 * 5 + vps.len() + sps.len() + pps.len());
    out.push(1); // configurationVersion
    out.push(ptl_head); // general_profile_space(2) | tier(1) | profile_idc(5)
    out.extend_from_slice(&compat);
    out.extend_from_slice(&constraint);
    out.push(level);
    out.extend_from_slice(&[0xF0, 0x00]); // min_spatial_segmentation_idc = 0
    out.push(0xFC); // parallelismType = 0
    out.push(0xFD); // chromaFormat = 1 (4:2:0)
    out.push(0xF8); // bitDepthLumaMinus8 = 0
    out.push(0xF8); // bitDepthChromaMinus8 = 0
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
                diff.clamp(1, 2000) as u32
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

    let has_audio = !input.audio.is_empty();
    let mut audio_payload = Vec::new();
    let mut audio_sizes = Vec::with_capacity(input.audio.len());
    let mut audio_deltas = Vec::with_capacity(input.audio.len());
    for pkt in input.audio {
        if pkt.data.is_empty() {
            continue;
        }
        audio_sizes.push(u32::try_from(pkt.data.len())?);
        audio_payload.extend_from_slice(&pkt.data);
        audio_deltas.push(pkt.duration_samples.max(1));
    }
    let has_audio = has_audio && !audio_sizes.is_empty();
    let audio_dur_samples: u64 = audio_deltas.iter().map(|&d| u64::from(d)).sum();
    let audio_dur_ms = (audio_dur_samples * 1000) / u64::from(OPUS_RATE);
    let audio_offset_ms = if has_audio {
        input.audio[0].pts_ms.saturating_sub(base_pts)
    } else {
        0
    };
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
        VideoCodec::Av1 => (b"V_AV1", None),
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
}
