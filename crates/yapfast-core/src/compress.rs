//! Auto-compression for oversized image and video attachments (e.g. > 10 MB /
//! server upload limit), using Yapfast's built-in `image`, `video`, `encode`
//! (NVENC/AMF hardware first, CPU `x264` fallback), `opus`, and `mux` stack.
//!
//! Files already `<= limit` bypass this module completely.

use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
};

use anyhow::{Context, Result, ensure};
use image::{DynamicImage, GenericImageView, ImageReader, RgbImage, codecs::jpeg::JpegEncoder};

/// User preference for handling oversized image/video attachments.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompressionMode {
    #[default]
    Ask,
    Auto,
    Off,
}

impl CompressionMode {
    pub const ALL: [Self; 3] = [Self::Ask, Self::Auto, Self::Off];

    pub const fn to_index(self) -> i32 {
        match self {
            Self::Ask => 0,
            Self::Auto => 1,
            Self::Off => 2,
        }
    }

    pub const fn from_index(index: i32) -> Self {
        match index {
            1 => Self::Auto,
            2 => Self::Off,
            _ => Self::Ask,
        }
    }
}

/// Kind of oversized attachment Yapfast can compress locally.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaKind {
    Image,
    Video,
}

/// Shared progress (`0..=100`) and cooperative cancel handle for one job.
#[derive(Clone, Default)]
pub struct CompressControl {
    progress: Arc<AtomicU32>,
    cancel: Arc<AtomicBool>,
}

impl CompressControl {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn progress_pct(&self) -> u32 {
        self.progress.load(Ordering::Relaxed).min(100)
    }

    pub fn set_progress(&self, pct: u32) {
        self.progress.store(pct.min(100), Ordering::Relaxed);
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Release);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Acquire)
    }
}

/// Sentinel error returned when the user cancels an in-flight compression.
#[derive(Debug)]
pub struct Cancelled;

impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("compression cancelled")
    }
}

impl std::error::Error for Cancelled {}

pub fn is_cancelled(error: &anyhow::Error) -> bool {
    error.downcast_ref::<Cancelled>().is_some()
}

/// Output of a completed local compression job.
#[derive(Clone, Debug)]
pub struct CompressedFile {
    pub path: PathBuf,
    pub original_bytes: u64,
    pub compressed_bytes: u64,
    pub kind: MediaKind,
    pub engine: String,
}

/// Target byte budget (~95% of `limit`, e.g. ~9.5 MB for a 10 MB limit) leaving
/// safe headroom for multipart upload boundaries and VBR rate-control variance.
pub fn target_bytes_for_limit(limit: u64) -> u64 {
    let ninety_five = ((limit as f64) * 0.95) as u64;
    ninety_five
        .min(limit.saturating_sub(64 * 1024))
        .max(limit / 2)
}

/// Classifies `path` as a compressible image or video (extension first, then header sniff).
pub fn detect_kind(path: &Path) -> Option<MediaKind> {
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        match ext.to_ascii_lowercase().as_str() {
            "png" | "jpg" | "jpeg" | "webp" => return Some(MediaKind::Image),
            #[cfg(feature = "discord")]
            "mp4" | "mov" | "m4v" | "webm" | "mkv" => return Some(MediaKind::Video),
            _ => {}
        }
    }
    let mut header = [0u8; 32];
    let mut file = File::open(path).ok()?;
    let read = file.read(&mut header).ok()?;
    let head = &header[..read];
    #[cfg(feature = "discord")]
    if crate::video::is_video(head) {
        return Some(MediaKind::Video);
    }
    match image::guess_format(head).ok()? {
        image::ImageFormat::Png | image::ImageFormat::Jpeg | image::ImageFormat::WebP => {
            Some(MediaKind::Image)
        }
        _ => None,
    }
}

/// Returns whether `path` exceeds `limit` and is a supported image or video.
pub fn needs_compression(path: &Path, limit: u64) -> Option<(MediaKind, u64)> {
    let size = std::fs::metadata(path)
        .ok()
        .filter(std::fs::Metadata::is_file)?
        .len();
    if size <= limit {
        return None;
    }
    let kind = detect_kind(path)?;
    Some((kind, size))
}

