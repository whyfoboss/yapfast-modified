//! Repeatable P0 / P headless Skia baseline scenarios (run individually with
//! `--ignored --nocapture --test-threads=1`). Uses synthetic fixtures only.

use super::*;
use slint::platform::WindowEvent;
use std::collections::HashSet;
use std::time::{Duration, Instant};
use yapfast_core::{
    activity::MediaTrack,
    activity::windows_smtc::{SmtcController, clean_source_name},
    chat::{Attachment, ChatMessage, Picture, Pixels, Placement},
    frames::{Frames, Writer},
    picture::I420,
    process_stats,
    voice::{Participant, Watching},
};

struct SyntheticFeed {
    frames: Arc<Frames>,
    writer: Writer,
    width: u32,
    height: u32,
    y: Vec<u8>,
    uv: Vec<u8>,
}

impl SyntheticFeed {
    fn new(width: u32, height: u32) -> Self {
        let frames = Arc::new(Frames::create_i420(width, height).unwrap());
        let writer = Writer::open(&frames.path().unwrap()).unwrap();
        let n = (width * height) as usize;
        Self {
            frames,
            writer,
            width,
            height,
            y: vec![0; n],
            uv: vec![128; n / 4],
        }
    }

    fn send(&mut self, level: u8) {
        self.y.fill(level);
        let (width, height) = (self.width, self.height);
        self.writer
            .write_video(
                I420 {
                    width,
                    height,
                    y: &self.y,
                    u: &self.uv,
                    v: &self.uv,
                    strides: [width, width / 2, width / 2],
                    color: Default::default(),
                },
                width,
                height,
                &mut Vec::new(),
            )
            .unwrap();
    }
}

fn pump(ms: u64) {
    slint::Timer::single_shot(Duration::from_millis(ms), || {
        let _ = slint::quit_event_loop();
    });
    let _ = slint::run_event_loop();
}

fn boot_skia() -> (YapfastWindow, Rc<RefCell<Adapter>>, tempfile::TempDir) {
    let _ = slint::platform::set_platform(Box::new(i_slint_backend_testing::TestingBackend::new(
        i_slint_backend_testing::TestingBackendOptions {
            mock_time: false,
            threading: true,
            renderer_name: Some("skia".into()),
        },
    )));
    let directory = tempfile::tempdir().unwrap();
    let window = classic_window();
    let adapter = Adapter::new(
        Arc::new(BackgroundRuntime::new().unwrap()),
        directory.path().into(),
        &window,
    )
    .unwrap();
    bind_callbacks(&window, &adapter);
    window.invoke_explore_preview();
    window.global::<I18n>().set_ru(false);
    window.set_own_title_bar(true);
    window.show().unwrap();
    window
        .window()
        .set_size(slint::LogicalSize::new(1280.0, 800.0));
    pump(60);
    (window, adapter, directory)
}

#[derive(Clone, Copy, Default)]
struct Sample {
    private_bytes: u64,
    ws_bytes: u64,
    handles: u32,
    workers_private: u64,
    workers_count: usize,
    previews_count: usize,
    previews_bytes: usize,
    emoji_bytes: usize,
    decoders: usize,
    converters: usize,
    core_pic_bytes: usize,
    attach_pic_bytes: usize,
}

fn unique_picture_bytes<'a>(pics: impl IntoIterator<Item = &'a Arc<Picture>>) -> usize {
    let mut seen = HashSet::new();
    let mut total = 0usize;
    for pic in pics {
        if seen.insert(Arc::as_ptr(pic) as usize) {
            total = total.saturating_add(pic.rgba.len());
        }
    }
    total
}

