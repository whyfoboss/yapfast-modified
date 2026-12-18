//! Camera video in Discord calls, over the call's own voice connection.
//! Yapfast encodes its camera in H264 on the camera's thread and hands each
//! frame to the call. Each remote camera has a bounded queue, serviced by
//! decode workers that make pictures at the size its tile shows.

use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Condvar, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use anyhow::Result;
use tokio::sync::Notify;
use yapfast_discord::{
    call_video::{CameraSender, KeyframeRequest, VideoFrame},
    rtp::Codec,
    stream_connection::{Frame, SEND_CODEC},
    voice::Call,
};

use crate::{
    camera::{self, Camera},
    decode::Decoder,
    encode::{CLOCK, Effort, Encoder},
    picture::{Feed, I420},
};

/// How often the decoding thread lets go of decoders for tiles gone from
/// sight.
const PRUNE: Duration = Duration::from_secs(1);
/// Discord's ladder of camera qualities, as its clients work it out from a
/// pixel budget: each value asked for, and the pixels a sender films at.
const LADDER: [(u8, u32); 9] = [
    (20, 256 * 144),
    (30, 320 * 180),
    (40, 384 * 216),
    (50, 416 * 234),
    (60, 512 * 288),
    (70, 640 * 360),
    (80, 672 * 378),
    (90, 896 * 504),
    (100, 1280 * 720),
];
/// The pixels all the cameras asked for share (four simultaneous 720p feeds).
const BUDGET: u32 = 4 * 1280 * 720;
const MAX_WORKERS: usize = 4;
const CAMERA_BACKLOG: usize = 4;
const CAMERA_BACKLOG_BYTES: usize = 8 << 20;
const KEYFRAME_COOLDOWN: Duration = Duration::from_millis(350);

/// This account's camera, filming into the call until dropped or stopped.
pub(crate) struct Filming {
    /// What the self-view shows.
    pub feed: Feed,
    camera: Option<Camera>,
    sender: Arc<CameraSender>,
    /// The capture clock's start, the same across cameras.
    started: Instant,
}

impl Filming {
    /// Sends a camera to the call, once [`Self::open`] has opened one.
    pub fn start(call: &mut Call) -> Self {
        Self {
            feed: Feed::new(),
            camera: None,
            sender: Arc::new(call.film(camera::WIDTH, camera::HEIGHT, camera::FPS)),
            started: Instant::now(),
        }
    }

    /// Opens the camera `id`, or the first, off the call's loop, once the
    /// one filming has closed: one camera at a time. It films into the call
    /// as soon as it opens, and resolves with its first picture, for
    /// [`Self::opened`].
    pub fn open(&mut self, id: Option<&str>) -> impl Future<Output = Result<Camera>> + use<> {
        Camera::start(self.camera.take(), id.map(str::to_owned), self.sink())
    }

    /// Keeps the camera [`Self::open`] opened.
    pub fn opened(&mut self, camera: Camera) {
        self.camera = Some(camera);
    }

    /// The resolved id of the currently filming camera, if open.
    pub fn active_id(&self) -> Option<&str> {
        self.camera.as_ref().and_then(Camera::id)
    }

    /// Closes the camera, and tells the call it stopped.
    pub fn stop(mut self, call: &mut Call) {
        self.camera = None;
        self.feed.release();
        call.stop_filming();
    }

    /// Where a camera's pictures go: mirrored into the feed, and encoded
    /// into the call.
    fn sink(&self) -> camera::Sink {
        let mut view = self.feed.mirrored_sink();
        let (sender, started) = (self.sender.clone(), self.started);
        let mut encoder: Option<Encoder> = None;
        let mut keyframe_pending = false;
        Box::new(move |picture: &I420<'_>| {
            let pts = started.elapsed().as_micros() as u64 * CLOCK / 1_000_000;
            view(picture);
            // The encoder takes even sizes, and starts again at a new one.
            let size = (picture.width & !1, picture.height & !1);
            let bitrate = sender.bitrate_kbps();
            let fresh = encoder
                .as_ref()
                .is_none_or(|encoder| encoder.size() != size);
            if fresh {
                encoder = Encoder::new(
                    SEND_CODEC,
                    size.0,
                    size.1,
                    camera::FPS,
                    bitrate,
                    Effort::Fastest,
                    true,
                )
                .inspect_err(|error| tracing::warn!(%error, "could not encode the camera"))
                .ok();
            }
            let Some(encoder) = encoder.as_mut() else {
                return;
            };
            if encoder.bitrate() != bitrate
                && let Err(error) = encoder.set_bitrate(bitrate)
            {
                tracing::debug!(%error, "could not change the camera bitrate");
            }
            keyframe_pending |= sender.take_keyframe_request() || fresh;
            match encoder.encode_picture(picture, pts, keyframe_pending) {
                Ok(Some(frame)) => {
                    keyframe_pending &= !frame.keyframe;
                    sender.send(Frame {
                        data: frame.data.to_vec(),
                        codec: SEND_CODEC,
                        timestamp: pts as u32,
                        keyframe: frame.keyframe,
                    });
                }
                Ok(None) => {}
                Err(error) => {
                    keyframe_pending = true;
                    tracing::warn!(%error, "could not encode the camera");
                }
            }
        })
    }
}

/// Everyone else's cameras, by Discord user id: a feed for each who films,
/// and what's been asked of the call for them.
pub(crate) struct Watching {
    feeds: Arc<Mutex<HashMap<u64, Feed>>>,
    /// Told when any of their tiles comes into sight, goes, or changes size.
    pub shown: Arc<Notify>,
    asked: HashMap<u64, (u8, u32)>,
    pool: Arc<DecodePool>,
}

impl Watching {
    pub fn start(call: &Call) -> Self {
        let feeds: Arc<Mutex<HashMap<u64, Feed>>> = Arc::default();
        let pool = Arc::new(DecodePool::new());
        let request_keyframe = Arc::new(call.video_keyframe_requester());
        let workers = std::thread::available_parallelism()
            .map_or(2, |count| count.get().clamp(2, MAX_WORKERS));
        for _ in 0..workers {
            let pool = pool.clone();
            let request_keyframe = request_keyframe.clone();
            if let Err(error) = std::thread::Builder::new()
                .name("yapfast-discord-video".into())
                .spawn(move || {
                    crate::timer::boost_media_thread_priority();
                    pool.decode(request_keyframe.as_ref());
                })
            {
                tracing::warn!(%error, "could not start a camera decode worker");
            }
        }
        let queue = Arc::downgrade(&pool);
        let watching = Arc::downgrade(&feeds);
        call.on_video_frame(move |frame| {
            let (Some(pool), Some(watching)) = (queue.upgrade(), watching.upgrade()) else {
                return;
            };
            let feed = lock(&watching).get(&frame.user).cloned();
            if let Some(feed) = feed {
                pool.push(frame, feed);
            }
        });
        Self {
            feeds,
            shown: Arc::new(Notify::new()),
            asked: HashMap::new(),
            pool,
        }
    }

