//! Outgoing I420 only. The capture buffer stays pristine for static-source refresh.
use super::{I420Buffer, VideoBuffer};
use crate::media_fx::VideoFx;
use std::time::{Duration, Instant};

#[derive(Default)]
pub(super) struct Filter {
    pub prefs: VideoFx,
    pub normal: u32,
    pub dirty: bool,
    pub reconfigure: bool,
    pub output: Option<I420Buffer>,
    working: Option<I420Buffer>,
    scratch: Vec<u8>,
    sums: Vec<u32>,
}

impl Filter {
    pub fn new(normal: u32, prefs: VideoFx) -> Self {
        Self {
            normal,
            prefs: prefs.validated(),
            ..Default::default()
        }
    }

    pub fn size(&self, width: u32, height: u32) -> (u32, u32) {
        let p = self.prefs;
        if p.enabled && !p.bypass && p.width > 0 && p.height > 0 {
            (p.width as u32, p.height as u32)
        } else if p.enabled && !p.bypass && p.height > 0 && (p.height as u32) < height {
            super::fit(width, height, width, p.height as u32)
        } else {
            (width, height)
        }
    }

    pub fn run(&mut self, input: &I420Buffer) -> I420Buffer {
        let (w, h) = self.size(input.width(), input.height());
        let p = self.prefs;
        let scaled = |v: u32, percent: u32| ((v * percent / 100) & !1).max(2);
        // Keep the encoded dimensions independent of the JPEG working image.
        // Work on fewer samples for extreme settings, reconstruct with bilinear filtering.
        let mut scale = (p.scale as u32 * (100 - p.detail as u32 * 4 / 5) / 100).max(5);
        if p.damage == 2 {
            scale = scale.min(70 - p.compression as u32 / 2);
        }
        if p.damage != 0 && p.compression > 0 && w > 1280 {
            scale = scale.min((128000 / w).max(5));
        }
        let (iw, ih) = if scale < 100 {
            (scaled(w, scale), scaled(h, scale))
        } else {
            (w, h)
        };
        let mut out = buffer(&mut self.output, w, h);
        let mut working = if (iw, ih) == (w, h) {
            None
        } else {
            Some(buffer(&mut self.working, iw, ih))
        };
        let intermediate = working.as_mut().unwrap_or(&mut out);
        resize(input, intermediate);
        let (sy, su, sv) = intermediate.strides();
        let (y, u, v) = intermediate.data_mut();
        for (channel, (data, stride)) in [(y, sy), (u, su), (v, sv)].into_iter().enumerate() {
            let sub = if channel == 0 { 1 } else { 2 };
            let mut plane = Plane {
                data,
                stride: stride as usize,
                w: iw.div_ceil(sub) as usize,
                h: ih.div_ceil(sub) as usize,
            };
            if p.damage != 0 {
                if channel != 0 && p.bleed > 0 {
                    plane.smooth(
                        &mut self.scratch,
                        &mut self.sums,
                        1 + p.bleed as usize * scale as usize / 1500,
                        1,
                    );
                }
                if p.compression > 0 || p.damage == 2 {
                    plane.jpeg(p, channel != 0);
                }
            }
        }
        self.working = working;
        if let Some(work) = &self.working {
            resize(work, &mut out);
        }
        let (dy, du, dv) = out.strides();
        let (yy, uu, vv) = out.data_mut();
        let block = if p.pixels && p.block > 0 {
            ((p.block as u32 * w + 1280) / 2560).max(1) * 2
        } else {
            0
        };
        for (channel, (dst, ds)) in [(yy, dy), (uu, du), (vv, dv)].into_iter().enumerate() {
            let sub = if channel == 0 { 1 } else { 2 };
            let (width, height) = (w.div_ceil(sub) as usize, h.div_ceil(sub) as usize);
            let ds = ds as usize;
            let change = if channel == 0 {
                p.levels != 256 || p.light != 100 || p.gamma != 100 || p.contrast != 100
            } else {
                p.temperature != 0 || p.saturation != 100
            };
            if change {
                let mut lut = [0u8; 256];
                for (i, value) in lut.iter_mut().enumerate() {
                    *value = if channel == 0 {
                        let y = ((i as f32 - 16.) / 219.).clamp(0., 1.);
                        let y = ((y.powf(100. / p.gamma as f32) - 0.5) * p.contrast as f32 / 100.
                            + 0.5)
                            * p.light as f32
                            / 100.;
                        let levels = (p.levels - 1) as f32;
                        (16. + 219. * (y.clamp(0., 1.) * levels).round() / levels).round() as u8
                    } else {
                        let warmth = if channel == 1 { -0.32 } else { 0.32 };
                        (128.
                            + (i as f32 - 128.) * p.saturation as f32 / 100.
                            + p.temperature as f32 * warmth)
                            .round()
                            .clamp(16., 240.) as u8
                    };
                }
                for row in dst.chunks_mut(ds).take(height) {
                    for value in &mut row[..width] {
                        *value = lut[*value as usize];
                    }
                }
            }
            let mut plane = Plane {
                data: dst,
                w: width,
                h: height,
                stride: ds,
            };
            if block > 0 {
                plane.blocks((block / sub) as usize);
            }
            if p.blur && p.softness > 0 {
                let radius = (p.softness as u64 * p.softness as u64 * w as u64
                    / (320000 * sub as u64))
                    .clamp(1, 96);
                plane.smooth(&mut self.scratch, &mut self.sums, radius as usize, 3);
            }
        }
        out
    }
}

