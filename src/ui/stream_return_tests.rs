//! Drive the real UI wake route and rendered stage, not a stream-tick polling loop.
use super::*;
use i_slint_core::{
    accessibility::AccessibleStringProperty,
    item_tree::ItemRc,
    items::{ClippedImage, ImageItem},
    window::WindowInner,
};
use slint::platform::{PointerEventButton, WindowEvent};
use std::{
    ops::ControlFlow,
    time::{Duration, Instant},
};
use yapfast_core::{
    frames::{Frames, Writer},
    picture::I420,
};
struct Source {
    frames: Arc<Frames>,
    writer: Writer,
    width: u32,
    height: u32,
    y: Vec<u8>,
    uv: Vec<u8>,
}
impl Source {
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
        slint::quit_event_loop().unwrap()
    });
    slint::run_event_loop().unwrap();
}
fn pixel(img: &slint::Image) -> u8 {
    img.to_rgba8_premultiplied()
        .map_or(0, |b| b.as_bytes().first().copied().unwrap_or(0))
}
fn painted(w: &YapfastWindow) -> (u32, u8, slint::LogicalPosition) {
    let root = ItemRc::new_root(WindowInner::from_pub(w.window()).component());
    let mut best = (0., 0, 0, slint::LogicalPosition::new(0., 0.));
    root.visit_descendants(|item| {
        let g = item.geometry();
        if g.width() >= 160. && g.width() > best.0 && item.is_visible() {
            let pic = if let Some(img) = item.clone().downcast::<ImageItem>() {
                Some(
                    ImageItem::FIELD_OFFSETS
                        .source()
                        .apply_pin(img.as_pin_ref())
                        .get(),
                )
            } else {
                item.clone().downcast::<ClippedImage>().map(|img| {
                    ClippedImage::FIELD_OFFSETS
                        .source()
                        .apply_pin(img.as_pin_ref())
                        .get()
                })
            };
            if let Some(pic) = pic
                && matches!(pic.size().width, 640 | 960 | 1280 | 1920)
            {
                let p = item.map_to_window(g.center());
                best = (
                    g.width(),
                    pic.size().width,
                    pixel(&pic),
                    slint::LogicalPosition::new(p.x, p.y),
                );
            }
        }
        ControlFlow::<()>::Continue(())
    });
    (best.1, best.2, best.3)
}
fn click(w: &YapfastWindow, text: &str) {
    let root = ItemRc::new_root(WindowInner::from_pub(w.window()).component());
    let at = root
        .visit_descendants(|item| {
            if item.is_visible()
                && item
                    .accessible_string_property(AccessibleStringProperty::Label)
                    .is_some_and(|s| s.contains(text))
            {
                ControlFlow::Break(item.map_to_window(item.geometry().center()))
            } else {
                ControlFlow::Continue(())
            }
        })
        .unwrap_or_else(|| panic!("missing target {text}"));
    let position = slint::LogicalPosition::new(at.x, at.y);
    let button = PointerEventButton::Left;
    for event in [
        WindowEvent::PointerMoved { position },
        WindowEvent::PointerPressed { position, button },
        WindowEvent::PointerReleased { position, button },
    ] {
        w.window().dispatch_event(event);
    }
}
fn log(w: &YapfastWindow, ad: &Rc<RefCell<Adapter>>, tag: &str) {
    let snapshot = w.window().take_snapshot().unwrap();
    let (width, mark, p) = painted(w);
    let rendered = snapshot
        .as_bytes()
        .get(4 * ((p.y as u32) * snapshot.width() + p.x as u32) as usize)
        .copied();
    let a = ad.borrow();
    let v = &a.app.state.voice;
    let idx = v
        .participants
        .iter()
        .position(|p| p.id == w.get_watch_user().as_str());
    let row = idx
        .and_then(|i| a.models.stream_frames.row_data(i))
        .map(|img| pixel(&img));
    eprintln!(
        "{tag} grid={} stage={} pip={} slot={} watch={} pix={} row={row:?} actual={width}:{mark} skia={rendered:?} demand={:?}",
        w.get_voice_grid_mode(),
        w.get_grid_shown(),
        w.get_pip_shown(),
        w.get_pip_slot(),
        w.get_watch_user(),
        pixel(&w.get_watch_frame()),
        v.watching
            .iter()
            .map(|s| (
                s.frames.as_ref().unwrap().watch_visible(),
                s.frames.as_ref().unwrap().taken_frames()
            ))
            .collect::<Vec<_>>()
    );
}
pub(super) fn check() {
    drive(Scenario::Navigation);
}
#[test]
#[ignore = "30 fps I420 timing matrix; run alone with the threaded testing backend"]
fn moving_stream_return_latency() {
    drive(Scenario::Timing);
}
#[cfg(feature = "discord")]
#[path = "../../testing/dual_stream.rs"]
pub(super) mod fixture;

