//! End-to-end verification for incoming Go Live stream resilience (SF-01..SF-03):
//! - SF-01: HEVC repeated IDRs and packet-loss + PLI recovery IDRs with SPS frame reordering
//! - SF-02: Mid-stream SFU simulcast SSRC switch (`5001 -> 5011`) without reopening
//! - SF-03: 10-bit HEVC Main 10 HDR decodes natively without reopening
//! - Uninterrupted Opus stream audio and concurrent second watched stream throughout.

#![cfg(feature = "discord")]

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

#[path = "../../../testing/dual_stream.rs"]
mod fixture;
use fixture::{DualStreamServer, moving_tracks};
use yapfast_core::{
    decode::{DECODES, Decoder, is_unsupported_format},
    stream_worker::{Report, Worker, validates_layer},
    yapfast_discord::{
        opus,
        rtp::Codec,
        stream::StreamServer,
        stream_connection::{Link, StreamReceiver},
    },
};

#[test]
#[ignore = "set YAPFAST_STREAM_WORKER to the built Yapfast executable"]
fn watched_video_keeps_showing_frames_after_unrepaired_packet_loss() {
    assert!(std::env::var_os("YAPFAST_STREAM_WORKER").is_some());
    let fake = DualStreamServer::with_tracks(None);
    assert_video_continues(
        &fake.server_for("1400000000000000066", "sess-stalled-hevc"),
        "H265",
    );
    assert_video_continues(
        &fake.server_for("1400000000000000044", "sess-lossy-h264"),
        "H264",
    );
}