fn buffer(slot: &mut Option<I420Buffer>, w: u32, h: u32) -> I420Buffer {
    slot.take()
        .filter(|o| o.width() == w && o.height() == h)
        .unwrap_or_else(|| I420Buffer::new(w, h))
}

fn resize(input: &I420Buffer, out: &mut I420Buffer) {
    let (w, h) = (out.width(), out.height());
    let (dy, du, dv) = out.strides();
    let (y, u, v) = out.data_mut();
    super::as_i420(input).scale_into(y, u, v, [dy, du, dv], w, h);
}

// Orthonormal 8-point cosine transform, stored by frequency, then sample.
// Two separable passes avoid a color conversion or a JPEG bitstream per frame.
type Block = [[f32; 8]; 8];
// Symmetry cuts each row to four products. Reconstruct pairs with their
// even and odd parts so the compiler can vectorize across eight columns.
#[inline]
fn transform(input: &Block, inverse: bool) -> Block {
    const BASIS: [[f32; 4]; 8] = [
        [0.35355338; 4],
        [0.49039263, 0.4157348, 0.27778512, 0.09754516],
        [0.46193975, 0.19134171, -0.19134171, -0.46193975],
        [0.4157348, -0.09754516, -0.49039263, -0.27778512],
        [0.35355338, -0.35355338, -0.35355338, 0.35355338],
        [0.27778512, -0.49039263, 0.09754516, 0.4157348],
        [0.19134171, -0.46193975, 0.46193975, -0.19134171],
        [0.09754516, -0.27778512, 0.4157348, -0.49039263],
    ];
    let mut out = [[0.; 8]; 8];
    for i in 0..8 {
        if inverse {
            for k in 0..4 {
                let even = BASIS[0][k] * input[0][i]
                    + BASIS[2][k] * input[2][i]
                    + BASIS[4][k] * input[4][i]
                    + BASIS[6][k] * input[6][i];
                let odd = BASIS[1][k] * input[1][i]
                    + BASIS[3][k] * input[3][i]
                    + BASIS[5][k] * input[5][i]
                    + BASIS[7][k] * input[7][i];
                out[i][k] = even + odd;
                out[i][7 - k] = even - odd;
            }
        } else {
            for (k, weights) in BASIS.iter().enumerate() {
                let sign = if k % 2 == 0 { 1. } else { -1. };
                out[i][k] = weights[0] * (input[0][i] + sign * input[7][i])
                    + weights[1] * (input[1][i] + sign * input[6][i])
                    + weights[2] * (input[2][i] + sign * input[5][i])
                    + weights[3] * (input[3][i] + sign * input[4][i]);
            }
        }
    }
    out
}