    /// Keeps a feed for each of `filming`, and lets go of the others'.
    pub fn film(&mut self, filming: &[u64]) {
        let mut removed = Vec::new();
        {
            let mut feeds = lock(&self.feeds);
            feeds.retain(|&user, feed| {
                let kept = filming.contains(&user);
                if !kept {
                    feed.show_at(None);
                    feed.show_large(false);
                    feed.set_frame_wake(None);
                    feed.release();
                    removed.push(user);
                }
                kept
            });
            for &user in filming {
                feeds
                    .entry(user)
                    .or_insert_with(|| Feed::watched(self.shown.clone()));
            }
        }
        for user in removed {
            self.pool.remove(user);
        }
    }

    /// Lightweight per-camera decode counters for diagnostics.
    #[allow(dead_code)]
    pub fn stats(&self) -> HashMap<u64, CameraDecodeStats> {
        self.pool.stats()
    }

    /// The feed of `user`'s camera, while they film.
    pub fn feed(&self, user: u64) -> Option<Feed> {
        lock(&self.feeds).get(&user).cloned()
    }

    /// Asks the call for each camera in sight as Discord's desktop app
    /// does, with `others` in the call besides this account, and for none
    /// out of sight, when that changed.
    pub fn ask(&mut self, call: &mut Call, others: usize) {
        let wants: HashMap<u64, (u8, u32)> = {
            let feeds = lock(&self.feeds);
            let cameras = feeds
                .values()
                .filter(|feed| feed.shown_at().is_some())
                .count()
                .max(1);
            feeds
                .iter()
                .filter_map(|(&user, feed)| {
                    let (width, height) = feed.shown_at()?;
                    let pixels = width.saturating_mul(height);
                    let large = feed.shown_large();
                    let quality = quality(cameras, others, large, pixels);
                    Some((user, (quality, reported_pixels(quality, pixels))))
                })
                .collect()
        };
        if wants != self.asked {
            self.asked = wants.clone();
            call.want_video(wants);
        }
    }
}

impl Drop for Watching {
    fn drop(&mut self) {
        lock(&self.pool.state).stopped = true;
        self.pool.ready.notify_all();
    }
}

/// A compact tile still requests the pixels its quality permits.
fn reported_pixels(quality: u8, pixels: u32) -> u32 {
    let floor = LADDER
        .iter()
        .find_map(|&(step, pixels)| (step == quality).then_some(pixels))
        .unwrap_or(640 * 360);
    pixels.max(floor.max(640 * 360))
}

/// The quality requested for a camera when `cameras` are visible and `others`
/// are in the call: focused tiles always request full quality (`100`), 1-on-1
/// calls avoid down-capping below 720p, and group calls share the pixel budget.
fn quality(cameras: usize, others: usize, large: bool, pixels: u32) -> u8 {
    if large {
        return 100;
    }
    let level = step(cameras, 0);
    if others == 1 {
        step(cameras, pixels.max(1280 * 720))
    } else {
        level
    }
}

/// The ladder's step for a tile of `pixels`, or of any size for 0: the
/// first larger than the tile, or failing one, the largest at which all of
/// `cameras` fit in the budget. Discord's clients look at the tile first,
/// so it can go one step past that.
fn step(cameras: usize, pixels: u32) -> u8 {
    let mut step = LADDER[0].0;
    for (value, rung) in LADDER {
        if pixels > 0 && pixels < rung {
            return value;
        }
        if u64::from(rung) * cameras as u64 > u64::from(BUDGET) {
            break;
        }
        step = value;
    }
    step
}

/// Only queue bookkeeping holds the lock. A worker has exclusive use of a
/// camera's decoder until it puts it back, while other cameras keep moving.
struct DecodePool {
    state: Mutex<DecodeState>,
    ready: Condvar,
}

/// Lightweight per-camera decode queue and recovery telemetry.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CameraDecodeStats {
    pub queued_frames: usize,
    pub queued_bytes: usize,
    pub discarded_frames: u64,
    pub decoded_frames: u64,
    pub decode_errors: u64,
    pub waiting_for_keyframe: bool,
    pub wait_ms: u64,
}

struct DecodeState {
    cameras: HashMap<u64, CameraJobs>,
    ready: VecDeque<u64>,
    stopped: bool,
    prune_at: Instant,
}

struct CameraJobs {
    live: Arc<std::sync::atomic::AtomicBool>,
    feed: Feed,
    frames: VecDeque<VideoFrame>,
    bytes: usize,
    discarded_frames: u64,
    decoded_frames: u64,
    decode_errors: u64,
    waiting_for_keyframe: bool,
    waiting_since: Option<Instant>,
    busy: bool,
    gap: bool,
    hidden_since: Option<Instant>,
    decoder: Option<CameraDecoder>,
}

struct DecodeJob {
    live: Arc<std::sync::atomic::AtomicBool>,
    frame: VideoFrame,
    feed: Feed,
    gap: bool,
    decoder: Option<CameraDecoder>,
    decoded_delta: u64,
    error_delta: u64,
}

impl DecodePool {
    fn new() -> Self {
        Self {
            state: Mutex::new(DecodeState {
                cameras: HashMap::new(),
                ready: VecDeque::new(),
                stopped: false,
                prune_at: Instant::now() + PRUNE,
            }),
            ready: Condvar::new(),
        }
    }

    fn push(&self, frame: VideoFrame, feed: Feed) {
        self.push_at(frame, feed, Instant::now());
    }

    fn remove(&self, user: u64) {
        let removed = {
            let mut state = lock(&self.state);
            state.ready.retain(|&u| u != user);
            if let Some(slot) = state.cameras.get(&user) {
                slot.live.store(false, std::sync::atomic::Ordering::Release);
            }
            state.cameras.remove(&user)
        };
        drop(removed);
    }

    fn stats(&self) -> HashMap<u64, CameraDecodeStats> {
        let now = Instant::now();
        let state = lock(&self.state);
        state
            .cameras
            .iter()
            .map(|(&user, cam)| {
                (
                    user,
                    CameraDecodeStats {
                        queued_frames: cam.frames.len(),
                        queued_bytes: cam.bytes,
                        discarded_frames: cam.discarded_frames,
                        decoded_frames: cam.decoded_frames,
                        decode_errors: cam.decode_errors,
                        waiting_for_keyframe: cam.waiting_for_keyframe,
                        wait_ms: cam.waiting_since.map_or(0, |since| {
                            now.saturating_duration_since(since).as_millis() as u64
                        }),
                    },
                )
            })
            .collect()
    }