#[cfg(feature = "discord")]
#[test]
#[ignore = "requires a test-fixtures worker and a loopback server"]
fn stream_return_rtp_to_skia() {
    drive(Scenario::Rtp);
}
#[cfg(windows)]
#[test]
#[ignore = "50 real debounce cycles on the threaded testing backend"]
fn fifty_stream_minimize_restore_cycles() {
    drive(Scenario::Minimize);
}
enum Scenario {
    Navigation,
    Timing,
    #[cfg(feature = "discord")]
    Rtp,
    #[cfg(windows)]
    Minimize,
}
fn drive(scenario: Scenario) {
    slint::platform::set_platform(Box::new(i_slint_backend_testing::TestingBackend::new(
        i_slint_backend_testing::TestingBackendOptions {
            mock_time: false,
            threading: true,
            renderer_name: Some("skia".into()),
        },
    )))
    .unwrap();
    let mut source = Source::new(1280, 720);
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
    adapter.borrow().converters.borrow_mut().test_event_loop = true;
    let server = adapter.borrow().app.state.servers[0].id.clone();
    window.invoke_navigate_server(server.into());
    let lounge = {
        let state = &adapter.borrow().app.state;
        state
            .rooms
            .iter()
            .find(|room| room.voice && state.in_scope(room))
            .expect("preview server has a voice channel")
            .id
            .clone()
    };
    window.invoke_select_room(lounge.clone().into());
    window.invoke_open_conversation(lounge.clone().into());
    assert!(window.get_voice_active() && window.get_voice_here());
    {
        let mut borrowed = adapter.borrow_mut();
        let room = borrowed
            .app
            .state
            .rooms
            .iter_mut()
            .find(|room| room.id == lounge)
            .unwrap();
        let room_mut = Arc::make_mut(room);
        room_mut.network = Network::Discord;
        room_mut.capabilities = Network::Discord.capabilities();
        borrowed
            .app
            .state
            .voice
            .participants
            .push(yapfast_core::voice::Participant {
                id: "streamer".into(),
                user: "Streamer".into(),
                local: false,
                streaming: true,
                video: None,
                connected: true,
                muted: false,
                deafened: false,
                speaking: false,
                problem: None,
                avatar: None,
                color: None,
                person: "streamer".into(),
                server_muted: false,
                server_deafened: false,
            });
        borrowed.app.state.voice.watching = vec![yapfast_core::voice::Watching {
            user: "streamer".into(),
            name: "Streamer".into(),
            opening: false,
            frames: Some(source.frames.clone()),
            viewers: vec![],
        }];
        borrowed.refresh(&window);
    }

    window.show().unwrap();
    window
        .window()
        .set_size(slint::LogicalSize::new(1220., 820.));
    let w = &window;
    #[cfg(feature = "discord")]
    if matches!(scenario, Scenario::Rtp) {
        return worker_navigation(w, &adapter, &lounge);
    }
    source.send(60);
    pump(110);
    log(w, &adapter, "before");
    #[cfg(windows)]
    if matches!(scenario, Scenario::Minimize) {
        let mapping = source.frames.clone();
        let sample = |i: usize| {
            let mem = yapfast_core::process_stats::current_process().unwrap();
            eprintln!(
                "CYCLE {i} private={} working={} handles={} converters={} frames={}",
                mem.private_bytes,
                mem.working_set_bytes,
                mem.handle_count,
                adapter.borrow().converters.borrow().count(),
                mapping.taken_frames()
            );
        };
        sample(0);
        for i in 1..=50 {
            {
                let mut a = adapter.borrow_mut();
                a.visibility
                    .set_test_hidden(Some(visibility::Hidden::Minimized));
                a.refresh_visibility(w);
            }
            pump(690);
            assert!(adapter.borrow().visibility.is_low_memory());
            assert!(!source.frames.watch_visible());
            assert_eq!(w.get_watch_frame().size().width, 0);
            let seen = source.frames.taken_frames();
            let level = if i % 2 == 0 { 210 } else { 88 };
            source.send(level);
            pump(24);
            assert_eq!(source.frames.taken_frames(), seen);
            {
                let mut a = adapter.borrow_mut();
                a.visibility.set_test_hidden(None);
                a.refresh_visibility(w);
            }
            let deadline = Instant::now() + Duration::from_secs(1);
            loop {
                pump(8);
                let (width, mark, _) = painted(w);
                if width == 1280 && mark.abs_diff(((level - 16) as f32 * 1.164).round() as u8) <= 1
                {
                    break;
                }
                assert!(Instant::now() < deadline, "cycle {i}: {width} mark {mark}");
            }
            assert_eq!(adapter.borrow().converters.borrow().count(), 1);
            if i % 10 == 0 {
                sample(i);
            }
        }
        {
            let mut a = adapter.borrow_mut();
            let v = &mut a.app.state.voice;
            v.watching.clear();
            v.participants.pop();
            a.refresh(w);
        }
        pump(2200);
        sample(51);
        assert_eq!(adapter.borrow().converters.borrow().count(), 0);
        return;
    }
    // Opening voice chat on the SAME voice channel keeps the call stage side-by-side
    // in a right-hand drawer without rendering a redundant StreamPip over the stage.
    window.invoke_show_voice_chat(true);
    assert!(window.get_voice_chat());
    assert!(window.get_voice_drawer_open());
    assert!(window.get_grid_shown());
    assert!(!window.get_pip_shown());
    source.send(105);
    pump(100);
    log(w, &adapter, "drawer");
    assert!(painted(w).1 > 95);
    let other = {
        let a = adapter.borrow();
        let s = &a.app.state;
        s.rooms
            .iter()
            .find(|r| !r.voice && s.in_scope(r))
            .unwrap()
            .id
            .clone()
    };
    // Navigating to a DIFFERENT channel hides the stage and shows StreamPip;
    // clicking "Return to the call" returns to the call stage.
    window.invoke_select_room(other.clone().into());
    pump(60);
    assert!(!window.get_grid_shown());
    assert!(window.get_pip_shown());
    source.send(120);
    pump(100);
    log(w, &adapter, "pip");
    click(w, "Return to the call");
    assert!(!window.get_voice_chat());
    assert!(window.get_grid_shown());
    assert!(!window.get_pip_shown());
    source.send(154);
    pump(120);
    log(w, &adapter, "back");
    assert!(painted(w).1 > 140);
    if matches!(scenario, Scenario::Navigation) {
        window.invoke_select_room(other.clone().into());
        source.send(142);
        pump(100);
        log(w, &adapter, "text-pip");
        assert!(window.get_pip_shown() && source.frames.watch_visible());
        assert_eq!(painted(w).1, 147);
        window.invoke_select_room(lounge.clone().into());
        for level in [64u8, 126, 192] {
            source.send(level);
            pump(80);
            log(w, &adapter, "text-back");
            let (width, mark, _) = painted(w);
            assert_eq!(width, 1280);
            assert!(mark.abs_diff(((level - 16) as f32 * 1.164).round() as u8) <= 1);
        }
    }
    let mut second = Source::new(640, 360);
    {
        let mut ad = adapter.borrow_mut();
        let v = &mut ad.app.state.voice;
        let mut p = v.participants.last().unwrap().clone();
        p.id = "two".into();
        p.person = "two".into();
        p.user = "Second".into();
        v.participants.push(p);
        v.watching.push(yapfast_core::voice::Watching {
            user: "two".into(),
            name: "Second".into(),
            opening: false,
            frames: Some(second.frames.clone()),
            viewers: vec![],
        });
        ad.refresh(w);
    }
    second.send(200);
    pump(80);
    window.invoke_focus_tile(1);
    pump(60);
    window.invoke_select_room(other.clone().into());
    pump(80);
    log(w, &adapter, "second-pip");
    assert_eq!(w.get_pip_slot(), 1);
    assert!(w.get_watch_title().contains("Second"));
    click(w, "Return to the call");
    pump(70);
    log(w, &adapter, "second-back");
    assert_eq!(w.get_watch_user(), "two");
    assert_eq!(painted(w).1, 214);
    click(w, "switch to grid");
    pump(60);
    assert!(w.get_voice_grid_mode());
    window.invoke_select_room(other.clone().into());
    pump(40);
    {
        let mut ad = adapter.borrow_mut();
        let v = &mut ad.app.state.voice;
        v.watching.pop();
        v.participants.pop();
        ad.refresh(w);
    }
    source.send(87);
    pump(100);
    log(w, &adapter, "one-pip");
    window.invoke_open_conversation(lounge.clone().into());
    if matches!(scenario, Scenario::Timing) {
        let mut failed = 0;
        for (width, height) in [(1280, 720), (1920, 1080)] {
            let s = Source::new(width, height);
            {
                let mut a = adapter.borrow_mut();
                a.app.state.voice.watching[0].frames = Some(s.frames.clone());
                a.show_voice(w);
            }
            failed += measure_returns(w, &adapter, &lounge, s);
        }
        assert_eq!(failed, 0);
        return;
    }
    for n in [123, 162, 209] {
        source.send(n);
        pump(110);
        log(w, &adapter, "one-stage");
    }
    assert!(painted(w).1 > 200);
    assert_eq!(painted(w).0, 1280);
    // A static source keeps the full target in popout, even while the main row is absent.
    window.invoke_popout_stream("streamer".into());
    pump(60);
    assert!(w.get_popout_active());
    w.invoke_select_room(other.into());
    pump(40);
    source.send(111);
    pump(80);
    assert!(source.frames.watch_visible());
    assert_eq!(painted(w).0, 1280);
    let n = source.frames.taken_frames();
    click(w, "Return to the call");
    pump(120);
    assert_eq!(source.frames.taken_frames(), n);
    assert_eq!(painted(w).1, 111);
    adapter.borrow_mut().popout.close(w);
    dm_navigation(w, &adapter, &mut source, &mut second);
}