struct Plane<'a> {
    data: &'a mut [u8],
    w: usize,
    h: usize,
    stride: usize,
}
impl Plane<'_> {
    fn jpeg(&mut self, p: VideoFx, chroma: bool) {
        let strength = p.compression as f32 / 100.;
        let factor = if p.damage == 2 {
            7. + strength * 22.
        } else {
            0.1 + strength.powi(3) * 12.
        };
        let ceiling = if chroma { 240. } else { 235. };
        let steps: Block = std::array::from_fn(|y| {
            std::array::from_fn(|x| {
                let frequency = (x * x + y * y) as f32;
                let weight = if x + y == 0 {
                    10.
                } else if chroma {
                    20. + 4. * frequency
                } else {
                    9. + 1.15 * frequency
                };
                // I420 chroma already has a quarter of the samples. A full luma
                // step here erases even saturated regions after the bleed pass.
                (weight * factor).clamp(1., if chroma { 160. } else { 255. })
            })
        });
        for top in (0..self.h).step_by(8) {
            for left in (0..self.w).step_by(8) {
                let rows = (self.h - top).min(8);
                let cols = (self.w - left).min(8);
                let mut samples = [[0.; 8]; 8];
                let mut flat = true;
                let first = self.data[top * self.stride + left];
                for (i, row) in samples.iter_mut().enumerate() {
                    let offset = (top + i.min(rows - 1)) * self.stride + left;
                    let src = &self.data[offset..offset + cols];
                    for (x, sample) in row.iter_mut().enumerate() {
                        let v = src[x.min(cols - 1)];
                        flat &= v == first;
                        *sample = v as f32 - 128.;
                    }
                }
                let quantize = |c: f32, step: f32, ac: bool| {
                    let nearest = |x: f32| (x + 0.5f32.copysign(x)) as i32 as f32;
                    let q = nearest(c / step) * step;
                    if p.repeat {
                        // A second, coarser quantizer on this frame only.
                        let next = step * 1.32;
                        // Drop marginal AC bins instead of amplifying the first
                        // nonzero bin on every edge. Preserve the block mean.
                        if ac && q.abs() < next {
                            0.
                        } else {
                            nearest(q / next) * next
                        }
                    } else {
                        q
                    }
                };
                if flat {
                    let value = (128.5 + quantize(samples[0][0] * 8., steps[0][0], false) / 8.)
                        .clamp(16., ceiling) as u8;
                    for y in top..top + rows {
                        let offset = y * self.stride + left;
                        self.data[offset..offset + cols].fill(value);
                    }
                    continue;
                }
                let mut spectrum = transform(&transform(&samples, false), false);
                for (y, (row, steps)) in spectrum.iter_mut().zip(&steps).enumerate() {
                    for (x, (coefficient, &step)) in row.iter_mut().zip(steps).enumerate() {
                        *coefficient = quantize(*coefficient, step, x + y > 0);
                    }
                }
                let pixels = transform(&transform(&spectrum, true), true);
                for (i, row) in pixels.iter().take(rows).enumerate() {
                    let offset = (top + i) * self.stride + left;
                    for (dst, &v) in self.data[offset..offset + cols].iter_mut().zip(row) {
                        *dst = (128.5 + v).clamp(16., ceiling) as u8;
                    }
                }
            }
        }
    }

    fn blocks(&mut self, size: usize) {
        let (w, h, s) = (self.w, self.h, self.stride);
        for top in (0..h).step_by(size) {
            let bottom = (top + size).min(h);
            for left in (0..w).step_by(size) {
                let right = (left + size).min(w);
                let n = ((bottom - top) * (right - left)) as u32;
                let mut sum = 0u32;
                for row in top..bottom {
                    sum += self.data[row * s + left..row * s + right]
                        .iter()
                        .map(|&v| v as u32)
                        .sum::<u32>();
                }
                let avg = (sum + n / 2) / n;
                for row in top..bottom {
                    self.data[row * s + left..row * s + right].fill(avg as u8);
                }
            }
        }
    }
    // Three box passes approximate a Gaussian. Running sums keep cost independent of radius.
    fn smooth(&mut self, tmp: &mut Vec<u8>, sums: &mut Vec<u32>, r: usize, passes: usize) {
        let (w, h, s) = (self.w, self.h, self.stride);
        if tmp.len() < w * h {
            tmp.resize(w * h, 0);
        }
        let n = (r * 2 + 1) as u32;
        if sums.len() < w {
            sums.resize(w, 0);
        }
        for _ in 0..passes {
            for row in 0..h {
                let line = &self.data[row * s..row * s + w];
                let mut sum = (r as u32 + 1) * line[0] as u32
                    + (1..=r).map(|x| line[x.min(w - 1)] as u32).sum::<u32>();
                for x in 0..w {
                    tmp[row * w + x] = ((sum + n / 2) / n) as u8;
                    sum += line[(x + r + 1).min(w - 1)] as u32;
                    sum -= line[x.saturating_sub(r)] as u32;
                }
            }
            for x in 0..w {
                sums[x] = (r as u32 + 1) * tmp[x] as u32
                    + (1..=r)
                        .map(|y| tmp[y.min(h - 1) * w + x] as u32)
                        .sum::<u32>();
            }
            for y in 0..h {
                let add = (y + r + 1).min(h - 1) * w;
                let sub = y.saturating_sub(r) * w;
                for x in 0..w {
                    self.data[y * s + x] = ((sums[x] + n / 2) / n) as u8;
                    sums[x] += tmp[add + x] as u32;
                    sums[x] -= tmp[sub + x] as u32;
                }
            }
        }
    }
}