fn assert_video_continues(server: &StreamServer, codec: &str) {
    let (_worker, frames, mut reports) = Worker::watch(server, None, true, 0.0, false).unwrap();
    let started = Instant::now();
    let mut previous = None::<Instant>;
    let mut largest_gap = Duration::ZERO;
    let mut pictures_during_loss = std::collections::HashSet::new();
    let mut pictures_after_recovery = std::collections::HashSet::new();
    let mut stats_reports = 0;
    while started.elapsed() < Duration::from_secs(5) {
        if let Some(samples) = frames.take_stream(|_, _, pixels, _| {
            // A repeated old picture would count as a publish but not as moving video.
            pixels
                .iter()
                .step_by(67)
                .fold(0u64, |hash, &byte| hash.rotate_left(5) ^ u64::from(byte))
        }) {
            let now = Instant::now();
            if let Some(last) = previous.replace(now) {
                largest_gap = largest_gap.max(now - last);
            }
            if (Duration::from_millis(2230)..Duration::from_secs(3)).contains(&started.elapsed()) {
                pictures_during_loss.insert(samples);
            } else if started.elapsed() >= Duration::from_millis(3400) {
                pictures_after_recovery.insert(samples);
            }
        }
        while let Ok(report) = reports.try_recv() {
            match report {
                Report::Watching(stats) => {
                    assert_eq!(stats.codec, codec);
                    stats_reports += 1;
                }
                Report::WatchReconnecting
                | Report::ReconnectWatch { .. }
                | Report::Ended { .. } => {
                    panic!("{codec} should keep playing in place: {report:?}");
                }
                _ => {}
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    eprintln!(
        "{codec} gap_ms={} during_loss={} after_recovery={} reports={stats_reports}",
        largest_gap.as_millis(),
        pictures_during_loss.len(),
        pictures_after_recovery.len()
    );
    assert!(stats_reports >= 3);
    assert_eq!(
        pictures_during_loss.len(),
        0,
        "{codec} must hold the last clean picture during missing-IDR packet loss instead of publishing corrupt frames"
    );
    assert!(
        pictures_after_recovery.len() >= 8,
        "{codec} must resume moving video cleanly once a recovery IDR arrives ({} distinct frames)",
        pictures_after_recovery.len()
    );
}

#[test]
#[ignore = "set YAPFAST_STREAM_WORKER to the built Yapfast executable"]
fn watched_video_reopens_when_packets_cannot_form_pictures() {
    assert!(std::env::var_os("YAPFAST_STREAM_WORKER").is_some());
    let fake = DualStreamServer::with_tracks(None);
    let h264 = fake.server_for("1400000000000000055", "sess-stalled-h264");
    let (h264_worker, _frames, mut reports) = Worker::watch(&h264, None, true, 0.0, false).unwrap();
    let started = Instant::now();
    let mut showing = false;
    let reconnect = loop {
        assert!(
            started.elapsed() < Duration::from_secs(8),
            "H264 watch did not reconnect"
        );
        match reports.try_recv() {
            Ok(Report::Streaming) => showing = true,
            Ok(Report::ReconnectWatch { reason }) => break reason,
            Ok(Report::Ended { error }) => panic!("H264 watch ended early: {error:?}"),
            _ => std::thread::sleep(Duration::from_millis(10)),
        }
    };
    eprintln!("stalled_after_ms={}", started.elapsed().as_millis());
    assert!(showing && reconnect.contains("stalled"), "{reconnect}");
    drop(h264_worker);

    let (_worker, frames, _reports) = Worker::watch(&h264, None, true, 0.0, false).unwrap();
    let reopened = Instant::now();
    while frames.take_stream(|_, _, _, _| ()).is_none() {
        assert!(
            reopened.elapsed() < Duration::from_secs(3),
            "fresh H264 watch stayed frozen"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    eprintln!("fresh_picture_ms={}", reopened.elapsed().as_millis());
}

struct WatchedMetrics {
    layers: Vec<u32>,
    pictures_phase1: usize,
    pictures_phase2: usize,
    pictures_phase3: usize,
    pictures_after_rollovers: usize,
    audio_decoded: usize,
    audio_errors: usize,
    max_audio_gap_ms: u128,
    saw_h265: bool,
    saw_h264: bool,
    saw_unsupported_format: bool,
}

fn watch_for_duration(server: StreamServer, duration: Duration) -> WatchedMetrics {
    let mut receiver =
        StreamReceiver::start_checked(server, DECODES.to_vec(), validates_layer).unwrap();
    receiver.track_decoded();
    let sounds = receiver.take_sounds().unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let audio_decoded = Arc::new(AtomicUsize::new(0));
    let audio_errors = Arc::new(AtomicUsize::new(0));
    let max_gap_ms = Arc::new(AtomicUsize::new(0));

    let audio_thread = {
        let stop = stop.clone();
        let audio_decoded = audio_decoded.clone();
        let audio_errors = audio_errors.clone();
        let max_gap_ms = max_gap_ms.clone();
        std::thread::spawn(move || {
            let mut opus_dec = opus::Decoder::new(2).unwrap();
            let mut pcm = vec![0i16; 48 * 120 * 2];
            let mut last_packet_at: Option<Instant> = None;
            while !stop.load(Ordering::Relaxed) {
                match sounds.recv_timeout(Duration::from_millis(50)) {
                    Ok(packet) => {
                        let now = Instant::now();
                        if let Some(prev) = last_packet_at {
                            let gap = now.duration_since(prev).as_millis() as usize;
                            max_gap_ms.fetch_max(gap, Ordering::Relaxed);
                        }
                        last_packet_at = Some(now);
                        match opus_dec.decode(&packet.data, &mut pcm, false) {
                            Ok(samples) if samples > 0 => {
                                audio_decoded.fetch_add(1, Ordering::Relaxed);
                            }
                            _ => {
                                audio_errors.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
        })
    };

    let started = Instant::now();
    let mut decoder: Option<Decoder> = None;
    let mut waiting = true;
    let mut consecutive_failures = 0u32;
    let mut layer = None;
    let mut last_picture = None;
    let mut max_picture_gap = Duration::ZERO;
    let mut metrics = WatchedMetrics {
        layers: Vec::new(),
        pictures_phase1: 0,
        pictures_phase2: 0,
        pictures_phase3: 0,
        pictures_after_rollovers: 0,
        audio_decoded: 0,
        audio_errors: 0,
        max_audio_gap_ms: 0,
        saw_h265: false,
        saw_h264: false,
        saw_unsupported_format: false,
    };

    while started.elapsed() < duration {
        if let Link::Ended(reason) = receiver.link() {
            panic!("stream connection ended unexpectedly: {reason}");
        }
        let Some(frame) = receiver.next(Duration::from_millis(50)) else {
            continue;
        };
        assert_eq!(frame.connection, 1, "rejoined during playback");
        if layer.replace(frame.ssrc) != Some(frame.ssrc) {
            decoder = None;
            waiting = true;
        }
        let codec_changed = decoder
            .as_ref()
            .is_none_or(|current| current.codec() != frame.codec);
        if (waiting || codec_changed) && !frame.keyframe {
            continue;
        }
        if codec_changed {
            decoder = Some(Decoder::new(frame.codec).unwrap());
        }
        waiting = false;
        match decoder.as_mut().unwrap().decode(&frame.data) {
            Ok(Some(picture)) => {
                assert!(picture.width >= 160 && picture.height >= 90);
                consecutive_failures = 0;
                receiver.note_decoded();
                let now = started.elapsed();
                if let Some(last) = last_picture.replace(now) {
                    max_picture_gap = max_picture_gap.max(now - last);
                }
                if metrics.layers.last() != Some(&frame.ssrc) {
                    metrics.layers.push(frame.ssrc);
                }

                match frame.codec {
                    Codec::H265 => metrics.saw_h265 = true,
                    Codec::H264 => metrics.saw_h264 = true,
                    _ => {}
                }
                let elapsed = started.elapsed();
                if elapsed >= Duration::from_millis(10_900) {
                    metrics.pictures_after_rollovers += 1;
                }
                if elapsed < Duration::from_millis(1200) {
                    metrics.pictures_phase1 += 1;
                } else if elapsed < Duration::from_millis(3400) {
                    metrics.pictures_phase2 += 1;
                } else {
                    metrics.pictures_phase3 += 1;
                }
            }
            Ok(None) => {}
            Err(error) => {
                consecutive_failures += 1;
                if is_unsupported_format(&error) {
                    metrics.saw_unsupported_format = true;
                    decoder = None;
                    waiting = true;
                    receiver.reject_codec();
                    continue;
                }
                if frame.codec != Codec::H264 || consecutive_failures >= 3 {
                    decoder = None;
                    waiting = true;
                }
                receiver.request_keyframe();
            }
        }
    }

    stop.store(true, Ordering::Relaxed);
    audio_thread.join().unwrap();
    assert_eq!(receiver.connection(), 1);
    eprintln!(
        "decoded layers={:?} largest_gap_ms={}",
        metrics.layers,
        max_picture_gap.as_millis()
    );
    metrics.audio_decoded = audio_decoded.load(Ordering::Relaxed);
    metrics.audio_errors = audio_errors.load(Ordering::Relaxed);
    metrics.max_audio_gap_ms = max_gap_ms.load(Ordering::Relaxed) as u128;
    metrics
}

#[test]
fn watched_streams_survive_hevc_idrs_loss_simulcast_switch_and_10bit_fallback_without_rejoin() {
    let fake = DualStreamServer::with_tracks(None);

    // Part A: Bob (HEVC 2nd IDR + packet loss + PLI recovery + simulcast SSRC switch 5001->5011)
    // watched concurrently alongside Carol (second independent stream) on a single session!
    let bob_server = fake.server_for("1400000000000000099", "sess-bob");
    let carol_server = fake.server_for("1400000000000000088", "sess-carol");

    let bob_handle =
        std::thread::spawn(move || watch_for_duration(bob_server, Duration::from_millis(12_300)));
    let carol_handle =
        std::thread::spawn(move || watch_for_duration(carol_server, Duration::from_millis(12_300)));

    let bob = bob_handle.join().unwrap();
    let carol = carol_handle.join().unwrap();

    eprintln!(
        "Bob (HEVC+loss+simulcast): p1={} p2={} p3={} last={} audio={} max_gap={}ms",
        bob.pictures_phase1,
        bob.pictures_phase2,
        bob.pictures_phase3,
        bob.pictures_after_rollovers,
        bob.audio_decoded,
        bob.max_audio_gap_ms
    );
    eprintln!(
        "Carol (2nd stream):        p1={} p2={} p3={} last={} audio={} max_gap={}ms",
        carol.pictures_phase1,
        carol.pictures_phase2,
        carol.pictures_phase3,
        carol.pictures_after_rollovers,
        carol.audio_decoded,
        carol.max_audio_gap_ms
    );

    assert_eq!(bob.layers, [5001, 5011, 5013, 5015, 5017, 5019, 5021]);
    assert_eq!(carol.layers, [6001]);
    assert!(bob.saw_h265, "Bob streamed in HEVC");
    assert!(bob.pictures_phase1 >= 15, "Bob decoded initial HEVC frames");
    assert!(
        bob.pictures_phase2 >= 25,
        "Bob kept advancing past 2nd HEVC IDR and packet-loss PLI recovery ({})",
        bob.pictures_phase2
    );
    assert!(
        bob.pictures_phase3 >= 30,
        "Bob kept advancing after simulcast SSRC switch 5001->5011 without rejoin ({})",
        bob.pictures_phase3
    );
    // The last unannounced layer arrives at 10.9 s. Require advancing video,
    // not just packets or an unchanged last picture.
    assert!(
        bob.pictures_after_rollovers >= 6 && !bob.saw_h264 && carol.pictures_after_rollovers >= 20,
        "picture progression after five SSRC changes (Bob={}, Carol={})",
        bob.pictures_after_rollovers,
        carol.pictures_after_rollovers
    );
    assert!(
        bob.audio_decoded >= 220 && bob.audio_errors == 0 && bob.max_audio_gap_ms < 250,
        "Bob stream audio stayed uninterrupted (decoded={}, errors={}, max_gap={}ms)",
        bob.audio_decoded,
        bob.audio_errors,
        bob.max_audio_gap_ms
    );

    assert!(
        carol.pictures_phase1 >= 15 && carol.pictures_phase2 >= 35 && carol.pictures_phase3 >= 40,
        "Second concurrent stream (Carol) kept advancing throughout"
    );
    assert!(
        carol.audio_decoded >= 220 && carol.audio_errors == 0 && carol.max_audio_gap_ms < 250,
        "Second concurrent stream audio stayed uninterrupted"
    );

    // Part B: Dave (10-bit HEVC Main 10 HDR -> decoded natively in H265 without fallback)
    // watched concurrently alongside Carol2 without recreating StreamReceiver!
    let dave_server = fake.server_for("1400000000000000077", "sess-dave");
    let carol2_server = fake.server_for("1400000000000000088", "sess-carol2");

    let dave_handle =
        std::thread::spawn(move || watch_for_duration(dave_server, Duration::from_millis(3200)));
    let carol2_handle =
        std::thread::spawn(move || watch_for_duration(carol2_server, Duration::from_millis(3200)));

    let dave = dave_handle.join().unwrap();
    let carol2 = carol2_handle.join().unwrap();

    let dave_total = dave.pictures_phase1 + dave.pictures_phase2 + dave.pictures_phase3;
    let carol2_total = carol2.pictures_phase1 + carol2.pictures_phase2 + carol2.pictures_phase3;
    eprintln!(
        "Dave (10-bit HDR native):   total={} unsupported={} h265={} h264={} audio={} max_gap={}ms",
        dave_total,
        dave.saw_unsupported_format,
        dave.saw_h265,
        dave.saw_h264,
        dave.audio_decoded,
        dave.max_audio_gap_ms
    );

    assert!(
        !dave.saw_unsupported_format,
        "Dave must decode 10-bit HEVC Main 10 natively without unsupported-format fallback"
    );
    assert!(
        dave.saw_h265 && dave_total >= 45,
        "Dave decoded 10-bit HEVC natively and kept advancing ({dave_total} pictures)"
    );
    assert!(
        dave.audio_decoded >= 110 && dave.audio_errors == 0 && dave.max_audio_gap_ms < 350,
        "Dave audio continued during 10-bit HEVC playback (decoded={}, max_gap={}ms)",
        dave.audio_decoded,
        dave.max_audio_gap_ms
    );
    assert!(
        carol2_total >= 55 && carol2.audio_decoded >= 110,
        "Second stream worked alongside 10-bit HEVC playback"
    );
}

#[test]
fn moving_720p_survives_missing_idr_then_full_1080p_promotion() {
    let dir = moving_tracks();
    let fake = DualStreamServer::with_tracks(Some(dir.path()));
    let target = fake.server_for("1400000000000000033", "test-full");
    let second = fake.server_for("1400000000000000088", "test-independent");
    std::thread::scope(|scope| {
        let sibling = scope.spawn(|| watch_for_duration(second, Duration::from_secs(4)));
        let receiver =
            StreamReceiver::start_checked(target, DECODES.to_vec(), validates_layer).unwrap();
        let deadline = Instant::now() + Duration::from_secs(6);
        let mut decoder = Decoder::with_threads(Codec::H264, 1).unwrap();
        let mut previous = None;
        let mut old_changes = 0;
        let mut new_changes = 0;
        let mut resumed = None;
        let mut upgraded = false;
        let mut last_old = None;
        while new_changes < 5 {
            assert!(
                Instant::now() < deadline,
                "old={old_changes} upgraded={upgraded} new={new_changes} stats={:?}",
                receiver.transport_stats()
            );
            if old_changes >= 18 && resumed.is_none() {
                while receiver.transport_stats().blocked_promotions == 0 {
                    assert!(
                        Instant::now() < deadline,
                        "no Full; queued={} stats={:?}",
                        receiver.pending_frames(),
                        receiver.transport_stats()
                    );
                    std::thread::sleep(Duration::from_millis(2));
                }
                eprintln!(
                    "blocked_promotions={} queued={}",
                    receiver.transport_stats().blocked_promotions,
                    receiver.pending_frames()
                );
                resumed = Some(Instant::now());
            }
            let Some(frame) = receiver.next(Duration::from_millis(50)) else {
                continue;
            };
            assert_eq!(frame.connection, 1);
            if !upgraded && frame.ssrc == 8011 {
                assert!(frame.keyframe && resumed.is_some());
                upgraded = true;
                decoder = Decoder::with_threads(Codec::H264, 1).unwrap();
                previous = None;
            }
            let picture = decoder.decode(&frame.data).unwrap().unwrap();
            let pixel = picture.i420().y[0];
            let changed = previous
                .replace(pixel)
                .is_some_and(|p| pixel.abs_diff(p) > 100);
            if upgraded {
                assert_eq!(
                    (frame.ssrc, picture.width, picture.height),
                    (8011, 1920, 1080)
                );
                if let Some(old) = last_old.take() {
                    eprintln!(
                        "old_changes={old_changes} usable_after_drain_ms={} switch_gap_ms={}",
                        resumed.unwrap().elapsed().as_millis(),
                        Instant::now().duration_since(old).as_millis()
                    );
                }
                new_changes += usize::from(changed);
            } else {
                assert_eq!(
                    (frame.ssrc, picture.width, picture.height),
                    (8001, 1280, 720)
                );
                last_old = Some(Instant::now());
                old_changes += usize::from(changed);
            }
        }
        assert!(old_changes >= 40);
        let sibling = sibling.join().unwrap();
        assert!(
            sibling.pictures_phase2 >= 35
                && sibling.audio_decoded >= 140
                && sibling.audio_errors == 0
                && sibling.max_audio_gap_ms < 250
        );
    });
}

#[cfg(windows)]
#[test]
#[ignore = "requires a matching test-fixtures worker with loopback audio isolation"]
fn four_workers_static_resume_slow_reader_and_replay() {
    use yapfast_core::{
        process_stats::{ProcessMemory, current_process, process_by_pid},
        stream_worker::flush_worker_shutdowns,
    };
    assert!(std::env::var_os("YAPFAST_STREAM_WORKER").is_some());
    assert!(std::env::var_os("YAPFAST_TEST_AUDIO").is_none());
    fn sample(label: &str, stats: ProcessMemory) {
        eprintln!(
            "{label} private={} working={} handles={} cpu_ms={}",
            stats.private_bytes,
            stats.working_set_bytes,
            stats.handle_count,
            stats.cpu_time.as_millis()
        );
    }
    let dir = moving_tracks();
    let fake = DualStreamServer::with_tracks(Some(dir.path()));
    let clip = dir.path().join("test-replay.mp4");
    let mut saved = false;
    let mut requested = false;
    let mut counts = [0; 4];
    let mut first = [None; 4];
    let mut paused = false;
    let mut zero = false;
    let mut resumed = None;
    let mut saw_b = false;
    let mut saw_high = false;
    let mut sampled = false;
    let mut active = Vec::new();
    sample("before", current_process().unwrap());
    let start = Instant::now();
    for id in [22, 33, 88, 77] {
        let server = fake.server_for(&format!("14000000000000000{id}"), "fake-four");
        active.push(Worker::watch(&server, None, false, 1.0, false).unwrap());
    }
    let pids = active
        .iter()
        .map(|(worker, _, _)| worker.pid())
        .collect::<Vec<_>>();
    active[2].0.set_replay_enabled(true).unwrap();
    while start.elapsed() < Duration::from_secs(7) {
        let ms = start.elapsed().as_millis();
        if !paused && counts[0] >= 3 {
            active[0].1.set_watch_visible(false);
            paused = true;
        }
        if paused && ms >= 4250 && resumed.is_none() {
            active[0].1.set_watch_visible(true);
            resumed = Some(Instant::now());
        }
        if ms > 5000 && !requested {
            active[2].0.save_clip(clip.clone()).unwrap();
            requested = true;
        }
        if ms >= 6000 && !sampled {
            sample("parent", current_process().unwrap());
            for (i, pid) in pids.iter().copied().enumerate() {
                sample(&format!("worker{i}"), process_by_pid(pid).unwrap());
            }
            sampled = true;
        }
        for (i, (_, frames, reports)) in active.iter_mut().enumerate() {
            while let Ok(report) = reports.try_recv() {
                match report {
                    Report::Watching(s) => {
                        assert_eq!(s.publish_errors, 0);
                        if i == 2
                            && s.consumed_fps == 0
                            && s.decoded_fps > 0
                            && (1200..4000).contains(&ms)
                        {
                            zero = true;
                            assert_eq!(s.fps, 0);
                        }
                        eprintln!(
                            "worker{i} t={ms} {}x{} decoded={} published={} taken={} fps={} age={} overwritten={} phase={:?}",
                            s.width,
                            s.height,
                            s.decoded_frames,
                            s.published_frames,
                            s.consumed_frames,
                            s.fps,
                            s.frame_age_ms,
                            s.overwritten_frames,
                            s.phase
                        );
                    }
                    Report::ClipSaved { path, duration_ms } => {
                        assert_eq!(path, clip);
                        let metadata = std::fs::metadata(&path).unwrap();
                        assert!(duration_ms > 1000 && metadata.len() > 1024);
                        eprintln!("replay_saved_ms={duration_ms} bytes={}", metadata.len());
                        saved = true;
                    }
                    Report::ClipFailed { .. }
                    | Report::Ended { .. }
                    | Report::ReconnectWatch { .. } => {
                        panic!("worker{i} unexpectedly failed: {report:?}")
                    }
                    _ => {}
                }
            }
            if (i == 0 && paused && resumed.is_none()) || (i == 2 && (1000..4000).contains(&ms)) {
                continue;
            }
            if let Some((w, h, y)) = frames.take_stream(|w, h, _, p| (w, h, p.unwrap().y[0])) {
                first[i].get_or_insert(ms);
                counts[i] += 1;
                if i == 0 && !paused {
                    assert!(y.abs_diff(42) < 5);
                }
                if i == 0 && resumed.is_some() {
                    assert!(y.abs_diff(198) < 5, "old A escaped after hidden B: {y}");
                }
                if i == 0 && !saw_b && y.abs_diff(198) < 5 {
                    eprintln!(
                        "fresh_static_b_ms={}",
                        resumed.unwrap().elapsed().as_millis()
                    );
                    saw_b = true;
                }
                if i == 1 && (w, h) == (1920, 1080) {
                    saw_high = true;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(4));
    }
    eprintln!("counts={counts:?} first_ms={first:?}");
    let end = Instant::now();
    drop(active);
    let returned = end.elapsed();
    flush_worker_shutdowns(Duration::from_secs(4));
    assert!(pids.into_iter().all(|pid| process_by_pid(pid).is_none()));
    eprintln!(
        "drop_us={} cleaned_ms={}",
        returned.as_micros(),
        end.elapsed().as_millis()
    );
    sample("closed", current_process().unwrap());
    assert!(
        saw_b && saw_high && zero && saved,
        "static={saw_b} upgrade={saw_high} stopped_fps={zero} clip={saved}"
    );
    assert!(counts[1] > 120 && counts[2] > 60 && counts[3] > 120);
}
