//! Camera video in Discord calls, over the call's own voice connection.
//! Yapfast encodes its camera in H264 on the camera's thread and hands each
//! frame to the call. Everyone else's camera arrives as whole frames, which
//! one thread decodes into a feed made at the size its tile shows. A camera
//! whose tile is out of sight isn't asked for, and its decoder goes.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, MutexGuard,
        mpsc::{Receiver, RecvTimeoutError},
    },
    time::{Duration, Instant},
};

use anyhow::Result;
use tokio::sync::Notify;
use yapfast_discord::{
    call_video::{CameraSender, VideoFrame},
    stream_connection::{Frame, SEND_CODEC},
    voice::Call,
};

use crate::{
    camera::{self, Camera},
    decode::Decoder,
    encode::{CLOCK, Effort, Encoder},
    picture::{Feed, I420},
};

/// The camera's bitrate, in kbit/s: 2.5 Mbit/s keeps 720p30 camera feeds
/// crisp without macroblocking.
const BITRATE: u32 = 2500;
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
/// The pixels all the cameras asked for share (two simultaneous 720p feeds).
const BUDGET: u32 = 2 * 1280 * 720;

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
        Box::new(move |picture: &I420<'_>| {
            view(picture);
            // The encoder takes even sizes, and starts again at a new one.
            let size = (picture.width & !1, picture.height & !1);
            let fresh = encoder
                .as_ref()
                .is_none_or(|encoder| encoder.size() != size);
            if fresh {
                encoder = Encoder::new(
                    SEND_CODEC,
                    size.0,
                    size.1,
                    camera::FPS,
                    BITRATE,
                    Effort::Light,
                    false,
                )
                .inspect_err(|error| tracing::warn!(%error, "could not encode the camera"))
                .ok();
            }
            let Some(encoder) = encoder.as_mut() else {
                return;
            };
            let keyframe = sender.take_keyframe_request() || fresh;
            let pts = started.elapsed().as_micros() as u64 * CLOCK / 1_000_000;
            match encoder.encode_picture(picture, pts, keyframe) {
                Ok(Some(frame)) => sender.send(Frame {
                    data: frame.data.to_vec(),
                    codec: SEND_CODEC,
                    timestamp: pts as u32,
                    keyframe: frame.keyframe,
                }),
                Ok(None) => {}
                Err(error) => tracing::warn!(%error, "could not encode the camera"),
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
}

impl Watching {
    /// Decodes the call's camera frames on a thread of their own, until the
    /// call ends.
    pub fn start(
        frames: Option<Receiver<VideoFrame>>,
        request_keyframe: Arc<dyn Fn(u64) + Send + Sync>,
    ) -> Self {
        let feeds = Arc::new(Mutex::new(HashMap::new()));
        if let Some(frames) = frames {
            let decoding = feeds.clone();
            if let Err(error) = std::thread::Builder::new()
                .name("yapfast-discord-video".into())
                .spawn(move || decode(&frames, &decoding, request_keyframe.as_ref()))
            {
                tracing::warn!(%error, "could not start decoding cameras");
            }
        }
        Self {
            feeds,
            shown: Arc::new(Notify::new()),
            asked: HashMap::new(),
        }
    }

    /// Keeps a feed for each of `filming`, and lets go of the others'.
    pub fn film(&mut self, filming: &[u64]) {
        let mut feeds = lock(&self.feeds);
        feeds.retain(|user, feed| {
            let kept = filming.contains(user);
            if !kept {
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
                    Some((user, (quality, reported_pixels(cameras, large, pixels))))
                })
                .collect()
        };
        if wants != self.asked {
            self.asked = wants.clone();
            call.want_video(wants);
        }
    }
}

/// Minimum pixel count reported to Discord's SFU in op 15 `pixelCounts` so
/// compact strip tiles do not force severe simulcast downgrades.
fn reported_pixels(cameras: usize, large: bool, pixels: u32) -> u32 {
    let floor = if large || cameras <= 2 {
        1280 * 720
    } else {
        640 * 360
    };
    pixels.max(floor)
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

/// Decodes each camera's frames into its feed, at the size it shows. A
/// camera gets a decoder when its tile is in sight, from a keyframe, and
/// loses it when the tile goes.
fn decode(
    frames: &Receiver<VideoFrame>,
    feeds: &Mutex<HashMap<u64, Feed>>,
    request_keyframe: &(dyn Fn(u64) + Send + Sync),
) {
    // Each camera's decoder, the feed it writes, the sink writing it, and last parameter sets.
    type Sink = Box<dyn FnMut(&I420<'_>) + Send>;
    struct CameraDecoder {
        decoder: Decoder,
        feed: Feed,
        sink: Sink,
        last_params: Option<Vec<u8>>,
    }
    let mut decoders: HashMap<u64, CameraDecoder> = HashMap::new();
    let mut pruned = Instant::now();
    loop {
        match frames.recv_timeout(PRUNE) {
            Ok(frame) => {
                let feed = lock(feeds)
                    .get(&frame.user)
                    .filter(|feed| feed.shown_at().is_some())
                    .cloned();
                let Some(feed) = feed else {
                    decoders.remove(&frame.user);
                    continue;
                };
                let current = decoders.get(&frame.user).is_some_and(|entry| {
                    entry.decoder.codec() == frame.codec && entry.feed == feed
                });
                if !current {
                    decoders.remove(&frame.user);
                    // A decoder starts from a keyframe.
                    if !frame.keyframe {
                        continue;
                    }
                    match Decoder::with_threads(frame.codec, 2) {
                        Ok(decoder) => {
                            let sink = Box::new(feed.sink());
                            let last_params =
                                crate::decode::extract_stream_params(frame.codec, &frame.data);
                            decoders.insert(
                                frame.user,
                                CameraDecoder {
                                    decoder,
                                    feed,
                                    sink,
                                    last_params,
                                },
                            );
                        }
                        Err(error) => {
                            tracing::warn!(%error, "could not decode a camera");
                            continue;
                        }
                    }
                }
                let Some(entry) = decoders.get_mut(&frame.user) else {
                    continue;
                };
                if frame.keyframe
                    && let Some(params) =
                        crate::decode::extract_stream_params(frame.codec, &frame.data)
                    && entry.last_params.as_deref() != Some(params.as_slice())
                {
                    if entry.last_params.is_some() {
                        entry.decoder.flush();
                    }
                    entry.last_params = Some(params);
                }
                match entry.decoder.decode(&frame.data) {
                    Ok(Some(picture)) => (entry.sink)(&picture.i420()),
                    Ok(None) => {}
                    Err(error) => {
                        tracing::debug!(
                            %error,
                            corrupt = crate::decode::is_corrupt_frame(&error),
                            "dropped a camera's decoder; requesting keyframe"
                        );
                        decoders.remove(&frame.user);
                        request_keyframe(frame.user);
                    }
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        if pruned.elapsed() >= PRUNE {
            pruned = Instant::now();
            let feeds = lock(feeds);
            decoders.retain(|user, entry| {
                feeds
                    .get(user)
                    .is_some_and(|feed| *feed == entry.feed && feed.shown_at().is_some())
            });
        }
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
        // Group calls share the raised 2x720p pixel budget smoothly.
        for (cameras, want) in [
            (1, 100),
            (2, 100),
            (3, 90),
            (4, 90),
            (5, 80),
            (7, 80),
            (8, 70),
            (9, 60),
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
        assert_eq!(reported_pixels(1, false, 180 * 104), 1280 * 720);
        assert_eq!(reported_pixels(4, true, 180 * 104), 1280 * 720);
        assert_eq!(reported_pixels(4, false, 180 * 104), 640 * 360);
    }
}