    fn push_at(&self, frame: VideoFrame, feed: Feed, now: Instant) {
        let mut state = lock(&self.state);
        if state.stopped {
            return;
        }
        let user = frame.user;
        let shown = feed.shown_at().is_some();
        let grace = now.saturating_duration_since(feed.created_at()) < PRUNE;
        if !shown && !grace && !state.cameras.contains_key(&user) {
            return;
        }
        let camera = state.cameras.entry(user).or_insert_with(|| CameraJobs {
            live: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            feed: feed.clone(),
            frames: VecDeque::with_capacity(CAMERA_BACKLOG),
            bytes: 0,
            discarded_frames: 0,
            decoded_frames: 0,
            decode_errors: 0,
            waiting_for_keyframe: true,
            waiting_since: Some(now),
            busy: false,
            gap: false,
            hidden_since: (!shown).then(|| feed.created_at()),
            decoder: None,
        });
        if camera.feed != feed {
            camera
                .live
                .store(false, std::sync::atomic::Ordering::Release);
            camera.live = Arc::new(std::sync::atomic::AtomicBool::new(true));
            camera.busy = false;
            camera.feed = feed;
            camera.discarded_frames = camera
                .discarded_frames
                .saturating_add(camera.frames.len() as u64);
            camera.frames.clear();
            camera.bytes = 0;
            camera.gap = false;
            camera.waiting_for_keyframe = true;
            camera.waiting_since = Some(now);
            camera.decoder = None;
            camera.hidden_since = (!shown).then(|| camera.feed.created_at());
        }
        if shown {
            camera.hidden_since = None;
        } else {
            let hidden = *camera.hidden_since.get_or_insert(now);
            if now.saturating_duration_since(hidden) >= PRUNE {
                return;
            }
        }
        let size = frame.data.len();
        // Enforce strict per-camera byte cap even for a single oversized compressed frame.
        if size > CAMERA_BACKLOG_BYTES {
            camera.discarded_frames = camera.discarded_frames.saturating_add(1);
            camera.gap = true;
            camera.waiting_for_keyframe = true;
            camera.waiting_since.get_or_insert(now);
            return;
        }
        // When a recovery keyframe arrives while a gap exists or decoder is waiting,
        // drop obsolete queued frames ahead of it so latency does not accumulate.
        if frame.keyframe
            && (camera.gap || camera.waiting_for_keyframe)
            && !camera.frames.is_empty()
        {
            camera.discarded_frames = camera
                .discarded_frames
                .saturating_add(camera.frames.len() as u64);
            camera.frames.clear();
            camera.bytes = 0;
        }
        let schedule = !camera.busy && camera.frames.is_empty();
        while camera.frames.len() == CAMERA_BACKLOG || camera.bytes + size > CAMERA_BACKLOG_BYTES {
            let Some(old) = camera.frames.pop_front() else {
                break;
            };
            camera.bytes = camera.bytes.saturating_sub(old.data.len());
            camera.discarded_frames = camera.discarded_frames.saturating_add(1);
            camera.gap = true;
        }
        camera.bytes = camera.bytes.saturating_add(size);
        camera.frames.push_back(frame);
        debug_assert!(camera.bytes <= CAMERA_BACKLOG_BYTES);
        if schedule && !state.ready.contains(&user) {
            state.ready.push_back(user);
            self.ready.notify_one();
        }
    }

    fn next(&self) -> Option<DecodeJob> {
        let mut state = lock(&self.state);
        loop {
            if state.stopped {
                return None;
            }
            let now = Instant::now();
            if now >= state.prune_at {
                state.prune_at = now + PRUNE;
                let retired: Vec<_> = state
                    .cameras
                    .extract_if(|_, camera| {
                        if camera.feed.shown_at().is_some() {
                            camera.hidden_since = None;
                            return false;
                        }
                        let since = *camera.hidden_since.get_or_insert(now);
                        !camera.busy && camera.frames.is_empty() && now - since >= PRUNE
                    })
                    .collect();
                if !retired.is_empty() {
                    drop(state);
                    drop(retired);
                    state = lock(&self.state);
                    continue;
                }
            }
            if let Some(user) = state.ready.pop_front()
                && let Some(camera) = state.cameras.get_mut(&user)
                && !camera.busy
            {
                if camera.gap
                    && let Some(keyframe) = camera.frames.iter().position(|frame| frame.keyframe)
                {
                    for dropped in camera.frames.drain(..keyframe) {
                        camera.bytes = camera.bytes.saturating_sub(dropped.data.len());
                        camera.discarded_frames = camera.discarded_frames.saturating_add(1);
                    }
                }
                let Some(frame) = camera.frames.pop_front() else {
                    continue;
                };
                camera.busy = true;
                camera.bytes = camera.bytes.saturating_sub(frame.data.len());
                return Some(DecodeJob {
                    live: camera.live.clone(),
                    frame,
                    feed: camera.feed.clone(),
                    gap: std::mem::take(&mut camera.gap),
                    decoder: camera.decoder.take(),
                    decoded_delta: 0,
                    error_delta: 0,
                });
            }
            if state.cameras.is_empty() {
                state = self
                    .ready
                    .wait(state)
                    .unwrap_or_else(|err| err.into_inner());
            } else {
                let delay = state.prune_at.saturating_duration_since(now);
                (state, _) = self
                    .ready
                    .wait_timeout(state, delay)
                    .unwrap_or_else(|err| err.into_inner());
            }
        }
    }

    fn finish(&self, job: DecodeJob) {
        let user = job.frame.user;
        let DecodeJob {
            live,
            decoder,
            decoded_delta,
            error_delta,
            ..
        } = job;
        let stale_decoder = {
            let mut state = lock(&self.state);
            let Some(camera) = state.cameras.get_mut(&user) else {
                drop(state);
                drop(decoder);
                return;
            };
            if !Arc::ptr_eq(&camera.live, &live) {
                return;
            }
            camera.decoded_frames = camera.decoded_frames.saturating_add(decoded_delta);
            camera.decode_errors = camera.decode_errors.saturating_add(error_delta);
            let stale = match decoder {
                Some(entry) if entry.feed == camera.feed => {
                    camera.waiting_for_keyframe = entry.recovery.waiting || !entry.has_picture;
                    if camera.waiting_for_keyframe {
                        camera.waiting_since.get_or_insert_with(Instant::now);
                    } else {
                        camera.waiting_since = None;
                    }
                    camera.decoder = Some(entry);
                    None
                }
                other => other,
            };
            camera.busy = false;
            if !camera.frames.is_empty() && !state.ready.contains(&user) {
                state.ready.push_back(user);
                self.ready.notify_one();
            }
            stale
        };
        drop(stale_decoder);
    }

