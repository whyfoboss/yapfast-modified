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
        let mut feeds = lock(&self.feeds);
        feeds.retain(|user, feed| {
            let kept = filming.contains(user);
            if !kept {
                feed.show_at(None);
                feed.release();
            }
            kept
        });
        for &user in filming {
            feeds
                .entry(user)
                .or_insert_with(|| Feed::watched(self.shown.clone()));
        }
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

struct DecodeState {
    cameras: HashMap<u64, CameraJobs>,
    ready: VecDeque<u64>,
    stopped: bool,
    prune_at: Instant,
}

struct CameraJobs {
    feed: Feed,
    frames: VecDeque<VideoFrame>,
    bytes: usize,
    busy: bool,
    gap: bool,
    hidden_since: Option<Instant>,
    decoder: Option<CameraDecoder>,
}

struct DecodeJob {
    frame: VideoFrame,
    feed: Feed,
    gap: bool,
    decoder: Option<CameraDecoder>,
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
            feed: feed.clone(),
            frames: VecDeque::with_capacity(CAMERA_BACKLOG),
            bytes: 0,
            busy: false,
            gap: false,
            hidden_since: (!shown).then(|| feed.created_at()),
            decoder: None,
        });
        let was_empty = camera.frames.is_empty();
        if camera.feed != feed {
            camera.feed = feed;
            camera.frames.clear();
            camera.bytes = 0;
            camera.gap = false;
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
        let schedule = !camera.busy && was_empty;
        let size = frame.data.len();
        while camera.frames.len() == CAMERA_BACKLOG || camera.bytes + size > CAMERA_BACKLOG_BYTES {
            let Some(old) = camera.frames.pop_front() else {
                break;
            };
            camera.bytes -= old.data.len();
            camera.gap = true;
        }
        camera.bytes += size;
        camera.frames.push_back(frame);
        if schedule {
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
                        camera.bytes -= dropped.data.len();
                    }
                }
                let Some(frame) = camera.frames.pop_front() else {
                    continue;
                };
                camera.busy = true;
                camera.bytes -= frame.data.len();
                return Some(DecodeJob {
                    frame,
                    feed: camera.feed.clone(),
                    gap: std::mem::take(&mut camera.gap),
                    decoder: camera.decoder.take(),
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

    fn finish(&self, user: u64, decoder: Option<CameraDecoder>) {
        let mut state = lock(&self.state);
        let Some(camera) = state.cameras.get_mut(&user) else {
            return;
        };
        camera.decoder = decoder;
        camera.busy = false;
        if !camera.frames.is_empty() {
            state.ready.push_back(user);
            self.ready.notify_one();
        }
    }

    fn decode(&self, request_keyframe: &impl Fn(u64, u32, KeyframeRequest)) {
        while let Some(mut job) = self.next() {
            let now = Instant::now();
            self.run_job(&mut job, now, request_keyframe);
            self.finish(job.frame.user, job.decoder);
        }
    }

    fn run_job(
        &self,
        job: &mut DecodeJob,
        now: Instant,
        request_keyframe: &impl Fn(u64, u32, KeyframeRequest),
    ) {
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
        let request = |request| request_keyframe(frame.user, frame.ssrc, request);
        let current = self.decoder.as_ref().is_some_and(|entry| {
            entry.ssrc == frame.ssrc && entry.codec == frame.codec && entry.feed == self.feed
        });
        if !current {
            self.decoder = Some(CameraDecoder {
                feed: self.feed.clone(),
                ssrc: frame.ssrc,
                codec: frame.codec,
                decoder: None,
                sink: Box::new(self.feed.sink()),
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
                    while let Ok(Some(extra)) = decoder.receive() {
                        maybe_request_soft_pli(
                            extra.recovered,
                            &mut entry.last_soft_pli,
                            now,
                            &request,
                        );
                        (entry.sink)(&extra.i420());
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
        pool.finish(1, None);
        let after_gap = pool.next().unwrap();
        assert_eq!(after_gap.frame.user, 1);
        assert_eq!(after_gap.frame.data, [2]);
        assert!(after_gap.gap);
    }

    fn encode_h264_idr_and_p_frame() -> (Vec<u8>, Vec<u8>) {
        let (width, height) = (64u32, 64u32);
        let mut encoder = Encoder::new(Codec::H264, width, height, 30, 300, Effort::Fastest, true)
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
        };
        let pic2 = I420 {
            width,
            height,
            y: &y2,
            u: &uv,
            v: &uv,
            strides: [width, width / 2, width / 2],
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
        pool.finish(42, job.decoder);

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
        pool.finish(42, job.decoder);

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
            .raw_ptr();
        pool.finish(7, job.decoder);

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
            .raw_ptr();
        assert_eq!(
            ptr_before, ptr_after,
            "toggling shown_large must not destroy and recreate a live decoder"
        );
        pool.finish(7, job.decoder);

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
}