#[derive(Default)]
pub(super) struct Cadence {
    next: Option<Instant>,
    rate: u32,
}
impl Cadence {
    pub fn due(&mut self, now: Instant, fps: u32) -> Duration {
        if self.rate != fps {
            self.next = None;
            self.rate = fps;
        }
        let next = self.next.unwrap_or(now);
        if next > now {
            return next - now;
        }
        let period = Duration::from_secs(1) / fps;
        self.next = Some(if now - next >= period {
            now + period
        } else {
            next + period
        });
        Duration::ZERO
    }
    pub fn ready(&mut self, fps: u32) -> bool {
        let wait = self.due(Instant::now(), fps);
        if wait.is_zero() {
            return true;
        }
        std::thread::sleep(wait.min(Duration::from_millis(20)));
        false
    }
}
#[cfg(test)]
pub(super) mod tests {
    use super::super::{Codec, Effort, Encoder};
    use super::*;

    // A luma ramp with small glyph strokes, a moving counter and color bars.
    pub(in crate::stream_worker) fn chart(w: u32, h: u32, frame: usize) -> I420Buffer {
        let mut picture = I420Buffer::new(w, h);
        let (sy, su, sv) = picture.strides();
        let (y, u, v) = picture.data_mut();
        for row in 0..h as usize {
            for x in 0..w as usize {
                let ramp = 32 + x * 164 / w as usize;
                let fine = if row < 16 && frame & (1 << (x * 10 / w as usize)) != 0 {
                    230
                } else if row % 15 < 7 && x % 8 < 4 {
                    ramp + 35
                } else {
                    ramp
                };
                y[row * sy as usize + x] = if ((x + frame * 3) % w as usize) < 24 && row > 20 {
                    228
                } else {
                    fine as u8
                };
                if x % 2 == 0 && row % 2 == 0 {
                    u[row / 2 * su as usize + x / 2] = if x % 80 < 40 { 73 } else { 184 };
                    v[row / 2 * sv as usize + x / 2] = if row % 66 < 32 { 88 } else { 168 };
                }
            }
        }
        picture
    }