fn take_sample(adapter: &Rc<RefCell<Adapter>>) -> Sample {
    let main = process_stats::current_process().unwrap_or_default();
    let mut workers_private = 0u64;
    let mut workers_count = 0usize;
    #[cfg(feature = "discord")]
    for (pid, _) in yapfast_core::stream_worker::active_worker_pids() {
        if let Some(m) = process_stats::process_by_pid(pid) {
            workers_private = workers_private.saturating_add(m.private_bytes);
            workers_count += 1;
        }
    }
    let (previews_count, previews_bytes) = pictures::preview_cache_stats();
    let ad = adapter.borrow();
    let core_pic_bytes = unique_picture_bytes(ad.app.state.pictures.values());
    let attach_pic_bytes = unique_picture_bytes(
        ad.app
            .state
            .messages
            .iter()
            .flat_map(|m| m.attachments.iter())
            .filter_map(|a| a.preview.as_ref()),
    );
    Sample {
        private_bytes: main.private_bytes,
        ws_bytes: main.working_set_bytes,
        handles: main.handle_count,
        workers_private,
        workers_count,
        previews_count,
        previews_bytes,
        emoji_bytes: ad.animations.cache_bytes(),
        decoders: pictures::active_decoder_count(),
        converters: ad.converters.borrow().count(),
        core_pic_bytes,
        attach_pic_bytes,
    }
}

fn mib(b: u64) -> f64 {
    b as f64 / (1024.0 * 1024.0)
}

fn print_sample(scenario: &str, phase: &str, rep: usize, s: Sample) {
    eprintln!(
        "P0 scenario={scenario} phase={phase} rep={rep} priv_mib={:.2} ws_mib={:.2} handles={} workers={} workers_priv_mib={:.2} previews={}({:.2}MiB) emoji_mib={:.2} dec={} conv={} core_pic_mib={:.2} attach_pic_mib={:.2}",
        mib(s.private_bytes),
        mib(s.ws_bytes),
        s.handles,
        s.workers_count,
        mib(s.workers_private),
        s.previews_count,
        mib(s.previews_bytes as u64),
        mib(s.emoji_bytes as u64),
        s.decoders,
        s.converters,
        mib(s.core_pic_bytes as u64),
        mib(s.attach_pic_bytes as u64),
    );
}

fn median_u64(mut vals: Vec<u64>) -> (u64, u64, u64) {
    vals.sort_unstable();
    let min = *vals.first().unwrap_or(&0);
    let max = *vals.last().unwrap_or(&0);
    let med = vals.get(vals.len() / 2).copied().unwrap_or(0);
    (med, min, max)
}

fn synthetic_picture(w: u32, h: u32, seed: u8) -> Arc<Picture> {
    let mut data = vec![0u8; (w * h * 4) as usize];
    for (i, chunk) in data.chunks_exact_mut(4).enumerate() {
        chunk[0] = seed.wrapping_add((i % 251) as u8);
        chunk[1] = seed.wrapping_mul(3).wrapping_add(((i / 17) % 251) as u8);
        chunk[2] = seed.wrapping_add(80);
        chunk[3] = 255;
    }
    Arc::new(Picture {
        width: w,
        height: h,
        rgba: Pixels::new(w, h, data),
        animation: None,
    })
}

fn populate_chat(adapter: &Rc<RefCell<Adapter>>, window: &YapfastWindow, count: usize) {
    let mut ad = adapter.borrow_mut();
    let room = ad
        .app
        .state
        .selected
        .clone()
        .unwrap_or_else(|| "general".into());
    for i in 0..16u8 {
        let url = format!("https://example.invalid/avatar-{i}.png");
        ad.app
            .state
            .pictures
            .insert(url, synthetic_picture(64, 64, i.wrapping_mul(13)));
    }
    let msgs: Vec<Arc<ChatMessage>> = (0..count)
        .map(|i| {
            let attachments = if i % 8 == 0 {
                vec![Attachment {
                    voice_ms: None,
                    voice_waveform: None,
                    name: format!("shot-{i}.png"),
                    size: Some(64 * 64 * 4),
                    image: true,
                    dimensions: Some((320, 180)),
                    preview: Some(synthetic_picture(320, 180, (i as u8).wrapping_mul(7))),
                    preview_failed: false,
                    placement: Placement::Message,
                    spoiler: false,
                    video: false,
                    gif: None,
                    url: Some(Arc::from(format!("https://example.invalid/shot-{i}.png"))),
                    description: None,
                }]
            } else {
                vec![]
            };
            Arc::new(ChatMessage {
                id: format!("m-{i}"),
                item: format!("e:m-{i}"),
                author: format!("User {}", i % 16),
                sender: format!("u{}", i % 16),
                avatar: Some(format!("https://example.invalid/avatar-{}.png", i % 16)),
                body: format!("Synthetic message {i} in {room}: checking scrolling and memory."),
                attachments,
                ..Default::default()
            })
        })
        .collect();
    ad.app.state.messages = Arc::new(msgs);
    ad.app.state.picture_changes = ad.app.state.picture_changes.wrapping_add(1);
    ad.refresh(window);
}