fn measure_returns(
    w: &YapfastWindow,
    adapter: &Rc<RefCell<Adapter>>,
    lounge: &str,
    mut source: Source,
) -> usize {
    use std::collections::VecDeque;
    use std::sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    };
    let width = source.width;
    let frames = source.frames.clone();
    let stamp = Mutex::new(VecDeque::<(usize, Instant, u8)>::with_capacity(48));
    let stop = AtomicBool::new(false);
    let mut failed = 0;
    std::thread::scope(|scope| {
        let events = &stamp;
        let stopping = &stop;
        scope.spawn(move || {
            let start = Instant::now();
            for n in 0..2000usize {
                let due = start + Duration::from_secs_f64(n as f64 / 30.0);
                std::thread::sleep(due.saturating_duration_since(Instant::now()));
                if stopping.load(Ordering::Relaxed) {
                    break;
                }
                let level = 36 + ((n % 48) * 4) as u8;
                let now = Instant::now();
                source.send(level);
                let mut q = events.lock().unwrap();
                if q.len() == 48 {
                    q.pop_front();
                }
                q.push_back((n, now, (((level - 16) as f32) * 1.164).round() as u8));
            }
        });
        pump(140);
        let other = {
            let a = adapter.borrow();
            let s = &a.app.state;
            s.rooms
                .iter()
                .find(|r| !r.voice && s.in_scope(r))
                .unwrap()
                .id
                .clone()
        };
        // Opening voice chat on the SAME voice channel keeps the call stage open side-by-side without PiP.
        w.invoke_show_voice_chat(true);
        pump(40);
        assert!(w.get_voice_chat());
        assert!(w.get_voice_drawer_open());
        assert!(w.get_grid_shown());
        assert!(!w.get_pip_shown());
        w.invoke_show_voice_chat(false);
        pump(40);
        for nav in [false, true] {
            let mut samples = [vec![], vec![], vec![]];
            let mut max_gap = Duration::ZERO;
            for i in 0..16 {
                if nav {
                    w.invoke_select_room(other.clone().into());
                    let ms = match (width, i) {
                        (1280, 2) => 500,
                        (1280, 4) => 1900,
                        (1280, 6) => 2100,
                        (1920, 8) => 5000,
                        (1920, 12) => 10300,
                        (_, 0..=1) => 0,
                        _ => 80,
                    };
                    if ms != 0 {
                        pump(ms);
                    }
                    assert!(frames.watch_visible() && w.get_pip_shown());
                }
                let floor = stamp.lock().unwrap().back().unwrap().0;
                let start = Instant::now();
                if nav {
                    if i % 2 == 0 {
                        w.invoke_open_conversation(lounge.into());
                    } else {
                        click(w, "Return to the call");
                    }
                }
                let mut last = None;
                let mut after = 0;
                let mut prev = None;
                let mut metrics = [0u128; 3];
                while start.elapsed() < Duration::from_millis(if i == 0 { 2100 } else { 800 }) {
                    pump(3);
                    let (native, mark, _) = painted(w);
                    if native != width {
                        continue;
                    }
                    let hit = stamp
                        .lock()
                        .unwrap()
                        .iter()
                        .rev()
                        .copied()
                        .find(|(no, _, m)| *no >= floor && m.abs_diff(mark) <= 1);
                    let Some((n, at, _)) = hit else {
                        continue;
                    };
                    if last.is_some_and(|old| n <= old) {
                        continue;
                    }
                    let elapsed = start.elapsed();
                    if last.is_none() {
                        metrics[0] = elapsed.as_micros();
                    }
                    if let Some(prev) = prev {
                        max_gap = max_gap.max(elapsed - prev);
                    }
                    last = Some(n);
                    prev = Some(elapsed);
                    if at >= start {
                        after += 1;
                        if after == 1 {
                            metrics[1] = elapsed.as_micros();
                        }
                        if after == 4 {
                            metrics[2] = elapsed.as_micros();
                        }
                    }
                    if after >= 4 && i != 0 {
                        break;
                    }
                }
                if after < 4 {
                    failed += 1;
                } else {
                    for k in 0..3 {
                        samples[k].push(metrics[k]);
                    }
                }
                assert_eq!(adapter.borrow().converters.borrow().count(), 1);
            }
            let stats = samples.map(|mut ms| {
                ms.sort();
                let n = ms.len();
                if n == 0 {
                    return None;
                }
                Some([ms[(n - 1) / 2], ms[(n * 95).div_ceil(100) - 1], ms[n - 1]])
            });
            eprintln!(
                "RETURN width={width} nav={nav} trials=16 failed_total={failed} us p50/p95/max [fresh,new,fourth]={stats:?} max_gap_us={} taken={}",
                max_gap.as_micros(),
                frames.taken_frames()
            );
        }
        stop.store(true, Ordering::Relaxed);
    });
    failed
}