    fn decode(&self, request_keyframe: &impl Fn(u64, u32, KeyframeRequest)) {
        while let Some(mut job) = self.next() {
            let now = Instant::now();
            self.run_job(&mut job, now, request_keyframe);
            self.finish(job);
        }
    }

    fn run_job(
        &self,
        job: &mut DecodeJob,
        now: Instant,
        request_keyframe: &impl Fn(u64, u32, KeyframeRequest),
    ) {
        if !job.live.load(std::sync::atomic::Ordering::Acquire) {
            return;
        }
        if job.feed.shown_at().is_some()
            || now.saturating_duration_since(job.feed.created_at()) < PRUNE
            || job
                .decoder
                .as_ref()
                .is_some_and(|decoder| decoder.feed == job.feed)
        {
            // Keep reference frames current during initial startup and brief
            // layout changes. The sink skips scaling and conversion while hidden.
            job.play(now, request_keyframe);
        }
    }
}

type Sink = Box<dyn FnMut(&I420<'_>) + Send>;

struct CameraDecoder {
    feed: Feed,
    ssrc: u32,
    codec: Codec,
    decoder: Option<Decoder>,
    sink: Sink,
    last_params: Option<Vec<u8>>,
    h264_params: crate::decode::H264ParamCache,
    hevc_params: crate::decode::HevcParamCache,
    av1_params: crate::decode::Av1ParamCache,
    param_buf: Vec<u8>,
    needs_params: bool,
    has_picture: bool,
    started_at: Instant,
    last_wait_log: Option<Instant>,
    last_soft_pli: Option<Instant>,
    recovery: Recovery,
}

struct Recovery {
    last_picture: Instant,
    last_request: Option<(Instant, KeyframeRequest)>,
    failures: u8,
    waiting: bool,
}

impl Recovery {
    fn new(now: Instant) -> Self {
        Self {
            last_picture: now,
            last_request: None,
            failures: 0,
            waiting: false,
        }
    }

    fn picture(&mut self, now: Instant) {
        self.last_picture = now;
        self.failures = 0;
    }

    fn damage(&mut self, now: Instant, references_lost: bool) -> Option<KeyframeRequest> {
        self.failures = self.failures.saturating_add(1);
        let hard = references_lost || self.failures >= 3 || now - self.last_picture >= PRUNE;
        self.waiting |= hard;
        let request = if hard {
            KeyframeRequest::Hard
        } else {
            KeyframeRequest::Soft
        };
        if self.last_request.is_some_and(|(last, sent)| {
            (sent == KeyframeRequest::Hard || !hard) && now - last < KEYFRAME_COOLDOWN
        }) {
            return None;
        }
        self.last_request = Some((now, request));
        Some(request)
    }
}

impl DecodeJob {
    fn play(&mut self, now: Instant, request_keyframe: &impl Fn(u64, u32, KeyframeRequest)) {
        let frame = &self.frame;
        let request = |request| {
            if self.live.load(std::sync::atomic::Ordering::Acquire) {
                request_keyframe(frame.user, frame.ssrc, request)
            }
        };
        let current = self.decoder.as_ref().is_some_and(|entry| {
            entry.ssrc == frame.ssrc && entry.codec == frame.codec && entry.feed == self.feed
        });
        if !current {
            self.decoder = Some(CameraDecoder {
                feed: self.feed.clone(),
                ssrc: frame.ssrc,
                codec: frame.codec,
                decoder: None,
                sink: Box::new(self.feed.camera_sink(self.live.clone())),
                last_params: None,
                h264_params: crate::decode::H264ParamCache::default(),
                hevc_params: crate::decode::HevcParamCache::default(),
                av1_params: crate::decode::Av1ParamCache::default(),
                param_buf: Vec::new(),
                needs_params: false,
                has_picture: false,
                started_at: now,
                last_wait_log: None,
                last_soft_pli: None,
                recovery: Recovery::new(now),
            });
        }
        let Some(entry) = self.decoder.as_mut() else {
            return;
        };
        if !frame.keyframe && (self.gap || entry.recovery.waiting || entry.decoder.is_none()) {
            if !entry.has_picture
                && now.saturating_duration_since(entry.started_at) >= Duration::from_secs(3)
                && entry
                    .last_wait_log
                    .is_none_or(|at| now.saturating_duration_since(at) >= Duration::from_secs(5))
            {
                entry.last_wait_log = Some(now);
                tracing::info!(
                    user = frame.user,
                    ssrc = frame.ssrc,
                    codec = ?frame.codec,
                    gap = self.gap,
                    waiting = entry.recovery.waiting,
                    "camera decoder still waiting for initial keyframe"
                );
            }
            if let Some(feedback) = entry.recovery.damage(now, true) {
                request(feedback);
            }
            return;
        }
        if frame.keyframe {
            if entry.decoder.is_none() {
                let threads = if self.feed.shown_large() { 4 } else { 2 };
                match Decoder::with_threads(frame.codec, threads) {
                    Ok(decoder) => {
                        entry.decoder = Some(decoder);
                        entry.last_params = None;
                        entry.needs_params = true;
                        entry.has_picture = false;
                    }
                    Err(error) => {
                        if let Some(feedback) = entry.recovery.damage(now, true) {
                            tracing::warn!(
                                %error,
                                user = frame.user,
                                ssrc = frame.ssrc,
                                codec = ?frame.codec,
                                "could not start a camera decoder"
                            );
                            request(feedback);
                        }
                        return;
                    }
                }
            }
            let mut flush = self.gap || entry.recovery.waiting;
            if frame.codec == Codec::H264 {
                if entry.h264_params.update(&frame.data) {
                    flush = true;
                }
            } else if frame.codec == Codec::H265 {
                if entry.hevc_params.update(&frame.data) {
                    flush = true;
                }
            } else if frame.codec == Codec::Av1 {
                if entry.av1_params.update(&frame.data) {
                    flush = true;
                }
            } else if let Some(params) =
                crate::decode::extract_stream_params(frame.codec, &frame.data)
                && entry.last_params.as_deref() != Some(params.as_slice())
            {
                flush |= entry.last_params.is_some();
                entry.last_params = Some(params);
            }
            if flush && let Some(decoder) = entry.decoder.as_mut() {
                decoder.flush();
            }
            entry.recovery.waiting = false;
        }

        let Some(decoder) = entry.decoder.as_mut() else {
            return;
        };
        let decode_input = if frame.codec == Codec::H264 && frame.keyframe && entry.needs_params {
            entry
                .h264_params
                .prepend_missing(&frame.data, &mut entry.param_buf)
        } else if frame.codec == Codec::H265 && frame.keyframe && entry.needs_params {
            entry
                .hevc_params
                .prepend_missing(&frame.data, &mut entry.param_buf)
        } else if frame.codec == Codec::Av1 && frame.keyframe && entry.needs_params {
            entry
                .av1_params
                .prepend_missing(&frame.data, &mut entry.param_buf)
        } else {
            frame.data.as_slice()
        };
        let mut attempts = 0u8;
        loop {
            attempts += 1;
            match decoder.decode(decode_input) {
                Ok(Some(picture)) => {
                    let retry = picture.input_pending;
                    let first = !entry.has_picture;
                    entry.has_picture = true;
                    entry.needs_params = false;
                    entry.recovery.picture(now);
                    if first {
                        tracing::info!(
                            user = frame.user,
                            ssrc = frame.ssrc,
                            codec = ?frame.codec,
                            width = picture.width,
                            height = picture.height,
                            "showing remote camera"
                        );
                    }
                    maybe_request_soft_pli(
                        picture.recovered,
                        &mut entry.last_soft_pli,
                        now,
                        &request,
                    );
                    (entry.sink)(&picture.i420());
                    self.decoded_delta = self.decoded_delta.saturating_add(1);
                    loop {
                        match decoder.receive() {
                            Ok(Some(extra)) => {
                                maybe_request_soft_pli(
                                    extra.recovered,
                                    &mut entry.last_soft_pli,
                                    now,
                                    &request,
                                );
                                (entry.sink)(&extra.i420());
                                self.decoded_delta = self.decoded_delta.saturating_add(1);
                            }
                            Ok(None) => break,
                            Err(error) => {
                                self.error_delta = self.error_delta.saturating_add(1);
                                let refs_lost = error.is::<crate::decode::CorruptFrame>()
                                    || error.is::<crate::decode::UnsupportedFormat>();
                                if let Some(feedback) = entry.recovery.damage(now, refs_lost) {
                                    tracing::warn!(
                                        %error,
                                        ?feedback,
                                        user = frame.user,
                                        ssrc = frame.ssrc,
                                        codec = ?frame.codec,
                                        "remote camera decoder error while draining buffered frames"
                                    );
                                    request(feedback);
                                }
                                break;
                            }
                        }
                    }
                    if retry && attempts < 4 {
                        continue;
                    }
                    break;
                }
                Ok(None) if now - entry.recovery.last_picture < PRUNE => break,
                Ok(None) => {
                    if let Some(feedback) = entry.recovery.damage(now, true) {
                        request(feedback);
                    }
                    break;
                }
                Err(error) => {
                    self.error_delta = self.error_delta.saturating_add(1);
                    if entry.has_picture
                        && !frame.keyframe
                        && ((frame.codec == Codec::H264
                            && yapfast_discord::rtp::h264_non_ref_slice(&frame.data))
                            || (frame.codec == Codec::H265
                                && yapfast_discord::rtp::h265_non_ref_or_rasl(&frame.data)))
                    {
                        break;
                    }
                    if let Some(feedback) = entry.recovery.damage(now, false) {
                        tracing::warn!(
                            %error,
                            ?feedback,
                            user = frame.user,
                            ssrc = frame.ssrc,
                            codec = ?frame.codec,
                            keyframe = frame.keyframe,
                            "a camera frame didn't decode"
                        );
                        request(feedback);
                    }
                    break;
                }
            }
        }
    }
}

fn maybe_request_soft_pli(
    recovered: bool,
    last_soft_pli: &mut Option<Instant>,
    now: Instant,
    request: &impl Fn(KeyframeRequest),
) {
    if recovered
        && last_soft_pli.is_none_or(|at| now.saturating_duration_since(at) >= KEYFRAME_COOLDOWN)
    {
        *last_soft_pli = Some(now);
        request(KeyframeRequest::Soft);
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    #[ignore = "two matching test-fixtures workers with loopback-only silent audio; --profile measure"]
    fn two_workers_with_three_synthetic_camera_feeds() {
        mod fixture {
            use crate as yapfast_core;
            include!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../testing/dual_stream.rs"
            ));
        }
        use crate::process_stats::{current_process, process_by_pid};
        use crate::stream_worker::{Report, Worker, flush_worker_shutdowns};
        let worker = std::path::PathBuf::from(
            std::env::var_os("YAPFAST_STREAM_WORKER").expect("isolated fixture worker required"),
        );
        assert!(worker.ends_with("astra-integration/measure/yapfast.exe"));
        assert!(std::env::var_os("YAPFAST_TEST_AUDIO").is_none());
        let frames = [48u8, 192].map(|level| {
            let mut enc =
                Encoder::new(Codec::H264, 640, 360, 25, 2500, Effort::Fastest, false).unwrap();
            let y = vec![level; 640 * 360];
            let uv = vec![128; y.len() / 4];
            let pic = I420 {
                width: 640,
                height: 360,
                y: &y,
                u: &uv,
                v: &uv,
                strides: [640, 320, 320],
                color: Default::default(),
            };
            enc.encode_picture(&pic, 0, true)
                .unwrap()
                .unwrap()
                .data
                .to_vec()
        });
        let dir = fixture::moving_tracks();
        let server = fixture::DualStreamServer::with_tracks(Some(dir.path()));
        let pool = Arc::new(DecodePool::new());
        let feeds = [Feed::new(), Feed::new(), Feed::new()];
        for feed in &feeds {
            feed.show_at(Some((640, 360)));
        }
        let submit = |i: usize, n: usize| {
            pool.push(
                VideoFrame {
                    user: (i + 1) as u64,
                    ssrc: (i + 100) as u32,
                    codec: Codec::H264,
                    data: frames[(i + n) % 2].clone(),
                    keyframe: true,
                },
                feeds[i].clone(),
            )
        };
        submit(0, 0);
        let mut held = Some(pool.next().unwrap());
        let baseline = current_process().unwrap();
        let mut active = [33, 88].map(|id| {
            Worker::watch(
                &server.server_for(&format!("14000000000000000{id}"), "mixed"),
                None,
                false,
                1.0,
                false,
            )
            .unwrap()
        });
        let pids = active.each_ref().map(|(w, _, _)| w.pid());
        let mut got = [0; 5];
        let mut last = [None; 5];
        let mut gap = [Duration::ZERO; 5];
        let mut peak = [0; 3];
        let mut peak_bytes = [0; 3];
        let mut high = false;
        let base = Instant::now();
        std::thread::scope(|scope| {
            // Drop stops both production decode loops even if a check unwinds.
            let _guard = Watching {
                pool: pool.clone(),
                feeds: Default::default(),
                shown: Default::default(),
                asked: Default::default(),
            };
            for _ in 0..2 {
                scope.spawn(|| pool.decode(&|_, _, _| {}));
            }
            let mut next = 0;
            while base.elapsed() < Duration::from_millis(5250) {
                if next < 125 && base.elapsed().as_millis() >= 40 * next as u128 {
                    for i in 0..3 {
                        submit(i, next);
                    }
                    if next == 25 {
                        let mut a = held.take().unwrap();
                        pool.run_job(&mut a, Instant::now(), &|_, _, _| {});
                        pool.finish(a);
                    }
                    for (id, stats) in pool.stats() {
                        let i = id as usize - 1;
                        peak[i] = peak[i].max(stats.queued_frames);
                        peak_bytes[i] = peak_bytes[i].max(stats.queued_bytes);
                    }
                    next += 1;
                }
                let mut record = |i: usize| {
                    let at = base.elapsed();
                    if let Some(then) = last[i].replace(at) {
                        gap[i] = gap[i].max(at - then);
                    }
                    got[i] += 1;
                };
                for (i, feed) in feeds.iter().enumerate() {
                    if let Some(size) = feed.take(|p| p.size()) {
                        assert_eq!(size, (640, 360));
                        record(i);
                    }
                }
                for (i, (_, frames, reports)) in active.iter_mut().enumerate() {
                    if let Some(width) = frames.take_stream(|width, _, _, pic| {
                        std::hint::black_box(pic.unwrap().y[0]);
                        width
                    }) {
                        high |= width == 1920;
                        record(i + 3);
                    }
                    while let Ok(msg) = reports.try_recv() {
                        match msg {
                            Report::Watching(s) => assert_eq!(s.publish_errors, 0),
                            Report::WatchReconnecting
                            | Report::ReconnectWatch { .. }
                            | Report::Ended { .. } => panic!("unexpected {msg:?}"),
                            _ => {}
                        }
                    }
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        });
        let stats = pool.stats();
        let parent = current_process().unwrap();
        eprintln!(
            "MIX t_ms={} delivered={got:?} gaps={gap:?} queue_peak={peak:?} byte_peak={peak_bytes:?} parent_cpu={:?} private={} ws={}",
            base.elapsed().as_millis(),
            parent.cpu_time - baseline.cpu_time,
            parent.private_bytes,
            parent.working_set_bytes
        );
        for id in 1..=3 {
            eprintln!("CAM{id} {:?}", stats[&id]);
        }
        for (i, pid) in pids.iter().enumerate() {
            let sample = process_by_pid(*pid).unwrap();
            eprintln!(
                "STREAM{i} cpu={:?} private={} ws={}",
                sample.cpu_time, sample.private_bytes, sample.working_set_bytes
            );
        }
        drop(active);
        flush_worker_shutdowns(Duration::from_secs(4));
        assert!(pids.into_iter().all(|pid| process_by_pid(pid).is_none()));
        assert!(peak.into_iter().all(|n| n <= CAMERA_BACKLOG));
        assert!(peak_bytes.into_iter().all(|n| n <= CAMERA_BACKLOG_BYTES));
        assert!(high && got[0] > 70 && stats[&1].discarded_frames > 0);
        for id in [2, 3] {
            assert_eq!(stats[&id].discarded_frames, 0);
            assert_eq!(stats[&id].decoded_frames, 125);
        }
        assert!(got[1..].iter().all(|n| *n > 90));
    }

    #[test]
    fn cameras_are_asked_for_as_discords_desktop_app_asks() {
        // Group calls share the 4x720p budget.
        for (cameras, want) in [
            (1, 100),
            (2, 100),
            (3, 100),
            (4, 100),
            (5, 90),
            (8, 90),
            (9, 80),
            (15, 70),
            (17, 60),
        ] {
            assert_eq!(
                quality(cameras, 3, false, 420 * 236),
                want,
                "{cameras} cameras"
            );
        }
        // Focused tiles always ask for full 100 quality, even in 1-on-1 calls or tiny tiles.
        assert_eq!(quality(4, 4, true, 180 * 104), 100);
        assert_eq!(quality(1, 1, true, 320 * 180), 100);
        // 1-on-1 calls ask for full 720p quality instead of down-capping to tile size.
        assert_eq!(quality(1, 1, false, 420 * 236), 100);
        assert_eq!(quality(1, 1, false, 1280 * 720), 100);
        assert_eq!(quality(2, 1, false, 1280 * 720), 100);
        // Strip thumbnails report a healthy SFU pixel floor instead of forcing 144p.
        assert_eq!(reported_pixels(100, 180 * 104), 1280 * 720);
        assert_eq!(reported_pixels(90, 180 * 104), 896 * 504);
        assert_eq!(reported_pixels(40, 180 * 104), 640 * 360);
    }

    #[test]
    fn camera_decode_recovery_escalates_and_cools_down() {
        let now = Instant::now();
        let mut state = Recovery::new(now);
        assert_eq!(state.damage(now, false), Some(KeyframeRequest::Soft));
        assert_eq!(state.damage(now + Duration::from_millis(30), false), None);
        assert_eq!(
            state.damage(now + Duration::from_millis(60), false),
            Some(KeyframeRequest::Hard)
        );
        assert!(state.waiting);
        assert_eq!(state.damage(now + Duration::from_millis(90), true), None);

        let recovered = now + KEYFRAME_COOLDOWN * 2;
        state.waiting = false;
        state.picture(recovered);
        assert_eq!(state.damage(recovered, false), Some(KeyframeRequest::Soft));
        assert_eq!(
            state.damage(recovered + PRUNE, false),
            Some(KeyframeRequest::Hard)
        );
    }

    #[test]
    fn camera_backlog_drops_only_its_oldest_and_other_camera_runs() {
        let pool = DecodePool::new();
        let feed = Feed::new();
        feed.show_at(Some((320, 180)));
        let frame = |user, tag| VideoFrame {
            user,
            ssrc: 1,
            codec: Codec::H264,
            data: vec![tag],
            keyframe: false,
        };
        pool.push(frame(1, 0), feed.clone());
        let first = pool.next().unwrap();
        assert_eq!(first.frame.user, 1);
        for tag in 1..=CAMERA_BACKLOG as u8 + 1 {
            pool.push(frame(1, tag), feed.clone());
        }
        pool.push(frame(2, 100), feed);
        let second = pool.next().unwrap();
        assert_eq!(second.frame.user, 2);
        assert!(!second.gap);
        pool.finish(first);
        let after_gap = pool.next().unwrap();
        assert_eq!(after_gap.frame.user, 1);
        assert_eq!(after_gap.frame.data, [2]);
        assert!(after_gap.gap);
    }

    fn encode_h264_idr_and_p_frame() -> (Vec<u8>, Vec<u8>) {
        let (width, height) = (64u32, 64u32);
        let mut encoder = Encoder::new(Codec::H264, width, height, 30, 300, Effort::Fastest, false)
            .expect("H264 test encoder starts");
        let y1 = vec![60u8; (width * height) as usize];
        let y2 = vec![180u8; (width * height) as usize];
        let uv = vec![128u8; (width * height / 4) as usize];
        let pic1 = I420 {
            width,
            height,
            y: &y1,
            u: &uv,
            v: &uv,
            strides: [width, width / 2, width / 2],
            color: Default::default(),
        };
        let pic2 = I420 {
            width,
            height,
            y: &y2,
            u: &uv,
            v: &uv,
            strides: [width, width / 2, width / 2],
            color: Default::default(),
        };
        let idr = encoder
            .encode_picture(&pic1, 0, true)
            .expect("encode IDR")
            .expect("IDR produced");
        assert!(idr.keyframe);
        let idr_bytes = idr.data.to_vec();
        let p_frame = encoder
            .encode_picture(&pic2, 3000, false)
            .expect("encode P-frame")
            .expect("P-frame produced");
        assert!(!p_frame.keyframe);
        (idr_bytes, p_frame.data.to_vec())
    }

    #[test]
    fn initial_idr_before_show_at_warms_decoder_for_following_p_frame() {
        let (idr, p_frame) = encode_h264_idr_and_p_frame();
        let pool = DecodePool::new();
        let feed = Feed::new();
        assert_eq!(feed.shown_at(), None);

        let requests = std::sync::Mutex::new(Vec::new());
        let record = |user, ssrc, req| {
            requests.lock().unwrap().push((user, ssrc, req));
        };

        pool.push(
            VideoFrame {
                user: 42,
                ssrc: 7,
                codec: Codec::H264,
                data: idr,
                keyframe: true,
            },
            feed.clone(),
        );
        let mut job = pool
            .next()
            .expect("initial IDR queued during startup grace");
        pool.run_job(&mut job, Instant::now(), &record);
        assert!(
            job.decoder
                .as_ref()
                .is_some_and(|decoder| decoder.has_picture),
            "initial IDR should decode even before feed.show_at is called"
        );
        assert!(
            feed.take(|_| ()).is_none(),
            "RGBA conversion stays skipped while feed is not shown"
        );
        pool.finish(job);

        feed.show_at(Some((320, 180)));
        pool.push(
            VideoFrame {
                user: 42,
                ssrc: 7,
                codec: Codec::H264,
                data: p_frame,
                keyframe: false,
            },
            feed.clone(),
        );
        let mut job = pool.next().expect("P-frame queued after show_at");
        pool.run_job(&mut job, Instant::now(), &record);
        pool.finish(job);

        let rendered = feed.take(|frame| frame.size());
        assert_eq!(
            rendered,
            Some((64, 64)),
            "P-frame must decode and render without needing a second IDR"
        );
        assert!(
            requests.lock().unwrap().is_empty(),
            "no PLI should be requested when initial IDR warmed the decoder"
        );
    }

    #[test]
    fn hidden_feed_past_startup_grace_is_ignored() {
        let pool = DecodePool::new();
        let feed = Feed::new();
        let stale_now = feed.created_at() + PRUNE + Duration::from_millis(10);
        pool.push_at(
            VideoFrame {
                user: 99,
                ssrc: 1,
                codec: Codec::H264,
                data: vec![0, 0, 0, 1, 0x65],
                keyframe: true,
            },
            feed,
            stale_now,
        );
        assert!(lock(&pool.state).cameras.is_empty());
    }

    #[test]
    fn toggling_shown_large_preserves_live_decoder_and_extra_recovered_triggers_soft_pli() {
        let (idr, _) = encode_h264_idr_and_p_frame();
        let pool = DecodePool::new();
        let feed = Feed::new();
        feed.show_at(Some((320, 180)));
        feed.show_large(false);

        let no_op = |_, _, _| {};
        pool.push(
            VideoFrame {
                user: 7,
                ssrc: 11,
                codec: Codec::H264,
                data: idr.clone(),
                keyframe: true,
            },
            feed.clone(),
        );
        let mut job = pool.next().unwrap();
        pool.run_job(&mut job, Instant::now(), &no_op);
        let ptr_before = job
            .decoder
            .as_ref()
            .and_then(|entry| entry.decoder.as_ref())
            .expect("decoder started")
            .instance_id();
        pool.finish(job);

        feed.show_large(true);
        pool.push(
            VideoFrame {
                user: 7,
                ssrc: 11,
                codec: Codec::H264,
                data: idr,
                keyframe: true,
            },
            feed.clone(),
        );
        let mut job = pool.next().unwrap();
        pool.run_job(&mut job, Instant::now(), &no_op);
        let ptr_after = job
            .decoder
            .as_ref()
            .and_then(|entry| entry.decoder.as_ref())
            .expect("decoder kept")
            .instance_id();
        assert_eq!(
            ptr_before, ptr_after,
            "toggling shown_large must not destroy and recreate a live decoder"
        );
        pool.finish(job);

        let now = Instant::now();
        let mut last_soft_pli = None;
        let sent = std::cell::RefCell::new(Vec::new());
        let send = |req| sent.borrow_mut().push(req);
        maybe_request_soft_pli(false, &mut last_soft_pli, now, &send);
        assert!(sent.borrow().is_empty());
        maybe_request_soft_pli(true, &mut last_soft_pli, now, &send);
        assert_eq!(*sent.borrow(), vec![KeyframeRequest::Soft]);
        maybe_request_soft_pli(
            true,
            &mut last_soft_pli,
            now + Duration::from_millis(50),
            &send,
        );
        assert_eq!(sent.borrow().len(), 1, "respects soft PLI cooldown");
        maybe_request_soft_pli(true, &mut last_soft_pli, now + KEYFRAME_COOLDOWN, &send);
        assert_eq!(sent.borrow().len(), 2);
    }

    #[test]
    fn camera_overload_fairness_recovery_ssrc_codec_switch_and_removal_stay_bounded() {
        let (idr, p_frame) = encode_h264_idr_and_p_frame();
        let pool = DecodePool::new();
        let feed_a = Feed::new();
        let feed_b = Feed::new();
        feed_a.show_at(Some((320, 180)));
        feed_b.show_at(Some((320, 180)));

        // 1. Oversized single frame (> 8 MiB) is rejected without exceeding byte cap.
        pool.push(
            VideoFrame {
                user: 1,
                ssrc: 10,
                codec: Codec::H264,
                data: vec![0u8; CAMERA_BACKLOG_BYTES + 1],
                keyframe: true,
            },
            feed_a.clone(),
        );
        let stats_1 = pool.stats()[&1];
        assert_eq!(stats_1.queued_frames, 0);
        assert_eq!(stats_1.queued_bytes, 0);
        assert_eq!(stats_1.discarded_frames, 1);

        // 2. Two cameras: A overloaded with 10 P-frames while B has normal IDR.
        // Round-robin fairness lets B decode cleanly without starvation.
        pool.push(
            VideoFrame {
                user: 1,
                ssrc: 10,
                codec: Codec::H264,
                data: idr.clone(),
                keyframe: true,
            },
            feed_a.clone(),
        );
        for _ in 0..10 {
            pool.push(
                VideoFrame {
                    user: 1,
                    ssrc: 10,
                    codec: Codec::H264,
                    data: p_frame.clone(),
                    keyframe: false,
                },
                feed_a.clone(),
            );
        }
        pool.push(
            VideoFrame {
                user: 2,
                ssrc: 20,
                codec: Codec::H264,
                data: idr.clone(),
                keyframe: true,
            },
            feed_b.clone(),
        );
        let requests = std::cell::RefCell::new(Vec::new());
        let record_req = |u, s, r| requests.borrow_mut().push((u, s, r));

        // First turn goes to 1 (had a gap -> skips P-frame & asks hard keyframe),
        // second turn MUST go to unaffected camera 2 and decode its IDR!
        let mut job_a = pool.next().unwrap();
        assert_eq!(job_a.frame.user, 1);
        assert!(job_a.gap);
        let now = Instant::now();
        pool.run_job(&mut job_a, now, &record_req);
        pool.finish(job_a);

        let mut job_b = pool.next().unwrap();
        assert_eq!(job_b.frame.user, 2);
        assert!(!job_b.gap);
        pool.run_job(&mut job_b, now, &record_req);
        assert_eq!(
            job_b.decoded_delta, 1,
            "unaffected camera B decoded its IDR"
        );
        assert!(feed_b.take(|buf| buf.size()).is_some());
        pool.finish(job_b);

        // 3. Recovery after usable keyframe on A: keyframe evicts stale pre-gap P-frames.
        pool.push(
            VideoFrame {
                user: 1,
                ssrc: 10,
                codec: Codec::H264,
                data: idr.clone(),
                keyframe: true,
            },
            feed_a.clone(),
        );
        let mut recover = pool.next().unwrap();
        assert_eq!(recover.frame.user, 1);
        assert!(recover.frame.keyframe);
        pool.run_job(&mut recover, now + Duration::from_millis(50), &record_req);
        assert_eq!(recover.decoded_delta, 1);
        assert!(feed_a.take(|buf| buf.size()).is_some());
        let old_ptr = recover
            .decoder
            .as_ref()
            .and_then(|d| d.decoder.as_ref())
            .unwrap()
            .instance_id();
        pool.finish(recover);

        // 4. Reused camera SSRC or codec switch resets decoder cleanly.
        pool.push(
            VideoFrame {
                user: 1,
                ssrc: 11,
                codec: Codec::H264,
                data: idr.clone(),
                keyframe: true,
            },
            feed_a.clone(),
        );
        let mut ssrc_switch = pool.next().unwrap();
        pool.run_job(
            &mut ssrc_switch,
            now + Duration::from_millis(100),
            &record_req,
        );
        assert_eq!(ssrc_switch.decoder.as_ref().unwrap().ssrc, 11);
        assert_ne!(
            ssrc_switch
                .decoder
                .as_ref()
                .and_then(|d| d.decoder.as_ref())
                .unwrap()
                .instance_id(),
            old_ptr
        );
        assert_eq!(ssrc_switch.decoded_delta, 1);
        assert!(feed_a.take(|buf| buf.size()).is_some());
        pool.finish(ssrc_switch);

        // Codec switch (H264 -> VP8) also resets decoder state cleanly.
        pool.push(
            VideoFrame {
                user: 1,
                ssrc: 11,
                codec: Codec::Vp8,
                data: vec![0x00, 0x01, 0x02],
                keyframe: false,
            },
            feed_a.clone(),
        );
        let mut codec_switch = pool.next().unwrap();
        pool.run_job(
            &mut codec_switch,
            now + Duration::from_millis(150),
            &record_req,
        );
        assert_eq!(codec_switch.decoder.as_ref().unwrap().codec, Codec::Vp8);
        assert!(codec_switch.decoder.as_ref().unwrap().decoder.is_none());
        pool.finish(codec_switch);

        // 5. Camera removal while a decode job is active drops resources cleanly.
        pool.push(
            VideoFrame {
                user: 2,
                ssrc: 20,
                codec: Codec::H264,
                data: p_frame,
                keyframe: false,
            },
            feed_b,
        );
        let mut in_flight = pool.next().unwrap();
        assert_eq!(in_flight.frame.user, 2);
        pool.remove(2);
        assert!(!pool.stats().contains_key(&2));
        pool.run_job(
            &mut in_flight,
            now + Duration::from_millis(200),
            &record_req,
        );
        pool.finish(in_flight);
        assert!(!pool.stats().contains_key(&2));

        // 6. Prolonged absence of keyframes stays cooldown-bounded.
        let mut rec = Recovery::new(now);
        let mut emitted = 0u32;
        for step in 0..20 {
            if rec
                .damage(now + Duration::from_millis(step * 50), true)
                .is_some()
            {
                emitted += 1;
            }
        }
        assert!(
            emitted <= 4,
            "1000 ms without keyframes with 350 ms cooldown must emit <= 4 requests (got {emitted})"
        );
    }

    #[test]
    fn retired_job_cannot_publish_or_unblock_a_replacement() {
        let pool = DecodePool::new();
        let (idr, delta) = encode_h264_idr_and_p_frame();
        let feed = Feed::new();
        feed.show_at(Some((320, 180)));
        let push = |keyframe| {
            pool.push(
                VideoFrame {
                    user: 42,
                    ssrc: 7,
                    codec: Codec::H264,
                    keyframe,
                    data: if keyframe { idr.clone() } else { delta.clone() },
                },
                feed.clone(),
            )
        };
        push(true);
        let mut a = pool.next().unwrap();
        pool.remove(42);
        push(true);
        let mut b = pool.next().unwrap();
        push(false);
        // Simulate the obsolete decoder having passed run_job's preflight.
        a.play(Instant::now(), &|_, _, _| panic!("retired request"));
        assert_eq!(a.decoded_delta, 1);
        assert!(feed.take(|_| ()).is_none());
        pool.finish(a);
        {
            let state = lock(&pool.state);
            assert!(state.cameras[&42].busy);
            assert!(state.ready.is_empty());
        }
        assert_eq!(pool.stats()[&42].decoded_frames, 0);
        pool.run_job(&mut b, Instant::now(), &|_, _, _| {});
        pool.finish(b);
        assert_eq!(feed.take(|f| f.size()), Some((64, 64)));
        assert_eq!(pool.next().unwrap().frame.data, delta);
    }
}