#[test]
#[ignore = "P0 baseline S1: idle populated chat with avatars and attachment previews"]
fn p0_baseline_s1_idle_populated_chat() {
    let (window, adapter, _dir) = boot_skia();
    let mut privs = Vec::new();
    let mut wss = Vec::new();
    let mut scrolls = Vec::new();

    for rep in 0..5usize {
        populate_chat(&adapter, &window, 200);
        pump(150);
        let t0 = Instant::now();
        window
            .window()
            .dispatch_event(WindowEvent::PointerScrolled {
                position: slint::LogicalPosition::new(720.0, 400.0),
                delta_x: 0.0,
                delta_y: 400.0,
            });
        pump(32);
        let scroll_us = t0.elapsed().as_micros() as u64;
        let _ = window.window().take_snapshot();
        let s = take_sample(&adapter);
        if rep >= 2 {
            privs.push(s.private_bytes);
            wss.push(s.ws_bytes);
            scrolls.push(scroll_us);
            print_sample("s1_idle_chat", "settled", rep - 1, s);
            eprintln!(
                "P0 scenario=s1_idle_chat rep={} first_scroll_us={scroll_us}",
                rep - 1
            );
        }
    }
    let (p_med, p_min, p_max) = median_u64(privs);
    let (w_med, w_min, w_max) = median_u64(wss);
    let (s_med, s_min, s_max) = median_u64(scrolls);
    eprintln!(
        "P0_SUMMARY scenario=s1_idle_chat priv_med_mib={:.2} [{:.2}..{:.2}] ws_med_mib={:.2} [{:.2}..{:.2}] scroll_med_us={s_med} [{s_min}..{s_max}]",
        mib(p_med),
        mib(p_min),
        mib(p_max),
        mib(w_med),
        mib(w_min),
        mib(w_max),
    );
    window.hide().unwrap();
}

#[test]
#[ignore = "P0 baseline S2: channel/DM switches, emoji picker open/close, and settle"]
fn p0_baseline_s2_switches_and_pickers() {
    let (window, adapter, _dir) = boot_skia();
    let rooms = ["general", "games", "weekend", "sam", "riley", "party"];
    let mut peaks = Vec::new();
    let mut settled = Vec::new();
    let mut reopen_us = Vec::new();

    for rep in 0..5usize {
        for r in rooms {
            window.invoke_open_conversation(r.into());
            pump(25);
        }
        window.set_emoji_panel_width(498.0);
        let t0 = Instant::now();
        window.invoke_emoji_search("".into());
        pump(40);
        let open_us = t0.elapsed().as_micros() as u64;
        let peak = take_sample(&adapter);
        window.invoke_emoji_picker_closed();
        window.invoke_close_search();
        pump(1200);
        let after = take_sample(&adapter);
        if rep >= 2 {
            peaks.push(peak.private_bytes);
            settled.push(after.private_bytes);
            reopen_us.push(open_us);
            print_sample("s2_switches_pickers", "peak", rep - 1, peak);
            print_sample("s2_switches_pickers", "settled", rep - 1, after);
            eprintln!(
                "P0 scenario=s2_switches_pickers rep={} emoji_open_us={open_us}",
                rep - 1
            );
        }
    }
    let (pk_med, pk_min, pk_max) = median_u64(peaks);
    let (st_med, st_min, st_max) = median_u64(settled);
    let (op_med, op_min, op_max) = median_u64(reopen_us);
    eprintln!(
        "P0_SUMMARY scenario=s2_switches_pickers peak_priv_med_mib={:.2} [{:.2}..{:.2}] settled_priv_med_mib={:.2} [{:.2}..{:.2}] emoji_open_med_us={op_med} [{op_min}..{op_max}]",
        mib(pk_med),
        mib(pk_min),
        mib(pk_max),
        mib(st_med),
        mib(st_min),
        mib(st_max),
    );
    window.hide().unwrap();
}