fn dm_navigation(
    w: &YapfastWindow,
    adapter: &Rc<RefCell<Adapter>>,
    source: &mut Source,
    second: &mut Source,
) {
    let dm = "discord:dm:100";
    let other = "discord:dm:200";
    {
        let mut a = adapter.borrow_mut();
        let s = &mut a.app.state;
        let mut room = (**s
            .rooms
            .iter()
            .find(|r| r.id == *s.voice.room.as_ref().unwrap())
            .unwrap())
        .clone();
        room.direct = true;
        room.voice = false;
        room.person = Some("streamer".into());
        room.id = dm.into();
        room.members = 2;
        s.rooms.push(Arc::new(room.clone()));
        room.id = other.into();
        room.person = Some("other".into());
        s.rooms.push(Arc::new(room));
        s.voice.room = Some(dm.into());
    }
    w.invoke_navigate_dms();
    w.invoke_open_conversation(dm.into());
    pump(80);
    assert!(w.get_dm_call_mode() && w.get_grid_shown());
    w.invoke_select_room(other.into());
    pump(70);
    source.send(132);
    pump(60);
    log(w, adapter, "dm-pip");
    assert!(w.get_pip_shown());
    w.invoke_select_room(dm.into());
    pump(70);
    source.send(170);
    pump(70);
    log(w, adapter, "dm-back");
    assert!(w.get_grid_shown() && painted(w).1 > 160);
    {
        let mut ad = adapter.borrow_mut();
        let s = &mut ad.app.state;
        let room = Arc::make_mut(s.rooms.iter_mut().find(|r| r.id == dm).unwrap());
        room.person = None;
        room.members = 4;
        let v = &mut s.voice;
        let mut p = v.participants.last().unwrap().clone();
        p.id = "two".into();
        p.person = "two".into();
        p.user = "Second".into();
        v.participants.push(p.clone());
        p.id = "offered".into();
        p.person = "offered".into();
        p.user = "Offered".into();
        v.participants.insert(0, p);
        v.watching.push(yapfast_core::voice::Watching {
            user: "two".into(),
            name: "Second".into(),
            opening: false,
            frames: Some(second.frames.clone()),
            viewers: vec![],
        });
        ad.refresh(w);
    }
    w.invoke_focus_tile(2);
    pump(70);
    second.send(192);
    pump(80);
    log(w, adapter, "group-focus");
    assert_eq!(w.get_watch_user(), "two");
    w.invoke_select_room(other.into());
    pump(80);
    {
        let mut ad = adapter.borrow_mut();
        let v = &mut ad.app.state.voice;
        let last = v.participants.len() - 1;
        v.participants.swap(0, last);
        ad.refresh(w);
    }
    pump(80);
    assert_eq!(w.get_pip_slot(), 0);
    assert_eq!(w.get_watch_user(), "two");
    click(w, "Return to the call");
    pump(70);
    assert_eq!(w.get_watch_user(), "two");
    assert!(painted(w).1 > 190);
    w.invoke_focus_tile(-1);
    pump(80);
    assert!(w.get_voice_grid_mode());
    w.invoke_select_room(other.into());
    pump(80);
    log(w, adapter, "group-grid-pip");
    assert!(w.get_pip_shown() && source.frames.watch_visible());
    assert!(!second.frames.watch_visible());
    assert_eq!(w.get_watch_user(), "streamer");
    assert!(w.get_stage_stream().is_empty());
    source.send(118);
    pump(80);
    assert_eq!(painted(w).1, 119);
    w.invoke_select_room(dm.into());
    pump(100);
    log(w, adapter, "group-grid");
    assert!(w.get_grid_shown() && source.frames.watch_visible() && second.frames.watch_visible());
    let a = adapter.borrow();
    for (idx, person) in a.app.state.voice.participants.iter().enumerate() {
        match person.id.as_str() {
            "two" => assert_eq!(pixel(&a.models.stream_frames.row_data(idx).unwrap()), 205),
            "streamer" => assert_eq!(pixel(&a.models.stream_frames.row_data(idx).unwrap()), 119),
            _ => {}
        }
    }
}