/// Compresses `path` to fit safely under `limit` bytes, writing the result into `output_dir`.
pub fn compress_to_limit(
    path: &Path,
    limit: u64,
    output_dir: &Path,
    control: &CompressControl,
) -> Result<CompressedFile> {
    ensure!(limit >= 256 * 1024, "upload limit is too small to compress");
    let original_bytes = std::fs::metadata(path)
        .with_context(|| format!("could not inspect {}", path.display()))?
        .len();
    let kind = detect_kind(path).ok_or_else(|| anyhow::anyhow!("unsupported media file"))?;
    let target = target_bytes_for_limit(limit);
    std::fs::create_dir_all(output_dir).context("could not create compression directory")?;
    match kind {
        MediaKind::Image => {
            compress_image(path, original_bytes, limit, target, output_dir, control)
        }
        MediaKind::Video => {
            #[cfg(feature = "discord")]
            {
                compress_video(path, original_bytes, limit, target, output_dir, control)
            }
            #[cfg(not(feature = "discord"))]
            {
                let _ = (target, output_dir, control);
                anyhow::bail!("video compression requires the discord feature")
            }
        }
    }
}

fn check_cancelled(control: &CompressControl) -> Result<()> {
    if control.is_cancelled() {
        return Err(anyhow::Error::new(Cancelled));
    }
    Ok(())
}

fn unique_output_path(output_dir: &Path, source: &Path, ext: &str) -> PathBuf {
    let stem = source
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("compressed");
    let clean_stem: String = stem
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ' ') {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    output_dir.join(format!("{clean_stem}_compressed_{stamp}.{ext}"))
}

fn flatten_to_rgb(img: &DynamicImage) -> RgbImage {
    let (w, h) = img.dimensions();
    let rgba = img.to_rgba8();
    let mut rgb = RgbImage::new(w, h);
    for (src, dst) in rgba.pixels().zip(rgb.pixels_mut()) {
        let [r, g, b, a] = src.0;
        if a == 255 {
            *dst = image::Rgb([r, g, b]);
        } else {
            let alpha = u16::from(a);
            let inv = 255 - alpha;
            // Flatten transparency against a clean dark-neutral backdrop matching Discord.
            let mix = |ch: u8, bg: u16| -> u8 { ((u16::from(ch) * alpha + bg * inv) / 255) as u8 };
            *dst = image::Rgb([mix(r, 0x2b), mix(g, 0x2d), mix(b, 0x31)]);
        }
    }
    rgb
}

fn encode_jpeg(rgb: &RgbImage, quality: u8) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut enc = JpegEncoder::new_with_quality(&mut out, quality);
    enc.encode(
        rgb.as_raw(),
        rgb.width(),
        rgb.height(),
        image::ExtendedColorType::Rgb8,
    )
    .context("JPEG encode failed")?;
    Ok(out)
}