#[test]
#[ignore = "P0 baseline S3: synthetic tracks, large covers, and theme switches"]
fn p0_baseline_s3_media_and_themes() {
    let (window, adapter, _dir) = boot_skia();
    let (controller, _rx) = SmtcController::channel();
    adapter.borrow_mut().media_controller = Some(controller);
    let themes = [
        "default",
        "midnight",
        "system24",
        "spotify-discord",
        "midnight",
    ];
    let mut privs = Vec::new();

    for rep in 0..5usize {
        for i in 0..20u8 {
            let cover = synthetic_picture(512, 512, i.wrapping_mul(11).wrapping_add(rep as u8));
            games::apply_media_update(
                &mut adapter.borrow_mut(),
                &window,
                Some(MediaTrack {
                    title: format!("Track {i}"),
                    artist: "Synth Artist".into(),
                    album: "Bench".into(),
                    duration_ms: 180_000,
                    position_ms: (i as u64) * 5_000,
                    is_playing: i % 2 == 0,
                    thumbnail: Some(cover),
                    source: Some(clean_source_name("Yandex Music")),
                    requires_music_rpc: false,
                    ..Default::default()
                }),
            );
            window.invoke_choose_ui_theme(themes[(i as usize) % themes.len()].into());
            pump(12);
        }
        games::apply_media_update(&mut adapter.borrow_mut(), &window, None);
        pump(120);
        let s = take_sample(&adapter);
        if rep >= 2 {
            privs.push(s.private_bytes);
            print_sample("s3_media_themes", "settled", rep - 1, s);
        }
    }
    let (p_med, p_min, p_max) = median_u64(privs);
    eprintln!(
        "P0_SUMMARY scenario=s3_media_themes priv_med_mib={:.2} [{:.2}..{:.2}]",
        mib(p_med),
        mib(p_min),
        mib(p_max),
    );
    window.hide().unwrap();
}

fn process_cpu_us() -> Option<u64> {
    process_stats::current_process().map(|m| m.cpu_time.as_micros() as u64)
}

fn percentile_u64(vals: &mut [u64], pct: usize) -> u64 {
    if vals.is_empty() {
        return 0;
    }
    vals.sort_unstable();
    let idx = ((vals.len() * pct).div_ceil(100))
        .saturating_sub(1)
        .min(vals.len() - 1);
    vals[idx]
}

fn feed_frame_observed(
    window: &YapfastWindow,
    adapter: &Rc<RefCell<Adapter>>,
    expected_level: u8,
) -> bool {
    let expected_luma = (((expected_level as f32) - 16.0) * 1.164)
        .round()
        .clamp(0.0, 255.0) as u8;
    let check_img = |img: &slint::Image| -> bool {
        if img.size().width == 0 || img.size().height == 0 {
            return false;
        }
        let Some(buf) = img.to_rgba8() else {
            return false;
        };
        let bytes = buf.as_bytes();
        if bytes.len() < 4 {
            return false;
        }
        let mid = (bytes.len() / 4 / 2) * 4;
        let r = bytes[mid];
        r.abs_diff(expected_luma) <= 4
    };
    let ad = adapter.borrow();
    if ad.models.stream_frames.row_count() > 0 {
        for i in 0..ad.models.stream_frames.row_count() {
            if let Some(img) = ad.models.stream_frames.row_data(i)
                && check_img(&img)
            {
                return true;
            }
        }
    }
    drop(ad);
    check_img(&window.get_watch_frame())
}