#[cfg(feature = "discord")]
fn worker_navigation(w: &YapfastWindow, adapter: &Rc<RefCell<Adapter>>, lounge: &str) {
    use yapfast_core::stream_worker::{Report, Worker};
    assert!(std::env::var_os("YAPFAST_STREAM_WORKER").is_some());
    let dir = fixture::moving_tracks();
    let fake = fixture::DualStreamServer::with_tracks(Some(dir.path()));
    let mut active = Vec::new();
    for id in [33, 22] {
        let (worker, frames, reports) = Worker::watch(
            &fake.server_for(&format!("14000000000000000{id}"), "nav"),
            None,
            false,
            1.0,
            false,
        )
        .unwrap();
        active.push((worker, Arc::new(frames), reports));
    }
    active[0].0.set_replay_enabled(true).unwrap();
    {
        let mut ad = adapter.borrow_mut();
        let v = &mut ad.app.state.voice;
        v.watching[0].frames = Some(active[0].1.clone());
        let mut p = v.participants.last().unwrap().clone();
        p.id = "static".into();
        p.person = "static".into();
        p.user = "Static".into();
        v.participants.push(p);
        v.watching.push(yapfast_core::voice::Watching {
            user: "static".into(),
            name: "Static".into(),
            opening: false,
            frames: Some(active[1].1.clone()),
            viewers: vec![],
        });
        ad.refresh(w);
    }
    let base = Instant::now();
    pump(620);
    log(w, adapter, "rtp-stage");
    assert_eq!(painted(w).0, 1280);
    // Same-room voice chat drawer keeps the stage open side-by-side without PiP.
    w.invoke_show_voice_chat(true);
    pump(40);
    assert!(w.get_voice_drawer_open() && w.get_grid_shown() && !w.get_pip_shown());
    let other = {
        let a = adapter.borrow();
        let s = &a.app.state;
        s.rooms
            .iter()
            .find(|r| !r.voice && s.in_scope(r))
            .unwrap()
            .id
            .clone()
    };
    // Navigating to a DIFFERENT room hides the stage, pauses background tile `active[1]`, and shows StreamPip for `active[0]`.
    w.invoke_select_room(other.into());
    pump(70);
    assert!(!active[1].1.watch_visible());
    assert!(w.get_pip_shown());
    let mut changes = 0;
    let mut last = 0;
    while base.elapsed() < Duration::from_millis(4300) {
        pump(10);
        let (_, p, _) = painted(w);
        if p > 0 && p != last {
            changes += 1;
            last = p;
        }
    }
    log(w, adapter, "rtp-pip");
    assert!(changes > 40);
    let back = Instant::now();
    w.invoke_open_conversation(lounge.into());
    let mut post = 0;
    let mut first = None;
    while back.elapsed() < Duration::from_millis(1700) {
        pump(8);
        let (size, p, _) = painted(w);
        if size == 1920 && p != last {
            first.get_or_insert(back.elapsed());
            post += 1;
            last = p;
        }
    }
    log(w, adapter, "rtp-back");
    assert!(post > 18);
    let clip = dir.path().join("navigation.mp4");
    active[0].0.save_clip(clip.clone()).unwrap();
    pump(750);
    let mut saved = false;
    for (i, (_, frames, reports)) in active.iter_mut().enumerate() {
        let mut count = 0;
        while let Ok(msg) = reports.try_recv() {
            match msg {
                Report::Watching(s) => {
                    assert_eq!(s.publish_errors, 0);
                    count += 1;
                    eprintln!(
                        "NAV worker={i} assembled={} decoded={} published={} consumed={} queue={} phase={:?}",
                        s.assembled_frames,
                        s.decoded_frames,
                        s.published_frames,
                        s.consumed_frames,
                        s.decoder_queue,
                        s.phase
                    );
                }
                Report::WatchReconnecting
                | Report::ReconnectWatch { .. }
                | Report::Ended { .. }
                | Report::ClipFailed { .. } => panic!("unexpected {msg:?}"),
                Report::ClipSaved { duration_ms, .. } => {
                    saved = duration_ms > 3000 && clip.metadata().unwrap().len() > 1024;
                }
                _ => {}
            }
        }
        assert!(count >= 4 && frames.watch_visible());
    }
    let ad = adapter.borrow();
    let idx = ad.app.state.voice.participants.len() - 1;
    let still = pixel(&ad.models.stream_frames.row_data(idx).unwrap());
    eprintln!(
        "NAV pip_changes={changes} after={post} first_changed={first:?} still={still} replay={saved}"
    );
    assert!(saved && still > 195);
    drop(ad);
    // Keep the local transport alive until the asynchronous reaper has stopped both readers.
    #[cfg(windows)]
    let pids: Vec<_> = active.iter().map(|(worker, _, _)| worker.pid()).collect();
    drop(active);
    yapfast_core::stream_worker::flush_worker_shutdowns(Duration::from_secs(4));
    #[cfg(windows)]
    assert!(
        pids.into_iter()
            .all(|pid| yapfast_core::process_stats::process_by_pid(pid).is_none())
    );
}