fn compress_image(
    path: &Path,
    original_bytes: u64,
    limit: u64,
    target: u64,
    output_dir: &Path,
    control: &CompressControl,
) -> Result<CompressedFile> {
    control.set_progress(5);
    check_cancelled(control)?;
    let decoded = ImageReader::open(path)
        .context("could not open image")?
        .with_guessed_format()
        .context("could not detect image format")?
        .decode()
        .context("could not decode image")?;
    control.set_progress(25);
    check_cancelled(control)?;

    let mut best: Option<Vec<u8>> = None;
    let base_rgb = flatten_to_rgb(&decoded);

    // Pass 1: try JPEG quality ladder at original resolution.
    for (step, &q) in [88u8, 80, 72, 64, 55].iter().enumerate() {
        check_cancelled(control)?;
        let encoded = encode_jpeg(&base_rgb, q)?;
        control.set_progress(30 + (step as u32 + 1) * 7);
        if (encoded.len() as u64) <= target {
            best = Some(encoded);
            break;
        }
        if best.as_ref().is_none_or(|b| encoded.len() < b.len()) {
            best = Some(encoded);
        }
    }

    // Pass 2: progressively downscale if original dimensions still exceed target.
    if best.as_ref().is_none_or(|b| (b.len() as u64) > target) {
        let (orig_w, orig_h) = decoded.dimensions();
        let longest = orig_w.max(orig_h);
        let max_sides = [3840u32, 2560, 1920, 1440, 1080, 800, 640];
        for (i, &max_side) in max_sides.iter().enumerate() {
            if longest <= max_side {
                continue;
            }
            check_cancelled(control)?;
            let resized = decoded.resize(max_side, max_side, image::imageops::FilterType::Triangle);
            let rgb = flatten_to_rgb(&resized);
            let mut fit_found = false;
            for &q in &[82u8, 72, 60, 48] {
                check_cancelled(control)?;
                let encoded = encode_jpeg(&rgb, q)?;
                if best.as_ref().is_none_or(|b| encoded.len() < b.len()) {
                    best = Some(encoded.clone());
                }
                if (encoded.len() as u64) <= target {
                    best = Some(encoded);
                    fit_found = true;
                    break;
                }
            }
            control.set_progress((65 + ((i + 1) * 30 / max_sides.len()) as u32).min(95));
            if fit_found {
                break;
            }
        }
    }

    let bytes = best.ok_or_else(|| anyhow::anyhow!("could not compress image"))?;
    ensure!(
        (bytes.len() as u64) <= limit,
        "compressed image ({} bytes) still exceeds upload limit ({limit} bytes)",
        bytes.len()
    );
    let out_path = unique_output_path(output_dir, path, "jpg");
    std::fs::write(&out_path, &bytes).context("could not write compressed image")?;
    control.set_progress(100);
    Ok(CompressedFile {
        path: out_path,
        original_bytes,
        compressed_bytes: bytes.len() as u64,
        kind: MediaKind::Image,
        engine: "jpeg".into(),
    })
}

/// Bitrate & dimension plan for transcoding a video to fit inside `target_bytes`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoPlan {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub video_kbps: u32,
    pub audio_kbps: u32,
}

fn even_dim(v: u32) -> u32 {
    (v & !1).max(2)
}

/// Computes target resolution, fps, and bitrates for compressing a video of
/// `src_w x src_h` and `duration_ms` to fit inside `target_bytes`.
pub fn plan_video_encode(
    src_w: u32,
    src_h: u32,
    duration_ms: u64,
    has_sound: bool,
    target_bytes: u64,
) -> VideoPlan {
    let dur_s = (duration_ms.max(1_000) as f64) / 1000.0;
    // Reserve ~6% for MP4 container overhead and VBR variance.
    let usable_bits = (target_bytes as f64) * 8.0 * 0.94;
    let total_kbps = (usable_bits / dur_s / 1000.0).max(120.0);
    let audio_kbps = if !has_sound {
        0
    } else if total_kbps >= 800.0 {
        96
    } else if total_kbps >= 350.0 {
        64
    } else {
        48
    };
    let video_kbps = ((total_kbps as u32).saturating_sub(audio_kbps)).clamp(120, 18_000);

    // Choose resolution ceiling suited to the available video bitrate so frames
    // remain sharp instead of heavily quantized.
    let max_h = if video_kbps < 450 {
        480
    } else if video_kbps < 1_300 {
        720
    } else if video_kbps < 6_000 {
        1080
    } else {
        1440
    };
    let max_w = (max_h * 16) / 9;
    let (fit_w, fit_h) = crate::video::fit(src_w.max(2), src_h.max(2), max_w, max_h);
    let width = even_dim(fit_w);
    let height = even_dim(fit_h);
    let fps = if video_kbps < 600 { 24 } else { 30 };

    VideoPlan {
        width,
        height,
        fps,
        video_kbps,
        audio_kbps,
    }
}