#[test]
#[ignore = "P0 baseline S4: 1/2/4 remote streams, event-timed first frame, speaking & viewer ticks"]
fn p0_baseline_s4_multistream_and_voice_ticks() {
    let (window, adapter, _dir) = boot_skia();
    adapter.borrow().converters.borrow_mut().test_event_loop = false;
    let server = adapter.borrow().app.state.servers[0].id.clone();
    window.invoke_navigate_server(server.into());
    let lounge = {
        let state = &adapter.borrow().app.state;
        state
            .rooms
            .iter()
            .find(|r| r.voice && state.in_scope(r))
            .unwrap()
            .id
            .clone()
    };
    window.invoke_select_room(lounge.clone().into());
    window.invoke_open_conversation(lounge.clone().into());
    {
        let mut ad = adapter.borrow_mut();
        let room = ad
            .app
            .state
            .rooms
            .iter_mut()
            .find(|r| r.id == lounge)
            .unwrap();
        let rm = Arc::make_mut(room);
        rm.network = Network::Discord;
        rm.capabilities = Network::Discord.capabilities();
        ad.refresh(&window);
    }

    for count in [1usize, 2, 4] {
        let mut feeds: Vec<SyntheticFeed> =
            (0..count).map(|_| SyntheticFeed::new(640, 360)).collect();
        {
            let mut ad = adapter.borrow_mut();
            let v = &mut ad.app.state.voice;
            v.participants.retain(|p| p.local);
            v.watching.clear();
            for (i, feed) in feeds.iter().enumerate() {
                let id = format!("s{i}");
                v.participants.push(Participant {
                    id: id.clone(),
                    user: format!("Streamer {i}"),
                    person: id.clone(),
                    local: false,
                    muted: false,
                    deafened: false,
                    server_muted: false,
                    server_deafened: false,
                    speaking: false,
                    connected: true,
                    problem: None,
                    avatar: None,
                    color: None,
                    streaming: true,
                    video: None,
                });
                v.watching.push(Watching {
                    user: id,
                    name: format!("Streamer {i}"),
                    opening: false,
                    frames: Some(feed.frames.clone()),
                    viewers: vec!["s0".into()],
                });
            }
            ad.refresh(&window);
        }
        // Trigger real first frame and wait on observed rendered pixels (no fixed sleep).
        let sentinel_level = 140u8.wrapping_add(((count * 17) % 60) as u8);
        let t0 = Instant::now();
        for (i, feed) in feeds.iter_mut().enumerate() {
            let lvl = if i == 0 {
                sentinel_level
            } else {
                90u8.wrapping_add((i * 20) as u8)
            };
            feed.send(lvl);
        }
        let deadline = t0 + Duration::from_secs(3);
        let mut first_frame_us: Option<u64> = None;
        while Instant::now() < deadline {
            pump(2);
            if feed_frame_observed(&window, &adapter, sentinel_level) {
                first_frame_us = Some(t0.elapsed().as_micros() as u64);
                break;
            }
        }
        let active_s = take_sample(&adapter);
        print_sample(&format!("s4_streams_{count}"), "active", 1, active_s);
        eprintln!(
            "P0 scenario=s4_streams_{count} first_frame_us={:?} decoded_present={}",
            first_frame_us,
            first_frame_us.is_some()
        );

        // Warmup before high-resolution voice tick batches.
        for i in 0..50usize {
            let mut ad = adapter.borrow_mut();
            if let Some(p) = ad.app.state.voice.participants.get_mut(1) {
                p.speaking = i % 2 == 0;
            }
            ad.show_voice(&window);
        }

        // Batch A: speaking-only ticks (viewer lists unchanged).
        let mut speak_wall_us = Vec::with_capacity(5);
        let mut speak_cpu_us = Vec::with_capacity(5);
        for _ in 0..5usize {
            let cpu0 = process_cpu_us();
            let tw = Instant::now();
            for i in 0..1000usize {
                let mut ad = adapter.borrow_mut();
                if let Some(p) = ad.app.state.voice.participants.get_mut(1) {
                    p.speaking = i % 2 == 0;
                }
                ad.show_voice(&window);
            }
            speak_wall_us.push(tw.elapsed().as_micros() as u64);
            if let (Some(c0), Some(c1)) = (cpu0, process_cpu_us()) {
                speak_cpu_us.push(c1.saturating_sub(c0));
            }
        }
        // Batch B: non-speaking viewer membership churn.
        let mut viewer_wall_us = Vec::with_capacity(5);
        let mut viewer_cpu_us = Vec::with_capacity(5);
        for _ in 0..5usize {
            let cpu0 = process_cpu_us();
            let tw = Instant::now();
            for i in 0..500usize {
                let mut ad = adapter.borrow_mut();
                if let Some(w0) = ad.app.state.voice.watching.first_mut() {
                    if i % 2 == 0 {
                        w0.viewers = vec!["s0".into()];
                    } else {
                        w0.viewers = vec!["s0".into(), "preview-you".into()];
                    }
                }
                ad.show_voice(&window);
            }
            viewer_wall_us.push(tw.elapsed().as_micros() as u64);
            if let (Some(c0), Some(c1)) = (cpu0, process_cpu_us()) {
                viewer_cpu_us.push(c1.saturating_sub(c0));
            }
        }
        let (sw_med, sw_min, sw_max) = median_u64(speak_wall_us.clone());
        let sw_p95 = percentile_u64(&mut speak_wall_us, 95);
        let (sc_med, _, _) = median_u64(speak_cpu_us);
        let (vw_med, vw_min, vw_max) = median_u64(viewer_wall_us.clone());
        let vw_p95 = percentile_u64(&mut viewer_wall_us, 95);
        let (vc_med, _, _) = median_u64(viewer_cpu_us);
        eprintln!(
            "P0 scenario=s4_streams_{count} speak_1000_wall_us_med={sw_med} [{sw_min}..{sw_max}] p95={sw_p95} cpu_us_med={sc_med} viewer_500_wall_us_med={vw_med} [{vw_min}..{vw_max}] p95={vw_p95} cpu_us_med={vc_med}"
        );

        {
            let mut ad = adapter.borrow_mut();
            ad.app.state.voice.watching.clear();
            ad.app.state.voice.participants.retain(|p| p.local);
            ad.refresh(&window);
        }
        drop(feeds);
        pump(2200);
        let after_s = take_sample(&adapter);
        print_sample(&format!("s4_streams_{count}"), "settled", 1, after_s);
    }
    window.hide().unwrap();
}

