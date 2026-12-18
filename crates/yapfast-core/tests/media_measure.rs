//! Controlled Windows-native media performance & memory measurement suite.
//! Run with:
//! `cargo test --profile measure -p yapfast-core --test media_measure -- --ignored --nocapture`

#![cfg(feature = "discord")]

use std::time::{Duration, Instant};

use yapfast_core::{
    decode::Decoder,
    encode::{Effort, Encoder},
    frames::{Frames, Writer},
    picture::I420,
    process_stats,
};
use yapfast_discord::rtp::Codec;

fn make_i420(width: u32, height: u32, seed: u8) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let y_len = (width as usize) * (height as usize);
    let uv_len = (width.div_ceil(2) as usize) * (height.div_ceil(2) as usize);
    let mut y = vec![seed; y_len];
    for (idx, b) in y.iter_mut().enumerate().step_by(64) {
        *b = seed.wrapping_add((idx as u8).wrapping_mul(3));
    }
    let u = vec![128u8.wrapping_add(seed & 15); uv_len];
    let v = vec![128u8.wrapping_sub(seed & 15); uv_len];
    (y, u, v)
}

fn mb(bytes: u64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

fn print_stats(label: &str, committed_bytes: usize) {
    if let Some(s) = process_stats::current_process() {
        println!(
            "MEASURE | {label:<28} | priv={:7.2} MiB | ws={:7.2} MiB | shm_commit={:6.2} MiB | handles={:4} | cpu={:6} ms",
            mb(s.private_bytes),
            mb(s.working_set_bytes),
            mb(committed_bytes as u64),
            s.handle_count,
            s.cpu_time.as_millis()
        );
    }
}

fn run_stream_scenario(label: &str, width: u32, height: u32, count: u32) {
    let frames = Frames::create_i420(3840, 2160).expect("create_i420 4K");
    let mut writer = Writer::open(&frames.path().unwrap()).expect("open writer");
    let (y, u, v) = make_i420(width, height, 42);
    let pic = I420 {
        width,
        height,
        y: &y,
        u: &u,
        v: &v,
        strides: [width, width.div_ceil(2), width.div_ceil(2)],
        color: Default::default(),
    };
    let mut write_scratch = Vec::new();
    let mut read_scratch = Vec::new();
    let mut rgba = vec![0u8; (width as usize) * (height as usize) * 4];

    // Warmup 5 frames
    for _ in 0..5 {
        writer
            .write_video(pic, width, height, &mut write_scratch)
            .unwrap();
        let _ = frames.take_stream(|w, h, _, p| {
            p.unwrap().to_rgba(&mut read_scratch, &mut rgba, w, h);
        });
    }
    let cpu_before = process_stats::current_process()
        .map(|s| s.cpu_time)
        .unwrap_or_default();
    let started = Instant::now();
    for _ in 0..count {
        writer
            .write_video(pic, width, height, &mut write_scratch)
            .unwrap();
        let _ = frames.take_stream(|w, h, _, p| {
            p.unwrap().to_rgba(&mut read_scratch, &mut rgba, w, h);
        });
    }
    let elapsed = started.elapsed();
    let cpu_after = process_stats::current_process()
        .map(|s| s.cpu_time)
        .unwrap_or_default();
    let fps = count as f64 / elapsed.as_secs_f64().max(1e-6);
    println!(
        "THROUGHPUT | {label:<24} | frames={count} | wall={:6.1} ms | fps={:7.1} | cpu_delta={:4} ms | taken={} | over={}",
        elapsed.as_secs_f64() * 1000.0,
        fps,
        cpu_after.saturating_sub(cpu_before).as_millis(),
        frames.taken_frames(),
        writer.overwritten_frames()
    );
    print_stats(label, frames.committed_bytes());
}

#[test]
#[ignore]
fn media_performance_suite() {
    println!("=== YAPFAST MEDIA MEASUREMENT SUITE (--profile measure) ===");
    print_stats("baseline_cold", 0);

    // 1. Single 720p stream
    run_stream_scenario("single_720p", 1280, 720, 120);

    // 2. Single 1080p stream
    run_stream_scenario("single_1080p", 1920, 1080, 120);

    run_stream_scenario("single_4k", 3840, 2160, 60);

    // 3. 4K -> 720p downscale retention
    {
        let frames = Frames::create_i420(3840, 2160).expect("create_i420 4K");
        let mut writer = Writer::open(&frames.path().unwrap()).expect("open writer");
        let (y4, u4, v4) = make_i420(3840, 2160, 77);
        let pic4k = I420 {
            width: 3840,
            height: 2160,
            y: &y4,
            u: &u4,
            v: &v4,
            strides: [3840, 1920, 1920],
            color: Default::default(),
        };
        let (y7, u7, v7) = make_i420(1280, 720, 99);
        let pic720 = I420 {
            width: 1280,
            height: 720,
            y: &y7,
            u: &u7,
            v: &v7,
            strides: [1280, 640, 640],
            color: Default::default(),
        };
        let mut scratch = Vec::new();
        for _ in 0..6 {
            writer.write_video(pic4k, 3840, 2160, &mut scratch).unwrap();
            let _ = frames.take_stream(|w, h, _, _| (w, h));
        }
        print_stats("4k_peak_before_downscale", frames.committed_bytes());

        // Sustained 720p playback after 4K downscale
        for _ in 0..240 {
            writer.write_video(pic720, 1280, 720, &mut scratch).unwrap();
            let _ = frames.take_stream(|w, h, _, _| (w, h));
        }
        println!(
            "RECLAIMED  | 4k_to_720p_tail_discarded={:.2} MiB",
            mb(writer.reclaimed_tail_bytes())
        );
        print_stats("4k_to_720p_after_240f", frames.committed_bytes());
        for _ in 0..6 {
            writer.write_video(pic4k, 3840, 2160, &mut scratch).unwrap();
            assert_eq!(
                frames.take_stream(|w, h, _, pic| (w, h, pic.unwrap().y[0])),
                Some((3840, 2160, 77))
            );
        }
        print_stats("4k_restored", frames.committed_bytes());
    }

    // 4. Four simultaneous 1080p streams
    {
        let mut streams = Vec::new();
        for _ in 0..4 {
            let f = Frames::create_i420(3840, 2160).expect("create 4-stream");
            let w = Writer::open(&f.path().unwrap()).expect("open 4-stream");
            streams.push((f, w));
        }
        let (y, u, v) = make_i420(1920, 1080, 11);
        let pic = I420 {
            width: 1920,
            height: 1080,
            y: &y,
            u: &u,
            v: &v,
            strides: [1920, 960, 960],
            color: Default::default(),
        };
        let mut scratch = Vec::new();
        for _ in 0..30 {
            for (f, w) in &mut streams {
                w.write_video(pic, 1920, 1080, &mut scratch).unwrap();
                let _ = f.take_stream(|width, height, _, _| (width, height));
            }
        }
        let total_shm: usize = streams.iter().map(|(f, _)| f.committed_bytes()).sum();
        print_stats("four_streams_1080p", total_shm);
        drop(streams);
        print_stats("after_four_streams_closed", 0);
    }

    // 5. 50 open/close cycles
    {
        let before = process_stats::current_process();
        let (y, u, v) = make_i420(1280, 720, 33);
        let pic = I420 {
            width: 1280,
            height: 720,
            y: &y,
            u: &u,
            v: &v,
            strides: [1280, 640, 640],
            color: Default::default(),
        };
        let mut scratch = Vec::new();
        for _ in 0..50 {
            let f = Frames::create_i420(3840, 2160).expect("cycle create");
            let mut w = Writer::open(&f.path().unwrap()).expect("cycle open");
            for _ in 0..4 {
                w.write_video(pic, 1280, 720, &mut scratch).unwrap();
                let _ = f.take_stream(|width, height, _, _| (width, height));
            }
        }
        let after = process_stats::current_process();
        if let (Some(b), Some(a)) = (before, after) {
            println!(
                "CYCLES_50  | priv_delta={:+.2} MiB | ws_delta={:+.2} MiB | handle_delta={:+}",
                mb(a.private_bytes) - mb(b.private_bytes),
                mb(a.working_set_bytes) - mb(b.working_set_bytes),
                a.handle_count as i64 - b.handle_count as i64
            );
        }
        print_stats("after_50_open_close_cycles", 0);
    }

    // 6. H264 encode + decode + loss recovery latency (720p)
    {
        let (w, h) = (1280u32, 720u32);
        let mut encoder =
            Encoder::new(Codec::H264, w, h, 60, 4000, Effort::Fastest, false).expect("H264 enc");
        let mut decoder = Decoder::with_threads(Codec::H264, 4).expect("H264 dec");
        let (y, u, v) = make_i420(w, h, 88);
        let pic = I420 {
            width: w,
            height: h,
            y: &y,
            u: &u,
            v: &v,
            strides: [w, w / 2, w / 2],
            color: Default::default(),
        };

        let t0 = Instant::now();
        let idr = encoder
            .encode_picture(&pic, 0, true)
            .expect("idr")
            .expect("idr frame");
        let first_pic = decoder.decode(idr.data).expect("decode idr");
        assert!(first_pic.is_some());
        let ttff = t0.elapsed();

        let mut encoded = Vec::with_capacity(60);
        for i in 1..=60u64 {
            let f = encoder
                .encode_picture(&pic, i * 1500, false)
                .expect("p")
                .expect("p frame");
            encoded.push(f.data.to_vec());
        }
        let dec_start = Instant::now();
        let mut decoded = 0u32;
        for data in &encoded {
            if decoder.decode(data).expect("dec p").is_some() {
                decoded += 1;
            }
            while let Ok(Some(_)) = decoder.receive() {
                decoded += 1;
            }
        }
        let dec_elapsed = dec_start.elapsed();
        let dec_fps = decoded as f64 / dec_elapsed.as_secs_f64().max(1e-6);

        // Simulate keyframe recovery after flushing decoder
        let rec_start = Instant::now();
        decoder.flush();
        let idr2 = encoder
            .encode_picture(&pic, 62 * 1500, true)
            .expect("idr2")
            .expect("idr2 frame");
        let recovered = decoder.decode(idr2.data).expect("decode idr2");
        assert!(recovered.is_some());
        let rec_latency = rec_start.elapsed();

        println!(
            "CODEC_H264 | 720p ttff={:.2} ms | decode_fps={:.1} ({decoded}/60 in {:.1} ms) | flush_idr_recovery={:.2} ms",
            ttff.as_secs_f64() * 1000.0,
            dec_fps,
            dec_elapsed.as_secs_f64() * 1000.0,
            rec_latency.as_secs_f64() * 1000.0
        );
        print_stats("after_h264_720p_codec", 0);
    }

    // Small settle check
    std::thread::sleep(Duration::from_millis(50));
    print_stats("suite_end", 0);
}

/// Concurrent decoder -> shared slots -> full resolution RGBA. No network,
/// audio, UI or worker processes. Same pre-encoded changing stimulus every lap.
#[test]
#[ignore]
fn parallel_playback() {
    for (width, height, n, seconds) in [
        (1280u32, 720u32, 1, 3),
        (1920, 1080, 1, 3),
        (3840, 2160, 1, 3),
        (1280, 720, 2, 3),
        (1280, 720, 4, 3),
    ] {
        let seconds = if n == 2 {
            std::env::var("YAPFAST_MEASURE_SECONDS")
                .ok()
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(seconds)
                .clamp(3, 180)
        } else {
            seconds
        };
        let mut encoder =
            Encoder::new(Codec::H264, width, height, 30, 8000, Effort::Fastest, false).unwrap();
        let mut packets = Vec::new();
        for i in 0..15 {
            let (y, u, v) = make_i420(width, height, if i % 2 == 0 { 40 + i } else { 180 + i });
            let pic = I420 {
                width,
                height,
                y: &y,
                u: &u,
                v: &v,
                strides: [width, width / 2, width / 2],
                color: Default::default(),
            };
            packets.push(
                encoder
                    .encode_picture(&pic, u64::from(i) * 3000, i == 0)
                    .unwrap()
                    .unwrap()
                    .data
                    .to_vec(),
            );
        }
        drop(encoder);
        let start = Instant::now();
        let cpu = process_stats::current_process().unwrap().cpu_time;
        std::thread::scope(|scope| {
            for id in 0..n {
                let packets = &packets;
                scope.spawn(move || {
                    let frames = Frames::create_i420(3840, 2160).unwrap();
                    let mut writer = Writer::open(&frames.path().unwrap()).unwrap();
                    let mut decoder = Decoder::with_threads(Codec::H264, 2).unwrap();
                    let mut rgba = vec![0u8; (width * height * 4) as usize];
                    let mut scratch = Vec::new();
                    let mut changes = 0;
                    let mut previous = None;
                    let mut first = Duration::ZERO;
                    for i in 0..seconds * 30 {
                        let t = start + Duration::from_secs_f64(f64::from(i) / 30.);
                        std::thread::sleep(t.saturating_duration_since(Instant::now()));
                        let pic = decoder
                            .decode(&packets[i as usize % packets.len()])
                            .unwrap()
                            .unwrap();
                        writer
                            .write_video(pic.i420(), width, height, &mut scratch)
                            .unwrap();
                        let pixel = frames
                            .take_stream(|w, h, _, p| {
                                assert_eq!((w, h), (width, height));
                                p.unwrap().to_rgba(&mut scratch, &mut rgba, w, h);
                                rgba[4]
                            })
                            .unwrap();
                        assert!(pixel.abs_diff(rgba[rgba.len() - 4]) <= 8);
                        assert_eq!(pixel > 110, (i % 15) % 2 == 1);
                        changes += usize::from(previous != Some(pixel));
                        previous = Some(pixel);
                        if i == 0 {
                            first = start.elapsed();
                        }
                        if id == 0 && (i == 29 || i % 300 == 299) {
                            print_stats("playing", frames.committed_bytes());
                        }
                    }
                    assert!(changes >= (seconds * 15) as usize);
                    assert_eq!(frames.taken_frames() as u32, seconds * 30);
                    println!(
                        "LAYER {id} pixel_changes={changes} first_ms={:.2} usable={} overwrites={} rgba_capacity={}",
                        first.as_secs_f64() * 1000.,
                        frames.taken_frames(),
                        writer.overwritten_frames(),
                        rgba.capacity()
                    );
                });
            }
        });
        let elapsed = start.elapsed();
        println!(
            "PLAY {n}x{height} wall_ms={} cpu_ms={}",
            elapsed.as_millis(),
            (process_stats::current_process().unwrap().cpu_time - cpu).as_millis()
        );
        print_stats("closed", 0);
    }
}