#[cfg(feature = "discord")]
struct FileSource {
    file: File,
    len: u64,
}

#[cfg(feature = "discord")]
impl FileSource {
    fn open(path: &Path) -> Result<Self> {
        let file =
            File::open(path).with_context(|| format!("could not open {}", path.display()))?;
        let len = file.metadata()?.len();
        Ok(Self { file, len })
    }
}

#[cfg(feature = "discord")]
impl Read for FileSource {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.file.read(buf)
    }
}

#[cfg(feature = "discord")]
impl Seek for FileSource {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        self.file.seek(pos)
    }
}

#[cfg(feature = "discord")]
impl crate::video::Source for FileSource {
    fn size(&mut self) -> Option<u64> {
        Some(self.len)
    }
}

#[cfg(feature = "discord")]
fn transcode_video_once(
    path: &Path,
    plan: VideoPlan,
    duration_ms: u64,
    control: &CompressControl,
    progress_base: u32,
    progress_span: u32,
) -> Result<(Vec<u8>, String)> {
    use crate::encode::{CLOCK, Effort, Encoder};
    use crate::mux::{AudioSample, MuxInput, VideoCodec, VideoSample, mux_mp4_h264};
    use crate::video::{Next, Video};
    use crate::video_player::Resampler;
    use yapfast_discord::{opus, rtp::Codec};

    let source = FileSource::open(path)?;
    let mut video = Video::open(source, plan.audio_kbps > 0)
        .ok_or_else(|| anyhow::anyhow!("unsupported video"))?;
    let mut encoder = Encoder::new(
        Codec::H264,
        plan.width,
        plan.height,
        plan.fps,
        plan.video_kbps,
        Effort::Light,
        true,
    )?;
    let engine = encoder.engine().to_owned();
    let mut resampler = video
        .sound
        .filter(|_| plan.audio_kbps > 0)
        .map(|(rate, ch)| Resampler::new(rate, ch));
    let mut opus_enc = if resampler.is_some() {
        Some(opus::Encoder::new(
            2,
            opus::Application::Audio,
            (plan.audio_kbps as i32) * 1000,
        )?)
    } else {
        None
    };

    let mut rgba = vec![0u8; (plan.width * plan.height * 4) as usize];
    let mut video_samples: Vec<VideoSample> = Vec::new();
    let mut audio_samples: Vec<AudioSample> = Vec::new();
    let mut pcm_accum: Vec<f32> = Vec::with_capacity(960 * 2 * 4);
    let mut opus_out = [0u8; 4000];
    let mut audio_start_ms: Option<u64> = None;
    let mut audio_pkt_idx = 0u64;

    let min_step_ms = (1000u64 / u64::from(plan.fps.max(1))).saturating_sub(4);
    let default_dur_ms = (1000 / plan.fps.max(1)).max(1);
    let mut last_encoded_ms: Option<u64> = None;
    let mut synth_ms = 0u64;

    loop {
        check_cancelled(control)?;
        match video.decode()? {
            Next::Picture(pts_opt) => {
                let pts_ms = pts_opt.unwrap_or(synth_ms);
                synth_ms = pts_ms.saturating_add(u64::from(default_dur_ms));
                if let Some(prev) = last_encoded_ms
                    && pts_ms.saturating_sub(prev) < min_step_ms
                {
                    continue;
                }
                video.picture(&mut rgba, plan.width, plan.height)?;
                let pts_90k = pts_ms.saturating_mul(CLOCK) / 1000;
                let force_key = video_samples.is_empty();
                if let Some(frame) = encoder.encode(&rgba, pts_90k, force_key)? {
                    video_samples.push(VideoSample {
                        pts_ms,
                        duration_ms: default_dur_ms,
                        keyframe: frame.keyframe,
                        data: frame.data.to_vec(),
                    });
                    last_encoded_ms = Some(pts_ms);
                }
                if duration_ms > 0 {
                    let frac = ((pts_ms as f64) / (duration_ms as f64)).clamp(0.0, 1.0);
                    control.set_progress(progress_base + (frac * f64::from(progress_span)) as u32);
                }
            }
            Next::Sound(pts_opt) => {
                if let (Some(resampler), Some(opus_enc)) = (resampler.as_mut(), opus_enc.as_mut()) {
                    let sound = video.sound();
                    if !sound.samples.is_empty() {
                        if audio_start_ms.is_none() {
                            audio_start_ms = Some(pts_opt.unwrap_or(0));
                        }
                        resampler.follow(sound.rate, sound.channels);
                        let resampled = resampler.run(sound.samples);
                        pcm_accum.extend_from_slice(&resampled);
                        const CHUNK: usize = 960 * 2;
                        let mut offset = 0usize;
                        while pcm_accum.len() - offset >= CHUNK {
                            let n = opus_enc
                                .encode_float(&pcm_accum[offset..offset + CHUNK], &mut opus_out)?;
                            let base = audio_start_ms.unwrap_or(0);
                            audio_samples.push(AudioSample {
                                pts_ms: base + audio_pkt_idx * 20,
                                duration_samples: 960,
                                data: opus_out[..n].to_vec(),
                            });
                            audio_pkt_idx += 1;
                            offset += CHUNK;
                        }
                        if offset > 0 {
                            pcm_accum.drain(..offset);
                        }
                    }
                }
            }
            Next::End => break,
        }
    }

    if let Some(opus_enc) = opus_enc.as_mut()
        && !pcm_accum.is_empty()
    {
        pcm_accum.resize(960 * 2, 0.0);
        let n = opus_enc.encode_float(&pcm_accum, &mut opus_out)?;
        let base = audio_start_ms.unwrap_or(0);
        audio_samples.push(AudioSample {
            pts_ms: base + audio_pkt_idx * 20,
            duration_samples: 960,
            data: opus_out[..n].to_vec(),
        });
    }

    ensure!(
        !video_samples.is_empty(),
        "video produced no encoded frames"
    );
    let mp4 = mux_mp4_h264(&MuxInput {
        codec: VideoCodec::H264,
        width: plan.width,
        height: plan.height,
        video: &video_samples,
        audio_channels: 2,
        audio: &audio_samples,
        extra_params: None,
    })?;
    Ok((mp4, engine))
}