#[test]
#[ignore = "P0 baseline S5: minimize/occlude/restore cycles"]
fn p0_baseline_s5_visibility_cycles() {
    let (window, adapter, _dir) = boot_skia();
    populate_chat(&adapter, &window, 120);
    pump(120);
    let mut restored_priv = Vec::new();
    let mut restore_us = Vec::new();

    for rep in 0..5usize {
        {
            let mut ad = adapter.borrow_mut();
            ad.visibility
                .set_test_hidden(Some(visibility::Hidden::Minimized));
            ad.refresh_visibility(&window);
        }
        pump(680);
        let hidden = take_sample(&adapter);
        let t0 = Instant::now();
        {
            let mut ad = adapter.borrow_mut();
            ad.visibility.set_test_hidden(None);
            ad.refresh_visibility(&window);
        }
        pump(40);
        let _ = window.window().take_snapshot();
        let latency_us = t0.elapsed().as_micros() as u64;
        let restored = take_sample(&adapter);
        if rep >= 2 {
            restored_priv.push(restored.private_bytes);
            restore_us.push(latency_us);
            print_sample("s5_visibility", "hidden", rep - 1, hidden);
            print_sample("s5_visibility", "restored", rep - 1, restored);
            eprintln!(
                "P0 scenario=s5_visibility rep={} restore_us={latency_us}",
                rep - 1
            );
        }
    }
    let (p_med, p_min, p_max) = median_u64(restored_priv);
    let (r_med, r_min, r_max) = median_u64(restore_us);
    eprintln!(
        "P0_SUMMARY scenario=s5_visibility priv_med_mib={:.2} [{:.2}..{:.2}] restore_med_us={r_med} [{r_min}..{r_max}]",
        mib(p_med),
        mib(p_min),
        mib(p_max),
    );
    window.hide().unwrap();
}