    #[test]
    fn filtered_frames_survive_encoding_without_touching_the_source() {
        let (w, h) = (1280u32, 720u32);
        let source = chart(w, h, 0);
        let neutral = VideoFx {
            enabled: true,
            ..Default::default()
        };
        let jpeg = VideoFx {
            damage: 1,
            compression: 80,
            ..neutral
        };
        let ruined = neutral.preset(2);
        let dark = neutral.preset(3);
        let pixel = VideoFx {
            pixels: true,
            ..neutral
        };
        let blur = VideoFx {
            blur: true,
            softness: 86,
            ..neutral
        };
        let bytes = source.data().0.to_vec();
        let mut measures = Vec::new();
        for p in [
            neutral,
            dark,
            jpeg,
            VideoFx { damage: 2, ..jpeg },
            ruined,
            pixel,
            blur,
            ruined.preset(0),
            VideoFx {
                repeat: true,
                ..jpeg
            },
            VideoFx { bleed: 100, ..jpeg },
            VideoFx {
                blur: true,
                softness: 88,
                ..pixel
            },
        ] {
            let mut fx = Filter::new(30, p);
            let filtered = p.filters().then(|| fx.run(&source));
            let input = filtered.as_ref().unwrap_or(&source);
            if p == pixel {
                let (stride, _, _) = input.strides();
                let y = input.data().0;
                for top in (0..720).step_by(18) {
                    for left in (0..1280).step_by(18) {
                        let first = y[top * stride as usize + left];
                        for row in top..top + 18 {
                            let start = row * stride as usize + left;
                            assert!(
                                y[start..start + (1280 - left).min(18)]
                                    .iter()
                                    .all(|v| *v == first)
                            );
                        }
                    }
                }
            }
            let mut encoder =
                Encoder::new(Codec::H264, w, h, p.rate(30), 8000, Effort::Light, false).unwrap();
            let mut decoder = crate::decode::Decoder::new(Codec::H264).unwrap();
            let frame = encoder.encode_i420(input, 0, true).unwrap().unwrap();
            let received = decoder.decode(frame.data).unwrap().unwrap();
            let pic = received.i420();
            assert_eq!((pic.width, pic.height), (w, h));
            let mut sum = 0u64;
            let mut edges = 0u64;
            let mut flat = 0u64;
            for row in pic.y.chunks_exact(pic.strides[0] as usize).take(h as usize) {
                for pair in row[..w as usize].windows(2) {
                    sum += pair[0] as u64;
                    let d = pair[0].abs_diff(pair[1]);
                    edges += d as u64;
                    flat += u64::from(d <= 1);
                }
            }
            let chroma = pic.u.iter().map(|v| v.abs_diff(128) as u64).sum::<u64>();
            measures.push((sum, edges, flat, chroma));
        }
        let m = &measures;
        assert_eq!(source.data().0, bytes);
        assert_eq!(m[0], m[7]);
        assert!(m[1].0 < m[0].0 * 8 / 10 && m[1].1 > m[0].1 / 4);
        assert!(m[3].1 < m[2].1 && m[3].2 > m[2].2, "{m:?}");
        assert!(
            m[4].0 < m[0].0 * 8 / 10 && m[4].2 > m[2].2 && m[4].3 > 1000000,
            "{m:?}"
        );
        assert!(m[5].2 > m[0].2 && m[6].1 < m[0].1 / 3 && m[10].1 < m[5].1);
        assert!(m[8].1 < m[2].1 && m[9].3 < m[2].3, "{m:?}");
        assert!(
            !VideoFx {
                bypass: true,
                ..ruined
            }
            .filters()
        );
        assert!(
            !VideoFx {
                block: 0,
                softness: 0,
                blur: true,
                ..pixel
            }
            .filters()
        );
        assert_eq!(
            VideoFx {
                enabled: false,
                ..ruined
            }
            .rate(60),
            60
        );
    }

    #[test]
    fn jpeg_keeps_intra_block_gradients_and_resize_is_an_independent_cap() {
        let source = chart(1280, 720, 1);
        let p = VideoFx {
            enabled: true,
            damage: 1,
            compression: 76,
            height: 144,
            ..VideoFx::default()
        };
        let mut fx = Filter::new(60, p);
        assert_eq!(fx.size(720, 1280), (80, 144));
        assert_eq!(fx.size(160, 90), (160, 90));
        assert_eq!(p.preset(4).height, 144);
        assert_eq!(p.preset(0).height, 0);
        let a = fx.run(&source);
        assert_eq!((a.width(), a.height()), (256, 144));
        let first = a.data().0.to_vec();
        let ptr = a.data().0.as_ptr();
        fx.output = Some(a);
        let b = fx.run(&source);
        assert_eq!(ptr, b.data().0.as_ptr());
        assert_eq!(b.data().0, first);
        assert!(
            first
                .chunks_exact(8)
                .filter(|cell| cell.windows(2).any(|p| p[0] != p[1]))
                .count()
                > 100
        );
        fx.prefs.bypass = true;
        assert_eq!(fx.size(1280, 720), (1280, 720));
        assert!(!fx.prefs.filters());
        assert_eq!(VideoFx { height: 245, ..p }.validated().height, 0);
        let custom = VideoFx {
            width: 600,
            height: 2000,
            damage: 0,
            ..p
        };
        let stretched = Filter::new(30, custom).run(&source);
        assert_eq!((stretched.width(), stretched.height()), (600, 2000));
        let mut encoder =
            Encoder::new(Codec::H264, 600, 2000, 30, 4000, Effort::Light, false).unwrap();
        let frame = encoder.encode_i420(&stretched, 0, true).unwrap().unwrap();
        let mut decoder = crate::decode::Decoder::new(Codec::H264).unwrap();
        let decoded = decoder.decode(frame.data).unwrap().unwrap();
        let pic = decoded.i420();
        assert_eq!((pic.width, pic.height), (600, 2000));
        assert_eq!(
            Filter::new(30, custom.preset(0)).size(1280, 720),
            (1280, 720)
        );
        assert_eq!(
            Filter::new(30, custom.preset(1)).size(1280, 720),
            (600, 2000)
        );
        assert_eq!(
            VideoFx {
                width: 601,
                ..custom
            }
            .validated()
            .width,
            0
        );
    }