#[cfg(feature = "discord")]
fn compress_video(
    path: &Path,
    original_bytes: u64,
    limit: u64,
    target: u64,
    output_dir: &Path,
    control: &CompressControl,
) -> Result<CompressedFile> {
    control.set_progress(2);
    check_cancelled(control)?;
    let probe = crate::video::Video::open(FileSource::open(path)?, true)
        .ok_or_else(|| anyhow::anyhow!("Yapfast could not open this video for compression"))?;
    let (src_w, src_h) = (probe.width, probe.height);
    let has_sound = probe.sound.is_some();
    let duration_ms = probe.duration_ms.unwrap_or(30_000).max(1_000);
    drop(probe);

    let mut plan = plan_video_encode(src_w, src_h, duration_ms, has_sound, target);
    let (mut mp4, mut engine) = transcode_video_once(path, plan, duration_ms, control, 5, 85)?;

    // Safety retry if VBR rate control overshot the upload limit.
    if (mp4.len() as u64) > limit {
        check_cancelled(control)?;
        let scale = (target as f64) / (mp4.len().max(1) as f64);
        let tighter_target = ((target as f64) * scale * 0.90) as u64;
        plan = plan_video_encode(
            src_w,
            src_h,
            duration_ms,
            has_sound,
            tighter_target.max(128 * 1024),
        );
        let (retry_mp4, retry_engine) =
            transcode_video_once(path, plan, duration_ms, control, 90, 8)?;
        mp4 = retry_mp4;
        engine = retry_engine;
    }

    ensure!(
        (mp4.len() as u64) <= limit,
        "compressed video ({} bytes) still exceeds upload limit ({limit} bytes)",
        mp4.len()
    );
    let out_path = unique_output_path(output_dir, path, "mp4");
    std::fs::write(&out_path, &mp4).context("could not write compressed video")?;
    control.set_progress(100);
    Ok(CompressedFile {
        path: out_path,
        original_bytes,
        compressed_bytes: mp4.len() as u64,
        kind: MediaKind::Video,
        engine,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_bytes_leaves_safe_headroom_below_limit() {
        let ten_mb = 10 * 1024 * 1024;
        let target = target_bytes_for_limit(ten_mb);
        assert!(target < ten_mb);
        assert!(target >= 9 * 1024 * 1024 && target <= 9_970_000);
    }

    #[test]
    fn video_plan_scales_bitrate_and_even_dimensions_for_duration() {
        let short = plan_video_encode(1920, 1080, 15_000, true, 9_500_000);
        assert_eq!(short.width % 2, 0);
        assert_eq!(short.height % 2, 0);
        assert_eq!((short.width, short.height), (1920, 1080));
        assert!(short.video_kbps >= 4_000);
        assert_eq!(short.audio_kbps, 96);

        let long = plan_video_encode(1920, 1080, 180_000, true, 9_500_000);
        assert_eq!(long.width % 2, 0);
        assert_eq!(long.height % 2, 0);
        assert!(long.height <= 480);
        assert!(long.video_kbps <= 450);
    }

    #[test]
    fn files_under_limit_skip_compression_and_heavy_images_compress_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("heavy.png");
        let mut img = image::RgbaImage::new(1600, 1200);
        for (x, y, px) in img.enumerate_pixels_mut() {
            // High-entropy noise pattern so lossless PNG is large (> 500 KB).
            let v = ((x.wrapping_mul(37) ^ y.wrapping_mul(101)) & 0xFF) as u8;
            *px = image::Rgba([v, v.wrapping_add(50), v.wrapping_add(110), 255]);
        }
        img.save(&src).unwrap();
        let orig_len = std::fs::metadata(&src).unwrap().len();
        assert!(
            orig_len > 400_000,
            "fixture PNG should be heavy ({orig_len} B)"
        );

        // Under limit -> None (zero compression / zero extra UI).
        assert_eq!(needs_compression(&src, orig_len + 1024), None);

        // Over limit -> compresses cleanly below limit.
        let limit = 300 * 1024;
        assert_eq!(
            needs_compression(&src, limit),
            Some((MediaKind::Image, orig_len))
        );
        let control = CompressControl::new();
        let out_dir = dir.path().join("out");
        let result = compress_to_limit(&src, limit, &out_dir, &control).unwrap();
        assert_eq!(result.kind, MediaKind::Image);
        assert!(result.compressed_bytes <= limit);
        assert_eq!(control.progress_pct(), 100);
        assert!(result.path.exists());
    }

    #[test]
    fn cancelled_compression_aborts_immediately() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("shot.png");
        image::RgbaImage::from_pixel(64, 64, image::Rgba([10, 20, 30, 255]))
            .save(&src)
            .unwrap();
        let control = CompressControl::new();
        control.cancel();
        let err = compress_to_limit(&src, 512 * 1024, dir.path(), &control).unwrap_err();
        assert!(is_cancelled(&err));
    }

    #[cfg(feature = "discord")]
    #[test]
    fn compresses_oversized_video_into_playable_mp4_under_limit() {
        let dir = tempfile::tempdir().unwrap();
        let fixture =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testing/fixtures/gif-av1.mp4");
        let control = CompressControl::new();
        let limit = 512 * 1024;
        let result = compress_to_limit(&fixture, limit, dir.path(), &control).unwrap();
        assert_eq!(result.kind, MediaKind::Video);
        assert!(result.compressed_bytes <= limit);
        assert!(result.path.extension().and_then(|e| e.to_str()) == Some("mp4"));
        assert_eq!(control.progress_pct(), 100);
        let decoded = crate::video::Video::open(FileSource::open(&result.path).unwrap(), false);
        assert!(decoded.is_some(), "compressed MP4 must decode cleanly");
    }
}