#[test]
#[ignore = "P0 baseline S6: tabs off vs 1/5/15 populated tabs, close, disable"]
fn p0_baseline_s6_tabs_cost() {
    let (window, adapter, _dir) = boot_skia();
    let tab_rooms: Vec<String> = {
        let mut ad = adapter.borrow_mut();
        let srv_id = ad.app.state.servers[0].id.clone();
        let template = ad
            .app
            .state
            .rooms
            .iter()
            .find(|r| !r.voice && !r.direct)
            .unwrap()
            .clone();
        let mut ids = Vec::with_capacity(15);
        for i in 0..15usize {
            let mut r = (*template).clone();
            r.id = format!("tab-room-{i}");
            r.name = format!("tab-channel-{i}");
            r.unread = if i % 3 == 0 { 2 } else { 0 };
            r.mentions = if i % 5 == 0 { 1 } else { 0 };
            ids.push(r.id.clone());
            ad.app.state.rooms.push(Arc::new(r));
        }
        if let Some(srv) = ad.app.state.servers.iter_mut().find(|s| s.id == srv_id) {
            let mut next = (**srv).clone();
            next.channels.extend(ids.iter().cloned());
            *srv = Arc::new(next);
        }
        ad.action(&window, Action::Navigate(Navigation::Server(srv_id)));
        ad.action(&window, Action::SelectRoom(ids[0].clone()));
        ad.refresh(&window);
        ids
    };
    populate_chat(&adapter, &window, 120);
    pump(60);

    let mut off_priv = Vec::new();
    let mut tabs1_priv = Vec::new();
    let mut tabs5_priv = Vec::new();
    let mut tabs15_priv = Vec::new();
    let mut disabled_priv = Vec::new();

    for rep in 0..5usize {
        let _ = window.window().take_snapshot();
        let off = take_sample(&adapter);
        assert_eq!(window.get_open_tabs().row_count(), 0);
        window.invoke_tabs_plugin_toggled(true);
        pump(20);
        let _ = window.window().take_snapshot();
        assert_eq!(window.get_open_tabs().row_count(), 1);
        let one = take_sample(&adapter);
        for id in &tab_rooms[1..5] {
            window.invoke_open_in_new_tab(id.as_str().into());
        }
        pump(20);
        let _ = window.window().take_snapshot();
        assert_eq!(window.get_open_tabs().row_count(), 5);
        let five = take_sample(&adapter);
        for id in &tab_rooms[5..15] {
            window.invoke_open_in_new_tab(id.as_str().into());
        }
        pump(20);
        let _ = window.window().take_snapshot();
        assert_eq!(window.get_open_tabs().row_count(), 15);
        let fifteen = take_sample(&adapter);
        for idx in [2, 6, 10, 14, 0] {
            window.invoke_activate_tab(idx);
            pump(12);
        }
        while window.get_open_tabs().row_count() > 1 {
            let last = window.get_open_tabs().row_count() as i32 - 1;
            window.invoke_close_tab(last);
        }
        pump(20);
        let _ = window.window().take_snapshot();
        assert_eq!(window.get_open_tabs().row_count(), 1);
        let closed = take_sample(&adapter);
        window.invoke_tabs_plugin_toggled(false);
        pump(200);
        let _ = window.window().take_snapshot();
        assert_eq!(window.get_open_tabs().row_count(), 0);
        let disabled = take_sample(&adapter);
        if rep >= 2 {
            off_priv.push(off.private_bytes);
            tabs1_priv.push(one.private_bytes);
            tabs5_priv.push(five.private_bytes);
            tabs15_priv.push(fifteen.private_bytes);
            disabled_priv.push(disabled.private_bytes);
            print_sample("s6_tabs_cost", "off", rep - 1, off);
            print_sample("s6_tabs_cost", "1_tab", rep - 1, one);
            print_sample("s6_tabs_cost", "5_tabs", rep - 1, five);
            print_sample("s6_tabs_cost", "15_tabs", rep - 1, fifteen);
            print_sample("s6_tabs_cost", "closed_to_1", rep - 1, closed);
            print_sample("s6_tabs_cost", "disabled", rep - 1, disabled);
        }
    }
    let (off_med, off_min, off_max) = median_u64(off_priv);
    let (t1_med, t1_min, t1_max) = median_u64(tabs1_priv);
    let (t5_med, t5_min, t5_max) = median_u64(tabs5_priv);
    let (t15_med, t15_min, t15_max) = median_u64(tabs15_priv);
    let (dis_med, dis_min, dis_max) = median_u64(disabled_priv);
    eprintln!(
        "P0_SUMMARY scenario=s6_tabs_cost off_med_mib={:.2} [{:.2}..{:.2}] tabs1_med_mib={:.2} [{:.2}..{:.2}] tabs5_med_mib={:.2} [{:.2}..{:.2}] tabs15_med_mib={:.2} [{:.2}..{:.2}] delta_15_vs_off_kib={:.1} disabled_med_mib={:.2} [{:.2}..{:.2}]",
        mib(off_med),
        mib(off_min),
        mib(off_max),
        mib(t1_med),
        mib(t1_min),
        mib(t1_max),
        mib(t5_med),
        mib(t5_min),
        mib(t5_max),
        mib(t15_med),
        mib(t15_min),
        mib(t15_max),
        (t15_med as f64 - off_med as f64) / 1024.0,
        mib(dis_med),
        mib(dis_min),
        mib(dis_max),
    );
    window.hide().unwrap();
}