    #[test]
    fn jpeg_filter_reuses_storage_at_720p() {
        let source = rich_scene(1280, 720, 42);
        let mut fx = Filter::new(
            60,
            VideoFx {
                enabled: true,
                damage: 1,
                compression: 75,
                ..Default::default()
            },
        );
        for mode in [1, 2] {
            fx.prefs.damage = mode;
            let now = Instant::now();
            for _ in 0..24 {
                fx.output = Some(fx.run(&source));
            }
            let elapsed = now.elapsed();
            eprintln!("JPEG mode {mode}, 720p: {:?}/frame", elapsed / 24);
            assert!(elapsed < Duration::from_secs(3));
        }
    }

    #[test]
    fn live_rates_no_debt() {
        let mut clock = Cadence::default();
        let base = Instant::now();
        for (segment, fps) in [1, 60, 7, 13, 30, 10].into_iter().enumerate() {
            let count = (0..300)
                .filter(|&frame| {
                    clock
                        .due(
                            base + Duration::from_secs(segment as u64 * 5)
                                + Duration::from_secs_f64(frame as f64 / 60.),
                            fps,
                        )
                        .is_zero()
                })
                .count();
            assert!(count.abs_diff(5 * fps as usize) <= 1, "{fps} -> {count}");
        }
    }

    #[test]
    fn pixelation_and_luma_clamp_hold_at_720p_and_1080p() {
        for (w, h, expect_cell) in [(1280u32, 720u32, 18usize), (1920u32, 1080u32, 28usize)] {
            let src = chart(w, h, 3);
            let p = VideoFx {
                enabled: true,
                pixels: true,
                block: 18,
                ..Default::default()
            };
            let mut fx = Filter::new(30, p);
            let out = fx.run(&src);
            let stride = out.strides().0 as usize;
            let y = out.data().0;
            for top in (0..h as usize).step_by(expect_cell) {
                let bottom = (top + expect_cell).min(h as usize);
                for left in (0..w as usize).step_by(expect_cell) {
                    let right = (left + expect_cell).min(w as usize);
                    let first = y[top * stride + left];
                    assert!((16..=235).contains(&first), "luma out of range: {first}");
                    for row in top..bottom {
                        assert!(
                            y[row * stride + left..row * stride + right]
                                .iter()
                                .all(|&v| v == first),
                            "{w}x{h} cell ({left},{top}) not flat"
                        );
                    }
                }
            }
            let cells = (w as f32 / expect_cell as f32).round() as usize;
            assert!((67..=76).contains(&cells), "{w}x{h} cells={cells}");
            // Combined pixelation + blur softens block boundaries without changing size.
            let mut fx2 = Filter::new(
                30,
                VideoFx {
                    blur: true,
                    softness: 75,
                    ..p
                },
            );
            let soft = fx2.run(&src);
            assert_eq!((soft.width(), soft.height()), (w, h));
            assert!(soft.data().0.iter().all(|&v| (16..=235).contains(&v)));
            // Extreme ruined preset stays strictly in limited studio range.
            let mut fx3 = Filter::new(30, VideoFx::default().preset(2).validated());
            let mut enabled = VideoFx::default().preset(2);
            enabled.enabled = true;
            fx3.prefs = enabled;
            let ruined = fx3.run(&src);
            assert!(ruined.data().0.iter().all(|&v| (16..=235).contains(&v)));
        }
    }

    fn save_i420_png(pic: &crate::decode::Picture, path: &std::path::Path) {
        let i420 = pic.i420();
        let (w, h) = (i420.width as usize, i420.height as usize);
        let (sy, su, sv) = (
            i420.strides[0] as usize,
            i420.strides[1] as usize,
            i420.strides[2] as usize,
        );
        let mut img = image::RgbaImage::new(w as u32, h as u32);
        for row in 0..h {
            for x in 0..w {
                let y = i420.y[row * sy + x] as f32 - 16.;
                let u = i420.u[(row / 2) * su + (x / 2)] as f32 - 128.;
                let v = i420.v[(row / 2) * sv + (x / 2)] as f32 - 128.;
                let r = (1.164 * y + 1.596 * v).round().clamp(0., 255.) as u8;
                let g = (1.164 * y - 0.392 * u - 0.813 * v).round().clamp(0., 255.) as u8;
                let b = (1.164 * y + 2.017 * u).round().clamp(0., 255.) as u8;
                img.put_pixel(x as u32, row as u32, image::Rgba([r, g, b, 255]));
            }
        }
        img.save(path).unwrap();
    }

    // Rich 16:9 game-like synthetic scene: charcoal floor, textured patches,
    // colored hero/HUD blocks, fine UI lines and a moving counter.
    fn rich_scene(w: u32, h: u32, frame: usize) -> I420Buffer {
        let mut picture = I420Buffer::new(w, h);
        let (sy, su, sv) = picture.strides();
        let (y, u, v) = picture.data_mut();
        for row in 0..h as usize {
            for x in 0..w as usize {
                let nx = x as f32 / w as f32;
                let ny = row as f32 / h as f32;
                let hill = ((nx * 7. + ny * 3. + frame as f32 * 0.02).sin()
                    * (ny * 9. - nx * 4.).cos()
                    * 0.5
                    + 0.5)
                    .clamp(0., 1.);
                let grain = (((x * 37 + row * 17 + frame * 13) % 29) as f32 / 29. - 0.5) * 18.;
                let mut luma = 58. + hill * 95. + grain;
                let mut cb: f32 = 124.;
                let mut cr: f32 = 128.;
                // Top/bottom HUD bands with crisp detail.
                if ny < 0.08 || ny > 0.86 {
                    luma = if (x / 12 + row / 8) % 2 == 0 {
                        190.
                    } else {
                        36.
                    };
                    cb = 128.;
                    cr = 128.;
                }
                // Isolated saturated red/green/blue objects.
                if (0.20..0.34).contains(&nx) && (0.48..0.68).contains(&ny) {
                    luma = 104. + hill * 35.;
                    cb = 106.;
                    cr = 212.;
                } else if (0.58..0.72).contains(&nx) && (0.28..0.44).contains(&ny) {
                    luma = 138. + hill * 25.;
                    cb = 198.;
                    cr = 92.;
                } else if (0.36..0.56).contains(&nx) && (0.64..0.82).contains(&ny) {
                    luma = 152.;
                    cb = 78.;
                    cr = 104.;
                }
                // Fine horizontal/vertical UI grid ticks.
                if row % 16 == 0 && (x % 40) < 16 {
                    luma = 218.;
                }
                // Moving bright box.
                let mx = ((frame * 14) % (w as usize - 40)) as usize;
                if (mx..mx + 32).contains(&x)
                    && (row > h as usize / 2 - 20 && row < h as usize / 2 + 20)
                {
                    luma = 228.;
                    cb = 110.;
                    cr = 180.;
                }
                y[row * sy as usize + x] = luma.round().clamp(16., 235.) as u8;
                if x % 2 == 0 && row % 2 == 0 {
                    u[(row / 2) * su as usize + (x / 2)] = cb.round().clamp(16., 240.) as u8;
                    v[(row / 2) * sv as usize + (x / 2)] = cr.round().clamp(16., 240.) as u8;
                }
            }
        }
        picture
    }

    // High-contrast type and dark panels make ringing easier to distinguish
    // from nearest-neighbour scaling on a synthetic application window.
    fn desktop_card() -> I420Buffer {
        let mut image = I420Buffer::new(1280, 720);
        let (sy, su, sv) = image.strides();
        let (y, u, v) = image.data_mut();
        y.fill(38);
        u.fill(128);
        v.fill(128);
        let glyphs = [
            [31, 16, 16, 30, 16, 16, 16],
            [30, 17, 17, 30, 16, 16, 16],
            [15, 16, 16, 14, 1, 1, 30],
            [31, 1, 2, 4, 8, 8, 8],
        ];
        for row in 0..720usize {
            for x in 0..1280usize {
                let at = row * sy as usize + x;
                if x >= 700 {
                    y[at] = 31;
                    u[row / 2 * su as usize + x / 2] = 140;
                    v[row / 2 * sv as usize + x / 2] = 121;
                    continue;
                }
                let line = row % 54;
                let start = 64 + (row / 54 % 4) * 30;
                if (12..28).contains(&line) && (start..start + 450).contains(&x) {
                    let character = (x - start) / 14;
                    let col = (x - start) % 14 / 2;
                    if col < 5
                        && line < 26
                        && glyphs[character % 4][(line - 12) / 2] & (16 >> col) != 0
                    {
                        y[at] = if character < 6 { 224 } else { 144 };
                    }
                }
                if (380..510).contains(&x) && (265..370).contains(&row) {
                    y[at] = if x < 445 || row < 309 { 219 } else { 78 };
                }
            }
        }
        image
    }

    #[test]
    #[ignore = "dumps decoded S4 and S7 PNG frames to %TEMP%/yapfast-fx-review"]
    fn dump_decoded_s4_s7_pngs() {
        let dir = std::env::temp_dir().join("yapfast-fx-review");
        std::fs::create_dir_all(&dir).unwrap();
        let base = VideoFx {
            enabled: true,
            ..Default::default()
        };
        let cases = [
            ("s4_neutral_720p.png", 1280, 720, base),
            ("app_normal.png", 1280, 720, base),
            (
                "app_jpeg.png",
                1280,
                720,
                VideoFx {
                    damage: 1,
                    compression: 94,
                    ..base
                },
            ),
            (
                "app_ruined.png",
                1280,
                720,
                VideoFx {
                    damage: 2,
                    compression: 100,
                    ..base
                },
            ),
            (
                "s4_moderate_720p.png",
                1280,
                720,
                VideoFx {
                    damage: 1,
                    compression: 70,
                    bleed: 55,
                    ..base
                },
            ),
            (
                "jpeg_heavy.png",
                1280,
                720,
                VideoFx {
                    damage: 2,
                    compression: 95,
                    bleed: 55,
                    ..base
                },
            ),
            ("s4_ruined_720p.png", 1280, 720, base.preset(2)),
            ("s4_reset_720p.png", 1280, 720, base.preset(2).preset(0)),
            (
                "s7_pixel_720p.png",
                1280,
                720,
                VideoFx {
                    pixels: true,
                    block: 18,
                    ..base
                },
            ),
            (
                "s7_pixel_1080p.png",
                1920,
                1080,
                VideoFx {
                    pixels: true,
                    block: 18,
                    ..base
                },
            ),
            (
                "s7_pixel_blur_720p.png",
                1280,
                720,
                VideoFx {
                    pixels: true,
                    block: 18,
                    blur: true,
                    softness: 70,
                    ..base
                },
            ),
            (
                "f1_blur_only_720p.png",
                1280,
                720,
                VideoFx {
                    blur: true,
                    softness: 85,
                    ..base
                },
            ),
        ];
        for (name, w, h, p) in cases {
            let src = if name.starts_with("app_") {
                desktop_card()
            } else {
                rich_scene(w, h, 7)
            };
            let mut fx = Filter::new(30, p);
            let filtered = p.filters().then(|| fx.run(&src));
            let input = filtered.as_ref().unwrap_or(&src);
            let mut enc =
                Encoder::new(Codec::H264, w, h, p.rate(30), 2500, Effort::Light, false).unwrap();
            let mut dec = crate::decode::Decoder::new(Codec::H264).unwrap();
            let frame = enc.encode_i420(input, 0, true).unwrap().unwrap();
            let pic = dec.decode(frame.data).unwrap().unwrap();
            save_i420_png(&pic, &dir.join(name));
        }
    }
}
